//! Antigravity CLI (`agy acp`) provider adapter: keeps 100% of Slim's harness
//! (tools, Code Mode, permissions, compaction, subagents) while delegating
//! authenticated inference to Google's official `agy` binary over ACP.

pub mod binary;
pub mod credentials;
pub mod host;
pub mod mcp_bridge;
mod server;

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub use binary::{agy_gemini_dir, agy_platform_key, agy_root_dir, resolve_agy_binary};
pub use credentials::{
    agy_authorization_code, agy_credential_env, agy_credential_key, agy_credential_version,
    export_agy_credentials, parse_agy_stored_credentials, refresh_agy_credentials,
    stage_agy_credentials, AgyAuthUrlParser, AgyCredential, AGY_OAUTH_CLIENT_ID,
};
pub use host::{
    agy_model_value, prewarm_antigravity_host, prewarm_antigravity_host_with_tools,
    probe_antigravity_models, quota_notice_error,
};
pub use mcp_bridge::McpToolDefinition;

use super::{
    HttpRequest, PreparedProviderRequest, ProviderAdapter, ProviderCapabilities, ProviderConfig,
    ProviderError, ProviderEvent, ProviderKind, ProviderMessage, StreamWire,
};

pub const ANTIGRAVITY_DEFAULT_BASE_URL: &str = "acp://antigravity-cli";
pub const ANTIGRAVITY_DEFAULT_MODEL: &str = "gemini-4-carbon";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AntigravityModel {
    pub id: &'static str,
    pub display_name: &'static str,
    pub context_window: u64,
    pub max_output_tokens: u32,
    pub reasoning_levels: &'static [&'static str],
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AntigravityCatalogEntry {
    pub id: String,
    pub display_name: String,
    pub context_window: u64,
    pub max_output_tokens: u32,
    pub reasoning_levels: Vec<String>,
}

const ANTIGRAVITY_MODELS: &[AntigravityModel] = &[
    AntigravityModel {
        id: "gemini-4-carbon",
        display_name: "Gemini 4 Carbon",
        context_window: 1_000_000,
        max_output_tokens: 65_536,
        reasoning_levels: &["low", "medium", "high", "xhigh"],
    },
    AntigravityModel {
        id: "gemini-4-neon",
        display_name: "Gemini 4 Neon",
        context_window: 1_000_000,
        max_output_tokens: 65_536,
        reasoning_levels: &["low", "medium", "high", "xhigh"],
    },
    AntigravityModel {
        id: "gemini-3.8-flash",
        display_name: "Gemini 3.8 Flash",
        context_window: 1_000_000,
        max_output_tokens: 65_536,
        reasoning_levels: &["low", "medium", "high"],
    },
    AntigravityModel {
        id: "claude-opus-4-6",
        display_name: "Claude Opus 4.6 (Antigravity)",
        context_window: 200_000,
        max_output_tokens: 64_000,
        reasoning_levels: &["low", "medium", "high"],
    },
    AntigravityModel {
        id: "claude-sonnet-4-6",
        display_name: "Claude Sonnet 4.6 (Antigravity)",
        context_window: 200_000,
        max_output_tokens: 64_000,
        reasoning_levels: &["low", "medium", "high"],
    },
];

pub fn antigravity_models() -> &'static [AntigravityModel] {
    ANTIGRAVITY_MODELS
}

pub fn antigravity_model(id: &str) -> Option<&'static AntigravityModel> {
    ANTIGRAVITY_MODELS.iter().find(|m| m.id == id)
}

pub fn is_antigravity_model_id(id: &str) -> bool {
    !id.trim().is_empty() && !id.contains(char::is_whitespace)
}

static NEXT_SESSION_SEQ: AtomicU64 = AtomicU64::new(1);
static NEXT_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

/// Prepared requests kept until streamed; one that never streams (a response
/// cache hit) is evicted by later ones.
const MAX_PENDING_REQUESTS: usize = 8;

#[derive(Clone)]
pub(crate) struct PendingAcpPayload {
    pub(crate) model: String,
    pub(crate) effort: Option<String>,
    pub(crate) system_prompt: String,
    pub(crate) messages: Vec<Arc<Value>>,
    pub(crate) message_ids: Vec<u64>,
    pub(crate) tools: Arc<Vec<McpToolDefinition>>,
    pub(crate) tools_key: String,
    pub(crate) ephemeral: bool,
}

/// The adapter's key into the host's live ACP sessions.
struct SessionLease {
    account_key: String,
    session_key: String,
    /// Whether the key is this adapter's alone, so its ACP session ends with it.
    owned: bool,
}

impl Drop for SessionLease {
    fn drop(&mut self) {
        if self.owned {
            host::release_conversation(&self.account_key, &self.session_key);
        }
    }
}

pub(crate) struct CachedAcpMessage {
    pub(crate) fp: u64,
    pub(crate) msg_id: u64,
    pub(crate) value: Arc<Value>,
    /// 0 = system/developer, 1 = tool, 2 = history (user/assistant).
    pub(crate) bucket: u8,
    pub(crate) estimated_bytes: u64,
}

pub struct AntigravityCliAdapter {
    config: ProviderConfig,
    credential: AgyCredential,
    cwd: PathBuf,
    session: SessionLease,
    default_ephemeral: bool,
    /// Prepared payloads keyed by `connect_request_id`, so the turn and a
    /// compaction prepared side by side never take each other's.
    pending: Mutex<HashMap<u64, PendingAcpPayload>>,
    tools_cache: Mutex<Option<(u64, String, Arc<Vec<McpToolDefinition>>)>>,
    wire_prefix_cache: Mutex<Vec<Arc<CachedAcpMessage>>>,
}

impl AntigravityCliAdapter {
    pub fn new(config: ProviderConfig, credential: AgyCredential, cwd: PathBuf) -> Self {
        let seq = NEXT_SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
        let session = SessionLease {
            account_key: agy_credential_key(&credential),
            session_key: format!("slim-{}-{seq}", std::process::id()),
            owned: true,
        };
        Self {
            config,
            credential,
            cwd,
            session,
            default_ephemeral: false,
            pending: Mutex::new(HashMap::new()),
            tools_cache: Mutex::new(None),
            wire_prefix_cache: Mutex::new(Vec::new()),
        }
    }

    /// Marks requests on this adapter as ephemeral (throwaway ACP session,
    /// never stealing a warm spare conversation).
    pub fn with_ephemeral(mut self, ephemeral: bool) -> Self {
        self.default_ephemeral = ephemeral;
        self
    }

    fn system_prompt(&self) -> &str {
        self.config
            .system_prompt_override
            .as_deref()
            .unwrap_or(super::NATIVE_SYSTEM_PROMPT)
    }

    /// Stores the payload `stream_acp` will run and returns the request that names it.
    fn prepare(
        &self,
        messages: &[ProviderMessage],
        tools: &[Value],
        system_prompt: &str,
        ephemeral: bool,
    ) -> PreparedProviderRequest {
        self.prepare_with_effort(
            messages,
            tools,
            system_prompt,
            ephemeral,
            self.config.reasoning_effort.as_deref(),
        )
    }

    fn prepare_with_effort(
        &self,
        messages: &[ProviderMessage],
        tools: &[Value],
        system_prompt: &str,
        ephemeral: bool,
        effort: Option<&str>,
    ) -> PreparedProviderRequest {
        let mut components = super::ProviderRequestComponents {
            system_bytes: system_prompt.len() as u64,
            tool_schema_bytes: 0,
            history_bytes: 0,
            tool_result_bytes: 0,
        };
        let mut serialized_chars =
            crate::context::estimate_system_and_tools_chars(system_prompt, tools);
        let mut input_item_hashes = Vec::with_capacity(messages.len());
        let (serialized_messages, precomputed_message_ids) = if ephemeral {
            let mut out = Vec::with_capacity(messages.len());
            let mut ids = Vec::with_capacity(messages.len());
            for m in messages {
                serialized_chars = serialized_chars
                    .saturating_add(crate::context::estimate_message_request_chars(m));
                let cached = build_cached_acp_message(m, acp_message_fingerprint(m));
                input_item_hashes.push(cached.fp);
                add_acp_component_bytes(&mut components, cached.bucket, cached.estimated_bytes);
                ids.push(cached.msg_id);
                out.push(cached.value);
            }
            (out, ids)
        } else {
            let fps: Vec<u64> = messages.iter().map(acp_message_fingerprint).collect();
            let snapshot = super::sync_prefix_cache(
                &self.wire_prefix_cache,
                &fps,
                |entry| entry.fp,
                |idx, fp| build_cached_acp_message(&messages[idx], fp),
            );
            let mut out = Vec::with_capacity(snapshot.len());
            let mut ids = Vec::with_capacity(snapshot.len());
            for (m, entry) in messages.iter().zip(snapshot.iter()) {
                serialized_chars = serialized_chars
                    .saturating_add(crate::context::estimate_message_request_chars(m));
                input_item_hashes.push(entry.fp);
                add_acp_component_bytes(&mut components, entry.bucket, entry.estimated_bytes);
                ids.push(entry.msg_id);
                out.push(Arc::clone(&entry.value));
            }
            (out, ids)
        };
        let (tools_key, parsed_tools) = self.cached_tools_with_key(tools);
        let stable_prefixes = super::ProviderRequestFingerprints {
            system: super::fnv1a64(system_prompt.as_bytes()),
            tools: if tools_key.is_empty() {
                0
            } else {
                super::fnv1a64(tools_key.as_bytes())
            },
        };
        let request_id = NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed);
        let prepared = PreparedProviderRequest::from_parts_precomputed(
            ANTIGRAVITY_DEFAULT_BASE_URL.into(),
            Vec::new(),
            unique_wire_body(request_id),
            components,
            stable_prefixes,
            input_item_hashes,
            serialized_chars,
            None,
            effort.is_some(),
            None,
            self,
        )
        .with_reasoning_effort(effort.map(str::to_owned))
        .with_connect_request_id(request_id);
        if let Ok(mut pending) = self.pending.lock() {
            if pending.len() >= MAX_PENDING_REQUESTS {
                if let Some(oldest) = pending.keys().min().copied() {
                    pending.remove(&oldest);
                }
            }
            pending.insert(
                request_id,
                PendingAcpPayload {
                    model: self.config.model.clone(),
                    effort: effort.map(str::to_owned),
                    system_prompt: system_prompt.to_owned(),
                    messages: serialized_messages,
                    message_ids: precomputed_message_ids,
                    tools: parsed_tools,
                    tools_key,
                    ephemeral: ephemeral || self.default_ephemeral,
                },
            );
        }
        prepared
    }

    /// Process-global memo of parsed `McpToolDefinition`s and wire fingerprints
    /// so fresh adapters created per turn reuse the same `Arc` without cloning
    /// or re-serializing every tool's JSON schema.
    fn cached_tools_with_key(&self, tools: &[Value]) -> (String, Arc<Vec<McpToolDefinition>>) {
        type GlobalToolsEntry = (usize, String, Arc<Vec<McpToolDefinition>>);
        static GLOBAL_TOOLS_CACHE: std::sync::OnceLock<Mutex<HashMap<u64, GlobalToolsEntry>>> =
            std::sync::OnceLock::new();
        let fp = tools_value_fingerprint(tools);
        if let Ok(guard) = self.tools_cache.lock() {
            if let Some((cached_fp, cached_key, cached)) = guard.as_ref() {
                if *cached_fp == fp && cached.len() == tools.len() {
                    return (cached_key.clone(), Arc::clone(cached));
                }
            }
        }
        {
            let global = GLOBAL_TOOLS_CACHE
                .get_or_init(|| Mutex::new(HashMap::new()))
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some((len, cached_key, cached)) = global.get(&fp) {
                if *len == tools.len() {
                    if let Ok(mut local) = self.tools_cache.lock() {
                        *local = Some((fp, cached_key.clone(), Arc::clone(cached)));
                    }
                    return (cached_key.clone(), Arc::clone(cached));
                }
            }
        }
        let parsed = Arc::new(parse_antigravity_tool_definitions(tools));
        let key = host::tools_fingerprint(&parsed);
        {
            let mut global = GLOBAL_TOOLS_CACHE
                .get_or_init(|| Mutex::new(HashMap::new()))
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if global.len() >= 16 {
                global.clear();
            }
            global.insert(fp, (tools.len(), key.clone(), Arc::clone(&parsed)));
        }
        if let Ok(mut guard) = self.tools_cache.lock() {
            *guard = Some((fp, key.clone(), Arc::clone(&parsed)));
        }
        (key, parsed)
    }

    #[cfg(test)]
    fn cached_tools(&self, tools: &[Value]) -> Arc<Vec<McpToolDefinition>> {
        self.cached_tools_with_key(tools).1
    }

    /// Binds this adapter to a persistent Slim session ID: later adapters of
    /// the same session continue its live ACP session.
    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        let id = session_id.into();
        if !id.trim().is_empty() {
            self.session.session_key = id;
            self.session.owned = false;
        }
        self
    }

    pub fn session_key(&self) -> &str {
        &self.session.session_key
    }

    pub fn with_response_cache_scope_id(mut self, scope_id: u64) -> Self {
        self.config = self.config.with_response_cache_scope_id(scope_id);
        self
    }

    /// Parses a structured JSON `api_key` carrying `AgyCredential` (or falls
    /// back to treating the raw string as an access token).
    pub fn credential_from_api_key(api_key: &str) -> Result<AgyCredential, String> {
        let trimmed = api_key.trim();
        if trimmed.starts_with('{') {
            serde_json::from_str::<AgyCredential>(trimmed)
                .map_err(|e| format!("Invalid Antigravity CLI credential JSON: {e}"))
        } else if !trimmed.is_empty() {
            Ok(AgyCredential {
                access: trimmed.to_owned(),
                refresh: String::new(),
                expires_ms: credentials::MAX_RFC3339_MS,
                email: None,
                account_id: None,
            })
        } else {
            Err("Antigravity CLI requires sign-in. Run /login antigravity-cli.".into())
        }
    }
}

impl ProviderAdapter for AntigravityCliAdapter {
    fn kind(&self) -> ProviderKind {
        ProviderKind::AntigravityCli
    }

    fn wire_kind(&self) -> ProviderKind {
        ProviderKind::OpenAiCompatible
    }

    fn stream_wire(&self) -> StreamWire {
        StreamWire::Acp
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            reports_cache_read_tokens: true,
            reports_cache_write_tokens: true,
            ..ProviderCapabilities::default()
        }
    }

    fn accepts_tool_result_images(&self) -> bool {
        true
    }

    fn model(&self) -> &str {
        &self.config.model
    }

    fn system_prompt_for_budget(&self) -> Option<&str> {
        Some(self.system_prompt())
    }

    fn request_envelope_upper_bound_chars(&self) -> Option<u64> {
        Some(2_048)
    }

    fn compaction_low_effort(&self) -> Option<&'static str> {
        Some("low")
    }

    fn with_model_override(
        &self,
        request: PreparedProviderRequest,
        model: &str,
    ) -> PreparedProviderRequest {
        let trimmed = model.trim();
        if trimmed.is_empty() || trimmed == self.config.model {
            return request;
        }
        if let Some(id) = request.connect_request_id {
            if let Ok(mut pending) = self.pending.lock() {
                if let Some(payload) = pending.get_mut(&id) {
                    payload.model = trimmed.to_owned();
                }
            }
        }
        request
    }

    fn with_adaptive_reasoning_effort(
        &self,
        request: PreparedProviderRequest,
        effort: &str,
    ) -> PreparedProviderRequest {
        // Changing thought_level mid-session on Claude-via-Antigravity invalidates
        // Anthropic's prompt KV-cache just like on direct Anthropic wire.
        if self.config.model.to_ascii_lowercase().contains("claude") {
            return request;
        }
        let Some(target_rank) = acp_effort_rank(effort) else {
            return request;
        };
        let Some(id) = request.connect_request_id else {
            return request;
        };
        let mut lowered = false;
        if let Ok(mut pending) = self.pending.lock() {
            if let Some(payload) = pending.get_mut(&id) {
                let current_rank = payload
                    .effort
                    .as_deref()
                    .and_then(acp_effort_rank)
                    .unwrap_or(2); // Antigravity sessions default to "high"
                if target_rank < current_rank {
                    payload.effort = Some(effort.to_owned());
                    lowered = true;
                }
            }
        }
        if lowered {
            request.with_reasoning_effort(Some(effort.to_owned()))
        } else {
            request
        }
    }

    /// A subagent runs in its own ACP session of the same `agy` process,
    /// instead of taking turns with the parent on one session.
    fn fork_conversation(&self) -> Option<Self> {
        Some(Self::new(
            self.config.clone(),
            self.credential.clone(),
            self.cwd.clone(),
        ))
    }

    fn fast_compaction_model(&self) -> Option<(&'static str, u64)> {
        let lower = self.config.model.to_ascii_lowercase();
        if lower.contains("flash") || lower.contains("haiku") || lower.contains("mini") {
            return None;
        }
        Some(("gemini-3.8-flash", 1_000_000))
    }

    fn parse_event(&self, _value: &Value) -> Result<Vec<ProviderEvent>, ProviderError> {
        Ok(Vec::new())
    }

    fn build_request(&self, prompt: &str) -> HttpRequest {
        self.build_messages_request_with_tools(&[ProviderMessage::user(prompt)], &[])
    }

    fn build_messages_request(&self, messages: &[ProviderMessage]) -> HttpRequest {
        self.build_messages_request_with_tools(messages, &[])
    }

    fn prepare_messages_request_with_tools_checked(
        &self,
        messages: &[ProviderMessage],
        tools: &[Value],
    ) -> Result<PreparedProviderRequest, ProviderError> {
        super::normalize_messages(messages)?;
        Ok(self.prepare(messages, tools, self.system_prompt(), false))
    }

    /// A summary runs in a throwaway session with no tools and low effort, so
    /// it neither disturbs the live conversation nor wastes thinking budget.
    fn prepare_compaction_request_checked(
        &self,
        messages: &[ProviderMessage],
    ) -> Result<PreparedProviderRequest, ProviderError> {
        super::normalize_messages(messages)?;
        Ok(self.prepare_with_effort(
            messages,
            &[],
            crate::context::SUMMARIZATION_SYSTEM_PROMPT,
            true,
            Some("low"),
        ))
    }

    fn build_messages_request_with_tools(
        &self,
        messages: &[ProviderMessage],
        tools: &[Value],
    ) -> HttpRequest {
        let body = json!({
            "model": self.config.model,
            "reasoning_effort": self.config.reasoning_effort,
            "system": self.system_prompt(),
            "messages": serialize_acp_messages(messages),
            "tools": tools,
        });
        HttpRequest {
            url: ANTIGRAVITY_DEFAULT_BASE_URL.into(),
            headers: Vec::new(),
            body: body.to_string(),
        }
    }

    fn stream_acp<'a>(
        &'a self,
        client: &'a Client,
        request: PreparedProviderRequest,
        events_tx: tokio::sync::mpsc::UnboundedSender<ProviderEvent>,
    ) -> Pin<Box<dyn Future<Output = Result<bool, ProviderError>> + Send + 'a>> {
        Box::pin(async move {
            let pending = request
                .connect_request_id
                .and_then(|id| self.pending.lock().ok()?.get(&id).cloned());
            let payload = match pending {
                Some(payload) => payload,
                // A request built as plain JSON (`build_messages_request_with_tools`).
                None => parse_acp_body(&request.body, &self.config.model)?,
            };
            let step = host::AcpStepInput {
                model: payload.model,
                effort: payload.effort,
                system_prompt: payload.system_prompt,
                messages: payload.messages,
                precomputed_message_ids: payload.message_ids,
                tools: payload.tools,
                tools_key: payload.tools_key,
                credential: self.credential.clone(),
                cwd: self.cwd.clone(),
                session_key: self.session.session_key.clone(),
                ephemeral: payload.ephemeral,
            };
            let result = host::run_acp_step(client, step, events_tx).await;
            let keep_for_retry = result.as_ref().is_err_and(|err| {
                err.is_retryable()
                    || matches!(
                        err,
                        ProviderError::TransientRemote { .. }
                            | ProviderError::Http {
                                status: 429 | 500..=599,
                                ..
                            }
                    )
            });
            if !keep_for_retry {
                if let Some(id) = request.connect_request_id {
                    if let Ok(mut map) = self.pending.lock() {
                        map.remove(&id);
                    }
                }
            }
            result
        })
    }
}

/// A wire body no other request has, in this run or an earlier one. The
/// response cache keys on it, and a reply of `agy` belongs to one live ACP
/// session: replayed for another request it would answer from a different
/// conversation and leave this one's session waiting on its tool results.
fn unique_wire_body(request_id: u64) -> Vec<u8> {
    static RUN_STARTED_NANOS: OnceLock<u128> = OnceLock::new();
    let run = RUN_STARTED_NANOS.get_or_init(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos())
    });
    format!("agy-{}-{run}-{request_id}", std::process::id()).into_bytes()
}

pub(crate) fn acp_effort_rank(effort: &str) -> Option<u8> {
    match effort.trim().to_ascii_lowercase().as_str() {
        "low" => Some(0),
        "medium" => Some(1),
        "high" => Some(2),
        "xhigh" | "max" => Some(3),
        _ => None,
    }
}

fn parse_acp_body(body: &[u8], default_model: &str) -> Result<PendingAcpPayload, ProviderError> {
    let body: Value = serde_json::from_slice(body)
        .map_err(|_| ProviderError::invalid("Antigravity ACP request body is invalid JSON"))?;
    let text = |field: &str| body.get(field).and_then(Value::as_str);
    let list = |field: &str| body.get(field).and_then(Value::as_array);
    let parsed_tools =
        list("tools").map_or_else(Vec::new, |tools| parse_antigravity_tool_definitions(tools));
    let tools_key = host::tools_fingerprint(&parsed_tools);
    Ok(PendingAcpPayload {
        model: text("model").unwrap_or(default_model).to_owned(),
        effort: text("reasoning_effort").map(str::to_owned),
        system_prompt: text("system").unwrap_or("").to_owned(),
        messages: list("messages")
            .map(|items| items.iter().cloned().map(Arc::new).collect())
            .unwrap_or_default(),
        message_ids: Vec::new(),
        tools: Arc::new(parsed_tools),
        tools_key,
        ephemeral: false,
    })
}

pub fn parse_antigravity_tool_definitions(tools: &[Value]) -> Vec<McpToolDefinition> {
    tools
        .iter()
        .filter_map(|t| {
            let name = t.get("name").and_then(Value::as_str)?.to_owned();
            let description = t
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let input_schema = t
                .get("input_schema")
                .or_else(|| t.get("parameters"))
                .cloned()
                .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
            Some(McpToolDefinition {
                name,
                description,
                input_schema,
            })
        })
        .collect()
}

pub(crate) fn acp_message_fingerprint(m: &ProviderMessage) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    m.role.hash(&mut h);
    m.content.hash(&mut h);
    m.name.hash(&mut h);
    m.tool_call_id.hash(&mut h);
    m.content_blocks.len().hash(&mut h);
    for block in &m.content_blocks {
        match block {
            super::ProviderContentBlock::Text(t) => {
                1u8.hash(&mut h);
                t.hash(&mut h);
            }
            super::ProviderContentBlock::Image { media_type, data } => {
                2u8.hash(&mut h);
                media_type.hash(&mut h);
                data.hash(&mut h);
            }
            super::ProviderContentBlock::Audio { media_type, data } => {
                3u8.hash(&mut h);
                media_type.hash(&mut h);
                data.hash(&mut h);
            }
            super::ProviderContentBlock::File { media_type, data } => {
                4u8.hash(&mut h);
                media_type.hash(&mut h);
                data.hash(&mut h);
            }
            super::ProviderContentBlock::Unsupported { kind } => {
                5u8.hash(&mut h);
                kind.hash(&mut h);
            }
        }
    }
    h.finish()
}

pub(crate) fn add_acp_component_bytes(
    components: &mut super::ProviderRequestComponents,
    bucket: u8,
    bytes: u64,
) {
    match bucket {
        0 => components.system_bytes = components.system_bytes.saturating_add(bytes),
        1 => components.tool_result_bytes = components.tool_result_bytes.saturating_add(bytes),
        _ => components.history_bytes = components.history_bytes.saturating_add(bytes),
    }
}

pub(crate) fn build_cached_acp_message(m: &ProviderMessage, fp: u64) -> CachedAcpMessage {
    let bucket = match m.role.as_str() {
        "system" | "developer" => 0,
        "tool" => 1,
        _ => 2,
    };
    let mut extra_bytes = m
        .name
        .as_ref()
        .map_or(0, String::len)
        .saturating_add(m.tool_call_id.as_ref().map_or(0, String::len))
        .saturating_add(m.role.len())
        .saturating_add(32);
    for block in &m.content_blocks {
        match block {
            super::ProviderContentBlock::Text(t) => {
                extra_bytes = extra_bytes.saturating_add(t.len())
            }
            super::ProviderContentBlock::Image { data, .. }
            | super::ProviderContentBlock::Audio { data, .. }
            | super::ProviderContentBlock::File { data, .. } => {
                extra_bytes = extra_bytes.saturating_add(data.len());
            }
            super::ProviderContentBlock::Unsupported { kind } => {
                extra_bytes = extra_bytes.saturating_add(kind.len());
            }
        }
    }
    let estimated_bytes = (m.content.len().saturating_add(extra_bytes)) as u64;
    let value = serialize_acp_message(m);
    let msg_id = host::message_id_from_value(&value);
    CachedAcpMessage {
        fp,
        msg_id,
        value: Arc::new(value),
        bucket,
        estimated_bytes,
    }
}

fn serialize_acp_message(m: &ProviderMessage) -> Value {
    let mut images = Vec::new();
    let text = if m.content_blocks.is_empty() {
        m.content.clone()
    } else {
        let mut buf = String::new();
        if !m.content.is_empty() {
            buf.push_str(&m.content);
        }
        for block in super::normalized_blocks_for_request(&m.content_blocks) {
            match block {
                super::NormalizedContentBlock::Text(t) => {
                    if !buf.is_empty() && !t.is_empty() {
                        buf.push('\n');
                    }
                    buf.push_str(&t);
                }
                super::NormalizedContentBlock::Image { media_type, data } => {
                    images.push(json!({
                        "media_type": media_type,
                        "data": data,
                    }));
                }
                super::NormalizedContentBlock::Audio { media_type, .. } => {
                    if !buf.is_empty() {
                        buf.push('\n');
                    }
                    buf.push_str(&format!("[audio {media_type} omitted]"));
                }
                super::NormalizedContentBlock::File { media_type, .. } => {
                    if !buf.is_empty() {
                        buf.push('\n');
                    }
                    buf.push_str(&format!("[file {media_type} omitted]"));
                }
                super::NormalizedContentBlock::Placeholder { kind } => {
                    if !buf.is_empty() {
                        buf.push('\n');
                    }
                    buf.push_str(&format!("[{kind} content unavailable offline]"));
                }
            }
        }
        if buf.is_empty() {
            m.content.clone()
        } else {
            buf
        }
    };
    let mut obj = json!({
        "role": m.role,
        "content": text,
        "name": m.name,
        "tool_call_id": m.tool_call_id,
    });
    if !images.is_empty() {
        obj["images"] = Value::Array(images);
    }
    obj
}

pub(crate) fn serialize_acp_messages(messages: &[ProviderMessage]) -> Vec<Value> {
    messages.iter().map(serialize_acp_message).collect()
}

fn hash_json_value(hasher: &mut impl std::hash::Hasher, value: &Value) {
    use std::hash::Hash;
    match value {
        Value::Null => 0u8.hash(hasher),
        Value::Bool(b) => {
            1u8.hash(hasher);
            b.hash(hasher);
        }
        Value::Number(n) => {
            2u8.hash(hasher);
            if let Some(u) = n.as_u64() {
                0u8.hash(hasher);
                u.hash(hasher);
            } else if let Some(i) = n.as_i64() {
                1u8.hash(hasher);
                i.hash(hasher);
            } else if let Some(f) = n.as_f64() {
                2u8.hash(hasher);
                f.to_bits().hash(hasher);
            }
        }
        Value::String(s) => {
            3u8.hash(hasher);
            s.len().hash(hasher);
            hasher.write(s.as_bytes());
        }
        Value::Array(items) => {
            4u8.hash(hasher);
            items.len().hash(hasher);
            for item in items {
                hash_json_value(hasher, item);
            }
        }
        Value::Object(map) => {
            5u8.hash(hasher);
            map.len().hash(hasher);
            for (k, v) in map {
                k.len().hash(hasher);
                hasher.write(k.as_bytes());
                hash_json_value(hasher, v);
            }
        }
    }
}

pub(crate) fn tools_value_fingerprint(tools: &[Value]) -> u64 {
    use std::hash::Hasher;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    hasher.write_usize(tools.len());
    for tool in tools {
        hash_json_value(&mut hasher, tool);
    }
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::mcp_bridge::{McpBridge, McpToolOutput};
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpStream;

    #[test]
    fn auth_url_parser_validates_client_id_and_extracts_code() {
        let mut parser = AgyAuthUrlParser::default();
        let test_client_id = if AGY_OAUTH_CLIENT_ID.is_empty() {
            "test-client.apps.googleusercontent.com"
        } else {
            AGY_OAUTH_CLIENT_ID
        };
        let url = format!(
            "https://accounts.google.com/o/oauth2/v2/auth?client_id={test_client_id}&scope=openid"
        );
        assert_eq!(parser.push("Open this URL:\n", false).unwrap(), None);
        assert_eq!(parser.push(&format!("{url}\n"), false).unwrap(), Some(url));

        let mut bad = AgyAuthUrlParser::default();
        assert!(bad
            .push(
                "https://accounts.google.com/o/oauth2/v2/auth?client_id=wrong\n",
                false
            )
            .is_err());

        assert_eq!(
            agy_authorization_code("http://localhost:8080/cb?code=abc123&state=s").unwrap(),
            "abc123"
        );
        assert_eq!(
            agy_authorization_code("  raw_code_42  ").unwrap(),
            "raw_code_42"
        );
        assert!(agy_authorization_code("   ").is_err());
    }

    #[test]
    fn stored_credentials_parse_and_stage_roundtrip() {
        let raw = json!({
            "auth_method": "consumer",
            "id_token_email": "dev@example.com",
            "token": {
                "access_token": "ya29.access",
                "refresh_token": "1//refresh",
                "expiry": "2030-01-02T03:04:05Z"
            }
        });
        let parsed = parse_agy_stored_credentials(&raw).unwrap();
        assert_eq!(parsed.access, "ya29.access");
        assert_eq!(parsed.refresh, "1//refresh");
        assert_eq!(parsed.email.as_deref(), Some("dev@example.com"));
        assert!(parsed.expires_ms > 1_800_000_000_000);

        let tmp = std::env::temp_dir().join(format!("slim-agy-cred-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        stage_agy_credentials(&parsed, &tmp).unwrap();
        let exported = export_agy_credentials(&tmp).unwrap();
        assert_eq!(exported.access, parsed.access);
        assert_eq!(exported.refresh, parsed.refresh);
        assert_eq!(exported.email, parsed.email);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn keychain_credentials_decode_go_keyring_and_tz_offset_expiry() {
        let raw = json!({
            "auth_method": "consumer",
            "id_token_email": "dev@example.com",
            "token": {
                "access_token": "ya29.access",
                "refresh_token": "1//refresh",
                "expiry": "2030-01-02T00:04:05.500-03:00"
            }
        });
        let raw_bytes = serde_json::to_vec(&raw).unwrap();
        let b64 = encode_b64_std(&raw_bytes);
        let prefixed =
            credentials::parse_agy_keychain_credentials(&format!("go-keyring-base64:{b64}\n"))
                .unwrap();
        let unprefixed = credentials::parse_agy_keychain_credentials(&b64).unwrap();
        assert_eq!(prefixed, unprefixed);
        assert_eq!(prefixed.access, "ya29.access");
        assert_eq!(prefixed.refresh, "1//refresh");
        assert_eq!(prefixed.email.as_deref(), Some("dev@example.com"));
        // 00:04:05.500-03:00 == 03:04:05.500Z
        assert_eq!(
            prefixed.expires_ms,
            credentials::parse_rfc3339_ms("2030-01-02T03:04:05.500Z").unwrap()
        );
        assert_eq!(
            credentials::parse_rfc3339_ms("2030-01-02T05:04:05+02:00").unwrap(),
            credentials::parse_rfc3339_ms("2030-01-02T03:04:05Z").unwrap()
        );
        assert!(credentials::parse_agy_keychain_credentials("not a keyring payload").is_err());
        assert!(credentials::parse_agy_keychain_credentials("   ").is_err());
    }

    #[test]
    fn prompt_blocks_inject_system_reminder_once() {
        let mut pending = Some("You are Slim.".to_owned());
        let first = host::build_prompt_blocks(pending.take(), "hello");
        assert_eq!(
            first,
            vec![
                json!({ "type": "text", "text": "<system-reminder>\nYou are Slim.\n</system-reminder>" }),
                json!({ "type": "text", "text": "hello" }),
            ]
        );
        let second = host::build_prompt_blocks(pending.take(), "again");
        assert_eq!(second, vec![json!({ "type": "text", "text": "again" })]);
    }

    fn encode_b64_std(bytes: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
        for chunk in bytes.chunks(3) {
            let b0 = u32::from(chunk[0]);
            let b1 = if chunk.len() > 1 {
                u32::from(chunk[1])
            } else {
                0
            };
            let b2 = if chunk.len() > 2 {
                u32::from(chunk[2])
            } else {
                0
            };
            let n = (b0 << 16) | (b1 << 8) | b2;
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
            out.push(if chunk.len() > 1 {
                TABLE[((n >> 6) & 0x3f) as usize] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                TABLE[(n & 0x3f) as usize] as char
            } else {
                '='
            });
        }
        out
    }

    #[test]
    fn model_value_and_quota_notice_work() {
        let advertised = vec![
            "gemini-4-carbon".to_owned(),
            "gemini-4-hydrogen-high".to_owned(),
        ];
        assert_eq!(
            agy_model_value("gemini-4-carbon", Some("high"), Some(&advertised)),
            "gemini-4-carbon"
        );
        assert_eq!(
            agy_model_value("gemini-4-hydrogen", Some("high"), Some(&advertised)),
            "gemini-4-hydrogen-high"
        );
        assert!(matches!(
            quota_notice_error("⚠ API error: RESOURCE_EXHAUSTED (code 429)"),
            Some(ProviderError::Http { status: 429, .. })
        ));
    }

    #[tokio::test]
    async fn mcp_bridge_lists_tools_and_parks_calls() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let bridge = McpBridge::start(
            vec![McpToolDefinition {
                name: "read".into(),
                description: "Read a file".into(),
                input_schema: json!({ "type": "object" }),
            }],
            tx,
        )
        .await
        .unwrap();
        let stream = TcpStream::connect(("127.0.0.1", bridge.port()))
            .await
            .unwrap();
        let (r, mut w) = stream.into_split();
        let mut lines = BufReader::new(r).lines();

        w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\",\"params\":{}}\n")
            .await
            .unwrap();
        let listed: Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(listed["result"]["tools"][0]["name"], "read");

        w.write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"read\",\"arguments\":{\"path\":\"a.rs\"},\"_meta\":{\"antigravity.google/conversation_id\":\"sess-1\"}}}\n",
        )
        .await
        .unwrap();
        let parked = rx.recv().await.unwrap();
        assert_eq!(parked.name, "read");
        assert_eq!(parked.arguments["path"], "a.rs");
        assert_eq!(parked.session_id.as_deref(), Some("sess-1"));
        let _ = parked.reply.send(McpToolOutput::text("ok-content", false));

        let resp: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(resp["id"], 2);
        assert_eq!(resp["result"]["content"][0]["text"], "ok-content");

        // Dynamic tool update notifies connected clients and updates tools/list.
        bridge
            .update_tools(vec![
                McpToolDefinition {
                    name: "read".into(),
                    description: "Read a file".into(),
                    input_schema: json!({ "type": "object" }),
                },
                McpToolDefinition {
                    name: "write".into(),
                    description: "Write a file".into(),
                    input_schema: json!({ "type": "object" }),
                },
            ])
            .await;
        let notice: Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(notice["method"], "notifications/tools/list_changed");

        w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/list\",\"params\":{}}\n")
            .await
            .unwrap();
        let listed2: Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(listed2["result"]["tools"].as_array().unwrap().len(), 2);
        assert_eq!(listed2["result"]["tools"][1]["name"], "write");
    }

    #[test]
    fn adapter_session_keys_are_unique_and_respect_explicit_session_id() {
        let cred = AgyCredential {
            access: "ya29.test".into(),
            refresh: "1//ref".into(),
            expires_ms: u64::MAX / 2,
            email: None,
            account_id: None,
        };
        let mk_cfg =
            || ProviderConfig::openai(ANTIGRAVITY_DEFAULT_BASE_URL, ANTIGRAVITY_DEFAULT_MODEL, "");
        let a = AntigravityCliAdapter::new(mk_cfg(), cred.clone(), PathBuf::from("."));
        let b = AntigravityCliAdapter::new(mk_cfg(), cred.clone(), PathBuf::from("."));
        assert_ne!(
            a.session_key(),
            b.session_key(),
            "two adapters in the same process must not share an ACP session"
        );
        let c = AntigravityCliAdapter::new(mk_cfg(), cred, PathBuf::from("."))
            .with_session_id("sess-42");
        assert_eq!(c.session_key(), "sess-42");

        // A subagent never continues the parent's session, named or not.
        let fork = c
            .fork_conversation()
            .expect("antigravity forks conversations");
        assert_ne!(fork.session_key(), "sess-42");
        assert_ne!(fork.session_key(), a.session_key());
        assert!(fork.session.owned);
        assert!(!c.session.owned);
    }

    #[test]
    fn turn_and_compaction_prepared_side_by_side_keep_their_own_payload() {
        let adapter = test_adapter();
        let tools = vec![json!({ "name": "read", "input_schema": { "type": "object" } })];
        let turn = adapter
            .prepare_messages_request_with_tools_checked(&[ProviderMessage::user("hi")], &tools)
            .unwrap();
        let compaction = adapter
            .prepare_compaction_request_checked(&[ProviderMessage::user("old history")])
            .unwrap();
        let (turn_id, compaction_id) = (
            turn.connect_request_id.unwrap(),
            compaction.connect_request_id.unwrap(),
        );
        assert_ne!(turn_id, compaction_id);

        let mut pending = adapter.pending.lock().unwrap();
        let compaction = pending.remove(&compaction_id).unwrap();
        assert!(compaction.ephemeral);
        assert!(compaction.tools.is_empty());
        assert_eq!(
            compaction.system_prompt,
            crate::context::SUMMARIZATION_SYSTEM_PROMPT
        );
        assert_eq!(compaction.messages[0]["content"], "old history");
        let turn = pending.remove(&turn_id).unwrap();
        assert!(!turn.ephemeral);
        assert_eq!(turn.tools.len(), 1);
        assert_eq!(turn.messages[0]["content"], "hi");
    }

    #[test]
    fn identical_requests_never_share_a_response_cache_key() {
        let adapter = test_adapter();
        let other = test_adapter();
        let prepare = |adapter: &AntigravityCliAdapter| {
            adapter
                .prepare_messages_request_with_tools_checked(&[ProviderMessage::user("hi")], &[])
                .unwrap()
        };
        let (first, again, elsewhere) = (prepare(&adapter), prepare(&adapter), prepare(&other));
        assert_ne!(first.body(), again.body());
        assert_ne!(first.body(), elsewhere.body());
        assert_ne!(
            adapter.cache_key_for_prepared(&first),
            adapter.cache_key_for_prepared(&again)
        );
        assert_ne!(
            adapter.cache_key_for_prepared(&first),
            other.cache_key_for_prepared(&elsewhere)
        );
    }

    #[test]
    fn serialized_chars_count_blocks_tool_calls_and_tool_schemas() {
        let adapter = test_adapter();
        let tools = vec![json!({
            "type": "function",
            "function": {
                "name": "read",
                "description": "Read a file",
                "parameters": { "type": "object", "properties": { "path": { "type": "string" } } }
            }
        })];
        let messages = vec![
            ProviderMessage::user("olá"),
            ProviderMessage::assistant(
                "vou ler",
                vec![crate::provider::ProviderToolCall {
                    id: "call-1".into(),
                    name: "read".into(),
                    arguments: "{\"path\":\"a.rs\"}".into(),
                }],
            ),
            ProviderMessage::tool("read", "call-1", "saída da ferramenta").with_content_blocks(
                vec![crate::provider::ProviderContentBlock::Text(
                    "bloco de texto".into(),
                )],
            ),
        ];
        let prepared = adapter
            .prepare_messages_request_with_tools_checked(&messages, &tools)
            .unwrap();
        let expected =
            crate::context::estimate_system_and_tools_chars(adapter.system_prompt(), &tools)
                + messages
            .iter()
            .map(crate::context::estimate_message_request_chars)
            .sum::<u64>();
        assert_eq!(prepared.serialized_chars(), expected);
        let content_only = messages.iter().map(|m| m.content.len() as u64).sum::<u64>()
            + adapter.system_prompt().len() as u64;
        assert!(
            prepared.serialized_chars() > content_only,
            "tool calls, blocks and schemas must count toward the request size"
        );
    }

    #[test]
    fn prepared_requests_that_never_stream_are_evicted_oldest_first() {
        let adapter = test_adapter();
        let ids: Vec<u64> = (0..=MAX_PENDING_REQUESTS)
            .map(|_| {
                adapter
                    .prepare_messages_request_with_tools_checked(
                        &[ProviderMessage::user("hi")],
                        &[],
                    )
                    .unwrap()
                    .connect_request_id
                    .unwrap()
            })
            .collect();
        let pending = adapter.pending.lock().unwrap();
        assert_eq!(pending.len(), MAX_PENDING_REQUESTS);
        assert!(!pending.contains_key(&ids[0]));
        assert!(pending.contains_key(ids.last().unwrap()));
    }

    #[test]
    fn plain_json_requests_parse_into_a_turn_payload() {
        let adapter = test_adapter();
        let request = adapter.build_messages_request_with_tools(
            &[ProviderMessage::user("hi")],
            &[json!({ "name": "read", "parameters": { "type": "object" } })],
        );
        let payload = parse_acp_body(request.body.as_bytes(), "fallback-model").unwrap();
        assert_eq!(payload.model, ANTIGRAVITY_DEFAULT_MODEL);
        assert_eq!(payload.messages[0]["content"], "hi");
        assert_eq!(payload.tools[0].name, "read");
        assert!(!payload.ephemeral);
        assert!(parse_acp_body(b"not json", "fallback-model").is_err());
    }

    fn test_adapter() -> AntigravityCliAdapter {
        let cred = AgyCredential {
            access: "ya29.test".into(),
            refresh: "1//ref".into(),
            expires_ms: u64::MAX / 2,
            email: None,
            account_id: None,
        };
        let cfg =
            ProviderConfig::openai(ANTIGRAVITY_DEFAULT_BASE_URL, ANTIGRAVITY_DEFAULT_MODEL, "");
        AntigravityCliAdapter::new(cfg, cred, PathBuf::from("."))
    }

    #[test]
    fn extract_config_current_value_reads_session_defaults() {
        let payload = json!({
            "sessionId": "s1",
            "configOptions": [
                { "id": "model", "currentValue": "gemini-4-carbon", "options": [] },
                { "id": "thought_level", "currentValue": "high", "options": [] }
            ]
        });
        assert_eq!(
            host::extract_config_current_value(&payload, "model").as_deref(),
            Some("gemini-4-carbon")
        );
        assert_eq!(
            host::extract_config_current_value(&payload, "thought_level").as_deref(),
            Some("high")
        );
        assert_eq!(
            host::extract_config_current_value(&payload, "missing"),
            None
        );
    }

    #[test]
    fn format_transcript_preserves_latest_user_prompt_and_assistant_reply_under_cap() {
        let huge_tool_output = "x".repeat(40_000);
        let mut messages = vec![json!({ "role": "user", "content": "Analyze Teams architecture" })];
        for i in 0..10 {
            messages.push(json!({
                "role": "tool",
                "name": format!("read_{i}"),
                "content": huge_tool_output,
            }));
        }
        messages.push(json!({
            "role": "assistant",
            "content": "Here are the 5 bugs I found in Teams."
        }));
        messages.push(json!({
            "role": "user",
            "content": "Corrija todos os erros detectados por favor."
        }));

        let transcript = host::format_transcript(&messages);
        assert!(
            transcript.len() <= 105 * 1024,
            "transcript ({} bytes) must stay well below agy acp's 191 KiB USER_INPUT cutoff",
            transcript.len()
        );
        assert!(
            transcript.contains("Here are the 5 bugs I found in Teams."),
            "must preserve the previous assistant reply"
        );
        assert!(
            transcript.ends_with("Corrija todos os erros detectados por favor."),
            "must preserve the latest user prompt at the very end"
        );
    }

    #[test]
    fn tool_coalesce_deadline_waits_for_announced_batch_and_snaps_when_complete() {
        let t0 = tokio::time::Instant::now();
        // Single announced & received call snaps quickly (1ms).
        let d_single = host::next_tool_debounce_deadline(t0, t0, 1, 1);
        assert_eq!(
            d_single.saturating_duration_since(t0),
            std::time::Duration::from_millis(1)
        );

        // 6 announced calls, only 1 arrived so far -> extends window (3ms).
        let d_pending = host::next_tool_debounce_deadline(t0, t0, 1, 6);
        assert_eq!(
            d_pending.saturating_duration_since(t0),
            std::time::Duration::from_millis(3)
        );

        // Once all 6 arrive, snaps immediately back to 1ms.
        let t1 = t0 + std::time::Duration::from_millis(2);
        let d_done = host::next_tool_debounce_deadline(t1, t0, 6, 6);
        assert_eq!(
            d_done.saturating_duration_since(t1),
            std::time::Duration::from_millis(1)
        );

        // Hard cap (15ms) is never exceeded even if some announced calls never arrive.
        let t_late = t0 + std::time::Duration::from_millis(14);
        let d_cap = host::next_tool_debounce_deadline(t_late, t0, 2, 6);
        assert_eq!(
            d_cap.saturating_duration_since(t0),
            std::time::Duration::from_millis(15)
        );
    }

    #[test]
    fn compaction_model_override_updates_pending_acp_payload() {
        let cred = AgyCredential {
            access: "ya29.test".into(),
            refresh: "1//ref".into(),
            expires_ms: u64::MAX / 2,
            email: None,
            account_id: None,
        };
        let cfg = ProviderConfig::openai(ANTIGRAVITY_DEFAULT_BASE_URL, "claude-opus-5-5", "");
        let adapter = AntigravityCliAdapter::new(cfg, cred, PathBuf::from("."));
        let prepared = adapter
            .prepare_compaction_request_checked(&[ProviderMessage::user("summarize")])
            .unwrap();
        let overridden = adapter.with_model_override(prepared, "gemini-4-neon");
        let id = overridden.connect_request_id.expect("acp request id");
        let payload = adapter
            .pending
            .lock()
            .unwrap()
            .remove(&id)
            .expect("pending payload");
        assert_eq!(payload.model, "gemini-4-neon");
        assert_eq!(payload.effort.as_deref(), Some("low"));
        assert!(payload.ephemeral);
    }

    #[test]
    fn extract_announced_tool_call_id_parses_acp_tool_call_updates() {
        assert_eq!(
            host::extract_announced_tool_call_id(&json!({ "toolCallId": "tc-1" })).as_deref(),
            Some("tc-1")
        );
        assert_eq!(
            host::extract_announced_tool_call_id(&json!({ "id": "tc-2" })).as_deref(),
            Some("tc-2")
        );
        assert_eq!(host::extract_announced_tool_call_id(&json!({})), None);
    }

    #[test]
    fn prepare_messages_request_reuses_memoized_tools_without_recloning() {
        let cred = AgyCredential {
            access: "ya29.test".into(),
            refresh: "1//ref".into(),
            expires_ms: u64::MAX / 2,
            email: None,
            account_id: None,
        };
        let cfg =
            ProviderConfig::openai(ANTIGRAVITY_DEFAULT_BASE_URL, ANTIGRAVITY_DEFAULT_MODEL, "");
        let adapter = AntigravityCliAdapter::new(cfg, cred.clone(), PathBuf::from("."));
        let tools = vec![json!({
            "name": "read",
            "description": "Read a file",
            "input_schema": { "type": "object", "properties": { "path": { "type": "string" } } }
        })];
        let first = adapter.cached_tools(&tools);
        let second = adapter.cached_tools(&tools);
        assert!(
            Arc::ptr_eq(&first, &second),
            "unchanged tools must share Arc"
        );
        let changed = vec![json!({
            "name": "write",
            "description": "Write a file",
            "input_schema": { "type": "object" }
        })];
        let third = adapter.cached_tools(&changed);
        assert!(!Arc::ptr_eq(&first, &third));
        let req = adapter
            .prepare_messages_request_with_tools_checked(&[ProviderMessage::user("hi")], &tools)
            .unwrap();
        assert!(!req.body().is_empty());

        let tool_turn = [
            ProviderMessage::user("hi"),
            ProviderMessage::assistant("calling", Vec::new()),
            ProviderMessage::tool("read", "tc-1", "ok"),
        ];
        let mut cfg_effort =
            ProviderConfig::openai(ANTIGRAVITY_DEFAULT_BASE_URL, ANTIGRAVITY_DEFAULT_MODEL, "")
                .with_reasoning_effort("high");
        cfg_effort.system_prompt_override = Some("sys".into());
        let adapter_effort = AntigravityCliAdapter::new(cfg_effort, cred, PathBuf::from("."));
        let tool_req = adapter_effort
            .prepare_messages_request_with_tools_checked(&tool_turn, &tools)
            .unwrap();
        assert!(tool_req.components().system_bytes > 0);
        assert!(tool_req.components().tool_result_bytes > 0);
        assert_eq!(tool_req.input_item_hashes().len(), 3);
    }

    #[test]
    fn antigravity_adapter_preserves_images_in_acp_and_tool_results() {
        let cred = AgyCredential {
            access: "ya29.test".into(),
            refresh: "1//ref".into(),
            expires_ms: u64::MAX / 2,
            email: None,
            account_id: None,
        };
        let cfg =
            ProviderConfig::openai(ANTIGRAVITY_DEFAULT_BASE_URL, ANTIGRAVITY_DEFAULT_MODEL, "");
        let adapter = AntigravityCliAdapter::new(cfg, cred, PathBuf::from("."));
        assert!(adapter.accepts_tool_result_images());

        let msgs = [
            ProviderMessage::user("").with_content_blocks(vec![
                super::super::ProviderContentBlock::image("image/png", "AQID"),
            ]),
            ProviderMessage::assistant("ok", Vec::new()),
            ProviderMessage::tool("read", "tc-1", "[image shot.png]").with_content_blocks(vec![
                super::super::ProviderContentBlock::image("image/png", "BAUG"),
            ]),
        ];
        let serialized = serialize_acp_messages(&msgs);
        assert_eq!(
            host::extract_message_images(&serialized[0]),
            vec![("image/png".into(), "AQID".into())]
        );
        assert_eq!(
            host::extract_message_images(&serialized[2]),
            vec![("image/png".into(), "BAUG".into())]
        );
        let transcript = host::format_transcript(&serialized[..1]);
        assert!(transcript.contains("[image attached]"), "{transcript}");
        let blocks = host::build_prompt_blocks_with_images(
            None,
            &transcript,
            &host::extract_message_images(&serialized[0]),
        );
        assert_eq!(
            blocks.last().unwrap(),
            &json!({ "type": "image", "data": "AQID", "mimeType": "image/png" })
        );
    }

    #[test]
    fn adaptive_reasoning_lowers_antigravity_effort_and_ephemeral_flag_propagates() {
        let cred = AgyCredential {
            access: "ya29.test".into(),
            refresh: "1//ref".into(),
            expires_ms: u64::MAX / 2,
            email: None,
            account_id: None,
        };
        let cfg_high =
            ProviderConfig::openai(ANTIGRAVITY_DEFAULT_BASE_URL, ANTIGRAVITY_DEFAULT_MODEL, "")
        .with_reasoning_effort("high");
        let adapter_high = AntigravityCliAdapter::new(cfg_high, cred.clone(), PathBuf::from("."));
        assert_eq!(adapter_high.compaction_low_effort(), Some("low"));

        let req = adapter_high
            .prepare_messages_request_with_tools_checked(&[ProviderMessage::user("hi")], &[])
            .unwrap();
        let req_id = req.connect_request_id.unwrap();
        let lowered = adapter_high.with_adaptive_reasoning_effort(req, "low");
        assert_eq!(lowered.reasoning_effort.as_deref(), Some("low"));
        let payload = adapter_high
            .pending
            .lock()
            .unwrap()
            .remove(&req_id)
            .unwrap();
        assert_eq!(payload.effort.as_deref(), Some("low"));
        assert!(!payload.ephemeral);

        // Compaction always uses low effort and ephemeral session.
        let compact_req = adapter_high
            .prepare_compaction_request_checked(&[ProviderMessage::user("old")])
            .unwrap();
        let compact_id = compact_req.connect_request_id.unwrap();
        let compact_payload = adapter_high
            .pending
            .lock()
            .unwrap()
            .remove(&compact_id)
            .unwrap();
        assert_eq!(compact_payload.effort.as_deref(), Some("low"));
        assert!(compact_payload.ephemeral);

        // Adaptive reasoning never raises low -> high.
        let cfg_low =
            ProviderConfig::openai(ANTIGRAVITY_DEFAULT_BASE_URL, ANTIGRAVITY_DEFAULT_MODEL, "")
        .with_reasoning_effort("low");
        let adapter_low =
            AntigravityCliAdapter::new(cfg_low, cred, PathBuf::from(".")).with_ephemeral(true);
        let req_low = adapter_low
            .prepare_messages_request_with_tools_checked(&[ProviderMessage::user("hi")], &[])
            .unwrap();
        let low_id = req_low.connect_request_id.unwrap();
        let kept = adapter_low.with_adaptive_reasoning_effort(req_low, "high");
        assert_eq!(kept.reasoning_effort.as_deref(), Some("low"));
        let low_payload = adapter_low.pending.lock().unwrap().remove(&low_id).unwrap();
        assert_eq!(low_payload.effort.as_deref(), Some("low"));
        assert!(low_payload.ephemeral);
    }

    #[test]
    fn wire_prefix_cache_reuses_history_and_matches_cold_prepare() {
        let adapter = test_adapter();
        let cold = test_adapter();
        let m1 = ProviderMessage::user("first turn");
        let m2 = ProviderMessage::assistant("ok", vec![]);
        let m3 = ProviderMessage::tool("read", "tc-1", "result");
        let m4 = ProviderMessage::user("follow-up");

        let _ = adapter
            .prepare_messages_request_with_tools_checked(&[m1.clone(), m2.clone()], &[])
            .unwrap();
        let warm_req = adapter
            .prepare_messages_request_with_tools_checked(
                &[m1.clone(), m2.clone(), m3.clone(), m4.clone()],
                &[],
            )
            .unwrap();
        let cold_req = cold
            .prepare_messages_request_with_tools_checked(&[m1, m2, m3, m4], &[])
            .unwrap();
        assert_eq!(warm_req.components(), cold_req.components());
        assert_eq!(warm_req.input_item_hashes(), cold_req.input_item_hashes());
        let warm_id = warm_req.connect_request_id.unwrap();
        let cold_id = cold_req.connect_request_id.unwrap();
        let warm_payload = adapter.pending.lock().unwrap().remove(&warm_id).unwrap();
        let cold_payload = cold.pending.lock().unwrap().remove(&cold_id).unwrap();
        assert_eq!(warm_payload.messages, cold_payload.messages);
    }

    #[tokio::test]
    async fn stream_acp_retains_pending_payload_for_retryable_error() {
        let _dir_guard = std::env::temp_dir().join("slim-agy-retry-preserve-test");
        let adapter = AntigravityCliAdapter::new(
            ProviderConfig::openai(ANTIGRAVITY_DEFAULT_BASE_URL, ANTIGRAVITY_DEFAULT_MODEL, ""),
            AgyCredential {
                access: "ya29.test".into(),
                refresh: "1//ref".into(),
                expires_ms: u64::MAX / 2,
                email: None,
                account_id: None,
            },
            std::env::temp_dir(),
        );
        let req = adapter
            .prepare_messages_request_with_tools_checked(&[ProviderMessage::user("hi")], &[])
            .unwrap();
        let id = req.connect_request_id.expect("request id");
        // Point to an impossible binary path so pre-output spawn fails with a retryable Transport error.
        let prev = std::env::var_os("SLIM_AGY_BINARY");
        unsafe {
            std::env::set_var("SLIM_AGY_BINARY", "/nonexistent-slim-agy-binary-for-test");
        }
        let client = Client::new();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let first_err = adapter.stream_acp(&client, req, tx).await.unwrap_err();
        assert!(
            first_err.is_retryable(),
            "expected retryable transport error, got: {first_err:?}"
        );
        assert!(
            adapter.pending.lock().unwrap().contains_key(&id),
            "pending payload must stay cached across retryable errors"
        );
        let req2 = adapter
            .prepare_messages_request_with_tools_checked(&[ProviderMessage::user("hi")], &[])
            .unwrap()
            .with_connect_request_id(id);
        let (tx2, _rx2) = tokio::sync::mpsc::unbounded_channel();
        let second_err = adapter.stream_acp(&client, req2, tx2).await.unwrap_err();
        assert!(
            !format!("{second_err:?}").contains("invalid JSON"),
            "retry must not fail with invalid JSON: {second_err:?}"
        );
        match prev {
            Some(v) => unsafe { std::env::set_var("SLIM_AGY_BINARY", v) },
            None => unsafe { std::env::remove_var("SLIM_AGY_BINARY") },
        }
    }
}
