//! Loopback NDJSON MCP server for `agy acp --ide-mcp-port`.
//! Advertises Slim's tool definitions once per process and parks each
//! `tools/call` on a `oneshot` until the host supplies the tool result on the
//! next runtime turn. One `agy` process keeps a single connection for all its
//! ACP sessions, so each call carries the session it belongs to.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot, Mutex, Notify, RwLock};

const PROTOCOL_VERSION: &str = "2025-06-18";
/// `tools/call` `_meta` key where `agy` stamps the ACP session that made the call.
const CONVERSATION_ID_META: &str = "antigravity.google/conversation_id";
const MAX_BRIDGE_CONNECTIONS: usize = 8;

fn lock_std<T>(m: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn next_call_id(id: &Value) -> String {
    static GLOBAL_CALL_SEQ: AtomicU64 = AtomicU64::new(1);
    static PROCESS_NONCE: OnceLock<u64> = OnceLock::new();
    let nonce = *PROCESS_NONCE.get_or_init(|| {
        let pid = u64::from(std::process::id());
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0u64, |d| d.as_nanos() as u64);
        (pid << 32) ^ nanos
    });
    let seq = GLOBAL_CALL_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("agy_call_{nonce:x}_{seq}_{}", id_fragment(id))
}

#[derive(Clone, Debug)]
pub struct McpToolDefinition {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum McpContent {
    Text(String),
    Image { media_type: String, data: String },
}

#[derive(Clone, Debug)]
pub struct McpToolOutput {
    pub content: Vec<McpContent>,
    pub is_error: bool,
}

impl McpToolOutput {
    pub fn text(text: impl Into<String>, is_error: bool) -> Self {
        Self {
            content: vec![McpContent::Text(text.into())],
            is_error,
        }
    }

    pub fn text_and_images(
        text: impl Into<String>,
        images: Vec<(String, String)>,
        is_error: bool,
    ) -> Self {
        let text = text.into();
        let mut content = Vec::with_capacity(images.len() + 1);
        if !text.is_empty() || images.is_empty() {
            content.push(McpContent::Text(text));
        }
        for (media_type, data) in images {
            content.push(McpContent::Image { media_type, data });
        }
        Self { content, is_error }
    }
}

pub struct ParkedToolCall {
    /// ACP session that made the call; `None` when `agy` did not stamp one.
    pub session_id: Option<String>,
    pub call_id: String,
    pub name: String,
    pub arguments: Value,
    pub reply: oneshot::Sender<McpToolOutput>,
}

type SharedWriter = Arc<Mutex<tokio::net::tcp::OwnedWriteHalf>>;

pub(crate) struct BridgeToolsState {
    pub(crate) known: HashSet<String>,
    pub(crate) listed_json: Arc<String>,
}

impl BridgeToolsState {
    pub(crate) fn from_definitions(tools: &[McpToolDefinition]) -> Self {
        let mut known = HashSet::with_capacity(tools.len());
        let mut listed = Vec::with_capacity(tools.len());
        for t in tools {
            known.insert(t.name.clone());
            let schema = if t.input_schema.is_object() {
                t.input_schema.clone()
            } else {
                json!({ "type": "object", "properties": {} })
            };
            listed.push(json!({
                "name": t.name,
                "description": t.description,
                "inputSchema": schema,
            }));
        }
        let listed_json = serde_json::to_string(&listed).unwrap_or_else(|_| "[]".to_owned());
        Self {
            known,
            listed_json: Arc::new(listed_json),
        }
    }
}

struct BridgeTasks {
    closed: bool,
    accept: Option<tokio::task::JoinHandle<()>>,
    connections: Vec<tokio::task::JoinHandle<()>>,
    calls: Vec<tokio::task::JoinHandle<()>>,
}

impl Default for BridgeTasks {
    fn default() -> Self {
        Self {
            closed: false,
            accept: None,
            connections: Vec::new(),
            calls: Vec::new(),
        }
    }
}

pub struct McpBridge {
    port: u16,
    shutdown: StdMutex<Option<oneshot::Sender<()>>>,
    tasks: Arc<StdMutex<BridgeTasks>>,
    tools_state: Arc<RwLock<BridgeToolsState>>,
    writers: Arc<Mutex<Vec<Weak<Mutex<tokio::net::tcp::OwnedWriteHalf>>>>>,
    tools_list_count: Arc<AtomicU64>,
    tools_list_notify: Arc<Notify>,
}

impl McpBridge {
    pub async fn start(
        tools: Vec<McpToolDefinition>,
        call_tx: mpsc::UnboundedSender<ParkedToolCall>,
    ) -> Result<Self, String> {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|e| format!("Failed to bind Antigravity MCP bridge: {e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("Failed to read MCP bridge port: {e}"))?
            .port();
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
        let tasks = Arc::new(StdMutex::new(BridgeTasks::default()));
        let tools_state = Arc::new(RwLock::new(BridgeToolsState::from_definitions(&tools)));
        let writers: Arc<Mutex<Vec<Weak<Mutex<tokio::net::tcp::OwnedWriteHalf>>>>> =
            Arc::new(Mutex::new(Vec::new()));
        let tools_list_count = Arc::new(AtomicU64::new(0));
        let tools_list_notify = Arc::new(Notify::new());
        let accept_tasks = Arc::clone(&tasks);
        let accept_tools = Arc::clone(&tools_state);
        let accept_writers = Arc::clone(&writers);
        let accept_list_count = Arc::clone(&tools_list_count);
        let accept_list_notify = Arc::clone(&tools_list_notify);
        let accept_handle = tokio::spawn(async move {
            loop {
                let accept = tokio::select! {
                    _ = &mut shutdown_rx => break,
                    res = listener.accept() => res,
                };
                let Ok((stream, _)) = accept else { break };
                if !stream.peer_addr().is_ok_and(|a| a.ip().is_loopback()) {
                    drop(stream);
                    continue;
                }
                let mut guard = lock_std(&accept_tasks);
                if guard.closed {
                    drop(stream);
                    break;
                }
                guard.connections.retain(|h| !h.is_finished());
                guard.calls.retain(|h| !h.is_finished());
                if guard.connections.len() >= MAX_BRIDGE_CONNECTIONS {
                    drop(stream);
                    continue;
                }
                let conn_tasks = Arc::clone(&accept_tasks);
                let tools_state = Arc::clone(&accept_tools);
                let writers = Arc::clone(&accept_writers);
                let call_tx = call_tx.clone();
                let list_count = Arc::clone(&accept_list_count);
                let list_notify = Arc::clone(&accept_list_notify);
                let conn_handle = tokio::spawn(async move {
                    handle_connection(
                        stream,
                        conn_tasks,
                        tools_state,
                        writers,
                        call_tx,
                        list_count,
                        list_notify,
                    )
                    .await;
                });
                guard.connections.push(conn_handle);
            }
        });
        lock_std(&tasks).accept = Some(accept_handle);
        Ok(Self {
            port,
            shutdown: StdMutex::new(Some(shutdown_tx)),
            tasks,
            tools_state,
            writers,
            tools_list_count,
            tools_list_notify,
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Updates advertised tools in-place and notifies connected MCP clients so a
    /// prewarmed `agy acp` process can adopt the real tool set without restart.
    #[cfg(test)]
    pub async fn update_tools(&self, tools: Vec<McpToolDefinition>) {
        let _ = self.update_tools_inner(tools).await;
    }

    /// Updates advertised tools and, if a client is connected, waits up to `wait`
    /// for it to re-fetch `tools/list` so the next `session/prompt` never races
    /// ahead of `notifications/tools/list_changed`.
    pub async fn update_tools_and_sync(&self, tools: Vec<McpToolDefinition>, wait: Duration) {
        let before = self.tools_list_count.load(Ordering::Acquire);
        let notified = self.tools_list_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let active_count = self.update_tools_inner(tools).await;
        if active_count == 0 || wait.is_zero() {
            return;
        }
        if self.tools_list_count.load(Ordering::Acquire) > before {
            return;
        }
        let _ = tokio::time::timeout(wait, notified).await;
    }

    async fn update_tools_inner(&self, tools: Vec<McpToolDefinition>) -> usize {
        {
            let mut state = self.tools_state.write().await;
            *state = BridgeToolsState::from_definitions(&tools);
        }
        let active: Vec<SharedWriter> = {
            let mut guard = self.writers.lock().await;
            guard.retain(|w| w.strong_count() > 0);
            guard.iter().filter_map(Weak::upgrade).collect()
        };
        if active.is_empty() {
            return 0;
        }
        let notice = json!({
            "jsonrpc": "2.0",
            "method": "notifications/tools/list_changed",
        });
        let count = active.len();
        for writer in active {
            send_json(&writer, &notice).await;
        }
        count
    }

    pub fn close(&self) {
        if let Some(tx) = lock_std(&self.shutdown).take() {
            let _ = tx.send(());
        }
        let mut guard = lock_std(&self.tasks);
        guard.closed = true;
        if let Some(accept) = guard.accept.take() {
            accept.abort();
        }
        for handle in guard.connections.drain(..) {
            handle.abort();
        }
        for handle in guard.calls.drain(..) {
            handle.abort();
        }
    }
}

impl Drop for McpBridge {
    fn drop(&mut self) {
        self.close();
    }
}

async fn handle_connection(
    stream: tokio::net::TcpStream,
    tasks: Arc<StdMutex<BridgeTasks>>,
    tools_state: Arc<RwLock<BridgeToolsState>>,
    writers: Arc<Mutex<Vec<Weak<Mutex<tokio::net::tcp::OwnedWriteHalf>>>>>,
    call_tx: mpsc::UnboundedSender<ParkedToolCall>,
    tools_list_count: Arc<AtomicU64>,
    tools_list_notify: Arc<Notify>,
) {
    let _ = stream.set_nodelay(true);
    let (reader, writer) = stream.into_split();
    let writer: SharedWriter = Arc::new(Mutex::new(writer));
    {
        let mut guard = writers.lock().await;
        guard.retain(|w| w.strong_count() > 0);
        guard.push(Arc::downgrade(&writer));
    }
    let mut lines = BufReader::with_capacity(64 * 1024, reader).lines();
    let mut initialized = false;

    while let Ok(Some(line)) = lines.next_line().await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            continue;
        };
        let id = msg.get("id").cloned();
        match method {
            "initialize" => {
                initialized = true;
                if let Some(id) = id {
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": PROTOCOL_VERSION,
                            "capabilities": { "tools": { "listChanged": true } },
                            "serverInfo": { "name": "slim-ide-tools", "version": "0.1.0" },
                        }
                    });
                    send_json(&writer, &resp).await;
                }
            }
            "notifications/initialized" => {}
            "ping" => {
                if let Some(id) = id {
                    send_json(&writer, &json!({ "jsonrpc": "2.0", "id": id, "result": {} })).await;
                }
            }
            "tools/list" => {
                if let Some(id) = id {
                    let listed_json = Arc::clone(&tools_state.read().await.listed_json);
                    if let Ok(id_json) = serde_json::to_string(&id) {
                        let mut line = String::with_capacity(listed_json.len() + id_json.len() + 48);
                        line.push_str(r#"{"jsonrpc":"2.0","id":"#);
                        line.push_str(&id_json);
                        line.push_str(r#","result":{"tools":"#);
                        line.push_str(&listed_json);
                        line.push_str("}}\n");
                        let mut w = writer.lock().await;
                        let _ = w.write_all(line.as_bytes()).await;
                        let _ = w.flush().await;
                    }
                    tools_list_count.fetch_add(1, Ordering::Release);
                    tools_list_notify.notify_waiters();
                }
            }
            "tools/call" => {
                let Some(id) = id else { continue };
                if !initialized {
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32002, "message": "Server not initialized" }
                    });
                    send_json(&writer, &resp).await;
                    continue;
                }
                let params = msg.get("params").and_then(Value::as_object);
                let name = params
                    .and_then(|p| p.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let arguments = params
                    .and_then(|p| p.get("arguments"))
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let session_id = params
                    .and_then(|p| p.get("_meta"))
                    .and_then(|meta| meta.get(CONVERSATION_ID_META))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let is_known = tools_state.read().await.known.contains(&name);
                if !is_known {
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": format!("Unknown tool: {name}") }],
                            "isError": true,
                        }
                    });
                    send_json(&writer, &resp).await;
                    continue;
                }
                let call_id = next_call_id(&id);
                let (reply_tx, reply_rx) = oneshot::channel();
                let parked = ParkedToolCall {
                    session_id,
                    call_id,
                    name,
                    arguments,
                    reply: reply_tx,
                };
                if call_tx.send(parked).is_err() {
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": "Host bridge closed." }],
                            "isError": true,
                        }
                    });
                    send_json(&writer, &resp).await;
                    continue;
                }
                let writer = Arc::clone(&writer);
                let mut guard = lock_std(&tasks);
                if guard.closed {
                    break;
                }
                guard.calls.retain(|h| !h.is_finished());
                let call_handle = tokio::spawn(async move {
                    let output = reply_rx
                        .await
                        .unwrap_or_else(|_| McpToolOutput::text("Tool call cancelled.", true));
                    let content: Vec<Value> = output
                        .content
                        .into_iter()
                        .map(|c| match c {
                            McpContent::Text(text) => json!({ "type": "text", "text": text }),
                            McpContent::Image { media_type, data } => json!({
                                "type": "image",
                                "data": data,
                                "mimeType": media_type,
                            }),
                        })
                        .collect();
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": content,
                            "isError": output.is_error,
                        }
                    });
                    send_json(&writer, &resp).await;
                });
                guard.calls.push(call_handle);
            }
            _ => {
                if let Some(id) = id {
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32601, "message": format!("Method not found: {method}") }
                    });
                    send_json(&writer, &resp).await;
                }
            }
        }
    }
}

fn id_fragment(id: &Value) -> String {
    match id {
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.chars().take(16).collect(),
        _ => "0".into(),
    }
}

async fn send_json(writer: &Arc<tokio::sync::Mutex<tokio::net::tcp::OwnedWriteHalf>>, val: &Value) {
    if let Ok(mut line) = serde_json::to_string(val) {
        line.push('\n');
        let mut guard = writer.lock().await;
        let _ = guard.write_all(line.as_bytes()).await;
        let _ = guard.flush().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn tools_call_serializes_image_and_text_content_blocks() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let bridge = McpBridge::start(
            vec![McpToolDefinition {
                name: "read".into(),
                description: "Read".into(),
                input_schema: json!({"type": "object"}),
            }],
            tx,
        )
        .await
        .unwrap();

        let stream = tokio::net::TcpStream::connect(("127.0.0.1", bridge.port()))
            .await
            .unwrap();
        let (reader, mut writer) = stream.into_split();
        let mut lines = BufReader::new(reader).lines();

        let init = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {}
        });
        writer
            .write_all(format!("{init}\n").as_bytes())
            .await
            .unwrap();
        writer.flush().await.unwrap();
        let _ = lines.next_line().await.unwrap().unwrap();

        let req = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": { "name": "read", "arguments": { "path": "shot.png" } }
        });
        writer
            .write_all(format!("{req}\n").as_bytes())
            .await
            .unwrap();
        writer.flush().await.unwrap();

        let parked = rx.recv().await.unwrap();
        let _ = parked.reply.send(McpToolOutput::text_and_images(
            "[image shot.png]",
            vec![("image/png".into(), "AQID".into())],
            false,
        ));

        let line = lines.next_line().await.unwrap().unwrap();
        let resp: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(resp["id"], 7);
        assert_eq!(resp["result"]["isError"], false);
        assert_eq!(
            resp["result"]["content"],
            json!([
                { "type": "text", "text": "[image shot.png]" },
                { "type": "image", "data": "AQID", "mimeType": "image/png" }
            ])
        );
        bridge.close();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn update_tools_and_sync_waits_for_client_tools_list() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let bridge = McpBridge::start(Vec::new(), tx).await.unwrap();
        let stream = tokio::net::TcpStream::connect(("127.0.0.1", bridge.port()))
            .await
            .unwrap();
        let (reader, mut writer) = stream.into_split();
        let mut lines = BufReader::new(reader).lines();

        // Client task responds to notifications/tools/list_changed with tools/list.
        let client_task = tokio::spawn(async move {
            let notice: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(notice["method"], "notifications/tools/list_changed");
            writer
                .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"tools/list\",\"params\":{}}\n")
                .await
                .unwrap();
            writer.flush().await.unwrap();
            let listed: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(listed["result"]["tools"][0]["name"], "read");
        });

        // Give handle_connection a tick to register the writer.
        tokio::time::sleep(Duration::from_millis(10)).await;
        let started = std::time::Instant::now();
        bridge
            .update_tools_and_sync(
                vec![McpToolDefinition {
                    name: "read".into(),
                    description: "Read".into(),
                    input_schema: json!({"type": "object"}),
                }],
                Duration::from_secs(2),
            )
            .await;
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "update_tools_and_sync should return right after client tools/list"
        );
        client_task.await.unwrap();
        bridge.close();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tools_call_is_rejected_before_initialize() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let bridge = McpBridge::start(
            vec![McpToolDefinition {
                name: "read".into(),
                description: "Read".into(),
                input_schema: json!({"type": "object"}),
            }],
            tx,
        )
        .await
        .unwrap();

        let stream = tokio::net::TcpStream::connect(("127.0.0.1", bridge.port()))
            .await
            .unwrap();
        let (reader, mut writer) = stream.into_split();
        let mut lines = BufReader::new(reader).lines();

        let call = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "read", "arguments": {} }
        });
        writer
            .write_all(format!("{call}\n").as_bytes())
            .await
            .unwrap();
        writer.flush().await.unwrap();

        let err_line = lines.next_line().await.unwrap().unwrap();
        let err_resp: Value = serde_json::from_str(&err_line).unwrap();
        assert_eq!(err_resp["id"], 1);
        assert_eq!(err_resp["error"]["code"], -32002);
        assert!(rx.try_recv().is_err());

        writer
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"initialize\",\"params\":{}}\n")
            .await
            .unwrap();
        writer.flush().await.unwrap();
        let _ = lines.next_line().await.unwrap().unwrap();

        writer
            .write_all(format!("{call}\n").as_bytes())
            .await
            .unwrap();
        writer.flush().await.unwrap();
        let parked = rx.recv().await.expect("call accepted after initialize");
        let _ = parked.reply.send(McpToolOutput::text("ok", false));
        let ok_resp: Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(ok_resp["result"]["content"][0]["text"], "ok");
        bridge.close();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn concurrent_connections_emit_unique_call_ids() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let bridge = McpBridge::start(
            vec![McpToolDefinition {
                name: "read".into(),
                description: "Read".into(),
                input_schema: json!({"type": "object"}),
            }],
            tx,
        )
        .await
        .unwrap();

        let mut call_ids = HashSet::new();
        for _ in 0..3 {
            let stream = tokio::net::TcpStream::connect(("127.0.0.1", bridge.port()))
                .await
                .unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();
            writer
                .write_all(
                    b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n",
                )
                .await
                .unwrap();
            writer.flush().await.unwrap();
            let _ = lines.next_line().await.unwrap().unwrap();
            writer
                .write_all(
                    b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"read\",\"arguments\":{}}}\n",
                )
                .await
                .unwrap();
            writer.flush().await.unwrap();
            let parked = rx.recv().await.unwrap();
            assert!(
                call_ids.insert(parked.call_id.clone()),
                "duplicate call_id across connections: {}",
                parked.call_id
            );
            let _ = parked.reply.send(McpToolOutput::text("ok", false));
            let _ = lines.next_line().await.unwrap().unwrap();
        }
        bridge.close();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn connection_cap_and_drop_abort_active_tasks() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let bridge = McpBridge::start(Vec::new(), tx).await.unwrap();
        let port = bridge.port();
        let mut streams = Vec::new();
        for _ in 0..MAX_BRIDGE_CONNECTIONS {
            streams.push(tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap());
        }
        // Give accept loop ticks to register all MAX_BRIDGE_CONNECTIONS handlers.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while lock_std(&bridge.tasks).connections.len() < MAX_BRIDGE_CONNECTIONS
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(lock_std(&bridge.tasks).connections.len(), MAX_BRIDGE_CONNECTIONS);

        // One extra connection must be dropped immediately.
        let extra = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let (reader, mut writer) = extra.into_split();
        let _ = writer
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n")
            .await;
        let _ = writer.flush().await;
        let mut extra_lines = BufReader::new(reader).lines();
        assert!(
            matches!(
                tokio::time::timeout(Duration::from_millis(500), extra_lines.next_line()).await,
                Ok(Ok(None)) | Ok(Err(_))
            ),
            "connection past MAX_BRIDGE_CONNECTIONS must be closed"
        );

        let tasks = Arc::clone(&bridge.tasks);
        drop(bridge);
        tokio::task::yield_now().await;
        let guard = lock_std(&tasks);
        assert!(guard.closed);
        assert!(guard.accept.is_none());
        assert!(guard.connections.is_empty());
        assert!(guard.calls.is_empty());
    }
}
