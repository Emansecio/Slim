//! Single-type provider adapter wrapper used by `headless`, `fast_client`, and
//! `subagent_client`. Collapses 12-way monomorphizations of `slim-core` into
//! one enum and provides one shared `BoundProviderAdapter::build` factory.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;

use reqwest::Client;
use serde_json::Value;
use slim_core::provider::{
    AnthropicAdapter, AntigravityCliAdapter, ClinePassAdapter, CommandCodeAdapter,
    ConnectFrameParser, DevinAdapter, GeminiWeb2ApiAdapter, GoogleVertexAdapter, HttpRequest,
    OpenAiCodexAdapter,
    OpenAiCompatibleAdapter, OpenCodeGoAdapter, OpenCodeZenAdapter, OpenDesignAdapter,
    PreparedProviderRequest, ProviderAdapter, ProviderCapabilities, ProviderConfig, ProviderError,
    ProviderEvent, ProviderKind, ProviderMessage, QoderCliAdapter, StreamWire, ThinkingDisplay,
    XaiAdapter,
};
use slim_core::ReasoningClassification;

use crate::headless::{command_code_zero_data_retention, devin_entry};

pub(crate) struct AdapterBuildSpec {
    pub kind: ProviderKind,
    pub endpoint: String,
    pub model: String,
    pub api_key: String,
    pub account_id: Option<String>,
    pub oauth: bool,
    pub max_output_tokens: u32,
    pub effort: Option<String>,
    pub system_prompt: Option<String>,
    pub thinking_display: Option<ThinkingDisplay>,
    pub codex_fast: bool,
    pub anthropic_fast: bool,
    pub ephemeral: bool,
    pub cwd: Option<PathBuf>,
    pub provider_session_id: Option<String>,
}

pub(crate) enum BoundProviderAdapter {
    OpenAiCompatible(Box<OpenAiCompatibleAdapter>),
    OpenAiCodex(Box<OpenAiCodexAdapter>),
    Anthropic(Box<AnthropicAdapter>),
    OpenCodeGo(Box<OpenCodeGoAdapter>),
    OpenCodeZen(Box<OpenCodeZenAdapter>),
    ClinePass(Box<ClinePassAdapter>),
    CommandCode(Box<CommandCodeAdapter>),
    Xai(Box<XaiAdapter>),
    OpenDesign(Box<OpenDesignAdapter>),
    Devin(Box<DevinAdapter>),
    AntigravityCli(Box<AntigravityCliAdapter>),
    QoderCli(Box<QoderCliAdapter>),
    GoogleVertex(Box<GoogleVertexAdapter>),
    GeminiWeb2Api(Box<GeminiWeb2ApiAdapter>),
}

macro_rules! delegate_adapter {
    ($self:expr, |$adapter:ident| $body:expr) => {
        match $self {
            Self::OpenAiCompatible($adapter) => $body,
            Self::OpenAiCodex($adapter) => $body,
            Self::Anthropic($adapter) => $body,
            Self::OpenCodeGo($adapter) => $body,
            Self::OpenCodeZen($adapter) => $body,
            Self::ClinePass($adapter) => $body,
            Self::CommandCode($adapter) => $body,
            Self::Xai($adapter) => $body,
            Self::OpenDesign($adapter) => $body,
            Self::Devin($adapter) => $body,
            Self::AntigravityCli($adapter) => $body,
            Self::QoderCli($adapter) => $body,
            Self::GoogleVertex($adapter) => $body,
            Self::GeminiWeb2Api($adapter) => $body,
        }
    };
}

macro_rules! map_adapter {
    ($self:expr, |$adapter:ident| $body:expr) => {
        match $self {
            Self::OpenAiCompatible($adapter) => Self::OpenAiCompatible(Box::new($body)),
            Self::OpenAiCodex($adapter) => Self::OpenAiCodex(Box::new($body)),
            Self::Anthropic($adapter) => Self::Anthropic(Box::new($body)),
            Self::OpenCodeGo($adapter) => Self::OpenCodeGo(Box::new($body)),
            Self::OpenCodeZen($adapter) => Self::OpenCodeZen(Box::new($body)),
            Self::ClinePass($adapter) => Self::ClinePass(Box::new($body)),
            Self::CommandCode($adapter) => Self::CommandCode(Box::new($body)),
            Self::Xai($adapter) => Self::Xai(Box::new($body)),
            Self::OpenDesign($adapter) => Self::OpenDesign(Box::new($body)),
            Self::Devin($adapter) => Self::Devin(Box::new($body)),
            Self::AntigravityCli($adapter) => Self::AntigravityCli(Box::new($body)),
            Self::QoderCli($adapter) => Self::QoderCli(Box::new($body)),
            Self::GoogleVertex($adapter) => Self::GoogleVertex(Box::new($body)),
            Self::GeminiWeb2Api($adapter) => Self::GeminiWeb2Api(Box::new($body)),
        }
    };
}

macro_rules! map_adapter_opt {
    ($self:expr, |$adapter:ident| $body:expr) => {
        match $self {
            Self::OpenAiCompatible($adapter) => ($body).map(|v| Self::OpenAiCompatible(Box::new(v))),
            Self::OpenAiCodex($adapter) => ($body).map(|v| Self::OpenAiCodex(Box::new(v))),
            Self::Anthropic($adapter) => ($body).map(|v| Self::Anthropic(Box::new(v))),
            Self::OpenCodeGo($adapter) => ($body).map(|v| Self::OpenCodeGo(Box::new(v))),
            Self::OpenCodeZen($adapter) => ($body).map(|v| Self::OpenCodeZen(Box::new(v))),
            Self::ClinePass($adapter) => ($body).map(|v| Self::ClinePass(Box::new(v))),
            Self::CommandCode($adapter) => ($body).map(|v| Self::CommandCode(Box::new(v))),
            Self::Xai($adapter) => ($body).map(|v| Self::Xai(Box::new(v))),
            Self::OpenDesign($adapter) => ($body).map(|v| Self::OpenDesign(Box::new(v))),
            Self::Devin($adapter) => ($body).map(|v| Self::Devin(Box::new(v))),
            Self::AntigravityCli($adapter) => ($body).map(|v| Self::AntigravityCli(Box::new(v))),
            Self::QoderCli($adapter) => ($body).map(|v| Self::QoderCli(Box::new(v))),
            Self::GoogleVertex($adapter) => ($body).map(|v| Self::GoogleVertex(Box::new(v))),
            Self::GeminiWeb2Api($adapter) => ($body).map(|v| Self::GeminiWeb2Api(Box::new(v))),
        }
    };
}

fn configure_provider(
    mut cfg: ProviderConfig,
    max_output_tokens: u32,
    effort: Option<&str>,
    system_prompt: Option<String>,
    thinking_display: Option<ThinkingDisplay>,
) -> ProviderConfig {
    cfg = cfg.with_max_output_tokens(max_output_tokens);
    if let Some(effort) = effort {
        cfg = cfg.with_reasoning_effort(effort);
    }
    if let Some(prompt) = system_prompt {
        cfg = cfg.with_system_prompt(prompt);
    }
    if let Some(display) = thinking_display {
        cfg = cfg.with_thinking_display(display);
    }
    cfg
}

macro_rules! finish_gateway {
    ($variant:ident, $adapter:expr, $max_out:expr, $sys:expr, $sid:expr) => {{
        let mut a = $adapter.with_max_output_tokens($max_out);
        if let Some(prompt) = $sys {
            a = a.with_system_prompt(prompt);
        }
        if let Some(id) = $sid {
            a = a.with_session_id(&id);
        }
        Ok(Self::$variant(Box::new(a)))
    }};
}

impl BoundProviderAdapter {
    pub(crate) fn build(spec: AdapterBuildSpec) -> Result<Self, ProviderError> {
        let effort = spec.effort.as_deref();
        match spec.kind {
            ProviderKind::OpenAiCompatible => {
                let cfg = configure_provider(
                    ProviderConfig::openai(spec.endpoint, spec.model, spec.api_key),
                    spec.max_output_tokens,
                    effort,
                    spec.system_prompt,
                    None,
                );
                let mut a = OpenAiCompatibleAdapter::new(cfg)?;
                if let Some(id) = spec.provider_session_id {
                    a = a.with_session_id(&id);
                }
                Ok(Self::OpenAiCompatible(Box::new(a)))
            }
            ProviderKind::OpenAiCodex => {
                let account_id = spec
                    .account_id
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| ProviderError::InvalidResponse {
                        message: "Codex OAuth account id is required".into(),
                    })?;
                let cfg = configure_provider(
                    ProviderConfig::openai_codex(
                        spec.endpoint,
                        spec.model,
                        spec.api_key,
                        account_id,
                    ),
                    spec.max_output_tokens,
                    effort,
                    spec.system_prompt,
                    None,
                );
                let mut a = OpenAiCodexAdapter::new(cfg)?.with_fast_mode(spec.codex_fast);
                if let Some(id) = spec.provider_session_id {
                    a = a.with_session_id(&id);
                }
                Ok(Self::OpenAiCodex(Box::new(a)))
            }
            ProviderKind::Anthropic => {
                let base = if spec.oauth {
                    ProviderConfig::anthropic_oauth(spec.endpoint, spec.model, spec.api_key)
                } else {
                    ProviderConfig::anthropic(spec.endpoint, spec.model, spec.api_key)
                };
                let cfg = configure_provider(
                    base,
                    spec.max_output_tokens,
                    effort,
                    spec.system_prompt,
                    spec.thinking_display,
                );
                let a = AnthropicAdapter::new(cfg)?.with_fast_mode(spec.anthropic_fast);
                // AnthropicAdapter does not expose `with_session_id`; `spec.provider_session_id`
                // is intentionally unused on this provider route.
                Ok(Self::Anthropic(Box::new(a)))
            }
            ProviderKind::OpenCodeGo => finish_gateway!(
                OpenCodeGo,
                OpenCodeGoAdapter::new(&spec.endpoint, &spec.model, &spec.api_key, effort)?,
                spec.max_output_tokens,
                spec.system_prompt,
                spec.provider_session_id
            ),
            ProviderKind::OpenCodeZen => finish_gateway!(
                OpenCodeZen,
                OpenCodeZenAdapter::new(&spec.endpoint, &spec.model, &spec.api_key, effort)?,
                spec.max_output_tokens,
                spec.system_prompt,
                spec.provider_session_id
            ),
            ProviderKind::ClinePass => finish_gateway!(
                ClinePass,
                ClinePassAdapter::new(&spec.endpoint, &spec.model, &spec.api_key, effort)?,
                spec.max_output_tokens,
                spec.system_prompt,
                spec.provider_session_id
            ),
            ProviderKind::CommandCode => finish_gateway!(
                CommandCode,
                CommandCodeAdapter::new(&spec.endpoint, &spec.model, &spec.api_key, effort)?
                    .with_zero_data_retention(command_code_zero_data_retention()),
                spec.max_output_tokens,
                spec.system_prompt,
                spec.provider_session_id
            ),
            ProviderKind::Xai => finish_gateway!(
                Xai,
                XaiAdapter::new(&spec.endpoint, &spec.model, &spec.api_key, effort)?,
                spec.max_output_tokens,
                spec.system_prompt,
                spec.provider_session_id
            ),
            ProviderKind::OpenDesign => finish_gateway!(
                OpenDesign,
                OpenDesignAdapter::new(&spec.endpoint, &spec.model, &spec.api_key, effort)?,
                spec.max_output_tokens,
                spec.system_prompt,
                spec.provider_session_id
            ),
            ProviderKind::Devin => {
                let mut a = DevinAdapter::new(&spec.endpoint, &spec.model, &spec.api_key, effort)?;
                if let Some(entry) = devin_entry(&spec.model) {
                    a = a.with_catalog_entry(&entry)?;
                }
                finish_gateway!(
                    Devin,
                    a,
                    spec.max_output_tokens,
                    spec.system_prompt,
                    spec.provider_session_id
                )
            }
            ProviderKind::AntigravityCli => {
                let cred = AntigravityCliAdapter::credential_from_api_key(&spec.api_key)
                    .map_err(|message| ProviderError::InvalidResponse { message })?;
                let cfg = configure_provider(
                    ProviderConfig::openai(spec.endpoint, spec.model, ""),
                    spec.max_output_tokens,
                    effort,
                    spec.system_prompt,
                    None,
                );
                let cwd = spec
                    .cwd
                    .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| std::env::temp_dir()));
                let mut a = AntigravityCliAdapter::new(cfg, cred, cwd);
                if spec.ephemeral {
                    a = a.with_ephemeral(true);
                }
                if let Some(id) = spec.provider_session_id {
                    a = a.with_session_id(&id);
                }
                Ok(Self::AntigravityCli(Box::new(a)))
            }
            ProviderKind::QoderCli => {
                let cfg = configure_provider(
                    ProviderConfig::openai(spec.endpoint, spec.model, ""),
                    spec.max_output_tokens,
                    effort,
                    spec.system_prompt,
                    None,
                );
                let mut a = QoderCliAdapter::new(cfg, Some(spec.api_key));
                if spec.ephemeral {
                    a = a.with_ephemeral(true);
                }
                if let Some(id) = spec.provider_session_id {
                    a = a.with_session_id(&id);
                }
                Ok(Self::QoderCli(Box::new(a)))
            }
            ProviderKind::GeminiWeb2Api => finish_gateway!(
                GeminiWeb2Api,
                GeminiWeb2ApiAdapter::new(&spec.endpoint, &spec.model, &spec.api_key, effort)?,
                spec.max_output_tokens,
                spec.system_prompt,
                spec.provider_session_id
            ),
            ProviderKind::GoogleVertex => {
                let mut a =
                    GoogleVertexAdapter::new(&spec.endpoint, &spec.model, &spec.api_key, effort)?
                        .with_max_output_tokens(spec.max_output_tokens);
                if let Some(sys) = spec.system_prompt {
                    a = a.with_system_prompt(sys);
                }
                Ok(Self::GoogleVertex(Box::new(a)))
            }
        }
    }

    pub(crate) fn with_response_cache_scope_id(self, scope: u64) -> Self {
        map_adapter!(self, |a| (*a).with_response_cache_scope_id(scope))
    }

    pub(crate) fn validate_initial_messages(
        &self,
        messages: &[ProviderMessage],
    ) -> Result<(), ProviderError> {
        match self {
            Self::OpenCodeGo(a) => a.validate_messages(messages),
            Self::OpenCodeZen(a) => a.validate_messages(messages),
            _ => Ok(()),
        }
    }
}

impl ProviderAdapter for BoundProviderAdapter {
    fn kind(&self) -> ProviderKind { delegate_adapter!(self, |a| a.kind()) }
    fn wire_kind(&self) -> ProviderKind { delegate_adapter!(self, |a| a.wire_kind()) }
    fn stream_wire(&self) -> StreamWire { delegate_adapter!(self, |a| a.stream_wire()) }
    fn connect_preflight<'a>(
        &'a self,
        client: &'a Client,
        request: PreparedProviderRequest,
    ) -> Pin<Box<dyn Future<Output = Result<PreparedProviderRequest, ProviderError>> + Send + 'a>>
    {
        delegate_adapter!(self, |a| a.connect_preflight(client, request))
    }
    fn parse_connect_frame(&self, payload: &[u8], trailer: bool) -> Result<Vec<ProviderEvent>, ProviderError> {
        delegate_adapter!(self, |a| a.parse_connect_frame(payload, trailer))
    }
    fn new_connect_parser(&self, request: &PreparedProviderRequest) -> Option<Box<dyn ConnectFrameParser>> {
        delegate_adapter!(self, |a| a.new_connect_parser(request))
    }
    fn stream_acp<'a>(
        &'a self,
        client: &'a Client,
        request: PreparedProviderRequest,
        events_tx: tokio::sync::mpsc::UnboundedSender<ProviderEvent>,
    ) -> Pin<Box<dyn Future<Output = Result<bool, ProviderError>> + Send + 'a>> {
        delegate_adapter!(self, |a| a.stream_acp(client, request, events_tx))
    }
    fn fork_conversation(&self) -> Option<Self> {
        map_adapter_opt!(self, |a| a.fork_conversation())
    }
    fn on_http_error(&self, status: u16) { delegate_adapter!(self, |a| a.on_http_error(status)) }
    fn accepts_tool_result_images(&self) -> bool { delegate_adapter!(self, |a| a.accepts_tool_result_images()) }
    fn capabilities(&self) -> ProviderCapabilities { delegate_adapter!(self, |a| a.capabilities()) }
    fn cache_write_penalty_multiplier(&self) -> usize { delegate_adapter!(self, |a| a.cache_write_penalty_multiplier()) }
    fn warm_cache_ttl_secs(&self) -> u64 { delegate_adapter!(self, |a| a.warm_cache_ttl_secs()) }
    fn supports_keep_alive_ping(&self) -> bool { delegate_adapter!(self, |a| a.supports_keep_alive_ping()) }
    fn closing_tool_choice(&self) -> Option<Value> { delegate_adapter!(self, |a| a.closing_tool_choice()) }
    fn compaction_low_effort(&self) -> Option<&'static str> { delegate_adapter!(self, |a| a.compaction_low_effort()) }
    fn with_model_override(&self, request: PreparedProviderRequest, model: &str) -> PreparedProviderRequest {
        delegate_adapter!(self, |a| a.with_model_override(request, model))
    }
    fn with_adaptive_reasoning_effort(&self, request: PreparedProviderRequest, effort: &str) -> PreparedProviderRequest {
        delegate_adapter!(self, |a| a.with_adaptive_reasoning_effort(request, effort))
    }
    fn with_promoted_1h_cache_ttl(&self, request: PreparedProviderRequest) -> PreparedProviderRequest {
        delegate_adapter!(self, |a| a.with_promoted_1h_cache_ttl(request))
    }
    fn soft_compaction_window_cap(&self) -> Option<u64> { delegate_adapter!(self, |a| a.soft_compaction_window_cap()) }
    fn supports_serialized_thinking_disable(&self) -> bool { delegate_adapter!(self, |a| a.supports_serialized_thinking_disable()) }
    fn fast_compaction_model(&self) -> Option<(&'static str, u64)> { delegate_adapter!(self, |a| a.fast_compaction_model()) }
    fn turn_state_header(&self) -> Option<&'static str> { delegate_adapter!(self, |a| a.turn_state_header()) }
    fn materialize_prompt_cache_intent(&self, body: &mut Value) { delegate_adapter!(self, |a| a.materialize_prompt_cache_intent(body)) }
    fn model(&self) -> &str { delegate_adapter!(self, |a| a.model()) }
    fn reasoning_classification(&self) -> Option<ReasoningClassification> { delegate_adapter!(self, |a| a.reasoning_classification()) }
    fn system_prompt_for_budget(&self) -> Option<&str> { delegate_adapter!(self, |a| a.system_prompt_for_budget()) }
    fn request_envelope_upper_bound_chars(&self) -> Option<u64> { delegate_adapter!(self, |a| a.request_envelope_upper_bound_chars()) }
    fn response_cache_scope_id(&self) -> Option<u64> { delegate_adapter!(self, |a| a.response_cache_scope_id()) }
    fn reasoning_scope_fingerprint(&self) -> u64 { delegate_adapter!(self, |a| a.reasoning_scope_fingerprint()) }
    fn build_request(&self, prompt: &str) -> HttpRequest { delegate_adapter!(self, |a| a.build_request(prompt)) }
    fn cache_namespace(&self) -> String { delegate_adapter!(self, |a| a.cache_namespace()) }
    fn build_messages_request(&self, messages: &[ProviderMessage]) -> HttpRequest { delegate_adapter!(self, |a| a.build_messages_request(messages)) }
    fn build_messages_request_with_tools(&self, messages: &[ProviderMessage], tools: &[Value]) -> HttpRequest {
        delegate_adapter!(self, |a| a.build_messages_request_with_tools(messages, tools))
    }
    fn build_messages_request_checked(&self, messages: &[ProviderMessage]) -> Result<HttpRequest, ProviderError> {
        delegate_adapter!(self, |a| a.build_messages_request_checked(messages))
    }
    fn build_messages_request_with_tools_checked(&self, messages: &[ProviderMessage], tools: &[Value]) -> Result<HttpRequest, ProviderError> {
        delegate_adapter!(self, |a| a.build_messages_request_with_tools_checked(messages, tools))
    }
    fn prepare_messages_request_with_tools_checked(&self, messages: &[ProviderMessage], tools: &[Value]) -> Result<PreparedProviderRequest, ProviderError> {
        delegate_adapter!(self, |a| a.prepare_messages_request_with_tools_checked(messages, tools))
    }
    fn prepare_messages_request_checked(&self, messages: &[ProviderMessage]) -> Result<PreparedProviderRequest, ProviderError> {
        delegate_adapter!(self, |a| a.prepare_messages_request_checked(messages))
    }
    fn build_compaction_request_checked(&self, messages: &[ProviderMessage]) -> Result<HttpRequest, ProviderError> {
        delegate_adapter!(self, |a| a.build_compaction_request_checked(messages))
    }
    fn prepare_compaction_request_checked(&self, messages: &[ProviderMessage]) -> Result<PreparedProviderRequest, ProviderError> {
        delegate_adapter!(self, |a| a.prepare_compaction_request_checked(messages))
    }
    fn cache_key(&self, messages: &[ProviderMessage]) -> String { delegate_adapter!(self, |a| a.cache_key(messages)) }
    fn cache_key_with_tools(&self, messages: &[ProviderMessage], tools: &[Value]) -> String {
        delegate_adapter!(self, |a| a.cache_key_with_tools(messages, tools))
    }
    fn cache_key_for_prepared(&self, request: &PreparedProviderRequest) -> String {
        delegate_adapter!(self, |a| a.cache_key_for_prepared(request))
    }
    fn sensitive_values(&self) -> Vec<String> { delegate_adapter!(self, |a| a.sensitive_values()) }
    fn parse_event(&self, value: &Value) -> Result<Vec<ProviderEvent>, ProviderError> {
        delegate_adapter!(self, |a| a.parse_event(value))
    }
    fn parse_hot_event(&self, payload: &str) -> Option<Vec<ProviderEvent>> {
        delegate_adapter!(self, |a| a.parse_hot_event(payload))
    }
}
