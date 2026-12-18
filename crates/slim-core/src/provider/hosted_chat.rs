//! One adapter for a hosted gateway that speaks the OpenAI Chat Completions
//! API behind a Bearer key. ClinePass and Open Design differ only in their
//! model facts and two routing switches, so the adapter itself is shared.

use std::marker::PhantomData;

use serde_json::Value;

use super::{
    OpenAiCompatibleAdapter, PreparedProviderRequest, ProviderAdapter, ProviderCapabilities,
    ProviderConfig, ProviderError, ProviderEvent, ProviderKind, ProviderMessage,
};

/// The facts of one routable model that the adapter needs.
pub struct HostedModel {
    pub accepts_images: bool,
}

pub trait HostedChatFlavor: 'static {
    const KIND: ProviderKind;
    /// Label used in error messages, e.g. `ClinePass`.
    const LABEL: &'static str;
    /// Sends a prompt cache key when the id is an OpenAI GPT model.
    const PROMPT_CACHE_KEY_FOR_GPT: bool;
    /// Substrings of a model id that must never take the faster compaction
    /// model: they are already the cheap ones.
    const FAST_COMPACTION_EXCLUDED: &'static [&'static str];
    /// The cheaper model that compacts a large model's context.
    const FAST_COMPACTION_MODEL: (&'static str, u64);
    /// Claude carries its own thinking; a lowered effort would fight it.
    const SKIPS_ADAPTIVE_FOR_CLAUDE: bool;

    /// `None` rejects the id; a well-formed id the table does not list is
    /// still routable and answers with conservative facts.
    fn lookup(model_id: &str) -> Option<HostedModel>;
}

pub struct HostedChatAdapter<F: HostedChatFlavor> {
    inner: OpenAiCompatibleAdapter,
    model_id: String,
    accepts_images: bool,
    flavor: PhantomData<fn() -> F>,
}

impl<F: HostedChatFlavor> HostedChatAdapter<F> {
    pub fn new(
        endpoint: &str,
        model: &str,
        api_key: &str,
        reasoning_effort: Option<&str>,
    ) -> Result<Self, ProviderError> {
        let facts = F::lookup(model).ok_or_else(|| {
            ProviderError::invalid(format!("unsupported {} model: {model}", F::LABEL))
        })?;
        let mut config = ProviderConfig::openai(endpoint, model, api_key);
        if let Some(effort) = reasoning_effort.filter(|effort| !effort.is_empty()) {
            config = config.with_reasoning_effort(effort);
        }
        let mut inner = OpenAiCompatibleAdapter::new(config)?
            .with_tool_result_images(facts.accepts_images)
            .with_closing_tool_choice(true)
            .with_chat_cache_breakpoints(super::is_chat_cache_breakpoint_model(model));
        if F::PROMPT_CACHE_KEY_FOR_GPT {
            inner = inner.with_prompt_cache_key(super::is_openai_gpt_model(model));
        }
        Ok(Self {
            inner,
            model_id: model.into(),
            accepts_images: facts.accepts_images,
            flavor: PhantomData,
        })
    }

    pub fn with_accepts_images(mut self, accepts_images: bool) -> Self {
        self.accepts_images = accepts_images;
        self.inner = self.inner.with_tool_result_images(accepts_images);
        self
    }

    pub fn with_system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.inner.set_system_prompt(prompt);
        self
    }

    pub fn with_response_cache_scope_id(mut self, id: u64) -> Self {
        self.inner.set_response_cache_scope_id(id);
        self
    }

    pub fn with_max_output_tokens(mut self, tokens: u32) -> Self {
        self.inner.config.max_output_tokens = tokens.max(1);
        self
    }

    pub fn with_session_id(mut self, session_id: &str) -> Self {
        self.inner = self.inner.with_session_id(session_id);
        self
    }

    fn routed(&self, prepared: PreparedProviderRequest) -> PreparedProviderRequest {
        prepared.with_routing_identity(self.kind(), self.wire_kind(), self.model())
    }
}

impl<F: HostedChatFlavor> ProviderAdapter for HostedChatAdapter<F> {
    fn kind(&self) -> ProviderKind {
        F::KIND
    }

    fn wire_kind(&self) -> ProviderKind {
        ProviderKind::OpenAiCompatible
    }

    fn fork_conversation(&self) -> Option<Self> {
        Some(Self {
            inner: self.inner.fork_conversation()?,
            model_id: self.model_id.clone(),
            accepts_images: self.accepts_images,
            flavor: PhantomData,
        })
    }

    fn model(&self) -> &str {
        &self.model_id
    }

    fn accepts_tool_result_images(&self) -> bool {
        self.accepts_images
    }

    fn capabilities(&self) -> ProviderCapabilities {
        self.inner.capabilities()
    }

    fn closing_tool_choice(&self) -> Option<Value> {
        self.inner.closing_tool_choice()
    }

    fn compaction_low_effort(&self) -> Option<&'static str> {
        super::gateway_reasoning_levels(F::KIND, &self.model_id)
            .contains(&"low")
            .then_some("low")
    }

    fn with_adaptive_reasoning_effort(
        &self,
        request: PreparedProviderRequest,
        effort: &str,
    ) -> PreparedProviderRequest {
        let claude = self.model_id.to_ascii_lowercase().contains("claude");
        if claude && F::SKIPS_ADAPTIVE_FOR_CLAUDE {
            return request;
        }
        if super::gateway_reasoning_levels(F::KIND, &self.model_id).contains(&effort) {
            super::lower_request_reasoning_effort(self, request, effort)
        } else {
            request
        }
    }

    fn fast_compaction_model(&self) -> Option<(&'static str, u64)> {
        let lower = self.model_id.to_ascii_lowercase();
        if F::FAST_COMPACTION_EXCLUDED
            .iter()
            .any(|hint| lower.contains(hint))
        {
            return None;
        }
        Some(F::FAST_COMPACTION_MODEL)
    }

    fn materialize_prompt_cache_intent(&self, body: &mut Value) {
        self.inner.materialize_prompt_cache_intent(body);
    }

    fn response_cache_scope_id(&self) -> Option<u64> {
        self.inner.response_cache_scope_id()
    }

    fn reasoning_scope_fingerprint(&self) -> u64 {
        self.inner.reasoning_scope_fingerprint()
    }

    fn system_prompt_for_budget(&self) -> Option<&str> {
        self.inner.system_prompt_for_budget()
    }

    fn request_envelope_upper_bound_chars(&self) -> Option<u64> {
        self.inner.request_envelope_upper_bound_chars()
    }

    fn sensitive_values(&self) -> Vec<String> {
        self.inner.sensitive_values()
    }

    fn build_request(&self, prompt: &str) -> super::HttpRequest {
        self.inner.build_request(prompt)
    }

    fn build_messages_request(&self, messages: &[ProviderMessage]) -> super::HttpRequest {
        self.inner.build_messages_request(messages)
    }

    fn build_messages_request_with_tools(
        &self,
        messages: &[ProviderMessage],
        tools: &[Value],
    ) -> super::HttpRequest {
        self.inner
            .build_messages_request_with_tools(messages, tools)
    }

    fn prepare_messages_request_with_tools_checked(
        &self,
        messages: &[ProviderMessage],
        tools: &[Value],
    ) -> Result<PreparedProviderRequest, ProviderError> {
        self.inner
            .prepare_messages_request_with_tools_checked(messages, tools)
            .map(|prepared| self.routed(prepared))
    }

    fn prepare_compaction_request_checked(
        &self,
        messages: &[ProviderMessage],
    ) -> Result<PreparedProviderRequest, ProviderError> {
        self.inner
            .prepare_compaction_request_checked(messages)
            .map(|prepared| self.routed(prepared))
    }

    fn parse_event(&self, value: &Value) -> Result<Vec<ProviderEvent>, ProviderError> {
        self.inner.parse_event(value)
    }

    fn parse_hot_event(&self, payload: &str) -> Option<Vec<ProviderEvent>> {
        self.inner.parse_hot_event(payload)
    }
}
