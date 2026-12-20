//! Shared subprocess host, multiplexed ACP JSON-RPC transport, parked MCP tool
//! routing, background prewarm, and live model probing for Qoder CLI (`qodercli --acp`).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, ChildStdout, Command};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::{mpsc, oneshot, Mutex as AsyncMutex};

use super::binary::{resolve_qoder_cli_binary, sanitize_qoder_env, QODER_LOCAL_CLI_SENTINEL};
use super::mcp_http::QoderMcpBridge;
use super::QoderCatalogEntry;
use crate::provider::acp::{
    self, append_stderr_tail, classify_acp_setup_error, collect_trailing_developer_notes,
    contains_status_code, deliver_parked_results, elapsed_ms, extends,
    extract_config_current_value, extract_config_option_values, has_parked_results,
    is_auth_error_message, map_acp_stop_reason, message_ids, skip_parked_calls, spawn_stderr_tail,
    transport_error, CancelOnDrop, PrewarmCooldownMap,
};
use crate::provider::antigravity::host::{
    build_prompt_blocks, extract_acp_tool_progress, extract_announced_tool_call_id,
    format_transcript, live_session_delta, tools_fingerprint,
};
use crate::provider::antigravity::mcp_bridge::{McpToolDefinition, McpToolOutput, ParkedToolCall};
use crate::provider::{ProviderError, ProviderEvent, ProviderPhase, UsageBreakdown};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
const CONFIG_TIMEOUT: Duration = Duration::from_secs(20);
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
const ABANDON_TIMEOUT: Duration = Duration::from_secs(5);
const ACP_EVENT_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const PARALLEL_TOOL_DEBOUNCE: Duration = Duration::from_millis(25);
const IDLE_RETIRE: Duration = Duration::from_secs(5 * 60);
const PREWARM_COOLDOWN: Duration = Duration::from_secs(30);
const DEFAULT_MAX_PROCS: usize = 6;
const MAX_SYSTEM_FLAG_BYTES: usize = 64 * 1024;
const MAX_STDOUT_LINE_BYTES: usize = 4 * 1024 * 1024;

type RpcResult = Result<Value, String>;

pub struct QoderStepInput {
    pub model: String,
    pub effort: Option<String>,
    pub system_prompt: String,
    pub messages: Vec<Arc<Value>>,
    pub precomputed_message_ids: Vec<u64>,
    pub tools: Arc<Vec<McpToolDefinition>>,
    pub tools_key: String,
    pub pat_token: Option<String>,
    pub session_key: String,
    pub ephemeral: bool,
}

#[derive(Clone, Debug, Hash, Eq, PartialEq)]
struct ServerKey {
    account_key: String,
    bin_path: PathBuf,
    system_hash: u64,
}

enum SessionUpdateEvent {
    AgentThoughtChunk(String),
    AgentMessageChunk(String),
    Other(Value),
}

enum TurnEvent {
    Update(SessionUpdateEvent),
    ToolCall(ParkedToolCall),
    Done(RpcResult),
    Deadline,
}

struct ServerRoutes {
    next_id: u64,
    responses: HashMap<u64, oneshot::Sender<RpcResult>>,
    session_updates: HashMap<String, mpsc::UnboundedSender<SessionUpdateEvent>>,
    session_allowed_tools: HashMap<String, Arc<HashSet<String>>>,
    exited: bool,
}

impl Default for ServerRoutes {
    fn default() -> Self {
        Self {
            next_id: 1,
            responses: HashMap::new(),
            session_updates: HashMap::new(),
            session_allowed_tools: HashMap::new(),
            exited: false,
        }
    }
}

struct QoderServer {
    key: ServerKey,
    #[cfg(unix)]
    pgid: StdMutex<Option<i32>>,
    child: StdMutex<Option<Child>>,
    outbox: mpsc::UnboundedSender<String>,
    routes: Arc<StdMutex<ServerRoutes>>,
    stderr_tail: Arc<StdMutex<String>>,
    overflow_system: Option<String>,
    runtime_handle: tokio::runtime::Handle,
    exited: Arc<AtomicBool>,
    last_used: StdMutex<Instant>,
    reader_task: tokio::task::JoinHandle<()>,
    writer_task: tokio::task::JoinHandle<()>,
    stderr_task: tokio::task::JoinHandle<()>,
}

#[cfg(unix)]
struct LiveGroupGuard(Option<i32>);

#[cfg(unix)]
impl Drop for LiveGroupGuard {
    fn drop(&mut self) {
        if let Some(pgid) = self.0.take() {
            let _ = crate::process::terminate_process_tree(pgid as u32);
            crate::process::live_groups::unregister(pgid);
        }
    }
}

impl QoderServer {
    async fn acquire(
        account_key: &str,
        pat_token: Option<&str>,
        system_prompt: &str,
    ) -> Result<Arc<Self>, String> {
        let bin_path = resolve_qoder_cli_binary()?;
        let system_hash = super::super::fnv1a64(system_prompt.as_bytes());
        let key = ServerKey {
            account_key: account_key.to_owned(),
            bin_path: bin_path.clone(),
            system_hash,
        };
        let _spawn_guard = SPAWN_MUTEX.lock().await;
        if let Some(existing) = find_live_server(&key) {
            existing.touch();
            return Ok(existing);
        }
        evict_servers_if_needed(&key).await;
        let server = Self::spawn(key.clone(), &bin_path, pat_token, system_prompt).await?;
        let mut servers = lock_std(server_pool());
        servers.insert(key, Arc::clone(&server));
        Ok(server)
    }

    async fn acquire_for_probe(
        account_key: &str,
        pat_token: Option<&str>,
    ) -> Result<Arc<Self>, String> {
        let bin_path = resolve_qoder_cli_binary()?;
        let native_hash = super::super::fnv1a64(super::super::NATIVE_SYSTEM_PROMPT.as_bytes());
        let preferred_key = ServerKey {
            account_key: account_key.to_owned(),
            bin_path: bin_path.clone(),
            system_hash: native_hash,
        };
        {
            let servers = lock_std(server_pool());
            if let Some(s) = servers.get(&preferred_key).filter(|s| s.is_alive()) {
                s.touch();
                return Ok(Arc::clone(s));
            }
            if let Some(s) = servers
                .iter()
                .find(|(k, s)| {
                    k.account_key == account_key && k.bin_path == bin_path && s.is_alive()
                })
                .map(|(_, s)| Arc::clone(s))
            {
                s.touch();
                return Ok(s);
            }
        }
        Self::acquire(account_key, pat_token, super::super::NATIVE_SYSTEM_PROMPT).await
    }

    async fn spawn(
        key: ServerKey,
        bin: &PathBuf,
        pat_token: Option<&str>,
        system_prompt: &str,
    ) -> Result<Arc<Self>, String> {
        let runtime_handle = tokio::runtime::Handle::current();
        let env = sanitize_qoder_env(pat_token);

        let trimmed_sys = system_prompt.trim();
        let mut args = vec![
            "--acp".to_owned(),
            "--tools".to_owned(),
            String::new(),
            "--setting-sources".to_owned(),
            String::new(),
        ];
        let mut overflow_system = None;
        if !trimmed_sys.is_empty() {
            if trimmed_sys.len() <= MAX_SYSTEM_FLAG_BYTES {
                args.push("--system-prompt".to_owned());
                args.push(trimmed_sys.to_owned());
            } else {
                overflow_system = Some(trimmed_sys.to_owned());
            }
        }

        let mut cmd = Command::new(bin);
        cmd.args(&args)
            .current_dir(std::env::temp_dir())
            .env_clear()
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn {}: {e}", bin.display()))?;
        #[cfg(unix)]
        let mut pgid_guard = {
            let pgid = child.id().map(|id| id as i32);
            if let Some(pgid) = pgid {
                crate::process::live_groups::register(pgid);
            }
            LiveGroupGuard(pgid)
        };
        let stdin = child.stdin.take().ok_or("missing qodercli stdin")?;
        let stdout = child.stdout.take().ok_or("missing qodercli stdout")?;
        let stderr = child.stderr.take().ok_or("missing qodercli stderr")?;

        let (outbox_tx, outbox_rx) = mpsc::unbounded_channel::<String>();
        let routes = Arc::new(StdMutex::new(ServerRoutes::default()));
        let exited = Arc::new(AtomicBool::new(false));

        let writer_task = tokio::spawn(acp::write_loop(stdin, outbox_rx));
        let (stderr_tail, stderr_task) = spawn_stderr_tail(stderr);
        let reader_task = tokio::spawn(read_loop(
            stdout,
            Arc::clone(&routes),
            outbox_tx.clone(),
            Arc::clone(&exited),
        ));
        #[cfg(unix)]
        let pgid = pgid_guard.0.take();

        let server = Arc::new(Self {
            key,
            #[cfg(unix)]
            pgid: StdMutex::new(pgid),
            child: StdMutex::new(Some(child)),
            outbox: outbox_tx,
            routes,
            stderr_tail,
            overflow_system,
            runtime_handle,
            exited,
            last_used: StdMutex::new(Instant::now()),
            reader_task,
            writer_task,
            stderr_task,
        });

        let init_fut = server.rpc(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {},
                "clientInfo": { "name": "slim", "version": "1.0" },
            }),
        );

        match tokio::time::timeout(STARTUP_TIMEOUT, init_fut).await {
            Ok(Ok(_)) => Ok(server),
            Ok(Err(e)) => {
                let msg = server.with_stderr(format!("Qoder ACP initialize failed: {e}"));
                server.shutdown_now().await;
                Err(msg)
            }
            Err(_) => {
                server.shutdown_now().await;
                Err("Qoder ACP initialize timed out after 60s".to_owned())
            }
        }
    }

    fn touch(&self) {
        *lock_std(&self.last_used) = Instant::now();
    }

    fn last_used_at(&self) -> Instant {
        *lock_std(&self.last_used)
    }

    fn active_session_count(&self) -> usize {
        lock_std(&self.routes).session_updates.len()
    }

    fn with_stderr(&self, msg: String) -> String {
        append_stderr_tail(msg, &self.stderr_tail)
    }

    fn is_alive(&self) -> bool {
        !self.exited.load(Ordering::Acquire) && !lock_std(&self.routes).exited
    }

    fn notify(&self, method: &str, params: Value) {
        let mut line = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        })
        .to_string();
        line.push('\n');
        let _ = self.outbox.send(line);
    }

    fn cancel_session(&self, session_id: &str) {
        if !session_id.is_empty() {
            self.notify("session/cancel", json!({ "sessionId": session_id }));
        }
    }

    fn register_session(
        &self,
        session_id: &str,
        updates_tx: mpsc::UnboundedSender<SessionUpdateEvent>,
        allowed_mcp_tools: Arc<HashSet<String>>,
    ) {
        let mut r = lock_std(&self.routes);
        r.session_updates.insert(session_id.to_owned(), updates_tx);
        r.session_allowed_tools
            .insert(session_id.to_owned(), allowed_mcp_tools);
    }

    fn deregister_session(&self, session_id: &str) {
        if session_id.is_empty() {
            return;
        }
        let mut r = lock_std(&self.routes);
        r.session_updates.remove(session_id);
        r.session_allowed_tools.remove(session_id);
    }

    fn request(&self, method: &str, params: Value) -> Result<oneshot::Receiver<RpcResult>, String> {
        let (tx, rx) = oneshot::channel();
        let id = {
            let mut routes = lock_std(&self.routes);
            if routes.exited {
                return Err("Qoder CLI subprocess exited".to_owned());
            }
            let id = routes.next_id;
            routes.next_id = routes.next_id.saturating_add(1);
            routes.responses.insert(id, tx);
            id
        };
        let mut line = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        })
        .to_string();
        line.push('\n');
        if self.outbox.send(line).is_err() {
            lock_std(&self.routes).responses.remove(&id);
            return Err("Qoder CLI stdin closed".to_owned());
        }
        Ok(rx)
    }

    async fn rpc(&self, method: &str, params: Value) -> RpcResult {
        let rx = self.request(method, params)?;
        rx.await
            .map_err(|_| "Qoder CLI closed before answering RPC".to_owned())?
    }

    async fn shutdown_now(&self) {
        self.exited.store(true, Ordering::Release);
        {
            let mut routes = lock_std(&self.routes);
            routes.exited = true;
            routes.responses.clear();
            routes.session_updates.clear();
            routes.session_allowed_tools.clear();
        }
        #[cfg(unix)]
        let pgid = lock_std(&self.pgid).take();
        #[cfg(unix)]
        if let Some(pgid) = pgid {
            let _ = crate::process::terminate_process_tree(pgid as u32);
        }
        let child = lock_std(&self.child).take();
        if let Some(mut c) = child {
            let _ = c.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(2), c.wait()).await;
        }
        #[cfg(unix)]
        if let Some(pgid) = pgid {
            crate::process::live_groups::unregister(pgid);
        }
        self.reader_task.abort();
        self.writer_task.abort();
        self.stderr_task.abort();
    }
}

impl Drop for QoderServer {
    fn drop(&mut self) {
        self.exited.store(true, Ordering::Release);
        #[cfg(unix)]
        let pgid = lock_std(&self.pgid).take();
        #[cfg(unix)]
        if let Some(pgid) = pgid {
            let _ = crate::process::terminate_process_tree(pgid as u32);
        }
        if let Some(mut child) = lock_std(&self.child).take() {
            let _ = child.start_kill();
        }
        #[cfg(unix)]
        if let Some(pgid) = pgid {
            crate::process::live_groups::unregister(pgid);
        }
        self.reader_task.abort();
        self.writer_task.abort();
        self.stderr_task.abort();
    }
}

struct QoderConversation {
    server: Arc<QoderServer>,
    session_id: String,
    mcp_bridge: Option<Arc<QoderMcpBridge>>,
    tools_key: String,
    updates: mpsc::UnboundedReceiver<SessionUpdateEvent>,
    calls: Option<mpsc::UnboundedReceiver<ParkedToolCall>>,
    prompt: Option<oneshot::Receiver<RpcResult>>,
    parked: HashMap<String, oneshot::Sender<McpToolOutput>>,
    delivered: Vec<u64>,
    last_completed_cleanly: bool,
    /// Number of runtime steps served within the currently open `session/prompt`
    /// (`1` on the initial prompt, incremented on each parked-tool resume).
    prompt_steps: u32,
    /// Number of `usage_update` notifications with `used > 0` observed during
    /// the currently open `session/prompt`. If `> 1` even on step 1 (e.g.
    /// internal tools/retries), `result.usage` is cumulative.
    prompt_usage_updates: u32,
    config_payload: Value,
    configured_mode: Option<String>,
    configured_model: Option<String>,
    configured_effort: Option<String>,
    pending_system: Option<String>,
    last_used: Instant,
}

impl Drop for QoderConversation {
    fn drop(&mut self) {
        if self.prompt.is_some() {
            self.server.cancel_session(&self.session_id);
        }
        self.skip_parked_calls();
        self.server.deregister_session(&self.session_id);
    }
}

impl QoderConversation {
    async fn open(
        server: Arc<QoderServer>,
        tools: &[McpToolDefinition],
        tools_key: String,
        model: &str,
        effort: Option<&str>,
    ) -> Result<Self, String> {
        let (calls_tx, calls_rx) = if tools.is_empty() {
            (None, None)
        } else {
            let (tx, rx) = mpsc::unbounded_channel();
            (Some(tx), Some(rx))
        };
        let mcp_bridge = match calls_tx {
            Some(tx) => Some(QoderMcpBridge::start(tools.to_vec(), tx).await?),
            None => None,
        };
        let allowed_mcp_tools: Arc<HashSet<String>> =
            Arc::new(tools.iter().map(|t| t.name.clone()).collect());
        let mcp_servers = match &mcp_bridge {
            Some(bridge) => vec![bridge.acp_mcp_server_config()],
            None => Vec::new(),
        };

        let new_fut = server.rpc(
            "session/new",
            json!({
                "cwd": std::env::temp_dir().display().to_string(),
                "mcpServers": mcp_servers,
            }),
        );
        let new_res = tokio::time::timeout(STARTUP_TIMEOUT, new_fut)
            .await
            .map_err(|_| "Qoder ACP session/new timed out after 60s".to_owned())?
            .map_err(|e| server.with_stderr(format!("Qoder ACP session/new failed: {e}")))?;

        let sid = new_res
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| server.with_stderr("Qoder ACP session/new omitted sessionId".into()))?
            .to_owned();

        let (updates_tx, updates_rx) = mpsc::unbounded_channel();
        server.register_session(&sid, updates_tx, allowed_mcp_tools);
        server.touch();

        let configured_mode = extract_config_current_value(&new_res, "mode");
        let configured_model = extract_config_current_value(&new_res, "model").or_else(|| {
            new_res
                .get("models")
                .and_then(|m| m.get("currentModelId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        });
        let configured_effort = extract_config_current_value(&new_res, "reasoning_effort");
        let pending_system = server.overflow_system.clone();

        let mut conv = Self {
            server,
            session_id: sid,
            mcp_bridge,
            tools_key,
            updates: updates_rx,
            calls: calls_rx,
            prompt: None,
            parked: HashMap::new(),
            delivered: Vec::new(),
            last_completed_cleanly: false,
            prompt_steps: 0,
            prompt_usage_updates: 0,
            config_payload: new_res,
            configured_mode,
            configured_model,
            configured_effort,
            pending_system,
            last_used: Instant::now(),
        };

        configure_session(&mut conv, model, effort).await?;
        Ok(conv)
    }

    fn has_parked_results(&self, messages: &[Arc<Value>]) -> bool {
        has_parked_results(&self.parked, messages)
    }

    fn deliver_parked_results(&mut self, messages: &[Arc<Value>], dev_notes: &[String]) {
        deliver_parked_results(
            &mut self.parked,
            messages,
            dev_notes,
            false,
            |content, _| McpToolOutput::text(content, false),
            || McpToolOutput::text("Tool call skipped by host.", true),
        );
    }

    fn skip_parked_calls(&mut self) {
        skip_parked_calls(&mut self.parked, || {
            McpToolOutput::text("Tool call skipped by host.", true)
        });
    }

    async fn close_bridge(&self) {
        if let Some(bridge) = &self.mcp_bridge {
            bridge.close_calls().await;
        }
    }

    async fn abandon_prompt(&mut self) -> bool {
        let Some(mut response) = self.prompt.take() else {
            return true;
        };
        self.last_completed_cleanly = false;
        self.prompt_steps = 0;
        self.prompt_usage_updates = 0;
        self.skip_parked_calls();
        let settled = !matches!(
            response.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        );
        if !settled {
            self.server.cancel_session(&self.session_id);
            let waited = tokio::time::timeout(ABANDON_TIMEOUT, &mut response).await;
            if waited.is_err() {
                return false;
            }
        }
        while self.updates.try_recv().is_ok() {}
        if let Some(calls) = self.calls.as_mut() {
            while let Ok(call) = calls.try_recv() {
                let _ = call
                    .reply
                    .send(McpToolOutput::text("Turn interrupted.", true));
            }
        }
        true
    }
}

struct QoderSlot {
    mutex: AsyncMutex<Option<QoderConversation>>,
    active_session: StdMutex<Option<(Arc<QoderServer>, String)>>,
}

impl QoderSlot {
    fn new() -> Self {
        Self {
            mutex: AsyncMutex::new(None),
            active_session: StdMutex::new(None),
        }
    }

    fn set_active(&self, server: Arc<QoderServer>, session_id: String) {
        *lock_std(&self.active_session) = Some((server, session_id));
    }

    fn clear_active(&self) {
        *lock_std(&self.active_session) = None;
    }

    fn begin_shutdown(&self) -> Option<tokio::runtime::Handle> {
        let active = lock_std(&self.active_session).as_ref().cloned();
        if let Some((ref server, ref sid)) = active {
            server.cancel_session(sid);
            Some(server.runtime_handle.clone())
        } else {
            None
        }
    }
}

static SPAWN_MUTEX: AsyncMutex<()> = AsyncMutex::const_new(());
static SERVER_POOL: OnceLock<StdMutex<HashMap<ServerKey, Arc<QoderServer>>>> = OnceLock::new();
static CONVERSATION_POOL: OnceLock<StdMutex<HashMap<String, Arc<QoderSlot>>>> = OnceLock::new();
static SPARE_POOL: OnceLock<StdMutex<HashMap<ServerKey, Arc<QoderSlot>>>> = OnceLock::new();
static PREWARM_COOLDOWNS: OnceLock<PrewarmCooldownMap> = OnceLock::new();

fn prewarm_cooldowns() -> &'static PrewarmCooldownMap {
    PREWARM_COOLDOWNS.get_or_init(|| PrewarmCooldownMap::new(PREWARM_COOLDOWN))
}

fn server_pool() -> &'static StdMutex<HashMap<ServerKey, Arc<QoderServer>>> {
    SERVER_POOL.get_or_init(|| StdMutex::new(HashMap::new()))
}

fn conversation_pool() -> &'static StdMutex<HashMap<String, Arc<QoderSlot>>> {
    CONVERSATION_POOL.get_or_init(|| StdMutex::new(HashMap::new()))
}

fn spare_pool() -> &'static StdMutex<HashMap<ServerKey, Arc<QoderSlot>>> {
    SPARE_POOL.get_or_init(|| StdMutex::new(HashMap::new()))
}

fn max_procs() -> usize {
    std::env::var("SLIM_QODER_CLI_MAX_PROCS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(DEFAULT_MAX_PROCS)
}

fn find_live_server(key: &ServerKey) -> Option<Arc<QoderServer>> {
    let servers = lock_std(server_pool());
    servers.get(key).filter(|s| s.is_alive()).map(Arc::clone)
}

fn evict_server_if_same(key: &ServerKey, server: &Arc<QoderServer>) {
    let removed = {
        let mut servers = lock_std(server_pool());
        if servers
            .get(key)
            .is_some_and(|existing| Arc::ptr_eq(existing, server))
        {
            servers.remove(key)
        } else {
            None
        }
    };
    if let Some(srv) = removed {
        let handle = srv.runtime_handle.clone();
        handle.spawn(async move {
            srv.shutdown_now().await;
        });
    }
}

async fn evict_servers_if_needed(keep_key: &ServerKey) {
    let mut to_shutdown: Vec<Arc<QoderServer>> = Vec::new();
    let cap = max_procs();
    {
        let mut servers = lock_std(server_pool());
        let dead_keys: Vec<ServerKey> = servers
            .iter()
            .filter(|(k, s)| !s.is_alive() || *k == keep_key)
            .filter(|(_, s)| !s.is_alive())
            .map(|(k, _)| k.clone())
            .collect();
        for k in dead_keys {
            if let Some(s) = servers.remove(&k) {
                to_shutdown.push(s);
            }
        }
        if servers.len() >= cap {
            let mut candidates: Vec<(ServerKey, Instant)> = servers
                .iter()
                .filter(|(k, s)| *k != keep_key && s.active_session_count() == 0)
                .map(|(k, s)| (k.clone(), s.last_used_at()))
                .collect();
            candidates.sort_by_key(|(_, ts)| *ts);
            let excess = servers.len() + 1 - cap;
            for (k, _) in candidates.into_iter().take(excess) {
                if let Some(s) = servers.remove(&k) {
                    to_shutdown.push(s);
                }
            }
        }
    }
    for s in to_shutdown {
        s.shutdown_now().await;
    }
}

fn conversation_slot(key: &str) -> Arc<QoderSlot> {
    let mut p = lock_std(conversation_pool());
    p.entry(key.to_owned())
        .or_insert_with(|| Arc::new(QoderSlot::new()))
        .clone()
}

fn spare_slot(key: &ServerKey) -> Arc<QoderSlot> {
    let mut p = lock_std(spare_pool());
    p.entry(key.clone())
        .or_insert_with(|| Arc::new(QoderSlot::new()))
        .clone()
}

async fn claim_spare_conversation(
    server: &Arc<QoderServer>,
    tools_key: &str,
) -> Option<QoderConversation> {
    let spare = {
        let p = lock_std(spare_pool());
        p.get(&server.key).cloned()
    }?;
    let mut guard = spare.mutex.lock().await;
    let valid = guard.as_ref().is_some_and(|c| {
        c.delivered.is_empty()
            && c.server.is_alive()
            && Arc::ptr_eq(&c.server, server)
            && c.tools_key == tools_key
            && c.last_used.elapsed() < IDLE_RETIRE
    });
    if valid {
        let conv = guard.take();
        spare.clear_active();
        conv
    } else {
        None
    }
}

pub(crate) fn account_key_for_pat(pat: Option<&str>) -> String {
    let trimmed = pat
        .map(str::trim)
        .filter(|t| !t.is_empty() && *t != QODER_LOCAL_CLI_SENTINEL);
    match trimmed {
        None => "local".to_owned(),
        Some(token) => format!("pat-{:016x}", super::super::fnv1a64(token.as_bytes())),
    }
}

pub(crate) fn release_conversation(account_key: &str, session_key: &str) {
    let key = format!("{account_key}:{session_key}");
    let slot = lock_std(conversation_pool()).remove(&key);
    let Some(slot) = slot else {
        return;
    };
    let handle = slot
        .begin_shutdown()
        .or_else(|| tokio::runtime::Handle::try_current().ok());
    if let Some(handle) = handle {
        handle.spawn(async move {
            let conv = { slot.mutex.lock().await.take() };
            slot.clear_active();
            if let Some(conv) = conv {
                conv.close_bridge().await;
                drop(conv);
            }
        });
    }
}

fn take_pooled_qoder_state() -> (
    Vec<Arc<QoderSlot>>,
    Vec<Arc<QoderSlot>>,
    Vec<Arc<QoderServer>>,
    Option<tokio::runtime::Handle>,
) {
    prewarm_cooldowns().clear();
    let conv_slots: Vec<Arc<QoderSlot>> = {
        let mut p = lock_std(conversation_pool());
        p.drain().map(|(_, s)| s).collect()
    };
    let spare_slots: Vec<Arc<QoderSlot>> = {
        let mut p = lock_std(spare_pool());
        p.drain().map(|(_, s)| s).collect()
    };
    let servers: Vec<Arc<QoderServer>> = {
        let mut p = lock_std(server_pool());
        p.drain().map(|(_, s)| s).collect()
    };
    let mut fallback_handle: Option<tokio::runtime::Handle> = servers
        .first()
        .map(|s| s.runtime_handle.clone())
        .or_else(|| tokio::runtime::Handle::try_current().ok());
    for slot in conv_slots.iter().chain(spare_slots.iter()) {
        if let Some(h) = slot.begin_shutdown() {
            if fallback_handle.is_none() {
                fallback_handle = Some(h);
            }
        }
    }
    (conv_slots, spare_slots, servers, fallback_handle)
}

async fn finish_qoder_shutdown(
    conv_slots: Vec<Arc<QoderSlot>>,
    spare_slots: Vec<Arc<QoderSlot>>,
    mut servers: Vec<Arc<QoderServer>>,
) {
    for slot in conv_slots.into_iter().chain(spare_slots.into_iter()) {
        if let Ok(mut guard) = slot.mutex.try_lock() {
            let conv = guard.take();
            slot.clear_active();
            drop(guard);
            if let Some(conv) = conv {
                if !servers.iter().any(|s| Arc::ptr_eq(s, &conv.server)) {
                    servers.push(Arc::clone(&conv.server));
                }
                conv.close_bridge().await;
                drop(conv);
            }
        } else {
            slot.clear_active();
        }
    }
    for server in servers {
        server.shutdown_now().await;
    }
}

/// Gracefully shuts down every pooled Qoder session and shared ACP subprocess,
/// working safely even when called from non-Tokio threads (such as `egui` UI).
pub fn shutdown_qoder_cli_pool() {
    let (conv_slots, spare_slots, servers, fallback_handle) = take_pooled_qoder_state();
    if let Some(handle) = fallback_handle {
        handle.spawn(finish_qoder_shutdown(conv_slots, spare_slots, servers));
    }
}

/// Gracefully shuts down every pooled Qoder session and shared ACP subprocess,
/// awaiting termination and reaping before returning.
pub async fn shutdown_qoder_cli_pool_async() {
    let (conv_slots, spare_slots, servers, _fallback_handle) = take_pooled_qoder_state();
    finish_qoder_shutdown(conv_slots, spare_slots, servers).await;
}

async fn evict_idle_or_excess_conversations(keep_key: &str) {
    let all: Vec<(String, Arc<QoderSlot>)> = {
        let p = lock_std(conversation_pool());
        p.iter()
            .filter(|(k, _)| k.as_str() != keep_key)
            .map(|(k, v)| (k.clone(), Arc::clone(v)))
            .collect()
    };
    let cap = max_procs();
    let mut active_idle: Vec<(String, Instant, Arc<QoderSlot>)> = Vec::new();
    let mut to_drop: Vec<(String, Arc<QoderSlot>, bool)> = Vec::new();

    for (k, slot) in all {
        if let Ok(guard) = slot.mutex.try_lock() {
            match guard.as_ref() {
                None => to_drop.push((k, Arc::clone(&slot), false)),
                Some(conv)
                    if !conv.server.is_alive() || conv.last_used.elapsed() >= IDLE_RETIRE =>
                {
                    to_drop.push((k, Arc::clone(&slot), false));
                }
                Some(conv) if conv.prompt.is_none() => {
                    active_idle.push((k, conv.last_used, Arc::clone(&slot)));
                }
                _ => {}
            }
        }
    }

    if active_idle.len() >= cap {
        active_idle.sort_by_key(|(_, ts, _)| *ts);
        let excess = active_idle.len() + 1 - cap;
        for (k, _, slot) in active_idle.into_iter().take(excess) {
            to_drop.push((k, slot, true));
        }
    }

    for (k, candidate_slot, is_excess) in to_drop {
        let Ok(mut guard) = candidate_slot.mutex.try_lock() else {
            continue;
        };
        let still_evictable = match guard.as_ref() {
            None => true,
            Some(conv) if !conv.server.is_alive() || conv.last_used.elapsed() >= IDLE_RETIRE => {
                true
            }
            Some(conv) if is_excess && conv.prompt.is_none() => true,
            _ => false,
        };
        if !still_evictable {
            continue;
        }
        let removed = {
            let mut pool = lock_std(conversation_pool());
            if pool
                .get(&k)
                .is_some_and(|current| Arc::ptr_eq(current, &candidate_slot))
            {
                pool.remove(&k)
            } else {
                None
            }
        };
        let Some(slot) = removed else {
            continue;
        };
        let _ = slot.begin_shutdown();
        let conv = guard.take();
        slot.clear_active();
        drop(guard);
        if let Some(conv) = conv {
            conv.close_bridge().await;
            drop(conv);
        }
    }
}

/// Prewarms a shared `qodercli --acp` server and pre-opens a session in the
/// background, pre-advertising `tools` so Turn 1 hits an exact `tools_key`
/// match without opening a new ACP session.
pub fn prewarm_qoder_host_with_tools(
    pat_token: Option<String>,
    session_key: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    tools: Vec<McpToolDefinition>,
) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let account_key = account_key_for_pat(pat_token.as_deref());
    let session_key = session_key.filter(|s| !s.trim().is_empty());
    let named_slot_key = session_key
        .as_deref()
        .map(|id| format!("{account_key}:{id}"));
    let base_key = named_slot_key
        .clone()
        .unwrap_or_else(|| format!("{account_key}::__spare__"));
    let tools_key = tools_fingerprint(&tools);
    let cooldown_key = format!(
        "{base_key}|{}|{}|{tools_key}",
        model.as_deref().unwrap_or(""),
        effort.as_deref().unwrap_or("")
    );
    if !prewarm_cooldowns().try_claim(cooldown_key.clone()) {
        return;
    }

    handle.spawn(async move {
        let mut release_on_failure = CancelOnDrop::new(|| {
            prewarm_cooldowns().release(&cooldown_key);
        });
        let Ok(server) = QoderServer::acquire(
            &account_key,
            pat_token.as_deref(),
            super::super::NATIVE_SYSTEM_PROMPT,
        )
        .await
        else {
            return;
        };
        let slot = match named_slot_key {
            Some(ref key) => conversation_slot(key),
            None => spare_slot(&server.key),
        };
        let mut held = slot.mutex.lock().await;
        if held.is_none() && named_slot_key.is_some() {
            *held = claim_spare_conversation(&server, &tools_key).await;
            if let Some(conv) = held.as_ref() {
                slot.set_active(Arc::clone(&conv.server), conv.session_id.clone());
            }
        }
        if let Some(conv) = held.as_mut() {
            if !conv.delivered.is_empty() {
                release_on_failure.disarm();
                return;
            }
            if conv.server.is_alive()
                && Arc::ptr_eq(&conv.server, &server)
                && conv.tools_key == tools_key
                && conv.last_used.elapsed() < IDLE_RETIRE
            {
                let _ = configure_session(conv, model.as_deref().unwrap_or(""), effort.as_deref())
                    .await;
                conv.last_used = Instant::now();
                release_on_failure.disarm();
                return;
            }
        }
        if let Some(old) = held.take() {
            slot.clear_active();
            old.close_bridge().await;
            drop(old);
        }
        if let Ok(conv) = QoderConversation::open(
            server,
            &tools,
            tools_key,
            model.as_deref().unwrap_or(""),
            effort.as_deref(),
        )
        .await
        {
            slot.set_active(Arc::clone(&conv.server), conv.session_id.clone());
            *held = Some(conv);
            release_on_failure.disarm();
        }
    });
}

pub async fn run_qoder_acp_step(
    input: QoderStepInput,
    events_tx: UnboundedSender<ProviderEvent>,
) -> Result<bool, ProviderError> {
    let started = Instant::now();
    let account_key = account_key_for_pat(input.pat_token.as_deref());
    let slot_key = format!("{account_key}:{}", input.session_key);
    let mut throwaway: Option<QoderConversation> = None;

    if input.ephemeral {
        let res = run_step(
            None,
            &account_key,
            &slot_key,
            &input,
            &mut throwaway,
            &events_tx,
            started,
        )
        .await;
        if let Some(conv) = throwaway.take() {
            conv.close_bridge().await;
            drop(conv);
        }
        return res;
    }

    let slot = conversation_slot(&slot_key);
    let mut held = slot.mutex.lock().await;
    let res = run_step(
        Some(&slot),
        &account_key,
        &slot_key,
        &input,
        &mut held,
        &events_tx,
        started,
    )
    .await;
    if res.is_err() {
        if let Some(failed) = held.take() {
            slot.clear_active();
            if !failed.server.is_alive() {
                evict_server_if_same(&failed.server.key, &failed.server);
            }
            failed.close_bridge().await;
            drop(failed);
        }
    }
    res
}

async fn run_step(
    slot_ref: Option<&Arc<QoderSlot>>,
    account_key: &str,
    slot_key: &str,
    input: &QoderStepInput,
    slot: &mut Option<QoderConversation>,
    events_tx: &UnboundedSender<ProviderEvent>,
    started: Instant,
) -> Result<bool, ProviderError> {
    let owned_ids;
    let msg_ids = if input.precomputed_message_ids.len() == input.messages.len() {
        &input.precomputed_message_ids
    } else {
        owned_ids = message_ids(&input.messages);
        &owned_ids
    };

    let mut resumed = false;
    let mut drop_slot = false;
    if let Some(conv) = slot.as_mut().filter(|c| c.prompt.is_some()) {
        if conv.has_parked_results(&input.messages) {
            let prev_delivered = conv.delivered.len();
            let dev_notes = collect_trailing_developer_notes(&input.messages, prev_delivered);
            conv.deliver_parked_results(&input.messages, &dev_notes);
            conv.prompt_steps = conv.prompt_steps.saturating_add(1);
            resumed = true;
        } else if !conv.parked.is_empty() || !conv.abandon_prompt().await {
            drop_slot = true;
        }
    }
    if drop_slot {
        if let Some(old) = slot.take() {
            if let Some(s) = slot_ref {
                s.clear_active();
            }
            old.close_bridge().await;
            drop(old);
        }
    }

    if !resumed {
        let sys_hash = super::super::fnv1a64(input.system_prompt.as_bytes());
        let needs_reopen = match slot.as_ref() {
            None => true,
            Some(c) => {
                !c.server.is_alive()
                    || c.tools_key != input.tools_key
                    || c.server.key.system_hash != sys_hash
                    || !extends(msg_ids, &c.delivered)
            }
        };
        if needs_reopen {
            if let Some(old) = slot.take() {
                if let Some(s) = slot_ref {
                    s.clear_active();
                }
                old.close_bridge().await;
                drop(old);
            }
            if !input.ephemeral {
                evict_idle_or_excess_conversations(slot_key).await;
            }
            let server = QoderServer::acquire(
                account_key,
                input.pat_token.as_deref(),
                &input.system_prompt,
            )
            .await
            .map_err(|msg| classify_acp_setup_error("Qoder CLI", msg))?;

            let mut conv_opt = if !input.ephemeral {
                claim_spare_conversation(&server, &input.tools_key).await
            } else {
                None
            };
            if conv_opt.is_none() {
                conv_opt = Some(
                    QoderConversation::open(
                        server,
                        &input.tools,
                        input.tools_key.clone(),
                        &input.model,
                        input.effort.as_deref(),
                    )
                    .await
                    .map_err(|msg| classify_acp_setup_error("Qoder CLI", msg))?,
                );
            }
            let conv = conv_opt.expect("conversation just constructed");
            if let Some(s) = slot_ref {
                s.set_active(Arc::clone(&conv.server), conv.session_id.clone());
            }
            *slot = Some(conv);
        }
    }

    let conv = slot.as_mut().expect("conversation attached");
    if !resumed {
        configure_session(conv, &input.model, input.effort.as_deref())
            .await
            .map_err(|msg| classify_acp_setup_error("Qoder CLI", msg))?;
        conv.server.touch();

        let first_prompt = conv.delivered.is_empty();
        let pending_system = if first_prompt {
            conv.pending_system.take()
        } else {
            None
        };
        let raw_delta = &input.messages[conv.delivered.len()..];
        let delta = live_session_delta(raw_delta, !first_prompt && conv.last_completed_cleanly);
        let text = format_transcript(delta);
        conv.last_completed_cleanly = false;
        conv.prompt_steps = 1;
        conv.prompt_usage_updates = 0;

        let response = conv
            .server
            .request(
                "session/prompt",
                json!({
                    "sessionId": conv.session_id,
                    "prompt": build_prompt_blocks(pending_system, &text),
                }),
            )
            .map_err(|msg| classify_acp_setup_error("Qoder CLI", msg))?;
        conv.prompt = Some(response);
    }

    conv.delivered = msg_ids.to_vec();
    conv.last_used = Instant::now();
    let _ = events_tx.send(ProviderEvent::Phase {
        phase: ProviderPhase::HeadersReceived,
        elapsed_ms: elapsed_ms(started),
    });

    let cancel_server = Arc::clone(&conv.server);
    let cancel_session_id = conv.session_id.clone();
    let mut cancel = CancelOnDrop::new(move || {
        cancel_server.cancel_session(&cancel_session_id);
    });
    let result = drive_turn(conv, events_tx, started, resumed).await;
    cancel.disarm();
    if result.is_ok() && conv.prompt.is_none() {
        conv.last_completed_cleanly = true;
        conv.prompt_steps = 0;
        conv.prompt_usage_updates = 0;
    }
    result
}

async fn configure_session(
    conv: &mut QoderConversation,
    model: &str,
    effort: Option<&str>,
) -> Result<(), String> {
    let need_mode = conv.configured_mode.as_deref() != Some("yolo");
    let trimmed_model = model.trim();
    let need_model =
        !trimmed_model.is_empty() && conv.configured_model.as_deref() != Some(trimmed_model);

    if need_mode && need_model {
        let mode_fut = tokio::time::timeout(
            CONFIG_TIMEOUT,
            conv.server.rpc(
                "session/set_config_option",
                json!({
                    "sessionId": conv.session_id,
                    "configId": "mode",
                    "value": "yolo",
                }),
            ),
        );
        let model_fut = tokio::time::timeout(
            CONFIG_TIMEOUT,
            conv.server.rpc(
                "session/set_config_option",
                json!({
                    "sessionId": conv.session_id,
                    "configId": "model",
                    "value": trimmed_model,
                }),
            ),
        );
        let (mode_res, model_res) = tokio::join!(mode_fut, model_fut);
        let mode_val = mode_res
            .map_err(|_| "Qoder set mode 'yolo' timed out after 20s".to_owned())?
            .map_err(|err| format!("Qoder set mode 'yolo' failed: {err}"))?;
        merge_config_options(&mut conv.config_payload, &mode_val);
        if let Some(confirmed_mode) = extract_config_current_value(&mode_val, "mode") {
            conv.configured_mode = Some(confirmed_mode);
        }
        let mres = model_res
            .map_err(|_| format!("Qoder set model '{trimmed_model}' timed out after 20s"))??;
        merge_config_options(&mut conv.config_payload, &mres);
        conv.configured_model = extract_config_current_value(&mres, "model")
            .or_else(|| Some(trimmed_model.to_owned()));
        conv.configured_effort = extract_config_current_value(&mres, "reasoning_effort")
            .or_else(|| extract_config_current_value(&conv.config_payload, "reasoning_effort"));
    } else if need_mode {
        let mode_val = tokio::time::timeout(
            CONFIG_TIMEOUT,
            conv.server.rpc(
                "session/set_config_option",
                json!({
                    "sessionId": conv.session_id,
                    "configId": "mode",
                    "value": "yolo",
                }),
            ),
        )
        .await
        .map_err(|_| "Qoder set mode 'yolo' timed out after 20s".to_owned())?
        .map_err(|err| format!("Qoder set mode 'yolo' failed: {err}"))?;
        merge_config_options(&mut conv.config_payload, &mode_val);
        if let Some(confirmed_mode) = extract_config_current_value(&mode_val, "mode") {
            conv.configured_mode = Some(confirmed_mode);
        }
    } else if need_model {
        let mres = tokio::time::timeout(
            CONFIG_TIMEOUT,
            conv.server.rpc(
                "session/set_config_option",
                json!({
                    "sessionId": conv.session_id,
                    "configId": "model",
                    "value": trimmed_model,
                }),
            ),
        )
        .await
        .map_err(|_| format!("Qoder set model '{trimmed_model}' timed out after 20s"))??;
        merge_config_options(&mut conv.config_payload, &mres);
        conv.configured_model = extract_config_current_value(&mres, "model")
            .or_else(|| Some(trimmed_model.to_owned()));
        conv.configured_effort = extract_config_current_value(&mres, "reasoning_effort")
            .or_else(|| extract_config_current_value(&conv.config_payload, "reasoning_effort"));
    }

    let wanted_effort = effort
        .map(|e| e.trim().to_ascii_lowercase())
        .filter(|e| !e.is_empty());
    if let Some(eff) = wanted_effort {
        if conv
            .configured_effort
            .as_deref()
            .is_some_and(|c| c.eq_ignore_ascii_case(&eff))
        {
            return Ok(());
        }
        let has_config_array = conv
            .config_payload
            .get("configOptions")
            .and_then(Value::as_array)
            .is_some();
        let advertised_levels =
            extract_config_option_values(&conv.config_payload, "reasoning_effort");
        let allowed = match advertised_levels {
            Some(ref levels) => levels.iter().any(|l| l.eq_ignore_ascii_case(&eff)),
            None => !has_config_array,
        };
        if allowed {
            let fut = conv.server.rpc(
                "session/set_config_option",
                json!({
                    "sessionId": conv.session_id,
                    "configId": "reasoning_effort",
                    "value": eff,
                }),
            );
            let res = tokio::time::timeout(CONFIG_TIMEOUT, fut)
                .await
                .map_err(|_| {
                    format!("Qoder set reasoning_effort '{eff}' timed out after 20s")
                })?
                .map_err(|err| format!("Qoder set reasoning_effort '{eff}' failed: {err}"))?;
            merge_config_options(&mut conv.config_payload, &res);
            if let Some(applied) = extract_config_current_value(&res, "reasoning_effort") {
                conv.configured_effort = Some(applied);
            }
        }
    }
    Ok(())
}

async fn recv_optional_call(
    calls: &mut Option<mpsc::UnboundedReceiver<ParkedToolCall>>,
) -> Option<ParkedToolCall> {
    match calls.as_mut() {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

async fn drive_turn(
    conv: &mut QoderConversation,
    events_tx: &UnboundedSender<ProviderEvent>,
    started: Instant,
    resumed: bool,
) -> Result<bool, ProviderError> {
    let Some(response) = conv.prompt.as_mut() else {
        return Err(transport_error("Qoder CLI has no prompt in flight".into()));
    };
    let mut emitted_any = false;
    let mut in_reasoning = false;
    let mut awaiting_first_byte = true;
    let mut saw_inference_activity = false;
    let mut tool_index = 0u32;
    let mut debounce_deadline: Option<tokio::time::Instant> = None;

    loop {
        let deadline = debounce_deadline
            .unwrap_or_else(|| tokio::time::Instant::now() + ACP_EVENT_IDLE_TIMEOUT);
        let event = tokio::select! {
            biased;
            update = conv.updates.recv() => update.map(TurnEvent::Update),
            call = recv_optional_call(&mut conv.calls) => call.map(TurnEvent::ToolCall),
            result = &mut *response => result.ok().map(TurnEvent::Done),
            _ = tokio::time::sleep_until(deadline) => Some(TurnEvent::Deadline),
        };
        let Some(event) = event else {
            return Err(ProviderError::Transport {
                safe_to_retry: !emitted_any,
                message: conv
                    .server
                    .with_stderr("Qoder CLI subprocess exited unexpectedly".into()),
            });
        };

        if awaiting_first_byte && matches!(event, TurnEvent::Update(_) | TurnEvent::ToolCall(_)) {
            awaiting_first_byte = false;
            let _ = events_tx.send(ProviderEvent::Phase {
                phase: ProviderPhase::FirstByte,
                elapsed_ms: elapsed_ms(started),
            });
        }

        match event {
            TurnEvent::Deadline if debounce_deadline.is_none() => {
                return Err(ProviderError::Transport {
                    safe_to_retry: !emitted_any,
                    message: format!(
                        "Qoder CLI timed out waiting for ACP event after {}s",
                        ACP_EVENT_IDLE_TIMEOUT.as_secs()
                    ),
                });
            }
            TurnEvent::Deadline => {
                if in_reasoning {
                    let _ = events_tx.send(ProviderEvent::ReasoningEnded);
                }
                if resumed && !saw_inference_activity {
                    let _ = events_tx.send(ProviderEvent::ToolQueueContinuation);
                }
                let _ = events_tx.send(ProviderEvent::Stopped {
                    reason: "tool_calls".into(),
                });
                return Ok(emitted_any);
            }
            TurnEvent::ToolCall(call) => {
                if in_reasoning {
                    in_reasoning = false;
                    let _ = events_tx.send(ProviderEvent::ReasoningEnded);
                }
                let args =
                    serde_json::to_string(&call.arguments).unwrap_or_else(|_| "{}".to_owned());
                let _ = events_tx.send(ProviderEvent::ToolCallDelta {
                    index: Some(tool_index),
                    id: Some(call.call_id.clone()),
                    name: Some(call.name),
                    arguments: args,
                });
                tool_index = tool_index.saturating_add(1);
                conv.parked.insert(call.call_id, call.reply);
                emitted_any = true;
                debounce_deadline = Some(tokio::time::Instant::now() + PARALLEL_TOOL_DEBOUNCE);
            }
            TurnEvent::Update(SessionUpdateEvent::AgentThoughtChunk(text)) => {
                saw_inference_activity = true;
                if !text.is_empty() {
                    if !in_reasoning {
                        in_reasoning = true;
                        let _ = events_tx.send(ProviderEvent::ReasoningStarted);
                    }
                    let _ = events_tx.send(ProviderEvent::ReasoningDelta(text));
                    emitted_any = true;
                } else {
                    let _ = events_tx.send(ProviderEvent::Heartbeat);
                }
            }
            TurnEvent::Update(SessionUpdateEvent::AgentMessageChunk(text)) => {
                saw_inference_activity = true;
                if !text.is_empty() {
                    if in_reasoning {
                        in_reasoning = false;
                        let _ = events_tx.send(ProviderEvent::ReasoningEnded);
                    }
                    let _ = events_tx.send(ProviderEvent::TextDelta(text));
                    emitted_any = true;
                } else {
                    let _ = events_tx.send(ProviderEvent::Heartbeat);
                }
            }
            TurnEvent::Update(SessionUpdateEvent::Other(update)) => {
                let kind = update
                    .get("sessionUpdate")
                    .or_else(|| update.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if matches!(
                    kind,
                    "usage_update" | "agent_thought_chunk" | "agent_message_chunk"
                ) {
                    saw_inference_activity = true;
                }
                if kind == "usage_update" {
                    if let Some((used_tokens, window_tokens)) =
                        crate::provider::antigravity::host::extract_acp_context_usage(&update)
                    {
                        conv.prompt_usage_updates = conv.prompt_usage_updates.saturating_add(1);
                        let _ = events_tx.send(ProviderEvent::ContextUsage {
                            used_tokens,
                            window_tokens,
                        });
                    }
                    let _ = events_tx.send(ProviderEvent::Heartbeat);
                    continue;
                }
                if kind == "tool_call" || kind == "tool_call_update" {
                    if in_reasoning {
                        in_reasoning = false;
                        let _ = events_tx.send(ProviderEvent::ReasoningEnded);
                    }
                    let (name, bytes) = extract_acp_tool_progress(&update);
                    let _ = events_tx.send(ProviderEvent::ToolCallProgress { name, bytes });
                    let _ = extract_announced_tool_call_id(&update);
                    continue;
                }
                if let Some(text) = extract_update_text(&update).filter(|t| !t.is_empty()) {
                    match kind {
                        "agent_thought_chunk" => {
                            if !in_reasoning {
                                in_reasoning = true;
                                let _ = events_tx.send(ProviderEvent::ReasoningStarted);
                            }
                            let _ = events_tx.send(ProviderEvent::ReasoningDelta(text));
                            emitted_any = true;
                        }
                        "agent_message_chunk" => {
                            if in_reasoning {
                                in_reasoning = false;
                                let _ = events_tx.send(ProviderEvent::ReasoningEnded);
                            }
                            let _ = events_tx.send(ProviderEvent::TextDelta(text));
                            emitted_any = true;
                        }
                        _ => {
                            let _ = events_tx.send(ProviderEvent::Heartbeat);
                        }
                    }
                } else {
                    let _ = events_tx.send(ProviderEvent::Heartbeat);
                }
            }
            TurnEvent::Done(result) => {
                conv.prompt = None;
                if in_reasoning {
                    let _ = events_tx.send(ProviderEvent::ReasoningEnded);
                }
                let result = result.map_err(map_qoder_rpc_error)?;
                let stop_reason = map_acp_stop_reason("Qoder CLI", &result)?;
                if let Some((breakdown, input_tokens, output_tokens)) = extract_qoder_usage(&result)
                {
                    if conv.prompt_steps > 1 || conv.prompt_usage_updates > 1 {
                        let _ = events_tx.send(ProviderEvent::CumulativeUsage { usage: breakdown });
                    } else {
                        let _ = events_tx.send(ProviderEvent::UsageBreakdown { usage: breakdown });
                        let _ = events_tx.send(ProviderEvent::Usage {
                            input_tokens,
                            output_tokens,
                        });
                    }
                }
                let _ = events_tx.send(ProviderEvent::Stopped {
                    reason: stop_reason,
                });
                return Ok(emitted_any);
            }
        }
    }
}

/// Probes live advertised models and `reasoning_effort` levels from `qodercli --acp`,
/// reusing the shared `QoderServer` for the account when available so subsequent
/// turns inherit a warm ACP host.
pub async fn probe_qoder_models(pat_token: Option<&str>) -> Result<Vec<QoderCatalogEntry>, String> {
    let account_key = account_key_for_pat(pat_token);
    let fut = async {
        let server = QoderServer::acquire_for_probe(&account_key, pat_token).await?;
        let new_res = server
            .rpc(
                "session/new",
                json!({
                    "cwd": std::env::temp_dir().display().to_string(),
                    "mcpServers": [],
                }),
            )
            .await
            .map_err(|e| server.with_stderr(format!("Qoder ACP model probe failed: {e}")))?;

        let probe_sid = new_res
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let mut advertised = Vec::<(String, String, String)>::new();
        if let Some(arr) = new_res
            .get("models")
            .and_then(|m| m.get("availableModels"))
            .and_then(Value::as_array)
        {
            for item in arr {
                let Some(id) = item
                    .get("modelId")
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(id)
                    .to_owned();
                let desc = item
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                advertised.push((id.to_owned(), name, desc));
            }
        }

        let mut effort_levels = extract_config_option_values(&new_res, "reasoning_effort")
            .map(|v| sort_canonical_efforts(&v))
            .unwrap_or_default();

        if effort_levels.is_empty() {
            if let (Some(sid), Some((reasoning_id, _, _))) = (
                probe_sid.as_deref(),
                advertised
                    .iter()
                    .find(|(_, _, desc)| desc.to_ascii_lowercase().contains("reasoning")),
            ) {
                if let Ok(Ok(res)) = tokio::time::timeout(
                    CONFIG_TIMEOUT,
                    server.rpc(
                        "session/set_config_option",
                        json!({
                            "sessionId": sid,
                            "configId": "model",
                            "value": reasoning_id,
                        }),
                    ),
                )
                .await
                {
                    if let Some(levels) = extract_config_option_values(&res, "reasoning_effort") {
                        effort_levels = sort_canonical_efforts(&levels);
                    }
                }
            }
        }

        let default_efforts = if effort_levels.is_empty() {
            vec![
                "low".to_owned(),
                "medium".to_owned(),
                "high".to_owned(),
                "xhigh".to_owned(),
                "max".to_owned(),
            ]
        } else {
            effort_levels
        };

        let mut out = Vec::with_capacity(advertised.len());
        for (id, name, desc) in advertised {
            let known = super::qoder_model(&id);
            let supports_reasoning = desc.to_ascii_lowercase().contains("reasoning")
                || known.is_some_and(|m| !m.reasoning_levels.is_empty());
            let reasoning_levels = if supports_reasoning {
                default_efforts.clone()
            } else {
                Vec::new()
            };
            out.push(QoderCatalogEntry {
                display_name: name,
                context_window: known.map_or(200_000, |m| m.context_window),
                max_output_tokens: known.map_or(64_000, |m| m.max_output_tokens),
                reasoning_levels,
                id,
            });
        }
        Ok::<Vec<QoderCatalogEntry>, String>(out)
    };

    tokio::time::timeout(PROBE_TIMEOUT, fut)
        .await
        .map_err(|_| "Qoder ACP model probe timed out after 30s".to_owned())?
}

fn sort_canonical_efforts(raw: &[String]) -> Vec<String> {
    let order = ["low", "medium", "high", "xhigh", "max"];
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for canonical in order {
        if raw.iter().any(|r| r.eq_ignore_ascii_case(canonical)) && seen.insert(canonical.into()) {
            out.push(canonical.to_owned());
        }
    }
    for item in raw {
        let lower = item.trim().to_ascii_lowercase();
        if !lower.is_empty() && seen.insert(lower.clone()) {
            out.push(lower);
        }
    }
    out
}

fn map_qoder_rpc_error(message: String) -> ProviderError {
    let lower = message.to_ascii_lowercase();
    if is_auth_error_message(&lower) {
        return ProviderError::Http {
            status: 401,
            retry_after: None,
            message,
        };
    }
    if lower.contains("credit") || lower.contains("quota") {
        return ProviderError::quota_exhausted(
            Some(402),
            format!("Qoder CLI quota exhausted: {}", message.trim()),
        );
    }
    if lower.contains("resource_exhausted") || lower.contains("exhausted your capacity") {
        return ProviderError::quota_exhausted(
            Some(429),
            format!("Qoder CLI quota exhausted: {}", message.trim()),
        );
    }
    if lower.contains("rate limit") || contains_status_code(&lower, "429") {
        return ProviderError::Http {
            status: 429,
            retry_after: None,
            message,
        };
    }
    ProviderError::Remote { message }
}

/// Parses Qoder `session/prompt` result usage:
/// - Primary: `result.usage.{inputTokens, outputTokens, cachedReadTokens, cachedWriteTokens, thoughtTokens}`
/// - Fallback (when primary `input == 0 && output == 0`):
///   `result._meta.quota.token_count.{input_tokens, output_tokens, cache_read_input_tokens, cache_creation_input_tokens}`,
///   keeping `uncached_input_tokens = input_tokens` and `total_input_tokens = input + cache_read + cache_write`
///   because Qoder's `_meta.quota.token_count.input_tokens` excludes cached tokens.
pub(crate) fn extract_qoder_usage(result: &Value) -> Option<(UsageBreakdown, u64, u64)> {
    if let Some(usage) = result.get("usage").and_then(Value::as_object) {
        let raw_in = usage
            .get("inputTokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let out = usage
            .get("outputTokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let cache_read = usage
            .get("cachedReadTokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let cache_write = usage
            .get("cachedWriteTokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let reasoning = usage
            .get("thoughtTokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if raw_in > 0 || out > 0 {
            let breakdown = UsageBreakdown {
                uncached_input_tokens: raw_in,
                cache_write_tokens: cache_write,
                cache_read_tokens: cache_read,
                output_tokens: out,
                reasoning_tokens: reasoning,
                usage_unknown: false,
            };
            return Some((breakdown.clone(), breakdown.total_input_tokens(), out));
        }
    }

    let tc = result
        .get("_meta")
        .and_then(|m| m.get("quota"))
        .and_then(|q| q.get("token_count"))
        .and_then(Value::as_object)?;
    let raw_in = tc.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
    let out = tc.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
    let cache_read = tc
        .get("cache_read_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_write = tc
        .get("cache_creation_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if raw_in == 0 && out == 0 && cache_read == 0 && cache_write == 0 {
        return None;
    }
    let breakdown = UsageBreakdown {
        uncached_input_tokens: raw_in,
        cache_write_tokens: cache_write,
        cache_read_tokens: cache_read,
        output_tokens: out,
        reasoning_tokens: 0,
        usage_unknown: false,
    };
    Some((breakdown.clone(), breakdown.total_input_tokens(), out))
}

fn merge_config_options(target: &mut Value, update: &Value) {
    if let Some(opts) = update.get("configOptions").filter(|v| v.is_array()) {
        if let Some(obj) = target.as_object_mut() {
            obj.insert("configOptions".to_owned(), opts.clone());
        } else {
            *target = json!({ "configOptions": opts.clone() });
        }
    }
}

fn extract_update_text(update: &Value) -> Option<String> {
    if let Some(text) = update
        .get("content")
        .and_then(|c| c.get("text"))
        .and_then(Value::as_str)
    {
        return Some(text.to_owned());
    }
    update
        .get("text")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

async fn read_loop(
    stdout: ChildStdout,
    routes: Arc<StdMutex<ServerRoutes>>,
    outbox: mpsc::UnboundedSender<String>,
    exited: Arc<AtomicBool>,
) {
    let mut reader = BufReader::with_capacity(64 * 1024, stdout);
    let mut raw = Vec::with_capacity(4096);
    loop {
        raw.clear();
        match reader.read_until(b'\n', &mut raw).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if raw.len() > MAX_STDOUT_LINE_BYTES {
                    continue;
                }
                let Ok(line) = std::str::from_utf8(&raw) else {
                    continue;
                };
                let trimmed = line.trim();
                if !trimmed.starts_with('{') {
                    continue;
                }
                let Ok(mut message) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                let method = message
                    .get("method")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let id = message.get("id").cloned();
                match (method.as_deref(), id) {
                    (Some(method), Some(id)) => {
                        let params = message.get("params").unwrap_or(&Value::Null);
                        let sid = params
                            .get("sessionId")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        let allowed_tools = {
                            let r = lock_std(&routes);
                            match sid {
                                Some(s) => r.session_allowed_tools.get(s).cloned(),
                                None if r.session_allowed_tools.len() == 1 => {
                                    r.session_allowed_tools.values().next().cloned()
                                }
                                None => None,
                            }
                        };
                        let reply =
                            server_request_reply(&id, method, params, allowed_tools.as_deref());
                        let _ = outbox.send(reply);
                    }
                    (Some("session/update"), None) => {
                        let sid = message
                            .get("params")
                            .and_then(|p| p.get("sessionId"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                        let update = message.get_mut("params").and_then(|p| {
                            p.get_mut("update")
                                .map(Value::take)
                                .or_else(|| Some(p.take()))
                        });
                        if let Some(update) = update {
                            let kind = update
                                .get("sessionUpdate")
                                .or_else(|| update.get("type"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let event = match kind {
                                "agent_thought_chunk" => SessionUpdateEvent::AgentThoughtChunk(
                                    extract_update_text(&update).unwrap_or_default(),
                                ),
                                "agent_message_chunk" => SessionUpdateEvent::AgentMessageChunk(
                                    extract_update_text(&update).unwrap_or_default(),
                                ),
                                _ => SessionUpdateEvent::Other(update),
                            };
                            let r = lock_std(&routes);
                            let tx = match sid.as_deref() {
                                Some(s) => r.session_updates.get(s),
                                None if r.session_updates.len() == 1 => {
                                    r.session_updates.values().next()
                                }
                                None => None,
                            };
                            if let Some(tx) = tx {
                                let _ = tx.send(event);
                            }
                        }
                    }
                    (None, Some(id)) => {
                        let reply = id
                            .as_u64()
                            .and_then(|id| lock_std(&routes).responses.remove(&id));
                        if let Some(reply) = reply {
                            let _ = reply.send(response_result(&mut message));
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    exited.store(true, Ordering::Release);
    let mut r = lock_std(&routes);
    r.exited = true;
    r.responses.clear();
    r.session_updates.clear();
    r.session_allowed_tools.clear();
}

fn response_result(message: &mut Value) -> RpcResult {
    acp::response_result(message, "Qoder ACP error")
}

fn server_request_reply(
    id: &Value,
    method: &str,
    params: &Value,
    allowed_mcp_tools: Option<&HashSet<String>>,
) -> String {
    if method == "session/request_permission" {
        if let Some(opt_id) =
            allowed_mcp_tools.and_then(|allowed| approve_slim_mcp_permission(params, allowed))
        {
            acp::server_request_reply_line(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "outcome": { "outcome": "selected", "optionId": opt_id } },
            }))
        } else {
            acp::permission_cancelled_reply(id)
        }
    } else {
        acp::unsupported_method_reply(id, "Method not supported by host".to_owned())
    }
}

fn approve_slim_mcp_permission(
    params: &Value,
    allowed_mcp_tools: &HashSet<String>,
) -> Option<String> {
    let tool_call = params.get("toolCall")?;
    let raw_name = tool_call
        .get("rawInput")
        .and_then(|r| r.get("toolName"))
        .and_then(Value::as_str);
    let title = tool_call.get("title").and_then(Value::as_str);
    let alt_name = tool_call.get("name").and_then(Value::as_str);

    let mcp_name = [raw_name, title, alt_name]
        .into_iter()
        .flatten()
        .find_map(|cand| cand.trim().strip_prefix("mcp__slim__"))?;
    if !allowed_mcp_tools.is_empty() && !allowed_mcp_tools.contains(mcp_name) {
        return None;
    }

    let options = params.get("options")?.as_array()?;
    if options.is_empty() {
        return None;
    }
    let preferred = options
        .iter()
        .find(|o| {
            o.get("kind").and_then(Value::as_str) == Some("allow_once")
                || o.get("optionId").and_then(Value::as_str) == Some("allow_once")
        })
        .or_else(|| options.first())?;
    preferred
        .get("optionId")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn lock_std<T>(m: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_qoder_rpc_error_does_not_misclassify_author_substring_as_401() {
        let non_auth = map_qoder_rpc_error("invalid author field in payload".into());
        assert!(
            matches!(non_auth, ProviderError::Remote { .. }),
            "expected Remote, got {non_auth:?}"
        );
        let auth = map_qoder_rpc_error("Authentication required".into());
        assert!(
            matches!(auth, ProviderError::Http { status: 401, .. }),
            "expected HTTP 401, got {auth:?}"
        );
        let quota = map_qoder_rpc_error("Insufficient credits / quota exceeded".into());
        assert!(
            matches!(
                &quota,
                ProviderError::Api { metadata, .. }
                    if metadata.status == Some(402)
                        && metadata.code.as_deref() == Some("quota_exceeded")
            ),
            "expected permanent quota_exceeded API error, got {quota:?}"
        );
        assert!(!quota.is_recoverable_for_retry());
    }

    #[tokio::test]
    async fn qoder_drive_turn_maps_stop_reasons_and_marks_multi_usage_cumulative() {
        let make_conv = |prompt_steps: u32,
                         done_result: RpcResult,
                         usage_updates: usize|
         -> (
            QoderConversation,
            mpsc::UnboundedSender<SessionUpdateEvent>,
        ) {
            let (outbox, _outbox_rx) = mpsc::unbounded_channel();
            let (updates_tx, updates_rx) = mpsc::unbounded_channel();
            let (done_tx, done_rx) = oneshot::channel();
            for i in 0..usage_updates {
                updates_tx
                    .send(SessionUpdateEvent::Other(json!({
                        "sessionUpdate": "usage_update",
                        "used": 1000 + i as u64 * 500,
                        "size": 200_000,
                    })))
                    .unwrap();
            }
            done_tx.send(done_result).unwrap();
            let runtime_handle = tokio::runtime::Handle::current();
            let server = Arc::new(QoderServer {
                key: ServerKey {
                    account_key: "local".into(),
                    bin_path: PathBuf::from("/mock"),
                    system_hash: 0,
                },
                #[cfg(unix)]
                pgid: StdMutex::new(None),
                child: StdMutex::new(None),
                outbox,
                routes: Arc::new(StdMutex::new(ServerRoutes::default())),
                stderr_tail: Arc::new(StdMutex::new(String::new())),
                overflow_system: None,
                runtime_handle: runtime_handle.clone(),
                exited: Arc::new(AtomicBool::new(false)),
                last_used: StdMutex::new(Instant::now()),
                reader_task: runtime_handle.spawn(async {}),
                writer_task: runtime_handle.spawn(async {}),
                stderr_task: runtime_handle.spawn(async {}),
            });
            let conv = QoderConversation {
                server,
                session_id: "q-test".into(),
                mcp_bridge: None,
                tools_key: String::new(),
                updates: updates_rx,
                calls: None,
                prompt: Some(done_rx),
                parked: HashMap::new(),
                delivered: Vec::new(),
                last_completed_cleanly: false,
                prompt_steps,
                prompt_usage_updates: 0,
                config_payload: json!({}),
                configured_mode: Some("yolo".into()),
                configured_model: Some("auto".into()),
                configured_effort: None,
                pending_system: None,
                last_used: Instant::now(),
            };
            (conv, updates_tx)
        };

        // max_tokens, refusal, end_turn
        for (raw, expected) in [
            ("max_tokens", "max_tokens"),
            ("refusal", "refusal"),
            ("end_turn", "stop"),
        ] {
            let (mut conv, _updates_tx) = make_conv(
                1,
                Ok(json!({
                    "stopReason": raw,
                    "usage": { "inputTokens": 100, "outputTokens": 20 }
                })),
                2,
            );
            let (tx, mut rx) = mpsc::unbounded_channel();
            drive_turn(&mut conv, &tx, Instant::now(), false)
                .await
                .unwrap();
            let mut events = Vec::new();
            while let Ok(ev) = rx.try_recv() {
                events.push(ev);
            }
            assert!(
                events.contains(&ProviderEvent::Stopped {
                    reason: expected.into(),
                }),
                "raw={raw}: {events:?}"
            );
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e, ProviderEvent::CumulativeUsage { .. })),
                "multiple usage_update notifications must emit CumulativeUsage: {events:?}"
            );
        }

        // cancelled -> Cancelled
        let (mut conv, _updates_tx) = make_conv(1, Ok(json!({ "stopReason": "cancelled" })), 0);
        let (tx, _) = mpsc::unbounded_channel();
        let err = drive_turn(&mut conv, &tx, Instant::now(), false)
            .await
            .unwrap_err();
        assert!(matches!(err, ProviderError::Cancelled));

        // unknown -> InvalidResponse
        let (mut conv, _updates_tx) = make_conv(1, Ok(json!({ "stopReason": "weird_stop" })), 0);
        let (tx, _) = mpsc::unbounded_channel();
        let err = drive_turn(&mut conv, &tx, Instant::now(), false)
            .await
            .unwrap_err();
        assert!(matches!(err, ProviderError::InvalidResponse { .. }));
    }

    #[tokio::test]
    async fn qoder_configure_session_does_not_update_effort_on_rpc_error() {
        let (outbox, mut outbox_rx) = mpsc::unbounded_channel::<String>();
        let routes = Arc::new(StdMutex::new(ServerRoutes::default()));
        let routes_responder = Arc::clone(&routes);
        let runtime_handle = tokio::runtime::Handle::current();
        let responder = runtime_handle.spawn(async move {
            if let Some(line) = outbox_rx.recv().await {
                let req: Value = serde_json::from_str(line.trim()).unwrap();
                let id = req["id"].as_u64().unwrap();
                if let Some(tx) = lock_std(&routes_responder).responses.remove(&id) {
                    let _ = tx.send(Err("reasoning_effort rejected".into()));
                }
            }
        });
        let server = Arc::new(QoderServer {
            key: ServerKey {
                account_key: "local".into(),
                bin_path: PathBuf::from("/mock"),
                system_hash: 0,
            },
            #[cfg(unix)]
            pgid: StdMutex::new(None),
            child: StdMutex::new(None),
            outbox,
            routes,
            stderr_tail: Arc::new(StdMutex::new(String::new())),
            overflow_system: None,
            runtime_handle: runtime_handle.clone(),
            exited: Arc::new(AtomicBool::new(false)),
            last_used: StdMutex::new(Instant::now()),
            reader_task: responder,
            writer_task: runtime_handle.spawn(async {}),
            stderr_task: runtime_handle.spawn(async {}),
        });
        let (_, updates_rx) = mpsc::unbounded_channel();
        let mut conv = QoderConversation {
            server,
            session_id: "q-cfg".into(),
            mcp_bridge: None,
            tools_key: String::new(),
            updates: updates_rx,
            calls: None,
            prompt: None,
            parked: HashMap::new(),
            delivered: Vec::new(),
            last_completed_cleanly: false,
            prompt_steps: 0,
            prompt_usage_updates: 0,
            config_payload: json!({
                "configOptions": [
                    { "id": "mode", "currentValue": "yolo", "options": [{ "value": "yolo" }] },
                    { "id": "reasoning_effort", "currentValue": "medium", "options": [{ "value": "medium" }, { "value": "high" }] }
                ]
            }),
            configured_mode: Some("yolo".into()),
            configured_model: Some("ultimate".into()),
            configured_effort: Some("medium".into()),
            pending_system: None,
            last_used: Instant::now(),
        };
        let err = configure_session(&mut conv, "ultimate", Some("high"))
            .await
            .unwrap_err();
        assert!(err.contains("reasoning_effort"), "unexpected err: {err}");
        assert_eq!(conv.configured_effort.as_deref(), Some("medium"));
    }

    #[test]
    fn prewarm_cooldown_releases_key_on_failure() {
        let map = PrewarmCooldownMap::new(Duration::from_secs(30));
        assert!(map.try_claim("k1".into()));
        assert!(!map.try_claim("k1".into()));
        map.release("k1");
        assert!(map.try_claim("k1".into()));
    }

    #[tokio::test]
    async fn evict_idle_or_excess_conversations_skips_locked_slot_and_evicts_empty() {
        let busy_key = format!("test-busy-{}", std::process::id());
        let empty_key = format!("test-empty-{}", std::process::id());
        let busy_slot = Arc::new(QoderSlot::new());
        let empty_slot = Arc::new(QoderSlot::new());
        {
            let mut pool = lock_std(conversation_pool());
            pool.insert(busy_key.clone(), Arc::clone(&busy_slot));
            pool.insert(empty_key.clone(), Arc::clone(&empty_slot));
        }

        // Hold the mutex on `busy_slot` across eviction to simulate a concurrent activation.
        let held_guard = busy_slot.mutex.lock().await;
        evict_idle_or_excess_conversations("keep-other").await;
        {
            let pool = lock_std(conversation_pool());
            assert!(
                pool.get(&busy_key)
                    .is_some_and(|s| Arc::ptr_eq(s, &busy_slot)),
                "locked slot must not be evicted"
            );
            assert!(
                !pool.contains_key(&empty_key),
                "unlocked empty slot must be evicted"
            );
        }
        drop(held_guard);
        lock_std(conversation_pool()).remove(&busy_key);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn qoder_server_shutdown_kills_grandchild_process_group() {
        let pid_file = std::env::temp_dir().join(format!(
            "slim-qoder-grandchild-{}-{}.pid",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            &format!("sleep 30 & echo $! > '{}' && wait", pid_file.display()),
        ])
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
        let child = cmd.spawn().unwrap();
        let pgid = child.id().unwrap() as i32;
        crate::process::live_groups::register(pgid);

        let deadline = Instant::now() + Duration::from_secs(2);
        let grandchild_pid = loop {
            if let Ok(raw) = std::fs::read_to_string(&pid_file) {
                if let Ok(pid) = raw.trim().parse::<i32>() {
                    break pid;
                }
            }
            assert!(Instant::now() < deadline, "grandchild pid not written");
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let _ = std::fs::remove_file(&pid_file);

        let runtime_handle = tokio::runtime::Handle::current();
        let (outbox, _outbox_rx) = mpsc::unbounded_channel();
        let server = QoderServer {
            key: ServerKey {
                account_key: "local".into(),
                bin_path: PathBuf::from("/mock"),
                system_hash: 0,
            },
            pgid: StdMutex::new(Some(pgid)),
            child: StdMutex::new(Some(child)),
            outbox,
            routes: Arc::new(StdMutex::new(ServerRoutes::default())),
            stderr_tail: Arc::new(StdMutex::new(String::new())),
            overflow_system: None,
            runtime_handle: runtime_handle.clone(),
            exited: Arc::new(AtomicBool::new(false)),
            last_used: StdMutex::new(Instant::now()),
            reader_task: runtime_handle.spawn(std::future::pending()),
            writer_task: runtime_handle.spawn(std::future::pending()),
            stderr_task: runtime_handle.spawn(std::future::pending()),
        };

        server.shutdown_now().await;
        let dead_deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let alive = unsafe { libc::kill(grandchild_pid, 0) } == 0;
            if !alive {
                break;
            }
            assert!(
                Instant::now() < dead_deadline,
                "grandchild process {grandchild_pid} survived QoderServer::shutdown_now"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}
