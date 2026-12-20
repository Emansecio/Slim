//! One `agy acp` subprocess, shared by every ACP session of an account that
//! uses the same MCP tool set. Demultiplexes JSON-RPC responses by request id,
//! `session/update` notifications by session id, and bridge tool calls by the
//! session `agy` stamps on each `tools/call`.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot};

use crate::provider::acp;
use super::credentials::agy_credential_env;
use super::mcp_bridge::{McpBridge, McpToolDefinition, McpToolOutput, ParkedToolCall};

pub(super) const AGENT_NAME: &str = "bridge";
const RPC_TIMEOUT: Duration = Duration::from_secs(60);
const EXITED: &str = "Antigravity CLI subprocess exited unexpectedly";

/// A JSON-RPC result, or the error message `agy` answered with.
pub(super) type RpcResult = Result<Value, String>;

/// Routed `session/update` payload: hot streaming text/thought chunks bypass
/// full `serde_json::Value` DOM construction in `read_loop`.
#[derive(Debug, PartialEq)]
pub(super) enum SessionUpdateEvent {
    AgentMessageChunk(String),
    AgentThoughtChunk(String),
    Other(Value),
}

impl From<Value> for SessionUpdateEvent {
    fn from(value: Value) -> Self {
        Self::Other(value)
    }
}

/// Receiving ends of one session's traffic.
pub(super) struct SessionStreams {
    /// `update` payloads of the session's `session/update` notifications.
    pub updates: mpsc::UnboundedReceiver<SessionUpdateEvent>,
    pub calls: mpsc::UnboundedReceiver<ParkedToolCall>,
}

struct SessionRoute {
    updates: mpsc::UnboundedSender<SessionUpdateEvent>,
    calls: mpsc::UnboundedSender<ParkedToolCall>,
    /// A prompted session depends on the tool set the process advertises.
    prompted: bool,
    /// Ephemeral or `forbid_tools` no-tool sessions share an existing warm
    /// process without ever executing tools on it.
    tools_disabled: bool,
    /// When a session shares a server advertising a superset of its tools
    /// (e.g. a subagent reusing its parent's warm `agy` process), reject any
    /// tool call outside this allowlist.
    allowed_tools: Option<HashSet<String>>,
}

#[derive(Default)]
struct Routes {
    responses: HashMap<u64, oneshot::Sender<RpcResult>>,
    sessions: HashMap<String, SessionRoute>,
    exited: bool,
}

fn tool_schema_digest(tool: &McpToolDefinition) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    tool.name.hash(&mut h);
    tool.description.hash(&mut h);
    let mut jh = crate::provider::Fnv1a64::new();
    crate::provider::canonical_json_hash(&tool.input_schema, &mut jh);
    jh.finish().hash(&mut h);
    h.finish()
}

fn tool_schema_map(tools: &[McpToolDefinition]) -> HashMap<String, u64> {
    tools
        .iter()
        .map(|t| (t.name.clone(), tool_schema_digest(t)))
        .collect()
}

pub(super) struct AttachPendingGuard {
    server: Arc<AgyServer>,
}

impl Drop for AttachPendingGuard {
    fn drop(&mut self) {
        self.server.pending_attaches.fetch_sub(1, Ordering::SeqCst);
    }
}

pub(super) struct ToolSwapGuard {
    server: Arc<AgyServer>,
}

impl Drop for ToolSwapGuard {
    fn drop(&mut self) {
        self.server.tools_swapping.fetch_sub(1, Ordering::SeqCst);
    }
}

struct ResponseCleanupGuard {
    routes: Arc<Mutex<Routes>>,
    id: u64,
    armed: bool,
}

impl Drop for ResponseCleanupGuard {
    fn drop(&mut self) {
        if self.armed {
            lock(&self.routes).responses.remove(&self.id);
        }
    }
}

pub(super) struct AgyServer {
    pub account_key: String,
    /// Version of the credential staged when the process started.
    pub credential_version: String,
    tools_key: Mutex<String>,
    advertised_tools: Mutex<HashMap<String, u64>>,
    advertised_models: Mutex<Option<Vec<String>>>,
    bridge: McpBridge,
    /// Lines for the subprocess' stdin. A dedicated task writes them, so a
    /// caller dropped mid-turn can never leave half a message on the pipe.
    outbox: mpsc::UnboundedSender<String>,
    routes: Arc<Mutex<Routes>>,
    next_id: AtomicU64,
    /// Active sessions attaching/opening on this server; blocks concurrent
    /// `set_tools` swaps without holding the global `ATTACHING` mutex across
    /// `session/new`.
    pending_attaches: AtomicUsize,
    /// Active `set_tools` transitions; blocks lock-free `attach` fast paths from
    /// reusing this server mid-swap (`AG-1`).
    tools_swapping: AtomicUsize,
    /// Set once this `agy` process is observed dispatching announced MCP calls
    /// strictly serially, letting subsequent batches skip coalesce waits.
    serial_mcp_dispatch: AtomicBool,
    /// Last time a session was opened, closed, or prompted here.
    last_session_change: Mutex<Instant>,
    stderr_tail: Arc<Mutex<String>>,
    stderr_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    write_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    read_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    route_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    #[cfg(unix)]
    pgid: Mutex<Option<i32>>,
    child: Mutex<Option<Child>>,
}

impl AgyServer {
    fn abort_tasks(&self) {
        for slot in [
            &self.write_task,
            &self.read_task,
            &self.route_task,
            &self.stderr_task,
        ] {
            if let Some(task) = lock(slot).take() {
                task.abort();
            }
        }
    }

    pub async fn shutdown_now(&self) {
        {
            let mut routes = lock(&self.routes);
            routes.exited = true;
            routes.responses.clear();
            routes.sessions.clear();
        }
        self.bridge.close();
        #[cfg(unix)]
        let pgid = lock(&self.pgid).take();
        #[cfg(unix)]
        if let Some(pgid) = pgid {
            let _ = crate::process::terminate_process_tree(pgid as u32);
        }
        let child = lock(&self.child).take();
        if let Some(mut c) = child {
            let _ = c.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(2), c.wait()).await;
        }
        #[cfg(unix)]
        if let Some(pgid) = pgid {
            crate::process::live_groups::unregister(pgid);
        }
        self.abort_tasks();
    }
}

impl Drop for AgyServer {
    fn drop(&mut self) {
        self.bridge.close();
        #[cfg(unix)]
        let pgid = lock(&self.pgid).take();
        #[cfg(unix)]
        if let Some(pgid) = pgid {
            let _ = crate::process::terminate_process_tree(pgid as u32);
        }
        if let Some(mut child) = lock(&self.child).take() {
            let _ = child.start_kill();
        }
        #[cfg(unix)]
        if let Some(pgid) = pgid {
            crate::process::live_groups::unregister(pgid);
        }
        self.abort_tasks();
    }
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

impl AgyServer {
    /// Spawns `agy acp` advertising `tools` and completes the ACP handshake.
    pub async fn spawn(
        binary: &Path,
        gemini_dir: &Path,
        cwd: &Path,
        account_key: String,
        credential_version: String,
        tools: Vec<McpToolDefinition>,
        tools_key: String,
    ) -> Result<Arc<Self>, String> {
        if !has_nc_on_path() {
            return Err(
                "Antigravity CLI requires `nc` (netcat) on PATH for the MCP tool bridge".into(),
            );
        }
        let home_dir = gemini_dir.join("home");
        let mk_home = home_dir.clone();
        tokio::task::spawn_blocking(move || -> Result<(), String> {
            std::fs::create_dir_all(&mk_home)
                .map_err(|e| format!("Failed to create isolated agy HOME: {e}"))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&mk_home, std::fs::Permissions::from_mode(0o700));
            }
            Ok(())
        })
        .await
        .map_err(|e| format!("agy isolated HOME task failed: {e}"))??;

        let advertised_tools = tool_schema_map(&tools);
        let (call_tx, call_rx) = mpsc::unbounded_channel();
        let bridge = McpBridge::start(tools, call_tx).await?;
        let mut cmd = Command::new(binary);
        cmd.args([
            "acp",
            "--agent",
            AGENT_NAME,
            "--gemini-dir",
            &gemini_dir.display().to_string(),
            "--app-data-dir",
            "antigravity-cli",
            "--ide-mcp-port",
            &bridge.port().to_string(),
            "--dangerously-skip-permissions",
            "--disable-telemetry",
            "--include-default-customizations=false",
        ]);
        #[cfg(unix)]
        cmd.args(["--log-file", "/dev/null"]);
        cmd.current_dir(cwd)
            .env("HOME", &home_dir)
            .env("XDG_CONFIG_HOME", home_dir.join(".config"))
            .env("XDG_DATA_HOME", home_dir.join(".local/share"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        cmd.env("USERPROFILE", &home_dir);
        for (k, v) in agy_credential_env() {
            cmd.env(k, v);
        }
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed to spawn agy acp ({}): {e}", binary.display()))?;
        #[cfg(unix)]
        let mut pgid_guard = {
            let pgid = child.id().map(|id| id as i32);
            if let Some(pgid) = pgid {
                crate::process::live_groups::register(pgid);
            }
            LiveGroupGuard(pgid)
        };
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "agy acp stdin unavailable".to_owned())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "agy acp stdout unavailable".to_owned())?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "agy acp stderr unavailable".to_owned())?;

        let routes = Arc::new(Mutex::new(Routes::default()));
        let (outbox, outbox_rx) = mpsc::unbounded_channel();
        let (stderr_tail, stderr_task) = acp::spawn_stderr_tail(stderr);
        let write_task = tokio::spawn(acp::write_loop(stdin, outbox_rx));
        let read_task = tokio::spawn(read_loop(stdout, Arc::clone(&routes), outbox.clone()));
        let route_task = tokio::spawn(route_tool_calls(call_rx, Arc::clone(&routes)));
        #[cfg(unix)]
        let pgid = pgid_guard.0.take();

        let server = Arc::new(Self {
            account_key,
            credential_version,
            tools_key: Mutex::new(tools_key),
            advertised_tools: Mutex::new(advertised_tools),
            advertised_models: Mutex::new(None),
            bridge,
            outbox,
            routes,
            next_id: AtomicU64::new(1),
            pending_attaches: AtomicUsize::new(0),
            tools_swapping: AtomicUsize::new(0),
            serial_mcp_dispatch: AtomicBool::new(false),
            last_session_change: Mutex::new(Instant::now()),
            stderr_tail,
            stderr_task: Mutex::new(Some(stderr_task)),
            write_task: Mutex::new(Some(write_task)),
            read_task: Mutex::new(Some(read_task)),
            route_task: Mutex::new(Some(route_task)),
            #[cfg(unix)]
            pgid: Mutex::new(pgid),
            child: Mutex::new(Some(child)),
        });
        server
            .rpc(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": {},
                    "clientInfo": { "name": "slim", "version": env!("CARGO_PKG_VERSION") },
                }),
            )
            .await?;
        Ok(server)
    }

    pub fn is_alive(&self) -> bool {
        !lock(&self.routes).exited
    }

    pub(super) fn stderr_tail(&self) -> &Mutex<String> {
        &self.stderr_tail
    }

    pub(super) fn with_stderr(&self, msg: String) -> String {
        acp::append_stderr_tail(msg, &self.stderr_tail)
    }

    pub fn tools_key(&self) -> String {
        lock(&self.tools_key).clone()
    }

    pub fn advertised_models(&self) -> Option<Vec<String>> {
        lock(&self.advertised_models).clone()
    }

    pub fn set_advertised_models(&self, models: Vec<String>) {
        if !models.is_empty() {
            *lock(&self.advertised_models) = Some(models);
        }
    }

    /// Swaps the advertised tools in place and briefly awaits `agy`'s `tools/list`
    /// re-fetch so the next `session/prompt` sees the updated tool schemas.
    pub async fn set_tools(&self, tools: Vec<McpToolDefinition>, tools_key: String) {
        let map = tool_schema_map(&tools);
        self.bridge
            .update_tools_and_sync(tools, Duration::from_millis(150))
            .await;
        *lock(&self.advertised_tools) = map;
        *lock(&self.tools_key) = tools_key;
    }

    /// Whether every tool in `requested` is already advertised by this process
    /// with an identical input schema (e.g. a subagent reusing its parent's
    /// warm `agy` process without cold-spawning a second subprocess).
    pub fn advertises_superset(&self, requested: &[McpToolDefinition]) -> bool {
        if requested.is_empty() {
            return true;
        }
        let requested_digests: Vec<(&str, u64)> = requested
            .iter()
            .map(|t| (t.name.as_str(), tool_schema_digest(t)))
            .collect();
        let advertised = lock(&self.advertised_tools);
        if advertised.len() < requested_digests.len() {
            return false;
        }
        requested_digests
            .iter()
            .all(|(name, digest)| advertised.get(*name) == Some(digest))
    }

    pub fn begin_attach(self: &Arc<Self>) -> AttachPendingGuard {
        self.pending_attaches.fetch_add(1, Ordering::SeqCst);
        AttachPendingGuard {
            server: Arc::clone(self),
        }
    }

    pub fn is_swapping_tools(&self) -> bool {
        self.tools_swapping.load(Ordering::SeqCst) > 0
    }

    pub fn try_begin_tool_swap(
        self: &Arc<Self>,
        own_session: Option<&str>,
    ) -> Option<ToolSwapGuard> {
        self.tools_swapping.fetch_add(1, Ordering::SeqCst);
        let guard = ToolSwapGuard {
            server: Arc::clone(self),
        };
        if self.serves_only(own_session) {
            Some(guard)
        } else {
            None
        }
    }

    pub fn serial_dispatch_flag(&self) -> &AtomicBool {
        &self.serial_mcp_dispatch
    }

    /// Sends a request and returns the channel its response arrives on.
    pub fn request(
        &self,
        method: &str,
        params: Value,
    ) -> Result<oneshot::Receiver<RpcResult>, String> {
        self.request_with_id(method, params).map(|(_, rx)| rx)
    }

    fn request_with_id(
        &self,
        method: &str,
        params: Value,
    ) -> Result<(u64, oneshot::Receiver<RpcResult>), String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut routes = lock(&self.routes);
            if routes.exited {
                return Err(self.with_stderr(EXITED.into()));
            }
            routes.responses.insert(id, tx);
        }
        let sent = self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        if let Err(error) = sent {
            lock(&self.routes).responses.remove(&id);
            return Err(error);
        }
        Ok((id, rx))
    }

    /// Sends a request and waits up to `timeout` for its response, removing any
    /// timed-out or cancelled entry from `routes.responses`.
    pub async fn rpc_with_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        let (id, response) = self.request_with_id(method, params)?;
        let mut cleanup = ResponseCleanupGuard {
            routes: Arc::clone(&self.routes),
            id,
            armed: true,
        };
        let outcome = match tokio::time::timeout(timeout, response).await {
            Ok(Ok(result)) => {
                result.map_err(|message| format!("agy acp `{method}` failed: {message}"))
            }
            Ok(Err(_)) => Err(self.with_stderr(format!("agy acp exited during `{method}`"))),
            Err(_) => Err(format!("agy acp `{method}` timed out")),
        };
        cleanup.armed = false;
        lock(&self.routes).responses.remove(&id);
        outcome
    }

    /// Sends a request and waits for its response, removing any timed-out or
    /// cancelled entry from `routes.responses`.
    pub async fn rpc(&self, method: &str, params: Value) -> Result<Value, String> {
        self.rpc_with_timeout(method, params, RPC_TIMEOUT).await
    }

    pub fn notify(&self, method: &str, params: Value) {
        let _ = self.send(&json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    fn send(&self, message: &Value) -> Result<(), String> {
        let mut line = message.to_string();
        line.push('\n');
        self.outbox.send(line).map_err(|_| self.with_stderr(EXITED.to_owned()))
    }

    /// Starts routing the session's updates and tool calls to the returned streams.
    pub fn open_session(&self, session_id: &str) -> SessionStreams {
        self.open_session_with_options(session_id, false)
    }

    pub fn open_session_with_options(
        &self,
        session_id: &str,
        tools_disabled: bool,
    ) -> SessionStreams {
        self.open_session_with_policy(session_id, tools_disabled, None)
    }

    pub fn open_session_with_policy(
        &self,
        session_id: &str,
        tools_disabled: bool,
        allowed_tools: Option<HashSet<String>>,
    ) -> SessionStreams {
        let (updates_tx, updates) = mpsc::unbounded_channel();
        let (calls_tx, calls) = mpsc::unbounded_channel();
        lock(&self.routes).sessions.insert(
            session_id.to_owned(),
            SessionRoute {
                updates: updates_tx,
                calls: calls_tx,
                prompted: false,
                tools_disabled,
                allowed_tools,
            },
        );
        *lock(&self.last_session_change) = Instant::now();
        SessionStreams { updates, calls }
    }

    pub fn set_session_tool_policy(
        &self,
        session_id: &str,
        tools_disabled: bool,
        allowed_tools: Option<HashSet<String>>,
    ) {
        if let Some(route) = lock(&self.routes).sessions.get_mut(session_id) {
            route.tools_disabled = tools_disabled;
            route.allowed_tools = allowed_tools;
        }
    }

    /// Stops routing the session and closes it in `agy`. Idempotent.
    pub fn close_session(&self, session_id: &str) {
        self.close_session_with_touch(session_id, true);
    }

    /// Stops routing an idle/evicted session without resetting `last_session_change`.
    pub fn close_idle_session(&self, session_id: &str) {
        self.close_session_with_touch(session_id, false);
    }

    fn close_session_with_touch(&self, session_id: &str, touch: bool) {
        if lock(&self.routes).sessions.remove(session_id).is_none() {
            return;
        }
        if touch {
            *lock(&self.last_session_change) = Instant::now();
        }
        // Best effort: fire-and-forget request without inserting an unawaited
        // oneshot into `routes.responses`.
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let _ = self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/close",
            "params": { "sessionId": session_id },
        }));
    }

    pub fn mark_prompted(&self, session_id: &str) {
        if let Some(route) = lock(&self.routes).sessions.get_mut(session_id) {
            route.prompted = true;
        }
        *lock(&self.last_session_change) = Instant::now();
    }

    /// Whether no prompted session other than `session_id` depends on the
    /// advertised tools, so they can be swapped in place.
    pub fn serves_only(&self, session_id: Option<&str>) -> bool {
        if self.pending_attaches.load(Ordering::SeqCst) > 0 {
            return false;
        }
        lock(&self.routes).sessions.iter().all(|(id, route)| {
            !route.prompted || route.tools_disabled || Some(id.as_str()) == session_id
        })
    }

    /// Whether the process has hosted no session for at least `idle`.
    pub fn unused_for(&self, idle: Duration) -> bool {
        self.pending_attaches.load(Ordering::SeqCst) == 0
            && lock(&self.routes).sessions.is_empty()
            && lock(&self.last_session_change).elapsed() >= idle
    }
}

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(serde::Deserialize)]
struct HotSessionUpdateNotification<'a> {
    #[serde(default)]
    method: Option<&'a str>,
    #[serde(default)]
    id: Option<serde::de::IgnoredAny>,
    #[serde(default)]
    params: Option<HotUpdateParams<'a>>,
}

#[derive(serde::Deserialize)]
struct HotUpdateParams<'a> {
    #[serde(rename = "sessionId")]
    session_id: &'a str,
    update: HotUpdatePayload<'a>,
}

#[derive(serde::Deserialize)]
struct HotUpdatePayload<'a> {
    #[serde(rename = "sessionUpdate")]
    session_update: &'a str,
    #[serde(default)]
    content: Option<HotTextContent>,
    #[serde(default)]
    text: Option<String>,
}

#[derive(serde::Deserialize)]
struct HotTextContent {
    #[serde(default)]
    text: Option<String>,
}

/// Typed borrowed fast path for `session/update` `agent_message_chunk` and
/// `agent_thought_chunk` notifications, avoiding full `serde_json::Value` DOM
/// allocation on every streamed token. Returns `false` to fall back to DOM.
fn try_route_hot_update(routes: &Mutex<Routes>, line: &str) -> bool {
    let Ok(notif) = serde_json::from_str::<HotSessionUpdateNotification<'_>>(line) else {
        return false;
    };
    if notif.method != Some("session/update") || notif.id.is_some() {
        return false;
    }
    let Some(params) = notif.params else {
        return false;
    };
    let text = params
        .update
        .content
        .and_then(|c| c.text)
        .or(params.update.text)
        .unwrap_or_default();
    let event = match params.update.session_update {
        "agent_message_chunk" => SessionUpdateEvent::AgentMessageChunk(text),
        "agent_thought_chunk" => SessionUpdateEvent::AgentThoughtChunk(text),
        _ => return false,
    };
    let routes = lock(routes);
    if let Some(route) = routes.sessions.get(params.session_id) {
        let _ = route.updates.send(event);
    }
    true
}

async fn read_loop(
    stdout: ChildStdout,
    routes: Arc<Mutex<Routes>>,
    outbox: mpsc::UnboundedSender<String>,
) {
    let mut lines = BufReader::with_capacity(64 * 1024, stdout).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if (line.contains("agent_message_chunk") || line.contains("agent_thought_chunk"))
            && try_route_hot_update(&routes, &line)
        {
            continue;
        }
        let Ok(mut message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let method = message
            .get("method")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let id = message.get("id").cloned();
        match (method.as_deref(), id) {
            (Some(method), Some(id)) => {
                let _ = outbox.send(server_request_reply(&id, method));
            }
            (Some("session/update"), None) => route_update(&routes, &mut message),
            (None, Some(id)) => {
                let reply = id
                    .as_u64()
                    .and_then(|id| lock(&routes).responses.remove(&id));
                if let Some(reply) = reply {
                    let _ = reply.send(response_result(&mut message));
                }
            }
            _ => {}
        }
    }
    // Dropping the senders fails every pending request and open session.
    let mut routes = lock(&routes);
    routes.exited = true;
    routes.responses.clear();
    routes.sessions.clear();
}

fn response_result(message: &mut Value) -> RpcResult {
    acp::response_result(message, "ACP error")
}

fn route_update(routes: &Mutex<Routes>, message: &mut Value) {
    let Some(params) = message.get_mut("params") else {
        return;
    };
    let routes = lock(routes);
    let Some(route) = params
        .get("sessionId")
        .and_then(Value::as_str)
        .and_then(|id| routes.sessions.get(id))
    else {
        return;
    };
    let update = match params.get_mut("update") {
        Some(update) => update.take(),
        None => params.take(),
    };
    let _ = route.updates.send(SessionUpdateEvent::Other(update));
}

/// `agy` never needs the host's permission (`--dangerously-skip-permissions`),
/// and Slim implements no other client-side ACP method.
fn server_request_reply(id: &Value, method: &str) -> String {
    if method == "session/request_permission" {
        acp::permission_cancelled_reply(id)
    } else {
        acp::unsupported_method_reply(id, format!("Unsupported method: {method}"))
    }
}

async fn route_tool_calls(
    mut calls: mpsc::UnboundedReceiver<ParkedToolCall>,
    routes: Arc<Mutex<Routes>>,
) {
    while let Some(call) = calls.recv().await {
        let routes = lock(&routes);
        if let Some(id) = call.session_id.as_deref() {
            if let Some(route) = routes.sessions.get(id) {
                if !route.prompted {
                    let _ = call.reply.send(McpToolOutput::text(
                        "Session is not prompted.",
                        true,
                    ));
                    continue;
                }
            }
        }
        // A call with no route is dropped: the bridge answers it as cancelled.
        if let Some(route) = session_route(&routes.sessions, call.session_id.as_deref()) {
            if route.tools_disabled {
                let _ = call.reply.send(McpToolOutput::text(
                    "Tools are disabled for this request.",
                    true,
                ));
            } else if route
                .allowed_tools
                .as_ref()
                .is_some_and(|allowed| !allowed.contains(&call.name))
            {
                let _ = call.reply.send(McpToolOutput::text(
                    "Tool is not enabled for this session.",
                    true,
                ));
            } else {
                let _ = route.calls.send(call);
            }
        }
    }
}

/// The session a tool call belongs to. Never routes to an unprompted session;
/// a call `agy` did not stamp is only unambiguous while the process hosts a
/// single prompted tool-enabled session alongside unprompted spares/probes.
fn session_route<'a>(
    sessions: &'a HashMap<String, SessionRoute>,
    session_id: Option<&str>,
) -> Option<&'a SessionRoute> {
    match session_id {
        Some(id) => sessions.get(id).filter(|route| route.prompted),
        None => {
            let mut active = sessions
                .values()
                .filter(|route| route.prompted && !route.tools_disabled);
            match (active.next(), active.next()) {
                (Some(sole), None) => Some(sole),
                _ => None,
            }
        }
    }
}

fn has_nc_on_path() -> bool {
    static HAS_NC: OnceLock<bool> = OnceLock::new();
    *HAS_NC.get_or_init(|| {
        let Some(paths) = std::env::var_os("PATH") else {
            return Path::new("/usr/bin/nc").is_file();
        };
        std::env::split_paths(&paths).any(|dir| dir.join("nc").is_file())
    })
}

#[cfg(test)]
pub(super) async fn test_dummy_server() -> (Arc<AgyServer>, mpsc::UnboundedReceiver<String>) {
    let routes = Arc::new(Mutex::new(Routes::default()));
    let (outbox, outbox_rx) = mpsc::unbounded_channel();
    let bridge = McpBridge::start(Vec::new(), mpsc::unbounded_channel().0)
        .await
        .unwrap();
    let child = tokio::process::Command::new("sh")
        .args(["-c", "sleep 5"])
        .spawn()
        .unwrap();
    let server = Arc::new(AgyServer {
        account_key: "acct".into(),
        credential_version: "v1".into(),
        tools_key: Mutex::new("k".into()),
        advertised_tools: Mutex::new(HashMap::new()),
        advertised_models: Mutex::new(None),
        bridge,
        outbox,
        routes,
        next_id: AtomicU64::new(1),
        pending_attaches: AtomicUsize::new(0),
        tools_swapping: AtomicUsize::new(0),
        serial_mcp_dispatch: AtomicBool::new(false),
        last_session_change: Mutex::new(Instant::now()),
        stderr_tail: Arc::new(Mutex::new(String::new())),
        stderr_task: Mutex::new(None),
        write_task: Mutex::new(None),
        read_task: Mutex::new(None),
        route_task: Mutex::new(None),
        #[cfg(unix)]
        pgid: Mutex::new(None),
        child: Mutex::new(Some(child)),
    });
    (server, outbox_rx)
}

#[cfg(test)]
impl AgyServer {
    pub(super) fn backdate_last_session_change_for_test(&self, age: Duration) {
        *lock(&self.last_session_change) = Instant::now() - age;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route() -> (SessionRoute, mpsc::UnboundedReceiver<ParkedToolCall>) {
        let (updates, _) = mpsc::unbounded_channel();
        let (calls, calls_rx) = mpsc::unbounded_channel();
        (
            SessionRoute {
                updates,
                calls,
                prompted: true,
                tools_disabled: false,
                allowed_tools: None,
            },
            calls_rx,
        )
    }

    fn call(session_id: Option<&str>) -> ParkedToolCall {
        ParkedToolCall {
            session_id: session_id.map(str::to_owned),
            call_id: "call".into(),
            name: "read".into(),
            arguments: json!({}),
            reply: oneshot::channel().0,
        }
    }

    #[test]
    fn tool_calls_reach_the_session_agy_stamped_on_them() {
        let (parent, mut parent_calls) = route();
        let (subagent, mut subagent_calls) = route();
        let mut sessions = HashMap::from([("parent".to_owned(), parent)]);

        // A lone session also receives calls that carry no stamp.
        let lone = call(None);
        session_route(&sessions, lone.session_id.as_deref())
            .expect("single session")
            .calls
            .send(lone)
            .ok();
        assert!(parent_calls.try_recv().is_ok());

        sessions.insert("subagent".to_owned(), subagent);
        let stamped = call(Some("subagent"));
        session_route(&sessions, stamped.session_id.as_deref())
            .expect("stamped session")
            .calls
            .send(stamped)
            .ok();
        assert!(subagent_calls.try_recv().is_ok());
        assert!(parent_calls.try_recv().is_err());

        assert!(session_route(&sessions, None).is_none());
        assert!(session_route(&sessions, Some("closed")).is_none());
    }

    #[test]
    fn responses_surface_the_result_or_the_error_message() {
        let mut ok = json!({ "id": 1, "result": { "stopReason": "end_turn" } });
        assert_eq!(
            response_result(&mut ok),
            Ok(json!({ "stopReason": "end_turn" }))
        );
        let mut failed =
            json!({ "id": 2, "error": { "code": -32602, "message": "Session not found" } });
        assert_eq!(
            response_result(&mut failed),
            Err("Session not found".into())
        );
    }

    #[test]
    fn updates_are_routed_by_session_id() {
        let (updates, mut updates_rx) = mpsc::unbounded_channel();
        let (calls, _) = mpsc::unbounded_channel();
        let routes = Mutex::new(Routes::default());
        lock(&routes).sessions.insert(
            "a".into(),
            SessionRoute {
                updates,
                calls,
                prompted: false,
                tools_disabled: false,
                allowed_tools: None,
            },
        );
        let mut other =
            json!({ "params": { "sessionId": "b", "update": { "sessionUpdate": "x" } } });
        route_update(&routes, &mut other);
        assert!(updates_rx.try_recv().is_err());
        let mut own = json!({ "params": { "sessionId": "a", "update": { "sessionUpdate": "y" } } });
        route_update(&routes, &mut own);
        assert_eq!(
            updates_rx.try_recv().ok(),
            Some(SessionUpdateEvent::Other(json!({ "sessionUpdate": "y" })))
        );
    }

    #[test]
    fn hot_update_fast_path_routes_message_and_thought_chunks_and_falls_back_otherwise() {
        let (updates, mut updates_rx) = mpsc::unbounded_channel();
        let (calls, _) = mpsc::unbounded_channel();
        let routes = Mutex::new(Routes::default());
        lock(&routes).sessions.insert(
            "sess-1".into(),
            SessionRoute {
                updates,
                calls,
                prompted: false,
                tools_disabled: false,
                allowed_tools: None,
            },
        );
        let msg_line = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hello\n\"world\""}}}}"#;
        assert!(try_route_hot_update(&routes, msg_line));
        assert_eq!(
            updates_rx.try_recv().ok(),
            Some(SessionUpdateEvent::AgentMessageChunk(
                "hello\n\"world\"".into()
            ))
        );

        let thought_line = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-1","update":{"sessionUpdate":"agent_thought_chunk","text":"thinking..."}}}"#;
        assert!(try_route_hot_update(&routes, thought_line));
        assert_eq!(
            updates_rx.try_recv().ok(),
            Some(SessionUpdateEvent::AgentThoughtChunk("thinking...".into()))
        );

        // Server request with an `id` or non-chunk update must fall back to DOM path.
        let with_id = r#"{"jsonrpc":"2.0","id":7,"method":"session/update","params":{"sessionId":"sess-1","update":{"sessionUpdate":"agent_message_chunk","text":"x"}}}"#;
        assert!(!try_route_hot_update(&routes, with_id));
        let usage_line = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-1","update":{"sessionUpdate":"usage_update","used":10}}}"#;
        assert!(!try_route_hot_update(&routes, usage_line));
        assert!(updates_rx.try_recv().is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tools_disabled_session_rejects_calls_immediately() {
        let (updates, _) = mpsc::unbounded_channel();
        let (calls, mut calls_rx) = mpsc::unbounded_channel();
        let routes = Arc::new(Mutex::new(Routes::default()));
        lock(&routes).sessions.insert(
            "ephemeral-title".into(),
            SessionRoute {
                updates,
                calls,
                prompted: true,
                tools_disabled: true,
                allowed_tools: None,
            },
        );
        let (call_tx, call_rx) = mpsc::unbounded_channel();
        let router = tokio::spawn(route_tool_calls(call_rx, Arc::clone(&routes)));
        let (reply_tx, reply_rx) = oneshot::channel();
        call_tx
            .send(ParkedToolCall {
                session_id: Some("ephemeral-title".into()),
                call_id: "c1".into(),
                name: "read".into(),
                arguments: json!({}),
                reply: reply_tx,
            })
            .unwrap();
        let out = reply_rx.await.unwrap();
        assert!(out.is_error);
        assert!(calls_rx.try_recv().is_err());
        drop(call_tx);
        let _ = router.await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn allowed_tools_policy_rejects_disallowed_tool_while_forwarding_allowed() {
        let (updates, _) = mpsc::unbounded_channel();
        let (calls, mut calls_rx) = mpsc::unbounded_channel();
        let routes = Arc::new(Mutex::new(Routes::default()));
        lock(&routes).sessions.insert(
            "subagent-1".into(),
            SessionRoute {
                updates,
                calls,
                prompted: true,
                tools_disabled: false,
                allowed_tools: Some(HashSet::from(["read".to_owned()])),
            },
        );
        let (call_tx, call_rx) = mpsc::unbounded_channel();
        let router = tokio::spawn(route_tool_calls(call_rx, Arc::clone(&routes)));

        // Disallowed `subagent` call is rejected immediately without reaching the session stream.
        let (deny_tx, deny_rx) = oneshot::channel();
        call_tx
            .send(ParkedToolCall {
                session_id: Some("subagent-1".into()),
                call_id: "c-deny".into(),
                name: "subagent".into(),
                arguments: json!({}),
                reply: deny_tx,
            })
            .unwrap();
        let out = deny_rx.await.unwrap();
        assert!(out.is_error);
        assert!(calls_rx.try_recv().is_err());

        // Allowed `read` call is forwarded to the session stream.
        let (allow_tx, _allow_rx) = oneshot::channel();
        call_tx
            .send(ParkedToolCall {
                session_id: Some("subagent-1".into()),
                call_id: "c-allow".into(),
                name: "read".into(),
                arguments: json!({ "path": "a.rs" }),
                reply: allow_tx,
            })
            .unwrap();
        let forwarded = calls_rx.recv().await.expect("allowed call forwarded");
        assert_eq!(forwarded.call_id, "c-allow");
        assert_eq!(forwarded.name, "read");

        drop(call_tx);
        let _ = router.await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancelled_rpc_and_close_session_do_not_leak_response_entries() {
        let (server, mut outbox_rx) = test_dummy_server().await;
        let _streams = server.open_session("sess-1");
        let routes = &server.routes;
        // Dropping an in-flight rpc future must remove its response slot.
        let fut = server.rpc("session/load", json!({}));
        let _ = tokio::time::timeout(Duration::from_millis(5), fut).await;
        assert!(lock(routes).responses.is_empty());

        // `close_session` sends session/close without registering a oneshot response.
        server.close_session("sess-1");
        assert!(lock(routes).responses.is_empty());
        assert!(outbox_rx.try_recv().is_ok());
    }

    #[test]
    fn unstamped_session_route_ignores_unprompted_spares_and_fails_closed_when_ambiguous() {
        let mut sessions = HashMap::new();
        let (u1, _) = mpsc::unbounded_channel();
        let (c1, _) = mpsc::unbounded_channel();
        let (u2, _) = mpsc::unbounded_channel();
        let (c2, _) = mpsc::unbounded_channel();
        sessions.insert(
            "active-chat".into(),
            SessionRoute {
                updates: u1,
                calls: c1,
                prompted: true,
                tools_disabled: false,
                allowed_tools: None,
            },
        );
        sessions.insert(
            "warm-spare".into(),
            SessionRoute {
                updates: u2,
                calls: c2,
                prompted: false,
                tools_disabled: false,
                allowed_tools: None,
            },
        );
        assert!(session_route(&sessions, None).is_some());

        let (u3, _) = mpsc::unbounded_channel();
        let (c3, _) = mpsc::unbounded_channel();
        sessions.insert(
            "second-chat".into(),
            SessionRoute {
                updates: u3,
                calls: c3,
                prompted: true,
                tools_disabled: false,
                allowed_tools: None,
            },
        );
        assert!(session_route(&sessions, None).is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn unprompted_session_never_receives_tool_calls() {
        let (updates, _) = mpsc::unbounded_channel();
        let (calls, mut calls_rx) = mpsc::unbounded_channel();
        let routes = Arc::new(Mutex::new(Routes::default()));
        lock(&routes).sessions.insert(
            "spare".into(),
            SessionRoute {
                updates,
                calls,
                prompted: false,
                tools_disabled: false,
                allowed_tools: None,
            },
        );
        {
            let guard = lock(&routes);
            assert!(session_route(&guard.sessions, None).is_none());
            assert!(session_route(&guard.sessions, Some("spare")).is_none());
        }

        let (call_tx, call_rx) = mpsc::unbounded_channel();
        let router = tokio::spawn(route_tool_calls(call_rx, Arc::clone(&routes)));
        let (reply_tx, reply_rx) = oneshot::channel();
        call_tx
            .send(ParkedToolCall {
                session_id: Some("spare".into()),
                call_id: "c-unprompted".into(),
                name: "read".into(),
                arguments: json!({}),
                reply: reply_tx,
            })
            .unwrap();
        let out = reply_rx.await.unwrap();
        assert!(out.is_error);
        assert!(calls_rx.try_recv().is_err());

        // Single prompted but tools_disabled session must not match unstamped calls either.
        lock(&routes).sessions.get_mut("spare").unwrap().prompted = true;
        lock(&routes)
            .sessions
            .get_mut("spare")
            .unwrap()
            .tools_disabled = true;
        assert!(session_route(&lock(&routes).sessions, None).is_none());

        drop(call_tx);
        let _ = router.await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn shutdown_kills_grandchild_process_group_and_aborts_tasks() {
        let pid_file = std::env::temp_dir().join(format!(
            "slim-agy-grandchild-{}-{}.pid",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut cmd = tokio::process::Command::new("sh");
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

        let routes = Arc::new(Mutex::new(Routes::default()));
        let (outbox, _outbox_rx) = mpsc::unbounded_channel();
        let bridge = McpBridge::start(Vec::new(), mpsc::unbounded_channel().0)
            .await
            .unwrap();
        let pending_write = tokio::spawn(std::future::pending::<()>());
        let pending_read = tokio::spawn(std::future::pending::<()>());
        let pending_route = tokio::spawn(std::future::pending::<()>());
        let write_abort = pending_write.abort_handle();
        let read_abort = pending_read.abort_handle();
        let route_abort = pending_route.abort_handle();
        let server = AgyServer {
            account_key: "acct".into(),
            credential_version: "v1".into(),
            tools_key: Mutex::new("k".into()),
            advertised_tools: Mutex::new(HashMap::new()),
            advertised_models: Mutex::new(None),
            bridge,
            outbox,
            routes,
            next_id: AtomicU64::new(1),
            pending_attaches: AtomicUsize::new(0),
            tools_swapping: AtomicUsize::new(0),
            serial_mcp_dispatch: AtomicBool::new(false),
            last_session_change: Mutex::new(Instant::now()),
            stderr_tail: Arc::new(Mutex::new(String::new())),
            stderr_task: Mutex::new(None),
            write_task: Mutex::new(Some(pending_write)),
            read_task: Mutex::new(Some(pending_read)),
            route_task: Mutex::new(Some(pending_route)),
            pgid: Mutex::new(Some(pgid)),
            child: Mutex::new(Some(child)),
        };

        server.shutdown_now().await;
        tokio::task::yield_now().await;
        assert!(write_abort.is_finished());
        assert!(read_abort.is_finished());
        assert!(route_abort.is_finished());

        let dead_deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let alive = unsafe { libc::kill(grandchild_pid, 0) } == 0;
            if !alive {
                break;
            }
            assert!(
                Instant::now() < dead_deadline,
                "grandchild process {grandchild_pid} survived AgyServer::shutdown_now"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}
