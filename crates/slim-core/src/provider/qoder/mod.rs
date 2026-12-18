//! Qoder CLI (`qodercli --acp`) provider adapter: keeps 100% of Slim's harness
//! (tools, Code Mode, permissions, compaction, subagents) while delegating
//! authenticated inference to Qoder CLI over ACP with a loopback HTTP MCP bridge.

pub mod binary;
pub mod host;
pub mod mcp_http;

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub use binary::{
    cached_qoder_cli_status, invalidate_qoder_cli_status_cache, probe_qoder_cli_status_cached,
    probe_qoder_cli_status_sync, resolve_qoder_cli_binary, run_qoder_cli_login, QoderCliStatus,
    QODER_LOCAL_CLI_SENTINEL,
};
pub use host::{
    prewarm_qoder_host, prewarm_qoder_host_with_tools, probe_qoder_models, shutdown_qoder_cli_pool,
};

use crate::provider::antigravity::host::tools_fingerprint;
use crate::provider::antigravity::mcp_bridge::McpToolDefinition;
use crate::provider::antigravity::{
    acp_effort_rank, acp_message_fingerprint, add_acp_component_bytes, build_cached_acp_message,
    parse_antigravity_tool_definitions, serialize_acp_messages, tools_value_fingerprint,
    CachedAcpMessage, PendingAcpPayload,
};

use super::{
    HttpRequest, PreparedProviderRequest, ProviderAdapter, ProviderCapabilities, ProviderConfig,
    ProviderError, ProviderEvent, ProviderKind, ProviderMessage, StreamWire,
};

pub const QODER_DEFAULT_BASE_URL: &str = "acp://qoder-cli";
pub const QODER_DEFAULT_MODEL: &str = "auto";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct QoderModel {
    pub id: &'static str,
    pub display_name: &'static str,
    pub context_window: u64,
    pub max_output_tokens: u32,
    pub reasoning_levels: &'static [&'static str],
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct QoderCatalogEntry {
    pub id: String,
    pub display_name: String,
    pub context_window: u64,
    pub max_output_tokens: u32,
    pub reasoning_levels: Vec<String>,
}

const DEFAULT_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

const QODER_MODELS: &[QoderModel] = &[
    QoderModel {
        id: "auto",
        display_name: "Auto (default)",
        context_window: 200_000,
        max_output_tokens: 64_000,
        reasoning_levels: &[],
    },
    QoderModel {
        id: "ultimate",
        display_name: "Ultimate",
        context_window: 200_000,
        max_output_tokens: 64_000,
        reasoning_levels: DEFAULT_EFFORTS,
    },
    QoderModel {
        id: "fast",
        display_name: "Fast",
        context_window: 200_000,
        max_output_tokens: 64_000,
        reasoning_levels: &[],
    },
    QoderModel {
        id: "efficient",
        display_name: "Efficient",
        context_window: 200_000,
        max_output_tokens: 64_000,
        reasoning_levels: &[],
    },
    QoderModel {
        id: "smodel",
        display_name: "Sonus",
        context_window: 200_000,
        max_output_tokens: 64_000,
        reasoning_levels: DEFAULT_EFFORTS,
    },
    QoderModel {
        id: "cmodel",
        display_name: "Cantus",
        context_window: 200_000,
        max_output_tokens: 64_000,
        reasoning_levels: DEFAULT_EFFORTS,
    },
    QoderModel {
        id: "qmodel_latest",
        display_name: "Qwen4-Max",
        context_window: 256_000,
        max_output_tokens: 64_000,
        reasoning_levels: DEFAULT_EFFORTS,
    },
    QoderModel {
        id: "qmodel_38max",
        display_name: "Qwen3.8-Max",
        context_window: 256_000,
        max_output_tokens: 64_000,
        reasoning_levels: DEFAULT_EFFORTS,
    },
    QoderModel {
        id: "qfmodel",
        display_name: "Qwen3.8-Flash",
        context_window: 256_000,
        max_output_tokens: 64_000,
        reasoning_levels: DEFAULT_EFFORTS,
    },
    QoderModel {
        id: "mmodel_latest",
        display_name: "MiniMax-M4",
        context_window: 200_000,
        max_output_tokens: 64_000,
        reasoning_levels: DEFAULT_EFFORTS,
    },
    QoderModel {
        id: "jmodel",
        display_name: "Step-5",
        context_window: 200_000,
        max_output_tokens: 64_000,
        reasoning_levels: DEFAULT_EFFORTS,
    },
    QoderModel {
        id: "kmodel_latest",
        display_name: "Kimi-K3.1-Pro",
        context_window: 256_000,
        max_output_tokens: 64_000,
        reasoning_levels: DEFAULT_EFFORTS,
    },
    QoderModel {
        id: "kmodel",
        display_name: "Kimi-K2.8-Preview",
        context_window: 256_000,
        max_output_tokens: 64_000,
        reasoning_levels: DEFAULT_EFFORTS,
    },
    QoderModel {
        id: "gmodel_latest",
        display_name: "GLM-5.4",
        context_window: 200_000,
        max_output_tokens: 64_000,
        reasoning_levels: DEFAULT_EFFORTS,
    },
    QoderModel {
        id: "gmodel",
        display_name: "GLM-5.3",
        context_window: 200_000,
        max_output_tokens: 64_000,
        reasoning_levels: DEFAULT_EFFORTS,
    },
    QoderModel {
        id: "gfmodel",
        display_name: "GLM-5.3-Flash",
        context_window: 200_000,
        max_output_tokens: 64_000,
        reasoning_levels: DEFAULT_EFFORTS,
    },
    QoderModel {
        id: "dmodel",
        display_name: "DeepSeek-V4-Pro",
        context_window: 256_000,
        max_output_tokens: 64_000,
        reasoning_levels: DEFAULT_EFFORTS,
    },
    QoderModel {
        id: "dfmodel",
        display_name: "DeepSeek-Flash",
        context_window: 256_000,
        max_output_tokens: 64_000,
        reasoning_levels: DEFAULT_EFFORTS,
    },
    QoderModel {
        id: "mmodel",
        display_name: "MiniMax-M3.1-Flash",
        context_window: 200_000,
        max_output_tokens: 64_000,
        reasoning_levels: DEFAULT_EFFORTS,
    },
    QoderModel {
        id: "xmodel",
        display_name: "MiMo-V2.6-Pro",
        context_window: 200_000,
        max_output_tokens: 64_000,
        reasoning_levels: DEFAULT_EFFORTS,
    },
];

pub fn qoder_models() -> &'static [QoderModel] {
    QODER_MODELS
}

pub fn qoder_model(id: &str) -> Option<&'static QoderModel> {
    QODER_MODELS.iter().find(|m| m.id == id)
}

pub fn is_qoder_model_id(id: &str) -> bool {
    let trimmed = id.trim();
    !trimmed.is_empty()
        && !trimmed.contains(char::is_whitespace)
        && !trimmed.to_ascii_lowercase().starts_with("fusion-")
}

static NEXT_SESSION_SEQ: AtomicU64 = AtomicU64::new(1);
static NEXT_REQUEST_ID: AtomicU64 = AtomicU64::new(1);
const MAX_PENDING_REQUESTS: usize = 8;

struct SessionLease {
    account_key: String,
    session_key: String,
    owned: bool,
}

impl Drop for SessionLease {
    fn drop(&mut self) {
        if self.owned {
            host::release_conversation(&self.account_key, &self.session_key);
        }
    }
}

pub struct QoderCliAdapter {
    config: ProviderConfig,
    pat_token: Option<String>,
    session: SessionLease,
    default_ephemeral: bool,
    pending: Mutex<HashMap<u64, PendingAcpPayload>>,
    tools_cache: Mutex<Option<(u64, String, Arc<Vec<McpToolDefinition>>)>>,
    wire_prefix_cache: Mutex<Vec<Arc<CachedAcpMessage>>>,
}

impl QoderCliAdapter {
    pub fn new(config: ProviderConfig, pat_token: Option<String>) -> Self {
        let pat_token = pat_token
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty() && t != QODER_LOCAL_CLI_SENTINEL);
        let seq = NEXT_SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
        let session = SessionLease {
            account_key: host::account_key_for_pat(pat_token.as_deref()),
            session_key: format!("slim-qoder-{}-{seq}", std::process::id()),
            owned: true,
        };
        Self {
            config,
            pat_token,
            session,
            default_ephemeral: false,
            pending: Mutex::new(HashMap::new()),
            tools_cache: Mutex::new(None),
            wire_prefix_cache: Mutex::new(Vec::new()),
        }
    }

    pub fn with_ephemeral(mut self, ephemeral: bool) -> Self {
        self.default_ephemeral = ephemeral;
        self
    }

    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        let id = session_id.into();
        if !id.trim().is_empty() {
            self.session.session_key = id;
            self.session.owned = false;
        }
        self
    }

    pub fn with_response_cache_scope_id(mut self, scope_id: u64) -> Self {
        self.config = self.config.with_response_cache_scope_id(scope_id);
        self
    }

    fn system_prompt(&self) -> &str {
        self.config
            .system_prompt_override
            .as_deref()
            .unwrap_or(super::NATIVE_SYSTEM_PROMPT)
    }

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
            QODER_DEFAULT_BASE_URL.into(),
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

    fn cached_tools_with_key(&self, tools: &[Value]) -> (String, Arc<Vec<McpToolDefinition>>) {
        type GlobalToolsEntry = (usize, String, Arc<Vec<McpToolDefinition>>);
        static GLOBAL_TOOLS_CACHE: OnceLock<Mutex<HashMap<u64, GlobalToolsEntry>>> =
            OnceLock::new();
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
        let key = tools_fingerprint(&parsed);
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
}

impl ProviderAdapter for QoderCliAdapter {
    fn kind(&self) -> ProviderKind {
        ProviderKind::QoderCli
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
        false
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
                    .unwrap_or(2);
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

    fn fork_conversation(&self) -> Option<Self> {
        Some(Self::new(self.config.clone(), self.pat_token.clone()))
    }

    fn fast_compaction_model(&self) -> Option<(&'static str, u64)> {
        let lower = self.config.model.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "fast" | "efficient" | "qfmodel" | "gfmodel" | "dfmodel" | "mmodel"
        ) || lower.contains("flash")
        {
            return None;
        }
        Some(("fast", 200_000))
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
            url: QODER_DEFAULT_BASE_URL.into(),
            headers: Vec::new(),
            body: body.to_string(),
        }
    }

    fn stream_acp<'a>(
        &'a self,
        _client: &'a Client,
        request: PreparedProviderRequest,
        events_tx: tokio::sync::mpsc::UnboundedSender<ProviderEvent>,
    ) -> Pin<Box<dyn Future<Output = Result<bool, ProviderError>> + Send + 'a>> {
        Box::pin(async move {
            let pending = request
                .connect_request_id
                .and_then(|id| self.pending.lock().ok()?.get(&id).cloned());
            let payload = match pending {
                Some(payload) => payload,
                None => parse_qoder_acp_body(&request.body, &self.config.model)?,
            };
            let step = host::QoderStepInput {
                model: payload.model,
                effort: payload.effort,
                system_prompt: payload.system_prompt,
                messages: payload.messages,
                precomputed_message_ids: payload.message_ids,
                tools: payload.tools,
                tools_key: payload.tools_key,
                pat_token: self.pat_token.clone(),
                session_key: self.session.session_key.clone(),
                ephemeral: payload.ephemeral,
            };
            let result = host::run_qoder_acp_step(step, events_tx).await;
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

fn unique_wire_body(request_id: u64) -> Vec<u8> {
    static RUN_STARTED_NANOS: OnceLock<u128> = OnceLock::new();
    let run = RUN_STARTED_NANOS.get_or_init(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos())
    });
    format!("qoder-{}-{run}-{request_id}", std::process::id()).into_bytes()
}

fn parse_qoder_acp_body(
    body: &[u8],
    default_model: &str,
) -> Result<PendingAcpPayload, ProviderError> {
    let body: Value = serde_json::from_slice(body)
        .map_err(|_| ProviderError::invalid("Qoder ACP request body is invalid JSON"))?;
    let text = |field: &str| body.get(field).and_then(Value::as_str);
    let list = |field: &str| body.get(field).and_then(Value::as_array);
    let parsed_tools =
        list("tools").map_or_else(Vec::new, |tools| parse_antigravity_tool_definitions(tools));
    let tools_key = tools_fingerprint(&parsed_tools);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::HttpProviderClient;
    use std::path::PathBuf;
    use std::time::Duration;

    fn write_mock_qodercli(dir: &std::path::Path, script_body: &str) -> PathBuf {
        let script = dir.join("qodercli-mock.py");
        std::fs::write(&script, script_body).expect("write mock qodercli");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&script).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&script, perms).unwrap();
        }
        script
    }

    struct EnvGuard {
        key: &'static str,
        prev: Option<std::ffi::OsString>,
    }

    impl EnvGuard {
        fn set(key: &'static str, val: &std::ffi::OsStr) -> Self {
            let prev = std::env::var_os(key);
            unsafe { std::env::set_var(key, val) };
            Self { key, prev }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.prev {
                Some(v) => unsafe { std::env::set_var(self.key, v) },
                None => unsafe { std::env::remove_var(self.key) },
            }
        }
    }

    static MOCK_CLI_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

    #[tokio::test]
    async fn qoder_acp_turn_mcp_bridge_permission_and_quota_usage_roundtrip() {
        let _guard = MOCK_CLI_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;

        let dir = std::env::temp_dir().join(format!(
            "slim-qoder-acp-test-{}-{}",
            std::process::id(),
            NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mock_py = r#"#!/usr/bin/env python3
import json, sys, urllib.request

args = sys.argv[1:]
if args[:1] == ["status"]:
    print("initializing cli...")
    print(json.dumps({"logged_in": True, "version": "1.1.111", "username": "qoder-dev"}))
    sys.exit(0)

mcp_url = None
mcp_auth = None
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method", "")
    params = msg.get("params") or {}
    if method == "initialize":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"protocolVersion":1,"agentCapabilities":{"mcpCapabilities":{"http":True}}}}) + "\n")
        sys.stdout.flush()
    elif method == "session/new":
        mcps = params.get("mcpServers") or []
        if mcps:
            mcp_url = mcps[0]["url"]
            for h in mcps[0].get("headers") or []:
                if h.get("name", "").lower() == "authorization":
                    mcp_auth = h.get("value")
        sys.stdout.write(json.dumps({
            "jsonrpc":"2.0","id":mid,
            "result":{
                "sessionId":"q-sess-1",
                "models":{
                    "currentModelId":"auto",
                    "availableModels":[
                        {"modelId":"auto","name":"Auto","description":"Vision"},
                        {"modelId":"ultimate","name":"Ultimate","description":"Reasoning · Vision"}
                    ]
                },
                "configOptions":[
                    {"id":"mode","currentValue":"default","options":[{"value":"default"},{"value":"yolo"}]}
                ]
            }
        }) + "\n")
        sys.stdout.flush()
    elif method == "session/set_config_option":
        if params.get("configId") == "model" and params.get("value") == "ultimate":
            opts = [
                {"id":"mode","currentValue":"yolo","options":[{"value":"default"},{"value":"yolo"}]},
                {"id":"reasoning_effort","currentValue":"medium","options":[{"value":"low"},{"value":"medium"},{"value":"high"},{"value":"xhigh"},{"value":"max"}]}
            ]
        else:
            opts = [{"id":"mode","currentValue":"yolo","options":[{"value":"default"},{"value":"yolo"}]}]
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"configOptions":opts}}) + "\n")
        sys.stdout.flush()
    elif method == "session/prompt":
        if mcp_url:
            # 1) Verify non-standard server/discover returns {}
            req = urllib.request.Request(mcp_url, data=json.dumps({"jsonrpc":"2.0","id":1,"method":"server/discover"}).encode(), headers={"Authorization":mcp_auth,"Content-Type":"application/json"})
            with urllib.request.urlopen(req, timeout=5) as r:
                disc = json.loads(r.read().decode())
            assert disc["result"] == {}, disc

            # 2) Ask permission for built-in tool -> must cancel
            sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":901,"method":"session/request_permission","params":{"toolCall":{"title":"bash","rawInput":{"toolName":"bash"}},"options":[{"optionId":"allow_once","kind":"allow_once"}]}}) + "\n")
            sys.stdout.flush()
            perm1 = json.loads(sys.stdin.readline())
            assert perm1["result"]["outcome"]["outcome"] == "cancelled", perm1

            # 3) Ask permission for mcp__slim__read -> must allow_once
            sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":902,"method":"session/request_permission","params":{"toolCall":{"title":"mcp__slim__read","rawInput":{"toolName":"mcp__slim__read"}},"options":[{"optionId":"opt-allow","kind":"allow_once"}]}}) + "\n")
            sys.stdout.flush()
            perm2 = json.loads(sys.stdin.readline())
            assert perm2["result"]["outcome"]["optionId"] == "opt-allow", perm2

            # 4) Call mcp__slim__read over Streamable-HTTP MCP
            req = urllib.request.Request(mcp_url, data=json.dumps({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"mcp__slim__read","arguments":{"path":"Cargo.toml"}}}).encode(), headers={"Authorization":mcp_auth,"Content-Type":"application/json"})
            with urllib.request.urlopen(req, timeout=10) as r:
                tool_res = json.loads(r.read().decode())
            text_out = tool_res["result"]["content"][0]["text"]
            sys.stdout.write(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"q-sess-1","update":{"sessionUpdate":"agent_thought_chunk","content":{"text":"thinking "}}}}) + "\n")
            sys.stdout.write(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"q-sess-1","update":{"sessionUpdate":"agent_message_chunk","content":{"text":"tool gave: " + text_out}}}}) + "\n")
            sys.stdout.flush()
        sys.stdout.write(json.dumps({
            "jsonrpc":"2.0","id":mid,
            "result":{
                "stopReason":"end_turn",
                "_meta":{"quota":{"token_count":{"input_tokens":12,"output_tokens":5,"cache_read_input_tokens":100,"cache_creation_input_tokens":8}}}
            }
        }) + "\n")
        sys.stdout.flush()
"#;
        let script = write_mock_qodercli(&dir, mock_py);
        let _env = EnvGuard::set("SLIM_QODER_CLI_PATH", script.as_os_str());
        invalidate_qoder_cli_status_cache();

        let status = probe_qoder_cli_status_sync().expect("probe status");
        assert!(status.logged_in);
        assert_eq!(status.username, "qoder-dev");

        let catalog = probe_qoder_models(None).await.expect("probe models");
        assert_eq!(catalog.len(), 2);
        assert!(catalog[0].reasoning_levels.is_empty());
        assert_eq!(
            catalog[1].reasoning_levels,
            vec!["low", "medium", "high", "xhigh", "max"]
        );

        let cfg = ProviderConfig::openai(QODER_DEFAULT_BASE_URL, "ultimate", "")
            .with_reasoning_effort("high");
        let adapter = QoderCliAdapter::new(cfg, None);
        let client = HttpProviderClient::new(adapter, Duration::from_secs(10)).expect("client");

        let tools = vec![json!({
            "name": "read",
            "description": "Read a file",
            "input_schema": { "type": "object", "properties": { "path": { "type": "string" } } }
        })];
        let msgs = vec![ProviderMessage::user("Read Cargo.toml")];
        let prep1 = client
            .adapter()
            .prepare_messages_request_with_tools_checked(&msgs, &tools)
            .expect("prep1");
        let (tx1, mut rx1) = tokio::sync::mpsc::unbounded_channel();
        let fut1 = client.adapter().stream_acp(&client.client, prep1, tx1);
        tokio::pin!(fut1);

        let mut call_id = String::new();
        loop {
            tokio::select! {
                res = &mut fut1 => {
                    assert!(res.expect("step1"));
                    break;
                }
                ev = rx1.recv() => {
                    if let Some(ProviderEvent::ToolCallDelta { id, name, arguments, .. }) = ev {
                        assert_eq!(name.as_deref(), Some("read"));
                        assert!(arguments.contains("Cargo.toml"));
                        call_id = id.unwrap();
                    }
                }
            }
        }
        assert!(!call_id.is_empty());

        let mut msgs2 = msgs;
        msgs2.push(ProviderMessage::assistant(
            "",
            vec![crate::provider::ProviderToolCall {
                id: call_id.clone(),
                name: "read".into(),
                arguments: r#"{"path":"Cargo.toml"}"#.into(),
            }],
        ));
        msgs2.push(ProviderMessage::tool("read", call_id, "slim-pkg"));
        let prep2 = client
            .adapter()
            .prepare_messages_request_with_tools_checked(&msgs2, &tools)
            .expect("prep2");
        let (tx2, mut rx2) = tokio::sync::mpsc::unbounded_channel();
        assert!(client
            .adapter()
            .stream_acp(&client.client, prep2, tx2)
            .await
            .expect("step2"));

        let mut text = String::new();
        let mut usage = None;
        while let Ok(ev) = rx2.try_recv() {
            match ev {
                ProviderEvent::TextDelta(t) => text.push_str(&t),
                ProviderEvent::Usage {
                    input_tokens,
                    output_tokens,
                } => usage = Some((input_tokens, output_tokens)),
                _ => {}
            }
        }
        assert_eq!(text, "tool gave: slim-pkg");
        // `_meta.quota.token_count` adds cache tokens (100 + 8) onto uncached (12) = 120.
        assert_eq!(usage, Some((120, 5)));

        shutdown_qoder_cli_pool();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn qoder_shared_server_reuses_one_process_across_probe_prewarm_and_multiple_sessions() {
        let _guard = MOCK_CLI_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;

        let dir = std::env::temp_dir().join(format!(
            "slim-qoder-shared-test-{}-{}",
            std::process::id(),
            NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let spawn_log = dir.join("spawns.log");
        let rpc_log = dir.join("rpcs.log");

        let mock_py = r#"#!/usr/bin/env python3
import json, os, sys

with open(os.environ["QODER_MOCK_SPAWNS"], "a") as f:
    f.write(f"{os.getpid()}\n")

sess_seq = 0
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method", "")
    params = msg.get("params") or {}
    with open(os.environ["QODER_MOCK_RPCS"], "a") as f:
        f.write(json.dumps({"pid": os.getpid(), "method": method, "params": params}) + "\n")
    if method == "initialize":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"protocolVersion":1}}) + "\n")
        sys.stdout.flush()
    elif method == "session/new":
        sess_seq += 1
        sid = f"q-shared-{sess_seq}"
        sys.stdout.write(json.dumps({
            "jsonrpc":"2.0","id":mid,
            "result":{
                "sessionId":sid,
                "models":{
                    "currentModelId":"auto",
                    "availableModels":[
                        {"modelId":"auto","name":"Auto","description":"Balanced"},
                        {"modelId":"ultimate","name":"Ultimate","description":"Reasoning"}
                    ]
                },
                "configOptions":[
                    {"id":"mode","currentValue":"default","options":[{"value":"default"},{"value":"yolo"}]}
                ]
            }
        }) + "\n")
        sys.stdout.flush()
    elif method == "session/set_config_option":
        if params.get("configId") == "model" and params.get("value") == "ultimate":
            opts = [
                {"id":"mode","currentValue":"yolo","options":[{"value":"default"},{"value":"yolo"}]},
                {"id":"reasoning_effort","currentValue":"medium","options":[{"value":"low"},{"value":"medium"},{"value":"high"}]}
            ]
        else:
            opts = [{"id":"mode","currentValue":"yolo","options":[{"value":"default"},{"value":"yolo"}]}]
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"configOptions":opts}}) + "\n")
        sys.stdout.flush()
    elif method == "session/prompt":
        sid = params.get("sessionId")
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":sid,"update":{"sessionUpdate":"agent_message_chunk","content":{"text":f"ok:{sid}"}}}}) + "\n")
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"stopReason":"end_turn"}}) + "\n")
        sys.stdout.flush()
"#;
        let script = write_mock_qodercli(&dir, mock_py);
        let _env = EnvGuard::set("SLIM_QODER_CLI_PATH", script.as_os_str());
        let _spawns_env = EnvGuard::set("QODER_MOCK_SPAWNS", spawn_log.as_os_str());
        let _rpcs_env = EnvGuard::set("QODER_MOCK_RPCS", rpc_log.as_os_str());
        shutdown_qoder_cli_pool();

        // 1) Probe models warms the shared server with NATIVE_SYSTEM_PROMPT.
        let catalog = probe_qoder_models(None).await.expect("probe");
        assert_eq!(catalog.len(), 2);

        // 2) Prewarm opens session #2 for "sess-prewarm" with non-reasoning model "auto".
        prewarm_qoder_host_with_tools(
            None,
            Some("sess-prewarm".into()),
            Some("auto".into()),
            Some("high".into()),
            Vec::new(),
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            let rpcs = std::fs::read_to_string(&rpc_log).unwrap_or_default();
            if rpcs.matches(r#""method": "session/new""#).count() >= 2 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "prewarm timed out: {rpcs}"
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        // 3) Turn 1 on "sess-prewarm" claims the warm session with ZERO new spawn or session/new.
        let cfg1 = ProviderConfig::openai(QODER_DEFAULT_BASE_URL, "auto", "")
            .with_reasoning_effort("high");
        let a1 = QoderCliAdapter::new(cfg1, None).with_session_id("sess-prewarm");
        let c1 = HttpProviderClient::new(a1, Duration::from_secs(10)).unwrap();
        let p1 = c1
            .adapter()
            .prepare_messages_request_with_tools_checked(&[ProviderMessage::user("hi")], &[])
            .unwrap();
        let (tx1, mut rx1) = tokio::sync::mpsc::unbounded_channel();
        assert!(c1.adapter().stream_acp(&c1.client, p1, tx1).await.unwrap());
        let mut out1 = String::new();
        while let Ok(ev) = rx1.try_recv() {
            if let ProviderEvent::TextDelta(t) = ev {
                out1.push_str(&t);
            }
        }
        assert_eq!(out1, "ok:q-shared-2");

        // 4) Second session reuses the SAME shared server process.
        let cfg2 = ProviderConfig::openai(QODER_DEFAULT_BASE_URL, "auto", "");
        let a2 = QoderCliAdapter::new(cfg2, None).with_session_id("sess-second");
        let c2 = HttpProviderClient::new(a2, Duration::from_secs(10)).unwrap();
        let p2 = c2
            .adapter()
            .prepare_messages_request_with_tools_checked(&[ProviderMessage::user("hello")], &[])
            .unwrap();
        let (tx2, mut rx2) = tokio::sync::mpsc::unbounded_channel();
        assert!(c2.adapter().stream_acp(&c2.client, p2, tx2).await.unwrap());
        let mut out2 = String::new();
        while let Ok(ev) = rx2.try_recv() {
            if let ProviderEvent::TextDelta(t) = ev {
                out2.push_str(&t);
            }
        }
        assert_eq!(out2, "ok:q-shared-3");

        let spawns = std::fs::read_to_string(&spawn_log).unwrap();
        assert_eq!(
            spawns.lines().count(),
            1,
            "expected 1 shared spawn, got:\n{spawns}"
        );

        let rpcs = std::fs::read_to_string(&rpc_log).unwrap();
        assert!(
            !rpcs.contains(r#""configId": "reasoning_effort""#),
            "non-reasoning model 'auto' must not send reasoning_effort RPC: {rpcs}"
        );
        assert_eq!(
            rpcs.matches(r#""method": "session/new""#).count(),
            3,
            "Turn 1 on prewarmed session must not open an extra session/new: {rpcs}"
        );

        shutdown_qoder_cli_pool();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn qoder_multiplexes_concurrent_sessions_without_crosstalk() {
        let _guard = MOCK_CLI_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;

        let dir = std::env::temp_dir().join(format!(
            "slim-qoder-mux-test-{}-{}",
            std::process::id(),
            NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mock_py = r#"#!/usr/bin/env python3
import json, sys, threading, time

sess_seq = 0
lock = threading.Lock()
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method", "")
    params = msg.get("params") or {}
    def emit(obj):
        with lock:
            sys.stdout.write(json.dumps(obj) + "\n")
            sys.stdout.flush()
    if method == "initialize":
        emit({"jsonrpc":"2.0","id":mid,"result":{"protocolVersion":1}})
    elif method == "session/new":
        sess_seq += 1
        emit({"jsonrpc":"2.0","id":mid,"result":{"sessionId":f"mux-{sess_seq}","configOptions":[{"id":"mode","currentValue":"yolo","options":[{"value":"yolo"}]}]}})
    elif method == "session/set_config_option":
        emit({"jsonrpc":"2.0","id":mid,"result":{"configOptions":[{"id":"mode","currentValue":"yolo","options":[{"value":"yolo"}]}]}})
    elif method == "session/prompt":
        sid = params.get("sessionId")
        prompt_text = params.get("prompt", [{}])[0].get("text", "")
        tag = "alpha" if "alpha" in prompt_text else "beta"
        def reply(rid=mid, s=sid, t=tag):
            time.sleep(0.03 if t == "alpha" else 0.01)
            emit({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":s,"update":{"sessionUpdate":"agent_message_chunk","content":{"text":f"chunk1-{t}:"}}}})
            time.sleep(0.02)
            emit({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":s,"update":{"sessionUpdate":"agent_message_chunk","content":{"text":f"chunk2-{t}"}}}})
            emit({"jsonrpc":"2.0","id":rid,"result":{"stopReason":"end_turn"}})
        threading.Thread(target=reply, daemon=True).start()
"#;
        let script = write_mock_qodercli(&dir, mock_py);
        let _env = EnvGuard::set("SLIM_QODER_CLI_PATH", script.as_os_str());
        shutdown_qoder_cli_pool();

        let cfg_a = ProviderConfig::openai(QODER_DEFAULT_BASE_URL, "auto", "");
        let cfg_b = ProviderConfig::openai(QODER_DEFAULT_BASE_URL, "auto", "");
        let a = HttpProviderClient::new(
            QoderCliAdapter::new(cfg_a, None).with_session_id("mux-a"),
            Duration::from_secs(10),
        )
        .unwrap();
        let b = HttpProviderClient::new(
            QoderCliAdapter::new(cfg_b, None).with_session_id("mux-b"),
            Duration::from_secs(10),
        )
        .unwrap();
        let pa = a
            .adapter()
            .prepare_messages_request_with_tools_checked(&[ProviderMessage::user("alpha")], &[])
            .unwrap();
        let pb = b
            .adapter()
            .prepare_messages_request_with_tools_checked(&[ProviderMessage::user("beta")], &[])
            .unwrap();
        let (txa, mut rxa) = tokio::sync::mpsc::unbounded_channel();
        let (txb, mut rxb) = tokio::sync::mpsc::unbounded_channel();

        let (ra, rb) = tokio::join!(
            a.adapter().stream_acp(&a.client, pa, txa),
            b.adapter().stream_acp(&b.client, pb, txb)
        );
        assert!(ra.unwrap() && rb.unwrap());

        let mut text_a = String::new();
        while let Ok(ev) = rxa.try_recv() {
            if let ProviderEvent::TextDelta(t) = ev {
                text_a.push_str(&t);
            }
        }
        let mut text_b = String::new();
        while let Ok(ev) = rxb.try_recv() {
            if let ProviderEvent::TextDelta(t) = ev {
                text_b.push_str(&t);
            }
        }
        assert_eq!(text_a, "chunk1-alpha:chunk2-alpha");
        assert_eq!(text_b, "chunk1-beta:chunk2-beta");

        shutdown_qoder_cli_pool();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn qoder_shutdown_pool_from_non_tokio_thread_reaps_process() {
        let _guard = MOCK_CLI_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;

        let dir = std::env::temp_dir().join(format!(
            "slim-qoder-shutdown-test-{}-{}",
            std::process::id(),
            NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join("qoder.pid");

        let mock_py = r#"#!/usr/bin/env python3
import json, os, sys

with open(os.environ["QODER_MOCK_PID"], "w") as f:
    f.write(str(os.getpid()))

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method", "")
    if method == "initialize":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"protocolVersion":1}}) + "\n")
    elif method == "session/new":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"sessionId":"shut-1","configOptions":[{"id":"mode","currentValue":"yolo","options":[{"value":"yolo"}]}]}}) + "\n")
    elif method == "session/set_config_option":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"configOptions":[{"id":"mode","currentValue":"yolo","options":[{"value":"yolo"}]}]}}) + "\n")
    elif method == "session/prompt":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"shut-1","update":{"sessionUpdate":"agent_message_chunk","content":{"text":"alive"}}}}) + "\n")
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"stopReason":"end_turn"}}) + "\n")
    sys.stdout.flush()
"#;
        let script = write_mock_qodercli(&dir, mock_py);
        let _env = EnvGuard::set("SLIM_QODER_CLI_PATH", script.as_os_str());
        let _pid_env = EnvGuard::set("QODER_MOCK_PID", pid_file.as_os_str());
        shutdown_qoder_cli_pool();

        let cfg = ProviderConfig::openai(QODER_DEFAULT_BASE_URL, "auto", "");
        let client = HttpProviderClient::new(
            QoderCliAdapter::new(cfg, None).with_session_id("shut-test"),
            Duration::from_secs(10),
        )
        .unwrap();
        let prep = client
            .adapter()
            .prepare_messages_request_with_tools_checked(&[ProviderMessage::user("ping")], &[])
            .unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        assert!(client
            .adapter()
            .stream_acp(&client.client, prep, tx)
            .await
            .unwrap());

        let pid_str = std::fs::read_to_string(&pid_file).expect("pid written");
        let pid_str = pid_str.trim().to_owned();
        assert!(!pid_str.is_empty());

        // Simulate disconnect from the egui UI thread (outside any Tokio runtime context).
        std::thread::spawn(|| {
            shutdown_qoder_cli_pool();
        })
        .join()
        .unwrap();

        #[cfg(unix)]
        {
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            loop {
                let alive = std::process::Command::new("kill")
                    .args(["-0", &pid_str])
                    .output()
                    .is_ok_and(|o| o.status.success());
                if !alive {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "mock qodercli pid {pid_str} still alive after UI-thread pool shutdown"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
