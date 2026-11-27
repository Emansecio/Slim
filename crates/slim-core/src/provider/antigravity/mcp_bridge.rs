//! Loopback NDJSON MCP server for `agy acp --ide-mcp-port`.
//! Advertises Slim's tool definitions once per process and parks each
//! `tools/call` on a `oneshot` until the host supplies the tool result on the
//! next runtime turn. One `agy` process keeps a single connection for all its
//! ACP sessions, so each call carries the session it belongs to.

use std::collections::HashSet;
use std::sync::{Arc, Weak};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot, Mutex, RwLock};

const PROTOCOL_VERSION: &str = "2025-06-18";
/// `tools/call` `_meta` key where `agy` stamps the ACP session that made the call.
const CONVERSATION_ID_META: &str = "antigravity.google/conversation_id";

#[derive(Clone, Debug)]
pub struct McpToolDefinition {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub enum McpContent {
    Text(String),
    Image { data: String, mime_type: String },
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
    listed: Arc<Vec<Value>>,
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
        Self {
            known,
            listed: Arc::new(listed),
        }
    }
}

pub struct McpBridge {
    port: u16,
    shutdown: Option<oneshot::Sender<()>>,
    tools_state: Arc<RwLock<BridgeToolsState>>,
    writers: Arc<Mutex<Vec<Weak<Mutex<tokio::net::tcp::OwnedWriteHalf>>>>>,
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
        let accept_tools = Arc::clone(&tools_state);
        let accept_writers = Arc::clone(&writers);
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
                tokio::spawn(async move {
                    handle_connection(stream, tools_state, writers, call_tx).await;
                });
            }
        });
        Ok(Self {
            port,
            shutdown: Some(shutdown_tx),
            tools_state,
            writers,
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Updates advertised tools in-place and notifies connected MCP clients so a
    /// prewarmed `agy acp` process can adopt the real tool set without restart.
    pub async fn update_tools(&self, tools: Vec<McpToolDefinition>) {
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
            return;
        }
        let notice = json!({
            "jsonrpc": "2.0",
            "method": "notifications/tools/list_changed",
        });
        for writer in active {
            send_json(&writer, &notice).await;
        }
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
                    let listed = Arc::clone(&tools_state.read().await.listed);
                    send_json(
                        &writer,
                        &json!({ "jsonrpc": "2.0", "id": id, "result": { "tools": *listed } }),
                    )
                    .await;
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
                            McpContent::Image { data, mime_type } => {
                                json!({ "type": "image", "data": data, "mimeType": mime_type })
                            }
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
