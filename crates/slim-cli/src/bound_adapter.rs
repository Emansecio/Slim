//! Single-type provider adapter wrapper used by `headless` and `subagent_client`.
//!
//! `Runtime::run_agent_loop_inner` and `run_subagent_with_client` are generic over
//! `A: ProviderAdapter`. Dispatching directly across 12 concrete adapter types in
//! `slim-cli` monomorphizes the entire `slim-core` runtime engine 24 times inside
//! `slim-cli`, inflating `libslim_cli.rlib` (~41 MB) and adding ~80s to release
//! builds. Wrapping the 12 concrete adapters in one enum collapses all of those
//! instantiations into a single monomorphization with zero runtime overhead on
//! network-bound LLM turns.

use std::future::Future;
use std::pin::Pin;

use reqwest::Client;
use serde_json::Value;
use slim_core::provider::{
    AnthropicAdapter, AntigravityCliAdapter, ClinePassAdapter, CommandCodeAdapter,
    ConnectFrameParser, DevinAdapter, HttpRequest, OpenAiCodexAdapter, OpenAiCompatibleAdapter,
    OpenCodeGoAdapter, OpenCodeZenAdapter, OpenDesignAdapter, PreparedProviderRequest,
    ProviderAdapter, ProviderCapabilities, ProviderError, ProviderEvent, ProviderKind,
    ProviderMessage, QoderCliAdapter, StreamWire, XaiAdapter,
};
use slim_core::ReasoningClassification;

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
        }
    };
}

impl BoundProviderAdapter {
    pub(crate) fn with_response_cache_scope_id(self, scope: u64) -> Self {
        match self {
            Self::OpenAiCompatible(a) => {
                Self::OpenAiCompatible(Box::new((*a).with_response_cache_scope_id(scope)))
            }
            Self::OpenAiCodex(a) => {
                Self::OpenAiCodex(Box::new((*a).with_response_cache_scope_id(scope)))
            }
            Self::Anthropic(a) => {
                Self::Anthropic(Box::new((*a).with_response_cache_scope_id(scope)))
            }
            Self::OpenCodeGo(a) => {
                Self::OpenCodeGo(Box::new((*a).with_response_cache_scope_id(scope)))
            }
            Self::OpenCodeZen(a) => {
                Self::OpenCodeZen(Box::new((*a).with_response_cache_scope_id(scope)))
            }
            Self::ClinePass(a) => {
                Self::ClinePass(Box::new((*a).with_response_cache_scope_id(scope)))
            }
            Self::CommandCode(a) => {
                Self::CommandCode(Box::new((*a).with_response_cache_scope_id(scope)))
            }
            Self::Xai(a) => Self::Xai(Box::new((*a).with_response_cache_scope_id(scope))),
            Self::OpenDesign(a) => {
                Self::OpenDesign(Box::new((*a).with_response_cache_scope_id(scope)))
            }
            Self::Devin(a) => Self::Devin(Box::new((*a).with_response_cache_scope_id(scope))),
            Self::AntigravityCli(a) => {
                Self::AntigravityCli(Box::new((*a).with_response_cache_scope_id(scope)))
            }
            Self::QoderCli(a) => {
                Self::QoderCli(Box::new((*a).with_response_cache_scope_id(scope)))
            }
        }
    }
}

impl ProviderAdapter for BoundProviderAdapter {
    fn kind(&self) -> ProviderKind {
        delegate_adapter!(self, |a| a.kind())
    }
    fn wire_kind(&self) -> ProviderKind {
        delegate_adapter!(self, |a| a.wire_kind())
    }
    fn stream_wire(&self) -> StreamWire {
        delegate_adapter!(self, |a| a.stream_wire())
    }
    fn connect_preflight<'a>(
        &'a self,
        client: &'a Client,
        request: PreparedProviderRequest,
    ) -> Pin<Box<dyn Future<Output = Result<PreparedProviderRequest, ProviderError>> + Send + 'a>>
    {
        delegate_adapter!(self, |a| a.connect_preflight(client, request))
    }
    fn parse_connect_frame(
        &self,
        payload: &[u8],
        trailer: bool,
    ) -> Result<Vec<ProviderEvent>, ProviderError> {
        delegate_adapter!(self, |a| a.parse_connect_frame(payload, trailer))
    }
    fn new_connect_parser(
        &self,
        request: &PreparedProviderRequest,
    ) -> Option<Box<dyn ConnectFrameParser>> {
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
        match self {
            Self::OpenAiCompatible(a) => {
                a.fork_conversation().map(|f| Self::OpenAiCompatible(Box::new(f)))
            }
            Self::OpenAiCodex(a) => a.fork_conversation().map(|f| Self::OpenAiCodex(Box::new(f))),
            Self::Anthropic(a) => a.fork_conversation().map(|f| Self::Anthropic(Box::new(f))),
            Self::OpenCodeGo(a) => a.fork_conversation().map(|f| Self::OpenCodeGo(Box::new(f))),
            Self::OpenCodeZen(a) => a.fork_conversation().map(|f| Self::OpenCodeZen(Box::new(f))),
            Self::ClinePass(a) => a.fork_conversation().map(|f| Self::ClinePass(Box::new(f))),
            Self::CommandCode(a) => a.fork_conversation().map(|f| Self::CommandCode(Box::new(f))),
            Self::Xai(a) => a.fork_conversation().map(|f| Self::Xai(Box::new(f))),
            Self::OpenDesign(a) => a.fork_conversation().map(|f| Self::OpenDesign(Box::new(f))),
            Self::Devin(a) => a.fork_conversation().map(|f| Self::Devin(Box::new(f))),
            Self::AntigravityCli(a) => {
                a.fork_conversation().map(|f| Self::AntigravityCli(Box::new(f)))
            }
            Self::QoderCli(a) => a.fork_conversation().map(|f| Self::QoderCli(Box::new(f))),
        }
    }
    fn on_http_error(&self, status: u16) {
        delegate_adapter!(self, |a| a.on_http_error(status))
    }
    fn accepts_tool_result_images(&self) -> bool {
        delegate_adapter!(self, |a| a.accepts_tool_result_images())
    }
    fn capabilities(&self) -> ProviderCapabilities {
        delegate_adapter!(self, |a| a.capabilities())
    }
    fn cache_write_penalty_multiplier(&self) -> usize {
        delegate_adapter!(self, |a| a.cache_write_penalty_multiplier())
    }
    fn warm_cache_ttl_secs(&self) -> u64 {
        delegate_adapter!(self, |a| a.warm_cache_ttl_secs())
    }
    fn supports_keep_alive_ping(&self) -> bool {
        delegate_adapter!(self, |a| a.supports_keep_alive_ping())
    }
    fn closing_tool_choice(&self) -> Option<Value> {
        delegate_adapter!(self, |a| a.closing_tool_choice())
    }
    fn compaction_low_effort(&self) -> Option<&'static str> {
        delegate_adapter!(self, |a| a.compaction_low_effort())
    }
    fn with_model_override(
        &self,
        request: PreparedProviderRequest,
        model: &str,
    ) -> PreparedProviderRequest {
        delegate_adapter!(self, |a| a.with_model_override(request, model))
    }
    fn with_adaptive_reasoning_effort(
        &self,
        request: PreparedProviderRequest,
        effort: &str,
    ) -> PreparedProviderRequest {
        delegate_adapter!(self, |a| a.with_adaptive_reasoning_effort(request, effort))
    }
    fn with_promoted_1h_cache_ttl(
        &self,
        request: PreparedProviderRequest,
    ) -> PreparedProviderRequest {
        delegate_adapter!(self, |a| a.with_promoted_1h_cache_ttl(request))
    }
    fn soft_compaction_window_cap(&self) -> Option<u64> {
        delegate_adapter!(self, |a| a.soft_compaction_window_cap())
    }
    fn supports_serialized_thinking_disable(&self) -> bool {
        delegate_adapter!(self, |a| a.supports_serialized_thinking_disable())
    }
    fn fast_compaction_model(&self) -> Option<(&'static str, u64)> {
        delegate_adapter!(self, |a| a.fast_compaction_model())
    }
    fn turn_state_header(&self) -> Option<&'static str> {
        delegate_adapter!(self, |a| a.turn_state_header())
    }
    fn materialize_prompt_cache_intent(&self, body: &mut Value) {
        delegate_adapter!(self, |a| a.materialize_prompt_cache_intent(body))
    }
    fn model(&self) -> &str {
        delegate_adapter!(self, |a| a.model())
    }
    fn reasoning_classification(&self) -> Option<ReasoningClassification> {
        delegate_adapter!(self, |a| a.reasoning_classification())
    }
    fn system_prompt_for_budget(&self) -> Option<&str> {
        delegate_adapter!(self, |a| a.system_prompt_for_budget())
    }
    fn request_envelope_upper_bound_chars(&self) -> Option<u64> {
        delegate_adapter!(self, |a| a.request_envelope_upper_bound_chars())
    }
    fn response_cache_scope_id(&self) -> Option<u64> {
        delegate_adapter!(self, |a| a.response_cache_scope_id())
    }
    fn reasoning_scope_fingerprint(&self) -> u64 {
        delegate_adapter!(self, |a| a.reasoning_scope_fingerprint())
    }
    fn build_request(&self, prompt: &str) -> HttpRequest {
        delegate_adapter!(self, |a| a.build_request(prompt))
    }
    fn cache_namespace(&self) -> String {
        delegate_adapter!(self, |a| a.cache_namespace())
    }
    fn build_messages_request(&self, messages: &[ProviderMessage]) -> HttpRequest {
        delegate_adapter!(self, |a| a.build_messages_request(messages))
    }
    fn build_messages_request_with_tools(
        &self,
        messages: &[ProviderMessage],
        tools: &[Value],
    ) -> HttpRequest {
        delegate_adapter!(self, |a| a.build_messages_request_with_tools(messages, tools))
    }
    fn build_messages_request_checked(
        &self,
        messages: &[ProviderMessage],
    ) -> Result<HttpRequest, ProviderError> {
        delegate_adapter!(self, |a| a.build_messages_request_checked(messages))
    }
    fn build_messages_request_with_tools_checked(
        &self,
        messages: &[ProviderMessage],
        tools: &[Value],
    ) -> Result<HttpRequest, ProviderError> {
        delegate_adapter!(self, |a| a.build_messages_request_with_tools_checked(messages, tools))
    }
    fn prepare_messages_request_with_tools_checked(
        &self,
        messages: &[ProviderMessage],
        tools: &[Value],
    ) -> Result<PreparedProviderRequest, ProviderError> {
        delegate_adapter!(self, |a| a.prepare_messages_request_with_tools_checked(messages, tools))
    }
    fn prepare_messages_request_checked(
        &self,
        messages: &[ProviderMessage],
    ) -> Result<PreparedProviderRequest, ProviderError> {
        delegate_adapter!(self, |a| a.prepare_messages_request_checked(messages))
    }
    fn build_compaction_request_checked(
        &self,
        messages: &[ProviderMessage],
    ) -> Result<HttpRequest, ProviderError> {
        delegate_adapter!(self, |a| a.build_compaction_request_checked(messages))
    }
    fn prepare_compaction_request_checked(
        &self,
        messages: &[ProviderMessage],
    ) -> Result<PreparedProviderRequest, ProviderError> {
        delegate_adapter!(self, |a| a.prepare_compaction_request_checked(messages))
    }
    fn cache_key(&self, messages: &[ProviderMessage]) -> String {
        delegate_adapter!(self, |a| a.cache_key(messages))
    }
    fn cache_key_with_tools(&self, messages: &[ProviderMessage], tools: &[Value]) -> String {
        delegate_adapter!(self, |a| a.cache_key_with_tools(messages, tools))
    }
    fn cache_key_for_prepared(&self, request: &PreparedProviderRequest) -> String {
        delegate_adapter!(self, |a| a.cache_key_for_prepared(request))
    }
    fn sensitive_values(&self) -> Vec<String> {
        delegate_adapter!(self, |a| a.sensitive_values())
    }
    fn parse_event(&self, value: &Value) -> Result<Vec<ProviderEvent>, ProviderError> {
        delegate_adapter!(self, |a| a.parse_event(value))
    }
    fn parse_hot_event(&self, payload: &str) -> Option<Vec<ProviderEvent>> {
        delegate_adapter!(self, |a| a.parse_hot_event(payload))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slim_core::provider::ProviderConfig;

    #[test]
    fn bound_adapter_delegates_identity_scope_and_request_building() {
        let cfg = ProviderConfig::openai(
            "https://api.example.com/v1",
            "gpt-4.1-mini",
            "sk-test-secret",
        );
        let direct = OpenAiCompatibleAdapter::new(cfg.clone())
            .expect("direct adapter")
            .with_response_cache_scope_id(42);
        let wrapped = BoundProviderAdapter::OpenAiCompatible(Box::new(
            OpenAiCompatibleAdapter::new(cfg).expect("wrapped adapter"),
        ))
        .with_response_cache_scope_id(42);

        assert_eq!(wrapped.kind(), direct.kind());
        assert_eq!(wrapped.wire_kind(), direct.wire_kind());
        assert_eq!(wrapped.model(), direct.model());
        assert_eq!(
            wrapped.response_cache_scope_id(),
            direct.response_cache_scope_id()
        );
        assert_eq!(wrapped.capabilities(), direct.capabilities());
        assert_eq!(
            wrapped.reasoning_scope_fingerprint(),
            direct.reasoning_scope_fingerprint()
        );
        assert_eq!(wrapped.cache_namespace(), direct.cache_namespace());
        assert_eq!(wrapped.sensitive_values(), direct.sensitive_values());
        let direct_req = direct.build_request("hello");
        let wrapped_req = wrapped.build_request("hello");
        assert_eq!(wrapped_req.url, direct_req.url);
        assert_eq!(wrapped_req.body, direct_req.body);
    }
}
