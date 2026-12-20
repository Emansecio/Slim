//! Stateful `agy acp` host: each Slim conversation maps onto one ACP session
//! that spans multiple runtime steps, while `McpBridge` parks tool calls at
//! each tool boundary. The sessions of an account share its `AgyServer`
//! process, so parent, subagents and compaction never restart each other.

use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::{oneshot, Mutex as AsyncMutex};

use super::binary::{agy_gemini_dir, resolve_agy_binary};
use super::credentials::{
    agy_credential_key, agy_credential_version, ensure_private_dir, stage_agy_credentials,
    write_private_file_at, AgyCredential,
};
use super::mcp_bridge::{McpToolDefinition, McpToolOutput, ParkedToolCall};
use super::server::{
    lock, AgyServer, AttachPendingGuard, RpcResult, SessionStreams, SessionUpdateEvent, AGENT_NAME,
};
use super::{AntigravityCatalogEntry, AntigravityModel};
use crate::provider::acp::{
    append_stderr_tail, classify_acp_setup_error, collect_trailing_developer_notes,
    deliver_parked_results, elapsed_ms, extends, extract_config_current_value,
    extract_config_option_values, has_parked_results, hex_lower, map_acp_stop_reason, message_ids,
    skip_parked_calls, transport_error, CancelOnDrop, PrewarmCooldownMap,
};
use crate::provider::{ProviderError, ProviderEvent, ProviderPhase, UsageBreakdown};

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

/// Live `agy acp 1.5.26` traces show `agy` executes `tools/call` strictly
/// serially, while loopback MCP delivers truly concurrent calls in ~0.1ms.
/// Keep the unannounced debounce at 1ms to avoid dead wait on every tool turn.
const PARALLEL_TOOL_DEBOUNCE: Duration = Duration::from_millis(1);
/// Tight wait window when ACP `session/update` (`tool_call`) announced more
/// calls than have arrived on `McpBridge` so far; collapses to 1ms per server
/// once serial dispatch is observed.
const ANNOUNCED_TOOL_BATCH_WAIT: Duration = Duration::from_millis(3);
/// Hard cap for coalescing one parallel tool batch from the first arrived call.
const MAX_TOOL_COALESCE_WAIT: Duration = Duration::from_millis(15);
const ACP_EVENT_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
/// `agy` settles a cancelled prompt within milliseconds; past this the session is discarded.
const PROMPT_CANCEL_TIMEOUT: Duration = Duration::from_secs(5);
/// Keep live `agy acp` processes and conversations warm longer than Slim
/// Desktop's 15-minute engine idle life so pausing mid-session never forces a
/// ~1.8s cold restart or loses server-side KV cache.
const IDLE_RETIRE: Duration = Duration::from_secs(20 * 60);
const PREWARM_COOLDOWN: Duration = Duration::from_secs(30);
const SESSION_LOAD_TIMEOUT: Duration = Duration::from_secs(15);
const PERSISTED_SESSION_DIR: &str = "slim-sessions";
const PERSISTED_SESSION_TTL_SECS: u64 = 7 * 24 * 60 * 60;
const MAX_PERSISTED_SESSIONS: usize = 128;
const MAX_PERSISTED_DELIVERED: usize = 4_096;
const MAX_PERSISTED_FILE_BYTES: u64 = 256 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct PersistedSession {
    account_key: String,
    session_key: String,
    session_id: String,
    cwd: String,
    system_hash: u64,
    delivered: Vec<u64>,
    updated_at_ms: u64,
}

pub struct AcpStepInput {
    pub model: String,
    pub effort: Option<String>,
    pub system_prompt: String,
    pub messages: Vec<Arc<Value>>,
    pub precomputed_message_ids: Vec<u64>,
    pub tools: Arc<Vec<McpToolDefinition>>,
    pub tools_key: String,
    pub credential: AgyCredential,
    pub cwd: PathBuf,
    pub session_key: String,
    /// Runs the step in a throwaway ACP session (compaction, title/micro calls),
    /// leaving the session of `session_key` and warm spares untouched.
    pub ephemeral: bool,
    /// Persists the native `agy` `sessionId` across pool eviction and Slim
    /// restarts (enabled only for shared, non-ephemeral Slim session IDs).
    pub persist_session: bool,
}

/// The staged `agy` home of one Google account.
struct Account {
    key: String,
    gemini_dir: PathBuf,
    credential_version: String,
}

impl Account {
    /// Isolated empty working directory passed to `agy acp` so it never scans
    /// the user's git repository during `initialize` or `session/new` (Slim
    /// executes all workspace tools itself and injects repo context explicitly).
    fn bridge_cwd(&self) -> PathBuf {
        self.gemini_dir.join("bridge_cwd")
    }

    /// Stages the credential and the bridge agent definition that `agy acp`
    /// reads when it starts. A refreshed token only rewrites the staged file:
    /// running processes keep their sessions and renew their own token.
    fn stage(cred: &AgyCredential) -> Result<Self, String> {
        let key = agy_credential_key(cred);
        let gemini_dir = agy_gemini_dir().join(&key);
        let credential_version = agy_credential_version(cred);
        ensure_staged_credentials(cred, &gemini_dir, &credential_version)?;
        ensure_bridge_agent(&gemini_dir)?;
        let _ = ensure_bridge_cwd(&gemini_dir.join("bridge_cwd"));
        Ok(Self {
            key,
            gemini_dir,
            credential_version,
        })
    }

    async fn stage_async(cred: &AgyCredential) -> Result<Self, String> {
        let cloned = cred.clone();
        tokio::task::spawn_blocking(move || Self::stage(&cloned))
            .await
            .map_err(|e| format!("Antigravity credential staging task failed: {e}"))?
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
    /// Whether the previous prompt on this live ACP session completed cleanly
    /// (`TurnEvent::Done(Ok)`), so `agy` already holds its own assistant reply.
    last_completed_cleanly: bool,
    /// Number of runtime steps served within the currently open `session/prompt`
    /// (`1` on the initial prompt, incremented on each parked-tool resume).
    /// When `> 1`, ACP `result.usage` is cumulative across all internal calls.
    prompt_steps: u32,
    /// Number of `usage_update` notifications with `used > 0` observed during
    /// the currently open `session/prompt`. If `> 1` even on step 1 (e.g.
    /// `agy`-internal tools/retries), `result.usage` is also cumulative.
    prompt_usage_updates: u32,
    last_used: Instant,
}

impl Conversation {
    async fn open(server: Arc<AgyServer>, cwd: &Path) -> Result<Self, String> {
        Self::open_with_options(server, cwd, false).await
    }

    async fn open_with_options(
        server: Arc<AgyServer>,
        cwd: &Path,
        tools_disabled: bool,
    ) -> Result<Self, String> {
        Self::open_with_policy(server, cwd, tools_disabled, None).await
    }

    async fn open_with_policy(
        server: Arc<AgyServer>,
        cwd: &Path,
        tools_disabled: bool,
        allowed_tools: Option<HashSet<String>>,
    ) -> Result<Self, String> {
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
        let streams = server.open_session_with_policy(&session_id, tools_disabled, allowed_tools);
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
            last_completed_cleanly: false,
            prompt_steps: 0,
            prompt_usage_updates: 0,
            last_used: Instant::now(),
        };
        conversation.adopt_config(&created);
        Ok(conversation)
    }

    async fn load_with_policy(
        server: Arc<AgyServer>,
        cwd: &Path,
        record: &PersistedSession,
        tools_disabled: bool,
        allowed_tools: Option<HashSet<String>>,
    ) -> Result<Self, String> {
        // `agy` replays the history as updates before it answers; they have
        // no route yet and are dropped.
        let loaded = server
            .rpc_with_timeout(
                "session/load",
                json!({
                    "sessionId": record.session_id,
                    "cwd": cwd.display().to_string(),
                    "mcpServers": [],
                }),
                SESSION_LOAD_TIMEOUT,
            )
            .await?;
        let streams =
            server.open_session_with_policy(&record.session_id, tools_disabled, allowed_tools);
        let mut conversation = Self {
            server,
            session_id: record.session_id.clone(),
            streams,
            advertised_models: None,
            configured_model: None,
            configured_effort: None,
            system_hash: record.system_hash,
            delivered: record.delivered.clone(),
            prompt: None,
            parked: HashMap::new(),
            last_completed_cleanly: true,
            prompt_steps: 0,
            prompt_usage_updates: 0,
            last_used: Instant::now(),
        };
        conversation.adopt_config(&loaded);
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
            .rpc_with_timeout(
                "session/load",
                json!({
                    "sessionId": self.session_id,
                    "cwd": cwd.display().to_string(),
                    "mcpServers": [],
                }),
                SESSION_LOAD_TIMEOUT,
            )
            .await?;
        self.streams = server.open_session(&self.session_id);
        self.server = server;
        self.adopt_config(&loaded);
        Ok(())
    }

    fn adopt_config(&mut self, payload: &Value) {
        self.advertised_models = extract_config_option_values(payload, "model");
        if let Some(models) = self.advertised_models.clone() {
            self.server.set_advertised_models(models);
        }
        self.configured_model = extract_config_current_value(payload, "model");
        self.configured_effort = extract_config_current_value(payload, "thought_level");
    }

    /// Whether `messages` end with results for tool calls parked here.
    fn has_parked_results(&self, messages: &[Arc<Value>]) -> bool {
        has_parked_results(&self.parked, messages)
    }

    fn deliver_parked_results(&mut self, messages: &[Arc<Value>], dev_notes: &[String]) {
        deliver_parked_results(
            &mut self.parked,
            messages,
            dev_notes,
            true,
            |content, images| McpToolOutput::text_and_images(content, images, false),
            || McpToolOutput::text("Tool call skipped by host.", true),
        );
    }

    /// Answers the parked calls the runtime returned no result for.
    fn skip_parked_calls(&mut self) {
        skip_parked_calls(&mut self.parked, || {
            McpToolOutput::text("Tool call skipped by host.", true)
        });
    }

    /// Cancels the prompt the runtime walked away from (an interrupted turn)
    /// and waits until `agy` settles it, since a session takes no new prompt
    /// before that. Returns whether the session is ready for one.
    async fn abandon_prompt(&mut self) -> bool {
        let Some(mut response) = self.prompt.take() else {
            return true;
        };
        self.last_completed_cleanly = false;
        self.prompt_steps = 0;
        self.prompt_usage_updates = 0;
        self.skip_parked_calls();
        let mut settled = !matches!(
            response.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        );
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
        if self.last_used.elapsed() > IDLE_RETIRE {
            self.server.close_idle_session(&self.session_id);
        } else {
            self.server.close_session(&self.session_id);
        }
    }
}

type ConversationSlot = Arc<AsyncMutex<Option<Conversation>>>;

#[derive(Default)]
struct Pool {
    servers: Vec<Arc<AgyServer>>,
    conversations: HashMap<String, ConversationSlot>,
    /// Prewarmed unkeyed conversations awaiting the first matching turn's claim.
    spares: HashMap<(String, PathBuf), ConversationSlot>,
}

fn pool() -> MutexGuard<'static, Pool> {
    static POOL: OnceLock<Mutex<Pool>> = OnceLock::new();
    lock(POOL.get_or_init(Mutex::default))
}

fn slot_key(account_key: &str, session_key: &str) -> String {
    format!("{account_key}:{session_key}")
}

fn canonical_cwd(cwd: &Path) -> PathBuf {
    std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf())
}

fn spare_slot_key(account_key: &str, cwd: &Path) -> (String, PathBuf) {
    (account_key.to_owned(), canonical_cwd(cwd))
}

fn take_idle_slots(
    map: &mut HashMap<impl Eq + std::hash::Hash, ConversationSlot>,
) -> Vec<ConversationSlot> {
    let mut evicted = Vec::new();
    map.retain(|_, slot| {
        if Arc::strong_count(slot) > 1 {
            return true;
        }
        let idle = slot.try_lock().is_ok_and(|conversation| {
            conversation
                .as_ref()
                .is_some_and(|c| c.last_used.elapsed() > IDLE_RETIRE)
        });
        if idle {
            evicted.push(Arc::clone(slot));
            false
        } else {
            true
        }
    });
    evicted
}

fn evict_idle_conversations(pool: &mut Pool) -> Vec<ConversationSlot> {
    let mut evicted = take_idle_slots(&mut pool.spares);
    evicted.extend(take_idle_slots(&mut pool.conversations));
    evicted
}

fn spare_slot(account_key: &str, cwd: &Path) -> ConversationSlot {
    let key = spare_slot_key(account_key, cwd);
    let (slot, evicted) = {
        let mut pool = pool();
        let evicted = evict_idle_conversations(&mut pool);
        if pool.spares.len() > 8 {
            pool.spares.retain(|other, slot| {
                other == &key
                    || Arc::strong_count(slot) > 1
                    || slot.try_lock().is_ok_and(|conversation| {
                        conversation
                            .as_ref()
                            .is_some_and(|c| c.last_used.elapsed() <= IDLE_RETIRE)
                    })
            });
        }
        (Arc::clone(pool.spares.entry(key).or_default()), evicted)
    };
    drop(evicted);
    slot
}

async fn claim_spare_conversation_for_key(
    account: &Account,
    key: (String, PathBuf),
) -> Option<Conversation> {
    let existing = pool().spares.get(&key).cloned()?;
    let mut held = existing.lock().await;
    let conv = held.take()?;
    (conv.server.is_alive()
        && conv.server.credential_version == account.credential_version
        && conv.delivered.is_empty()
        && conv.last_used.elapsed() <= IDLE_RETIRE)
        .then_some(conv)
}

async fn claim_spare_conversation(account: &Account, cwd: &Path) -> Option<Conversation> {
    let key = spare_slot_key(&account.key, cwd);
    if let Some(conv) = claim_spare_conversation_for_key(account, key).await {
        return Some(conv);
    }
    let bridge = account.bridge_cwd();
    if canonical_cwd(&bridge) != canonical_cwd(cwd) {
        let fallback_key = spare_slot_key(&account.key, &bridge);
        return claim_spare_conversation_for_key(account, fallback_key).await;
    }
    None
}

fn conversation_slot(key: &str) -> ConversationSlot {
    let (slot, evicted) = {
        let mut pool = pool();
        let evicted = evict_idle_conversations(&mut pool);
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
        (
            Arc::clone(pool.conversations.entry(key.to_owned()).or_default()),
            evicted,
        )
    };
    drop(evicted);
    slot
}

/// Closes the ACP session of a conversation no adapter will address again.
pub(crate) fn release_conversation(account_key: &str, session_key: &str) {
    let released = pool()
        .conversations
        .remove(&slot_key(account_key, session_key));
    drop(released);
}

/// Gracefully shuts down every pooled Antigravity ACP conversation, warm spare,
/// and subprocess, waiting for process termination and task cleanup.
pub async fn shutdown_antigravity_cli_pool() {
    prewarm_cooldowns().clear();
    let (conv_slots, spare_slots, mut servers) = {
        let mut p = pool();
        let conv_slots: Vec<ConversationSlot> = p.conversations.drain().map(|(_, s)| s).collect();
        let spare_slots: Vec<ConversationSlot> = p.spares.drain().map(|(_, s)| s).collect();
        let servers: Vec<Arc<AgyServer>> = p.servers.drain(..).collect();
        (conv_slots, spare_slots, servers)
    };
    for slot in conv_slots.into_iter().chain(spare_slots.into_iter()) {
        if let Ok(mut guard) = slot.try_lock() {
            if let Some(conv) = guard.take() {
                if !servers.iter().any(|s| Arc::ptr_eq(s, &conv.server)) {
                    servers.push(Arc::clone(&conv.server));
                }
                drop(conv);
            }
        }
    }
    for server in servers {
        server.shutdown_now().await;
    }
}

/// The live processes of the account, after forgetting the ones that exited
/// or have hosted no session for a while.
fn account_servers(account_key: &str) -> Vec<Arc<AgyServer>> {
    let evicted = {
        let mut pool = pool();
        evict_idle_conversations(&mut pool)
    };
    // Dropping idle conversations closes their ACP session routes before
    // checking `unused_for(IDLE_RETIRE)`.
    drop(evicted);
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
    let bridge_cwd = account.bridge_cwd();
    let spawn_cwd = if ensure_bridge_cwd_async(&bridge_cwd).await.is_ok() {
        bridge_cwd.as_path()
    } else {
        cwd
    };
    let server = AgyServer::spawn(
        &binary,
        &account.gemini_dir,
        spawn_cwd,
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

/// The account's process that advertises `tools`, cheapest first: exact
/// `tools_key` match, any live process for `no_tools` (ephemeral or
/// `forbid_tools`), a warm process whose tools are a superset (subagents),
/// an idle process whose tools can be swapped in place, or a fresh spawn.
async fn server_with_tools(
    client: &Client,
    account: &Account,
    cwd: &Path,
    tools: &[McpToolDefinition],
    tools_key: &str,
    own_session: Option<&str>,
    no_tools: bool,
) -> Result<(Arc<AgyServer>, Option<HashSet<String>>, AttachPendingGuard), String> {
    let servers = account_servers(&account.key);
    let matches_cred = |s: &&Arc<AgyServer>| s.credential_version == account.credential_version;
    if let Some(server) = servers
        .iter()
        .find(|s| matches_cred(s) && s.tools_key() == tools_key && !s.is_swapping_tools())
    {
        let guard = server.begin_attach();
        if server.tools_key() == tools_key && !server.is_swapping_tools() {
            return Ok((Arc::clone(server), None, guard));
        }
    }
    if no_tools {
        if let Some(server) = servers
            .iter()
            .find(|s| matches_cred(s) && !s.is_swapping_tools())
        {
            let guard = server.begin_attach();
            if !server.is_swapping_tools() {
            return Ok((Arc::clone(server), None, guard));
        }
        }
    } else if let Some(server) = servers
        .iter()
        .find(|s| matches_cred(s) && !s.is_swapping_tools() && s.advertises_superset(tools))
    {
        let guard = server.begin_attach();
        if !server.is_swapping_tools() && server.advertises_superset(tools) {
            let allowed: HashSet<String> = tools.iter().map(|t| t.name.clone()).collect();
            return Ok((Arc::clone(server), Some(allowed), guard));
        }
    } else if let Some((server, swap_guard)) = servers.iter().find_map(|s| {
        if !matches_cred(&s) {
            return None;
        }
        s.try_begin_tool_swap(own_session).map(|guard| (s, guard))
    }) {
        server.set_tools(tools.to_vec(), tools_key.to_owned()).await;
        let guard = server.begin_attach();
        drop(swap_guard);
        return Ok((Arc::clone(server), None, guard));
    }
    let server = spawn_server(client, account, cwd, tools.to_vec(), tools_key.to_owned()).await?;
    let guard = server.begin_attach();
    Ok((server, None, guard))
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
    let system_hash = crate::provider::fnv1a64(input.system_prompt.as_bytes());
    let tools_key = if input.tools_key.is_empty() {
        tools_fingerprint(&input.tools)
    } else {
        input.tools_key.clone()
    };
    let no_tools = input.tools.is_empty();
    let is_reusable = |c: &Conversation| {
        if !c.server.is_alive() {
            return false;
        }
        if c.delivered.is_empty() {
            c.server.credential_version == account.credential_version
        } else {
            c.system_hash == system_hash && extends(message_ids, &c.delivered)
        }
    };

    // Fast path: reuse an already-attached live session without touching the
    // global `ATTACHING` mutex, synchronized against `try_begin_tool_swap` via
    // `pending_attaches` / `tools_swapping` SeqCst barriers (`AG-1`).
    // Unprompted sessions on persistent keys bypass this once to check disk for
    // a resumable native `agy` session via `session/load`.
    if let Some(conversation) = slot
        .as_mut()
        .filter(|c| is_reusable(c) && !(input.persist_session && c.delivered.is_empty()))
    {
        let _attach_guard = conversation.server.begin_attach();
        if !conversation.server.is_swapping_tools() {
            let matched = if conversation.server.tools_key() == tools_key {
                Some((false, None))
            } else if no_tools {
                Some((true, None))
            } else if conversation.server.advertises_superset(&input.tools) {
                let allowed: HashSet<String> = input.tools.iter().map(|t| t.name.clone()).collect();
                Some((false, Some(allowed)))
            } else {
                None
            };
            if let Some((tools_disabled, allowed_tools)) = matched {
                conversation.server.set_session_tool_policy(
                    &conversation.session_id,
                    tools_disabled,
                    allowed_tools,
                );
                conversation.system_hash = system_hash;
                conversation.server.mark_prompted(&conversation.session_id);
                return Ok(());
            }
        }
    }

    let bridge_cwd = account.bridge_cwd();
    let session_cwd = if ensure_bridge_cwd_async(&bridge_cwd).await.is_ok() {
        bridge_cwd.as_path()
    } else {
        input.cwd.as_path()
    };

    // Serialize server selection / tool swap / spawn, then release `ATTACHING`
    // while `pending_attaches` pins the chosen server across `session/new` or
    // `session/load`.
    let (server, allowed_tools, _attach_guard, had_live_divergence) = {
        let _attaching = ATTACHING.lock().await;
        let had_live_divergence = slot.as_ref().is_some_and(|c| {
            !is_reusable(c) && c.server.is_alive() && !c.delivered.is_empty()
        });
        if !slot.as_ref().is_some_and(is_reusable) {
            *slot = None;
        }
        let (server, allowed_tools, guard) = server_with_tools(
            client,
            account,
            session_cwd,
            &input.tools,
            &tools_key,
            slot.as_ref().map(|c| c.session_id.as_str()),
            no_tools,
        )
        .await?;
        (server, allowed_tools, guard, had_live_divergence)
    };
    let mut skip_persisted_load = had_live_divergence;
    if had_live_divergence && input.persist_session {
        delete_persisted_session_async(account, &input.session_key).await;
    }
    // Out of the slot while it moves: a move that fails, or that the runtime
    // drops halfway, leaves no half-moved session behind. An unprompted
    // warm spare has no history to preserve, so skip `session/load` and open
    // fresh (or reload the persisted session) on the target server instead.
    if let Some(mut moving) = slot.take_if(|c| !Arc::ptr_eq(&c.server, &server)) {
        if !moving.delivered.is_empty() {
            match moving.move_to(Arc::clone(&server), session_cwd).await {
                Ok(()) => *slot = Some(moving),
                Err(_) => {
                    skip_persisted_load = true;
                    if input.persist_session && server.is_alive() {
                        delete_persisted_session_async(account, &input.session_key).await;
                    }
                }
            }
        }
    }
    if input.persist_session
        && !skip_persisted_load
        && slot.as_ref().is_none_or(|c| c.delivered.is_empty())
    {
        if let Some(record) = load_persisted_session_async(account, &input.session_key).await {
            let expected_cwd = session_cwd.display().to_string();
            let matches = record.cwd == expected_cwd
                && record.system_hash == system_hash
                && extends(message_ids, &record.delivered);
            if matches {
                match Conversation::load_with_policy(
                    Arc::clone(&server),
                    session_cwd,
                    &record,
                    no_tools,
                    allowed_tools.clone(),
                )
                .await
                {
                    Ok(mut loaded) => {
                        loaded.system_hash = system_hash;
                        loaded.server.mark_prompted(&loaded.session_id);
                        *slot = Some(loaded);
                        return Ok(());
                    }
                    Err(_) if server.is_alive() => {
                        delete_persisted_session_async(account, &input.session_key).await;
                    }
                    Err(_) => {}
                }
            } else {
                delete_persisted_session_async(account, &input.session_key).await;
            }
        }
    }
    let conversation = match slot {
        Some(conversation) => {
            conversation.server.set_session_tool_policy(
                &conversation.session_id,
                no_tools,
                allowed_tools,
            );
            conversation
        }
        None => slot.insert(
            Conversation::open_with_policy(server, session_cwd, no_tools, allowed_tools).await?,
        ),
    };
    conversation.system_hash = system_hash;
    conversation.server.mark_prompted(&conversation.session_id);
    Ok(())
}

/// Runs one Slim runtime turn over `agy acp`, streaming `ProviderEvent`s into `events_tx`.
pub async fn run_acp_step(
    client: &Client,
    input: AcpStepInput,
    events_tx: UnboundedSender<ProviderEvent>,
) -> Result<bool, ProviderError> {
    let started = Instant::now();
    let account = Account::stage_async(&input.credential)
        .await
        .map_err(|msg| classify_acp_setup_error("Antigravity CLI", msg))?;
    let shared;
    let mut held;
    let mut throwaway = None;
    let mut claimed_spare = false;
    let slot = if input.ephemeral {
        &mut throwaway
    } else {
        shared = conversation_slot(&slot_key(&account.key, &input.session_key));
        held = shared.lock().await;
        if held.is_none()
            && !(input.persist_session
                && has_persisted_session_async(&account, &input.session_key).await)
        {
            *held = claim_spare_conversation(&account, &input.cwd).await;
            claimed_spare = held.is_some();
        }
        &mut *held
    };
    let result = run_step(
        client,
        &account,
        &input,
        slot,
        &events_tx,
        started,
        claimed_spare,
    )
    .await;
    if let Err(err) = &result {
        if let Some(failed) = slot.take() {
            let should_evict = failed.server.credential_version != account.credential_version
                || !failed.server.is_alive()
                || matches!(
                    err,
                    ProviderError::Transport { .. } | ProviderError::Http { status: 401, .. }
                );
            if should_evict {
                pool()
                    .servers
                    .retain(|server| !Arc::ptr_eq(server, &failed.server));
            }
        }
    }
    result
}

/// Slices `delta` for a live ACP continuation: when the previous turn finished
/// cleanly, `agy`'s live session already holds its own assistant reply, so
/// echoing leading `role == "assistant"` messages back in the user prompt only
/// doubles context tokens and degrades prefill/KV-cache locality.
pub(crate) fn live_session_delta<T: Borrow<Value>>(
    delta: &[T],
    skip_leading_assistant: bool,
) -> &[T] {
    if !skip_leading_assistant {
        return delta;
    }
    let first_non_assistant = delta
        .iter()
        .position(|m| m.borrow().get("role").and_then(Value::as_str) != Some("assistant"));
    match first_non_assistant {
        Some(idx) if idx > 0 => &delta[idx..],
        _ => delta,
    }
}

/// Opens a fresh warm spare conversation (~9ms on an already-running `AgyServer`)
/// off the critical path right after the previous spare was claimed.
fn spawn_spare_replenish(
    server: Arc<AgyServer>,
    account_key: String,
    slot_cwd: PathBuf,
    session_cwd: PathBuf,
    model: String,
    effort: Option<String>,
) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    handle.spawn(async move {
        if !server.is_alive() {
            return;
        }
        let slot = spare_slot(&account_key, &slot_cwd);
        let Ok(mut held) = slot.try_lock() else {
            return;
        };
        if held.is_some() {
            return;
        }
        let Ok(mut conv) = Conversation::open(server, &session_cwd).await else {
            return;
        };
        if !model.trim().is_empty() {
            let _ = configure_session(&mut conv, &model, effort.as_deref()).await;
        }
        *held = Some(conv);
    });
}

async fn run_step(
    client: &Client,
    account: &Account,
    input: &AcpStepInput,
    slot: &mut Option<Conversation>,
    events_tx: &UnboundedSender<ProviderEvent>,
    started: Instant,
    claimed_spare: bool,
) -> Result<bool, ProviderError> {
    let owned_ids;
    let message_ids = if input.precomputed_message_ids.len() == input.messages.len() {
        &input.precomputed_message_ids
    } else {
        owned_ids = message_ids(&input.messages);
        &owned_ids
    };
    // The previous step stopped at a tool boundary (or was interrupted) with
    // its prompt still in flight.
    let mut resumed = false;
    let mut drop_poisoned_slot = false;
    if let Some(conversation) = slot.as_mut().filter(|c| c.prompt.is_some()) {
        if conversation.has_parked_results(&input.messages) {
            let prev_delivered = conversation.delivered.len();
            let dev_notes = collect_trailing_developer_notes(&input.messages, prev_delivered);
            conversation.deliver_parked_results(&input.messages, &dev_notes);
            conversation.prompt_steps = conversation.prompt_steps.saturating_add(1);
            resumed = true;
        } else if !conversation.parked.is_empty() {
            // The runtime concluded early (e.g. Code Mode `finish(answer)`) or
            // interrupted while tools were parked. Drop this ACP session so
            // `Drop` cancels it without poisoning the next turn with a
            // `"Tool call skipped by host."` error in `agy`'s native history;
            // `attach` opens a clean ~9ms `session/new` on the warm `AgyServer`.
            drop_poisoned_slot = true;
        } else if !conversation.abandon_prompt().await {
            drop_poisoned_slot = true;
        }
    }
    if drop_poisoned_slot {
        *slot = None;
    }
    if !resumed {
        attach(client, account, input, message_ids, slot)
            .await
            .map_err(|msg| classify_acp_setup_error("Antigravity CLI", msg))?;
    }
    let conversation = slot.as_mut().expect("conversation attached");
    if !resumed {
        configure_session(conversation, &input.model, input.effort.as_deref())
            .await
            .map_err(|msg| classify_acp_setup_error("Antigravity CLI", msg))?;
        // A new session gets the system prompt and the whole transcript; a
        // live one only what Slim added since (without re-echoing the reply
        // `agy` already generated and stored in its native ACP history).
        let first_prompt = conversation.delivered.is_empty();
        let system = (first_prompt && !input.system_prompt.trim().is_empty())
            .then(|| input.system_prompt.clone());
        let raw_delta = &input.messages[conversation.delivered.len()..];
        let delta = live_session_delta(
            raw_delta,
            !first_prompt && conversation.last_completed_cleanly,
        );
        let text = format_transcript(delta);
        let delta_images: Vec<(String, String)> = delta
            .iter()
            .flat_map(|m| crate::provider::acp::extract_message_images(m.as_ref()))
            .collect();
        conversation.last_completed_cleanly = false;
        conversation.prompt_steps = 1;
        conversation.prompt_usage_updates = 0;
        if input.persist_session {
            delete_persisted_session_async(account, &input.session_key).await;
        }
        let response = conversation
            .server
            .request(
                "session/prompt",
                json!({
                    "sessionId": conversation.session_id,
                    "prompt": build_prompt_blocks_with_images(system, &text, &delta_images),
                }),
            )
            .map_err(transport_error)?;
        conversation.prompt = Some(response);
    }
    // Replenish the warm spare AFTER `session/prompt` is already enqueued so
    // background `session/new` + `set_config_option` never queue ahead of Turn 1.
    if claimed_spare {
        let bridge_cwd = account.bridge_cwd();
        let session_cwd = if ensure_bridge_cwd_async(&bridge_cwd).await.is_ok() {
            bridge_cwd
        } else {
            input.cwd.clone()
        };
        spawn_spare_replenish(
            Arc::clone(&conversation.server),
            account.key.clone(),
            input.cwd.clone(),
            session_cwd,
            input.model.clone(),
            input.effort.clone(),
        );
    }
    conversation.delivered = message_ids.to_vec();
    conversation.last_used = Instant::now();
    // The session is set up and `agy` has the step's input: what follows is model time.
    let _ = events_tx.send(ProviderEvent::Phase {
        phase: ProviderPhase::HeadersReceived,
        elapsed_ms: elapsed_ms(started),
    });

    let cancel_server = Arc::clone(&conversation.server);
    let cancel_session_id = conversation.session_id.clone();
    let mut cancel = CancelOnDrop::new(move || {
        cancel_server.notify("session/cancel", json!({ "sessionId": cancel_session_id }));
    });
    let result = drive_turn(conversation, events_tx, started, resumed).await;
    cancel.disarm();
    if result.is_ok() && conversation.prompt.is_none() {
        conversation.last_completed_cleanly = true;
        conversation.prompt_steps = 0;
        conversation.prompt_usage_updates = 0;
        if input.persist_session {
            save_persisted_session_async(
                account,
                &input.session_key,
                &conversation.session_id,
                &input.cwd,
                conversation.system_hash,
                &conversation.delivered,
            )
            .await;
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

pub(crate) fn extract_acp_tool_progress(update: &Value) -> (Option<String>, u64) {
    let raw_name = update
        .get("name")
        .or_else(|| update.get("toolName"))
        .or_else(|| update.get("tool_name"))
        .or_else(|| update.get("tool").and_then(|t| t.get("name")))
        .or_else(|| update.get("title"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let name = raw_name.map(|n| {
        n.strip_prefix("mcp__slim__")
            .or_else(|| n.strip_prefix("slim__"))
            .or_else(|| n.strip_prefix("slim-ide-tools__"))
            .unwrap_or(n)
            .to_owned()
    });
    let bytes = update
        .get("rawInput")
        .or_else(|| update.get("raw_input"))
        .or_else(|| update.get("input"))
        .or_else(|| update.get("arguments"))
        .map(|v| match v {
            Value::String(s) => s.len() as u64,
            Value::Null => 0,
            other => other.to_string().len() as u64,
        })
        .unwrap_or(0);
    (name, bytes)
}

#[cfg(test)]
pub(crate) fn next_tool_debounce_deadline(
    now: tokio::time::Instant,
    first_tool_at: tokio::time::Instant,
    received_calls: usize,
    announced_calls: usize,
) -> tokio::time::Instant {
    next_tool_debounce_deadline_adaptive(now, first_tool_at, received_calls, announced_calls, false)
}

fn next_tool_debounce_deadline_adaptive(
    now: tokio::time::Instant,
    first_tool_at: tokio::time::Instant,
    received_calls: usize,
    announced_calls: usize,
    serial_dispatch: bool,
) -> tokio::time::Instant {
    let hard_cap = first_tool_at + MAX_TOOL_COALESCE_WAIT;
    let wait = if announced_calls > received_calls && !serial_dispatch {
        ANNOUNCED_TOOL_BATCH_WAIT
    } else {
        PARALLEL_TOOL_DEBOUNCE
    };
    (now + wait).min(hard_cap)
}

enum TurnEvent {
    Update(SessionUpdateEvent),
    ToolCall(ParkedToolCall),
    Done(RpcResult),
    Deadline,
}

/// Streams the prompt in flight until it ends or stops at a tool boundary.
async fn drive_turn(
    conversation: &mut Conversation,
    events_tx: &UnboundedSender<ProviderEvent>,
    started: Instant,
    resumed: bool,
) -> Result<bool, ProviderError> {
    let serial_flag = conversation.server.serial_dispatch_flag();
    let stderr_tail = conversation.server.stderr_tail();
    let cumulative_usage = conversation.prompt_steps > 1;
    let Conversation {
        streams,
        prompt,
        parked,
        prompt_usage_updates,
        ..
    } = conversation;
    drive_turn_streams_with_serial(
        streams,
        prompt,
        parked,
        events_tx,
        started,
        resumed,
        cumulative_usage,
        prompt_usage_updates,
        Some(serial_flag),
        Some(stderr_tail),
    )
    .await
}

#[cfg(test)]
async fn drive_turn_streams(
    streams: &mut SessionStreams,
    prompt: &mut Option<oneshot::Receiver<RpcResult>>,
    parked: &mut HashMap<String, oneshot::Sender<McpToolOutput>>,
    events_tx: &UnboundedSender<ProviderEvent>,
    started: Instant,
    resumed: bool,
) -> Result<bool, ProviderError> {
    let mut usage_updates = 0u32;
    drive_turn_streams_with_serial(
        streams,
        prompt,
        parked,
        events_tx,
        started,
        resumed,
        resumed,
        &mut usage_updates,
        None,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn drive_turn_streams_with_serial(
    streams: &mut SessionStreams,
    prompt: &mut Option<oneshot::Receiver<RpcResult>>,
    parked: &mut HashMap<String, oneshot::Sender<McpToolOutput>>,
    events_tx: &UnboundedSender<ProviderEvent>,
    started: Instant,
    resumed: bool,
    cumulative_usage: bool,
    prompt_usage_updates: &mut u32,
    serial_flag: Option<&AtomicBool>,
    stderr_tail: Option<&Mutex<String>>,
) -> Result<bool, ProviderError> {
    let Some(response) = prompt.as_mut() else {
        return Err(transport_error(
            "Antigravity CLI has no prompt in flight".into(),
        ));
    };
    let mut output = TurnOutput {
        events: events_tx,
        emitted_any: false,
        in_reasoning: false,
        text_tail: String::new(),
        leading_text: String::new(),
        cumulative_usage,
    };
    let mut awaiting_first_byte = true;
    let mut saw_inference_activity = false;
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
            let base = "Antigravity CLI subprocess exited unexpectedly".to_owned();
            let message = match stderr_tail {
                Some(tail) => append_stderr_tail(base, tail),
                None => base,
            };
            return Err(ProviderError::Transport {
                safe_to_retry: !output.emitted_any,
                message,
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
                if announced_tool_ids.len() > received_mcp_calls && received_mcp_calls == 1 {
                    if let Some(flag) = serial_flag {
                        flag.store(true, Ordering::Relaxed);
                    }
                }
                output.end_reasoning();
                if resumed && !saw_inference_activity {
                    let _ = events_tx.send(ProviderEvent::ToolQueueContinuation);
                }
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
                let serial = serial_flag.is_some_and(|f| f.load(Ordering::Relaxed));
                debounce_deadline = Some(next_tool_debounce_deadline_adaptive(
                    now,
                    first,
                    received_mcp_calls,
                    announced_tool_ids.len(),
                    serial,
                ));
            }
            TurnEvent::Update(SessionUpdateEvent::AgentThoughtChunk(text)) => {
                saw_inference_activity = true;
                if !output.on_thought_chunk(text) {
                    let _ = events_tx.send(ProviderEvent::Heartbeat);
                }
            }
            TurnEvent::Update(SessionUpdateEvent::AgentMessageChunk(text)) => {
                saw_inference_activity = true;
                if !output.on_message_chunk(text)? {
                    let _ = events_tx.send(ProviderEvent::Heartbeat);
                }
            }
            TurnEvent::Update(SessionUpdateEvent::Other(update)) => {
                let kind = update
                    .get("sessionUpdate")
                    .or_else(|| update.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if matches!(
                    kind,
                    "usage_update" | "agent_thought_chunk" | "agent_message_chunk"
                ) {
                    saw_inference_activity = true;
                }
                if kind == "usage_update" {
                    if let Some((used_tokens, window_tokens)) = extract_acp_context_usage(&update) {
                        *prompt_usage_updates = prompt_usage_updates.saturating_add(1);
                        if *prompt_usage_updates > 1 {
                            output.cumulative_usage = true;
                        }
                        let _ = events_tx.send(ProviderEvent::ContextUsage {
                            used_tokens,
                            window_tokens,
                        });
                    }
                    let _ = events_tx.send(ProviderEvent::Heartbeat);
                    continue;
                }
                if kind == "tool_call" || kind == "tool_call_update" {
                    output.end_reasoning();
                    let (name, bytes) = extract_acp_tool_progress(&update);
                    let _ = events_tx.send(ProviderEvent::ToolCallProgress { name, bytes });
                    if kind == "tool_call" {
                        let id = extract_announced_tool_call_id(&update).unwrap_or_else(|| {
                            announced_anon_seq += 1;
                            format!("anon-{announced_anon_seq}")
                        });
                        announced_tool_ids.insert(id);
                        if let Some(first) = first_tool_at {
                            if announced_tool_ids.len() > received_mcp_calls {
                                let serial = serial_flag.is_some_and(|f| f.load(Ordering::Relaxed));
                                debounce_deadline = Some(next_tool_debounce_deadline_adaptive(
                                    tokio::time::Instant::now(),
                                    first,
                                    received_mcp_calls,
                                    announced_tool_ids.len(),
                                    serial,
                                ));
                            }
                        }
                    }
                    continue;
                }
                let emitted_chunk = output.on_chunk(kind, &update)?;
                if !emitted_chunk {
                    let _ = events_tx.send(ProviderEvent::Heartbeat);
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
    /// Leading prefix of the reply (up to 512 bytes), where `agy` prints
    /// executor/safety error banners instead of failing the RPC.
    leading_text: String,
    /// Whether this `session/prompt` spanned multiple internal steps (`> 1`),
    /// making `result.usage` cumulative billing rather than context occupancy.
    cumulative_usage: bool,
}

impl TurnOutput<'_> {
    fn end_reasoning(&mut self) {
        if self.in_reasoning {
            self.in_reasoning = false;
            let _ = self.events.send(ProviderEvent::ReasoningEnded);
        }
    }

    fn on_thought_chunk(&mut self, text: String) -> bool {
        if text.is_empty() {
            return false;
        }
        if !self.in_reasoning {
            self.in_reasoning = true;
            let _ = self.events.send(ProviderEvent::ReasoningStarted);
        }
        let _ = self.events.send(ProviderEvent::ReasoningDelta(text));
        self.emitted_any = true;
        true
    }

    fn on_message_chunk(&mut self, text: String) -> Result<bool, ProviderError> {
        if text.is_empty() {
            return Ok(false);
        }
        self.end_reasoning();
        let line_start = self.text_tail.rfind('\n').map_or(0, |idx| idx + 1);
        let line_probe = format!("{}{text}", &self.text_tail[line_start..]);
        if let Some(err) = quota_notice_error(&line_probe) {
            return Err(err);
        }
        if self.leading_text.len() < 512 {
            let remaining = 512 - self.leading_text.len();
            let take = text.floor_char_boundary(remaining.min(text.len()));
            self.leading_text.push_str(&text[..take]);
        }
        if let Some(err) = executor_notice_error(&self.leading_text) {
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
        Ok(true)
    }

    fn on_chunk(&mut self, kind: &str, update: &Value) -> Result<bool, ProviderError> {
        let Some(text) = extract_update_text(update).filter(|text| !text.is_empty()) else {
            return Ok(false);
        };
        match kind {
            "agent_thought_chunk" => Ok(self.on_thought_chunk(text)),
            "agent_message_chunk" => self.on_message_chunk(text),
            _ => Ok(false),
        }
    }

    /// Ends the step with the outcome of its `session/prompt`.
    fn finish(mut self, result: RpcResult) -> Result<bool, ProviderError> {
        self.end_reasoning();
        let result = result.map_err(|message| {
            let lower = message.to_ascii_lowercase();
            if lower.contains("authentication required")
                || lower.contains("unauthenticated")
                || lower.contains("not logged in")
                || lower.contains("unauthorized")
            {
                return ProviderError::Http {
                    status: 401,
                    retry_after: None,
                    message,
                };
            }
            quota_error_from_rpc(&message).unwrap_or(ProviderError::Remote { message })
        })?;
        if let Some(rate) = quota_notice_error(&self.text_tail) {
            return Err(rate);
        }
        if let Some(exec_err) = executor_notice_error(&self.leading_text) {
            return Err(exec_err);
        }
        let stop_reason = map_acp_stop_reason("Antigravity CLI", &result)?;
        if let Some((breakdown, input_tokens, output_tokens)) = extract_prompt_usage(&result) {
            if self.cumulative_usage {
                let _ = self
                    .events
                    .send(ProviderEvent::CumulativeUsage { usage: breakdown });
            } else {
                let _ = self
                    .events
                    .send(ProviderEvent::UsageBreakdown { usage: breakdown });
                let _ = self.events.send(ProviderEvent::Usage {
                    input_tokens,
                    output_tokens,
                });
            }
        }
        let _ = self.events.send(ProviderEvent::Stopped {
            reason: stop_reason,
        });
        Ok(self.emitted_any)
    }
}

/// Extracts active context-window occupancy (`used`, optional `size`) from an
/// ACP `session/update` (`sessionUpdate == "usage_update"`).
pub(crate) fn extract_acp_context_usage(update: &Value) -> Option<(u64, Option<u64>)> {
    let used = update.get("used").and_then(Value::as_u64)?;
    if used == 0 {
        return None;
    }
    let size = update
        .get("size")
        .and_then(Value::as_u64)
        .filter(|&s| s > 0);
    Some((used, size))
}

fn extract_prompt_usage(result: &Value) -> Option<(UsageBreakdown, u64, u64)> {
    let usage = result.get("usage")?.as_object()?;
    let raw_input_tokens = usage.get("inputTokens").and_then(Value::as_u64)?;
    let output_tokens = usage.get("outputTokens").and_then(Value::as_u64)?;
    let cache_read_tokens = usage
        .get("cachedReadTokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_write_tokens = usage
        .get("cachedWriteTokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let reasoning_tokens = usage
        .get("thoughtTokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total_tokens = usage.get("totalTokens").and_then(Value::as_u64);
    let cached_total = cache_read_tokens.saturating_add(cache_write_tokens);

    // Per the ACP Usage contract, `inputTokens` reports regular (uncached) input tokens
    // excluding `cachedReadTokens` / `cachedWriteTokens`. Only treat `inputTokens` as
    // already inclusive of cache when `totalTokens` explicitly proves it matches
    // `input + output` rather than `input + cached + output`.
    let input_includes_cache = cached_total > 0
        && raw_input_tokens >= cached_total
        && total_tokens.is_some_and(|total| {
            let inclusive_base = raw_input_tokens.saturating_add(output_tokens);
            let exclusive_base = inclusive_base.saturating_add(cached_total);
            let inclusive_dist = total
                .abs_diff(inclusive_base)
                .min(total.abs_diff(inclusive_base.saturating_add(reasoning_tokens)));
            let exclusive_dist = total
                .abs_diff(exclusive_base)
                .min(total.abs_diff(exclusive_base.saturating_add(reasoning_tokens)));
            inclusive_dist < exclusive_dist
        });

    let (uncached_input_tokens, total_input_tokens) = if input_includes_cache {
        (
            raw_input_tokens.saturating_sub(cached_total),
            raw_input_tokens,
        )
    } else {
        (
            raw_input_tokens,
            raw_input_tokens.saturating_add(cached_total),
        )
    };
    Some((
        UsageBreakdown {
            uncached_input_tokens,
            cache_write_tokens,
            cache_read_tokens,
            output_tokens,
            reasoning_tokens,
            usage_unknown: false,
        },
        total_input_tokens,
        output_tokens,
    ))
}

/// Probes the live models advertised by `agy acp` for the authenticated account.
/// Reuses an existing warm process when available (0ms cached or ~9ms new session),
/// and seeds the warm server pool + spare conversation when a cold spawn is needed
/// instead of discarding the freshly started process.
pub async fn probe_antigravity_models(
    client: &Client,
    cred: &AgyCredential,
) -> Result<Vec<AntigravityCatalogEntry>, String> {
    let account = Account::stage_async(cred).await?;
    let cwd = account.bridge_cwd();
    let _ = ensure_bridge_cwd_async(&cwd).await;
    if let Some(existing) = account_servers(&account.key)
        .into_iter()
        .find(|s| s.credential_version == account.credential_version)
    {
        if let Some(advertised) = existing.advertised_models() {
            return Ok(collapse_advertised_models(&advertised));
        }
        let _guard = existing.begin_attach();
        let session = Conversation::open(existing, &cwd).await?;
        let advertised = session.advertised_models.clone().unwrap_or_default();
        return Ok(collapse_advertised_models(&advertised));
    }
    let server = {
        let _attaching = ATTACHING.lock().await;
        if let Some(existing) = account_servers(&account.key)
            .into_iter()
            .find(|s| s.credential_version == account.credential_version)
        {
            existing
        } else {
            spawn_server(client, &account, &cwd, Vec::new(), tools_fingerprint(&[])).await?
        }
    };
    if let Some(advertised) = server.advertised_models() {
        return Ok(collapse_advertised_models(&advertised));
    }
    let _guard = server.begin_attach();
    let session = Conversation::open(server, &cwd).await?;
    let advertised = session.advertised_models.clone().unwrap_or_default();
    let spare = spare_slot(&account.key, &cwd);
    if let Ok(mut held) = spare.try_lock() {
        if held.is_none() {
            *held = Some(session);
        }
    }
    Ok(collapse_advertised_models(&advertised))
}

async fn configure_session(
    conversation: &mut Conversation,
    model_id: &str,
    effort: Option<&str>,
) -> Result<(), String> {
    let agy_model = agy_model_value(model_id, effort, conversation.advertised_models.as_deref());
    let need_model = conversation.configured_model.as_deref() != Some(agy_model.as_str());
    let want_effort = (agy_model == model_id)
        .then_some(effort)
        .flatten()
        .filter(|eff| conversation.configured_effort.as_deref() != Some(*eff));
    if need_model && want_effort.is_some() {
        // Pipeline both config updates in a single IPC turn while preserving
        // write order (`model` first, then `thought_level`).
        let eff = want_effort.expect("checked Some");
        let model_fut = conversation.server.rpc(
            "session/set_config_option",
            json!({
                "sessionId": conversation.session_id,
                "configId": "model",
                "value": agy_model,
            }),
        );
        let effort_fut = conversation.server.rpc(
            "session/set_config_option",
            json!({
                "sessionId": conversation.session_id,
                "configId": "thought_level",
                "value": eff,
            }),
        );
        let (model_res, effort_res) = tokio::join!(model_fut, effort_fut);
        let resp = model_res?;
        if let Some(updated) = extract_config_option_values(&resp, "model") {
            conversation.advertised_models = Some(updated);
        }
        if let Some(current_effort) = extract_config_current_value(&resp, "thought_level") {
            conversation.configured_effort = Some(current_effort);
        }
        conversation.configured_model = Some(agy_model);
        let effort_resp = effort_res
            .map_err(|err| format!("Antigravity CLI failed to set thought_level '{eff}': {err}"))?;
        if let Some(updated) = extract_config_option_values(&effort_resp, "model") {
            conversation.advertised_models = Some(updated);
        }
        if let Some(applied) = extract_config_current_value(&effort_resp, "thought_level") {
            conversation.configured_effort = Some(applied);
        }
        return Ok(());
    }
    if need_model {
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
                let effort_resp = conversation
                    .server
                    .rpc(
                        "session/set_config_option",
                        json!({
                            "sessionId": conversation.session_id,
                            "configId": "thought_level",
                            "value": eff,
                        }),
                    )
                    .await
                    .map_err(|err| {
                        format!("Antigravity CLI failed to set thought_level '{eff}': {err}")
                    })?;
                if let Some(updated) = extract_config_option_values(&effort_resp, "model") {
                    conversation.advertised_models = Some(updated);
                }
                if let Some(applied) = extract_config_current_value(&effort_resp, "thought_level") {
                    conversation.configured_effort = Some(applied);
                }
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

fn quota_error(text: &str) -> ProviderError {
    ProviderError::quota_exhausted(
        Some(429),
        format!("Antigravity CLI quota exhausted: {}", text.trim()),
    )
}

fn quota_error_from_rpc(message: &str) -> Option<ProviderError> {
    let lower = message.to_ascii_lowercase();
    (message.contains("RESOURCE_EXHAUSTED")
        || lower.contains("code 429")
        || lower.contains("quota reached")
        || lower.contains("exhausted your capacity"))
    .then(|| quota_error(message))
}

pub fn quota_notice_error(text: &str) -> Option<ProviderError> {
    let mut matching_lines = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let has_notice_prefix = trimmed.starts_with('⚠')
            || trimmed.starts_with("API error:")
            || trimmed.starts_with("Error:")
            || trimmed.starts_with("Quota reached")
            || trimmed.starts_with("You have exhausted your capacity")
            || trimmed.starts_with("TerminalQuotaError")
            || trimmed.starts_with('{');
        let has_quota_phrase = trimmed.contains("RESOURCE_EXHAUSTED")
            || trimmed.contains("code 429")
            || trimmed.contains("\"code\": 429")
            || trimmed.contains("\"status\": 429")
            || trimmed.contains("Quota reached")
            || trimmed.contains("quota reached")
            || trimmed.contains("exhausted your capacity");
        if (has_notice_prefix && has_quota_phrase)
            || (trimmed.len() <= 200
                && (trimmed.starts_with("RESOURCE_EXHAUSTED") || trimmed.starts_with("code 429")))
        {
            matching_lines.push(trimmed);
        }
    }
    if matching_lines.is_empty() {
        None
    } else {
        Some(quota_error(&matching_lines.join("\n")))
    }
}

/// Detects `agy` agent-executor / content-safety error banners streamed as
/// `agent_message_chunk` with `stopReason: "end_turn"` (e.g. during `/compact`),
/// only when the reply itself starts with the warning banner so ordinary text
/// quoting the phrase never false-positives.
pub fn executor_notice_error(leading_text: &str) -> Option<ProviderError> {
    let trimmed = leading_text.trim_start();
    let has_warning_prefix =
        trimmed.starts_with('⚠') || trimmed.starts_with("agent executor error:");
    if !has_warning_prefix {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let is_executor_error = lower.contains("agent executor error:")
        || lower.contains("blocked by content safety filters")
        || lower.contains("prohibited use policy");
    is_executor_error.then(|| ProviderError::Remote {
        message: format!("Antigravity CLI executor error: {}", trimmed.trim()),
    })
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
            let mut levels: Vec<String> = effort.map(|e| vec![e.to_owned()]).unwrap_or_else(|| {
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
                display_name: known
                    .map_or_else(|| prettify_model_id(base), |m| m.display_name.to_owned()),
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
    update
        .get("text")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// Safe byte ceiling for a reconstructed transcript sent in a single `session/prompt`.
/// `agy acp` truncates `USER_INPUT` around ~191 KiB (tail-dropped!), so keeping
/// the transcript under 100 KiB leaves generous headroom for `<system-reminder>`
/// and guarantees the latest assistant reply and user request are never cut off.
const MAX_TRANSCRIPT_BYTES: usize = 100 * 1024;
/// Cap for historical `[tool ...]` outputs when rebuilding a transcript after a
/// process restart or session resume.
const MAX_OLD_TOOL_OUTPUT_BYTES: usize = 1_500;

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

pub(crate) fn format_transcript<T: Borrow<Value>>(messages: &[T]) -> String {
    let last_user_idx = messages
        .iter()
        .rposition(|m| m.borrow().get("role").and_then(Value::as_str) == Some("user"));
    let mut entries: Vec<String> = Vec::new();
    let mut saw_non_user_before = false;

    for (idx, msg) in messages.iter().enumerate() {
        let msg = msg.borrow();
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("user");
        if role == "system" {
            continue;
        }
        let content = msg.get("content").and_then(Value::as_str).unwrap_or("");
        let has_images = msg
            .get("images")
            .and_then(Value::as_array)
            .is_some_and(|arr| !arr.is_empty());
        if content.trim().is_empty() && !has_images {
            continue;
        }
        let content = if content.trim().is_empty() {
            "[image attached]"
        } else {
            content
        };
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

    let total_bytes: usize =
        entries.iter().map(String::len).sum::<usize>() + entries.len().saturating_sub(1) * 2;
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

pub(crate) fn build_prompt_blocks_with_images(
    pending_system: Option<String>,
    prompt_text: &str,
    images: &[(String, String)],
) -> Vec<Value> {
    let mut blocks = build_prompt_blocks(pending_system, prompt_text);
    for (media_type, data) in images {
        blocks.push(json!({
            "type": "image",
            "data": data,
            "mimeType": media_type,
        }));
    }
    blocks
}

/// Starts the account's `agy acp` process in the background while the user
/// opens a session or types, taking the cold start (about 1.8s) out of the
/// first turn. Keeps a pre-opened, model-configured ACP session ready with
/// `tools` pre-advertised so Turn 1 hits an exact `tools_key` match with zero
/// `notifications/tools/list_changed` round-trip.
fn prewarm_cooldowns() -> &'static PrewarmCooldownMap {
    static PREWARMING: OnceLock<PrewarmCooldownMap> = OnceLock::new();
    PREWARMING.get_or_init(|| PrewarmCooldownMap::new(PREWARM_COOLDOWN))
}

pub fn prewarm_antigravity_host_with_tools(
    cred: AgyCredential,
    cwd: PathBuf,
    session_key: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    tools: Vec<McpToolDefinition>,
) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let account_key = agy_credential_key(&cred);
    let session_key = session_key.filter(|s| !s.trim().is_empty());
    let named_slot_key = session_key.as_deref().map(|id| slot_key(&account_key, id));
    let base_key = named_slot_key
        .clone()
        .unwrap_or_else(|| format!("{account_key}::__spare__:{}", canonical_cwd(&cwd).display()));
    // Include model, effort, and tools_key in the cooldown key so switching
    // model, effort, or mode immediately re-configures the warm unprompted ACP
    // session instead of waiting out the 30s cooldown.
    let tools_key = tools_fingerprint(&tools);
    let cooldown_key = format!(
        "{base_key}|{}|{}|{tools_key}",
        model.as_deref().unwrap_or(""),
        effort.as_deref().unwrap_or("")
    );
    if !prewarm_cooldowns().try_claim(cooldown_key.clone()) {
        return;
    }
    let Ok(client) =
        crate::provider::shared_http_client(crate::provider::PRODUCTION_CONNECT_TIMEOUT)
    else {
        prewarm_cooldowns().release(&cooldown_key);
        return;
    };
    handle.spawn(async move {
        let mut release_on_failure = CancelOnDrop::new(|| {
            prewarm_cooldowns().release(&cooldown_key);
        });
        let Ok(account) = Account::stage_async(&cred).await else {
            return;
        };
        let bridge_cwd = account.bridge_cwd();
        let session_cwd = if ensure_bridge_cwd_async(&bridge_cwd).await.is_ok() {
            bridge_cwd
        } else {
            cwd.clone()
        };
        let slot = match named_slot_key {
            Some(ref key) => conversation_slot(key),
            None => spare_slot(&account.key, &cwd),
        };
        let mut held = slot.lock().await;
        let warm_server_only = if held.is_none() {
            if let Some(ref sess_key) = session_key {
                has_persisted_session_async(&account, sess_key).await
            } else {
                false
            }
        } else {
            false
        };
        if held.is_none() && named_slot_key.is_some() && !warm_server_only {
            *held = claim_spare_conversation(&account, &cwd).await;
        }
        if let Some(conv) = held.as_mut() {
            if !conv.delivered.is_empty() {
                release_on_failure.disarm();
                return;
            }
            if conv.server.is_alive()
                && conv.server.credential_version == account.credential_version
                && conv.last_used.elapsed() <= IDLE_RETIRE
            {
                if !tools.is_empty()
                    && conv.server.tools_key() != tools_key
                    && !conv.server.advertises_superset(&tools)
                {
                    let _attaching = ATTACHING.lock().await;
                    if conv.server.tools_key() != tools_key
                        && !conv.server.advertises_superset(&tools)
                    {
                        if let Some(_swap_guard) =
                            conv.server.try_begin_tool_swap(Some(&conv.session_id))
                        {
                            conv.server.set_tools(tools, tools_key).await;
                        }
                    }
                }
                if let Some(model_id) = model.as_deref().filter(|m| !m.trim().is_empty()) {
                    let _ = configure_session(conv, model_id, effort.as_deref()).await;
                }
                conv.last_used = Instant::now();
                release_on_failure.disarm();
                return;
            }
        }
        *held = None;
        let (server, _attach_guard) = {
            let _attaching = ATTACHING.lock().await;
            let servers = account_servers(&account.key);
            let server = if let Some(s) = servers.iter().find(|s| {
                s.credential_version == account.credential_version && s.tools_key() == tools_key
            }) {
                Arc::clone(s)
            } else if let Some(swap_target) = servers.iter().find_map(|s| {
                if s.credential_version != account.credential_version {
                    return None;
                }
                if tools.is_empty() {
                    return Some((Arc::clone(s), None));
                }
                s.try_begin_tool_swap(None)
                    .map(|guard| (Arc::clone(s), Some(guard)))
            }) {
                let (s, swap_guard) = swap_target;
                if swap_guard.is_some() && !tools.is_empty() {
                    s.set_tools(tools, tools_key).await;
                }
                let guard = s.begin_attach();
                drop(swap_guard);
                drop(guard);
                s
            } else {
                let Ok(server) =
                    spawn_server(&client, &account, &session_cwd, tools, tools_key).await
                else {
                    return;
                };
                server
            };
            let guard = server.begin_attach();
            (server, guard)
        };
        if warm_server_only {
            release_on_failure.disarm();
            return;
        }
        // A process pays its cold start on the first session it opens (~1.2s),
        // then subsequent sessions on the same process open in ~9ms.
        let Ok(mut conversation) = Conversation::open(server, &session_cwd).await else {
            return;
        };
        if let Some(model_id) = model.as_deref().filter(|m| !m.trim().is_empty()) {
            let _ = configure_session(&mut conversation, model_id, effort.as_deref()).await;
        }
        *held = Some(conversation);
        release_on_failure.disarm();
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

async fn ensure_bridge_cwd_async(bridge_cwd: &Path) -> Result<(), String> {
    let dir = bridge_cwd.to_path_buf();
    tokio::task::spawn_blocking(move || ensure_bridge_cwd(&dir))
        .await
        .map_err(|e| format!("Failed to create bridge cwd task: {e}"))?
}

fn ensure_bridge_cwd(bridge_cwd: &Path) -> Result<(), String> {
    static CREATED: OnceLock<std::sync::Mutex<HashSet<PathBuf>>> = OnceLock::new();
    {
        let guard = CREATED
            .get_or_init(|| std::sync::Mutex::new(HashSet::new()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard.contains(bridge_cwd) && bridge_cwd.is_dir() {
            return Ok(());
        }
    }
    std::fs::create_dir_all(bridge_cwd).map_err(|e| format!("Failed to create bridge cwd: {e}"))?;
    let mut guard = CREATED
        .get_or_init(|| std::sync::Mutex::new(HashSet::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if guard.len() > 64 {
        guard.clear();
    }
    guard.insert(bridge_cwd.to_path_buf());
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
    let path = gemini_dir
        .join("config")
        .join("agents")
        .join(format!("{AGENT_NAME}.md"));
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

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn persisted_sessions_dir(gemini_dir: &Path) -> PathBuf {
    gemini_dir.join(PERSISTED_SESSION_DIR)
}

fn persisted_session_filename(session_key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(session_key.as_bytes());
    let digest = hasher.finalize();
    format!("{}.json", hex_lower(&digest))
}

fn persisted_session_path(gemini_dir: &Path, session_key: &str) -> PathBuf {
    persisted_sessions_dir(gemini_dir).join(persisted_session_filename(session_key))
}

fn is_persisted_session_fresh(updated_at_ms: u64, now_ms: u64) -> bool {
    let ttl_ms = PERSISTED_SESSION_TTL_SECS.saturating_mul(1_000);
    now_ms.saturating_sub(updated_at_ms) <= ttl_ms
}

fn load_persisted_session(
    gemini_dir: &Path,
    account_key: &str,
    session_key: &str,
) -> Option<PersistedSession> {
    if session_key.trim().is_empty() {
        return None;
    }
    let dir = persisted_sessions_dir(gemini_dir);
    let dir_meta = std::fs::symlink_metadata(&dir).ok()?;
    if !dir_meta.is_dir() {
        return None;
    }
    let path = dir.join(persisted_session_filename(session_key));
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > MAX_PERSISTED_FILE_BYTES {
        let _ = std::fs::remove_file(&path);
        return None;
    }
    let bytes = std::fs::read(&path).ok()?;
    let Ok(record) = serde_json::from_slice::<PersistedSession>(&bytes) else {
        let _ = std::fs::remove_file(&path);
        return None;
    };
    let valid = record.account_key == account_key
        && record.session_key == session_key
        && !record.session_id.is_empty()
        && !record.cwd.is_empty()
        && !record.delivered.is_empty()
        && record.delivered.len() <= MAX_PERSISTED_DELIVERED
        && is_persisted_session_fresh(record.updated_at_ms, now_unix_ms());
    if !valid {
        let _ = std::fs::remove_file(&path);
        return None;
    }
    Some(record)
}

fn prune_persisted_sessions(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    let ttl = Duration::from_secs(PERSISTED_SESSION_TTL_SECS);
    let mut kept: Vec<(SystemTime, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let modified = meta.modified().unwrap_or(UNIX_EPOCH);
        if now.duration_since(modified).unwrap_or_default() > ttl {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        kept.push((modified, path));
    }
    if kept.len() > MAX_PERSISTED_SESSIONS {
        kept.sort_by_key(|(modified, _)| *modified);
        let excess = kept.len() - MAX_PERSISTED_SESSIONS;
        for (_, path) in kept.into_iter().take(excess) {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn save_persisted_session(gemini_dir: &Path, record: &PersistedSession) {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    if record.session_key.trim().is_empty()
        || record.session_id.is_empty()
        || record.delivered.is_empty()
        || record.delivered.len() > MAX_PERSISTED_DELIVERED
    {
        return;
    }
    let dir = persisted_sessions_dir(gemini_dir);
    if ensure_private_dir(&dir).is_err() {
        return;
    }
    let Ok(bytes) = serde_json::to_vec(record) else {
        return;
    };
    if bytes.len() as u64 > MAX_PERSISTED_FILE_BYTES {
        return;
    }
    let path = persisted_session_path(gemini_dir, &record.session_key);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(
        ".{}.{}.{}.tmp",
        persisted_session_filename(&record.session_key),
        std::process::id(),
        seq
    ));
    if write_private_file_at(&tmp, &bytes).is_err() {
        return;
    }
    if std::fs::rename(&tmp, &path).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return;
    }
    prune_persisted_sessions(&dir);
}

fn delete_persisted_session(gemini_dir: &Path, session_key: &str) {
    if session_key.trim().is_empty() {
        return;
    }
    let path = persisted_session_path(gemini_dir, session_key);
    let _ = std::fs::remove_file(path);
}

async fn load_persisted_session_async(
    account: &Account,
    session_key: &str,
) -> Option<PersistedSession> {
    let gemini_dir = account.gemini_dir.clone();
    let account_key = account.key.clone();
    let key = session_key.to_owned();
    tokio::task::spawn_blocking(move || load_persisted_session(&gemini_dir, &account_key, &key))
        .await
        .ok()
        .flatten()
}

async fn has_persisted_session_async(account: &Account, session_key: &str) -> bool {
    load_persisted_session_async(account, session_key)
        .await
        .is_some()
}

async fn save_persisted_session_async(
    account: &Account,
    session_key: &str,
    session_id: &str,
    fallback_cwd: &Path,
    system_hash: u64,
    delivered: &[u64],
) {
    if session_key.trim().is_empty()
        || session_id.is_empty()
        || delivered.is_empty()
        || delivered.len() > MAX_PERSISTED_DELIVERED
    {
        return;
    }
    let gemini_dir = account.gemini_dir.clone();
    let bridge_cwd = account.bridge_cwd();
    let fallback_cwd = fallback_cwd.to_path_buf();
    let account_key = account.key.clone();
    let session_key = session_key.to_owned();
    let session_id = session_id.to_owned();
    let delivered = delivered.to_vec();
    let _ = tokio::task::spawn_blocking(move || {
        let cwd = if bridge_cwd.is_dir() {
            bridge_cwd
        } else {
            fallback_cwd
        };
        let record = PersistedSession {
            account_key,
            session_key,
            session_id,
            cwd: cwd.display().to_string(),
            system_hash,
            delivered,
            updated_at_ms: now_unix_ms(),
        };
        save_persisted_session(&gemini_dir, &record);
    })
    .await;
}

async fn delete_persisted_session_async(account: &Account, session_key: &str) {
    let gemini_dir = account.gemini_dir.clone();
    let key = session_key.to_owned();
    let _ = tokio::task::spawn_blocking(move || delete_persisted_session(&gemini_dir, &key)).await;
}

pub(crate) fn tools_fingerprint(tools: &[McpToolDefinition]) -> String {
    let mut s = String::new();
    for t in tools {
        s.push_str(&t.name);
        s.push(':');
        s.push_str(&t.description);
        s.push(':');
        if let Ok(schema) = serde_json::to_string(&t.input_schema) {
            s.push_str(&schema);
        }
        s.push('\n');
    }
    format!("{:016x}", crate::provider::fnv1a64(s.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::acp::trailing_tool_messages;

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
        let fresh = conversation_slot(&key);
        assert!(fresh.try_lock().is_ok_and(|c| c.is_none()));
        drop(fresh);
        release_conversation("account-under-test", "released-session");
        assert!(!pool().conversations.contains_key(&key));
    }

    #[test]
    fn spare_slot_key_isolates_accounts_and_normalizes_cwd() {
        let tmp = std::env::temp_dir();
        let a = spare_slot_key("acct-a", &tmp);
        let b = spare_slot_key("acct-b", &tmp);
        assert_ne!(a, b);
        let dot = spare_slot_key("acct-a", &tmp.join("."));
        assert_eq!(a, dot);
        let other = spare_slot_key("acct-a", &tmp.join("nonexistent-sub-xyz"));
        assert_ne!(a, other);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn warm_spare_conversation_is_claimed_once_and_reused_by_attach() {
        use std::os::unix::fs::PermissionsExt;

        let nc_available = std::env::var_os("PATH")
            .map(|paths| std::env::split_paths(&paths).any(|d| d.join("nc").is_file()))
            .unwrap_or_else(|| Path::new("/usr/bin/nc").is_file());
        if !nc_available {
            return;
        }

        let unique = format!(
            "slim-agy-spare-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        );
        let tmp = std::env::temp_dir().join(&unique);
        let gemini_dir = tmp.join("gemini");
        let work_dir = tmp.join("work");
        let other_dir = tmp.join("other");
        std::fs::create_dir_all(&gemini_dir).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();
        std::fs::create_dir_all(&other_dir).unwrap();
        let log_file = tmp.join("rpc.log");
        let mock_bin = tmp.join("mock-agy.sh");
        let script = format!(
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":1}}}}\n' "$id"
      printf 'initialize\n' >> "{log}"
      ;;
    *'"method":"session/new"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"warm-sess-1","configOptions":[{{"id":"model","currentValue":"default-model","options":[{{"value":"default-model"}},{{"value":"gemini-4-carbon"}}]}},{{"id":"thought_level","currentValue":"medium","options":[{{"value":"low"}},{{"value":"medium"}},{{"value":"high"}}]}}]}}}}\n' "$id"
      printf 'session/new\n' >> "{log}"
      ;;
    *'"method":"session/set_config_option"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
      case "$line" in
        *'"configId":"thought_level"'*)
          val=$(printf '%s' "$line" | sed -n 's/.*"value":"\([^"]*\)".*/\1/p')
          printf '{{"jsonrpc":"2.0","id":%s,"result":{{"configOptions":[{{"id":"thought_level","currentValue":"%s","options":[{{"value":"low"}},{{"value":"medium"}},{{"value":"high"}}]}}]}}}}\n' "$id" "$val"
          ;;
        *)
          printf '{{"jsonrpc":"2.0","id":%s,"result":{{"configOptions":[{{"id":"model","currentValue":"gemini-4-carbon","options":[{{"value":"default-model"}},{{"value":"gemini-4-carbon"}}]}}]}}}}\n' "$id"
          ;;
      esac
      printf 'session/set_config_option\n' >> "{log}"
      ;;
    *'"method":"session/close"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
      printf 'session/close\n' >> "{log}"
      ;;
  esac
done
"#,
            log = log_file.display()
        );
        std::fs::write(&mock_bin, script).unwrap();
        let mut perms = std::fs::metadata(&mock_bin).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&mock_bin, perms).unwrap();

        struct Cleanup {
            account_key: String,
            dir: PathBuf,
        }
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let mut p = pool();
                p.spares.retain(|(acct, _), _| acct != &self.account_key);
                p.servers.retain(|s| s.account_key != self.account_key);
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }
        let account_key = format!("acct-{unique}");
        let _cleanup = Cleanup {
            account_key: account_key.clone(),
            dir: tmp.clone(),
        };

        let account = Account {
            key: account_key.clone(),
            gemini_dir: gemini_dir.clone(),
            credential_version: "v1".into(),
        };
        let server = AgyServer::spawn(
            &mock_bin,
            &gemini_dir,
            &work_dir,
            account_key.clone(),
            "v1".into(),
            Vec::new(),
            tools_fingerprint(&[]),
        )
        .await
        .unwrap();
        pool().servers.push(Arc::clone(&server));

        let mut conv = Conversation::open(Arc::clone(&server), &work_dir)
            .await
            .unwrap();
        configure_session(&mut conv, "gemini-4-carbon", Some("high"))
            .await
            .unwrap();
        {
            let spare = spare_slot(&account.key, &work_dir);
            *spare.lock().await = Some(conv);
        }

        // Mismatched cwd, account, or credential version must not claim the spare.
        assert!(claim_spare_conversation(&account, &other_dir)
            .await
            .is_none());
        let other_account = Account {
            key: format!("other-{unique}"),
            gemini_dir: gemini_dir.clone(),
            credential_version: "v1".into(),
        };
        assert!(claim_spare_conversation(&other_account, &work_dir)
            .await
            .is_none());
        let stale_cred_account = Account {
            key: account_key.clone(),
            gemini_dir: gemini_dir.clone(),
            credential_version: "v2".into(),
        };

        // Claiming with matching account + cwd succeeds once and drains the spare.
        let claimed = claim_spare_conversation(&account, &work_dir)
            .await
            .expect("matching warm spare should be claimed");
        assert_eq!(claimed.session_id, "warm-sess-1");
        assert!(claim_spare_conversation(&account, &work_dir)
            .await
            .is_none());

        // `attach` + `configure_session` reuses the claimed conversation in-place
        // without opening a second ACP session or re-sending matching config RPCs.
        let client = reqwest::Client::new();
        let tools = Arc::new(vec![McpToolDefinition {
            name: "read".into(),
            description: "Read a file".into(),
            input_schema: json!({ "type": "object" }),
        }]);
        let input = AcpStepInput {
            model: "gemini-4-carbon".into(),
            effort: Some("high".into()),
            system_prompt: "You are Slim.".into(),
            messages: vec![Arc::new(json!({ "role": "user", "content": "hi" }))],
            precomputed_message_ids: Vec::new(),
            tools_key: tools_fingerprint(&tools),
            tools,
            credential: AgyCredential {
                access: "ya29.test".into(),
                refresh: String::new(),
                expires_ms: u64::MAX / 2,
                email: None,
                account_id: None,
            },
            cwd: work_dir.clone(),
            session_key: "unkeyed-session".into(),
            ephemeral: false,
            persist_session: false,
        };
        let ids = message_ids(&input.messages);
        let mut slot = Some(claimed);
        attach(&client, &account, &input, &ids, &mut slot)
            .await
            .unwrap();
        let attached = slot.as_mut().unwrap();
        assert_eq!(attached.session_id, "warm-sess-1");
        configure_session(attached, &input.model, input.effort.as_deref())
            .await
            .unwrap();

        // Stale credential version rejects a parked spare instead of reusing it.
        {
            let spare = spare_slot(&account.key, &work_dir);
            *spare.lock().await = slot.take();
        }
        assert!(claim_spare_conversation(&stale_cred_account, &work_dir)
            .await
            .is_none());

        let log = std::fs::read_to_string(&log_file).unwrap();
        let new_count = log.lines().filter(|l| *l == "session/new").count();
        let cfg_count = log
            .lines()
            .filter(|l| *l == "session/set_config_option")
            .count();
        assert_eq!(new_count, 1, "expected exactly 1 session/new, log:\n{log}");
        assert_eq!(
            cfg_count, 2,
            "expected only prewarm's model + effort config RPCs, log:\n{log}"
        );
    }

    #[test]
    fn extract_prompt_usage_parses_live_acp_usage_and_cache_breakdown() {
        let live = json!({
            "stopReason": "end_turn",
            "usage": {
                "inputTokens": 3150,
                "outputTokens": 224,
                "cachedReadTokens": 0,
                "cachedWriteTokens": 0,
                "thoughtTokens": 141,
                "totalTokens": 3374
            }
        });
        assert_eq!(
            extract_prompt_usage(&live),
            Some((
                UsageBreakdown {
                    uncached_input_tokens: 3150,
                    cache_write_tokens: 0,
                    cache_read_tokens: 0,
                    output_tokens: 224,
                    reasoning_tokens: 141,
                    usage_unknown: false,
                },
                3150,
                224,
            ))
        );

        // ACP exclusive `inputTokens` (real `agy acp` behavior where `cachedReadTokens` can
        // exceed `inputTokens`, and must never collapse `uncached_input_tokens` to 0).
        let acp_exclusive = json!({
            "stopReason": "end_turn",
            "usage": {
                "inputTokens": 6846,
                "outputTokens": 1567,
                "cachedReadTokens": 149655,
                "cachedWriteTokens": 0,
                "thoughtTokens": 200,
                "totalTokens": 158068
            }
        });
        assert_eq!(
            extract_prompt_usage(&acp_exclusive),
            Some((
                UsageBreakdown {
                    uncached_input_tokens: 6846,
                    cache_write_tokens: 0,
                    cache_read_tokens: 149655,
                    output_tokens: 1567,
                    reasoning_tokens: 200,
                    usage_unknown: false,
                },
                156501,
                1567,
            ))
        );

        // ACP exclusive `inputTokens` even when `cachedReadTokens < inputTokens` (no `totalTokens`).
        let acp_exclusive_small_cache = json!({
            "stopReason": "end_turn",
            "usage": {
                "inputTokens": 5000,
                "outputTokens": 300,
                "cachedReadTokens": 3200,
                "cachedWriteTokens": 800,
                "thoughtTokens": 50
            }
        });
        assert_eq!(
            extract_prompt_usage(&acp_exclusive_small_cache),
            Some((
                UsageBreakdown {
                    uncached_input_tokens: 5000,
                    cache_write_tokens: 800,
                    cache_read_tokens: 3200,
                    output_tokens: 300,
                    reasoning_tokens: 50,
                    usage_unknown: false,
                },
                9000,
                300,
            ))
        );

        // Inclusive `inputTokens` explicitly proven by `totalTokens == input + output`.
        let inclusive_proven = json!({
            "stopReason": "end_turn",
            "usage": {
                "inputTokens": 5000,
                "outputTokens": 300,
                "cachedReadTokens": 3200,
                "cachedWriteTokens": 800,
                "thoughtTokens": 50,
                "totalTokens": 5300
            }
        });
        assert_eq!(
            extract_prompt_usage(&inclusive_proven),
            Some((
                UsageBreakdown {
                    uncached_input_tokens: 1000,
                    cache_write_tokens: 800,
                    cache_read_tokens: 3200,
                    output_tokens: 300,
                    reasoning_tokens: 50,
                    usage_unknown: false,
                },
                5000,
                300,
            ))
        );

        assert_eq!(
            extract_prompt_usage(&json!({ "stopReason": "end_turn" })),
            None
        );
    }

    #[test]
    fn turn_output_finish_emits_usage_breakdown_and_usage_before_stopped() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let output = TurnOutput {
            events: &tx,
            emitted_any: true,
            in_reasoning: false,
            text_tail: String::new(),
            leading_text: String::new(),
            cumulative_usage: false,
        };
        let emitted = output
            .finish(Ok(json!({
                "stopReason": "end_turn",
                "usage": {
                    "inputTokens": 3150,
                    "outputTokens": 224,
                    "cachedReadTokens": 0,
                    "cachedWriteTokens": 0,
                    "thoughtTokens": 141,
                    "totalTokens": 3374
                }
            })))
            .unwrap();
        assert!(emitted);
        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        assert_eq!(
            events,
            vec![
                ProviderEvent::UsageBreakdown {
                    usage: UsageBreakdown {
                        uncached_input_tokens: 3150,
                        cache_write_tokens: 0,
                        cache_read_tokens: 0,
                        output_tokens: 224,
                        reasoning_tokens: 141,
                        usage_unknown: false,
                    },
                },
                ProviderEvent::Usage {
                    input_tokens: 3150,
                    output_tokens: 224,
                },
                ProviderEvent::Stopped {
                    reason: "stop".into(),
                },
            ]
        );
    }

    #[tokio::test]
    async fn drive_turn_emits_tool_queue_continuation_only_for_resumed_serial_calls() {
        async fn run_case(resumed: bool, send_usage_update: bool) -> Vec<ProviderEvent> {
            let (updates_tx, updates_rx) = tokio::sync::mpsc::unbounded_channel();
            let (calls_tx, calls_rx) = tokio::sync::mpsc::unbounded_channel();
            let (_prompt_tx, prompt_rx) = oneshot::channel::<RpcResult>();
            let mut streams = SessionStreams {
                updates: updates_rx,
                calls: calls_rx,
            };
            let mut prompt = Some(prompt_rx);
            let mut parked = HashMap::new();
            let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel();

            if send_usage_update {
                updates_tx
                    .send(SessionUpdateEvent::Other(json!({
                        "sessionUpdate": "usage_update",
                        "used": 956,
                        "size": 1048576
                    })))
                    .unwrap();
            }
            let (reply_tx, _reply_rx) = oneshot::channel();
            calls_tx
                .send(ParkedToolCall {
                    call_id: "call-1".into(),
                    session_id: None,
                    name: "read".into(),
                    arguments: json!({ "path": "a.rs" }),
                    reply: reply_tx,
                })
                .unwrap();

            let emitted = drive_turn_streams(
                &mut streams,
                &mut prompt,
                &mut parked,
                &events_tx,
                Instant::now(),
                resumed,
            )
            .await
            .unwrap();
            assert!(emitted);
            let mut events = Vec::new();
            while let Ok(ev) = events_rx.try_recv() {
                events.push(ev);
            }
            events
        }

        let resumed_serial = run_case(true, false).await;
        assert!(
            resumed_serial.ends_with(&[
                ProviderEvent::ToolQueueContinuation,
                ProviderEvent::Stopped {
                    reason: "tool_calls".into(),
                },
            ]),
            "expected ToolQueueContinuation before Stopped, got {resumed_serial:?}"
        );

        let resumed_with_inference = run_case(true, true).await;
        assert!(
            !resumed_with_inference.contains(&ProviderEvent::ToolQueueContinuation),
            "unexpected ToolQueueContinuation after usage_update: {resumed_with_inference:?}"
        );

        let initial_turn = run_case(false, false).await;
        assert!(
            !initial_turn.contains(&ProviderEvent::ToolQueueContinuation),
            "unexpected ToolQueueContinuation on non-resumed turn: {initial_turn:?}"
        );
    }

    #[test]
    fn live_session_delta_skips_leading_assistant_only_on_clean_continuation() {
        let msgs = vec![
            json!({ "role": "assistant", "content": "Long previous reply already inside agy." }),
            json!({ "role": "user", "content": "Next question" }),
        ];
        // Clean continuation on live ACP session strips echoed assistant reply.
        let clean = live_session_delta(&msgs, true);
        assert_eq!(clean.len(), 1);
        assert_eq!(clean[0]["role"], "user");
        assert_eq!(format_transcript(clean), "Next question");

        // Fresh/restarted or interrupted session keeps full delta.
        let fresh = live_session_delta(&msgs, false);
        assert_eq!(fresh.len(), 2);
        assert!(format_transcript(fresh).contains("[previous assistant]"));

        // Developer note between assistant and user is preserved.
        let with_dev = vec![
            json!({ "role": "assistant", "content": "Prev" }),
            json!({ "role": "developer", "content": "Mode update" }),
            json!({ "role": "user", "content": "Go" }),
        ];
        let trimmed = live_session_delta(&with_dev, true);
        assert_eq!(trimmed.len(), 2);
        assert_eq!(trimmed[0]["role"], "developer");

        // Never returns empty if delta somehow only contains assistant messages.
        let only_assistant = vec![json!({ "role": "assistant", "content": "Solo" })];
        assert_eq!(live_session_delta(&only_assistant, true).len(), 1);
    }

    #[tokio::test]
    async fn drive_turn_emits_tool_call_progress_and_heartbeat_for_acp_updates() {
        let (updates_tx, updates_rx) = tokio::sync::mpsc::unbounded_channel();
        let (calls_tx, calls_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut streams = SessionStreams {
            updates: updates_rx,
            calls: calls_rx,
        };
        let (_done_tx, done_rx) = oneshot::channel::<RpcResult>();
        let mut prompt = Some(done_rx);
        let mut parked = HashMap::new();
        let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel();

        // Reasoning chunk, then non-text usage_update (heartbeat), then tool_call announcement.
        updates_tx
            .send(SessionUpdateEvent::AgentThoughtChunk("planning".into()))
            .unwrap();
        updates_tx
            .send(SessionUpdateEvent::Other(
                json!({ "sessionUpdate": "usage_update", "used": 100, "size": 1000 }),
            ))
            .unwrap();
        updates_tx
            .send(SessionUpdateEvent::Other(json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-1",
                "name": "mcp__slim__write",
                "rawInput": "{\"path\":\"a.rs\",\"content\":\"fn main() {}\"}"
            })))
            .unwrap();
        let (reply_tx, _reply_rx) = oneshot::channel();
        calls_tx
            .send(ParkedToolCall {
                session_id: Some("sess".into()),
                call_id: "tc-1".into(),
                name: "write".into(),
                arguments: json!({ "path": "a.rs" }),
                reply: reply_tx,
            })
            .unwrap();

        let emitted = drive_turn_streams(
            &mut streams,
            &mut prompt,
            &mut parked,
            &events_tx,
            Instant::now(),
            false,
        )
        .await
        .unwrap();
        assert!(emitted);
        let mut events = Vec::new();
        while let Ok(ev) = events_rx.try_recv() {
            events.push(ev);
        }
        assert!(
            events.contains(&ProviderEvent::Heartbeat),
            "usage_update must emit Heartbeat: {events:?}"
        );
        let ended_pos = events
            .iter()
            .position(|e| matches!(e, ProviderEvent::ReasoningEnded));
        let prog_pos = events.iter().position(|e| {
            matches!(
                e,
                ProviderEvent::ToolCallProgress {
                    name: Some(name),
                    bytes,
                } if name == "write" && *bytes > 0
            )
        });
        assert!(
            matches!((ended_pos, prog_pos), (Some(e), Some(p)) if e < p),
            "ACP tool_call must end reasoning and emit ToolCallProgress: {events:?}"
        );
    }

    #[test]
    fn quota_notice_error_ignores_assistant_prose_and_flags_real_notices() {
        assert!(quota_notice_error(
            "When calling the API, handle HTTP code 429 and RESOURCE_EXHAUSTED with exponential backoff."
        )
        .is_none());
        let notice = quota_notice_error("normal line before\n⚠ API error: RESOURCE_EXHAUSTED (code 429)\nnormal line after")
            .expect("quota notice");
        assert!(
            matches!(
                &notice,
                ProviderError::Api { metadata, message }
                    if metadata.status == Some(429)
                        && metadata.code.as_deref() == Some("quota_exceeded")
                        && !message.contains("normal line before")
                        && !message.contains("normal line after")
                        && message.contains("RESOURCE_EXHAUSTED")
            ),
            "expected permanent quota_exceeded with only offending line, got: {notice:?}"
        );
        assert!(!notice.is_recoverable_for_retry());
        assert!(quota_notice_error("Quota reached for Gemini 3. Reset in 1h.").is_some());
        let rpc_err = quota_error_from_rpc("server rejected: RESOURCE_EXHAUSTED")
            .expect("RESOURCE_EXHAUSTED rpc error");
        assert!(!rpc_err.is_recoverable_for_retry());
        let capacity_err = quota_error_from_rpc("You have exhausted your capacity on this model.")
            .expect("capacity rpc error");
        assert!(matches!(
            &capacity_err,
            ProviderError::Api { ref metadata, .. } if metadata.code.as_deref() == Some("quota_exceeded")
        ));
        assert!(!capacity_err.is_recoverable_for_retry());
    }

    #[test]
    fn turn_output_finish_maps_stop_reasons() {
        for (raw, expected) in [
            ("end_turn", "stop"),
            ("stop", "stop"),
            ("tool_use", "tool_use"),
            ("max_tokens", "max_tokens"),
            ("length", "max_tokens"),
            ("refusal", "refusal"),
            ("content_filter", "content_filter"),
            ("safety", "content_filter"),
        ] {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let out = TurnOutput {
                events: &tx,
                emitted_any: true,
                in_reasoning: false,
                text_tail: String::new(),
                leading_text: String::new(),
                cumulative_usage: false,
            };
            out.finish(Ok(json!({ "stopReason": raw }))).unwrap();
            assert_eq!(
                rx.try_recv().ok(),
                Some(ProviderEvent::Stopped {
                    reason: expected.into(),
                }),
                "raw stopReason={raw}"
            );
        }

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let cancelled = TurnOutput {
            events: &tx,
            emitted_any: false,
            in_reasoning: false,
            text_tail: String::new(),
            leading_text: String::new(),
            cumulative_usage: false,
        }
        .finish(Ok(json!({ "stopReason": "cancelled" })))
        .unwrap_err();
        assert!(matches!(cancelled, ProviderError::Cancelled));

        let unknown = TurnOutput {
            events: &tx,
            emitted_any: false,
            in_reasoning: false,
            text_tail: String::new(),
            leading_text: String::new(),
            cumulative_usage: false,
        }
        .finish(Ok(json!({ "stopReason": "mystery_reason" })))
        .unwrap_err();
        assert!(matches!(unknown, ProviderError::InvalidResponse { .. }));

        let missing = TurnOutput {
            events: &tx,
            emitted_any: false,
            in_reasoning: false,
            text_tail: String::new(),
            leading_text: String::new(),
            cumulative_usage: false,
        }
        .finish(Ok(json!({})))
        .unwrap_err();
        assert!(matches!(missing, ProviderError::InvalidResponse { .. }));
    }

    #[test]
    fn classify_acp_setup_error_separates_permanent_auth_quota_and_transient() {
        let auth = classify_acp_setup_error("Antigravity CLI", "Authentication required".into());
        assert!(matches!(auth, ProviderError::Http { status: 401, .. }));

        let quota = classify_acp_setup_error(
            "Antigravity CLI",
            "You have exhausted your capacity".into(),
        );
        assert!(matches!(
            quota,
            ProviderError::Api { ref metadata, .. } if metadata.code.as_deref() == Some("quota_exceeded")
        ));
        assert!(!quota.is_recoverable_for_retry());

        for msg in [
            "SLIM_AGY_PATH points to a missing or non-executable binary: /bad",
            "Antigravity CLI requires `nc` (netcat) on PATH for the MCP tool bridge",
            "Antigravity CLI SHA-512 verification failed",
            "Antigravity CLI has no release for freebsd/riscv64",
            "unknown model 'bogus-model'",
        ] {
            let err = classify_acp_setup_error("Antigravity CLI", msg.into());
            assert!(
                !err.is_recoverable_for_retry(),
                "expected non-retryable for '{msg}', got {err:?}"
            );
        }

        for msg in [
            "agy acp exited during `initialize`",
            "agy acp `session/new` timed out",
            "connection refused",
        ] {
            let err = classify_acp_setup_error("Antigravity CLI", msg.into());
            assert!(
                err.is_recoverable_for_retry(),
                "expected retryable for '{msg}', got {err:?}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn configure_session_does_not_update_effort_on_rpc_error_or_missing_current_value() {
        use std::os::unix::fs::PermissionsExt;

        let nc_available = std::env::var_os("PATH")
            .map(|paths| std::env::split_paths(&paths).any(|d| d.join("nc").is_file()))
            .unwrap_or_else(|| Path::new("/usr/bin/nc").is_file());
        if !nc_available {
            return;
        }
        let unique = format!(
            "slim-agy-cfg-effort-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        );
        let tmp = std::env::temp_dir().join(&unique);
        let gemini_dir = tmp.join("gemini");
        let work_dir = tmp.join("work");
        std::fs::create_dir_all(&gemini_dir).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();
        let mock_bin = tmp.join("mock-agy.sh");
        let script = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1}}\n' "$id"
      ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"cfg-1","configOptions":[{"id":"model","currentValue":"gemini-4-carbon","options":[{"value":"gemini-4-carbon"}]},{"id":"thought_level","currentValue":"medium","options":[{"value":"low"},{"value":"medium"},{"value":"high"}]}]}}\n' "$id"
      ;;
    *'"value":"high"'*)
      printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32000,"message":"effort rejected"}}\n' "$id"
      ;;
    *'"value":"low"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"configOptions":[]}}\n' "$id"
      ;;
  esac
done
"#;
        std::fs::write(&mock_bin, script).unwrap();
        let mut perms = std::fs::metadata(&mock_bin).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&mock_bin, perms).unwrap();

        let server = AgyServer::spawn(
            &mock_bin,
            &gemini_dir,
            &work_dir,
            format!("acct-{unique}"),
            "v1".into(),
            Vec::new(),
            tools_fingerprint(&[]),
        )
        .await
        .unwrap();
        let mut conv = Conversation::open(server, &work_dir).await.unwrap();
        assert_eq!(conv.configured_effort.as_deref(), Some("medium"));

        // Rejected RPC returns Err and keeps previous confirmed effort.
        assert!(configure_session(&mut conv, "gemini-4-carbon", Some("high"))
            .await
            .is_err());
        assert_eq!(conv.configured_effort.as_deref(), Some("medium"));

        // Ok response without confirmed currentValue leaves previous effort intact.
        configure_session(&mut conv, "gemini-4-carbon", Some("low"))
            .await
            .unwrap();
        assert_eq!(conv.configured_effort.as_deref(), Some("medium"));

        drop(conv);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deliver_parked_results_forwards_trailing_developer_notes() {
        let (server, _rx) = crate::provider::antigravity::server::test_dummy_server().await;
        let streams = server.open_session("dev-sess");
        let (reply_tx, reply_rx) = oneshot::channel();
        let mut parked = HashMap::new();
        parked.insert("tc-dev".to_owned(), reply_tx);
        let mut conv = Conversation {
            server,
            session_id: "dev-sess".into(),
            streams,
            advertised_models: None,
            configured_model: None,
            configured_effort: None,
            system_hash: 0,
            delivered: vec![1, 2],
            prompt: None,
            parked,
            last_completed_cleanly: false,
            prompt_steps: 0,
            prompt_usage_updates: 0,
            last_used: Instant::now(),
        };
        let msgs = vec![
            Arc::new(json!({ "role": "user", "content": "check" })),
            Arc::new(json!({ "role": "assistant", "content": "" })),
            Arc::new(json!({ "role": "tool", "tool_call_id": "tc-dev", "content": "tool body" })),
            Arc::new(json!({ "role": "developer", "content": "Turn budget low" })),
        ];
        let notes = collect_trailing_developer_notes(&msgs, conv.delivered.len());
        conv.deliver_parked_results(&msgs, &notes);
        let out = reply_rx.await.unwrap();
        let text = match out.content.first() {
            Some(super::super::mcp_bridge::McpContent::Text(t)) => t.as_str(),
            _ => panic!("expected text content"),
        };
        assert!(text.contains("tool body"));
        assert!(text.contains("[developer]\nTurn budget low"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ag1_and_ag2_swap_guard_and_idle_eviction_work() {
        let (server, _rx) = crate::provider::antigravity::server::test_dummy_server().await;
        // AG-1: While an attach guard is held, `try_begin_tool_swap` declines.
        let attach_guard = server.begin_attach();
        assert!(server.try_begin_tool_swap(None).is_none());
        drop(attach_guard);

        // Once swap begins, `is_swapping_tools()` warns the lock-free `attach` fast path.
        let swap_guard = server.try_begin_tool_swap(None).expect("idle swap allowed");
        assert!(server.is_swapping_tools());
        drop(swap_guard);
        assert!(!server.is_swapping_tools());

        // AG-2: Small maps (<=8 spares / <=16 conversations) still evict idle conversations
        // past IDLE_RETIRE, freeing the server's session route.
        let streams = server.open_session("idle-sess");
        let stale_conv = Conversation {
            server: Arc::clone(&server),
            session_id: "idle-sess".into(),
            streams,
            advertised_models: None,
            configured_model: None,
            configured_effort: None,
            system_hash: 0,
            delivered: Vec::new(),
            prompt: None,
            parked: HashMap::new(),
            last_completed_cleanly: false,
            prompt_steps: 0,
            prompt_usage_updates: 0,
            last_used: Instant::now() - IDLE_RETIRE - Duration::from_secs(5),
        };
        let slot_k = slot_key("ag2-test-acct", "idle-sess");
        struct PoolCleanup {
            slot_k: String,
            server: Arc<AgyServer>,
        }
        impl Drop for PoolCleanup {
            fn drop(&mut self) {
                let mut p = pool();
                p.conversations.remove(&self.slot_k);
                p.servers.retain(|s| !Arc::ptr_eq(s, &self.server));
            }
        }
        let _cleanup = PoolCleanup {
            slot_k: slot_k.clone(),
            server: Arc::clone(&server),
        };
        {
            let slot = conversation_slot(&slot_k);
            *slot.lock().await = Some(stale_conv);
        }
        server.backdate_last_session_change_for_test(IDLE_RETIRE + Duration::from_secs(5));
        pool().servers.push(Arc::clone(&server));
        assert!(server.is_alive());
        assert!(!server.unused_for(IDLE_RETIRE));
        // Trigger `account_servers`, which evicts idle conversations even with <= 16 entries
        // and retires servers whose last session was idle past IDLE_RETIRE.
        let active = account_servers(&server.account_key);
        assert!(
            pool().conversations.get(&slot_k).is_none(),
            "idle named session must be evicted past IDLE_RETIRE"
        );
        assert!(
            !pool().servers.iter().any(|s| Arc::ptr_eq(s, &server)),
            "idle server must be retired once its idle conversation is evicted"
        );
        assert!(
            !active.iter().any(|s| Arc::ptr_eq(s, &server)),
            "account_servers must not return a retired idle server"
        );
    }

    #[tokio::test]
    async fn drive_turn_emits_context_usage_and_marks_multi_step_result_cumulative() {
        // 1. Resumed multi-step ACP prompt: emits real-time ContextUsage from `usage_update`
        // and CumulativeUsage (never single-step UsageBreakdown/Usage) on Done.
        let (updates_tx, updates_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_calls_tx, calls_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut streams = SessionStreams {
            updates: updates_rx,
            calls: calls_rx,
        };
        let (done_tx, done_rx) = oneshot::channel::<RpcResult>();
        let mut prompt = Some(done_rx);
        let mut parked = HashMap::new();
        let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel();

        updates_tx
            .send(SessionUpdateEvent::Other(json!({
                "sessionUpdate": "usage_update",
                "used": 58_160,
                "size": 1_000_000
            })))
            .unwrap();
        updates_tx
            .send(SessionUpdateEvent::AgentMessageChunk("done".into()))
            .unwrap();
        done_tx
            .send(Ok(json!({
                "stopReason": "end_turn",
                "usage": {
                    "inputTokens": 61_837,
                    "outputTokens": 15_080,
                    "cachedReadTokens": 402_830,
                    "cachedWriteTokens": 0,
                    "thoughtTokens": 3_107,
                    "totalTokens": 479_747
                }
            })))
            .unwrap();

        drive_turn_streams(
            &mut streams,
            &mut prompt,
            &mut parked,
            &events_tx,
            Instant::now(),
            true,
        )
        .await
        .unwrap();
        let mut events = Vec::new();
        while let Ok(ev) = events_rx.try_recv() {
            events.push(ev);
        }
        assert!(
            events.contains(&ProviderEvent::ContextUsage {
                used_tokens: 58_160,
                window_tokens: Some(1_000_000),
            }),
            "usage_update must emit ContextUsage: {events:?}"
        );
        assert!(
            events.contains(&ProviderEvent::CumulativeUsage {
                usage: UsageBreakdown {
                    uncached_input_tokens: 61_837,
                    cache_write_tokens: 0,
                    cache_read_tokens: 402_830,
                    output_tokens: 15_080,
                    reasoning_tokens: 3_107,
                    usage_unknown: false,
                },
            }),
            "multi-step ACP Done must emit CumulativeUsage: {events:?}"
        );
        assert!(
            !events.iter().any(|e| matches!(
                e,
                ProviderEvent::UsageBreakdown { .. } | ProviderEvent::Usage { .. }
            )),
            "multi-step ACP Done must not emit single-request Usage/UsageBreakdown: {events:?}"
        );

        // 2. Multiple `usage_update` notifications even on step 1 (internal agy tool/retry)
        // also mark Done as CumulativeUsage.
        let (updates_tx2, updates_rx2) = tokio::sync::mpsc::unbounded_channel();
        let (_calls_tx2, calls_rx2) = tokio::sync::mpsc::unbounded_channel();
        let mut streams2 = SessionStreams {
            updates: updates_rx2,
            calls: calls_rx2,
        };
        let (done_tx2, done_rx2) = oneshot::channel::<RpcResult>();
        let mut prompt2 = Some(done_rx2);
        let mut parked2 = HashMap::new();
        let (events_tx2, mut events_rx2) = tokio::sync::mpsc::unbounded_channel();
        updates_tx2
            .send(SessionUpdateEvent::Other(json!({
                "sessionUpdate": "usage_update",
                "used": 16_509,
                "size": 1_000_000
            })))
            .unwrap();
        updates_tx2
            .send(SessionUpdateEvent::Other(json!({
                "sessionUpdate": "usage_update",
                "used": 24_061,
                "size": 1_000_000
            })))
            .unwrap();
        done_tx2
            .send(Ok(json!({
                "stopReason": "end_turn",
                "usage": {
                    "inputTokens": 20_000,
                    "outputTokens": 1_300,
                    "cachedReadTokens": 13_690
                }
            })))
            .unwrap();
        drive_turn_streams(
            &mut streams2,
            &mut prompt2,
            &mut parked2,
            &events_tx2,
            Instant::now(),
            false,
        )
        .await
        .unwrap();
        let mut events2 = Vec::new();
        while let Ok(ev) = events_rx2.try_recv() {
            events2.push(ev);
        }
        assert!(
            events2
                .iter()
                .any(|e| matches!(e, ProviderEvent::CumulativeUsage { .. })),
            "multiple usage_update events in one step must emit CumulativeUsage: {events2:?}"
        );
    }

    #[test]
    fn executor_notice_error_catches_safety_banners_without_false_positives() {
        let safety_banner = "\n⚠ agent executor error: generating and executing: A response attempt was blocked by content safety filters: The prompt could not be submitted.";
        assert!(executor_notice_error(safety_banner).is_some());

        // Normal prose discussing the error banner later in the reply must not trigger.
        let normal_prose = "Resumo da investigação:\nO erro `⚠ agent executor error: blocked by content safety filters` ocorreu no /compact.";
        assert!(executor_notice_error(normal_prose).is_none());

        // TurnOutput::on_message_chunk aborts with Err instead of letting compaction save the banner.
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut out = TurnOutput {
            events: &tx,
            emitted_any: false,
            in_reasoning: false,
            text_tail: String::new(),
            leading_text: String::new(),
            cumulative_usage: false,
        };
        assert!(out.on_message_chunk(safety_banner.into()).is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn persisted_session_reloads_via_session_load_and_invalidates_cleanly() {
        use std::os::unix::fs::PermissionsExt;

        let unique = format!(
            "slim-agy-persist-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        );
        let tmp = std::env::temp_dir().join(&unique);
        let gemini_dir = tmp.join("gemini");
        let bridge_dir = gemini_dir.join("bridge_cwd");
        std::fs::create_dir_all(&bridge_dir).unwrap();
        let log_file = tmp.join("rpc.log");
        let fail_load_flag = tmp.join("fail-load");
        let mock_bin = tmp.join("mock-agy.sh");
        let script = format!(
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":1}}}}\n' "$id"
      printf 'initialize\n' >> "{log}"
      ;;
    *'"method":"session/new"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"fresh-sess","configOptions":[{{"id":"model","currentValue":"gemini-4-carbon","options":[{{"value":"gemini-4-carbon"}}]}}]}}}}\n' "$id"
      printf 'session/new\n' >> "{log}"
      ;;
    *'"method":"session/load"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
      printf 'session/load\n' >> "{log}"
      if [ -f "{fail_flag}" ]; then
        printf '{{"jsonrpc":"2.0","id":%s,"error":{{"code":-32000,"message":"session not found"}}}}\n' "$id"
      else
        sess=$(printf '%s' "$line" | sed -n 's/.*"sessionId":"\([^"]*\)".*/\1/p')
        printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"%s","configOptions":[{{"id":"model","currentValue":"gemini-4-carbon","options":[{{"value":"gemini-4-carbon"}}]}}]}}}}\n' "$id" "$sess"
      fi
      ;;
    *'"method":"session/prompt"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
      printf 'session/prompt\n' >> "{log}"
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn"}}}}\n' "$id"
      ;;
    *'"method":"session/close"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
      printf 'session/close\n' >> "{log}"
      ;;
  esac
done
"#,
            log = log_file.display(),
            fail_flag = fail_load_flag.display(),
        );
        std::fs::write(&mock_bin, script).unwrap();
        let mut perms = std::fs::metadata(&mock_bin).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&mock_bin, perms).unwrap();

        struct Cleanup {
            account_key: String,
            dir: PathBuf,
        }
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let mut p = pool();
                p.spares.retain(|(acct, _), _| acct != &self.account_key);
                p.conversations.retain(|k, _| !k.starts_with(&self.account_key));
                p.servers.retain(|s| s.account_key != self.account_key);
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }
        let account_key = format!("persist-acct-{unique}");
        let _cleanup = Cleanup {
            account_key: account_key.clone(),
            dir: tmp.clone(),
        };
        let account = Account {
            key: account_key.clone(),
            gemini_dir: gemini_dir.clone(),
            credential_version: "v1".into(),
        };
        let cred = AgyCredential {
            access: "ya29.test".into(),
            refresh: String::new(),
            expires_ms: u64::MAX / 2,
            email: None,
            account_id: None,
        };
        let tools = Arc::new(Vec::<McpToolDefinition>::new());
        let tools_key = tools_fingerprint(&tools);
        let server = AgyServer::spawn(
            &mock_bin,
            &gemini_dir,
            &bridge_dir,
            account_key.clone(),
            "v1".into(),
            Vec::new(),
            tools_key.clone(),
        )
        .await
        .unwrap();
        pool().servers.push(Arc::clone(&server));

        let m1 = Arc::new(json!({ "role": "user", "content": "hello" }));
        let m2 = Arc::new(json!({ "role": "assistant", "content": "hi" }));
        let m3 = Arc::new(json!({ "role": "user", "content": "follow up" }));
        let prev_msgs = vec![Arc::clone(&m1), Arc::clone(&m2)];
        let prev_ids = message_ids(&prev_msgs);
        let sys_prompt = "You are Slim.";
        let sys_hash = crate::provider::fnv1a64(sys_prompt.as_bytes());
        let sess_key = "sess/../with-slashes";
        let client = reqwest::Client::new();

        // Save record and verify private Unix permissions + path safety.
        save_persisted_session_async(
            &account,
            sess_key,
            "persisted-sess-42",
            &bridge_dir,
            sys_hash,
            &prev_ids,
        )
        .await;
        let record_path = persisted_session_path(&gemini_dir, sess_key);
        assert_eq!(
            record_path.parent(),
            Some(persisted_sessions_dir(&gemini_dir).as_path()),
            "session_key must never traverse outside slim-sessions/"
        );
        assert_eq!(
            std::fs::metadata(persisted_sessions_dir(&gemini_dir))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&record_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        // Wrong account rejects and removes corrupt/mismatched state cleanly.
        assert!(load_persisted_session(&gemini_dir, "wrong-acct", sess_key).is_none());
        save_persisted_session_async(
            &account,
            sess_key,
            "persisted-sess-42",
            &bridge_dir,
            sys_hash,
            &prev_ids,
        )
        .await;

        // 1. Cold slot reloads persisted session via `session/load`.
        let next_input = AcpStepInput {
            model: "gemini-4-carbon".into(),
            effort: None,
            system_prompt: sys_prompt.into(),
            messages: vec![Arc::clone(&m1), Arc::clone(&m2), Arc::clone(&m3)],
            precomputed_message_ids: Vec::new(),
            tools: Arc::clone(&tools),
            tools_key: tools_key.clone(),
            credential: cred.clone(),
            cwd: bridge_dir.clone(),
            session_key: sess_key.into(),
            ephemeral: false,
            persist_session: true,
        };
        let next_ids = message_ids(&next_input.messages);
        let mut slot = None;
        attach(&client, &account, &next_input, &next_ids, &mut slot)
            .await
            .unwrap();
        let loaded = slot.as_ref().unwrap();
        assert_eq!(loaded.session_id, "persisted-sess-42");
        assert_eq!(loaded.delivered, prev_ids);
        assert!(loaded.last_completed_cleanly);

        // 2. Running a step deletes the persisted record before prompt and re-saves on clean Done.
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let res = run_step(
            &client,
            &account,
            &next_input,
            &mut slot,
            &tx,
            Instant::now(),
            false,
        )
        .await;
        assert!(res.is_ok(), "run_step failed: {res:?}");
        let refreshed = load_persisted_session(&gemini_dir, &account_key, sess_key)
            .expect("clean completion must persist updated delivered ids");
        assert_eq!(refreshed.session_id, "persisted-sess-42");
        assert_eq!(refreshed.delivered, next_ids);
        drop(slot);

        // 3. Unprompted warm spare in slot still reloads persisted session.
        let m3_reply = Arc::new(json!({ "role": "assistant", "content": "done" }));
        let m4_user = Arc::new(json!({ "role": "user", "content": "another" }));
        let after_step_input = AcpStepInput {
            model: "gemini-4-carbon".into(),
            effort: None,
            system_prompt: sys_prompt.into(),
            messages: vec![
                Arc::clone(&m1),
                Arc::clone(&m2),
                Arc::clone(&m3),
                Arc::clone(&m3_reply),
                Arc::clone(&m4_user),
            ],
            precomputed_message_ids: Vec::new(),
            tools: Arc::clone(&tools),
            tools_key: tools_key.clone(),
            credential: cred.clone(),
            cwd: bridge_dir.clone(),
            session_key: sess_key.into(),
            ephemeral: false,
            persist_session: true,
        };
        let after_step_ids = message_ids(&after_step_input.messages);
        let spare = Conversation::open(Arc::clone(&server), &bridge_dir)
            .await
            .unwrap();
        let mut spare_slot_val = Some(spare);
        attach(
            &client,
            &account,
            &after_step_input,
            &after_step_ids,
            &mut spare_slot_val,
        )
        .await
        .unwrap();
        assert_eq!(spare_slot_val.as_ref().unwrap().session_id, "persisted-sess-42");
        drop(spare_slot_val);

        // 4. Failed `session/load` on a live server clears stale record and falls back to `session/new`.
        std::fs::write(&fail_load_flag, b"1").unwrap();
        let m4 = Arc::new(json!({ "role": "assistant", "content": "ok" }));
        let m5 = Arc::new(json!({ "role": "user", "content": "next" }));
        let fallback_input = AcpStepInput {
            messages: vec![Arc::clone(&m1), Arc::clone(&m2), Arc::clone(&m3), m4, m5],
            ..next_input
        };
        let fallback_ids = message_ids(&fallback_input.messages);
        let mut fallback_slot = None;
        attach(
            &client,
            &account,
            &fallback_input,
            &fallback_ids,
            &mut fallback_slot,
        )
        .await
        .unwrap();
        assert_eq!(fallback_slot.as_ref().unwrap().session_id, "fresh-sess");
        assert!(
            !record_path.exists(),
            "stale persisted session must be removed when live session/load fails"
        );
        std::fs::remove_file(&fail_load_flag).unwrap();

        // 5. Divergent history / changed system_prompt removes persisted record cleanly.
        save_persisted_session_async(
            &account,
            sess_key,
            "persisted-sess-99",
            &bridge_dir,
            sys_hash,
            &prev_ids,
        )
        .await;
        let changed_sys_input = AcpStepInput {
            system_prompt: "Different system prompt".into(),
            ..fallback_input
        };
        let mut changed_slot = None;
        attach(
            &client,
            &account,
            &changed_sys_input,
            &fallback_ids,
            &mut changed_slot,
        )
        .await
        .unwrap();
        assert_eq!(changed_slot.as_ref().unwrap().session_id, "fresh-sess");
        assert!(!record_path.exists());

        // 6. Expired record is rejected and deleted.
        let expired = PersistedSession {
            account_key: account_key.clone(),
            session_key: sess_key.into(),
            session_id: "old-sess".into(),
            cwd: bridge_dir.display().to_string(),
            system_hash: sys_hash,
            delivered: prev_ids.clone(),
            updated_at_ms: 1,
        };
        save_persisted_session(&gemini_dir, &expired);
        assert!(load_persisted_session(&gemini_dir, &account_key, sess_key).is_none());
        assert!(!record_path.exists());

        let log = std::fs::read_to_string(&log_file).unwrap();
        let load_count = log.lines().filter(|l| *l == "session/load").count();
        assert_eq!(load_count, 3, "expected 2 successful + 1 failing session/load, log:\n{log}");
    }
}
