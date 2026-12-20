//! Wire-format dispatch shared by the adapters that front a hosted gateway
//! (OpenCode Go/Zen, xAI, Command Code): one enum over the three protocols
//! instead of a hand-written `match` per adapter and per trait method.

use serde_json::Value;

use super::{
    endpoint_sensitive_values, harden_compaction_body, materialize_native_prompt_cache_key,
    AnthropicAdapter, HttpRequest, OpenAiCodexAdapter, OpenAiCompatibleAdapter,
    PreparedProviderRequest, ProviderAdapter, ProviderCapabilities, ProviderConfig, ProviderError,
    ProviderEvent, ProviderKind, ProviderMessage,
};

/// OpenAI Responses over a plain Bearer key, parsed by the Codex adapter.
pub(super) struct ResponsesWire {
    pub(super) parser: OpenAiCodexAdapter,
    endpoint: String,
    api_key: String,
    max_output_tokens: u32,
    extra_headers: Vec<(String, String)>,
    /// Narrows the prompt cache key to one conversation, where the provider
    /// routes its cache by conversation.
    conversation_key: Option<String>,
    /// Optional HTTP header that carries `conversation_key` for L7 prefix-cache
    /// routing (e.g. `x-grok-conv-id` on xAI).
    conversation_header: Option<&'static str>,
    /// Opts into server-side response storage for providers that support
    /// `previous_response_id` delta chains (ChatGPT Codex stays `store: false`).
    store_responses: bool,
}

impl ResponsesWire {
    pub(super) fn new(
        endpoint: String,
        model: &str,
        api_key: &str,
        account_id: &str,
        reasoning_effort: Option<&str>,
    ) -> Result<Self, ProviderError> {
        let mut config = ProviderConfig::openai_codex(&endpoint, model, api_key, account_id);
        if let Some(effort) = reasoning_effort {
            config = config.with_reasoning_effort(effort);
        }
        Ok(Self {
            parser: OpenAiCodexAdapter::new(config)?,
            endpoint,
            api_key: api_key.into(),
            max_output_tokens: super::DEFAULT_MAX_OUTPUT_TOKENS,
            extra_headers: Vec::new(),
            conversation_key: None,
            conversation_header: None,
            store_responses: false,
        })
    }

    pub(super) fn set_store_responses(&mut self, store: bool) {
        self.store_responses = store;
    }

    pub(super) fn set_conversation_key(&mut self, key: String) {
        self.conversation_key = Some(key);
    }

    pub(super) fn set_conversation_header(&mut self, header: &'static str) {
        self.conversation_header = Some(header);
    }

    pub(super) fn fork_conversation(&self) -> Option<Self> {
        let mut parser = self.parser.fork_conversation()?;
        parser.clear_session_id();
        Some(Self {
            parser,
            endpoint: self.endpoint.clone(),
            api_key: self.api_key.clone(),
            max_output_tokens: self.max_output_tokens,
            extra_headers: self.extra_headers.clone(),
            conversation_key: Some(super::opencode::new_conversation_id()),
            conversation_header: self.conversation_header,
            store_responses: self.store_responses,
        })
    }

    /// Forks for a `fork_context` subagent, inheriting `conversation_key` so
    /// Turn 1 hits the parent's prompt cache while per-run turn state stays isolated.
    pub(super) fn fork_conversation_for_context(&self) -> Option<Self> {
        let mut parser = self.parser.fork_conversation_for_context()?;
        parser.clear_session_id();
        Some(Self {
            parser,
            endpoint: self.endpoint.clone(),
            api_key: self.api_key.clone(),
            max_output_tokens: self.max_output_tokens,
            extra_headers: self.extra_headers.clone(),
            conversation_key: self.conversation_key.clone(),
            conversation_header: self.conversation_header,
            store_responses: self.store_responses,
        })
    }

    pub(super) fn scope_prompt_cache_key(&self, body: &mut Value) {
        super::scope_prompt_cache_key_field(body, self.conversation_key.as_deref());
    }

    pub(super) fn set_max_output_tokens(&mut self, max_output_tokens: u32) {
        self.max_output_tokens = max_output_tokens.max(1);
    }

    pub(super) fn sensitive_values(&self) -> Vec<String> {
        let mut values = endpoint_sensitive_values(&self.endpoint);
        values.push(self.api_key.clone());
        values
    }

    fn headers(&self) -> Vec<(String, String)> {
        let mut headers = vec![
            ("Authorization".into(), format!("Bearer {}", self.api_key)),
            ("accept".into(), "text/event-stream".into()),
            ("content-type".into(), "application/json".into()),
        ];
        if let (Some(header), Some(conv)) = (self.conversation_header, &self.conversation_key) {
            headers.push((header.into(), conv.clone()));
        }
        headers.extend(self.extra_headers.iter().cloned());
        headers
    }

    pub(super) fn request(&self, messages: &[ProviderMessage], tools: &[Value]) -> HttpRequest {
        let mut body = self.parser.request_body(messages, tools);
        body["max_output_tokens"] = Value::from(self.max_output_tokens);
        if self.store_responses {
            body["store"] = Value::Bool(true);
        }
        self.scope_prompt_cache_key(&mut body);
        HttpRequest {
            url: self.endpoint.clone(),
            headers: self.headers(),
            body: body.to_string(),
        }
    }

    pub(super) fn prepare(
        &self,
        owner: &dyn ProviderAdapter,
        messages: &[ProviderMessage],
        tools: &[Value],
    ) -> Result<PreparedProviderRequest, ProviderError> {
        super::normalize_messages(messages)?;
        let (mut body, stable_prefixes) = self.parser.request_body_with_prefixes(messages, tools);
        body["max_output_tokens"] = Value::from(self.max_output_tokens);
        if self.store_responses {
            body["store"] = Value::Bool(true);
        }
        self.scope_prompt_cache_key(&mut body);
        PreparedProviderRequest::from_http_body_with_prefixes(
            self.endpoint.clone(),
            self.headers(),
            body,
            owner,
            stable_prefixes,
        )
    }

    pub(super) fn prepare_compaction(
        &self,
        owner: &dyn ProviderAdapter,
        messages: &[ProviderMessage],
    ) -> Result<PreparedProviderRequest, ProviderError> {
        super::normalize_messages(messages)?;
        let (mut body, _) = self.parser.request_body_with_prefixes_uncached(messages, &[]);
        body["max_output_tokens"] = Value::from(self.max_output_tokens);
        harden_compaction_body(&mut body, false)?;
        let stable_prefixes = materialize_native_prompt_cache_key(&self.parser, &mut body);
        self.scope_prompt_cache_key(&mut body);
        PreparedProviderRequest::from_http_body_with_prefixes(
            self.endpoint.clone(),
            self.headers(),
            body,
            owner,
            stable_prefixes,
        )
    }
}

pub(super) enum WireAdapter {
    Chat(OpenAiCompatibleAdapter),
    Messages(AnthropicAdapter),
    Responses(ResponsesWire),
}

impl WireAdapter {
    pub(super) fn wire_kind(&self) -> ProviderKind {
        match self {
            Self::Chat(_) => ProviderKind::OpenAiCompatible,
            Self::Messages(_) => ProviderKind::Anthropic,
            Self::Responses(_) => ProviderKind::OpenAiCodex,
        }
    }

    pub(super) fn set_response_cache_scope_id(&mut self, id: u64) {
        match self {
            Self::Chat(adapter) => adapter.set_response_cache_scope_id(id),
            Self::Messages(adapter) => adapter.set_response_cache_scope_id(id),
            Self::Responses(wire) => wire.parser.set_response_cache_scope_id(id),
        }
    }

    pub(super) fn set_max_output_tokens(&mut self, max_output_tokens: u32) {
        match self {
            Self::Chat(adapter) => adapter.config.max_output_tokens = max_output_tokens.max(1),
            Self::Messages(adapter) => adapter.config.max_output_tokens = max_output_tokens.max(1),
            Self::Responses(wire) => wire.set_max_output_tokens(max_output_tokens),
        }
    }

    pub(super) fn set_system_prompt(&mut self, prompt: String) {
        match self {
            Self::Chat(adapter) => adapter.set_system_prompt(prompt),
            Self::Messages(adapter) => adapter.set_system_prompt(prompt),
            Self::Responses(wire) => wire.parser.set_system_prompt(prompt),
        }
    }

    pub(super) fn set_session_id(&mut self, session_id: String) {
        match self {
            Self::Chat(adapter) => adapter.set_session_id(&session_id),
            Self::Responses(wire) => wire.set_conversation_key(session_id),
            Self::Messages(_) => {}
        }
    }

    pub(super) fn push_extra_header(&mut self, name: &str, value: &str) {
        match self {
            Self::Chat(adapter) => adapter.config.push_extra_header(name, value),
            Self::Messages(adapter) => adapter.config.push_extra_header(name, value),
            Self::Responses(wire) => wire.extra_headers.push((name.into(), value.into())),
        }
    }

    pub(super) fn fork_conversation(&self) -> Option<Self> {
        match self {
            Self::Chat(adapter) => adapter.fork_conversation().map(Self::Chat),
            Self::Messages(adapter) => adapter.fork_conversation().map(Self::Messages),
            Self::Responses(wire) => wire.fork_conversation().map(Self::Responses),
        }
    }

    pub(super) fn fork_conversation_for_context(&self) -> Option<Self> {
        match self {
            Self::Chat(adapter) => adapter.fork_conversation_for_context().map(Self::Chat),
            Self::Messages(adapter) => adapter.fork_conversation_for_context().map(Self::Messages),
            Self::Responses(wire) => wire.fork_conversation_for_context().map(Self::Responses),
        }
    }

    pub(super) fn capabilities(&self) -> ProviderCapabilities {
        match self {
            Self::Chat(adapter) => adapter.capabilities(),
            Self::Messages(adapter) => adapter.capabilities(),
            Self::Responses(wire) => wire.parser.capabilities(),
        }
    }

    pub(super) fn closing_tool_choice(&self) -> Option<Value> {
        match self {
            Self::Chat(adapter) => adapter.closing_tool_choice(),
            Self::Messages(adapter) => adapter.closing_tool_choice(),
            Self::Responses(wire) => wire.parser.closing_tool_choice(),
        }
    }

    pub(super) fn materialize_prompt_cache_intent(&self, body: &mut Value) {
        match self {
            Self::Chat(adapter) => adapter.materialize_prompt_cache_intent(body),
            Self::Messages(adapter) => adapter.materialize_prompt_cache_intent(body),
            Self::Responses(wire) => {
                wire.parser.materialize_prompt_cache_intent(body);
                wire.scope_prompt_cache_key(body);
            }
        }
    }

    pub(super) fn response_cache_scope_id(&self) -> Option<u64> {
        match self {
            Self::Chat(adapter) => adapter.response_cache_scope_id(),
            Self::Messages(adapter) => adapter.response_cache_scope_id(),
            Self::Responses(wire) => wire.parser.response_cache_scope_id(),
        }
    }

    pub(super) fn reasoning_scope_fingerprint(&self) -> u64 {
        match self {
            Self::Chat(adapter) => adapter.reasoning_scope_fingerprint(),
            Self::Messages(adapter) => adapter.reasoning_scope_fingerprint(),
            Self::Responses(wire) => wire.parser.reasoning_scope_fingerprint(),
        }
    }

    pub(super) fn system_prompt_for_budget(&self) -> Option<&str> {
        match self {
            Self::Chat(adapter) => adapter.system_prompt_for_budget(),
            Self::Messages(adapter) => adapter.system_prompt_for_budget(),
            Self::Responses(wire) => wire.parser.system_prompt_for_budget(),
        }
    }

    pub(super) fn sensitive_values(&self) -> Vec<String> {
        match self {
            Self::Chat(adapter) => adapter.sensitive_values(),
            Self::Messages(adapter) => adapter.sensitive_values(),
            Self::Responses(wire) => wire.sensitive_values(),
        }
    }

    pub(super) fn build_request(&self, prompt: &str) -> HttpRequest {
        match self {
            Self::Chat(adapter) => adapter.build_request(prompt),
            Self::Messages(adapter) => adapter.build_request(prompt),
            Self::Responses(wire) => wire.request(&[ProviderMessage::user(prompt)], &[]),
        }
    }

    pub(super) fn build_messages_request(&self, messages: &[ProviderMessage]) -> HttpRequest {
        match self {
            Self::Chat(adapter) => adapter.build_messages_request(messages),
            Self::Messages(adapter) => adapter.build_messages_request(messages),
            Self::Responses(wire) => wire.request(messages, &[]),
        }
    }

    pub(super) fn build_messages_request_with_tools(
        &self,
        messages: &[ProviderMessage],
        tools: &[Value],
    ) -> HttpRequest {
        match self {
            Self::Chat(adapter) => adapter.build_messages_request_with_tools(messages, tools),
            Self::Messages(adapter) => adapter.build_messages_request_with_tools(messages, tools),
            Self::Responses(wire) => wire.request(messages, tools),
        }
    }

    /// `owner` is the adapter that fronts this wire; the Responses arm uses it
    /// for the request identity (sensitive values, cache keys).
    pub(super) fn prepare_messages_request_with_tools_checked(
        &self,
        owner: &dyn ProviderAdapter,
        messages: &[ProviderMessage],
        tools: &[Value],
    ) -> Result<PreparedProviderRequest, ProviderError> {
        match self {
            Self::Chat(adapter) => {
                adapter.prepare_messages_request_with_tools_checked(messages, tools)
            }
            Self::Messages(adapter) => {
                adapter.prepare_messages_request_with_tools_checked(messages, tools)
            }
            Self::Responses(wire) => wire.prepare(owner, messages, tools),
        }
    }

    pub(super) fn prepare_compaction_request_checked(
        &self,
        owner: &dyn ProviderAdapter,
        messages: &[ProviderMessage],
    ) -> Result<PreparedProviderRequest, ProviderError> {
        match self {
            Self::Chat(adapter) => adapter.prepare_compaction_request_checked(messages),
            Self::Messages(adapter) => adapter.prepare_compaction_request_checked(messages),
            Self::Responses(wire) => wire.prepare_compaction(owner, messages),
        }
    }

    pub(super) fn parse_event(&self, value: &Value) -> Result<Vec<ProviderEvent>, ProviderError> {
        match self {
            Self::Chat(adapter) => adapter.parse_event(value),
            Self::Messages(adapter) => adapter.parse_event(value),
            Self::Responses(wire) => wire.parser.parse_event(value),
        }
    }

    pub(super) fn parse_hot_event(&self, payload: &str) -> Option<Vec<ProviderEvent>> {
        match self {
            Self::Chat(adapter) => adapter.parse_hot_event(payload),
            Self::Messages(adapter) => adapter.parse_hot_event(payload),
            Self::Responses(wire) => wire.parser.parse_hot_event(payload),
        }
    }
}

/// Forwards the common `ProviderAdapter` metadata and streaming hooks to a
/// `WireAdapter` or inner `OpenAiCompatibleAdapter` field.
macro_rules! delegate_wire_adapter {
    ($field:ident) => {
        fn capabilities(&self) -> ProviderCapabilities {
            self.$field.capabilities()
        }

        fn closing_tool_choice(&self) -> Option<Value> {
            self.$field.closing_tool_choice()
        }

        fn materialize_prompt_cache_intent(&self, body: &mut Value) {
            self.$field.materialize_prompt_cache_intent(body);
        }

        fn response_cache_scope_id(&self) -> Option<u64> {
            self.$field.response_cache_scope_id()
        }

        fn reasoning_scope_fingerprint(&self) -> u64 {
            self.$field.reasoning_scope_fingerprint()
        }

        fn system_prompt_for_budget(&self) -> Option<&str> {
            self.$field.system_prompt_for_budget()
        }

        fn sensitive_values(&self) -> Vec<String> {
            self.$field.sensitive_values()
        }

        fn parse_event(&self, value: &Value) -> Result<Vec<ProviderEvent>, ProviderError> {
            self.$field.parse_event(value)
        }

        fn parse_hot_event(&self, payload: &str) -> Option<Vec<ProviderEvent>> {
            self.$field.parse_hot_event(payload)
        }
    };
}

pub(super) use delegate_wire_adapter;
