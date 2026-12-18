//! Shared subprocess host, multiplexed ACP JSON-RPC transport, parked MCP tool
//! routing, background prewarm, and live model probing for Qoder CLI (`qodercli --acp`).

use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::{mpsc, oneshot, Mutex as AsyncMutex};

use super::binary::{resolve_qoder_cli_binary, sanitize_qoder_env, QODER_LOCAL_CLI_SENTINEL};
use super::mcp_http::{QoderMcpBridge, QoderParkedToolCall};
use super::QoderCatalogEntry;
use crate::provider::antigravity::host::{
    build_prompt_blocks, extract_acp_tool_progress, extract_announced_tool_call_id,
    extract_config_current_value, extract_config_option_values, format_transcript,
    live_session_delta, message_ids, tools_fingerprint,
};
use crate::provider::antigravity::mcp_bridge::{McpToolDefinition, McpToolOutput};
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
const STDERR_TAIL_CAP: usize = 4 * 1024;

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
    ToolCall(QoderParkedToolCall),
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

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn {}: {e}", bin.display()))?;
        let stdin = child.stdin.take().ok_or("missing qodercli stdin")?;
        let stdout = child.stdout.take().ok_or("missing qodercli stdout")?;
        let stderr = child.stderr.take().ok_or("missing qodercli stderr")?;

        let (outbox_tx, outbox_rx) = mpsc::unbounded_channel::<String>();
        let routes = Arc::new(StdMutex::new(ServerRoutes::default()));
        let stderr_tail = Arc::new(StdMutex::new(String::new()));
        let exited = Arc::new(AtomicBool::new(false));

        let writer_task = tokio::spawn(write_loop(stdin, outbox_rx));
        let stderr_task = tokio::spawn(read_stderr_tail(stderr, Arc::clone(&stderr_tail)));
        let reader_task = tokio::spawn(read_loop(
            stdout,
            Arc::clone(&routes),
            outbox_tx.clone(),
            Arc::clone(&exited),
        ));

        let server = Arc::new(Self {
            key,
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
        let tail = lock_std(&self.stderr_tail).trim().to_owned();
        if tail.is_empty() {
            msg
        } else {
            format!("{msg} (stderr: {tail})")
        }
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
        let child = lock_std(&self.child).take();
        if let Some(mut c) = child {
            let _ = c.kill().await;
            let _ = tokio::time::timeout(Duration::from_secs(2), c.wait()).await;
        }
        self.reader_task.abort();
        self.writer_task.abort();
        self.stderr_task.abort();
    }
}

impl Drop for QoderServer {
    fn drop(&mut self) {
        self.exited.store(true, Ordering::Release);
        if let Some(mut child) = lock_std(&self.child).take() {
            let _ = child.start_kill();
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
    calls: Option<mpsc::UnboundedReceiver<QoderParkedToolCall>>,
    prompt: Option<oneshot::Receiver<RpcResult>>,
    parked: HashMap<String, oneshot::Sender<McpToolOutput>>,
    delivered: Vec<u64>,
    last_completed_cleanly: bool,
    /// Number of runtime steps served within the currently open `session/prompt`
    /// (`1` on the initial prompt, incremented on each parked-tool resume).
    prompt_steps: u32,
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
        trailing_tool_messages(messages)
            .filter_map(|m| m.get("tool_call_id").and_then(Value::as_str))
            .any(|id| self.parked.contains_key(id))
    }

    fn deliver_parked_results(&mut self, messages: &[Arc<Value>], dev_notes: &[String]) {
        let mut deliveries: Vec<(oneshot::Sender<McpToolOutput>, String)> = Vec::new();
        for msg in trailing_tool_messages(messages) {
            let Some(id) = msg.get("tool_call_id").and_then(Value::as_str) else {
                continue;
            };
            if let Some(reply) = self.parked.remove(id) {
                let content = msg
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                deliveries.push((reply, content));
            }
        }
        if !dev_notes.is_empty() {
            if let Some((_, content)) = deliveries.last_mut() {
                if !content.is_empty() {
                    content.push_str("\n\n");
                }
                content.push_str("[developer]\n");
                content.push_str(&dev_notes.join("\n\n"));
            }
        }
        for (reply, content) in deliveries {
            let _ = reply.send(McpToolOutput::text(content, false));
        }
        self.skip_parked_calls();
    }

    fn skip_parked_calls(&mut self) {
        for (_, reply) in self.parked.drain() {
            let _ = reply.send(McpToolOutput::text("Tool call skipped by host.", true));
        }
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
static PREWARM_COOLDOWNS: OnceLock<StdMutex<HashMap<String, Instant>>> = OnceLock::new();

fn prewarm_cooldowns() -> &'static StdMutex<HashMap<String, Instant>> {
    PREWARM_COOLDOWNS.get_or_init(StdMutex::default)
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

/// Gracefully shuts down every pooled Qoder session and shared ACP subprocess,
/// working safely even when called from non-Tokio threads (such as `egui` UI).
pub fn shutdown_qoder_cli_pool() {
    lock_std(prewarm_cooldowns()).clear();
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

    if let Some(handle) = fallback_handle {
        handle.spawn(async move {
            for slot in conv_slots.into_iter().chain(spare_slots.into_iter()) {
                let conv = { slot.mutex.lock().await.take() };
                slot.clear_active();
                if let Some(conv) = conv {
                    conv.close_bridge().await;
                    drop(conv);
                }
            }
            for server in servers {
                server.shutdown_now().await;
            }
        });
    }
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
    let mut to_drop: Vec<String> = Vec::new();

    for (k, slot) in all {
        if let Ok(guard) = slot.mutex.try_lock() {
            match guard.as_ref() {
                None => to_drop.push(k),
                Some(conv)
                    if !conv.server.is_alive() || conv.last_used.elapsed() >= IDLE_RETIRE =>
                {
                    to_drop.push(k);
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
        for (k, _, _) in active_idle.into_iter().take(excess) {
            to_drop.push(k);
        }
    }

    for k in to_drop {
        let removed = lock_std(conversation_pool()).remove(&k);
        if let Some(slot) = removed {
            let _ = slot.begin_shutdown();
            let conv = slot.mutex.lock().await.take();
            slot.clear_active();
            if let Some(conv) = conv {
                conv.close_bridge().await;
                drop(conv);
            }
        }
    }
}

/// Prewarms a shared `qodercli --acp` server and pre-opens a session in the
/// background so Turn 1 sends `session/prompt` without cold-start delay.
pub fn prewarm_qoder_host(
    pat_token: Option<String>,
    session_key: Option<String>,
    model: Option<String>,
    effort: Option<String>,
) {
    prewarm_qoder_host_with_tools(pat_token, session_key, model, effort, Vec::new());
}

/// Same as [`prewarm_qoder_host`], pre-advertising `tools` so Turn 1 hits an
/// exact `tools_key` match without opening a new ACP session.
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
    let now = Instant::now();
    {
        let mut map = lock_std(prewarm_cooldowns());
        if map.len() > 128 {
            map.retain(|_, last| now.saturating_duration_since(*last) < PREWARM_COOLDOWN);
        }
        if map
            .get(&cooldown_key)
            .is_some_and(|last| now.saturating_duration_since(*last) < PREWARM_COOLDOWN)
        {
            return;
        }
        map.insert(cooldown_key, now);
    }

    handle.spawn(async move {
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
                    .map_err(transport_error)?;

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
                    .map_err(transport_error)?,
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
            .map_err(transport_error)?;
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

        let response = conv
            .server
            .request(
                "session/prompt",
                json!({
                    "sessionId": conv.session_id,
                    "prompt": build_prompt_blocks(pending_system, &text),
                }),
            )
            .map_err(transport_error)?;
        conv.prompt = Some(response);
    }

    conv.delivered = msg_ids.to_vec();
    conv.last_used = Instant::now();
    let _ = events_tx.send(ProviderEvent::Phase {
        phase: ProviderPhase::HeadersReceived,
        elapsed_ms: elapsed_ms(started),
    });

    let mut cancel = CancelOnDrop {
        server: Arc::clone(&conv.server),
        session_id: conv.session_id.clone(),
        armed: true,
    };
    let result = drive_turn(conv, events_tx, started, resumed).await;
    cancel.armed = false;
    if result.is_ok() && conv.prompt.is_none() {
        conv.last_completed_cleanly = true;
        conv.prompt_steps = 0;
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
        if let Ok(Ok(res)) = mode_res {
            merge_config_options(&mut conv.config_payload, &res);
            conv.configured_mode = Some("yolo".to_owned());
        }
        let mres = model_res
            .map_err(|_| format!("Qoder set model '{trimmed_model}' timed out after 20s"))??;
        merge_config_options(&mut conv.config_payload, &mres);
        conv.configured_model = Some(trimmed_model.to_owned());
        conv.configured_effort =
            extract_config_current_value(&conv.config_payload, "reasoning_effort");
    } else if need_mode {
        if let Ok(Ok(res)) = tokio::time::timeout(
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
        {
            merge_config_options(&mut conv.config_payload, &res);
            conv.configured_mode = Some("yolo".to_owned());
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
        conv.configured_model = Some(trimmed_model.to_owned());
        conv.configured_effort =
            extract_config_current_value(&conv.config_payload, "reasoning_effort");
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
            if let Ok(Ok(res)) = tokio::time::timeout(CONFIG_TIMEOUT, fut).await {
                merge_config_options(&mut conv.config_payload, &res);
            }
            conv.configured_effort = Some(eff);
        }
    }
    Ok(())
}

struct CancelOnDrop {
    server: Arc<QoderServer>,
    session_id: String,
    armed: bool,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.server.cancel_session(&self.session_id);
        }
    }
}

async fn recv_optional_call(
    calls: &mut Option<mpsc::UnboundedReceiver<QoderParkedToolCall>>,
) -> Option<QoderParkedToolCall> {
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
                message: "Qoder CLI subprocess exited unexpectedly".into(),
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
                if result.get("stopReason").and_then(Value::as_str) == Some("cancelled") {
                    return Err(ProviderError::Transport {
                        safe_to_retry: !emitted_any,
                        message: "Qoder CLI cancelled the turn".into(),
                    });
                }
                if let Some((breakdown, input_tokens, output_tokens)) = extract_qoder_usage(&result)
                {
                    if conv.prompt_steps > 1 {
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
                    reason: "stop".into(),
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
    if lower.contains("not logged in")
        || lower.contains("unauthorized")
        || lower.contains("authentication required")
        || lower.contains("unauthenticated")
        || lower.contains("invalid token")
        || lower.contains("token expired")
        || lower.contains("401")
    {
        return ProviderError::Http {
            status: 401,
            retry_after: None,
            message,
        };
    }
    if lower.contains("credit") || lower.contains("quota") {
        return ProviderError::Http {
            status: 402,
            retry_after: None,
            message,
        };
    }
    if lower.contains("rate limit") || lower.contains("429") {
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

async fn write_loop(mut stdin: ChildStdin, mut outbox: mpsc::UnboundedReceiver<String>) {
    while let Some(line) = outbox.recv().await {
        if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
            break;
        }
    }
}

async fn read_stderr_tail(stderr: tokio::process::ChildStderr, tail: Arc<StdMutex<String>>) {
    let mut reader = BufReader::new(stderr);
    let mut chunk = String::new();
    loop {
        chunk.clear();
        match reader.read_line(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let mut g = lock_std(&tail);
                g.push_str(&chunk);
                if g.len() > STDERR_TAIL_CAP {
                    let cut = g.ceil_char_boundary(g.len() - STDERR_TAIL_CAP);
                    g.drain(..cut);
                }
            }
        }
    }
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
    if let Some(error) = message.get("error").filter(|e| !e.is_null()) {
        return Err(error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Qoder ACP error")
            .to_owned());
    }
    Ok(message
        .get_mut("result")
        .map(Value::take)
        .unwrap_or(Value::Null))
}

fn server_request_reply(
    id: &Value,
    method: &str,
    params: &Value,
    allowed_mcp_tools: Option<&HashSet<String>>,
) -> String {
    let payload = if method == "session/request_permission" {
        if let Some(opt_id) =
            allowed_mcp_tools.and_then(|allowed| approve_slim_mcp_permission(params, allowed))
        {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "outcome": { "outcome": "selected", "optionId": opt_id } },
            })
        } else {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "outcome": { "outcome": "cancelled" } },
            })
        }
    } else {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": "Method not supported by host" },
        })
    };
    let mut line = payload.to_string();
    line.push('\n');
    line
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

fn extends(messages: &[u64], delivered: &[u64]) -> bool {
    messages.len() > delivered.len() && messages.starts_with(delivered)
}

fn trailing_tool_messages<T: Borrow<Value>>(messages: &[T]) -> impl Iterator<Item = &Value> {
    messages
        .iter()
        .map(Borrow::borrow)
        .rev()
        .take_while(|m| {
            matches!(
                m.get("role").and_then(Value::as_str),
                Some("tool" | "developer")
            )
        })
        .filter(|m| m.get("role").and_then(Value::as_str) == Some("tool"))
}

fn collect_trailing_developer_notes(
    messages: &[Arc<Value>],
    already_delivered: usize,
) -> Vec<String> {
    let mut notes = Vec::new();
    for (idx, msg) in messages.iter().enumerate().rev() {
        let role = msg.get("role").and_then(Value::as_str);
        if !matches!(role, Some("tool" | "developer")) {
            break;
        }
        if idx >= already_delivered && role == Some("developer") {
            if let Some(text) = msg.get("content").and_then(Value::as_str) {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    notes.push(trimmed.to_owned());
                }
            }
        }
    }
    notes.reverse();
    notes
}

fn elapsed_ms(since: Instant) -> u64 {
    u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn transport_error(message: String) -> ProviderError {
    ProviderError::Transport {
        safe_to_retry: false,
        message,
    }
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
    }
}
