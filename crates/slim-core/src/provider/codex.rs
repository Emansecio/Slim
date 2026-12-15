use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use super::{
    canonical_json_hash, endpoint_sensitive_values, harden_compaction_body,
    materialize_native_prompt_cache_key, normalize_messages, sync_prefix_cache, Fnv1a64,
    HttpRequest, PreparedProviderRequest, ProviderAdapter, ProviderAuth, ProviderCapabilities,
    ProviderConfig, ProviderContentBlock, ProviderError, ProviderEvent, ProviderKind,
    ProviderMessage, ProviderRequestFingerprints, ResponsesReasoning, UsageBreakdown,
};

struct CachedCodexInput {
    fp: u64,
    items: Vec<Value>,
}

fn codex_input_fingerprint(
    adapter: &OpenAiCodexAdapter,
    is_first: bool,
    message: &ProviderMessage,
) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    u8::from(is_first).hash(&mut h);
    message.role.hash(&mut h);
    message.content.hash(&mut h);
    message.tool_call_id.hash(&mut h);
    message.content_blocks.len().hash(&mut h);
    for block in &message.content_blocks {
        match block {
            ProviderContentBlock::Text(t) => {
                1u8.hash(&mut h);
                t.hash(&mut h);
            }
            ProviderContentBlock::Image { media_type, data } => {
                2u8.hash(&mut h);
                media_type.hash(&mut h);
                data.hash(&mut h);
            }
            ProviderContentBlock::Audio { media_type, data } => {
                3u8.hash(&mut h);
                media_type.hash(&mut h);
                data.hash(&mut h);
            }
            ProviderContentBlock::File { media_type, data } => {
                4u8.hash(&mut h);
                media_type.hash(&mut h);
                data.hash(&mut h);
            }
            ProviderContentBlock::Unsupported { kind } => {
                5u8.hash(&mut h);
                kind.hash(&mut h);
            }
        }
    }
    message.tool_calls.len().hash(&mut h);
    for call in &message.tool_calls {
        call.id.hash(&mut h);
        call.name.hash(&mut h);
        call.arguments.hash(&mut h);
    }
    if message.role == "assistant" {
        let mut count = 0u64;
        for state in message
            .responses_reasoning
            .iter()
            .filter(|state| state.binding.is_none() && state.belongs_to(adapter))
        {
            count += 1;
            let mut jh = Fnv1a64::new();
            canonical_json_hash(&state.item, &mut jh);
            jh.finish().hash(&mut h);
        }
        count.hash(&mut h);
    }
    h.finish()
}

pub struct OpenAiCodexAdapter {
    config: ProviderConfig,
    fast_mode: bool,
    session_id: Option<String>,
    tools_cache: Mutex<Option<(u64, Vec<Value>)>>,
    wire_prefix_cache: Mutex<Vec<Arc<CachedCodexInput>>>,
}

impl OpenAiCodexAdapter {
    pub fn new(mut config: ProviderConfig) -> Result<Self, ProviderError> {
        if config.kind != ProviderKind::OpenAiCodex {
            return Err(ProviderError::InvalidResponse {
                message: "provider kind mismatch".into(),
            });
        }
        if let Some(id) = normalize_codex_model_id(&config.model) {
            config.model = id.into();
        }
        // A live slug the bundled catalog does not know has no ladder to
        // validate against; the backend answers for it.
        if let (Some(model), Some(effort)) =
            (codex_model(&config.model), config.reasoning_effort())
        {
            if !model.reasoning_levels.contains(&effort) {
                return Err(ProviderError::InvalidResponse {
                    message: "unsupported Codex reasoning effort for this model".into(),
                });
            }
        }
        match config.auth() {
            ProviderAuth::OAuth {
                account_id: Some(account_id),
                ..
            } if !account_id.is_empty() => Ok(Self {
                config,
                fast_mode: false,
                session_id: None,
                tools_cache: Mutex::new(None),
                wire_prefix_cache: Mutex::new(Vec::new()),
            }),
            _ => Err(ProviderError::InvalidResponse {
                message: "Codex OAuth requires a ChatGPT account id".into(),
            }),
        }
    }

    pub fn with_response_cache_scope_id(mut self, id: u64) -> Self {
        self.config.response_cache_scope_id = id;
        self
    }

    pub fn set_response_cache_scope_id(&mut self, id: u64) {
        self.config.response_cache_scope_id = id;
        self.wire_prefix_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// Codex Fast uses the priority service tier; Normal leaves backend defaults intact.
    pub fn with_fast_mode(mut self, enabled: bool) -> Self {
        self.fast_mode = enabled;
        self
    }

    /// Scopes `prompt_cache_key` and `session-id` to one conversation so
    /// concurrent sessions / swarm workers do not evict each other's cache.
    pub fn with_session_id(mut self, session_id: &str) -> Self {
        let trimmed = session_id.trim();
        if !trimmed.is_empty() {
            self.session_id = Some(trimmed.to_owned());
        }
        self
    }

    /// Clears the per-session ID so an outer `ResponsesWire` wrapper controls scoping alone.
    pub(super) fn clear_session_id(&mut self) {
        self.session_id = None;
    }

    fn scope_prompt_cache_key(&self, body: &mut Value) {
        let Some(session_id) = self.session_id.as_deref() else {
            return;
        };
        if let Some(key) = body.get("prompt_cache_key").and_then(Value::as_str) {
            body["prompt_cache_key"] =
                Value::String(super::scope_prompt_cache_key_bounded(key, session_id));
        }
    }

    pub(crate) fn set_system_prompt(&mut self, prompt: impl Into<String>) {
        self.config.system_prompt_override = Some(prompt.into());
    }

    fn headers(&self) -> Vec<(String, String)> {
        let ProviderAuth::OAuth {
            access_token,
            account_id: Some(account_id),
        } = self.config.auth()
        else {
            unreachable!("validated by constructor")
        };
        vec![
            ("Authorization".into(), format!("Bearer {access_token}")),
            ("chatgpt-account-id".into(), account_id.clone()),
            ("originator".into(), "slim".into()),
            ("User-Agent".into(), "slim/0.1.0".into()),
            ("OpenAI-Beta".into(), "responses=experimental".into()),
            ("accept".into(), "text/event-stream".into()),
            ("content-type".into(), "application/json".into()),
        ]
    }

    /// The Codex backend routes prompt-cache reuse by session: without
    /// `session-id` it served no cached tokens even for byte-identical
    /// prefixes. The prompt cache key already names that stable prefix.
    fn headers_for(&self, body: &Value) -> Vec<(String, String)> {
        let mut headers = self.headers();
        if let Some(key) = body.get("prompt_cache_key").and_then(Value::as_str) {
            headers.push(("session-id".into(), key.into()));
            headers.push(("x-client-request-id".into(), key.into()));
        }
        headers
    }

    fn request(&self, messages: &[ProviderMessage], tools: &[Value]) -> HttpRequest {
        let body = self.request_body(messages, tools);
        HttpRequest {
            url: codex_url(&self.config.endpoint),
            headers: self.headers_for(&body),
            body: body.to_string(),
        }
    }

    pub(super) fn request_body(&self, messages: &[ProviderMessage], tools: &[Value]) -> Value {
        self.request_body_with_prefixes(messages, tools).0
    }

    fn build_cached_input(&self, is_first: bool, message: &ProviderMessage, fp: u64) -> CachedCodexInput {
        let mut items = Vec::with_capacity(1 + message.tool_calls.len() + message.responses_reasoning.len());
        items.extend(
            message
                .responses_reasoning
                .iter()
                .filter(|state| {
                    message.role == "assistant"
                        && state.binding.is_none()
                        && state.belongs_to(self)
                })
                .map(|state| state.item.clone()),
        );
        if message.role == "tool" {
            items.push(json!({
                "type": "function_call_output",
                "call_id": message
                    .tool_call_id
                    .as_deref()
                    .map(super::openai_responses_tool_call_id),
                "output": if message.content_blocks.is_empty() {
                    Value::String(message.content.clone())
                } else {
                    Value::Array(codex_content(message, false))
                },
            }));
            return CachedCodexInput { fp, items };
        }
        let omit_empty_assistant = message.role == "assistant"
            && !message.tool_calls.is_empty()
            && message.content.is_empty()
            && message.content_blocks.is_empty();
        if !omit_empty_assistant {
            items.push(json!({
                "role": message.role,
                "content": codex_content(message, is_first),
            }));
        }
        for call in &message.tool_calls {
            items.push(json!({
                "type": "function_call",
                "call_id": super::openai_responses_tool_call_id(&call.id),
                "name": call.name,
                "arguments": call.arguments,
            }));
        }
        CachedCodexInput { fp, items }
    }

    pub(super) fn request_body_with_prefixes(
        &self,
        messages: &[ProviderMessage],
        tools: &[Value],
    ) -> (Value, Option<ProviderRequestFingerprints>) {
        self.request_body_with_prefixes_inner(messages, tools, true)
    }

    pub(super) fn request_body_with_prefixes_uncached(
        &self,
        messages: &[ProviderMessage],
        tools: &[Value],
    ) -> (Value, Option<ProviderRequestFingerprints>) {
        self.request_body_with_prefixes_inner(messages, tools, false)
    }

    fn request_body_with_prefixes_inner(
        &self,
        messages: &[ProviderMessage],
        tools: &[Value],
        use_prefix_cache: bool,
    ) -> (Value, Option<ProviderRequestFingerprints>) {
        let input = if !use_prefix_cache {
            let mut items = Vec::with_capacity(messages.len());
            for (index, message) in messages.iter().enumerate() {
                items.extend(self.build_cached_input(index == 0, message, 0).items);
            }
            items
        } else {
            let fps: Vec<u64> = messages
                .iter()
                .enumerate()
                .map(|(index, message)| codex_input_fingerprint(self, index == 0, message))
                .collect();
            let snapshot = sync_prefix_cache(
                &self.wire_prefix_cache,
                &fps,
                |entry| entry.fp,
                |idx, fp| self.build_cached_input(idx == 0, &messages[idx], fp),
            );
            let total: usize = snapshot.iter().map(|entry| entry.items.len()).sum();
            let mut items = Vec::with_capacity(total);
            for entry in &snapshot {
                items.extend(entry.items.iter().cloned());
            }
            items
        };
        let tools = self.cached_tool_definitions(tools);
        let mut body = json!({
            "model": self.config.model,
            "store": false,
            "stream": true,
            "instructions": self.config.effective_system_prompt().unwrap_or(""),
            "input": input,
            "include": ["reasoning.encrypted_content"],
            "tool_choice": "auto",
            "parallel_tool_calls": true,
            "tools": tools,
        });
        let mut reasoning = json!({ "summary": "auto" });
        if let Some(effort) = self.config.reasoning_effort.as_deref() {
            reasoning["effort"] = json!(effort);
        }
        body["reasoning"] = reasoning;
        let lower_model = self.config.model.to_ascii_lowercase();
        if codex_model(&self.config.model).is_some()
            || self.config.endpoint.contains("chatgpt.com")
            || lower_model.starts_with("gpt-5")
            || lower_model.starts_with("gpt-6")
        {
            body["text"] = json!({"verbosity": "low"});
        }
        if super::is_official_openai_endpoint(&self.config.endpoint) {
            body["prompt_cache_retention"] = json!("24h");
        }
        if self.fast_mode {
            body["service_tier"] = json!("priority");
        }
        let stable_prefixes = materialize_native_prompt_cache_key(self, &mut body);
        self.scope_prompt_cache_key(&mut body);
        (body, stable_prefixes)
    }

    fn cached_tool_definitions(&self, tools: &[Value]) -> Vec<Value> {
        if tools.is_empty() {
            return Vec::new();
        }
        let fp = super::anthropic_tools_fingerprint(tools, false);
        {
            let guard = self.tools_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((cached_fp, cached_defs)) = guard.as_ref() {
                if *cached_fp == fp && cached_defs.len() == tools.len() {
                    return cached_defs.clone();
                }
            }
        }
        let defs = tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "name": tool.get("name").cloned().unwrap_or(Value::Null),
                    "description": tool.get("description").cloned().unwrap_or(Value::Null),
                    "parameters": tool.get("input_schema").cloned().unwrap_or_else(|| json!({"type":"object"})),
                    // Keep native optional arguments optional. Responses may
                    // otherwise normalize them into required schema fields.
                    "strict": false,
                })
            })
            .collect::<Vec<_>>();
        *self.tools_cache.lock().unwrap_or_else(|e| e.into_inner()) = Some((fp, defs.clone()));
        defs
    }
}

fn codex_content(message: &ProviderMessage, split_snapshot: bool) -> Vec<Value> {
    let text_type = if message.role == "assistant" {
        "output_text"
    } else {
        "input_text"
    };
    let mut content = Vec::new();
    if !message.content.is_empty() {
        if split_snapshot && message.role == "user" {
            if let Some((snapshot, user_and_dynamic)) =
                super::split_shared_workspace_snapshot(&message.content)
            {
                content.push(json!({"type": text_type, "text": snapshot}));
                content.push(json!({"type": text_type, "text": user_and_dynamic}));
            } else {
                content.push(json!({"type": text_type, "text": message.content}));
            }
        } else {
            content.push(json!({"type": text_type, "text": message.content}));
        }
    }
    for block in &message.content_blocks {
        match block {
            ProviderContentBlock::Text(text) => {
                content.push(json!({"type": text_type, "text": text}));
            }
            ProviderContentBlock::Image { media_type, data } if message.role != "assistant" => {
                content.push(json!({
                    "type": "input_image",
                    "image_url": format!("data:{media_type};base64,{data}"),
                }));
            }
            ProviderContentBlock::Image { .. } => content.push(json!({
                "type": text_type,
                "text": "[assistant image omitted]",
            })),
            ProviderContentBlock::Audio { media_type, data } => content.push(json!({
                "type": text_type,
                "text": format!("[audio omitted: {media_type}; base64-bytes={}]", data.len()),
            })),
            ProviderContentBlock::File { media_type, data } => content.push(json!({
                "type": text_type,
                "text": format!("[file omitted: {media_type}; base64-bytes={}]", data.len()),
            })),
            ProviderContentBlock::Unsupported { kind } => content.push(json!({
                "type": text_type,
                "text": format!("[unsupported content omitted: {kind}]"),
            })),
        }
    }
    if content.is_empty() {
        content.push(json!({"type": text_type, "text": ""}));
    }
    content
}

/// Hot streaming deltas on the Responses wire: visible text, reasoning summary
/// text, and function call argument deltas (the vast majority of SSE frames).
#[derive(serde::Deserialize)]
struct ResponsesHotEvent {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    delta: Option<String>,
    #[serde(default)]
    output_index: Option<u32>,
}

impl ProviderAdapter for OpenAiCodexAdapter {
    fn kind(&self) -> ProviderKind {
        ProviderKind::OpenAiCodex
    }

    fn accepts_tool_result_images(&self) -> bool {
        true
    }

    fn model(&self) -> &str {
        &self.config.model
    }

    fn reasoning_classification(&self) -> Option<crate::ReasoningClassification> {
        Some(crate::ReasoningClassification::Summary)
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            supports_prompt_cache_key: true,
            supports_cache_ttl: super::is_official_openai_endpoint(&self.config.endpoint),
            reports_cache_read_tokens: true,
            reports_cache_write_tokens: true,
            ..ProviderCapabilities::default()
        }
    }

    fn closing_tool_choice(&self) -> Option<Value> {
        Some(json!("none"))
    }

    fn compaction_low_effort(&self) -> Option<&'static str> {
        let supported = codex_model(&self.config.model)
            .map_or_else(
                || self.config.reasoning_effort.is_some(),
                |model| model.reasoning_levels.contains(&"low"),
            );
        supported.then_some("low")
    }

    fn with_adaptive_reasoning_effort(
        &self,
        request: PreparedProviderRequest,
        effort: &str,
    ) -> PreparedProviderRequest {
        super::lower_request_reasoning_effort(self, request, effort)
    }

    fn fast_compaction_model(&self) -> Option<(&'static str, u64)> {
        matches!(self.config.model.as_str(), "gpt-5.6-sol" | "gpt-5.6-terra")
            .then_some(("gpt-5.6-luna", CODEX_BUNDLED_CONTEXT_WINDOW))
    }

    fn materialize_prompt_cache_intent(&self, body: &mut Value) {
        materialize_native_prompt_cache_key(self, body);
        self.scope_prompt_cache_key(body);
    }

    /// The Codex backend pins a turn to the server that holds its cache with
    /// this token, as the Codex CLI replays it within each turn.
    fn turn_state_header(&self) -> Option<&'static str> {
        Some("x-codex-turn-state")
    }

    fn fork_conversation(&self) -> Option<Self> {
        Some(Self {
            config: self.config.clone(),
            fast_mode: self.fast_mode,
            session_id: Some(super::opencode::new_conversation_id()),
            tools_cache: Mutex::new(None),
            wire_prefix_cache: Mutex::new(Vec::new()),
        })
    }

    fn response_cache_scope_id(&self) -> Option<u64> {
        Some(self.config.response_cache_scope_id())
    }

    fn reasoning_scope_fingerprint(&self) -> u64 {
        super::provider_reasoning_scope_fingerprint(
            ProviderKind::OpenAiCodex,
            &self.config.endpoint,
            &self.config.auth,
            &self.config.model,
        )
    }

    fn system_prompt_for_budget(&self) -> Option<&str> {
        self.config.effective_system_prompt()
    }

    fn request_envelope_upper_bound_chars(&self) -> Option<u64> {
        Some(1_024)
    }

    fn sensitive_values(&self) -> Vec<String> {
        endpoint_sensitive_values(&self.config.endpoint)
    }

    fn build_request(&self, prompt: &str) -> HttpRequest {
        self.request(&[ProviderMessage::user(prompt)], &[])
    }

    fn build_messages_request(&self, messages: &[ProviderMessage]) -> HttpRequest {
        self.request(messages, &[])
    }

    fn build_messages_request_with_tools(
        &self,
        messages: &[ProviderMessage],
        tools: &[Value],
    ) -> HttpRequest {
        self.request(messages, tools)
    }

    fn prepare_messages_request_with_tools_checked(
        &self,
        messages: &[ProviderMessage],
        tools: &[Value],
    ) -> Result<PreparedProviderRequest, ProviderError> {
        normalize_messages(messages)?;
        let (body, stable_prefixes) = self.request_body_with_prefixes(messages, tools);
        PreparedProviderRequest::from_http_body_with_prefixes(
            codex_url(&self.config.endpoint),
            self.headers_for(&body),
            body,
            self,
            stable_prefixes,
        )
    }

    fn prepare_compaction_request_checked(
        &self,
        messages: &[ProviderMessage],
    ) -> Result<PreparedProviderRequest, ProviderError> {
        normalize_messages(messages)?;
        let (mut body, _) = self.request_body_with_prefixes_uncached(messages, &[]);
        harden_compaction_body(&mut body, false)?;
        let stable_prefixes = materialize_native_prompt_cache_key(self, &mut body);
        self.scope_prompt_cache_key(&mut body);
        PreparedProviderRequest::from_http_body_with_prefixes(
            codex_url(&self.config.endpoint),
            self.headers_for(&body),
            body,
            self,
            stable_prefixes,
        )
    }

    fn parse_hot_event(&self, payload: &str) -> Option<Vec<ProviderEvent>> {
        let super::HotObject(hot) =
            serde_json::from_str::<super::HotObject<ResponsesHotEvent>>(payload).ok()?;
        match hot.kind.as_str() {
            "response.output_text.delta" => {
                Some(hot.delta.map(ProviderEvent::TextDelta).into_iter().collect())
            }
            "response.reasoning_summary_text.delta" => Some(
                hot.delta
                    .map(ProviderEvent::ReasoningDelta)
                    .into_iter()
                    .collect(),
            ),
            "response.function_call_arguments.delta" => {
                let index = hot.output_index?;
                let arguments = hot.delta?;
                Some(vec![ProviderEvent::ToolCallDelta {
                    index: Some(index),
                    id: None,
                    name: None,
                    arguments,
                }])
            }
            _ => None,
        }
    }

    fn parse_event(&self, value: &Value) -> Result<Vec<ProviderEvent>, ProviderError> {
        let event_type = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let events = match event_type {
            "response.output_text.delta" => value
                .get("delta")
                .and_then(Value::as_str)
                .map(|text| vec![ProviderEvent::TextDelta(text.into())])
                .unwrap_or_default(),
            "response.reasoning_summary_text.delta" => value
                .get("delta")
                .and_then(Value::as_str)
                .map(|text| vec![ProviderEvent::ReasoningDelta(text.into())])
                .unwrap_or_default(),
            // Each summary part after the first opens a paragraph of its own;
            // its `**title**` would otherwise run into the previous sentence.
            "response.reasoning_summary_part.added" => {
                if value
                    .get("summary_index")
                    .and_then(Value::as_u64)
                    .is_some_and(|index| index > 0)
                {
                    vec![ProviderEvent::ReasoningDelta("\n\n".into())]
                } else {
                    Vec::new()
                }
            }
            "response.output_item.added" => {
                let item = value.get("item").unwrap_or(&Value::Null);
                if item.get("type").and_then(Value::as_str) == Some("function_call") {
                    let index = required_tool_index(value.get("output_index"))?;
                    let id = item
                        .get("call_id")
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty())
                        .ok_or(ProviderError::MalformedToolCall)?;
                    let name = item
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|name| !name.is_empty())
                        .ok_or(ProviderError::MalformedToolCall)?;
                    let arguments = match item.get("arguments") {
                        Some(arguments) => arguments
                            .as_str()
                            .ok_or(ProviderError::MalformedToolCall)?
                            .to_owned(),
                        None => String::new(),
                    };
                    vec![ProviderEvent::ToolCallDelta {
                        index: Some(index),
                        id: Some(id.into()),
                        name: Some(name.into()),
                        arguments,
                    }]
                } else if item.get("type").and_then(Value::as_str) == Some("reasoning") {
                    vec![ProviderEvent::ReasoningStarted]
                } else {
                    Vec::new()
                }
            }
            "response.function_call_arguments.delta" => vec![ProviderEvent::ToolCallDelta {
                index: Some(required_tool_index(value.get("output_index"))?),
                id: None,
                name: None,
                arguments: value
                    .get("delta")
                    .and_then(Value::as_str)
                    .ok_or(ProviderError::MalformedToolCall)?
                    .to_owned(),
            }],
            "response.output_item.done" => {
                let item = value.get("item").unwrap_or(&Value::Null);
                if item.get("type").and_then(Value::as_str) == Some("function_call") {
                    let index = required_tool_index(value.get("output_index"))?;
                    let id = item
                        .get("call_id")
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty())
                        .ok_or(ProviderError::MalformedToolCall)?;
                    let name = item
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|name| !name.is_empty())
                        .ok_or(ProviderError::MalformedToolCall)?;
                    let arguments = item
                        .get("arguments")
                        .and_then(Value::as_str)
                        .ok_or(ProviderError::MalformedToolCall)?;
                    vec![ProviderEvent::ToolCallComplete {
                        index,
                        id: id.into(),
                        name: name.into(),
                        arguments: arguments.into(),
                    }]
                } else if item.get("type").and_then(Value::as_str) == Some("reasoning") {
                    let mut events = vec![ProviderEvent::ReasoningEnded];
                    if item
                        .get("encrypted_content")
                        .and_then(Value::as_str)
                        .is_some_and(|content| !content.is_empty())
                    {
                        events.push(ProviderEvent::ResponsesReasoning(
                            ResponsesReasoning::responses_item(
                                self.config.response_cache_scope_id(),
                                self.config.model.clone(),
                                item.clone(),
                            )
                            .with_provenance(self.reasoning_scope_fingerprint()),
                        ));
                    }
                    events
                } else {
                    Vec::new()
                }
            }
            "response.completed" | "response.incomplete" => {
                let usage = value
                    .get("response")
                    .and_then(|response| response.get("usage"));
                let mut events = Vec::new();
                if let Some(usage) = usage.filter(|usage| !usage.is_null()) {
                    let input_tokens = usage.get("input_tokens").and_then(Value::as_u64);
                    let output_tokens = usage.get("output_tokens").and_then(Value::as_u64);
                    let cache_read_tokens = usage
                        .pointer("/input_tokens_details/cached_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let cache_write_tokens = usage
                        .pointer("/input_tokens_details/cache_write_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let reasoning_tokens = usage
                        .pointer("/output_tokens_details/reasoning_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    if input_tokens.is_some()
                        || output_tokens.is_some()
                        || cache_read_tokens > 0
                        || cache_write_tokens > 0
                    {
                        let cached_input_tokens = cache_read_tokens
                            .checked_add(cache_write_tokens)
                            .ok_or_else(|| ProviderError::InvalidResponse {
                                message: "Codex cached input overflowed u64".into(),
                            })?;
                        let uncached_input_tokens = input_tokens
                            .map(|tokens| {
                                tokens.checked_sub(cached_input_tokens).ok_or_else(|| {
                                    ProviderError::InvalidResponse {
                                        message: "Codex cached input exceeded total input".into(),
                                    }
                                })
                            })
                            .transpose()?
                            .unwrap_or(0);
                        events.push(ProviderEvent::UsageBreakdown {
                            usage: UsageBreakdown {
                                uncached_input_tokens,
                                cache_write_tokens,
                                cache_read_tokens,
                                output_tokens: output_tokens.unwrap_or(0),
                                reasoning_tokens,
                                usage_unknown: input_tokens.is_none() || output_tokens.is_none(),
                            },
                        });
                    }
                    match (input_tokens, output_tokens) {
                        (Some(input_tokens), Some(output_tokens)) => {
                            events.push(ProviderEvent::Usage {
                                input_tokens,
                                output_tokens,
                            });
                        }
                        (Some(input_tokens), None) => {
                            events.push(ProviderEvent::UsagePartial {
                                input_tokens,
                                output_tokens: 0,
                                input_complete: true,
                                output_complete: false,
                            });
                        }
                        (None, Some(output_tokens)) => {
                            events.push(ProviderEvent::UsagePartial {
                                input_tokens: 0,
                                output_tokens,
                                input_complete: false,
                                output_complete: true,
                            });
                        }
                        (None, None) => {}
                    }
                }
                let reason = if event_type == "response.incomplete" {
                    value
                        .pointer("/response/incomplete_details/reason")
                        .and_then(Value::as_str)
                        .unwrap_or("incomplete")
                } else {
                    if let Some(id) = value
                        .pointer("/response/id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|id| !id.is_empty())
                    {
                        events.push(ProviderEvent::ResponseId(id.to_owned()));
                    }
                    "completed"
                };
                events.push(ProviderEvent::Stopped {
                    reason: reason.into(),
                });
                events
            }
            "error" | "response.failed" => {
                return Err(super::stream_provider_error(value, &self.config));
            }
            _ => Vec::new(),
        };
        Ok(events)
    }
}

fn required_tool_index(value: Option<&Value>) -> Result<u32, ProviderError> {
    optional_tool_index(value)?.ok_or(ProviderError::MalformedToolCall)
}

fn optional_tool_index(value: Option<&Value>) -> Result<Option<u32>, ProviderError> {
    value
        .map(|value| {
            value
                .as_u64()
                .ok_or(ProviderError::MalformedToolCall)
                .and_then(|index| {
                    u32::try_from(index).map_err(|_| ProviderError::MalformedToolCall)
                })
        })
        .transpose()
}

/// Codex CLI bundled `context_window` for Astra and GPT-5.6 Sol/Terra/Luna.
///
/// This is the coding-client catalog value (~272k input). The public API
/// documents 1,050,000; ChatGPT `/backend-api/codex/models` is authoritative
/// per account and `originator` and may return 272k or 872k. The agent-loop
/// default of 32_000 is unrelated and must not be used as model truth.
pub const CODEX_BUNDLED_CONTEXT_WINDOW: u64 = 272_000;

/// Output cap the Codex catalog advertises for every subscription model.
pub const CODEX_MAX_OUTPUT_TOKENS: u32 = 128_000;

/// `client_version` query the Codex backend requires. Slim's crate version is
/// not a Codex CLI version and would yield an empty catalog.
pub const CODEX_CATALOG_CLIENT_VERSION: &str = "0.149.0";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CodexModel {
    pub id: &'static str,
    pub name: &'static str,
    pub context_window: u64,
    pub max_output_tokens: u32,
    /// Efforts the backend advertises for this model (`supported_reasoning_levels`).
    pub reasoning_levels: &'static [&'static str],
}

/// One row of the account's `/codex/models` catalog. The slug, display name and
/// effort ladder are what the model picker shows, so a subscription that gains
/// or retires a model never needs a Slim release.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CodexCatalogEntry {
    pub slug: String,
    pub context_window: u64,
    pub display_name: Option<String>,
    pub reasoning_levels: Vec<String>,
    /// `visibility: hide` rows (`gpt-reserve`, `codex-auto-review`) are served
    /// to internal clients but are not models the user picks.
    pub visible: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CodexCatalogError {
    InvalidSchema,
    DuplicateSlug,
    Oversized,
}

impl std::fmt::Display for CodexCatalogError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::InvalidSchema => "Codex catalog schema is invalid",
            Self::DuplicateSlug => "Codex catalog contains a duplicate model slug",
            Self::Oversized => "Codex catalog exceeds its bound",
        })
    }
}

impl std::error::Error for CodexCatalogError {}

/// Offline fallback for the picker. The live `/codex/models` catalog of the
/// signed-in account replaces it, so this list only has to be right for a
/// first launch without a network round trip.
const CODEX_MODELS: &[CodexModel] = &[
    CodexModel {
        id: "gpt-5.6-sol",
        name: "GPT-5.6 Sol",
        context_window: CODEX_BUNDLED_CONTEXT_WINDOW,
        max_output_tokens: CODEX_MAX_OUTPUT_TOKENS,
        reasoning_levels: &["low", "medium", "high", "xhigh", "max", "ultra"],
    },
    CodexModel {
        id: "gpt-5.6-terra",
        name: "GPT-5.6 Terra",
        context_window: CODEX_BUNDLED_CONTEXT_WINDOW,
        max_output_tokens: CODEX_MAX_OUTPUT_TOKENS,
        reasoning_levels: &["low", "medium", "high", "xhigh", "max", "ultra"],
    },
    CodexModel {
        id: "gpt-5.6-luna",
        name: "GPT-5.6 Luna",
        context_window: CODEX_BUNDLED_CONTEXT_WINDOW,
        max_output_tokens: CODEX_MAX_OUTPUT_TOKENS,
        reasoning_levels: &["low", "medium", "high", "xhigh", "max"],
    },
];

const MAX_CATALOG_BYTES: usize = 1024 * 1024;
const MAX_CATALOG_ENTRIES: usize = 256;
const MAX_SLUG_BYTES: usize = 128;

pub fn codex_models() -> &'static [CodexModel] {
    CODEX_MODELS
}

pub fn normalize_codex_model_id(id: &str) -> Option<&'static str> {
    match id.trim().to_ascii_lowercase().as_str() {
        "sol" | "gpt-5.6-sol" => Some("gpt-5.6-sol"),
        "terra" | "gpt-5.6-terra" => Some("gpt-5.6-terra"),
        "luna" | "gpt-5.6-luna" => Some("gpt-5.6-luna"),
        _ => None,
    }
}


pub fn codex_model(id: &str) -> Option<&'static CodexModel> {
    let slug = normalize_codex_model_id(id)?;
    CODEX_MODELS.iter().find(|model| model.id == slug)
}

pub fn resolve_codex_context_window(model: &str, live: Option<&[CodexCatalogEntry]>) -> u64 {
    let trimmed = model.trim();
    let normalized = normalize_codex_model_id(trimmed);
    if let Some(live) = live {
        if let Some(entry) = live.iter().find(|entry| {
            entry.slug == trimmed
                || entry.slug.eq_ignore_ascii_case(trimmed)
                || normalized.is_some_and(|slug| entry.slug == slug)
        }) {
            return entry.context_window;
        }
    }
    let Some(slug) = normalized else {
        return 32_000;
    };
    codex_model(slug)
        .map(|model| model.context_window)
        .unwrap_or(32_000)
}

pub fn parse_codex_catalog(bytes: &[u8]) -> Result<Vec<CodexCatalogEntry>, CodexCatalogError> {
    if bytes.len() > MAX_CATALOG_BYTES {
        return Err(CodexCatalogError::Oversized);
    }
    let document: Value =
        serde_json::from_slice(bytes).map_err(|_| CodexCatalogError::InvalidSchema)?;
    let models = document
        .get("models")
        .and_then(Value::as_array)
        .ok_or(CodexCatalogError::InvalidSchema)?;
    parse_codex_catalog_entries(models)
}

pub fn parse_codex_catalog_entries(
    models: &[Value],
) -> Result<Vec<CodexCatalogEntry>, CodexCatalogError> {
    if models.len() > MAX_CATALOG_ENTRIES {
        return Err(CodexCatalogError::Oversized);
    }
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    for model in models {
        let slug = model
            .get("slug")
            .and_then(Value::as_str)
            .ok_or(CodexCatalogError::InvalidSchema)?;
        if slug.is_empty() || slug.len() > MAX_SLUG_BYTES || !slug_is_safe(slug) {
            return Err(CodexCatalogError::InvalidSchema);
        }
        // A model the backend serves without stating a window still belongs in
        // the picker: fall back to the bundled coding-client figure.
        let context_window = model
            .get("context_window")
            .and_then(Value::as_u64)
            .or_else(|| model.get("max_context_window").and_then(Value::as_u64))
            .filter(|window| *window > 0)
            .unwrap_or(CODEX_BUNDLED_CONTEXT_WINDOW);
        if !seen.insert(slug) {
            return Err(CodexCatalogError::DuplicateSlug);
        }
        let display_name = model
            .get("display_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty() && name.len() <= MAX_SLUG_BYTES)
            .map(str::to_owned);
        let visible = model
            .get("visibility")
            .and_then(Value::as_str)
            .is_none_or(|visibility| !visibility.eq_ignore_ascii_case("hide"));
        let mut reasoning_levels = Vec::new();
        for level in model
            .get("supported_reasoning_levels")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let effort = level
                .as_str()
                .or_else(|| level.get("effort").and_then(Value::as_str));
            if let Some(effort) = effort.map(str::trim).filter(|effort| !effort.is_empty()) {
                reasoning_levels.push(effort.to_ascii_lowercase());
            }
            if reasoning_levels.len() > MAX_CATALOG_ENTRIES {
                return Err(CodexCatalogError::Oversized);
            }
        }
        reasoning_levels.dedup();
        entries.push(CodexCatalogEntry {
            slug: slug.to_owned(),
            context_window,
            display_name,
            reasoning_levels,
            visible,
        });
    }
    Ok(entries)
}

fn slug_is_safe(slug: &str) -> bool {
    slug.chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.' || ch == '/')
}

/// GET `/codex/models` sibling of the responses URL, with a pinned Codex
/// `client_version` (required by the backend; Slim's own version is rejected).
pub fn codex_models_url(endpoint: &str) -> String {
    let responses = codex_url(endpoint);
    if let Ok(mut url) = reqwest::Url::parse(&responses) {
        let path = url.path().replace("/codex/responses", "/codex/models");
        url.set_path(&path);
        url.query_pairs_mut()
            .append_pair("client_version", CODEX_CATALOG_CLIENT_VERSION);
        return url.to_string();
    }
    let models = responses.replacen("/codex/responses", "/codex/models", 1);
    if models.contains('?') {
        format!("{models}&client_version={CODEX_CATALOG_CLIENT_VERSION}")
    } else {
        format!("{models}?client_version={CODEX_CATALOG_CLIENT_VERSION}")
    }
}

fn codex_url(endpoint: &str) -> String {
    if let Ok(mut url) = reqwest::Url::parse(endpoint) {
        let path = url.path().trim_end_matches('/');
        let path = if path.ends_with("/codex/responses") {
            path.to_owned()
        } else if path.ends_with("/codex") {
            format!("{path}/responses")
        } else {
            format!("{path}/codex/responses")
        };
        url.set_path(&path);
        return url.to_string();
    }

    let split = endpoint.find(['?', '#']).unwrap_or(endpoint.len());
    let (base, suffix) = endpoint.split_at(split);
    let base = base.trim_end_matches('/');
    let path = if base.ends_with("/codex/responses") {
        base.to_owned()
    } else if base.ends_with("/codex") {
        format!("{base}/responses")
    } else {
        format!("{base}/codex/responses")
    };
    format!("{path}{suffix}")
}
