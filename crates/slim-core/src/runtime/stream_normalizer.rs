use super::*;

#[derive(Clone, Debug, Default)]
pub(super) struct BufferedToolCall {
    index: Option<u32>,
    id: Option<String>,
    name: Option<String>,
    arguments: String,
    legacy_seen: bool,
    input_delta_seen: bool,
    malformed: bool,
}

impl BufferedToolCall {
    fn new(index: Option<u32>, id: Option<String>, name: Option<String>) -> Self {
        Self {
            index,
            id,
            name,
            ..Self::default()
        }
    }
}

/// How a provider's tool calls arrive on the wire, computed once from its kind.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Wire {
    Chat,
    Responses,
    Anthropic,
    Vertex,
    /// Kinds that buffer no streamed tool calls.
    Other,
}

impl Wire {
    fn of(kind: ProviderKind) -> Self {
        match kind {
            ProviderKind::OpenAiCompatible
            | ProviderKind::Devin
            | ProviderKind::AntigravityCli
            | ProviderKind::QoderCli => Self::Chat,
            ProviderKind::GoogleVertex => Self::Vertex,
            ProviderKind::OpenAiCodex => Self::Responses,
            ProviderKind::Anthropic => Self::Anthropic,
            _ => Self::Other,
        }
    }

    fn is_openai(self) -> bool {
        matches!(self, Self::Chat | Self::Responses | Self::Vertex)
    }
}

/// The Anthropic thinking blocks of one response, assembled from their
/// fragments into the opaque state the next request sends back.
struct ThinkingAssembly {
    scope_id: u64,
    model: String,
    provenance: u64,
    binding: u64,
    blocks: Vec<(u32, PendingThinking)>,
    broken: bool,
}

#[derive(Default)]
struct PendingThinking {
    redacted_data: Option<String>,
    thinking: String,
    signature: String,
}

impl ThinkingAssembly {
    fn push(&mut self, index: u32, fragment: crate::provider::ThinkingFragment) {
        use crate::provider::ThinkingFragment;
        if self.broken {
            return;
        }
        if let ThinkingFragment::Start { redacted_data } = fragment {
            if self.blocks.iter().any(|(open, _)| *open == index) {
                self.broken = true;
            } else {
                self.blocks.push((
                    index,
                    PendingThinking {
                        redacted_data,
                        ..PendingThinking::default()
                    },
                ));
            }
            return;
        }
        let Some((_, block)) = self.blocks.iter_mut().find(|(open, _)| *open == index) else {
            self.broken = true;
            return;
        };
        match fragment {
            ThinkingFragment::Thinking(text) => block.thinking.push_str(&text),
            ThinkingFragment::Signature(text) => block.signature.push_str(&text),
            ThinkingFragment::Start { .. } => {}
        }
    }

    /// Only whole, signed blocks that open the message go back: anything
    /// else would be rejected, and leaving thinking out stays valid.
    fn into_reasoning(self) -> Vec<crate::provider::ResponsesReasoning> {
        let leading = self
            .blocks
            .iter()
            .enumerate()
            .all(|(position, (index, _))| usize::try_from(*index).ok() == Some(position));
        if self.broken || !leading {
            return Vec::new();
        }
        let mut items = Vec::with_capacity(self.blocks.len());
        for (_, block) in self.blocks {
            let item = match block.redacted_data {
                Some(data) => serde_json::json!({"type": "redacted_thinking", "data": data}),
                None if !block.signature.is_empty() => serde_json::json!({
                    "type": "thinking",
                    "thinking": block.thinking,
                    "signature": block.signature
                }),
                None => return Vec::new(),
            };
            items.push(
                crate::provider::ResponsesReasoning::anthropic_thinking(
                    self.scope_id,
                    self.model.clone(),
                    item,
                    self.binding,
                )
                .with_provenance(self.provenance),
            );
        }
        items
    }
}

/// Precomputed first-byte filter for normalized sensitive values so stream
/// redaction skips substring/prefix scans in O(1) when no secret first byte
/// appears in a chunk or its tail window.
#[derive(Clone)]
pub(crate) struct SecretStreamFilter {
    first_bytes: [bool; 256],
    max_secret_len: usize,
    has_secrets: bool,
}

impl SecretStreamFilter {
    pub(crate) fn new(sensitive_values: &[String]) -> Self {
        let mut first_bytes = [false; 256];
        let mut max_secret_len = 0_usize;
        let mut has_secrets = false;
        for value in sensitive_values {
            if let Some(&first) = value.as_bytes().first() {
                first_bytes[usize::from(first)] = true;
                max_secret_len = max_secret_len.max(value.len());
                has_secrets = true;
            }
        }
        Self {
            first_bytes,
            max_secret_len,
            has_secrets,
        }
    }

    #[inline]
    pub(crate) fn has_secrets(&self) -> bool {
        self.has_secrets
    }

    #[inline]
    pub(crate) fn may_match_slice(&self, bytes: &[u8]) -> bool {
        self.has_secrets
            && bytes
                .iter()
                .any(|&byte| self.first_bytes[usize::from(byte)])
    }
}

/// Order- and duplicate-independent 64-bit fingerprint of the non-empty secret
/// set so callers that already ran `ProviderEventRedactor` over the exact same
/// secrets can skip duplicate stream redaction and tool-argument scanning.
pub(crate) fn sensitive_values_fingerprint(values: &[String]) -> u64 {
    let mut non_empty: Vec<&str> = values
        .iter()
        .map(String::as_str)
        .filter(|value| !value.is_empty())
        .collect();
    non_empty.sort_unstable();
    non_empty.dedup();
    let mut hash: u64 = 0xcbf29ce484222325;
    let mix = |hash: &mut u64, bytes: &[u8]| {
        for &byte in bytes {
            *hash ^= u64::from(byte);
            *hash = hash.wrapping_mul(0x100000001b3);
        }
    };
    mix(&mut hash, &(non_empty.len() as u64).to_le_bytes());
    for value in non_empty {
        mix(&mut hash, &(value.len() as u64).to_le_bytes());
        mix(&mut hash, value.as_bytes());
        mix(&mut hash, b"\0");
    }
    hash
}

/// Converts the raw provider event stream into the runtime ledger, redacting
/// secrets on the fly and buffering streamed tool calls per adapter style.
pub(crate) struct ProviderStreamNormalizer {
    wire: Wire,
    next_seq: u64,
    openai_calls: Vec<BufferedToolCall>,
    anthropic_calls: Vec<BufferedToolCall>,
    last_anthropic_start_index: Option<u32>,
    standalone_calls: Vec<BufferedToolCall>,
    sensitive_values: Vec<String>,
    sensitive_filter: SecretStreamFilter,
    sensitive_values_fp: u64,
    pre_redacted_secrets_fp: Option<u64>,
    text_pending: String,
    reasoning_pending: String,
    reasoning_open: bool,
    reasoning_classification: Option<crate::ReasoningClassification>,
    reasoning_provenance: u64,
    responses_reasoning: Vec<crate::provider::ResponsesReasoning>,
    chat_reasoning: Option<crate::provider::ChatReasoning>,
    thinking: Option<ThinkingAssembly>,
    stopped: bool,
    pub(super) error: Option<ProviderError>,
    stop_reason: Option<String>,
    terminal_usage_seen: bool,
    input_usage_complete_seen: bool,
    output_usage_complete_seen: bool,
    preparing_tool_announced: bool,
    started_at: Instant,
    last_heartbeat_at: Option<Instant>,
    last_preparing_detail: Option<String>,
    saw_visible_output: bool,
}

/// Minimum interval between transient heartbeat phases emitted to the UI.
const STREAM_HEARTBEAT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

impl ProviderStreamNormalizer {
    pub(crate) fn sensitive_values_fingerprint(values: &[String]) -> u64 {
        sensitive_values_fingerprint(values)
    }

    pub(crate) fn new(kind: ProviderKind, next_seq: u64, sensitive_values: Vec<String>) -> Self {
        let sensitive_filter = SecretStreamFilter::new(&sensitive_values);
        let sensitive_values_fp = sensitive_values_fingerprint(&sensitive_values);
        Self {
            wire: Wire::of(kind),
            next_seq,
            openai_calls: Vec::new(),
            anthropic_calls: Vec::new(),
            last_anthropic_start_index: None,
            standalone_calls: Vec::new(),
            sensitive_values,
            sensitive_filter,
            sensitive_values_fp,
            pre_redacted_secrets_fp: None,
            text_pending: String::new(),
            reasoning_pending: String::new(),
            reasoning_open: false,
            reasoning_classification: None,
            reasoning_provenance: 0,
            responses_reasoning: Vec::new(),
            chat_reasoning: None,
            thinking: None,
            stopped: false,
            error: None,
            stop_reason: None,
            terminal_usage_seen: false,
            input_usage_complete_seen: false,
            output_usage_complete_seen: false,
            preparing_tool_announced: false,
            started_at: Instant::now(),
            last_heartbeat_at: None,
            last_preparing_detail: None,
            saw_visible_output: false,
        }
    }

    pub(crate) fn with_reasoning_classification(
        mut self,
        classification: Option<crate::ReasoningClassification>,
    ) -> Self {
        self.reasoning_classification = classification;
        self
    }

    /// Declares that the upstream transport (`ProviderEventRedactor`) already
    /// redacted text/reasoning deltas and gated tool calls against the secret
    /// set identified by `secrets_fp`. Only skips duplicate redaction when
    /// `secrets_fp` matches this normalizer's own secret-set fingerprint.
    pub(crate) fn with_pre_redacted_secrets_fp(mut self, secrets_fp: u64) -> Self {
        self.pre_redacted_secrets_fp = Some(secrets_fp);
        self
    }

    #[inline]
    fn is_pre_redacted(&self) -> bool {
        self.pre_redacted_secrets_fp == Some(self.sensitive_values_fp)
    }

    /// Keeps the response's thinking blocks for the next request of the
    /// adapter `scope_id`/`model`, bound to the request that produced them.
    pub(crate) fn with_thinking_scope(
        mut self,
        scope_id: Option<u64>,
        model: &str,
        binding: Option<u64>,
    ) -> Self {
        let provenance = self.reasoning_provenance;
        self.thinking = scope_id
            .zip(binding)
            .map(|(scope_id, binding)| ThinkingAssembly {
                scope_id,
                model: model.to_owned(),
                provenance,
                binding,
                blocks: Vec::new(),
                broken: false,
            });
        self
    }

    /// Stamps the issuing adapter's provenance fingerprint onto opaque
    /// reasoning items produced by this response so cross-provider switches
    /// sharing a model ID never leak encrypted state or signatures.
    pub(crate) fn with_reasoning_provenance(mut self, provenance: u64) -> Self {
        self.reasoning_provenance = provenance;
        if let Some(thinking) = self.thinking.as_mut() {
            thinking.provenance = provenance;
        }
        self
    }

    pub(super) fn next_seq(&self) -> u64 {
        self.next_seq
    }

    fn prune_unused_tool_slots(&mut self) {
        prune_unused_buffered_slots(&mut self.openai_calls);
        prune_unused_buffered_slots(&mut self.standalone_calls);
    }

    fn take_open_anthropic_calls(&mut self) {
        self.standalone_calls.append(&mut self.anthropic_calls);
    }

    pub(super) fn argument_repair_note(&mut self) -> Option<String> {
        if self.error.is_some() || !self.stopped {
            return None;
        }
        self.take_open_anthropic_calls();
        self.prune_unused_tool_slots();
        let reason = self.stop_reason.as_deref()?;
        if classify_provider_stop_reason(reason, &self.sensitive_values).ok()?
            != ProviderTurnStop::Normal
            || !(stop_requires_tool_calls(reason)
                || (self.wire == Wire::Anthropic && !self.standalone_calls.is_empty())
                || (self.wire == Wire::Responses && reason.eq_ignore_ascii_case("completed")))
        {
            return None;
        }
        let mut identities = std::collections::BTreeSet::new();
        let mut notes = Vec::new();
        for call in self.openai_calls.iter().chain(&self.standalone_calls) {
            let id = call.id.as_deref().filter(|id| !id.trim().is_empty())?;
            let name = call
                .name
                .as_deref()
                .filter(|name| !name.trim().is_empty())?;
            if call.malformed || !identities.insert(id) {
                return None;
            }
            let Some(issue) = object_arguments(&call.arguments).1.issue() else {
                continue;
            };
            notes.push(format!(
                "call {} ({}): {}; received {}",
                truncate_result(&redact_values(&self.sensitive_values, id), 128),
                truncate_result(&redact_values(&self.sensitive_values, name), 128),
                issue,
                truncate_result(&redact_values(&self.sensitive_values, &call.arguments), 512)
            ));
        }
        (!notes.is_empty()).then(|| {
            truncate_result(
                &redact_values(&self.sensitive_values, &notes.join("\n")),
                4096,
            )
        })
    }

    pub(crate) fn push(&mut self, app: &mut AppHandle, event: ProviderEvent) {
        // A protocol failure blocks content and tools, not observed usage.
        // Keep validating accounting and preserve the original failure.
        if self.error.is_some()
            && !matches!(
                &event,
                ProviderEvent::Usage { .. }
                    | ProviderEvent::UsagePartial { .. }
                    | ProviderEvent::UsageBreakdown { .. }
                    | ProviderEvent::ContextUsage { .. }
                    | ProviderEvent::CumulativeUsage { .. }
                    | ProviderEvent::CacheWriteTtl { .. }
            )
        {
            return;
        }
        if let Err(error) = self.push_inner(app, event) {
            self.error.get_or_insert(error);
        }
    }

    pub(super) fn finish(
        mut self,
        app: &mut AppHandle,
    ) -> Result<ProviderTurnResult, ProviderError> {
        if let Some(error) = self.error {
            return Err(error);
        }
        if !self.stopped {
            return Err(ProviderError::invalid(NO_STOP_REASON_MESSAGE));
        }
        // A call still open at the stop is promoted, not rejected: the
        // argument gate below refuses truncated JSON, and an identified call
        // with invalid JSON stays repairable by the loop.
        self.take_open_anthropic_calls();
        self.flush_text(app)?;
        let raw_stop_reason = self
            .stop_reason
                .clone()
            .ok_or_else(|| ProviderError::invalid(NO_STOP_REASON_MESSAGE))?;
        let stop = classify_provider_stop_reason(&raw_stop_reason, &self.sensitive_values)?;
        let codex_completed_with_calls = self.wire == Wire::Responses
            && raw_stop_reason.trim().eq_ignore_ascii_case("completed")
            && (!self.openai_calls.is_empty() || !self.standalone_calls.is_empty());
        let anthropic_completed_with_calls =
            self.wire == Wire::Anthropic && !self.standalone_calls.is_empty();
        let vertex_completed_with_calls = self.wire == Wire::Vertex
            && (!self.openai_calls.is_empty() || !self.standalone_calls.is_empty());
        if stop == ProviderTurnStop::Normal
            && (stop_requires_tool_calls(&raw_stop_reason)
                || codex_completed_with_calls
                || anthropic_completed_with_calls
                || vertex_completed_with_calls)
        {
            self.prune_unused_tool_slots();
            let mut calls = std::mem::take(&mut self.openai_calls);
            calls.sort_by_key(|call| call.index.unwrap_or(u32::MAX));
            calls.extend(std::mem::take(&mut self.standalone_calls));
            if calls.is_empty() {
                return Err(ProviderError::invalid(
                    "provider required tool execution but emitted no complete tool call",
                ));
            }
            let mut call_ids = std::collections::BTreeSet::new();
            let mut normalized = Vec::with_capacity(calls.len());
            let skip_secret_check = self.is_pre_redacted();
            for call in &calls {
                normalized.push(validate_buffered_call(call)?.into_owned());
                if !skip_secret_check
                    && (sensitive_tool_arguments(&call.arguments, &self.sensitive_values)
                        || [
                            call.id.as_deref().unwrap_or(""),
                            call.name.as_deref().unwrap_or(""),
                        ]
                        .iter()
                        .any(|value| {
                            self.sensitive_values
                                .iter()
                                .any(|secret| !secret.is_empty() && value.contains(secret))
                        }))
                {
                    return Err(ProviderError::invalid("tool call contains registered sensitive material; use a configured credential reference"));
                }
                if call.id.as_deref().is_some_and(|id| !call_ids.insert(id)) {
                    return Err(ProviderError::MalformedToolCall);
                }
            }
            for (call, arguments) in calls.into_iter().zip(normalized) {
                publish_buffered_call(app, &mut self.next_seq, call, arguments)?;
            }
        } else {
            self.openai_calls.clear();
            self.standalone_calls.clear();
        }
        push_runtime_event(
            app,
            &mut self.next_seq,
            crate::EventKind::AssistantEnded {
                reason: redact_values(&self.sensitive_values, &raw_stop_reason),
            },
        )?;
        // Tool side effects of an aborted turn must not run: only a normal
        // stop lets the loop execute the buffered tool calls.
        let blocks_tools = !matches!(stop, ProviderTurnStop::Normal);
        let mut responses_reasoning = self.responses_reasoning;
        if let Some(thinking) = self.thinking {
            responses_reasoning.extend(thinking.into_reasoning());
        }
        Ok(ProviderTurnResult {
            next_seq: self.next_seq,
            blocks_tools,
            stop,
            responses_reasoning,
            chat_reasoning: self.chat_reasoning,
        })
    }

    /// Finish used by the provider-facing one-shot runner: returns the next
    /// sequence, and an error unless the provider stopped normally.
    pub(crate) fn finish_free(self, app: &mut AppHandle) -> Result<u64, ProviderError> {
        if self.error.is_some() {
            return self.finish(app).map(|turn| turn.next_seq);
        }
        let raw_stop_reason = self
            .stop_reason
                .as_deref()
            .ok_or_else(|| ProviderError::invalid(NO_STOP_REASON_MESSAGE))?;
        if classify_provider_stop_reason(raw_stop_reason, &self.sensitive_values)?
            != ProviderTurnStop::Normal
        {
            return Err(ProviderError::invalid("provider did not complete successfully"));
        }
        let turn = self.finish(app)?;
        Ok(turn.next_seq)
    }

    fn push_inner(
        &mut self,
        app: &mut AppHandle,
        event: ProviderEvent,
    ) -> Result<(), ProviderError> {
        if self.stopped
            && !matches!(
                &event,
                ProviderEvent::Usage { .. }
                    | ProviderEvent::UsagePartial { .. }
                    | ProviderEvent::UsageBreakdown { .. }
                    | ProviderEvent::ContextUsage { .. }
                    | ProviderEvent::CumulativeUsage { .. }
                    | ProviderEvent::CacheWriteTtl { .. }
                    | ProviderEvent::Stopped { .. }
            )
        {
            return Err(ProviderError::invalid("provider emitted events after stop"));
        }
        if event_closes_reasoning(&event) {
            self.close_reasoning(app)?;
        }
        match event {
            ProviderEvent::Phase { phase, elapsed_ms } => push_runtime_event(
                app,
                &mut self.next_seq,
                crate::EventKind::ProviderPhase {
                    phase,
                    elapsed_ms,
                    detail: None,
                },
            ),
            ProviderEvent::ToolCallProgress { name, bytes } => {
                self.on_tool_progress(app, name.as_deref(), bytes)
            }
            ProviderEvent::Heartbeat => self.on_stream_heartbeat(app),
            ProviderEvent::ResponsesReasoning(mut state) => {
                if state.provenance == 0 {
                    state.provenance = self.reasoning_provenance;
                }
                self.responses_reasoning.push(state);
                self.on_stream_heartbeat(app)
            }
            ProviderEvent::ChatReasoning(mut state) => {
                if state.provenance == 0 {
                    state.provenance = self.reasoning_provenance;
                }
                self.on_chat_reasoning(state)?;
                self.on_stream_heartbeat(app)
            }
            ProviderEvent::ThinkingBlock { index, fragment } => {
                if let Some(thinking) = self.thinking.as_mut() {
                    thinking.push(index, fragment);
                }
                self.on_stream_heartbeat(app)
            }
            ProviderEvent::TextDelta(text) => self.emit_chunk(app, false, &text, false),
            ProviderEvent::ReasoningDelta(text) => {
                self.open_reasoning(app)?;
                self.emit_chunk(app, true, &text, false)
            }
            ProviderEvent::ReasoningStarted => self.open_reasoning(app),
            ProviderEvent::ReasoningEnded => self.close_reasoning(app),
            ProviderEvent::UsageBreakdown { usage } => push_runtime_event(
                app,
                &mut self.next_seq,
                crate::EventKind::UsageBreakdown { usage },
            ),
            ProviderEvent::ContextUsage {
                used_tokens,
                window_tokens,
            } => push_runtime_event(
                app,
                &mut self.next_seq,
                crate::EventKind::ContextUsage {
                    used_tokens,
                    window_tokens,
                },
            ),
            ProviderEvent::CumulativeUsage { usage } => push_runtime_event(
                app,
                &mut self.next_seq,
                crate::EventKind::CumulativeUsage { usage },
            ),
            ProviderEvent::CacheWriteTtl { .. } => Ok(()),
            ProviderEvent::ResponseCacheHit => {
                push_runtime_event(app, &mut self.next_seq, crate::EventKind::ResponseCacheHit)
            }
            ProviderEvent::ToolQueueContinuation => push_runtime_event(
                app,
                &mut self.next_seq,
                crate::EventKind::ToolQueueContinuation,
            ),
            ProviderEvent::ResponseId(_) => Ok(()),
            ProviderEvent::Usage {
                input_tokens,
                output_tokens,
            } => self.on_usage(app, input_tokens, output_tokens),
            ProviderEvent::UsagePartial {
                input_tokens,
                output_tokens,
                input_complete,
                output_complete,
            } => self.on_usage_partial(
                app,
                input_tokens,
                output_tokens,
                input_complete,
                output_complete,
            ),
            ProviderEvent::ToolCallDelta {
                index,
                id,
                name,
                arguments,
            } if self.wire.is_openai() => self.on_openai_delta(app, index, id, name, arguments),
            ProviderEvent::ToolCallComplete {
                index,
                id,
                name,
                arguments,
            } if self.wire == Wire::Responses => {
                self.on_codex_complete(index, id, name, &arguments)
            }
            ProviderEvent::ToolCallStart { index, id, name } if self.wire == Wire::Anthropic => {
                self.on_anthropic_start(app, index, id, name)
            }
            ProviderEvent::ToolCallInputDelta {
                index,
                partial_json,
            } if self.wire == Wire::Anthropic => self.on_anthropic_input(index, &partial_json),
            ProviderEvent::ContentBlockStop { index } if self.wire == Wire::Anthropic => {
                self.on_anthropic_stop(index);
                Ok(())
            }
            ProviderEvent::ToolCall { name, arguments } => self.on_legacy_call(name, arguments),
            ProviderEvent::Stopped { reason } => self.on_stopped(app, reason),
            ProviderEvent::ToolCallDelta { .. }
            | ProviderEvent::ToolCallComplete { .. }
            | ProviderEvent::ToolCallStart { .. }
            | ProviderEvent::ToolCallInputDelta { .. }
            | ProviderEvent::ContentBlockStop { .. } => Err(ProviderError::MalformedToolCall),
        }
    }

    /// The call is still being written: show it as the preparing phase with
    /// its size. Transient (not journaled, coalescible), the same event the
    /// final, held tool call later announces without a size.
    fn on_tool_progress(
        &mut self,
        app: &mut AppHandle,
        name: Option<&str>,
        bytes: u64,
    ) -> Result<(), ProviderError> {
        let detail = tool_progress_detail(
            name.map(|name| redact_values(&self.sensitive_values, name))
                .as_deref(),
            bytes,
        );
        self.last_preparing_detail = Some(detail.clone());
        self.last_heartbeat_at = Some(Instant::now());
        push_runtime_transient_event(
            app,
            &mut self.next_seq,
            crate::EventKind::ProviderPhase {
                phase: crate::provider::ProviderPhase::PreparingTool,
                elapsed_ms: elapsed_millis(self.started_at).max(1),
                detail: Some(detail),
            },
        )
    }

    fn on_stream_heartbeat(&mut self, app: &mut AppHandle) -> Result<(), ProviderError> {
        if self
            .last_heartbeat_at
            .is_some_and(|at| at.elapsed() < STREAM_HEARTBEAT_INTERVAL)
        {
            return Ok(());
        }
        self.last_heartbeat_at = Some(Instant::now());
        let elapsed_ms = elapsed_millis(self.started_at).max(1);
        let (phase, detail) = if self.reasoning_open {
            (
                crate::provider::ProviderPhase::FirstSemantic,
                Some("Thinking".to_owned()),
            )
        } else if let Some(detail) = self.last_preparing_detail.clone() {
            (crate::provider::ProviderPhase::PreparingTool, Some(detail))
        } else if self.saw_visible_output {
            (crate::provider::ProviderPhase::FirstSemantic, None)
        } else {
            (crate::provider::ProviderPhase::FirstByte, None)
        };
        push_runtime_transient_event(
            app,
            &mut self.next_seq,
            crate::EventKind::ProviderPhase {
                phase,
                elapsed_ms,
                detail,
            },
        )
    }

    fn announce_preparing(&mut self, app: &mut AppHandle, name: &str) -> Result<(), ProviderError> {
        push_runtime_event(
            app,
            &mut self.next_seq,
            crate::EventKind::ProviderPhase {
                phase: crate::provider::ProviderPhase::PreparingTool,
                elapsed_ms: 0,
                detail: Some(redact_values(&self.sensitive_values, name)),
            },
        )
    }

    fn on_chat_reasoning(
        &mut self,
        state: crate::provider::ChatReasoning,
    ) -> Result<(), ProviderError> {
        if let Some(previous) = self.chat_reasoning.as_mut() {
            if previous.scope_id != state.scope_id || previous.model != state.model {
                return Err(ProviderError::invalid("Chat reasoning scope changed during a response"));
            }
            previous.content.push_str(&state.content);
            for detail in state.details {
                merge_reasoning_detail(&mut previous.details, detail);
            }
        } else {
            let mut state = state;
            let details = std::mem::take(&mut state.details);
            for detail in details {
                merge_reasoning_detail(&mut state.details, detail);
            }
            self.chat_reasoning = Some(state);
        }
        Ok(())
    }

    fn on_usage(
        &mut self,
        app: &mut AppHandle,
        input_tokens: u64,
        output_tokens: u64,
    ) -> Result<(), ProviderError> {
        if self.terminal_usage_seen {
            return Err(ProviderError::invalid("provider emitted terminal usage more than once"));
        }
        self.terminal_usage_seen = true;
        push_runtime_event(
            app,
            &mut self.next_seq,
            crate::EventKind::Usage {
                input_tokens,
                output_tokens,
            },
        )
    }

    fn on_usage_partial(
        &mut self,
        app: &mut AppHandle,
        input_tokens: u64,
        output_tokens: u64,
        input_complete: bool,
        output_complete: bool,
    ) -> Result<(), ProviderError> {
        if (input_complete && self.input_usage_complete_seen)
            || (output_complete && self.output_usage_complete_seen)
        {
            return Err(ProviderError::invalid("provider repeated a complete usage component"));
        }
        self.input_usage_complete_seen |= input_complete;
        self.output_usage_complete_seen |= output_complete;
        push_runtime_event(
            app,
            &mut self.next_seq,
            crate::EventKind::UsagePartial {
                input_tokens,
                output_tokens,
                input_known: input_complete,
                output_known: output_complete,
            },
        )
    }

    fn on_openai_delta(
        &mut self,
        app: &mut AppHandle,
        index: Option<u32>,
        id: Option<String>,
        name: Option<String>,
        arguments: String,
    ) -> Result<(), ProviderError> {
        let preparing_name = (!self.preparing_tool_announced)
            .then(|| name.as_deref().map(str::trim))
            .flatten()
            .filter(|name| !name.is_empty())
            .map(str::to_owned);
        append_openai_delta(&mut self.openai_calls, index, id, name, arguments);
        if let Some(name) = preparing_name {
            self.preparing_tool_announced = true;
            self.announce_preparing(app, &name)?;
        }
        Ok(())
    }

    fn on_codex_complete(
        &mut self,
        index: u32,
        id: String,
        name: String,
        arguments: &str,
    ) -> Result<(), ProviderError> {
        append_openai_delta(
            &mut self.openai_calls,
            Some(index),
            Some(id),
            Some(name.clone()),
            String::new(),
        );
        let call = self
            .openai_calls
            .iter_mut()
            .find(|call| call.index == Some(index))
            .ok_or(ProviderError::MalformedToolCall)?;
        if call.malformed {
            return Err(ProviderError::MalformedToolCall);
        }
        // The final item is a snapshot of this identified call, not a
        // second call or a fragment to append. Never match by content.
        attach_legacy_call(std::slice::from_mut(call), &name, arguments)?;
        // Arguments stay unvalidated here so an identified call with
        // invalid JSON can still be repaired by the loop.
        Ok(())
    }

    fn on_anthropic_start(
        &mut self,
        app: &mut AppHandle,
        index: u32,
        id: String,
        name: String,
    ) -> Result<(), ProviderError> {
        start_anthropic_call(&mut self.anthropic_calls, index, id, name.clone())?;
        self.last_anthropic_start_index = Some(index);
        self.announce_preparing(app, &name)
    }

    fn on_anthropic_input(&mut self, index: u32, partial_json: &str) -> Result<(), ProviderError> {
        self.last_anthropic_start_index = None;
        let Some(call) = self
            .anthropic_calls
            .iter_mut()
            .find(|call| call.index == Some(index))
        else {
            return Err(ProviderError::MalformedToolCall);
        };
        if call.legacy_seen {
            call.arguments.clear();
            call.legacy_seen = false;
        }
        call.input_delta_seen = true;
        call.arguments.push_str(partial_json);
        Ok(())
    }

    fn on_anthropic_stop(&mut self, index: u32) {
        if self.last_anthropic_start_index == Some(index) {
            self.last_anthropic_start_index = None;
        }
        let Some(position) = self
            .anthropic_calls
            .iter()
            .position(|call| call.index == Some(index))
        else {
            return;
        };
        // Buffer the whole batch until the message's terminal reason
        // is known. A malformed sibling must prevent every execution.
        self.standalone_calls
            .push(self.anthropic_calls.remove(position));
    }

    fn on_legacy_call(&mut self, name: String, arguments: String) -> Result<(), ProviderError> {
        if self.wire == Wire::Anthropic {
            if let Some(start_idx) = self.last_anthropic_start_index.take() {
                if let Some(position) = self
                    .anthropic_calls
                    .iter()
                    .position(|call| call.index == Some(start_idx))
                {
                    if self.anthropic_calls[position].name.as_deref() == Some(name.as_str())
                        && attach_legacy_call(
                            std::slice::from_mut(&mut self.anthropic_calls[position]),
                            &name,
                            &arguments,
                        )?
                    {
                        return Ok(());
                    }
                }
            }
            if attach_legacy_call(&mut self.anthropic_calls, &name, &arguments)? {
                return Ok(());
            }
        }
        if self.wire.is_openai() && attach_legacy_call(&mut self.openai_calls, &name, &arguments)? {
            return Ok(());
        }
        validate_tool_arguments(&name, &arguments)?;
        self.standalone_calls.push(BufferedToolCall {
            name: Some(name),
            arguments,
            legacy_seen: true,
            ..BufferedToolCall::default()
        });
        Ok(())
    }

    fn on_stopped(&mut self, app: &mut AppHandle, reason: String) -> Result<(), ProviderError> {
        self.last_anthropic_start_index = None;
        if let Some(existing) = &self.stop_reason {
            if existing.trim().eq_ignore_ascii_case(reason.trim()) {
                return Ok(());
            }
            return Err(ProviderError::invalid("provider emitted more than one stop reason"));
        }
        self.stop_reason = Some(reason);
        self.flush_text(app)?;
        self.stopped = true;
        Ok(())
    }

    /// Releases everything still held, including a tail that could start a secret.
    /// Only for the end of the stream: a channel switch keeps the tail (see below).
    pub(super) fn flush_text(&mut self, app: &mut AppHandle) -> Result<(), ProviderError> {
        self.flush_assistant(app, true)?;
        self.flush_reasoning(app)
    }

    /// `force` false keeps a tail that is a prefix of a registered secret, so a secret
    /// split by a text/reasoning switch is still redacted once the channel resumes.
    fn flush_assistant(&mut self, app: &mut AppHandle, force: bool) -> Result<(), ProviderError> {
        self.emit_chunk(app, false, "", force)
    }

    /// Always releases the whole reasoning tail: a reasoning delta must fall inside
    /// its `ThinkingStarted`/`ThinkingEnded` lifecycle, so it cannot be held past
    /// `close_reasoning`. Only the text channel, which has no lifecycle, holds a
    /// secret-prefix tail across a channel switch.
    fn flush_reasoning(&mut self, app: &mut AppHandle) -> Result<(), ProviderError> {
        self.emit_chunk(app, true, "", true)
    }

    /// Appends `delta` to one channel's pending text and publishes what is
    /// safe to release (`flush` releases a secret-prefix tail too).
    fn emit_chunk(
        &mut self,
        app: &mut AppHandle,
        reasoning: bool,
        delta: &str,
        flush: bool,
    ) -> Result<(), ProviderError> {
        let pre_redacted = self.is_pre_redacted();
        let pending = if reasoning {
            &mut self.reasoning_pending
        } else {
            &mut self.text_pending
        };
        let text = if pre_redacted && pending.is_empty() {
            if delta.is_empty() {
                return Ok(());
            }
            delta.to_owned()
        } else {
            take_redacted_stream_chunk_filtered(
                pending,
                delta,
                &self.sensitive_values,
                &self.sensitive_filter,
                flush,
            )
        };
        if text.is_empty() {
            return Ok(());
        }
        self.last_heartbeat_at = Some(Instant::now());
        let kind = if reasoning {
            crate::EventKind::ReasoningDelta { text }
        } else {
            self.saw_visible_output = true;
            self.last_preparing_detail = None;
            crate::EventKind::AssistantTextDelta { text }
        };
        push_runtime_event(app, &mut self.next_seq, kind)
    }

    fn open_reasoning(&mut self, app: &mut AppHandle) -> Result<(), ProviderError> {
        self.flush_assistant(app, false)?;
        if self.reasoning_open {
            return Ok(());
        }
        if let Some(classification) = self.reasoning_classification.take() {
            push_runtime_event(
                app,
                &mut self.next_seq,
                crate::EventKind::ReasoningClassification { classification },
            )?;
        }
        push_runtime_event(app, &mut self.next_seq, crate::EventKind::ThinkingStarted)?;
        self.reasoning_open = true;
        Ok(())
    }

    fn close_reasoning(&mut self, app: &mut AppHandle) -> Result<(), ProviderError> {
        self.flush_reasoning(app)?;
        if !std::mem::take(&mut self.reasoning_open) {
            return Ok(());
        }
        push_runtime_event(app, &mut self.next_seq, crate::EventKind::ThinkingEnded)
    }
}

pub(super) fn stop_requires_tool_calls(reason: &str) -> bool {
    matches!(
        reason.trim().to_ascii_lowercase().as_str(),
        "tool_calls" | "function_call" | "tool_use"
    )
}

#[cfg(test)]
pub(crate) fn take_redacted_stream_chunk(
    pending: &mut String,
    delta: &str,
    sensitive_values: &[String],
    flush: bool,
) -> String {
    if sensitive_values.is_empty() {
        if pending.is_empty() {
            return delta.to_owned();
        }
        pending.push_str(delta);
        return std::mem::take(pending);
    }
    let filter = SecretStreamFilter::new(sensitive_values);
    take_redacted_stream_chunk_filtered(pending, delta, sensitive_values, &filter, flush)
}

pub(crate) fn take_redacted_stream_chunk_filtered(
    pending: &mut String,
    delta: &str,
    sensitive_values: &[String],
    filter: &SecretStreamFilter,
    flush: bool,
) -> String {
    if !filter.has_secrets() {
        if pending.is_empty() {
            return delta.to_owned();
        }
        pending.push_str(delta);
        return std::mem::take(pending);
    }
    if pending.is_empty() {
        if delta.is_empty() {
            return String::new();
        }
        if !filter.may_match_slice(delta.as_bytes()) {
            return delta.to_owned();
        }
        // Nothing carried over: split the delta itself and keep only its tail.
        let split_at = if flush {
            delta.len()
        } else {
            safe_stream_split_filtered(delta, sensitive_values, filter)
        };
        if split_at < delta.len() {
            pending.push_str(&delta[split_at..]);
        }
        let head = &delta[..split_at];
        if !filter.may_match_slice(head.as_bytes()) {
            return head.to_owned();
        }
        return redact_values(sensitive_values, head);
    }
    pending.push_str(delta);
    let split_at = if flush {
        pending.len()
    } else {
        safe_stream_split_filtered(pending, sensitive_values, filter)
    };
    let head = &pending[..split_at];
    let ready = if !filter.may_match_slice(head.as_bytes()) {
        head.to_owned()
    } else {
        redact_values(sensitive_values, head)
    };
    if split_at == pending.len() {
        pending.clear();
    } else {
        pending.drain(..split_at);
    }
    ready
}

pub(super) fn safe_stream_split(input: &str, sensitive_values: &[String]) -> usize {
    if sensitive_values.is_empty() || input.is_empty() {
        return input.len();
    }
    let filter = SecretStreamFilter::new(sensitive_values);
    safe_stream_split_filtered(input, sensitive_values, &filter)
}

pub(super) fn safe_stream_split_filtered(
    input: &str,
    sensitive_values: &[String],
    filter: &SecretStreamFilter,
) -> usize {
    if !filter.has_secrets() || input.is_empty() || filter.max_secret_len <= 1 {
        return input.len();
    }
    let bytes = input.as_bytes();
    let max_prefix = filter.max_secret_len - 1;
    let tail_start = bytes.len().saturating_sub(max_prefix);
    let mut held_bytes = 0_usize;
    for pos in tail_start..bytes.len() {
        let first = bytes[pos];
        if !filter.first_bytes[usize::from(first)] {
            continue;
        }
        let suffix = &bytes[pos..];
        let matched = sensitive_values.iter().any(|value| {
            let v = value.as_bytes();
            v.len() > suffix.len() && v[0] == first && v.starts_with(suffix)
        });
        if matched {
            // Scanning from smallest `pos` upward finds the longest matching
            // proper prefix first.
            held_bytes = suffix.len();
            break;
        }
    }
    let mut split_at = input.len().saturating_sub(held_bytes);
    // Nothing is held: a match cannot straddle the end of the input.
    if held_bytes == 0 {
        return split_at;
    }
    loop {
        let adjusted = sensitive_values
            .iter()
            .filter(|value| !value.is_empty() && value.len() <= input.len())
            .flat_map(|value| {
                input
                    .match_indices(value.as_str())
                    .map(move |(start, _)| (start, start + value.len()))
            })
            .filter(|(start, end)| *start < split_at && split_at < *end)
            .map(|(start, _)| start)
            .min()
            .unwrap_or(split_at);
        if adjusted == split_at {
            return split_at;
        }
        split_at = adjusted;
    }
}

pub(super) fn event_closes_reasoning(event: &ProviderEvent) -> bool {
    match event {
        ProviderEvent::TextDelta(text) => !text.trim().is_empty(),
        ProviderEvent::ToolCallDelta { name, .. } => {
            name.as_deref().is_some_and(|name| !name.trim().is_empty())
        }
        ProviderEvent::ToolCallStart { .. }
        | ProviderEvent::ToolCallInputDelta { .. }
        | ProviderEvent::ToolCallProgress { .. }
        | ProviderEvent::ToolCallComplete { .. }
        | ProviderEvent::ToolCall { .. }
        | ProviderEvent::ContentBlockStop { .. }
        | ProviderEvent::Stopped { .. } => true,
        _ => false,
    }
}

pub(super) fn buffered_call_has_name(call: &BufferedToolCall) -> bool {
    call.name
        .as_deref()
        .is_some_and(|name| !name.trim().is_empty())
}

pub(super) fn buffered_call_is_complete(call: &BufferedToolCall) -> bool {
    if call.malformed {
        return false;
    }
    buffered_call_has_name(call) && object_arguments(&call.arguments).1.is_object()
}

pub(super) fn prune_unused_buffered_slots(calls: &mut Vec<BufferedToolCall>) {
    if !calls.iter().any(buffered_call_has_name) {
        return;
    }
    let complete = calls
        .iter()
        .map(buffered_call_is_complete)
        .collect::<Vec<_>>();
    let has_complete = complete.contains(&true);
    let mut complete = complete.into_iter();
    calls.retain(|call| {
        if complete.next() == Some(true) || call.malformed {
            return true;
        }
        if has_complete
            && call.arguments.trim().is_empty()
            && call.id.as_deref().is_none_or(|id| id.trim().is_empty())
        {
            return false;
        }
        buffered_call_has_name(call) || !call.arguments.trim().is_empty()
    });
}

/// Share the executable call assembler with the transport's secret gate so
/// index/id fallback and repeated headers cannot change redaction semantics.
pub(crate) fn tool_events_contain_sensitive_values(
    events: &[ProviderEvent],
    secrets: &[String],
) -> bool {
    if secrets.is_empty() {
        return false;
    }
    let sensitive = |value: &str| {
        secrets
            .iter()
            .any(|secret| !secret.is_empty() && value.contains(secret))
    };
    let mut calls = Vec::new();
    for event in events {
        match event {
            ProviderEvent::ToolCallDelta {
                index,
                id,
                name,
                arguments,
            } => append_openai_delta_str(
                &mut calls,
                *index,
                id.as_deref(),
                name.as_deref(),
                arguments,
            ),
            ProviderEvent::ToolCallStart { index, id, name } => append_openai_delta_str(
                &mut calls,
                Some(*index),
                Some(id.as_str()),
                Some(name.as_str()),
                "",
            ),
            ProviderEvent::ToolCallInputDelta {
                index,
                partial_json,
            } => append_openai_delta_str(&mut calls, Some(*index), None, None, partial_json),
            ProviderEvent::ToolCallComplete {
                id,
                name,
                arguments,
                ..
            } if sensitive(id)
                || sensitive(name)
                || sensitive_tool_arguments(arguments, secrets) =>
            {
                return true;
            }
            ProviderEvent::ToolCall { name, arguments }
                if sensitive(name) || sensitive_tool_arguments(arguments, secrets) =>
            {
                return true;
            }
            _ => {}
        }
    }
    calls.iter().any(|call| {
        sensitive_tool_arguments(&call.arguments, secrets)
            || sensitive(call.id.as_deref().unwrap_or(""))
            || sensitive(call.name.as_deref().unwrap_or(""))
    })
}

pub(super) fn sensitive_tool_arguments(arguments: &str, secrets: &[String]) -> bool {
    // `object_arguments` unwraps one JSON-string layer at publish
    // time, so the gate cannot stop at a single decode: a string value that
    // itself parses as JSON is checked at every level the executor can reach.
    // Decoded text strictly shrinks per level and nested JSON quoting grows
    // ~2x outward, so real payloads stay far below this bound.
    const MAX_UNWRAP_DEPTH: u32 = 8;
    let has_secret = |text: &str| {
        secrets
            .iter()
            .any(|secret| !secret.is_empty() && text.contains(secret.as_str()))
    };
    fn contains(value: &Value, has_secret: &impl Fn(&str) -> bool, depth: u32) -> bool {
        match value {
            Value::String(text) => {
                has_secret(text)
                    || (depth > 0
                        && serde_json::from_str::<Value>(text)
                            .is_ok_and(|inner| contains(&inner, has_secret, depth - 1)))
            }
            Value::Array(values) => values
                .iter()
                .any(|value| contains(value, has_secret, depth)),
            Value::Object(values) => values
                .iter()
                .any(|(key, value)| has_secret(key) || contains(value, has_secret, depth)),
            _ => has_secret(&value.to_string()),
        }
    }
    secrets.iter().any(|secret| !secret.is_empty())
        && (has_secret(arguments)
            || serde_json::from_str::<Value>(arguments)
                .is_ok_and(|value| contains(&value, &has_secret, MAX_UNWRAP_DEPTH)))
}

pub(super) fn push_malformed(
    calls: &mut Vec<BufferedToolCall>,
    index: Option<u32>,
    id: Option<String>,
    name: Option<String>,
    arguments: String,
) {
    let mut call = BufferedToolCall::new(index, id, name);
    call.arguments = arguments;
    call.malformed = true;
    calls.push(call);
}

/// Appends a streamed `reasoning_details` item. A gateway sends each text or
/// summary item as deltas of the same `type` and `index`; they are one item,
/// joined here, so the replayed history holds the reasoning once instead of
/// one JSON object per token. Other fields (a closing `signature`) fill what
/// the item lacks. Encrypted items and any other shape stay as received.
fn merge_reasoning_detail(details: &mut Vec<Value>, detail: Value) {
    let Value::Object(incoming) = detail else {
        details.push(detail);
        return;
    };
    let key = ["text", "summary"]
        .into_iter()
        .find(|key| incoming.get(*key).is_some_and(Value::is_string));
    let last = details
        .last_mut()
        .and_then(Value::as_object_mut)
        .filter(|last| {
            key.is_some_and(|key| {
                last.get("type") == incoming.get("type")
                    && last.get("index") == incoming.get("index")
                    && last.get(key).is_some_and(Value::is_string)
            })
        });
    let (Some(last), Some(key)) = (last, key) else {
        details.push(Value::Object(incoming));
        return;
    };
    for (field, value) in incoming {
        match (last.get_mut(&field), value) {
            (Some(Value::String(joined)), Value::String(piece)) if field == key => {
                joined.push_str(&piece);
            }
            (None | Some(Value::Null), value) => {
                last.insert(field, value);
            }
            _ => {}
        }
    }
}

/// Sets an empty slot, or reports a conflict when both sides differ.
pub(super) fn merge_field<T: PartialEq>(slot: &mut Option<T>, incoming: Option<T>) -> bool {
    match slot {
        Some(existing) => incoming.is_some_and(|incoming| *existing != incoming),
        None => {
            *slot = incoming;
            false
        }
    }
}

pub(super) fn append_openai_delta(
    calls: &mut Vec<BufferedToolCall>,
    index: Option<u32>,
    id: Option<String>,
    name: Option<String>,
    arguments: String,
) {
    append_openai_delta_str(calls, index, id.as_deref(), name.as_deref(), &arguments);
}

fn append_openai_delta_str(
    calls: &mut Vec<BufferedToolCall>,
    index: Option<u32>,
    id: Option<&str>,
    name: Option<&str>,
    arguments: &str,
) {
    let id = id.filter(|id| !id.is_empty());
    let name = name.filter(|name| !name.trim().is_empty());
    if index.is_none() && id.is_none() && name.is_none() && arguments.is_empty() {
        push_malformed(calls, None, None, None, String::new());
        return;
    }
    let by_index = index.and_then(|value| calls.iter().position(|call| call.index == Some(value)));
    let by_id = id.and_then(|value| {
        calls
            .iter()
            .position(|call| call.id.as_deref() == Some(value))
    });
    if let (Some(index_position), Some(id_position)) = (by_index, by_id) {
        if index_position != id_position {
            push_malformed(
                calls,
                index,
                id.map(str::to_owned),
                name.map(str::to_owned),
                arguments.to_owned(),
            );
            return;
        }
    }
    let position = if let Some(position) = by_index.or(by_id) {
        position
    } else if index.is_none() && id.is_none() {
        match calls.len() {
            1 => 0,
            0 if name.is_some() => {
                calls.push(BufferedToolCall::new(
                    index,
                    id.map(str::to_owned),
                    name.map(str::to_owned),
                ));
                0
            }
            _ => {
                push_malformed(
                    calls,
                    index,
                    id.map(str::to_owned),
                    name.map(str::to_owned),
                    arguments.to_owned(),
                );
                return;
            }
        }
    } else {
        calls.push(BufferedToolCall::new(
            index,
            id.map(str::to_owned),
            name.map(str::to_owned),
        ));
        calls.len() - 1
    };
    let call = &mut calls[position];
    call.malformed |= merge_field(&mut call.index, index);
    call.malformed |= merge_field(&mut call.id, id.map(str::to_owned));
    call.malformed |= merge_field(&mut call.name, name.map(str::to_owned));
    call.arguments.push_str(arguments);
}

pub(super) fn start_anthropic_call(
    calls: &mut Vec<BufferedToolCall>,
    index: u32,
    id: String,
    name: String,
) -> Result<(), ProviderError> {
    if id.is_empty()
        || name.is_empty()
        || calls
            .iter()
            .any(|call| call.index == Some(index) || call.id.as_deref() == Some(id.as_str()))
    {
        return Err(ProviderError::MalformedToolCall);
    }
    calls.push(BufferedToolCall::new(Some(index), Some(id), Some(name)));
    Ok(())
}

pub(super) fn attach_legacy_call(
    calls: &mut [BufferedToolCall],
    name: &str,
    arguments: &str,
) -> Result<bool, ProviderError> {
    let matches = calls
        .iter()
        .enumerate()
        .filter(|(_, call)| call.name.as_deref() == Some(name))
        .map(|(position, _)| position)
        .collect::<Vec<_>>();
    let exact_matches = matches
        .iter()
        .copied()
        .filter(|position| calls[*position].arguments == arguments)
        .collect::<Vec<_>>();
    let matches = if exact_matches.len() == 1 {
        exact_matches
    } else {
        matches
    };
    let position = match matches.as_slice() {
        [] => return Ok(false),
        [position] => *position,
        _ => return Err(ProviderError::MalformedToolCall),
    };
    let call = &mut calls[position];
    if call.input_delta_seen {
        return Ok(true);
    }
    if call.arguments.is_empty() || call.arguments == "{}" {
        arguments.clone_into(&mut call.arguments);
        call.legacy_seen = true;
    } else if call.arguments != arguments {
        if serde_json::from_str::<Value>(&call.arguments).is_err()
            && serde_json::from_str::<Value>(arguments).is_ok()
        {
            arguments.clone_into(&mut call.arguments);
            call.legacy_seen = true;
        } else {
            return Err(ProviderError::MalformedToolCall);
        }
    }
    Ok(true)
}

/// `arguments` is the normalized text `validate_buffered_call` returned for
/// this call; the caller validates every sibling before publishing any.
pub(super) fn publish_buffered_call(
    app: &mut AppHandle,
    next_seq: &mut u64,
    call: BufferedToolCall,
    arguments: String,
) -> Result<(), ProviderError> {
    let Some(name) = call.name.filter(|name| !name.trim().is_empty()) else {
        return Err(ProviderError::MalformedToolCall);
    };
    push_runtime_event(
        app,
        next_seq,
        crate::EventKind::ProviderToolCall {
            id: call.id.unwrap_or_default(),
            name,
            arguments,
        },
    )
}

/// The normalized arguments of a well-formed, named call with object arguments.
pub(super) fn validate_buffered_call(
    call: &BufferedToolCall,
) -> Result<Cow<'_, str>, ProviderError> {
    if call.malformed || call.name.as_deref().unwrap_or_default().trim().is_empty() {
        return Err(ProviderError::MalformedToolCall);
    }
    match object_arguments(&call.arguments) {
        (arguments, ArgumentShape::Object) => Ok(arguments),
        _ => Err(ProviderError::MalformedToolCall),
    }
}

/// `write · 4,2 KB` (or just the size while the name is unknown): the detail of a
/// `PreparingTool` phase that reports a call still being written.
fn tool_progress_detail(name: Option<&str>, bytes: u64) -> String {
    let size = if bytes < 1024 {
        format!("{bytes} B")
    } else {
        format!("{:.1} KB", bytes as f64 / 1024.0).replace('.', ",")
    };
    match name.map(str::trim).filter(|name| !name.is_empty()) {
        Some(name) => format!("{name} · {size}"),
        None => size,
    }
}

#[cfg(test)]
mod tests {
    use super::{merge_reasoning_detail, ProviderKind, Wire};
    use serde_json::{json, Value};

    #[test]
    fn streamed_reasoning_details_join_into_one_item_per_index() {
        let mut details: Vec<Value> = Vec::new();
        for detail in [
            json!({"index":0,"type":"reasoning.text","text":"We"}),
            json!({"index":0,"type":"reasoning.text","text":" need"}),
            json!({"index":0,"type":"reasoning.text","text":"","signature":"sig"}),
            json!({"index":1,"type":"reasoning.summary","summary":"a"}),
            json!({"index":1,"type":"reasoning.summary","summary":"b"}),
            json!({"index":2,"type":"reasoning.encrypted","data":"x"}),
            json!({"index":2,"type":"reasoning.encrypted","data":"y"}),
        ] {
            merge_reasoning_detail(&mut details, detail);
        }
        assert_eq!(
            details,
            [
                json!({"index":0,"type":"reasoning.text","text":"We need","signature":"sig"}),
                json!({"index":1,"type":"reasoning.summary","summary":"ab"}),
                json!({"index":2,"type":"reasoning.encrypted","data":"x"}),
                json!({"index":2,"type":"reasoning.encrypted","data":"y"}),
            ]
        );
    }

    #[test]
    fn devin_tool_deltas_buffer_like_chat() {
        assert!(Wire::of(ProviderKind::Devin).is_openai());
    }

    #[test]
    fn secret_stream_filter_and_split_match_boundary_and_utf8_cases() {
        use super::{safe_stream_split, take_redacted_stream_chunk};
        let secrets = vec![
            "sk-live-9999".to_owned(),
            "ábcdef".to_owned(),
            "".to_owned(),
        ];
        // No secret first byte in tail: returns full length immediately.
        assert_eq!(
            safe_stream_split("hello world", &secrets),
            "hello world".len()
        );
        // Partial ASCII prefix held back at tail.
        assert_eq!(safe_stream_split("token=sk-li", &secrets), "token=".len());
        // Partial multibyte UTF-8 prefix held back cleanly at char boundary.
        assert_eq!(safe_stream_split("ok ábc", &secrets), "ok ".len());
        // Secret split across two chunks is still redacted on flush/continuation.
        let mut pending = String::new();
        let a = take_redacted_stream_chunk(&mut pending, "key=sk-live-", &secrets, false);
        assert_eq!(a, "key=");
        let b = take_redacted_stream_chunk(&mut pending, "9999!", &secrets, false);
        assert_eq!(b, "[REDACTED]!");
        assert!(pending.is_empty());
    }

    #[test]
    fn pre_redacted_secrets_fp_skips_only_when_exact_secret_set_matches() {
        use super::{sensitive_values_fingerprint, ProviderStreamNormalizer};
        use crate::{AppHandle, EventKind, ProviderEvent};

        let s1 = vec!["secret-alpha".to_owned(), "secret-beta".to_owned()];
        let s2 = vec![
            "secret-beta".to_owned(),
            "".to_owned(),
            "secret-alpha".to_owned(),
            "secret-alpha".to_owned(),
        ];
        let s3 = vec!["secret-alpha".to_owned(), "secret-gamma".to_owned()];
        assert_eq!(
            sensitive_values_fingerprint(&s1),
            sensitive_values_fingerprint(&s2)
        );
        assert_ne!(
            sensitive_values_fingerprint(&s1),
            sensitive_values_fingerprint(&s3)
        );

        // Mismatched fingerprint MUST keep full redaction active.
        let mut app = AppHandle::fake();
        let mut norm = ProviderStreamNormalizer::new(ProviderKind::OpenAiCompatible, 1, s1.clone())
            .with_pre_redacted_secrets_fp(sensitive_values_fingerprint(&s3));
        norm.push(
            &mut app,
            ProviderEvent::TextDelta("leak=secret-alpha".into()),
        );
        norm.push(
            &mut app,
            ProviderEvent::Stopped {
                reason: "stop".into(),
            },
        );
        norm.finish(&mut app).expect("finish");
        let text: String = app
            .drain_events()
            .into_iter()
            .filter_map(|e| match e.kind {
                EventKind::AssistantTextDelta { text } => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(text, "leak=[REDACTED]");

        // Matching fingerprint takes the pre-redacted fast path without holding a prefix tail.
        let mut app2 = AppHandle::fake();
        let mut fast = ProviderStreamNormalizer::new(ProviderKind::OpenAiCompatible, 1, s1.clone())
            .with_pre_redacted_secrets_fp(sensitive_values_fingerprint(&s1));
        fast.push(
            &mut app2,
            ProviderEvent::TextDelta("prefix=secret-a".into()),
        );
        let immediate: Vec<_> = app2
            .events()
            .iter()
            .filter_map(|e| match &e.kind {
                EventKind::AssistantTextDelta { text } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(immediate, vec!["prefix=secret-a".to_owned()]);
    }

    #[test]
    fn anthropic_overlapping_same_named_tool_blocks_without_stop_do_not_collide() {
        use super::{ProviderKind, ProviderStreamNormalizer};
        use crate::{AppHandle, ProviderEvent};

        let mut app = AppHandle::fake();
        let mut norm = ProviderStreamNormalizer::new(ProviderKind::Anthropic, 1, Vec::new());

        norm.push(
            &mut app,
            ProviderEvent::ToolCallStart {
                index: 0,
                id: "t1".into(),
                name: "read".into(),
            },
        );
        norm.push(
            &mut app,
            ProviderEvent::ToolCall {
                name: "read".into(),
                arguments: "{}".into(),
            },
        );
        norm.push(
            &mut app,
            ProviderEvent::ToolCallInputDelta {
                index: 0,
                partial_json: r#"{"path":"a.rs"}"#.into(),
            },
        );
        // Second same-named block starts before `ContentBlockStop` arrives for block 0.
        norm.push(
            &mut app,
            ProviderEvent::ToolCallStart {
                index: 1,
                id: "t2".into(),
                name: "read".into(),
            },
        );
        norm.push(
            &mut app,
            ProviderEvent::ToolCall {
                name: "read".into(),
                arguments: "{}".into(),
            },
        );
        norm.push(
            &mut app,
            ProviderEvent::ToolCallInputDelta {
                index: 1,
                partial_json: r#"{"path":"b.rs"}"#.into(),
            },
        );
        norm.push(&mut app, ProviderEvent::ContentBlockStop { index: 0 });
        norm.push(&mut app, ProviderEvent::ContentBlockStop { index: 1 });
        norm.push(
            &mut app,
            ProviderEvent::Stopped {
                reason: "tool_use".into(),
            },
        );

        let _res = norm
            .finish(&mut app)
            .expect("overlapping Anthropic calls must normalize");
        let prepared: Vec<_> = app
            .drain_events()
            .into_iter()
            .filter_map(|e| match e.kind {
                crate::EventKind::ProviderToolCall {
                    id,
                    name,
                    arguments,
                    ..
                } => Some((id, name, arguments)),
                _ => None,
            })
            .collect();
        assert_eq!(prepared.len(), 2);
        assert_eq!(prepared[0].0, "t1");
        assert_eq!(prepared[0].2, r#"{"path":"a.rs"}"#);
        assert_eq!(prepared[1].0, "t2");
        assert_eq!(prepared[1].2, r#"{"path":"b.rs"}"#);
    }

    #[test]
    fn vertex_multichunk_stream_preserves_usage_reasoning_and_tool_calls() {
        use super::{ProviderKind, ProviderStreamNormalizer};
        use crate::provider::{GoogleVertexAdapter, ProviderAdapter, VERTEX_DEFAULT_BASE_URL};
        use crate::{AppHandle, EventKind};

        let adapter = GoogleVertexAdapter::new(
            VERTEX_DEFAULT_BASE_URL,
            "gemini-4-neon",
            "test-key",
            Some("high"),
        )
        .unwrap();

        let chunks = [
            json!({
                "candidates": [{
                    "content": {
                        "parts": [{ "thought": true, "text": "thinking...", "thoughtSignature": "sig-t" }]
                    }
                }],
                "usageMetadata": { "promptTokenCount": 50, "candidatesTokenCount": 4, "thoughtsTokenCount": 2 }
            }),
            json!({
                "candidates": [{
                    "content": {
                        "parts": [{ "text": "working" }]
                    }
                }],
                "usageMetadata": { "promptTokenCount": 50, "candidatesTokenCount": 8, "thoughtsTokenCount": 2 }
            }),
            json!({
                "candidates": [{
                    "content": {
                        "parts": [
                            { "functionCall": { "id": "explicit-1", "name": "read", "args": {"path": "a.rs"} }, "thoughtSignature": "sig-1" },
                            { "functionCall": { "name": "list", "args": {} }, "thoughtSignature": "sig-2" }
                        ]
                    }
                }],
                "usageMetadata": { "promptTokenCount": 50, "candidatesTokenCount": 14, "thoughtsTokenCount": 2 }
            }),
            json!({
                "candidates": [{
                    "finishReason": "STOP",
                    "content": { "parts": [] }
                }],
                "usageMetadata": { "promptTokenCount": 50, "cachedContentTokenCount": 10, "candidatesTokenCount": 14, "thoughtsTokenCount": 2 }
            }),
        ];

        let mut app = AppHandle::fake();
        let mut norm = ProviderStreamNormalizer::new(ProviderKind::GoogleVertex, 1, Vec::new());
        for chunk in &chunks {
            for event in adapter.parse_event(chunk).expect("parse vertex chunk") {
                norm.push(&mut app, event);
            }
        }
        let turn = norm.finish(&mut app).expect("vertex turn must succeed");
        assert!(turn.chat_reasoning.is_some());

        let events = app.drain_events();
        let calls: Vec<_> = events
            .iter()
            .filter_map(|e| match &e.kind {
                EventKind::ProviderToolCall {
                    id,
                    name,
                    arguments,
                } => Some((id.clone(), name.clone(), arguments.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, "explicit-1");
        assert_eq!(calls[0].1, "read");
        assert_eq!(calls[0].2, r#"{"path":"a.rs"}"#);
        assert_eq!(calls[1].1, "list");
        assert_ne!(calls[0].0, calls[1].0);
        assert!(!calls[1].0.is_empty());
        assert!(events.iter().any(|e| matches!(
            e.kind,
            EventKind::Usage {
                input_tokens: 50,
                output_tokens: 16
            }
        )));
    }
}
