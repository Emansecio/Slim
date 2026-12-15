//! Loopback NDJSON MCP server for `agy acp --ide-mcp-port`.
//! Advertises Slim's tool definitions once per process and parks each
//! `tools/call` on a `oneshot` until the host supplies the tool result on the
//! next runtime turn. One `agy` process keeps a single connection for all its
//! ACP sessions, so each call carries the session it belongs to.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot, Mutex, Notify, RwLock};

const PROTOCOL_VERSION: &str = "2025-06-18";
/// `tools/call` `_meta` key where `agy` stamps the ACP session that made the call.
const CONVERSATION_ID_META: &str = "antigravity.google/conversation_id";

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

struct BridgeToolsState {
    known: HashSet<String>,
    listed_json: Arc<String>,
}

impl BridgeToolsState {
    fn from_definitions(tools: Vec<McpToolDefinition>) -> Self {
        let mut known = HashSet::with_capacity(tools.len());
        let mut listed = Vec::with_capacity(tools.len());
        for t in tools {
            known.insert(t.name.clone());
            listed.push(json!({
                "name": t.name,
                "description": t.description,
                "inputSchema": t.input_schema,
            }));
        }
        let listed_json = serde_json::to_string(&listed).unwrap_or_else(|_| "[]".to_owned());
        Self {
            known,
            listed_json: Arc::new(listed_json),
        }
    }
}

pub struct McpBridge {
    port: u16,
    shutdown: Option<oneshot::Sender<()>>,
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
        let tools_state = Arc::new(RwLock::new(BridgeToolsState::from_definitions(tools)));
        let writers: Arc<Mutex<Vec<Weak<Mutex<tokio::net::tcp::OwnedWriteHalf>>>>> =
            Arc::new(Mutex::new(Vec::new()));
        let tools_list_count = Arc::new(AtomicU64::new(0));
        let tools_list_notify = Arc::new(Notify::new());
        let accept_tools = Arc::clone(&tools_state);
        let accept_writers = Arc::clone(&writers);
        let accept_list_count = Arc::clone(&tools_list_count);
        let accept_list_notify = Arc::clone(&tools_list_notify);
        tokio::spawn(async move {
            loop {
                let accept = tokio::select! {
                    _ = &mut shutdown_rx => break,
                    res = listener.accept() => res,
                };
                let Ok((stream, _)) = accept else { break };
                let tools_state = Arc::clone(&accept_tools);
                let writers = Arc::clone(&accept_writers);
                let call_tx = call_tx.clone();
                let list_count = Arc::clone(&accept_list_count);
                let list_notify = Arc::clone(&accept_list_notify);
                tokio::spawn(async move {
                    handle_connection(
                        stream,
                        tools_state,
                        writers,
                        call_tx,
                        list_count,
                        list_notify,
                    )
                    .await;
                });
            }
        });
        Ok(Self {
            port,
            shutdown: Some(shutdown_tx),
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
            *state = BridgeToolsState::from_definitions(tools);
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

    pub fn close(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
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
    let mut seq = 0u64;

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
                seq = seq.saturating_add(1);
                let call_id = format!("agy_call_{seq}_{}", id_fragment(&id));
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
                tokio::spawn(async move {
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
        let mut bridge = McpBridge::start(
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
        let mut bridge = McpBridge::start(Vec::new(), tx).await.unwrap();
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
}
