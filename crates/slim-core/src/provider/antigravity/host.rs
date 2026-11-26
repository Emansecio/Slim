//! Stateful `agy acp` subprocess host: one ACP conversation spans multiple Slim
//! runtime steps while `McpBridge` parks tool calls at each tool boundary.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use reqwest::Client;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, oneshot, Mutex};

use super::binary::{agy_gemini_dir, resolve_agy_binary};
use super::credentials::{
    agy_credential_env, agy_credential_key, agy_credential_version, stage_agy_credentials,
    AgyCredential,
};
use super::mcp_bridge::{McpBridge, McpToolDefinition, McpToolOutput, ParkedToolCall};
use super::{AntigravityCatalogEntry, AntigravityModel};
use crate::provider::{ProviderError, ProviderEvent};

const AGENT_NAME: &str = "bridge";
const BRIDGE_AGENT_MD: &str = "\
---
name: bridge
description: Host-provided system prompt and tools.
mainAgent: true
subagent: false
tools: []
inheritCustomizations: false
excludeDefaultComponents: true
---
";

const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
const PARALLEL_TOOL_DEBOUNCE: Duration = Duration::from_millis(8);
/// Wait window when ACP `session/update` (`tool_call`) already announced more
/// parallel tool calls than have arrived on `McpBridge` so far.
const ANNOUNCED_TOOL_BATCH_WAIT: Duration = Duration::from_millis(450);
/// Hard cap for coalescing one parallel tool batch from the first arrived call.
const MAX_TOOL_COALESCE_WAIT: Duration = Duration::from_millis(1500);
const IDLE_RETIRE: Duration = Duration::from_secs(5 * 60);
const PREWARM_COOLDOWN: Duration = Duration::from_secs(30);

#[derive(Debug)]
enum AcpMessage {
    Response {
        id: u64,
        result: Option<Value>,
        error: Option<Value>,
    },
    Notification {
        method: String,
        params: Value,
    },
    ServerRequest {
        id: Value,
        method: String,
    },
    Eof,
}

struct AgyProcess {
    child: Child,
    stdin: ChildStdin,
    rx: mpsc::UnboundedReceiver<AcpMessage>,
    call_rx: mpsc::UnboundedReceiver<ParkedToolCall>,
    bridge: McpBridge,
    next_id: u64,
    tools_key: String,
    system_hash: u64,
    credential_version: String,
    session_id: Option<String>,
    advertised_models: Option<Vec<String>>,
    configured_model: Option<String>,
    configured_effort: Option<String>,
    /// System prompt to inject once as the first `<system-reminder>` item of
    /// the session's opening `session/prompt` (sending it via `session/new`
    /// `_meta.antigravity.systemPrompt.append` triggers HTTP 429 on `agy` 1.5.17).
    pending_system: Option<String>,
    /// Active `session/prompt` JSON-RPC request ID when a turn is in flight.
    active_prompt_id: Option<u64>,
    /// Parked MCP tool calls waiting for Slim's next turn to deliver results.
    parked: HashMap<String, oneshot::Sender<McpToolOutput>>,
    /// Number of Slim messages already reflected in the live ACP conversation.
    delivered_messages: usize,
    last_used: Instant,
}

impl AgyProcess {
    async fn send_raw(&mut self, value: &Value) -> Result<(), String> {
        let mut line = serde_json::to_string(value).map_err(|e| e.to_string())?;
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| format!("Failed writing to agy acp stdin: {e}"))?;
        self.stdin
            .flush()
            .await
            .map_err(|e| format!("Failed flushing agy acp stdin: {e}"))
    }

    async fn rpc(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.next_id += 1;
        let id = self.next_id;
        self.send_raw(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .await?;
        let deadline = tokio::time::sleep(STARTUP_TIMEOUT);
        tokio::pin!(deadline);
        loop {
            let msg = tokio::select! {
                _ = &mut deadline => return Err(format!("agy acp `{method}` timed out")),
                m = self.rx.recv() => m.unwrap_or(AcpMessage::Eof),
            };
            match msg {
                AcpMessage::Response {
                    id: resp_id,
                    result,
                    error,
                } if resp_id == id => {
                    if let Some(err) = error {
                        let msg = err
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("ACP error");
                        return Err(format!("agy acp `{method}` failed: {msg}"));
                    }
                    return Ok(result.unwrap_or(Value::Null));
                }
                AcpMessage::ServerRequest { id: req_id, method } => {
                    self.reply_server_request(req_id, &method).await;
                }
                AcpMessage::Eof => return Err(format!("agy acp exited during `{method}`")),
                _ => {}
            }
        }
    }

    async fn reply_server_request(&mut self, id: Value, method: &str) {
        let resp = if method == "session/request_permission" {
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
        };
        let _ = self.send_raw(&resp).await;
    }

    async fn kill(&mut self) {
        self.parked.clear();
        let _ = self.child.kill().await;
    }
}

pub struct AcpStepInput {
    pub model: String,
    pub effort: Option<String>,
    pub system_prompt: String,
    pub messages: Vec<Value>,
    pub tools: Arc<Vec<McpToolDefinition>>,
    pub credential: AgyCredential,
    pub cwd: PathBuf,
    pub session_key: String,
}

static HOST_POOL: OnceLock<Mutex<HashMap<String, Arc<Mutex<Option<AgyProcess>>>>>> = OnceLock::new();

fn pool() -> &'static Mutex<HashMap<String, Arc<Mutex<Option<AgyProcess>>>>> {
    HOST_POOL.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Non-blocking check whether `(account_key, session_key)` currently has a live
/// `agy acp` turn parked on MCP tool results, allowing the adapter to take its
/// lightweight tool-continuation prepare path.
pub(crate) fn has_active_parked_prompt(account_key: &str, session_key: &str) -> bool {
    let Some(map_lock) = HOST_POOL.get() else {
        return false;
    };
    let Ok(map) = map_lock.try_lock() else {
        return false;
    };
    let slot_key = format!("{account_key}:{session_key}");
    let Some(slot) = map.get(&slot_key) else {
        return false;
    };
    let Ok(guard) = slot.try_lock() else {
        return false;
    };
    guard
        .as_ref()
        .is_some_and(|p| p.active_prompt_id.is_some() && !p.parked.is_empty())
}

async fn host_slot(key: &str) -> Arc<Mutex<Option<AgyProcess>>> {
    let mut to_kill: Vec<AgyProcess> = Vec::new();
    let slot = {
        let mut map = pool().lock().await;
        // Best-effort cleanup of idle slots when the pool grows; kill processes
        // after dropping the global pool lock so concurrent turns never block.
        if map.len() > 16 {
            let mut stale = Vec::new();
            for (k, slot) in map.iter() {
                if k == key {
                    continue;
                }
                if let Ok(mut guard) = slot.try_lock() {
                    if guard
                        .as_ref()
                        .is_some_and(|p| p.last_used.elapsed() > IDLE_RETIRE)
                    {
                        if let Some(proc) = guard.take() {
                            to_kill.push(proc);
                        }
                        stale.push(k.clone());
                    }
                }
            }
            for k in stale {
                map.remove(&k);
            }
        }
        Arc::clone(
            map.entry(key.to_owned())
                .or_insert_with(|| Arc::new(Mutex::new(None))),
        )
    };
    for mut proc in to_kill {
        proc.kill().await;
    }
    slot
}

/// Runs one Slim runtime turn over `agy acp`, streaming `ProviderEvent`s into `events_tx`.
pub async fn run_acp_step(
    client: &Client,
    input: AcpStepInput,
    events_tx: tokio::sync::mpsc::UnboundedSender<ProviderEvent>,
) -> Result<bool, ProviderError> {
    let started = Instant::now();
    let account_key = agy_credential_key(&input.credential);
    let cred_version = agy_credential_version(&input.credential);
    let gemini_dir = agy_gemini_dir().join(&account_key);
    ensure_staged_credentials(&input.credential, &gemini_dir, &cred_version).map_err(|message| {
        ProviderError::Transport {
            safe_to_retry: false,
            message,
        }
    })?;
    ensure_bridge_agent(&gemini_dir).map_err(|message| ProviderError::Transport {
        safe_to_retry: false,
        message,
    })?;

    let tools_key = tools_fingerprint(&input.tools);
    let system_hash = fnv1a(input.system_prompt.as_bytes());
    let slot_key = format!("{account_key}:{}", input.session_key);
    let slot = host_slot(&slot_key).await;
    let mut guard = slot.lock().await;

    // A prewarmed (or unused) process with `delivered_messages == 0` can adopt
    // the real system prompt and tools in-place without restarting `agy acp`.
    let can_adopt_in_place = guard.as_ref().is_some_and(|p| {
        p.delivered_messages == 0
            && p.active_prompt_id.is_none()
            && p.credential_version == cred_version
    });
    if can_adopt_in_place {
        if let Some(proc) = guard.as_mut() {
            if proc.system_hash != system_hash {
                proc.pending_system =
                    (!input.system_prompt.trim().is_empty()).then(|| input.system_prompt.clone());
                proc.system_hash = system_hash;
            }
            if proc.tools_key != tools_key {
                proc.bridge.update_tools((*input.tools).clone()).await;
                proc.tools_key = tools_key.clone();
            }
        }
    }

    let needs_restart = guard.as_ref().is_none_or(|p| {
        p.tools_key != tools_key
            || p.system_hash != system_hash
            || p.credential_version != cred_version
            || (p.active_prompt_id.is_some() && !has_matching_parked_results(p, &input.messages))
    });
    if needs_restart {
        if let Some(mut old) = guard.take() {
            // Reap the old subprocess off the critical path so spawning the new
            // one starts immediately.
            tokio::spawn(async move {
                old.kill().await;
            });
        }
        let binary = resolve_agy_binary(client).await.map_err(|message| {
            ProviderError::Transport {
                safe_to_retry: false,
                message,
            }
        })?;
        let proc = spawn_agy_process(
            &binary,
            &gemini_dir,
            &input.cwd,
            &input.system_prompt,
            (*input.tools).clone(),
            tools_key,
            system_hash,
            cred_version,
        )
        .await
        .map_err(|message| ProviderError::Transport {
            safe_to_retry: false,
            message,
        })?;
        *guard = Some(proc);
    }

    let proc = guard.as_mut().expect("process initialized");
    proc.last_used = Instant::now();

    // Configure model and thought level before starting a new prompt.
    if proc.active_prompt_id.is_none() {
        configure_session(proc, &input.model, input.effort.as_deref())
            .await
            .map_err(|message| ProviderError::Transport {
                safe_to_retry: false,
                message,
            })?;
    }

    let _ = started;
    // Either resume a parked tool turn or send a fresh `session/prompt`.
    if proc.active_prompt_id.is_some() {
        deliver_parked_tool_results(proc, &input.messages);
        proc.delivered_messages = input.messages.len();
    } else {
        let prompt_text = if proc.delivered_messages == 0 {
            format_transcript(&input.messages)
        } else {
            format_delta_messages(&input.messages[proc.delivered_messages.min(input.messages.len())..])
        };
        proc.next_id += 1;
        let prompt_id = proc.next_id;
        let sid = proc.session_id.clone().unwrap_or_default();
        let prompt_blocks = build_prompt_blocks(proc.pending_system.take(), &prompt_text);
        proc.send_raw(&json!({
            "jsonrpc": "2.0",
            "id": prompt_id,
            "method": "session/prompt",
            "params": {
                "sessionId": sid,
                "prompt": prompt_blocks,
            },
        }))
        .await
        .map_err(|message| ProviderError::Transport {
            safe_to_retry: false,
            message,
        })?;
        proc.active_prompt_id = Some(prompt_id);
        proc.delivered_messages = input.messages.len();
    }

    let result = drive_turn(proc, &events_tx).await;
    if result.is_err() {
        if let Some(mut dead) = guard.take() {
            dead.kill().await;
        }
    }
    result
}

pub(crate) fn extract_announced_tool_call_id(update: &Value) -> Option<String> {
    update
        .get("toolCallId")
        .or_else(|| update.get("tool_call_id"))
        .or_else(|| update.get("id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub(crate) fn next_tool_debounce_deadline(
    now: tokio::time::Instant,
    first_tool_at: tokio::time::Instant,
    received_calls: usize,
    announced_calls: usize,
) -> tokio::time::Instant {
    let hard_cap = first_tool_at + MAX_TOOL_COALESCE_WAIT;
    let wait = if announced_calls > received_calls {
        ANNOUNCED_TOOL_BATCH_WAIT
    } else {
        PARALLEL_TOOL_DEBOUNCE
    };
    (now + wait).min(hard_cap)
}

async fn drive_turn(
    proc: &mut AgyProcess,
    events_tx: &tokio::sync::mpsc::UnboundedSender<ProviderEvent>,
) -> Result<bool, ProviderError> {
    let prompt_id = proc.active_prompt_id.unwrap_or(0);
    let mut emitted_any = false;
    let mut in_reasoning = false;
    let mut tool_index = 0u32;
    let mut text_tail = String::new();
    let mut debounce_deadline: Option<tokio::time::Instant> = None;
    let mut first_tool_at: Option<tokio::time::Instant> = None;
    let mut received_mcp_calls = 0usize;
    let mut announced_tool_ids: HashSet<String> = HashSet::new();
    let mut announced_anon_seq = 0usize;

    const ACP_EVENT_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

    loop {
        let next_event = if let Some(deadline) = debounce_deadline {
            tokio::select! {
                biased;
                call = proc.call_rx.recv() => match call {
                    Some(c) => TurnEvent::ToolCall(c),
                    None => TurnEvent::DebounceDone,
                },
                msg = proc.rx.recv() => TurnEvent::Acp(msg.unwrap_or(AcpMessage::Eof)),
                _ = tokio::time::sleep_until(deadline) => TurnEvent::DebounceDone,
            }
        } else {
            tokio::select! {
                call = proc.call_rx.recv() => match call {
                    Some(c) => TurnEvent::ToolCall(c),
                    None => TurnEvent::Acp(AcpMessage::Eof),
                },
                msg = proc.rx.recv() => TurnEvent::Acp(msg.unwrap_or(AcpMessage::Eof)),
                _ = tokio::time::sleep(ACP_EVENT_IDLE_TIMEOUT) => {
                    return Err(ProviderError::Transport {
                        safe_to_retry: !emitted_any,
                        message: format!(
                            "Antigravity CLI timed out waiting for ACP event after {}s",
                            ACP_EVENT_IDLE_TIMEOUT.as_secs()
                        ),
                    });
                }
            }
        };

        match next_event {
            TurnEvent::DebounceDone => {
                if in_reasoning {
                    let _ = events_tx.send(ProviderEvent::ReasoningEnded);
                }
                let _ = events_tx.send(ProviderEvent::Stopped {
                    reason: "tool_calls".into(),
                });
                return Ok(emitted_any);
            }
            TurnEvent::ToolCall(parked) => {
                if in_reasoning {
                    in_reasoning = false;
                    let _ = events_tx.send(ProviderEvent::ReasoningEnded);
                }
                let args = serde_json::to_string(&parked.arguments)
                    .unwrap_or_else(|_| "{}".to_owned());
                let _ = events_tx.send(ProviderEvent::ToolCallDelta {
                    index: Some(tool_index),
                    id: Some(parked.call_id.clone()),
                    name: Some(parked.name.clone()),
                    arguments: args,
                });
                tool_index = tool_index.saturating_add(1);
                proc.parked.insert(parked.call_id, parked.reply);
                emitted_any = true;
                received_mcp_calls = received_mcp_calls.saturating_add(1);
                let now = tokio::time::Instant::now();
                let first = *first_tool_at.get_or_insert(now);
                debounce_deadline = Some(next_tool_debounce_deadline(
                    now,
                    first,
                    received_mcp_calls,
                    announced_tool_ids.len(),
                ));
            }
            TurnEvent::Acp(AcpMessage::ServerRequest { id, method }) => {
                proc.reply_server_request(id, &method).await;
            }
            TurnEvent::Acp(AcpMessage::Notification { method, params }) => {
                if method != "session/update" {
                    continue;
                }
                let update = params.get("update").unwrap_or(&params);
                let kind = update
                    .get("sessionUpdate")
                    .or_else(|| update.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let chunk_text = extract_update_text(update);
                match kind {
                    "tool_call" => {
                        let id = extract_announced_tool_call_id(update).unwrap_or_else(|| {
                            announced_anon_seq += 1;
                            format!("anon-{announced_anon_seq}")
                        });
                        announced_tool_ids.insert(id);
                        if let Some(first) = first_tool_at {
                            if announced_tool_ids.len() > received_mcp_calls {
                                debounce_deadline = Some(next_tool_debounce_deadline(
                                    tokio::time::Instant::now(),
                                    first,
                                    received_mcp_calls,
                                    announced_tool_ids.len(),
                                ));
                            }
                        }
                    }
                    "agent_thought_chunk" => {
                        if let Some(text) = chunk_text {
                            if !text.is_empty() {
                                if !in_reasoning {
                                    in_reasoning = true;
                                    let _ = events_tx.send(ProviderEvent::ReasoningStarted);
                                }
                                let _ = events_tx.send(ProviderEvent::ReasoningDelta(text));
                                emitted_any = true;
                            }
                        }
                    }
                    "agent_message_chunk" => {
                        if let Some(text) = chunk_text {
                            if !text.is_empty() {
                                if in_reasoning {
                                    in_reasoning = false;
                                    let _ = events_tx.send(ProviderEvent::ReasoningEnded);
                                }
                                if let Some(err) = quota_notice_error(&text) {
                                    return Err(err);
                                }
                                text_tail.push_str(&text);
                                if text_tail.len() > 2048 {
                                    let cut = text_tail.len() - 1024;
                                    let cut = text_tail.ceil_char_boundary(cut);
                                    text_tail.drain(..cut);
                                }
                                let _ = events_tx.send(ProviderEvent::TextDelta(text));
                                emitted_any = true;
                            }
                        }
                    }
                    _ => {}
                }
            }
            TurnEvent::Acp(AcpMessage::Response { id, error, .. }) if id == prompt_id => {
                proc.active_prompt_id = None;
                if in_reasoning {
                    let _ = events_tx.send(ProviderEvent::ReasoningEnded);
                }
                if let Some(err) = error {
                    let msg = err
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("Antigravity CLI prompt failed");
                    if let Some(rate) = quota_notice_error(msg) {
                        return Err(rate);
                    }
                    return Err(ProviderError::Remote {
                        message: msg.to_owned(),
                    });
                }
                if let Some(rate) = quota_notice_error(&text_tail) {
                    return Err(rate);
                }
                let _ = events_tx.send(ProviderEvent::Stopped {
                    reason: "stop".into(),
                });
                return Ok(emitted_any);
            }
            TurnEvent::Acp(AcpMessage::Eof) => {
                proc.active_prompt_id = None;
                return Err(ProviderError::Transport {
                    safe_to_retry: !emitted_any,
                    message: "Antigravity CLI subprocess exited unexpectedly".into(),
                });
            }
            TurnEvent::Acp(AcpMessage::Response { .. }) => {}
        }
    }
}

enum TurnEvent {
    ToolCall(ParkedToolCall),
    Acp(AcpMessage),
    DebounceDone,
}

/// Probes the live models advertised by `agy acp` for the authenticated account.
pub async fn probe_antigravity_models(
    client: &Client,
    cred: &AgyCredential,
) -> Result<Vec<AntigravityCatalogEntry>, String> {
    let binary = resolve_agy_binary(client).await?;
    let account_key = agy_credential_key(cred);
    let gemini_dir = agy_gemini_dir().join(&account_key);
    stage_agy_credentials(cred, &gemini_dir)?;
    write_bridge_agent(&gemini_dir)?;
    let cwd = std::env::current_dir().unwrap_or_else(|_| gemini_dir.clone());
    let mut proc = spawn_agy_process(
        &binary,
        &gemini_dir,
        &cwd,
        "",
        Vec::new(),
        String::new(),
        0,
        agy_credential_version(cred),
    )
    .await?;
    let advertised = proc.advertised_models.clone().unwrap_or_default();
    proc.kill().await;
    Ok(collapse_advertised_models(&advertised))
}

#[allow(clippy::too_many_arguments)]
async fn spawn_agy_process(
    binary: &Path,
    gemini_dir: &Path,
    cwd: &Path,
    system_prompt: &str,
    tools: Vec<McpToolDefinition>,
    tools_key: String,
    system_hash: u64,
    credential_version: String,
) -> Result<AgyProcess, String> {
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
    .stderr(Stdio::piped());
    for (k, v) in agy_credential_env() {
        cmd.env(k, v);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn agy acp ({}): {e}", binary.display()))?;
    if let Some(stderr) = child.stderr.take() {
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let mut reader = tokio::io::BufReader::new(stderr);
            let mut sink = [0u8; 4096];
            while let Ok(n) = reader.read(&mut sink).await {
                if n == 0 {
                    break;
                }
            }
        });
    }
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| "agy acp stdin unavailable".to_owned())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "agy acp stdout unavailable".to_owned())?;
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut lines = BufReader::with_capacity(64 * 1024, stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            let msg = if let Some(method) = val.get("method").and_then(Value::as_str) {
                if let Some(id) = val.get("id").cloned() {
                    AcpMessage::ServerRequest {
                        id,
                        method: method.to_owned(),
                    }
                } else {
                    AcpMessage::Notification {
                        method: method.to_owned(),
                        params: val.get("params").cloned().unwrap_or(Value::Null),
                    }
                }
            } else if let Some(id) = val.get("id").and_then(Value::as_u64) {
                AcpMessage::Response {
                    id,
                    result: val.get("result").cloned(),
                    error: val.get("error").cloned(),
                }
            } else {
                continue;
            };
            if tx.send(msg).is_err() {
                break;
            }
        }
        let _ = tx.send(AcpMessage::Eof);
    });

    let mut proc = AgyProcess {
        child,
        stdin,
        rx,
        call_rx,
        bridge,
        next_id: 0,
        tools_key,
        system_hash,
        credential_version,
        session_id: None,
        advertised_models: None,
        configured_model: None,
        configured_effort: None,
        pending_system: (!system_prompt.trim().is_empty()).then(|| system_prompt.to_owned()),
        active_prompt_id: None,
        parked: HashMap::new(),
        delivered_messages: 0,
        last_used: Instant::now(),
    };

    proc.rpc(
        "initialize",
        json!({
            "protocolVersion": 1,
            "clientCapabilities": {},
            "clientInfo": { "name": "slim", "version": env!("CARGO_PKG_VERSION") },
        }),
    )
    .await?;

    let created = proc
        .rpc(
            "session/new",
            json!({
                "cwd": cwd.display().to_string(),
                "mcpServers": [],
            }),
        )
        .await?;
    proc.session_id = created
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    proc.advertised_models = extract_config_option_values(&created, "model");
    proc.configured_model = extract_config_current_value(&created, "model");
    proc.configured_effort = extract_config_current_value(&created, "thought_level");
    Ok(proc)
}

async fn configure_session(
    proc: &mut AgyProcess,
    model_id: &str,
    effort: Option<&str>,
) -> Result<(), String> {
    let Some(sid) = proc.session_id.clone() else {
        return Ok(());
    };
    let agy_model = agy_model_value(model_id, effort, proc.advertised_models.as_deref());
    if proc.configured_model.as_deref() != Some(agy_model.as_str()) {
        let resp = proc
            .rpc(
                "session/set_config_option",
                json!({
                    "sessionId": sid,
                    "configId": "model",
                    "value": agy_model,
                }),
            )
            .await?;
        if let Some(updated) = extract_config_option_values(&resp, "model") {
            proc.advertised_models = Some(updated);
        }
        if let Some(current_effort) = extract_config_current_value(&resp, "thought_level") {
            proc.configured_effort = Some(current_effort);
        }
        proc.configured_model = Some(agy_model.clone());
    }
    if agy_model == model_id {
        if let Some(eff) = effort {
            if proc.configured_effort.as_deref() != Some(eff) {
                let _ = proc
                    .rpc(
                        "session/set_config_option",
                        json!({
                            "sessionId": sid,
                            "configId": "thought_level",
                            "value": eff,
                        }),
                    )
                    .await;
                proc.configured_effort = Some(eff.to_owned());
            }
        }
    }
    Ok(())
}

/// Resolves the model ID to send to `agy acp`: keeps the bare ID when advertised,
/// otherwise falls back to `<model>-<effort>` for effort-suffixed rosters.
pub fn agy_model_value(
    model_id: &str,
    effort: Option<&str>,
    advertised: Option<&[String]>,
) -> String {
    let Some(list) = advertised else {
        return model_id.to_owned();
    };
    if list.iter().any(|m| m == model_id) {
        return model_id.to_owned();
    }
    if let Some(eff) = effort {
        let suffixed = format!("{model_id}-{eff}");
        if list.iter().any(|m| m == &suffixed) {
            return suffixed;
        }
    }
    for default_eff in ["high", "medium", "low"] {
        let suffixed = format!("{model_id}-{default_eff}");
        if list.iter().any(|m| m == &suffixed) {
            return suffixed;
        }
    }
    model_id.to_owned()
}

pub fn quota_notice_error(text: &str) -> Option<ProviderError> {
    if text.contains("RESOURCE_EXHAUSTED")
        || text.contains("code 429")
        || text.contains("Quota reached")
        || text.contains("quota reached")
    {
        return Some(ProviderError::Http {
            status: 429,
            retry_after: None,
            message: format!("Antigravity CLI quota exhausted: {}", text.trim()),
        });
    }
    None
}

fn extract_config_option_values(payload: &Value, config_id: &str) -> Option<Vec<String>> {
    let options = payload.get("configOptions")?.as_array()?;
    let opt = options
        .iter()
        .find(|o| o.get("id").and_then(Value::as_str) == Some(config_id))?;
    let mut values = Vec::new();
    if let Some(arr) = opt.get("options").and_then(Value::as_array) {
        for item in arr {
            if let Some(v) = item.get("value").and_then(Value::as_str) {
                values.push(v.to_owned());
            } else if let Some(group) = item.get("options").and_then(Value::as_array) {
                for sub in group {
                    if let Some(v) = sub.get("value").and_then(Value::as_str) {
                        values.push(v.to_owned());
                    }
                }
            }
        }
    }
    (!values.is_empty()).then_some(values)
}

fn collapse_advertised_models(advertised: &[String]) -> Vec<AntigravityCatalogEntry> {
    let mut out: Vec<AntigravityCatalogEntry> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for raw in advertised {
        if raw.ends_with("-disabled") || raw.contains("orchestrator") {
            continue;
        }
        let (base, effort) = split_effort_suffix(raw);
        if let Some(&pos) = index.get(base) {
            if let Some(eff) = effort {
                if !out[pos].reasoning_levels.iter().any(|l| l == eff) {
                    out[pos].reasoning_levels.push(eff.to_owned());
                }
            }
        } else {
            let known = super::antigravity_model(base);
            let mut levels: Vec<String> = effort
                .map(|e| vec![e.to_owned()])
                .unwrap_or_else(|| {
                    known.map_or_else(
                        || vec!["low".into(), "medium".into(), "high".into()],
                        |m| m.reasoning_levels.iter().map(|s| (*s).to_owned()).collect(),
                    )
                });
            if levels.is_empty() {
                levels.push("medium".into());
            }
            index.insert(base.to_owned(), out.len());
            out.push(AntigravityCatalogEntry {
                id: base.to_owned(),
                display_name: known.map_or_else(|| prettify_model_id(base), |m| m.display_name.to_owned()),
                context_window: known.map_or(200_000, |m: &AntigravityModel| m.context_window),
                max_output_tokens: known.map_or(64_000, |m: &AntigravityModel| m.max_output_tokens),
                reasoning_levels: levels,
            });
        }
    }
    out
}

fn split_effort_suffix(id: &str) -> (&str, Option<&str>) {
    for suffix in ["-xhigh", "-high", "-medium", "-low"] {
        if let Some(base) = id.strip_suffix(suffix) {
            return (base, Some(&suffix[1..]));
        }
    }
    (id, None)
}

fn prettify_model_id(id: &str) -> String {
    id.split('-')
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn extract_update_text(update: &Value) -> Option<String> {
    if let Some(text) = update
        .get("content")
        .and_then(|c| c.get("text"))
        .and_then(Value::as_str)
    {
        return Some(text.to_owned());
    }
    update.get("text").and_then(Value::as_str).map(str::to_owned)
}

/// Safe byte ceiling for a reconstructed transcript sent in a single `session/prompt`.
/// `agy acp` truncates `USER_INPUT` around ~191 KiB (tail-dropped!), so keeping
/// the transcript under 100 KiB leaves generous headroom for `<system-reminder>`
/// and guarantees the latest assistant reply and user request are never cut off.
const MAX_TRANSCRIPT_BYTES: usize = 100 * 1024;
/// Cap for historical `[tool ...]` outputs when rebuilding a transcript after a
/// process restart or session resume.
const MAX_OLD_TOOL_OUTPUT_BYTES: usize = 1_500;

fn trailing_tool_messages(messages: &[Value]) -> impl Iterator<Item = &Value> {
    messages
        .iter()
        .rev()
        .take_while(|m| {
            matches!(
                m.get("role").and_then(Value::as_str),
                Some("tool" | "developer")
            )
        })
        .filter(|m| m.get("role").and_then(Value::as_str) == Some("tool"))
}

#[cfg(test)]
pub(crate) fn has_matching_parked_results_in(
    parked_ids: &HashSet<String>,
    messages: &[Value],
) -> bool {
    if parked_ids.is_empty() {
        return false;
    }
    trailing_tool_messages(messages).any(|m| {
        m.get("tool_call_id")
            .and_then(Value::as_str)
            .is_some_and(|id| parked_ids.contains(id))
    })
}

fn has_matching_parked_results(proc: &AgyProcess, messages: &[Value]) -> bool {
    if proc.parked.is_empty() {
        return false;
    }
    trailing_tool_messages(messages).any(|m| {
        m.get("tool_call_id")
            .and_then(Value::as_str)
            .is_some_and(|id| proc.parked.contains_key(id))
    })
}

fn deliver_parked_tool_results(proc: &mut AgyProcess, messages: &[Value]) {
    for msg in trailing_tool_messages(messages) {
        let Some(id) = msg.get("tool_call_id").and_then(Value::as_str) else {
            continue;
        };
        if let Some(reply) = proc.parked.remove(id) {
            let content = msg
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let _ = reply.send(McpToolOutput::text(content, false));
        }
    }
    // Cancel any leftover parked calls that the runtime did not return results for.
    for (_, reply) in proc.parked.drain() {
        let _ = reply.send(McpToolOutput::text("Tool call skipped by host.", true));
    }
}

fn truncate_utf8_middle(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let head_budget = (max_bytes * 2) / 3;
    let tail_budget = max_bytes.saturating_sub(head_budget);
    let head_end = text.floor_char_boundary(head_budget.min(text.len()));
    let tail_start = text.ceil_char_boundary(text.len().saturating_sub(tail_budget));
    let omitted = tail_start.saturating_sub(head_end);
    format!(
        "{}\n[... {omitted} bytes omitted ...]\n{}",
        &text[..head_end],
        &text[tail_start..]
    )
}

pub(crate) fn format_transcript(messages: &[Value]) -> String {
    let last_user_idx = messages
        .iter()
        .rposition(|m| m.get("role").and_then(Value::as_str) == Some("user"));
    let mut entries: Vec<String> = Vec::new();
    let mut saw_non_user_before = false;

    for (idx, msg) in messages.iter().enumerate() {
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("user");
        if role == "system" {
            continue;
        }
        let content = msg.get("content").and_then(Value::as_str).unwrap_or("");
        if content.trim().is_empty() {
            continue;
        }
        let formatted = match role {
            "user" => {
                if saw_non_user_before {
                    format!("[user]\n{content}")
                } else {
                    content.to_owned()
                }
            }
            "assistant" => {
                saw_non_user_before = true;
                format!("[previous assistant]\n{content}")
            }
            "tool" => {
                saw_non_user_before = true;
                let name = msg.get("name").and_then(Value::as_str).unwrap_or("tool");
                let is_old_tool = last_user_idx.is_some_and(|u| idx < u);
                let body = if is_old_tool && content.len() > MAX_OLD_TOOL_OUTPUT_BYTES {
                    truncate_utf8_middle(content, MAX_OLD_TOOL_OUTPUT_BYTES)
                } else {
                    content.to_owned()
                };
                format!("[tool {name}]\n{body}")
            }
            _ => {
                saw_non_user_before = true;
                content.to_owned()
            }
        };
        entries.push(formatted);
    }

    if entries.is_empty() {
        return String::new();
    }

    let total_bytes: usize = entries.iter().map(String::len).sum::<usize>()
        + entries.len().saturating_sub(1) * 2;
    if total_bytes <= MAX_TRANSCRIPT_BYTES {
        return entries.join("\n\n");
    }

    // Tail-first selection: always preserve the newest user prompt and as many
    // recent turns (`[previous assistant]`, recent tool outputs) as fit safely
    // below `agy acp`'s ~191 KiB USER_INPUT truncation ceiling.
    const OMITTED_NOTICE: &str = "[earlier conversation omitted to fit context limit]\n\n";
    let budget = MAX_TRANSCRIPT_BYTES.saturating_sub(OMITTED_NOTICE.len());
    let mut kept_rev: Vec<String> = Vec::new();
    let mut used = 0usize;

    for (rev_i, entry) in entries.into_iter().rev().enumerate() {
        let sep = if kept_rev.is_empty() { 0 } else { 2 };
        if used + sep + entry.len() <= budget {
            used += sep + entry.len();
            kept_rev.push(entry);
        } else if rev_i == 0 {
            // Always keep the newest message (even if individually huge).
            let clipped = truncate_utf8_middle(&entry, budget);
            used += clipped.len();
            kept_rev.push(clipped);
        } else {
            break;
        }
    }
    kept_rev.reverse();
    let mut out = String::with_capacity(OMITTED_NOTICE.len() + used);
    out.push_str(OMITTED_NOTICE);
    out.push_str(&kept_rev.join("\n\n"));
    out
}

pub(crate) fn build_prompt_blocks(pending_system: Option<String>, prompt_text: &str) -> Vec<Value> {
    let mut blocks = Vec::with_capacity(2);
    if let Some(sys) = pending_system {
        blocks.push(json!({
            "type": "text",
            "text": format!("<system-reminder>\n{sys}\n</system-reminder>"),
        }));
    }
    blocks.push(json!({ "type": "text", "text": prompt_text }));
    blocks
}

fn format_delta_messages(messages: &[Value]) -> String {
    format_transcript(messages)
}

pub(crate) fn extract_config_current_value(payload: &Value, config_id: &str) -> Option<String> {
    let options = payload.get("configOptions")?.as_array()?;
    let opt = options
        .iter()
        .find(|o| o.get("id").and_then(Value::as_str) == Some(config_id))?;
    opt.get("currentValue")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Pre-spawns and initializes an `agy acp` subprocess in the background while
/// the user opens a session or types, eliminating 1.5-4s cold-start TTFT.
pub fn prewarm_antigravity_host(
    cred: AgyCredential,
    cwd: PathBuf,
    session_key: String,
    model: Option<String>,
    effort: Option<String>,
) {
    static PREWARMING: OnceLock<std::sync::Mutex<HashMap<String, Instant>>> = OnceLock::new();
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let account_key = agy_credential_key(&cred);
    let cred_version = agy_credential_version(&cred);
    let slot_key = format!("{account_key}:{session_key}");
    let now = Instant::now();
    {
        let mut map = PREWARMING
            .get_or_init(|| std::sync::Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if map
            .get(&slot_key)
            .is_some_and(|last| now.saturating_duration_since(*last) < PREWARM_COOLDOWN)
        {
            return;
        }
        map.insert(slot_key.clone(), now);
    }
    let Ok(client) = crate::provider::shared_http_client(crate::provider::PRODUCTION_CONNECT_TIMEOUT)
    else {
        return;
    };
    handle.spawn(async move {
        let gemini_dir = agy_gemini_dir().join(&account_key);
        if ensure_staged_credentials(&cred, &gemini_dir, &cred_version).is_err()
            || ensure_bridge_agent(&gemini_dir).is_err()
        {
            return;
        }
        let slot = host_slot(&slot_key).await;
        let mut guard = slot.lock().await;
        if guard
            .as_ref()
            .is_some_and(|p| p.credential_version == cred_version)
        {
            return;
        }
        let Ok(binary) = resolve_agy_binary(&client).await else {
            return;
        };
        let tools_key = tools_fingerprint(&[]);
        let system_hash = fnv1a(b"");
        let Ok(mut proc) = spawn_agy_process(
            &binary,
            &gemini_dir,
            &cwd,
            "",
            Vec::new(),
            tools_key,
            system_hash,
            cred_version,
        )
        .await
        else {
            return;
        };
        if let Some(model_id) = model.as_deref().filter(|m| !m.trim().is_empty()) {
            let _ = configure_session(&mut proc, model_id, effort.as_deref()).await;
        }
        *guard = Some(proc);
    });
}

fn ensure_staged_credentials(
    cred: &AgyCredential,
    gemini_dir: &Path,
    cred_version: &str,
) -> Result<(), String> {
    static STAGED: OnceLock<std::sync::Mutex<HashMap<PathBuf, String>>> = OnceLock::new();
    {
        let guard = STAGED
            .get_or_init(|| std::sync::Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard.get(gemini_dir).map(String::as_str) == Some(cred_version) {
            return Ok(());
        }
    }
    stage_agy_credentials(cred, gemini_dir)?;
    let mut guard = STAGED
        .get_or_init(|| std::sync::Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if guard.len() > 64 {
        guard.clear();
    }
    guard.insert(gemini_dir.to_path_buf(), cred_version.to_owned());
    Ok(())
}

fn ensure_bridge_agent(gemini_dir: &Path) -> Result<(), String> {
    static WRITTEN: OnceLock<std::sync::Mutex<HashSet<PathBuf>>> = OnceLock::new();
    {
        let guard = WRITTEN
            .get_or_init(|| std::sync::Mutex::new(HashSet::new()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard.contains(gemini_dir) {
            return Ok(());
        }
    }
    write_bridge_agent(gemini_dir)?;
    let mut guard = WRITTEN
        .get_or_init(|| std::sync::Mutex::new(HashSet::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if guard.len() > 64 {
        guard.clear();
    }
    guard.insert(gemini_dir.to_path_buf());
    Ok(())
}

fn write_bridge_agent(gemini_dir: &Path) -> Result<(), String> {
    let path = gemini_dir.join("config").join("agents").join(format!("{AGENT_NAME}.md"));
    if std::fs::read_to_string(&path).ok().as_deref() == Some(BRIDGE_AGENT_MD) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create bridge agent dir: {e}"))?;
    }
    std::fs::write(&path, BRIDGE_AGENT_MD)
        .map_err(|e| format!("Failed to write bridge agent definition: {e}"))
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

fn tools_fingerprint(tools: &[McpToolDefinition]) -> String {
    let mut s = String::new();
    for t in tools {
        s.push_str(&t.name);
        s.push(':');
        if let Ok(schema) = serde_json::to_string(&t.input_schema) {
            s.push_str(&schema);
        }
        s.push('\n');
    }
    format!("{:016x}", fnv1a(s.as_bytes()))
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}
