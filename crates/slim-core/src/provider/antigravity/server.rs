//! One `agy acp` subprocess, shared by every ACP session of an account that
//! uses the same MCP tool set. Demultiplexes JSON-RPC responses by request id,
//! `session/update` notifications by session id, and bridge tool calls by the
//! session `agy` stamps on each `tools/call`.

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot};

use super::credentials::agy_credential_env;
use super::mcp_bridge::{McpBridge, McpToolDefinition, ParkedToolCall};

pub(super) const AGENT_NAME: &str = "bridge";
const RPC_TIMEOUT: Duration = Duration::from_secs(60);
const EXITED: &str = "Antigravity CLI subprocess exited unexpectedly";

/// A JSON-RPC result, or the error message `agy` answered with.
pub(super) type RpcResult = Result<Value, String>;

/// Receiving ends of one session's traffic.
pub(super) struct SessionStreams {
    /// `update` payloads of the session's `session/update` notifications.
    pub updates: mpsc::UnboundedReceiver<Value>,
    pub calls: mpsc::UnboundedReceiver<ParkedToolCall>,
}

struct SessionRoute {
    updates: mpsc::UnboundedSender<Value>,
    calls: mpsc::UnboundedSender<ParkedToolCall>,
    /// A prompted session depends on the tool set the process advertises.
    prompted: bool,
}

#[derive(Default)]
struct Routes {
    responses: HashMap<u64, oneshot::Sender<RpcResult>>,
    sessions: HashMap<String, SessionRoute>,
    exited: bool,
}

pub(super) struct AgyServer {
    pub account_key: String,
    /// Version of the credential staged when the process started.
    pub credential_version: String,
    tools_key: Mutex<String>,
    bridge: McpBridge,
    /// Lines for the subprocess' stdin. A dedicated task writes them, so a
    /// caller dropped mid-turn can never leave half a message on the pipe.
    outbox: mpsc::UnboundedSender<String>,
    routes: Arc<Mutex<Routes>>,
    next_id: AtomicU64,
    /// Last time a session was opened or closed here.
    last_session_change: Mutex<Instant>,
    _child: Child,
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
                "Antigravity CLI precisa de `nc` (netcat) no PATH para a ponte de ferramentas MCP"
                    .into(),
            );
        }
        let (call_tx, call_rx) = mpsc::unbounded_channel();
        let bridge = McpBridge::start(tools, call_tx).await?;
        let mut cmd = Command::new(binary);
        cmd.args([
            "acp",
            "--agent",
            AGENT_NAME,
            "--gemini-dir",
            &gemini_dir.display().to_string(),
            "--ide-mcp-port",
            &bridge.port().to_string(),
            "--dangerously-skip-permissions",
            "--disable-telemetry",
            "--include-default-customizations=false",
        ])
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
        for (k, v) in agy_credential_env() {
            cmd.env(k, v);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed to spawn agy acp ({}): {e}", binary.display()))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "agy acp stdin unavailable".to_owned())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "agy acp stdout unavailable".to_owned())?;

        let routes = Arc::new(Mutex::new(Routes::default()));
        let (outbox, outbox_rx) = mpsc::unbounded_channel();
        tokio::spawn(write_loop(stdin, outbox_rx));
        tokio::spawn(read_loop(stdout, Arc::clone(&routes), outbox.clone()));
        tokio::spawn(route_tool_calls(call_rx, Arc::clone(&routes)));

        let server = Arc::new(Self {
            account_key,
            credential_version,
            tools_key: Mutex::new(tools_key),
            bridge,
            outbox,
            routes,
            next_id: AtomicU64::new(1),
            last_session_change: Mutex::new(Instant::now()),
            _child: child,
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

    pub fn tools_key(&self) -> String {
        lock(&self.tools_key).clone()
    }

    /// Swaps the advertised tools in place; `agy` re-lists them on the
    /// `list_changed` notice, before it builds the next model request.
    pub async fn set_tools(&self, tools: Vec<McpToolDefinition>, tools_key: String) {
        self.bridge.update_tools(tools).await;
        *lock(&self.tools_key) = tools_key;
    }

    /// Sends a request and returns the channel its response arrives on.
    pub fn request(
        &self,
        method: &str,
        params: Value,
    ) -> Result<oneshot::Receiver<RpcResult>, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut routes = lock(&self.routes);
            if routes.exited {
                return Err(EXITED.into());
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
        Ok(rx)
    }

    /// Sends a request and waits for its response.
    pub async fn rpc(&self, method: &str, params: Value) -> Result<Value, String> {
        let response = self.request(method, params)?;
        match tokio::time::timeout(RPC_TIMEOUT, response).await {
            Ok(Ok(result)) => {
                result.map_err(|message| format!("agy acp `{method}` failed: {message}"))
            }
            Ok(Err(_)) => Err(format!("agy acp exited during `{method}`")),
            Err(_) => Err(format!("agy acp `{method}` timed out")),
        }
    }

    pub fn notify(&self, method: &str, params: Value) {
        let _ = self.send(&json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    fn send(&self, message: &Value) -> Result<(), String> {
        let mut line = message.to_string();
        line.push('\n');
        self.outbox.send(line).map_err(|_| EXITED.to_owned())
    }

    /// Starts routing the session's updates and tool calls to the returned streams.
    pub fn open_session(&self, session_id: &str) -> SessionStreams {
        let (updates_tx, updates) = mpsc::unbounded_channel();
        let (calls_tx, calls) = mpsc::unbounded_channel();
        lock(&self.routes).sessions.insert(
            session_id.to_owned(),
            SessionRoute {
                updates: updates_tx,
                calls: calls_tx,
                prompted: false,
            },
        );
        *lock(&self.last_session_change) = Instant::now();
        SessionStreams { updates, calls }
    }

    /// Stops routing the session and closes it in `agy`. Idempotent.
    pub fn close_session(&self, session_id: &str) {
        if lock(&self.routes).sessions.remove(session_id).is_none() {
            return;
        }
        *lock(&self.last_session_change) = Instant::now();
        // Best effort: nobody waits for the response.
        let _ = self.request("session/close", json!({ "sessionId": session_id }));
    }

    pub fn mark_prompted(&self, session_id: &str) {
        if let Some(route) = lock(&self.routes).sessions.get_mut(session_id) {
            route.prompted = true;
        }
    }

    /// Whether no prompted session other than `session_id` depends on the
    /// advertised tools, so they can be swapped in place.
    pub fn serves_only(&self, session_id: Option<&str>) -> bool {
        lock(&self.routes)
            .sessions
            .iter()
            .all(|(id, route)| !route.prompted || Some(id.as_str()) == session_id)
    }

    /// Whether the process has hosted no session for at least `idle`.
    pub fn unused_for(&self, idle: Duration) -> bool {
        lock(&self.routes).sessions.is_empty()
            && lock(&self.last_session_change).elapsed() >= idle
    }
}

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

async fn write_loop(mut stdin: ChildStdin, mut outbox: mpsc::UnboundedReceiver<String>) {
    while let Some(line) = outbox.recv().await {
        if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
            break;
        }
    }
}

async fn read_loop(
    stdout: ChildStdout,
    routes: Arc<Mutex<Routes>>,
    outbox: mpsc::UnboundedSender<String>,
) {
    let mut lines = BufReader::with_capacity(64 * 1024, stdout).lines();
    while let Ok(Some(line)) = lines.next_line().await {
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
    if let Some(error) = message.get("error").filter(|error| !error.is_null()) {
        return Err(error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("ACP error")
            .to_owned());
    }
    Ok(message
        .get_mut("result")
        .map(Value::take)
        .unwrap_or(Value::Null))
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
    let _ = route.updates.send(update);
}

/// `agy` never needs the host's permission (`--dangerously-skip-permissions`),
/// and Slim implements no other client-side ACP method.
fn server_request_reply(id: &Value, method: &str) -> String {
    let mut line = if method == "session/request_permission" {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "outcome": { "outcome": "cancelled" } },
        })
    } else {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("Unsupported method: {method}") },
        })
    }
    .to_string();
    line.push('\n');
    line
}

async fn route_tool_calls(
    mut calls: mpsc::UnboundedReceiver<ParkedToolCall>,
    routes: Arc<Mutex<Routes>>,
) {
    while let Some(call) = calls.recv().await {
        let routes = lock(&routes);
        // A call with no route is dropped: the bridge answers it as cancelled.
        if let Some(route) = session_route(&routes.sessions, call.session_id.as_deref()) {
            let _ = route.calls.send(call);
        }
    }
}

/// The session a tool call belongs to. A call `agy` did not stamp is only
/// unambiguous while the process hosts a single session.
fn session_route<'a>(
    sessions: &'a HashMap<String, SessionRoute>,
    session_id: Option<&str>,
) -> Option<&'a SessionRoute> {
    match session_id {
        Some(id) => sessions.get(id),
        None if sessions.len() == 1 => sessions.values().next(),
        None => None,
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
mod tests {
    use super::*;

    fn route() -> (SessionRoute, mpsc::UnboundedReceiver<ParkedToolCall>) {
        let (updates, _) = mpsc::unbounded_channel();
        let (calls, calls_rx) = mpsc::unbounded_channel();
        (
            SessionRoute {
                updates,
                calls,
                prompted: false,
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
        let mut failed = json!({ "id": 2, "error": { "code": -32602, "message": "Session not found" } });
        assert_eq!(response_result(&mut failed), Err("Session not found".into()));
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
            },
        );
        let mut other = json!({ "params": { "sessionId": "b", "update": { "sessionUpdate": "x" } } });
        route_update(&routes, &mut other);
        assert!(updates_rx.try_recv().is_err());
        let mut own = json!({ "params": { "sessionId": "a", "update": { "sessionUpdate": "y" } } });
        route_update(&routes, &mut own);
        assert_eq!(updates_rx.try_recv().ok(), Some(json!({ "sessionUpdate": "y" })));
    }
}
