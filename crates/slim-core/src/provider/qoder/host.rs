//! Subprocess host, ACP JSON-RPC transport, parked MCP tool routing, and
//! live model probing for Qoder CLI (`qodercli --acp`).

use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};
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
    extract_config_option_values, format_transcript, live_session_delta, message_ids,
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

struct Routes {
    next_id: u64,
    responses: HashMap<u64, oneshot::Sender<RpcResult>>,
    updates_tx: Option<mpsc::UnboundedSender<SessionUpdateEvent>>,
    exited: bool,
}

impl Default for Routes {
    fn default() -> Self {
        Self {
            next_id: 1,
            responses: HashMap::new(),
            updates_tx: None,
            exited: false,
        }
    }
}

struct QoderProc {
    child: StdMutex<Option<Child>>,
    outbox: mpsc::UnboundedSender<String>,
    routes: Arc<StdMutex<Routes>>,
    stderr_tail: Arc<StdMutex<String>>,
    mcp_bridge: Option<Arc<QoderMcpBridge>>,
    session_id: String,
    config_payload: StdMutex<Value>,
    pending_system: StdMutex<Option<String>>,
    tools_key: String,
    system_hash: u64,
    exited: Arc<AtomicBool>,
    reader_task: tokio::task::JoinHandle<()>,
    writer_task: tokio::task::JoinHandle<()>,
    stderr_task: tokio::task::JoinHandle<()>,
}

impl QoderProc {
    async fn spawn(
        _account_key: String,
        pat_token: Option<&str>,
        system_prompt: &str,
        tools: &[McpToolDefinition],
        tools_key: String,
    ) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<SessionUpdateEvent>, Option<mpsc::UnboundedReceiver<QoderParkedToolCall>>), String> {
        let bin = resolve_qoder_cli_binary()?;
        let env = sanitize_qoder_env(pat_token);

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
        let allowed_mcp_tools: Arc<HashSet<String>> = Arc::new(
            tools.iter().map(|t| t.name.clone()).collect(),
        );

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

        let mut cmd = Command::new(&bin);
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
        let (updates_tx, updates_rx) = mpsc::unbounded_channel::<SessionUpdateEvent>();
        let routes = Arc::new(StdMutex::new(Routes {
            updates_tx: Some(updates_tx),
            ..Routes::default()
        }));
        let stderr_tail = Arc::new(StdMutex::new(String::new()));
        let exited = Arc::new(AtomicBool::new(false));

        let writer_task = tokio::spawn(write_loop(stdin, outbox_rx));
        let stderr_task = tokio::spawn(read_stderr_tail(stderr, Arc::clone(&stderr_tail)));
        let reader_task = tokio::spawn(read_loop(
            stdout,
            Arc::clone(&routes),
            outbox_tx.clone(),
            Arc::clone(&allowed_mcp_tools),
            Arc::clone(&exited),
        ));

        let mut proc = Self {
            child: StdMutex::new(Some(child)),
            outbox: outbox_tx,
            routes,
            stderr_tail,
            mcp_bridge,
            session_id: String::new(),
            config_payload: StdMutex::new(Value::Null),
            pending_system: StdMutex::new(overflow_system),
            tools_key,
            system_hash: super::super::fnv1a64(system_prompt.as_bytes()),
            exited,
            reader_task,
            writer_task,
            stderr_task,
        };

        let init_fut = async {
            proc.rpc(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": {},
                    "clientInfo": { "name": "slim", "version": "1.0" },
                }),
            )
            .await
            .map_err(|e| proc.with_stderr(format!("Qoder ACP initialize failed: {e}")))?;

            let mcp_servers = match &proc.mcp_bridge {
                Some(bridge) => vec![bridge.acp_mcp_server_config()],
                None => Vec::new(),
            };
            let new_res = proc
                .rpc(
                    "session/new",
                    json!({
                        "cwd": std::env::temp_dir().display().to_string(),
                        "mcpServers": mcp_servers,
                    }),
                )
                .await
                .map_err(|e| proc.with_stderr(format!("Qoder ACP session/new failed: {e}")))?;

            let sid = new_res
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| proc.with_stderr("Qoder ACP session/new omitted sessionId".into()))?
                .to_owned();
            proc.session_id = sid.clone();
            *lock_std(&proc.config_payload) = new_res;

            if let Ok(mode_res) = proc
                .rpc(
                    "session/set_config_option",
                    json!({
                        "sessionId": sid,
                        "configId": "mode",
                        "value": "yolo",
                    }),
                )
                .await
            {
                merge_config_options(&mut lock_std(&proc.config_payload), &mode_res);
            }
            Ok::<_, String>(())
        };

        match tokio::time::timeout(STARTUP_TIMEOUT, init_fut).await {
            Ok(Ok(())) => Ok((Arc::new(proc), updates_rx, calls_rx)),
            Ok(Err(e)) => {
                proc.shutdown_now().await;
                Err(e)
            }
            Err(_) => {
                proc.shutdown_now().await;
                Err("Qoder ACP handshake timed out after 60s".to_owned())
            }
        }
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

    fn cancel_session(&self) {
        if !self.session_id.is_empty() {
            self.notify(
                "session/cancel",
                json!({ "sessionId": self.session_id }),
            );
        }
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
        self.cancel_session();
        if let Some(bridge) = &self.mcp_bridge {
            bridge.close_calls().await;
        }
        self.exited.store(true, Ordering::Release);
        {
            let mut routes = lock_std(&self.routes);
            routes.exited = true;
            routes.responses.clear();
            routes.updates_tx.take();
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

impl Drop for QoderProc {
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
    proc: Arc<QoderProc>,
    updates: mpsc::UnboundedReceiver<SessionUpdateEvent>,
    calls: Option<mpsc::UnboundedReceiver<QoderParkedToolCall>>,
    prompt: Option<oneshot::Receiver<RpcResult>>,
    parked: HashMap<String, oneshot::Sender<McpToolOutput>>,
    delivered: Vec<u64>,
    last_completed_cleanly: bool,
    configured_model: Option<String>,
    configured_effort: Option<String>,
    last_used: Instant,
}

impl QoderConversation {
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

    async fn abandon_prompt(&mut self) -> bool {
        let Some(mut response) = self.prompt.take() else {
            return true;
        };
        self.last_completed_cleanly = false;
        self.skip_parked_calls();
        let settled = !matches!(response.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        if !settled {
            self.proc.cancel_session();
            let waited = tokio::time::timeout(ABANDON_TIMEOUT, &mut response).await;
            if waited.is_err() {
                return false;
            }
        }
        while self.updates.try_recv().is_ok() {}
        if let Some(calls) = self.calls.as_mut() {
            while let Ok(call) = calls.try_recv() {
                let _ = call.reply.send(McpToolOutput::text("Turn interrupted.", true));
            }
        }
        true
    }
}

struct QoderSlot {
    mutex: AsyncMutex<Option<QoderConversation>>,
    active_proc: StdMutex<Option<Arc<QoderProc>>>,
}

impl QoderSlot {
    fn new() -> Self {
        Self {
            mutex: AsyncMutex::new(None),
            active_proc: StdMutex::new(None),
        }
    }

    fn set_active_proc(&self, proc: Option<Arc<QoderProc>>) {
        *lock_std(&self.active_proc) = proc;
    }

    fn begin_shutdown(&self) -> Option<Arc<QoderProc>> {
        let proc = lock_std(&self.active_proc).as_ref().cloned();
        if let Some(ref p) = proc {
            p.cancel_session();
        }
        proc
    }
}

#[derive(Default)]
struct QoderPool {
    slots: HashMap<String, Arc<QoderSlot>>,
}

static POOL: OnceLock<StdMutex<QoderPool>> = OnceLock::new();

fn pool() -> &'static StdMutex<QoderPool> {
    POOL.get_or_init(|| StdMutex::new(QoderPool::default()))
}

fn max_procs() -> usize {
    std::env::var("SLIM_QODER_CLI_MAX_PROCS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(DEFAULT_MAX_PROCS)
}

fn slot_for(key: &str) -> Arc<QoderSlot> {
    let mut p = lock_std(pool());
    p.slots
        .entry(key.to_owned())
        .or_insert_with(|| Arc::new(QoderSlot::new()))
        .clone()
}

pub(crate) fn account_key_for_pat(pat: Option<&str>) -> String {
    let trimmed = pat.map(str::trim).filter(|t| !t.is_empty() && *t != QODER_LOCAL_CLI_SENTINEL);
    match trimmed {
        None => "local".to_owned(),
        Some(token) => format!("pat-{:016x}", super::super::fnv1a64(token.as_bytes())),
    }
}

pub(crate) fn release_conversation(account_key: &str, session_key: &str) {
    let key = format!("{account_key}:{session_key}");
    let slot = lock_std(pool()).slots.remove(&key);
    let Some(slot) = slot else {
        return;
    };
    let proc = slot.begin_shutdown();
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            let conv = { slot.mutex.lock().await.take() };
            slot.set_active_proc(None);
            if let Some(conv) = conv {
                conv.proc.shutdown_now().await;
            } else if let Some(p) = proc {
                p.shutdown_now().await;
            }
        });
    }
}

/// Gracefully shuts down every pooled Qoder ACP subprocess (cancelling active
/// turns first without blocking behind a 300s idle read).
pub fn shutdown_qoder_cli_pool() {
    let slots: Vec<Arc<QoderSlot>> = {
        let mut p = lock_std(pool());
        p.slots.drain().map(|(_, s)| s).collect()
    };
    for slot in &slots {
        let _ = slot.begin_shutdown();
    }
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            for slot in slots {
                let proc = {
                    let conv = slot.mutex.lock().await.take();
                    slot.set_active_proc(None);
                    conv.map(|c| c.proc)
                };
                if let Some(p) = proc {
                    p.shutdown_now().await;
                }
            }
        });
    }
}

async fn evict_idle_or_excess_slots(keep_key: &str) {
    let all: Vec<(String, Arc<QoderSlot>)> = {
        let p = lock_std(pool());
        p.slots
            .iter()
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
                Some(conv) if !conv.proc.is_alive() || conv.last_used.elapsed() >= IDLE_RETIRE => {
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
        let removed = lock_std(pool()).slots.remove(&k);
        if let Some(slot) = removed {
            let _ = slot.begin_shutdown();
            let conv = slot.mutex.lock().await.take();
            slot.set_active_proc(None);
            if let Some(conv) = conv {
                conv.proc.shutdown_now().await;
            }
        }
    }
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
        let res = run_step(None, &account_key, &slot_key, &input, &mut throwaway, &events_tx, started).await;
        if let Some(conv) = throwaway.take() {
            conv.proc.shutdown_now().await;
        }
        return res;
    }

    let slot = slot_for(&slot_key);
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
            slot.set_active_proc(None);
            failed.proc.shutdown_now().await;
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
            resumed = true;
        } else if !conv.parked.is_empty() || !conv.abandon_prompt().await {
            drop_slot = true;
        }
    }
    if drop_slot {
        if let Some(old) = slot.take() {
            if let Some(s) = slot_ref {
                s.set_active_proc(None);
            }
            old.proc.shutdown_now().await;
        }
    }

    if !resumed {
        let sys_hash = super::super::fnv1a64(input.system_prompt.as_bytes());
        let needs_respawn = match slot.as_ref() {
            None => true,
            Some(c) => {
                !c.proc.is_alive()
                    || c.proc.tools_key != input.tools_key
                    || c.proc.system_hash != sys_hash
                    || !extends(msg_ids, &c.delivered)
            }
        };
        if needs_respawn {
            if let Some(old) = slot.take() {
                if let Some(s) = slot_ref {
                    s.set_active_proc(None);
                }
                old.proc.shutdown_now().await;
            }
            if !input.ephemeral {
                evict_idle_or_excess_slots(slot_key).await;
            }
            let (proc, updates, calls) = QoderProc::spawn(
                account_key.to_owned(),
                input.pat_token.as_deref(),
                &input.system_prompt,
                &input.tools,
                input.tools_key.clone(),
            )
            .await
            .map_err(transport_error)?;
            if let Some(s) = slot_ref {
                s.set_active_proc(Some(Arc::clone(&proc)));
            }
            *slot = Some(QoderConversation {
                proc,
                updates,
                calls,
                prompt: None,
                parked: HashMap::new(),
                delivered: Vec::new(),
                last_completed_cleanly: false,
                configured_model: None,
                configured_effort: None,
                last_used: Instant::now(),
            });
        }
    }

    let conv = slot.as_mut().expect("conversation attached");
    if !resumed {
        configure_session(conv, &input.model, input.effort.as_deref())
            .await
            .map_err(transport_error)?;

        let first_prompt = conv.delivered.is_empty();
        let pending_system = if first_prompt {
            lock_std(&conv.proc.pending_system).take()
        } else {
            None
        };
        let raw_delta = &input.messages[conv.delivered.len()..];
        let delta = live_session_delta(raw_delta, !first_prompt && conv.last_completed_cleanly);
        let text = format_transcript(delta);
        conv.last_completed_cleanly = false;

        let response = conv
            .proc
            .request(
                "session/prompt",
                json!({
                    "sessionId": conv.proc.session_id,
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
        proc: Arc::clone(&conv.proc),
        armed: true,
    };
    let result = drive_turn(conv, events_tx, started, resumed).await;
    cancel.armed = false;
    if result.is_ok() && conv.prompt.is_none() {
        conv.last_completed_cleanly = true;
    }
    result
}

async fn configure_session(
    conv: &mut QoderConversation,
    model: &str,
    effort: Option<&str>,
) -> Result<(), String> {
    let model = model.trim();
    if !model.is_empty() && conv.configured_model.as_deref() != Some(model) {
        let fut = conv.proc.rpc(
            "session/set_config_option",
            json!({
                "sessionId": conv.proc.session_id,
                "configId": "model",
                "value": model,
            }),
        );
        let res = tokio::time::timeout(CONFIG_TIMEOUT, fut)
            .await
            .map_err(|_| format!("Qoder set model '{model}' timed out after 20s"))??;
        merge_config_options(&mut lock_std(&conv.proc.config_payload), &res);
        conv.configured_model = Some(model.to_owned());
        conv.configured_effort = None;
    }

    let wanted_effort = effort
        .map(|e| e.trim().to_ascii_lowercase())
        .filter(|e| !e.is_empty());
    if let Some(eff) = wanted_effort {
        if conv.configured_effort.as_deref() == Some(eff.as_str()) {
            return Ok(());
        }
        let advertised_levels = {
            let payload = lock_std(&conv.proc.config_payload);
            extract_config_option_values(&payload, "reasoning_effort")
        };
        let allowed = match advertised_levels {
            None => true,
            Some(ref levels) => levels.iter().any(|l| l.eq_ignore_ascii_case(&eff)),
        };
        if allowed {
            let fut = conv.proc.rpc(
                "session/set_config_option",
                json!({
                    "sessionId": conv.proc.session_id,
                    "configId": "reasoning_effort",
                    "value": eff,
                }),
            );
            if let Ok(Ok(res)) = tokio::time::timeout(CONFIG_TIMEOUT, fut).await {
                merge_config_options(&mut lock_std(&conv.proc.config_payload), &res);
            }
            // Match ArtexV2: reasoning_effort failure is non-fatal.
            conv.configured_effort = Some(eff);
        }
    }
    Ok(())
}

struct CancelOnDrop {
    proc: Arc<QoderProc>,
    armed: bool,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.proc.cancel_session();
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
                if matches!(kind, "usage_update" | "agent_thought_chunk" | "agent_message_chunk") {
                    saw_inference_activity = true;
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
                    let _ = events_tx.send(ProviderEvent::UsageBreakdown { usage: breakdown });
                    let _ = events_tx.send(ProviderEvent::Usage {
                        input_tokens,
                        output_tokens,
                    });
                }
                let _ = events_tx.send(ProviderEvent::Stopped {
                    reason: "stop".into(),
                });
                return Ok(emitted_any);
            }
        }
    }
}

/// Probes live advertised models and `reasoning_effort` levels from `qodercli --acp`.
pub async fn probe_qoder_models(pat_token: Option<&str>) -> Result<Vec<QoderCatalogEntry>, String> {
    let account_key = account_key_for_pat(pat_token);
    let fut = async {
        let (proc, _updates, _calls) = QoderProc::spawn(
            account_key,
            pat_token,
            "",
            &[],
            String::new(),
        )
        .await?;

        let init_payload = lock_std(&proc.config_payload).clone();
        let mut advertised = Vec::<(String, String, String)>::new();
        if let Some(arr) = init_payload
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

        let mut effort_levels = extract_config_option_values(&init_payload, "reasoning_effort")
            .map(|v| sort_canonical_efforts(&v))
            .unwrap_or_default();

        if effort_levels.is_empty() {
            if let Some((reasoning_id, _, _)) = advertised
                .iter()
                .find(|(_, _, desc)| desc.to_ascii_lowercase().contains("reasoning"))
            {
                if let Ok(Ok(res)) = tokio::time::timeout(
                    CONFIG_TIMEOUT,
                    proc.rpc(
                        "session/set_config_option",
                        json!({
                            "sessionId": proc.session_id,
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
        proc.shutdown_now().await;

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
    if lower.contains("not logged in") || lower.contains("unauthorized") || lower.contains("auth") {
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
        let raw_in = usage.get("inputTokens").and_then(Value::as_u64).unwrap_or(0);
        let out = usage.get("outputTokens").and_then(Value::as_u64).unwrap_or(0);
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
    update.get("text").and_then(Value::as_str).map(str::to_owned)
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
    routes: Arc<StdMutex<Routes>>,
    outbox: mpsc::UnboundedSender<String>,
    allowed_mcp_tools: Arc<HashSet<String>>,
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
                        let reply = server_request_reply(&id, method, params, &allowed_mcp_tools);
                        let _ = outbox.send(reply);
                    }
                    (Some("session/update"), None) => {
                        let update = message
                            .get_mut("params")
                            .and_then(|p| p.get_mut("update").map(Value::take).or_else(|| Some(p.take())));
                        if let Some(update) = update {
                            let kind = update
                                .get("sessionUpdate")
                                .or_else(|| update.get("type"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let event = match kind {
                                "agent_thought_chunk" => {
                                    SessionUpdateEvent::AgentThoughtChunk(
                                        extract_update_text(&update).unwrap_or_default(),
                                    )
                                }
                                "agent_message_chunk" => {
                                    SessionUpdateEvent::AgentMessageChunk(
                                        extract_update_text(&update).unwrap_or_default(),
                                    )
                                }
                                _ => SessionUpdateEvent::Other(update),
                            };
                            let r = lock_std(&routes);
                            if let Some(tx) = &r.updates_tx {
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
    r.updates_tx.take();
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
    allowed_mcp_tools: &HashSet<String>,
) -> String {
    let payload = if method == "session/request_permission" {
        if let Some(opt_id) = approve_slim_mcp_permission(params, allowed_mcp_tools) {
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

fn approve_slim_mcp_permission<'a>(
    params: &'a Value,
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
