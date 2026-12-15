//! The OpenCode gateway adapter shared by the Go and Zen plans. The two differ
//! only in catalog, labels, account id and how strictly a reasoning effort or
//! the Anthropic `messages` API is handled; see [`OpenCodeFlavor`].

use std::marker::PhantomData;

use serde_json::Value;

use super::{
    endpoint::protocol_url,
    opencode_go::{is_trusted_opencode_base_url, OpenCodeApi, OpenCodeModelSpec},
    wire::{ResponsesWire, WireAdapter},
    AnthropicAdapter, HttpRequest, OpenAiCompatibleAdapter, PreparedProviderRequest,
    ProviderAdapter, ProviderCapabilities, ProviderConfig, ProviderContentBlock, ProviderError,
    ProviderEvent, ProviderKind, ProviderMessage,
};

pub trait OpenCodeFlavor: 'static {
    const KIND: ProviderKind;
    /// Human label used in error messages, e.g. `OpenCode Go`.
    const LABEL: &'static str;
    /// Account id sent with the Responses wire, e.g. `opencode-go`.
    const ACCOUNT: &'static str;
    /// Production gateway base URL; per-model `base_url` overrides apply only
    /// when the caller uses this default endpoint (never custom/test URLs).
    const DEFAULT_BASE_URL: &'static str;
    /// Whether models on the Anthropic `messages` API are wired.
    const SUPPORTS_MESSAGES_API: bool;
    /// When true, a reasoning effort on a model without reasoning levels is
    /// dropped (a globally configured effort may come from another provider);
    /// when false, it is rejected like any other unsupported effort.
    const DROPS_EFFORT_WITHOUT_LEVELS: bool;

    fn lookup(model_id: &str) -> Option<OpenCodeModelSpec>;
}

pub struct OpenCodeAdapter<F: OpenCodeFlavor> {
    model: OpenCodeModelSpec,
    wire: WireAdapter,
    session_id: String,
    flavor: PhantomData<fn() -> F>,
}

impl<F: OpenCodeFlavor> OpenCodeAdapter<F> {
    pub fn validate_messages(&self, messages: &[ProviderMessage]) -> Result<(), ProviderError> {
        super::normalize_messages(messages)?;
        if !self.model.accepts_images
            && messages
                .iter()
                .flat_map(|message| &message.content_blocks)
                .any(|block| matches!(block, ProviderContentBlock::Image { .. }))
        {
            return Err(ProviderError::InvalidResponse {
                message: format!(
                    "{} model {} does not accept images",
                    F::LABEL,
                    self.model.id
                ),
            });
        }
        Ok(())
    }

    pub fn new(
        endpoint: &str,
        model_id: &str,
        api_key: &str,
        reasoning_effort: Option<&str>,
    ) -> Result<Self, ProviderError> {
        let model = F::lookup(model_id).ok_or_else(|| ProviderError::InvalidResponse {
            message: format!("unsupported {} model: {model_id}", F::LABEL),
        })?;
        let reasoning_effort = match reasoning_effort {
            Some(effort) if model.reasoning_levels.iter().any(|level| level == effort) => {
                Some(effort)
            }
            Some(_) if F::DROPS_EFFORT_WITHOUT_LEVELS && model.reasoning_levels.is_empty() => None,
            Some(_) => {
                return Err(ProviderError::InvalidResponse {
                    message: format!("unsupported {} reasoning effort", F::LABEL),
                })
            }
            None => None,
        };
        let effective_endpoint = if endpoint.trim_end_matches('/')
            == F::DEFAULT_BASE_URL.trim_end_matches('/')
        {
            model
                .base_url
                .as_deref()
                .filter(|url| is_trusted_opencode_base_url(url))
                .unwrap_or(endpoint)
        } else {
            endpoint
        };
        let session_id = Self::new_session_id();
        let wire = match model.api {
            OpenCodeApi::ChatCompletions => {
                let mut config = ProviderConfig::openai(
                    protocol_url(effective_endpoint, "chat/completions"),
                    &model.id,
                    api_key,
                );
                if let Some(effort) = reasoning_effort {
                    config = config.with_reasoning_effort(effort);
                }
                WireAdapter::Chat(
                    OpenAiCompatibleAdapter::new(config)?
                        .with_tool_result_images(model.accepts_images)
                        .with_closing_tool_choice(true)
                        .with_prompt_cache_key(super::is_openai_gpt_model(&model.id))
                        .with_chat_cache_breakpoints(super::is_chat_cache_breakpoint_model(
                            &model.id,
                        ))
                        .with_session_id(&session_id),
                )
            }
            OpenCodeApi::AnthropicMessages if F::SUPPORTS_MESSAGES_API => {
                let mut config = ProviderConfig::anthropic_bearer(
                    protocol_url(effective_endpoint, "messages"),
                    &model.id,
                    api_key,
                );
                if let Some(effort) = reasoning_effort {
                    config = config.with_reasoning_effort(effort);
                }
                let is_claude = model.id.to_ascii_lowercase().contains("claude");
                WireAdapter::Messages(
                    AnthropicAdapter::new(config)?
                        .with_closing_tool_choice(true)
                        .with_eager_input_streaming(is_claude),
                )
            }
            OpenCodeApi::AnthropicMessages => {
                return Err(ProviderError::InvalidResponse {
                    message: format!(
                        "{} model {} uses the messages API, which is not wired",
                        F::LABEL,
                        model.id
                    ),
                })
            }
            OpenCodeApi::Responses => {
                let mut responses = ResponsesWire::new(
                    protocol_url(effective_endpoint, "responses"),
                    &model.id,
                    api_key,
                    F::ACCOUNT,
                    reasoning_effort,
                )?;
                responses.set_conversation_key(session_id.clone());
                WireAdapter::Responses(responses)
            }
        };
        Ok(Self {
            model,
            wire,
            session_id,
            flavor: PhantomData,
        })
    }

    pub fn new_session_id() -> String {
        new_conversation_id()
    }

    pub fn with_session_id(mut self, session_id: &str) -> Self {
        if !session_id.trim().is_empty() {
            let opaque = opaque_session_id(session_id);
            self.wire.set_session_id(opaque.clone());
            self.session_id = opaque;
        }
        self
    }

    fn add_session_headers(&self, headers: &mut Vec<(String, String)>) {
        headers.retain(|(name, _)| {
            !name.eq_ignore_ascii_case("user-agent")
                && !name.eq_ignore_ascii_case("x-opencode-session")
        });
        headers.push((
            "user-agent".into(),
            concat!("slim/", env!("CARGO_PKG_VERSION")).into(),
        ));
        headers.push(("x-opencode-session".into(), self.session_id.clone()));
    }

    pub fn with_response_cache_scope_id(mut self, id: u64) -> Self {
        self.wire.set_response_cache_scope_id(id);
        self
    }

    pub fn with_max_output_tokens(mut self, max_output_tokens: u32) -> Self {
        self.wire.set_max_output_tokens(max_output_tokens);
        self
    }

    pub fn with_system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.wire.set_system_prompt(prompt.into());
        self
    }

    fn with_session_headers(&self, mut request: HttpRequest) -> HttpRequest {
        self.add_session_headers(&mut request.headers);
        request
    }

    fn finish(&self, mut prepared: PreparedProviderRequest) -> PreparedProviderRequest {
        self.add_session_headers(&mut prepared.headers);
        prepared.with_routing_identity(self.kind(), self.wire_kind(), self.model())
    }
}

impl<F: OpenCodeFlavor> ProviderAdapter for OpenCodeAdapter<F> {
    fn kind(&self) -> ProviderKind {
        F::KIND
    }

    fn wire_kind(&self) -> ProviderKind {
        self.wire.wire_kind()
    }

    fn fork_conversation(&self) -> Option<Self> {
        let session_id = Self::new_session_id();
        let mut wire = self.wire.fork_conversation()?;
        wire.set_session_id(session_id.clone());
        Some(Self {
            model: self.model.clone(),
            wire,
            session_id,
            flavor: PhantomData,
        })
    }

    fn model(&self) -> &str {
        &self.model.id
    }

    fn accepts_tool_result_images(&self) -> bool {
        self.model.accepts_images
    }

    fn capabilities(&self) -> ProviderCapabilities {
        self.wire.capabilities()
    }

    fn closing_tool_choice(&self) -> Option<Value> {
        self.wire.closing_tool_choice()
    }

    fn compaction_low_effort(&self) -> Option<&'static str> {
        self.model
            .reasoning_levels
            .iter()
            .any(|level| level == "low")
            .then_some("low")
    }

    fn with_adaptive_reasoning_effort(
        &self,
        request: PreparedProviderRequest,
        effort: &str,
    ) -> PreparedProviderRequest {
        if self.wire_kind() == ProviderKind::Anthropic {
            return request;
        }
        if self.model.reasoning_levels.iter().any(|level| level == effort) {
            super::lower_request_reasoning_effort(self, request, effort)
        } else {
            request
        }
    }

    fn supports_serialized_thinking_disable(&self) -> bool {
        self.wire_kind() == ProviderKind::Anthropic
    }

    fn soft_compaction_window_cap(&self) -> Option<u64> {
        (self.wire_kind() == ProviderKind::Anthropic
            && self.model.id.to_ascii_lowercase().contains("claude"))
        .then_some(185_000)
    }

    fn fast_compaction_model(&self) -> Option<(&'static str, u64)> {
        let lower = self.model.id.to_ascii_lowercase();
        if lower.contains("flash")
            || lower.contains("fast")
            || lower.contains("haiku")
            || lower.contains("mini")
            || lower.contains("lightning")
        {
            return None;
        }
        match (F::KIND, self.wire_kind()) {
            (ProviderKind::OpenCodeGo, ProviderKind::OpenAiCompatible) => {
                Some(("deepseek-v4.1-flash", 1_000_000))
            }
            (ProviderKind::OpenCodeZen, ProviderKind::OpenAiCompatible) => {
                Some(("deepseek-v4-flash-free", 200_000))
            }
            _ => None,
        }
    }

    fn materialize_prompt_cache_intent(&self, body: &mut Value) {
        self.wire.materialize_prompt_cache_intent(body);
    }

    fn response_cache_scope_id(&self) -> Option<u64> {
        self.wire.response_cache_scope_id()
    }

    fn reasoning_scope_fingerprint(&self) -> u64 {
        self.wire.reasoning_scope_fingerprint()
    }

    fn system_prompt_for_budget(&self) -> Option<&str> {
        self.wire.system_prompt_for_budget()
    }

    fn request_envelope_upper_bound_chars(&self) -> Option<u64> {
        Some(1_024)
    }

    fn sensitive_values(&self) -> Vec<String> {
        self.wire.sensitive_values()
    }

    fn build_request(&self, prompt: &str) -> HttpRequest {
        self.with_session_headers(self.wire.build_request(prompt))
    }

    fn build_messages_request(&self, messages: &[ProviderMessage]) -> HttpRequest {
        self.with_session_headers(self.wire.build_messages_request(messages))
    }

    fn build_messages_request_with_tools(
        &self,
        messages: &[ProviderMessage],
        tools: &[Value],
    ) -> HttpRequest {
        self.with_session_headers(self.wire.build_messages_request_with_tools(messages, tools))
    }

    fn build_messages_request_with_tools_checked(
        &self,
        messages: &[ProviderMessage],
        tools: &[Value],
    ) -> Result<HttpRequest, ProviderError> {
        self.validate_messages(messages)?;
        if self.wire_kind() == ProviderKind::Anthropic {
            super::image_limits::validate_anthropic_images(messages)?;
        }
        Ok(self.build_messages_request_with_tools(messages, tools))
    }

    fn prepare_messages_request_with_tools_checked(
        &self,
        messages: &[ProviderMessage],
        tools: &[Value],
    ) -> Result<PreparedProviderRequest, ProviderError> {
        self.validate_messages(messages)?;
        let prepared = self
            .wire
            .prepare_messages_request_with_tools_checked(self, messages, tools)?;
        Ok(self.finish(prepared))
    }

    fn prepare_compaction_request_checked(
        &self,
        messages: &[ProviderMessage],
    ) -> Result<PreparedProviderRequest, ProviderError> {
        self.validate_messages(messages)?;
        let prepared = self
            .wire
            .prepare_compaction_request_checked(self, messages)?;
        Ok(self.finish(prepared))
    }

    fn parse_event(&self, value: &Value) -> Result<Vec<ProviderEvent>, ProviderError> {
        self.wire.parse_event(value)
    }

    fn parse_hot_event(&self, payload: &str) -> Option<Vec<ProviderEvent>> {
        self.wire.parse_hot_event(payload)
    }
}

/// A fresh conversation identity for one adapter instance.
pub(super) fn new_conversation_id() -> String {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!(
        "slim-{}-{stamp}-{}",
        std::process::id(),
        super::next_response_cache_scope_id()
    )
}

/// Opaque, header-safe identity of a session; never exposes a local session
/// path.
pub(super) fn opaque_session_id(session_id: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("slim-{:x}", Sha256::digest(session_id.as_bytes()))
}
