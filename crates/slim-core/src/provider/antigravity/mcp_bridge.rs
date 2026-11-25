//! Loopback NDJSON MCP server for `agy acp --ide-mcp-port`.
//! Advertises Slim's tool definitions once per process and parks each
//! `tools/call` on a `oneshot` until the host supplies the tool result on the
//! next runtime turn.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};

const PROTOCOL_VERSION: &str = "2025-06-18";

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
    pub call_id: String,
    pub name: String,
    pub arguments: Value,
    pub reply: oneshot::Sender<McpToolOutput>,
}

pub struct McpBridge {
    port: u16,
    shutdown: Option<oneshot::Sender<()>>,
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
        let tools = Arc::new(tools);
        let known: Arc<HashMap<String, ()>> = Arc::new(
            tools
                .iter()
                .map(|t| (t.name.clone(), ()))
                .collect(),
        );
        tokio::spawn(async move {
            loop {
                let accept = tokio::select! {
                    _ = &mut shutdown_rx => break,
                    res = listener.accept() => res,
                };
                let Ok((stream, _)) = accept else { break };
                let tools = Arc::clone(&tools);
                let known = Arc::clone(&known);
                let call_tx = call_tx.clone();
                tokio::spawn(async move {
                    handle_connection(stream, tools, known, call_tx).await;
                });
            }
        });
        Ok(Self {
            port,
            shutdown: Some(shutdown_tx),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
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
    tools: Arc<Vec<McpToolDefinition>>,
    known: Arc<HashMap<String, ()>>,
    call_tx: mpsc::UnboundedSender<ParkedToolCall>,
) {
    let (reader, writer) = stream.into_split();
    let writer = Arc::new(tokio::sync::Mutex::new(writer));
    let mut lines = BufReader::new(reader).lines();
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
                            "capabilities": { "tools": {} },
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
                    let listed: Vec<Value> = tools
                        .iter()
                        .map(|t| {
                            json!({
                                "name": t.name,
                                "description": t.description,
                                "inputSchema": t.input_schema,
                            })
                        })
                        .collect();
                    send_json(
                        &writer,
                        &json!({ "jsonrpc": "2.0", "id": id, "result": { "tools": listed } }),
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
                if !known.contains_key(&name) {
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
