//! Loopback Streamable-HTTP MCP server (`POST /mcp`) for `qodercli --acp`.
//! Advertises Slim's tools via `session/new.mcpServers` and parks each
//! `tools/call` on a `oneshot` until Slim executes the tool call and resumes
//! the in-flight ACP prompt on the next turn.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, Mutex, RwLock};

use crate::provider::antigravity::mcp_bridge::{
    BridgeToolsState, McpContent, McpToolDefinition, McpToolOutput, ParkedToolCall,
};

const MCP_PROTOCOL_VERSION: &str = "2025-03-26";
const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 16 * 1024 * 1024;
const HTTP_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

fn next_qoder_call_id() -> String {
    static GLOBAL_CALL_SEQ: AtomicU64 = AtomicU64::new(1);
    static PROCESS_NONCE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let nonce = *PROCESS_NONCE.get_or_init(|| {
        let pid = u64::from(std::process::id());
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0u64, |d| d.as_nanos() as u64);
        (pid << 32) ^ nanos
    });
    let seq = GLOBAL_CALL_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("qoder_call_{nonce:x}_{seq}")
}

pub struct QoderMcpBridge {
    addr: SocketAddr,
    auth_token: String,
    tools: Arc<RwLock<BridgeToolsState>>,
    calls_tx: Mutex<Option<mpsc::UnboundedSender<ParkedToolCall>>>,
    accept_task: tokio::task::JoinHandle<()>,
}

impl QoderMcpBridge {
    pub async fn start(
        tools: Vec<McpToolDefinition>,
        calls_tx: mpsc::UnboundedSender<ParkedToolCall>,
    ) -> Result<Arc<Self>, String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| format!("failed to bind Qoder MCP bridge: {e}"))?;
        let addr = listener
            .local_addr()
            .map_err(|e| format!("failed to query Qoder MCP bridge port: {e}"))?;
        let auth_token = generate_bearer_token();
        let bridge = Arc::new_cyclic(|weak| {
            let weak_accept = weak.clone();
            let accept_task = tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };
                    let _ = stream.set_nodelay(true);
                    let Some(this) = weak_accept.upgrade() else {
                        break;
                    };
                    tokio::spawn(async move {
                        handle_http_connection(this, stream).await;
                    });
                }
            });
            Self {
                addr,
                auth_token,
                tools: Arc::new(RwLock::new(BridgeToolsState::from_definitions(&tools))),
                calls_tx: Mutex::new(Some(calls_tx)),
                accept_task,
            }
        });
        Ok(bridge)
    }

    pub fn url(&self) -> String {
        format!("http://{}/mcp", self.addr)
    }

    pub fn acp_mcp_server_config(&self) -> Value {
        json!({
            "name": "slim",
            "type": "http",
            "url": self.url(),
            "headers": [
                {
                    "name": "Authorization",
                    "value": format!("Bearer {}", self.auth_token),
                }
            ],
        })
    }


    pub async fn close_calls(&self) {
        self.calls_tx.lock().await.take();
    }
}

impl Drop for QoderMcpBridge {
    fn drop(&mut self) {
        self.accept_task.abort();
    }
}

fn generate_bearer_token() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let mut seed = Vec::with_capacity(96);
    #[cfg(unix)]
    {
        use std::io::Read;
        if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
            let mut buf = [0u8; 32];
            if f.read_exact(&mut buf).is_ok() {
                seed.extend_from_slice(&buf);
            }
        }
    }
    seed.extend_from_slice(&std::process::id().to_le_bytes());
    seed.extend_from_slice(&COUNTER.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0u128, |d| d.as_nanos());
    seed.extend_from_slice(&nanos.to_le_bytes());
    let digest = Sha256::digest(&seed);
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn strip_tool_prefix(name: &str) -> &str {
    name.strip_prefix("mcp__slim__").unwrap_or(name)
}

async fn handle_http_connection(bridge: Arc<QoderMcpBridge>, mut stream: TcpStream) {
    let mut read_buf = Vec::with_capacity(4096);
    loop {
        let parsed = match tokio::time::timeout(
            HTTP_READ_TIMEOUT,
            read_http_request(&mut stream, &mut read_buf),
        )
        .await
        {
            Ok(Ok(Some(req))) => req,
            Ok(Ok(None)) => return,
            Ok(Err((status, msg))) => {
                let _ = write_http_response(
                    &mut stream,
                    status,
                    msg.as_bytes(),
                    "text/plain",
                    false,
                )
                .await;
                return;
            }
            Err(_) => {
                if !read_buf.is_empty() {
                    let _ = write_http_response(
                        &mut stream,
                        "408 Request Timeout",
                        b"timeout",
                        "text/plain",
                        false,
                    )
                    .await;
                }
                return;
            }
        };

        let keep_alive = !parsed.close_requested;
        if parsed.path != "/mcp" {
            if write_http_response(
                &mut stream,
                "404 Not Found",
                b"not found",
                "text/plain",
                keep_alive,
            )
            .await
            .is_err()
                || !keep_alive
            {
                return;
            }
            continue;
        }
        if parsed.method != "POST" {
            if write_http_response(
                &mut stream,
                "405 Method Not Allowed",
                b"",
                "text/plain",
                keep_alive,
            )
            .await
            .is_err()
                || !keep_alive
            {
                return;
            }
            continue;
        }
        let expected = format!("Bearer {}", bridge.auth_token);
        let Some(auth) = parsed.authorization.as_deref() else {
            let _ = write_http_response(
                &mut stream,
                "401 Unauthorized",
                b"unauthorized",
                "text/plain",
                false,
            )
            .await;
            return;
        };
        if !constant_time_eq(auth.trim().as_bytes(), expected.as_bytes()) {
            let _ = write_http_response(
                &mut stream,
                "401 Unauthorized",
                b"unauthorized",
                "text/plain",
                false,
            )
            .await;
            return;
        }

        let Ok(req) = serde_json::from_slice::<Value>(&parsed.body) else {
            let body = json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32700, "message": "Invalid JSON-RPC payload" },
            })
            .to_string();
            if write_http_response(
                &mut stream,
                "400 Bad Request",
                body.as_bytes(),
                "application/json",
                keep_alive,
            )
            .await
            .is_err()
                || !keep_alive
            {
                return;
            }
            continue;
        };

        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        let id = req.get("id").cloned();
        if id.is_none() || method == "notifications/initialized" {
            if write_http_response(
                &mut stream,
                "202 Accepted",
                b"",
                "application/json",
                keep_alive,
            )
            .await
            .is_err()
                || !keep_alive
            {
                return;
            }
            continue;
        }
        let id = id.unwrap_or(Value::Null);

        let reply = match method {
            // Non-standard Qoder MCP client probe sent before `initialize`.
            "server/discover" | "ping" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {},
            }),
            "initialize" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": MCP_PROTOCOL_VERSION,
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "slim", "version": "1.0.0" },
                },
            }),
            "tools/list" => {
                let listed_json = Arc::clone(&bridge.tools.read().await.listed_json);
                let id_json = serde_json::to_string(&id).unwrap_or_else(|_| "null".to_owned());
                let body = format!(
                    r#"{{"jsonrpc":"2.0","id":{id_json},"result":{{"tools":{listed_json}}}}}"#
                );
                if write_http_response(
                    &mut stream,
                    "200 OK",
                    body.as_bytes(),
                    "application/json",
                    keep_alive,
                )
                .await
                .is_err()
                    || !keep_alive
                {
                    return;
                }
                continue;
            }
            "tools/call" => {
                let params = req.get("params");
                let raw_name = params
                    .and_then(|p| p.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let name = strip_tool_prefix(raw_name).to_owned();
                let arguments = params
                    .and_then(|p| p.get("arguments"))
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let known = bridge.tools.read().await.known.contains(&name);
                if !known {
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32602, "message": format!("Unknown tool: {name}") },
                    })
                } else {
                    let call_id = next_qoder_call_id();
                    let (reply_tx, reply_rx) = oneshot::channel();
                    let sent = {
                        let tx_guard = bridge.calls_tx.lock().await;
                        if let Some(tx) = tx_guard.as_ref() {
                            tx.send(ParkedToolCall {
                                session_id: None,
                                call_id,
                                name,
                                arguments,
                                reply: reply_tx,
                            })
                            .is_ok()
                        } else {
                            false
                        }
                    };
                    if !sent {
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{ "type": "text", "text": "MCP tool bridge is closed." }],
                                "isError": true,
                            },
                        })
                    } else {
                        match reply_rx.await {
                            Ok(out) => json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": format_tool_output(&out),
                            }),
                            Err(_) => json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "content": [{ "type": "text", "text": "Tool call cancelled by host." }],
                                    "isError": true,
                                },
                            }),
                        }
                    }
                }
            }
            _ => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("Method not found: {method}") },
            }),
        };

        let body = reply.to_string();
        if write_http_response(
            &mut stream,
            "200 OK",
            body.as_bytes(),
            "application/json",
            keep_alive,
        )
        .await
        .is_err()
            || !keep_alive
        {
            return;
        }
    }
}

fn format_tool_output(out: &McpToolOutput) -> Value {
    let content: Vec<Value> = out
        .content
        .iter()
        .map(|block| match block {
            McpContent::Text(text) => json!({ "type": "text", "text": text }),
            McpContent::Image { media_type, .. } => {
                json!({ "type": "text", "text": format!("[image {media_type} omitted]") })
            }
        })
        .collect();
    let content = if content.is_empty() {
        vec![json!({ "type": "text", "text": "" })]
    } else {
        content
    };
    json!({
        "content": content,
        "isError": out.is_error,
    })
}

struct ParsedHttpRequest {
    method: String,
    path: String,
    authorization: Option<String>,
    body: Vec<u8>,
    close_requested: bool,
}

fn find_header_end(buf: &[u8]) -> Option<(usize, usize)> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|pos| (pos, 4))
        .or_else(|| {
            buf.windows(2)
                .position(|w| w == b"\n\n")
                .map(|pos| (pos, 2))
        })
}

async fn read_http_request(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
) -> Result<Option<ParsedHttpRequest>, (&'static str, &'static str)> {
    let mut header_end = find_header_end(buf);
    let mut chunk = [0u8; 2048];
    while header_end.is_none() {
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|_| ("400 Bad Request", "read failed"))?;
        if n == 0 {
            if buf.is_empty() {
                return Ok(None);
            }
            return Err(("400 Bad Request", "unexpected eof"));
        }
        buf.extend_from_slice(&chunk[..n]);
        header_end = find_header_end(buf);
        if header_end.is_none() && buf.len() > MAX_HTTP_HEADER_BYTES {
            return Err(("431 Request Header Fields Too Large", "headers too large"));
        }
    }

    let (hdr_end, sep_len) = header_end.expect("header boundary checked above");
    let hdr_str =
        std::str::from_utf8(&buf[..hdr_end]).map_err(|_| ("400 Bad Request", "invalid utf8"))?;
    let mut lines = hdr_str.lines();
    let req_line = lines
        .next()
        .ok_or(("400 Bad Request", "missing request line"))?;
    let mut parts = req_line.split_whitespace();
    let method = parts
        .next()
        .ok_or(("400 Bad Request", "missing method"))?
        .to_ascii_uppercase();
    let target = parts.next().ok_or(("400 Bad Request", "missing path"))?;
    let path = target.split('?').next().unwrap_or(target).to_owned();
    let version = parts.next().unwrap_or("HTTP/1.1");

    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    let mut authorization: Option<String> = None;
    let mut connection_hdr: Option<String> = None;
    for line in lines {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        if key.eq_ignore_ascii_case("content-length") {
            let parsed = val
                .parse::<usize>()
                .map_err(|_| ("400 Bad Request", "invalid content-length"))?;
            if parsed > MAX_HTTP_BODY_BYTES {
                return Err(("413 Payload Too Large", "body too large"));
            }
            content_length = Some(parsed);
        } else if key.eq_ignore_ascii_case("transfer-encoding")
            && val.to_ascii_lowercase().contains("chunked")
        {
            is_chunked = true;
        } else if key.eq_ignore_ascii_case("authorization") {
            authorization = Some(val.to_owned());
        } else if key.eq_ignore_ascii_case("connection") {
            connection_hdr = Some(val.to_owned());
        }
    }

    let close_requested = if version.eq_ignore_ascii_case("HTTP/1.0") {
        !connection_hdr
            .as_deref()
            .is_some_and(|v| v.to_ascii_lowercase().contains("keep-alive"))
    } else {
        connection_hdr
            .as_deref()
            .is_some_and(|v| v.to_ascii_lowercase().contains("close"))
    };

    let mut rest = buf.split_off(hdr_end + sep_len);
    buf.clear();
    let body = if is_chunked {
        let (body, trailing) = read_chunked_body(stream, &mut rest).await?;
        *buf = trailing;
        body
    } else if let Some(len) = content_length {
        while rest.len() < len {
            let mut tmp = [0u8; 4096];
            let n = stream
                .read(&mut tmp)
                .await
                .map_err(|_| ("400 Bad Request", "body read failed"))?;
            if n == 0 {
                return Err(("400 Bad Request", "truncated body"));
            }
            rest.extend_from_slice(&tmp[..n]);
            if rest.len() > MAX_HTTP_BODY_BYTES {
                return Err(("413 Payload Too Large", "body too large"));
            }
        }
        *buf = rest.split_off(len);
        rest
    } else {
        *buf = rest;
        Vec::new()
    };

    Ok(Some(ParsedHttpRequest {
        method,
        path,
        authorization,
        body,
        close_requested,
    }))
}

async fn read_chunked_body(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
) -> Result<(Vec<u8>, Vec<u8>), (&'static str, &'static str)> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    loop {
        while buf[cursor..].windows(2).position(|w| w == b"\r\n").is_none() {
            let mut tmp = [0u8; 2048];
            let n = stream
                .read(&mut tmp)
                .await
                .map_err(|_| ("400 Bad Request", "chunk header read failed"))?;
            if n == 0 {
                return Err(("400 Bad Request", "truncated chunked body"));
            }
            buf.extend_from_slice(&tmp[..n]);
            if buf.len() - cursor > 1024 {
                return Err(("400 Bad Request", "chunk header too long"));
            }
        }
        let rel_end = buf[cursor..]
            .windows(2)
            .position(|w| w == b"\r\n")
            .expect("checked above");
        let size_line = std::str::from_utf8(&buf[cursor..cursor + rel_end])
            .map_err(|_| ("400 Bad Request", "invalid chunk size"))?;
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(hex_part, 16)
            .map_err(|_| ("400 Bad Request", "bad chunk hex"))?;
        cursor += rel_end + 2;
        if chunk_len == 0 {
            loop {
                while buf[cursor..].windows(2).position(|w| w == b"\r\n").is_none() {
                    let mut tmp = [0u8; 512];
                    let n = stream
                        .read(&mut tmp)
                        .await
                        .map_err(|_| ("400 Bad Request", "chunk trailer read failed"))?;
                    if n == 0 {
                        return Err(("400 Bad Request", "truncated chunk trailer"));
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.len() - cursor > MAX_HTTP_HEADER_BYTES {
                        return Err(("400 Bad Request", "chunk trailer too large"));
                    }
                }
                let tr_end = buf[cursor..]
                    .windows(2)
                    .position(|w| w == b"\r\n")
                    .expect("checked above");
                cursor += tr_end + 2;
                if tr_end == 0 {
                    break;
                }
            }
            return Ok((out, buf.split_off(cursor)));
        }
        if out.len().saturating_add(chunk_len) > MAX_HTTP_BODY_BYTES {
            return Err(("413 Payload Too Large", "chunked body too large"));
        }
        while buf.len() - cursor < chunk_len + 2 {
            let mut tmp = [0u8; 4096];
            let n = stream
                .read(&mut tmp)
                .await
                .map_err(|_| ("400 Bad Request", "chunk read failed"))?;
            if n == 0 {
                return Err(("400 Bad Request", "truncated chunk data"));
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        out.extend_from_slice(&buf[cursor..cursor + chunk_len]);
        cursor += chunk_len + 2;
        if cursor > 64 * 1024 {
            buf.drain(..cursor);
            cursor = 0;
        }
    }
}

async fn write_http_response(
    stream: &mut TcpStream,
    status: &str,
    body: &[u8],
    content_type: &str,
    keep_alive: bool,
) -> std::io::Result<()> {
    let conn = if keep_alive { "keep-alive" } else { "close" };
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: {conn}\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    if !body.is_empty() {
        stream.write_all(body).await?;
    }
    stream.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn mcp_http_handles_server_discover_initialize_list_and_parked_call() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let bridge = QoderMcpBridge::start(
            vec![McpToolDefinition {
                name: "read".into(),
                description: "Read file".into(),
                input_schema: json!({ "type": "object", "properties": { "path": { "type": "string" } } }),
            }],
            tx,
        )
        .await
        .expect("start bridge");

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let url = bridge.url();
        let cfg = bridge.acp_mcp_server_config();
        let auth = cfg["headers"][0]["value"].as_str().unwrap().to_owned();

        // Missing auth fails 401.
        let unauth = client
            .post(&url)
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"ping"}))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

        // server/discover returns `{}`.
        let disc: Value = client
            .post(&url)
            .header("Authorization", &auth)
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"server/discover"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(disc["result"], json!({}));

        // initialize & tools/list.
        let list: Value = client
            .post(&url)
            .header("Authorization", &auth)
            .json(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(list["result"]["tools"][0]["name"], "read");

        // Parked call unblocks when host sends McpToolOutput.
        let url2 = url.clone();
        let auth2 = auth.clone();
        let client2 = client.clone();
        let call_fut = tokio::spawn(async move {
            client2
                .post(&url2)
                .header("Authorization", &auth2)
                .json(&json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "tools/call",
                    "params": { "name": "mcp__slim__read", "arguments": { "path": "a.rs" } }
                }))
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()
        });
        let parked = rx.recv().await.expect("parked call");
        assert_eq!(parked.name, "read");
        assert_eq!(parked.arguments["path"], "a.rs");
        let _ = parked.reply.send(McpToolOutput::text("file contents", false));
        let res = call_fut.await.unwrap();
        assert_eq!(res["result"]["content"][0]["text"], "file contents");
        assert_eq!(res["result"]["isError"], false);
    }

    #[tokio::test]
    async fn mcp_http_reuses_single_tcp_connection_with_keep_alive() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let bridge = QoderMcpBridge::start(
            vec![McpToolDefinition {
                name: "read".into(),
                description: "Read file".into(),
                input_schema: json!({ "type": "object", "properties": {} }),
            }],
            tx,
        )
        .await
        .expect("start bridge");

        let cfg = bridge.acp_mcp_server_config();
        let auth = cfg["headers"][0]["value"].as_str().unwrap().to_owned();
        let mut stream = TcpStream::connect(bridge.addr).await.expect("connect");

        async fn send_raw(stream: &mut TcpStream, method: &str, auth: &str, body: &str) -> (u16, String) {
            let req = if method == "POST" {
                format!(
                    "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: {auth}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
            } else {
                format!("GET /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: {auth}\r\n\r\n")
            };
            stream.write_all(req.as_bytes()).await.unwrap();
            stream.flush().await.unwrap();
            let mut raw = Vec::new();
            let mut tmp = [0u8; 2048];
            let hdr_end;
            loop {
                let n = stream.read(&mut tmp).await.unwrap();
                assert!(n > 0, "unexpected EOF waiting for response");
                raw.extend_from_slice(&tmp[..n]);
                if let Some(pos) = find_header_end(&raw) {
                    hdr_end = pos;
                    break;
                }
            }
            let head = std::str::from_utf8(&raw[..hdr_end.0]).unwrap();
            let status = head.lines().next().unwrap().split_whitespace().nth(1).unwrap().parse::<u16>().unwrap();
            assert!(head.to_ascii_lowercase().contains("connection: keep-alive"), "{head}");
            let len = head
                .lines()
                .find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("content-length")).and_then(|(_, v)| v.trim().parse::<usize>().ok()))
                .unwrap_or(0);
            let mut rest = raw.split_off(hdr_end.0 + hdr_end.1);
            while rest.len() < len {
                let n = stream.read(&mut tmp).await.unwrap();
                assert!(n > 0);
                rest.extend_from_slice(&tmp[..n]);
            }
            rest.truncate(len);
            (status, String::from_utf8(rest).unwrap())
        }

        let (s1, b1) = send_raw(&mut stream, "POST", &auth, r#"{"jsonrpc":"2.0","id":1,"method":"server/discover"}"#).await;
        assert_eq!(s1, 200);
        assert!(b1.contains("\"result\":{}"));

        let (s2, _) = send_raw(&mut stream, "POST", &auth, r#"{"jsonrpc":"2.0","id":2,"method":"initialize"}"#).await;
        assert_eq!(s2, 200);

        let (s3, _) = send_raw(&mut stream, "POST", &auth, r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).await;
        assert_eq!(s3, 202);

        let (s4, _) = send_raw(&mut stream, "GET", &auth, "").await;
        assert_eq!(s4, 405);

        let (s5, b5) = send_raw(&mut stream, "POST", &auth, r#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#).await;
        assert_eq!(s5, 200);
        assert!(b5.contains("\"read\""));
    }

    #[tokio::test]
    async fn mcp_http_emits_unique_call_ids_across_bridge_reopens() {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let mut seen = std::collections::HashSet::new();
        for _ in 0..3 {
            let (tx, mut rx) = mpsc::unbounded_channel();
            let bridge = QoderMcpBridge::start(
                vec![McpToolDefinition {
                    name: "read".into(),
                    description: "Read file".into(),
                    input_schema: json!({ "type": "object" }),
                }],
                tx,
            )
            .await
            .expect("start bridge");
            let url = bridge.url();
            let auth = bridge.acp_mcp_server_config()["headers"][0]["value"]
                .as_str()
                .unwrap()
                .to_owned();
            let call_fut = tokio::spawn({
                let client = client.clone();
                async move {
                    client
                        .post(&url)
                        .header("Authorization", &auth)
                        .json(&json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "method": "tools/call",
                            "params": { "name": "read", "arguments": {} }
                        }))
                        .send()
                        .await
                        .unwrap()
                }
            });
            let parked = rx.recv().await.expect("parked call");
            assert!(
                seen.insert(parked.call_id.clone()),
                "duplicate call_id across bridge reopens: {}",
                parked.call_id
            );
            let _ = parked.reply.send(McpToolOutput::text("ok", false));
            let _ = call_fut.await.unwrap();
        }
    }
}
