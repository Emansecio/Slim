//! Stateful `agy acp` host: each Slim conversation maps onto one ACP session
//! that spans multiple runtime steps, while `McpBridge` parks tool calls at
//! each tool boundary. The sessions of an account share its `AgyServer`
//! process, so parent, subagents and compaction never restart each other.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use reqwest::Client;
use serde_json::{json, Value};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::{oneshot, Mutex as AsyncMutex};

use super::binary::{agy_gemini_dir, resolve_agy_binary};
use super::credentials::{
    agy_credential_key, agy_credential_version, stage_agy_credentials, AgyCredential,
};
use super::mcp_bridge::{McpToolDefinition, McpToolOutput, ParkedToolCall};
use super::server::{lock, AgyServer, RpcResult, SessionStreams, AGENT_NAME};
use super::{AntigravityCatalogEntry, AntigravityModel};
use crate::provider::{ProviderError, ProviderEvent, ProviderPhase};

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

const PARALLEL_TOOL_DEBOUNCE: Duration = Duration::from_millis(8);
/// Wait window when ACP `session/update` (`tool_call`) already announced more
/// parallel tool calls than have arrived on `McpBridge` so far.
const ANNOUNCED_TOOL_BATCH_WAIT: Duration = Duration::from_millis(450);
/// Hard cap for coalescing one parallel tool batch from the first arrived call.
const MAX_TOOL_COALESCE_WAIT: Duration = Duration::from_millis(1500);
const ACP_EVENT_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
/// `agy` settles a cancelled prompt within milliseconds; past this the session is discarded.
const PROMPT_CANCEL_TIMEOUT: Duration = Duration::from_secs(5);
const IDLE_RETIRE: Duration = Duration::from_secs(5 * 60);
const PREWARM_COOLDOWN: Duration = Duration::from_secs(30);

pub struct AcpStepInput {
    pub model: String,
    pub effort: Option<String>,
    pub system_prompt: String,
    pub messages: Vec<Value>,
    pub tools: Arc<Vec<McpToolDefinition>>,
    pub credential: AgyCredential,
    pub cwd: PathBuf,
    pub session_key: String,
    /// Runs the step in a throwaway ACP session (compaction), leaving the
    /// session of `session_key` untouched.
    pub ephemeral: bool,
}

/// The staged `agy` home of one Google account.
struct Account {
    key: String,
    gemini_dir: PathBuf,
    credential_version: String,
}

impl Account {
    /// Stages the credential and the bridge agent definition that `agy acp`
    /// reads when it starts. A refreshed token only rewrites the staged file:
    /// running processes keep their sessions and renew their own token.
    fn stage(cred: &AgyCredential) -> Result<Self, String> {
        let key = agy_credential_key(cred);
        let gemini_dir = agy_gemini_dir().join(&key);
        let credential_version = agy_credential_version(cred);
        ensure_staged_credentials(cred, &gemini_dir, &credential_version)?;
        ensure_bridge_agent(&gemini_dir)?;
        Ok(Self {
            key,
            gemini_dir,
            credential_version,
        })
    }
}

/// One Slim conversation mapped onto one ACP session.
struct Conversation {
    server: Arc<AgyServer>,
    session_id: String,
    streams: SessionStreams,
    advertised_models: Option<Vec<String>>,
    configured_model: Option<String>,
    configured_effort: Option<String>,
    system_hash: u64,
    /// Identity of each Slim message the ACP session already reflects.
    delivered: Vec<u64>,
    /// Response channel of the `session/prompt` in flight, if any.
    prompt: Option<oneshot::Receiver<RpcResult>>,
    /// Tool calls parked on the bridge, waiting for Slim's next step.
    parked: HashMap<String, oneshot::Sender<McpToolOutput>>,
    last_used: Instant,
}

impl Conversation {
    async fn open(server: Arc<AgyServer>, cwd: &Path) -> Result<Self, String> {
        let created = server
            .rpc(
                "session/new",
                json!({ "cwd": cwd.display().to_string(), "mcpServers": [] }),
            )
            .await?;
        let session_id = created
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or("agy acp `session/new` returned no session id")?
            .to_owned();
        let streams = server.open_session(&session_id);
        let mut conversation = Self {
            server,
            session_id,
            streams,
            advertised_models: None,
            configured_model: None,
            configured_effort: None,
            system_hash: 0,
            delivered: Vec::new(),
            prompt: None,
            parked: HashMap::new(),
            last_used: Instant::now(),
        };
        conversation.adopt_config(&created);
        Ok(conversation)
    }

    /// Moves the idle session to another process of the account. `agy`
    /// persists sessions on disk, so the new process restores the native
    /// history (and resets model and effort to the session defaults).
    async fn move_to(&mut self, server: Arc<AgyServer>, cwd: &Path) -> Result<(), String> {
        self.server.close_session(&self.session_id);
        // `agy` replays the history as updates before it answers; they have
        // no route yet and are dropped.
        let loaded = server
            .rpc(
                "session/load",
                json!({
                    "sessionId": self.session_id,
                    "cwd": cwd.display().to_string(),
                    "mcpServers": [],
                }),
            )
            .await?;
        self.streams = server.open_session(&self.session_id);
        self.server = server;
        self.adopt_config(&loaded);
        Ok(())
    }

    fn adopt_config(&mut self, payload: &Value) {
        self.advertised_models = extract_config_option_values(payload, "model");
        self.configured_model = extract_config_current_value(payload, "model");
        self.configured_effort = extract_config_current_value(payload, "thought_level");
    }

    /// Whether `messages` end with results for tool calls parked here.
    fn has_parked_results(&self, messages: &[Value]) -> bool {
        trailing_tool_messages(messages)
            .filter_map(|m| m.get("tool_call_id").and_then(Value::as_str))
            .any(|id| self.parked.contains_key(id))
    }

    fn deliver_parked_results(&mut self, messages: &[Value]) {
        for msg in trailing_tool_messages(messages) {
            let Some(id) = msg.get("tool_call_id").and_then(Value::as_str) else {
                continue;
            };
            if let Some(reply) = self.parked.remove(id) {
                let content = msg.get("content").and_then(Value::as_str).unwrap_or("");
                let _ = reply.send(McpToolOutput::text(content, false));
            }
        }
        self.skip_parked_calls();
    }

    /// Answers the parked calls the runtime returned no result for.
    fn skip_parked_calls(&mut self) {
        for (_, reply) in self.parked.drain() {
            let _ = reply.send(McpToolOutput::text("Tool call skipped by host.", true));
        }
    }

    /// Cancels the prompt the runtime walked away from (an interrupted turn)
    /// and waits until `agy` settles it, since a session takes no new prompt
    /// before that. Returns whether the session is ready for one.
    async fn abandon_prompt(&mut self) -> bool {
        let Some(mut response) = self.prompt.take() else {
            return true;
        };
        self.skip_parked_calls();
        let mut settled = !matches!(response.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        if !settled {
            self.server
                .notify("session/cancel", json!({ "sessionId": self.session_id }));
            settled = tokio::time::timeout(PROMPT_CANCEL_TIMEOUT, response)
                .await
                .is_ok();
        }
        // Whatever the abandoned turn still emitted belongs to no step.
        while self.streams.updates.try_recv().is_ok() {}
        while self.streams.calls.try_recv().is_ok() {}
        settled
    }
}

impl Drop for Conversation {
    fn drop(&mut self) {
        if self.prompt.is_some() {
            self.server
                .notify("session/cancel", json!({ "sessionId": self.session_id }));
        }
        self.server.close_session(&self.session_id);
    }
}

type ConversationSlot = Arc<AsyncMutex<Option<Conversation>>>;

#[derive(Default)]
struct Pool {
    servers: Vec<Arc<AgyServer>>,
    conversations: HashMap<String, ConversationSlot>,
}

fn pool() -> MutexGuard<'static, Pool> {
    static POOL: OnceLock<Mutex<Pool>> = OnceLock::new();
    lock(POOL.get_or_init(Mutex::default))
}

fn slot_key(account_key: &str, session_key: &str) -> String {
    format!("{account_key}:{session_key}")
}

fn conversation_slot(key: &str) -> ConversationSlot {
    let mut pool = pool();
    if pool.conversations.len() > 16 {
        // Dropping a conversation closes its ACP session. A slot someone
        // else holds is in use or about to be.
        pool.conversations.retain(|other, slot| {
            other == key
                || Arc::strong_count(slot) > 1
                || slot.try_lock().is_ok_and(|conversation| {
                    conversation
                        .as_ref()
                        .is_some_and(|c| c.last_used.elapsed() <= IDLE_RETIRE)
                })
        });
    }
    Arc::clone(pool.conversations.entry(key.to_owned()).or_default())
}

/// Non-blocking check whether `(account_key, session_key)` currently has a live
/// `agy acp` turn parked on MCP tool results, allowing the adapter to take its
/// lightweight tool-continuation prepare path.
pub(crate) fn has_active_parked_prompt(account_key: &str, session_key: &str) -> bool {
    let Some(slot) = pool()
        .conversations
        .get(&slot_key(account_key, session_key))
        .cloned()
    else {
        return false;
    };
    let Ok(conversation) = slot.try_lock() else {
        return false;
    };
    conversation
        .as_ref()
        .is_some_and(|c| c.prompt.is_some() && !c.parked.is_empty())
}

/// Closes the ACP session of a conversation no adapter will address again.
pub(crate) fn release_conversation(account_key: &str, session_key: &str) {
    let released = pool()
        .conversations
        .remove(&slot_key(account_key, session_key));
    drop(released);
}

/// The live processes of the account, after forgetting the ones that exited
/// or have hosted no session for a while.
fn account_servers(account_key: &str) -> Vec<Arc<AgyServer>> {
    let mut pool = pool();
    pool.servers
        .retain(|server| server.is_alive() && !server.unused_for(IDLE_RETIRE));
    pool.servers
        .iter()
        .filter(|server| server.account_key == account_key)
        .cloned()
        .collect()
}

async fn spawn_server(
    client: &Client,
    account: &Account,
    cwd: &Path,
    tools: Vec<McpToolDefinition>,
    tools_key: String,
) -> Result<Arc<AgyServer>, String> {
    let binary = resolve_agy_binary(client).await?;
    let server = AgyServer::spawn(
        &binary,
        &account.gemini_dir,
        cwd,
        account.key.clone(),
        account.credential_version.clone(),
        tools,
        tools_key,
    )
    .await?;
    pool().servers.push(Arc::clone(&server));
    Ok(server)
}

/// Serializes choosing a process and putting a session on it, so concurrent
/// conversations share one spawn and never swap the tools another is about
/// to prompt with.
static ATTACHING: AsyncMutex<()> = AsyncMutex::const_new(());

/// The account's process that advertises `tools`, cheapest first: one that
/// already does, one whose tools can be swapped in place, or a new one.
/// `own_session` is the caller's session, which does not pin the tools.
async fn server_with_tools(
    client: &Client,
    account: &Account,
    cwd: &Path,
    tools: &[McpToolDefinition],
    tools_key: &str,
    own_session: Option<&str>,
) -> Result<Arc<AgyServer>, String> {
    let servers = account_servers(&account.key);
    if let Some(server) = servers.iter().find(|s| s.tools_key() == tools_key) {
        return Ok(Arc::clone(server));
    }
    if let Some(server) = servers.iter().find(|s| s.serves_only(own_session)) {
        server.set_tools(tools.to_vec(), tools_key.to_owned()).await;
        return Ok(Arc::clone(server));
    }
    spawn_server(client, account, cwd, tools.to_vec(), tools_key.to_owned()).await
}

/// Leaves in `slot` a session ready for the step's prompt, on a process that
/// advertises the step's tools. The existing session is kept while it still
/// reflects a prefix of Slim's history; otherwise a new one starts empty.
async fn attach(
    client: &Client,
    account: &Account,
    input: &AcpStepInput,
    message_ids: &[u64],
    slot: &mut Option<Conversation>,
) -> Result<(), String> {
    let _attaching = ATTACHING.lock().await;
    let system_hash = fnv1a(input.system_prompt.as_bytes());
    let reusable = slot.as_ref().is_some_and(|c| {
        c.delivered.is_empty()
            || (c.system_hash == system_hash && extends(message_ids, &c.delivered))
    });
    if !reusable {
        *slot = None;
    }
    let server = server_with_tools(
        client,
        account,
        &input.cwd,
        &input.tools,
        &tools_fingerprint(&input.tools),
        slot.as_ref().map(|c| c.session_id.as_str()),
    )
    .await?;
    // Out of the slot while it moves: a move that fails, or that the runtime
    // drops halfway, leaves no half-moved session behind.
    if let Some(mut moving) = slot.take_if(|c| !Arc::ptr_eq(&c.server, &server)) {
        if moving.move_to(Arc::clone(&server), &input.cwd).await.is_ok() {
            *slot = Some(moving);
        }
    }
    let conversation = match slot {
        Some(conversation) => conversation,
        None => slot.insert(Conversation::open(server, &input.cwd).await?),
    };
    conversation.system_hash = system_hash;
    conversation.server.mark_prompted(&conversation.session_id);
    Ok(())
}

/// Whether `messages` is `delivered` plus at least one newer message.
fn extends(messages: &[u64], delivered: &[u64]) -> bool {
    messages.len() > delivered.len() && messages.starts_with(delivered)
}

/// Identity of each message, for telling whether an ACP session still
/// reflects Slim's history. Tool and assistant bodies are left out: the
/// runtime rewrites old ones in place (elision) while `agy` keeps the
/// originals, so only the conversation's shape and its user turns count.
pub(crate) fn message_ids(messages: &[Value]) -> Vec<u64> {
    messages
        .iter()
        .map(|message| {
            let role = message.get("role").and_then(Value::as_str).unwrap_or("user");
            let field = |name| message.get(name).and_then(Value::as_str);
            let mut hasher = DefaultHasher::new();
            role.hash(&mut hasher);
            field("tool_call_id").hash(&mut hasher);
            if !matches!(role, "tool" | "assistant") {
                field("content").hash(&mut hasher);
            }
            hasher.finish()
        })
        .collect()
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

/// Runs one Slim runtime turn over `agy acp`, streaming `ProviderEvent`s into `events_tx`.
pub async fn run_acp_step(
    client: &Client,
    input: AcpStepInput,
    events_tx: UnboundedSender<ProviderEvent>,
) -> Result<bool, ProviderError> {
    let started = Instant::now();
    let account = Account::stage(&input.credential).map_err(transport_error)?;
    let shared;
    let mut held;
    let mut throwaway = None;
    let slot = if input.ephemeral {
        &mut throwaway
    } else {
        shared = conversation_slot(&slot_key(&account.key, &input.session_key));
        held = shared.lock().await;
        &mut *held
    };
    let result = run_step(client, &account, &input, slot, &events_tx, started).await;
    if result.is_err() {
        if let Some(failed) = slot.take() {
            // A process started with an older credential may hold a token it
            // could not renew: stop handing it new sessions.
            if failed.server.credential_version != account.credential_version {
                pool()
                    .servers
                    .retain(|server| !Arc::ptr_eq(server, &failed.server));
            }
        }
    }
    result
}

async fn run_step(
    client: &Client,
    account: &Account,
    input: &AcpStepInput,
    slot: &mut Option<Conversation>,
    events_tx: &UnboundedSender<ProviderEvent>,
    started: Instant,
) -> Result<bool, ProviderError> {
    let message_ids = message_ids(&input.messages);
    // The previous step stopped at a tool boundary (or was interrupted) with
    // its prompt still in flight.
    let mut resumed = false;
    if let Some(conversation) = slot.as_mut().filter(|c| c.prompt.is_some()) {
        if conversation.has_parked_results(&input.messages) {
            conversation.deliver_parked_results(&input.messages);
            resumed = true;
        } else if !conversation.abandon_prompt().await {
            *slot = None;
        }
    }
    if !resumed {
        attach(client, account, input, &message_ids, slot)
            .await
            .map_err(transport_error)?;
    }
    let conversation = slot.as_mut().expect("conversation attached");
    if !resumed {
        configure_session(conversation, &input.model, input.effort.as_deref())
            .await
            .map_err(transport_error)?;
        // A new session gets the system prompt and the whole transcript; a
        // live one only what Slim added since.
        let first_prompt = conversation.delivered.is_empty();
        let system = (first_prompt && !input.system_prompt.trim().is_empty())
            .then(|| input.system_prompt.clone());
        let text = format_transcript(&input.messages[conversation.delivered.len()..]);
        let response = conversation
            .server
            .request(
                "session/prompt",
                json!({
                    "sessionId": conversation.session_id,
                    "prompt": build_prompt_blocks(system, &text),
                }),
            )
            .map_err(transport_error)?;
        conversation.prompt = Some(response);
    }
    conversation.delivered = message_ids;
    conversation.last_used = Instant::now();
    // The session is set up and `agy` has the step's input: what follows is model time.
    let _ = events_tx.send(ProviderEvent::Phase {
        phase: ProviderPhase::HeadersReceived,
        elapsed_ms: elapsed_ms(started),
    });

    let mut cancel = CancelOnDrop {
        server: Arc::clone(&conversation.server),
        session_id: conversation.session_id.clone(),
        armed: true,
    };
    let result = drive_turn(conversation, events_tx, started).await;
    cancel.armed = false;
    result
}

/// Tells `agy` to stop generating when the runtime drops a step mid-turn
/// (the user interrupted): the next step then finds the prompt settled
/// instead of a turn still running.
struct CancelOnDrop {
    server: Arc<AgyServer>,
    session_id: String,
    armed: bool,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.server
                .notify("session/cancel", json!({ "sessionId": self.session_id }));
        }
    }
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

enum TurnEvent {
    Update(Value),
    ToolCall(ParkedToolCall),
    Done(RpcResult),
    Deadline,
}

/// Streams the prompt in flight until it ends or stops at a tool boundary.
async fn drive_turn(
    conversation: &mut Conversation,
    events_tx: &UnboundedSender<ProviderEvent>,
    started: Instant,
) -> Result<bool, ProviderError> {
    let Conversation {
        streams,
        prompt,
        parked,
        ..
    } = conversation;
    let Some(response) = prompt.as_mut() else {
        return Err(transport_error("Antigravity CLI has no prompt in flight".into()));
    };
    let mut output = TurnOutput {
        events: events_tx,
        emitted_any: false,
        in_reasoning: false,
        text_tail: String::new(),
    };
    let mut awaiting_first_byte = true;
    let mut tool_index = 0u32;
    let mut debounce_deadline: Option<tokio::time::Instant> = None;
    let mut first_tool_at: Option<tokio::time::Instant> = None;
    let mut received_mcp_calls = 0usize;
    let mut announced_tool_ids: HashSet<String> = HashSet::new();
    let mut announced_anon_seq = 0usize;

    loop {
        let deadline = debounce_deadline
            .unwrap_or_else(|| tokio::time::Instant::now() + ACP_EVENT_IDLE_TIMEOUT);
        // Updates first: `agy` emits a turn's last chunks before its response.
        let event = tokio::select! {
            biased;
            update = streams.updates.recv() => update.map(TurnEvent::Update),
            call = streams.calls.recv() => call.map(TurnEvent::ToolCall),
            result = &mut *response => result.ok().map(TurnEvent::Done),
            _ = tokio::time::sleep_until(deadline) => Some(TurnEvent::Deadline),
        };
        // The process exited: its routes and pending responses are gone.
        let Some(event) = event else {
            return Err(ProviderError::Transport {
                safe_to_retry: !output.emitted_any,
                message: "Antigravity CLI subprocess exited unexpectedly".into(),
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
                    safe_to_retry: !output.emitted_any,
                    message: format!(
                        "Antigravity CLI timed out waiting for ACP event after {}s",
                        ACP_EVENT_IDLE_TIMEOUT.as_secs()
                    ),
                });
            }
            TurnEvent::Deadline => {
                output.end_reasoning();
                let _ = events_tx.send(ProviderEvent::Stopped {
                    reason: "tool_calls".into(),
                });
                return Ok(output.emitted_any);
            }
            TurnEvent::ToolCall(call) => {
                output.end_reasoning();
                let args =
                    serde_json::to_string(&call.arguments).unwrap_or_else(|_| "{}".to_owned());
                let _ = events_tx.send(ProviderEvent::ToolCallDelta {
                    index: Some(tool_index),
                    id: Some(call.call_id.clone()),
                    name: Some(call.name),
                    arguments: args,
                });
                tool_index = tool_index.saturating_add(1);
                parked.insert(call.call_id, call.reply);
                output.emitted_any = true;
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
            TurnEvent::Update(update) => {
                let kind = update
                    .get("sessionUpdate")
                    .or_else(|| update.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if kind != "tool_call" {
                    output.on_chunk(kind, &update)?;
                    continue;
                }
                let id = extract_announced_tool_call_id(&update).unwrap_or_else(|| {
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
            TurnEvent::Done(result) => {
                *prompt = None;
                return output.finish(result);
            }
        }
    }
}

/// What one step has streamed to the runtime so far.
struct TurnOutput<'a> {
    events: &'a UnboundedSender<ProviderEvent>,
    emitted_any: bool,
    in_reasoning: bool,
    /// Tail of the reply, where `agy` prints quota notices.
    text_tail: String,
}

impl TurnOutput<'_> {
    fn end_reasoning(&mut self) {
        if self.in_reasoning {
            self.in_reasoning = false;
            let _ = self.events.send(ProviderEvent::ReasoningEnded);
        }
    }

    fn on_chunk(&mut self, kind: &str, update: &Value) -> Result<(), ProviderError> {
        let Some(text) = extract_update_text(update).filter(|text| !text.is_empty()) else {
            return Ok(());
        };
        match kind {
            "agent_thought_chunk" => {
                if !self.in_reasoning {
                    self.in_reasoning = true;
                    let _ = self.events.send(ProviderEvent::ReasoningStarted);
                }
                let _ = self.events.send(ProviderEvent::ReasoningDelta(text));
                self.emitted_any = true;
            }
            "agent_message_chunk" => {
                self.end_reasoning();
                if let Some(err) = quota_notice_error(&text) {
                    return Err(err);
                }
                self.text_tail.push_str(&text);
                if self.text_tail.len() > 2048 {
                    let cut = self.text_tail.len() - 1024;
                    let cut = self.text_tail.ceil_char_boundary(cut);
                    self.text_tail.drain(..cut);
                }
                let _ = self.events.send(ProviderEvent::TextDelta(text));
                self.emitted_any = true;
            }
            _ => {}
        }
        Ok(())
    }

    /// Ends the step with the outcome of its `session/prompt`.
    fn finish(mut self, result: RpcResult) -> Result<bool, ProviderError> {
        self.end_reasoning();
        let result = result.map_err(|message| {
            quota_notice_error(&message).unwrap_or(ProviderError::Remote { message })
        })?;
        if let Some(rate) = quota_notice_error(&self.text_tail) {
            return Err(rate);
        }
        // Slim cancels by dropping the step, so nobody is left to read a
        // cancelled outcome: here it means `agy` gave the turn up by itself.
        if result.get("stopReason").and_then(Value::as_str) == Some("cancelled") {
            return Err(ProviderError::Transport {
                safe_to_retry: !self.emitted_any,
                message: "Antigravity CLI cancelled the turn".into(),
            });
        }
        let _ = self.events.send(ProviderEvent::Stopped {
            reason: "stop".into(),
        });
        Ok(self.emitted_any)
    }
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
    let server = AgyServer::spawn(
        &binary,
        &gemini_dir,
        &cwd,
        account_key,
        agy_credential_version(cred),
        Vec::new(),
        tools_fingerprint(&[]),
    )
    .await?;
    let session = Conversation::open(server, &cwd).await?;
    let advertised = session.advertised_models.clone().unwrap_or_default();
    Ok(collapse_advertised_models(&advertised))
}

async fn configure_session(
    conversation: &mut Conversation,
    model_id: &str,
    effort: Option<&str>,
) -> Result<(), String> {
    let agy_model = agy_model_value(model_id, effort, conversation.advertised_models.as_deref());
    if conversation.configured_model.as_deref() != Some(agy_model.as_str()) {
        let resp = conversation
            .server
            .rpc(
                "session/set_config_option",
                json!({
                    "sessionId": conversation.session_id,
                    "configId": "model",
                    "value": agy_model,
                }),
            )
            .await?;
        if let Some(updated) = extract_config_option_values(&resp, "model") {
            conversation.advertised_models = Some(updated);
        }
        if let Some(current_effort) = extract_config_current_value(&resp, "thought_level") {
            conversation.configured_effort = Some(current_effort);
        }
        conversation.configured_model = Some(agy_model.clone());
    }
    if agy_model == model_id {
        if let Some(eff) = effort {
            if conversation.configured_effort.as_deref() != Some(eff) {
                let _ = conversation
                    .server
                    .rpc(
                        "session/set_config_option",
                        json!({
                            "sessionId": conversation.session_id,
                            "configId": "thought_level",
                            "value": eff,
                        }),
                    )
                    .await;
                conversation.configured_effort = Some(eff.to_owned());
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

/// Starts the account's `agy acp` process in the background while the user
/// opens a session or types, taking the cold start (about 1.5s) out of the
/// first turn. With a `session_key` it also leaves that conversation's ACP
/// session open and configured.
pub fn prewarm_antigravity_host(
    cred: AgyCredential,
    cwd: PathBuf,
    session_key: Option<String>,
    model: Option<String>,
    effort: Option<String>,
) {
    static PREWARMING: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let slot_key = slot_key(
        &agy_credential_key(&cred),
        session_key.as_deref().unwrap_or_default(),
    );
    let now = Instant::now();
    {
        let mut map = lock(PREWARMING.get_or_init(Mutex::default));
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
        let Ok(account) = Account::stage(&cred) else {
            return;
        };
        let slot = session_key.map(|_| conversation_slot(&slot_key));
        let mut held = match &slot {
            Some(slot) => Some(slot.lock().await),
            None => None,
        };
        if held.as_ref().is_some_and(|conversation| conversation.is_some()) {
            return;
        }
        let _attaching = ATTACHING.lock().await;
        // Any process of the account will do: the first turn swaps in its tools.
        let server = match account_servers(&account.key).into_iter().next() {
            // Already warm, and no conversation to prepare a session for.
            Some(_) if held.is_none() => return,
            Some(server) => server,
            None => {
                let spawned =
                    spawn_server(&client, &account, &cwd, Vec::new(), tools_fingerprint(&[])).await;
                let Ok(server) = spawned else {
                    return;
                };
                server
            }
        };
        // A process pays its cold start on the first session it opens.
        let Ok(mut conversation) = Conversation::open(server, &cwd).await else {
            return;
        };
        let Some(held) = held.as_mut() else {
            return;
        };
        if let Some(model_id) = model.as_deref().filter(|m| !m.trim().is_empty()) {
            let _ = configure_session(&mut conversation, model_id, effort.as_deref()).await;
        }
        **held = Some(conversation);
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

#[cfg(test)]
mod tests {
    use super::*;

    fn history() -> Vec<Value> {
        vec![
            json!({ "role": "user", "content": "read a.rs" }),
            json!({ "role": "assistant", "content": "" }),
            json!({ "role": "tool", "tool_call_id": "call-1", "content": "fn main() {}" }),
        ]
    }

    #[test]
    fn message_ids_survive_rewritten_tool_and_assistant_bodies() {
        let delivered = message_ids(&history());
        let mut later = history();
        // The runtime elides old tool output and may trim an assistant reply in place.
        later[1]["content"] = json!("[elided]");
        later[2]["content"] = json!("[tool output elided]");
        later.push(json!({ "role": "user", "content": "now b.rs" }));
        assert!(extends(&message_ids(&later), &delivered));
    }

    #[test]
    fn message_ids_change_when_the_history_is_rewritten() {
        let delivered = message_ids(&history());
        let mut edited_user = history();
        edited_user[0]["content"] = json!("read b.rs");
        edited_user.push(json!({ "role": "user", "content": "go on" }));
        assert!(!extends(&message_ids(&edited_user), &delivered));

        let mut other_call = history();
        other_call[2]["tool_call_id"] = json!("call-2");
        other_call.push(json!({ "role": "user", "content": "go on" }));
        assert!(!extends(&message_ids(&other_call), &delivered));

        // A compacted history is shorter than what the session holds.
        let compacted = vec![json!({ "role": "user", "content": "summary" })];
        assert!(!extends(&message_ids(&compacted), &delivered));
    }

    #[test]
    fn extends_needs_something_new_on_top_of_the_delivered_prefix() {
        let delivered = message_ids(&history());
        assert!(!extends(&delivered, &delivered));
        assert!(extends(&delivered, &[]));
        assert!(!extends(&[], &[]));
    }

    #[test]
    fn tool_results_are_found_behind_a_trailing_developer_message() {
        let messages = vec![
            json!({ "role": "user", "content": "check code" }),
            json!({ "role": "tool", "tool_call_id": "old", "content": "earlier turn" }),
            json!({ "role": "assistant", "content": "" }),
            json!({ "role": "tool", "tool_call_id": "agy_call_1_4", "content": "file body" }),
            json!({ "role": "developer", "content": "Runtime budget reminder" }),
        ];
        let ids: Vec<&str> = trailing_tool_messages(&messages)
            .filter_map(|m| m["tool_call_id"].as_str())
            .collect();
        assert_eq!(ids, ["agy_call_1_4"]);
    }

    #[test]
    fn released_conversations_leave_the_pool() {
        let key = slot_key("account-under-test", "released-session");
        drop(conversation_slot(&key));
        assert!(pool().conversations.contains_key(&key));
        release_conversation("account-under-test", "released-session");
        assert!(!pool().conversations.contains_key(&key));
        assert!(!has_active_parked_prompt("account-under-test", "released-session"));
    }
}
