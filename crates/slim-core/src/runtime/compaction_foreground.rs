//! Foreground compaction: Pi's default compaction run before a request.
//!
//! The summary comes from the session's own model in one call over the
//! history before the cut and, when the cut splits a turn, a second call over
//! that turn's prefix (`crate::context::pi_compaction`). Each call is a
//! recorded `RequestKind::Compaction` request and each is covered by the
//! bounded retry of recoverable provider errors.

use super::agent_loop::{LoopCtx, LoopState};
use super::compaction_types::is_truncated_summary;
use super::*;
use crate::context::{
    build_chunk_merge_summary_request, canonical_prefix_fingerprint, find_turn_start_index,
    CompactionPreparation, SpeculativeCompaction, SummaryModelPolicy, SummaryRequest,
    INITIAL_IN_PLACE_SUMMARY_MAX_TOKENS,
};

const MAX_PARALLEL_COMPACTION_CHUNKS: usize = 4;

pub(super) fn prepare_elided_compaction_copy(
    preparation: &CompactionPreparation,
) -> Option<CompactionPreparation> {
    let has_tools = |msgs: &[ProviderMessage]| msgs.iter().any(|m| m.role == "tool");
    if !has_tools(&preparation.messages_to_summarize)
        && !has_tools(&preparation.turn_prefix_messages)
    {
        return None;
    }
    let mut copy = preparation.clone();
    elide_superseded_tool_outputs(&mut copy.messages_to_summarize);
    elide_superseded_tool_outputs(&mut copy.turn_prefix_messages);
    super::history_elision::elide_explored_discovery_outputs(&mut copy.messages_to_summarize);
    super::history_elision::elide_explored_discovery_outputs(&mut copy.turn_prefix_messages);
    super::mode::elide_completed_call_arguments_in_place(&mut copy.messages_to_summarize);
    super::mode::elide_completed_call_arguments_in_place(&mut copy.turn_prefix_messages);
    super::history_elision::trim_stale_tool_outputs_for_compaction(
        &mut copy.messages_to_summarize,
    );
    Some(copy)
}

pub(super) fn current_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn merge_compaction_instructions(manual: Option<&str>, working_set: Option<&str>) -> Option<String> {
    match (
        manual.map(str::trim).filter(|s| !s.is_empty()),
        working_set.map(str::trim).filter(|s| !s.is_empty()),
    ) {
        (Some(m), Some(w)) => Some(format!("{m}\n\n{w}")),
        (Some(m), None) => Some(m.to_owned()),
        (None, Some(w)) => Some(w.to_owned()),
        (None, None) => None,
    }
}

fn truncate_working_set_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Maximum number of raised-output-limit truncation retries allowed across
/// an entire compaction (shared across chunks and the merge step).
const MAX_COMPACTION_TRUNCATION_RAISES: u32 = 2;

/// Returns `true` only when an in-place summary failure should immediately
/// fall back to the serialized-history summary path (cache/window/tool-call
/// or unsupported 4xx errors). Transient `429`/5xx/timeout/network failures
/// and quota exhaustion must NOT immediately trigger an unbacked-off fallback.
pub(super) fn should_fallback_from_in_place_summary(error: &ProviderError) -> bool {
    use crate::provider::ProviderErrorKind;
    if matches!(error, ProviderError::Cancelled)
        || error.is_quota_exhausted()
        || recoverable_provider_error(error)
    {
        return false;
    }
    matches!(
        error.diagnostic().kind,
        ProviderErrorKind::ContextOverflow
            | ProviderErrorKind::OutputLimitRejected
            | ProviderErrorKind::BadRequest
            | ProviderErrorKind::ModelNotFound
            | ProviderErrorKind::MalformedToolCall
            | ProviderErrorKind::ProtocolInvalid
            | ProviderErrorKind::EmptyResponse
            | ProviderErrorKind::Unknown
    )
}

pub(super) fn is_fast_model_rejection(error: &ProviderError) -> bool {
    if super::recovery::is_context_overflow_error(error) {
        return false;
    }
    let message_rejects_model = |msg: &str| {
        (msg.contains("model")
            && (msg.contains("invalid")
                || msg.contains("not found")
                || msg.contains("not_found")
                || msg.contains("unsupported")
                || msg.contains("permission")
                || msg.contains("does not exist")
                || msg.contains("unknown")
                || msg.contains("unavailable")
                || msg.contains("deprecated")))
            || msg.contains("not_found_error")
            || msg.contains("model_not_found")
    };
    match error {
        ProviderError::Http {
            status, message, ..
        } => {
            let msg = message.to_ascii_lowercase();
            matches!(status, 400 | 404 | 422)
                && !msg.contains("context")
                && !msg.contains("token")
                && message_rejects_model(&msg)
        }
        ProviderError::Api { metadata, message } => {
            if metadata
                .classification_code()
                .is_some_and(|code| code.contains("context") || code.contains("rate_limit"))
            {
                return false;
            }
            let code = metadata.code.as_deref().unwrap_or("").to_ascii_lowercase();
            let err_type = metadata
                .error_type
                .as_deref()
                .unwrap_or("")
                .to_ascii_lowercase();
            let msg = message.to_ascii_lowercase();
            (code.contains("model") && !code.contains("context"))
                || err_type.contains("not_found")
                || message_rejects_model(&msg)
        }
        ProviderError::Remote { message } | ProviderError::InvalidResponse { message } => {
            let msg = message.to_ascii_lowercase();
            message_rejects_model(&msg)
        }
        _ => false,
    }
}

/// Snapshot metadata carried with a [`PreparedSummaryCall`] so concurrent calls
/// can execute first and record cleanly ordered runtime events afterward.
struct SummarySnapshotMeta {
    provider: String,
    model: String,
    system_bytes: u64,
    history_bytes: u64,
    tool_result_bytes: u64,
    serialized_chars: u64,
    estimated_tokens: u64,
    context_window_tokens: u64,
    sent_output_limit: Option<u64>,
}

/// Output of streaming a single summarization call without holding `&mut Runtime`.
struct RawSummaryStream {
    snapshot: SummarySnapshotMeta,
    collected: CompactionSummary,
    estimated_tokens: u64,
    latency_ms: u64,
    stream_result: Result<(), ProviderError>,
    calibration_eligible: bool,
    cache_ttl_secs: u64,
    early_tool_abort: bool,
}

pub(super) fn effective_request_cache_ttl_secs<A: ProviderAdapter>(
    adapter: &A,
    promoted_1h: bool,
) -> u64 {
    if adapter.kind() == crate::provider::ProviderKind::Anthropic {
        if promoted_1h && adapter.capabilities().supports_cache_ttl {
            3600
        } else {
            300
        }
    } else {
        adapter.warm_cache_ttl_secs()
    }
}

/// Splits a multi-message span into sequential slices each fitting roughly
/// within `target_chunk_tokens` (always advancing by at least one message, and
/// preferring to break on `"user"` / `"assistant"` boundaries rather than
/// separating a tool call from its tool result).
fn partition_messages_into_chunks(
    messages: &[ProviderMessage],
    target_chunk_tokens: u64,
) -> Vec<&[ProviderMessage]> {
    let mut chunks = Vec::new();
    let mut start = 0;
    let mut acc = 0_u64;
    for (index, message) in messages.iter().enumerate() {
        let tokens = crate::context::estimate_tokens(message).max(1);
        let at_clean_boundary = index > start && message.role != "tool";
        if at_clean_boundary && acc.saturating_add(tokens) > target_chunk_tokens {
            chunks.push(&messages[start..index]);
            start = index;
            acc = tokens;
        } else {
            acc = acc.saturating_add(tokens);
        }
    }
    if start < messages.len() {
        chunks.push(&messages[start..]);
    }
    chunks
}

/// What a summarization call returned.
struct SummaryAnswer {
    text: String,
    usage: crate::UsageBreakdown,
}

/// The answers of a compaction's calls.
#[derive(Default)]
struct SummaryAnswers {
    history: Option<String>,
    turn_prefix: Option<String>,
    /// Single-call cache-friendly in-place summary (covers both complete turns
    /// and split turns without requiring a separate turn-prefix call).
    in_place_combined: Option<String>,
    usage: crate::UsageBreakdown,
}

/// A summarization request prepared for the wire.
struct PreparedSummaryCall {
    request: PreparedProviderRequest,
    estimated_tokens: u64,
    snapshot: SummarySnapshotMeta,
}

/// Streams a prepared summarization call without mutably borrowing [`Runtime`],
/// allowing split-turn and Map chunk requests to execute concurrently. If the
/// provider attempts to call a tool despite instructions/`tool_choice`, the
/// stream aborts immediately rather than buffering a full argument payload.
async fn execute_summary_stream<A: ProviderAdapter>(
    client: &HttpProviderClient<A>,
    call: PreparedSummaryCall,
    parent_cancel: Option<CancellationToken>,
    run_journal: Option<std::sync::Arc<std::sync::Mutex<crate::session::ManualRunJournal>>>,
    live_events: Option<crate::SessionEventSender>,
    calibration_eligible: bool,
) -> RawSummaryStream {
    let started = Instant::now();
    let early_abort = CancellationToken::new();
    let early_abort_signal = early_abort.clone();
    let parent_token = parent_cancel.clone();
    let cancellation = async move {
        tokio::select! {
            _ = CancellationToken::cancelled_or_pending(parent_token) => {}
            _ = early_abort_signal.cancelled() => {}
        }
    };
    let mut collected = CompactionSummary::default();
    let mut last_pulse: Option<Instant> = None;
    let stream_result = client
        .stream_prepared_cancellable_observed(
            call.request,
            cancellation,
            |event| {
                let is_liveness = matches!(
                    event,
                    ProviderEvent::TextDelta(_)
                        | ProviderEvent::ReasoningDelta(_)
                        | ProviderEvent::ReasoningStarted
                        | ProviderEvent::Heartbeat
                        | ProviderEvent::Phase { .. }
                );
                collected.push(event);
                if is_liveness
                    && last_pulse
                        .is_none_or(|at| at.elapsed() >= std::time::Duration::from_secs(2))
                {
                    last_pulse = Some(Instant::now());
                    if let Some(sender) = &live_events {
                        let _ = sender.try_send(crate::SessionEvent::new(
                            0,
                            crate::EventKind::ProviderPhase {
                                phase: ProviderPhase::Compacting,
                                elapsed_ms: elapsed_millis(started).max(1),
                                detail: None,
                            },
                        ));
                    }
                }
                if collected.saw_tool_call {
                    early_abort.cancel();
                }
            },
            |telemetry| persist_provider_call(&run_journal, telemetry).map(|_| ()),
        )
        .await;
    let parent_cancelled = parent_cancel.is_some_and(|token| token.is_cancelled());
    let early_tool_abort =
        matches!(&stream_result, Err(ProviderError::Cancelled))
            && collected.saw_tool_call
            && !parent_cancelled;
    let cache_ttl_secs = effective_request_cache_ttl_secs(client.adapter(), false);
    RawSummaryStream {
        snapshot: call.snapshot,
        collected,
        estimated_tokens: call.estimated_tokens,
        latency_ms: elapsed_millis(started),
        stream_result,
        calibration_eligible,
        cache_ttl_secs,
        early_tool_abort,
    }
}

/// The output limit a summary retries with after running into `sent`: twice
/// as much, within the request's own cap, half the window and the model's
/// ceiling. `None` when that is no more than was sent.
fn raised_summary_limit(
    sent: u64,
    cap: u64,
    window: u64,
    model_ceiling: Option<u64>,
) -> Option<u64> {
    let raised = sent
        .saturating_mul(2)
        .min(cap)
        .min(window / 2)
        .min(model_ceiling.unwrap_or(u64::MAX));
    (raised > sent).then_some(raised)
}

/// Everything `finalize_compaction` needs besides the loop state.
struct CompactionResultInputs {
    reason: CompactionReason,
    preparation: CompactionPreparation,
    answers: SummaryAnswers,
    started: Instant,
    build_next_request: bool,
}

impl Runtime {
    /// Whether `messages` are exactly what the last compaction left, with
    /// nothing appended since (Pi's "Already compacted").
    pub(super) fn is_already_compacted(&self, messages: &[ProviderMessage]) -> bool {
        self.compaction_handle
            .as_ref()
            .is_some_and(|handle| handle.is_already_compacted(messages))
    }

    /// Whether a compaction of `messages` would replace anything for `context_window_tokens`.
    pub(super) fn has_compactable_history(
        &self,
        messages: &[ProviderMessage],
        context_window_tokens: u64,
    ) -> bool {
        let settings = self
            .compaction_policy()
            .effective_settings_for_window(context_window_tokens);
        !self.is_already_compacted(messages)
            && crate::context::plan_compaction_cut(messages, &settings).is_some()
    }

    /// The context estimate the trigger and the compaction share: the last
    /// response's provider usage plus an estimate of what followed it. Before
    /// any response (or after a compaction) everything is estimated, with the
    /// system prompt and tool schemas included; those are only counted when
    /// no anchor is usable, because an anchored usage already includes them.
    pub(super) fn context_usage<A: ProviderAdapter>(
        &self,
        adapter: &A,
        st: &LoopState<'_>,
        tools: &[Value],
    ) -> ContextUsage {
        let anchor = st.usage_anchor;
        let fixed_tokens = if usable_anchor(st.messages, anchor).is_some() {
            0
        } else {
            Self::fixed_context_tokens(adapter, tools)
        };
        ContextUsage {
            anchor,
            fixed_tokens,
        }
    }

    /// Estimate of the system prompt and tool schemas.
    fn fixed_context_tokens<A: ProviderAdapter>(adapter: &A, tools: &[Value]) -> u64 {
        estimate_system_and_tools_tokens(
            adapter.system_prompt_for_budget().unwrap_or_default(),
            tools,
        )
    }

    fn collect_open_todo_labels(&self) -> Vec<String> {
        let mut labels = Vec::new();
        for todo in &self.scratchpad.open_todos {
            let trimmed = todo.trim();
            if !trimmed.is_empty() && !labels.iter().any(|existing| existing == trimmed) {
                labels.push(trimmed.to_owned());
            }
        }
        for item in self.todo_items() {
            if !matches!(item.status.as_str(), "completed" | "cancelled")
                && !item.title.trim().is_empty()
                && !labels.iter().any(|existing| existing == item.title.trim())
            {
                labels.push(item.title.trim().to_owned());
            }
        }
        labels
    }

    async fn collect_compaction_working_set(
        &self,
        cwd: &Path,
        include_git_diff: bool,
    ) -> Option<String> {
        let scratch = self.scratchpad.render_compact(1200);
        let todos = self.collect_open_todo_labels();
        let git_diff_stat = if include_git_diff && cwd.exists() {
            let mut cmd = tokio::process::Command::new("git");
            cmd.arg("-C").arg(cwd).args(["diff", "--stat"]);
            cmd.kill_on_drop(true);
            match tokio::time::timeout(std::time::Duration::from_millis(250), cmd.output()).await {
                Ok(Ok(output)) if output.status.success() => {
                    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
                    if text.is_empty() {
                        None
                    } else {
                        Some(truncate_working_set_bytes(&text, 500).to_owned())
                    }
                }
                _ => None,
            }
        } else {
            None
        };
        if scratch.is_none() && todos.is_empty() && git_diff_stat.is_none() {
            return None;
        }
        let mut body = String::from("<working-set>\n");
        if let Some(scratch) = &scratch {
            body.push_str(scratch);
            if !body.ends_with('\n') {
                body.push('\n');
            }
        }
        if !todos.is_empty() {
            body.push_str("Open TODOs:\n");
            for todo in todos.iter().take(12) {
                body.push_str("- ");
                body.push_str(todo);
                body.push('\n');
            }
        }
        if let Some(stat) = git_diff_stat {
            body.push_str("Git diff --stat:\n");
            body.push_str(&stat);
            if !body.ends_with('\n') {
                body.push('\n');
            }
        }
        let redacted = self.redact_sensitive(&body);
        let capped = truncate_working_set_bytes(&redacted, 1380).trim_end();
        Some(format!("{capped}\n</working-set>"))
    }

    /// Compacts the history before this turn's request. Nothing to compact is
    /// not an error: the turn goes on with the history it has, and a manual
    /// request stays queued until there is something to compact.
    pub(super) async fn compact_for_turn<A: ProviderAdapter + Send + Sync + 'static>(
        &mut self,
        ctx: &LoopCtx<'_, A>,
        st: &mut LoopState<'_>,
        tools: &[Value],
        trigger: CompactionTrigger,
    ) -> Result<CompactionOutcome, ProviderError> {
        let policy = self.compaction_policy();
        if self.is_already_compacted(st.messages) {
            return Ok(CompactionOutcome::Skipped);
        }
        let soft_window = ctx
            .client
            .adapter()
            .soft_compaction_window_cap()
            .map_or(st.config.context_window_tokens, |cap| {
                st.config.context_window_tokens.min(cap)
            });
        let effective_settings = policy.effective_settings_for_window(soft_window);
        let Some(mut preparation) =
            prepare_compaction(st.messages, &effective_settings, trigger.usage)
        else {
            return Ok(CompactionOutcome::Skipped);
        };
        // Keep the policy's configured reserve for summary output sizing even
        // when the trigger threshold bumped `effective_settings.reserve_tokens`
        // for >= 400k windows.
        preparation.settings.reserve_tokens = policy.reserve_tokens;
        let instructions = self
            .compaction_handle
            .as_ref()
            .and_then(CompactionHandle::manual_instructions)
            .filter(|text| !text.trim().is_empty());

        // Wave 4: apply a pre-computed speculative checkpoint instantaneously
        // when no custom `/compact <instructions>` override was given. If a
        // mid-run speculative compaction is already in-flight, await it rather
        // than launching a second duplicate foreground compaction LLM call.
        let mut partial_speculative_applied = false;
        let mut partial_delta_is_small = false;
        if instructions.is_none() {
            if let Some((spec_cancel, join)) = st.mid_run_speculative.take() {
                if !join.is_finished() {
                    let parent_cancel = self.cancellation.clone();
                    let spec_abort = join.abort_handle();
                    tokio::pin!(join);
                    tokio::select! {
                        _ = tokio::time::timeout(std::time::Duration::from_secs(25), &mut join) => {}
                        _ = CancellationToken::cancelled_or_pending(parent_cancel) => {
                            spec_cancel.cancel();
                            spec_abort.abort();
                            return Ok(CompactionOutcome::Cancelled);
                        }
                    }
                    if !join.is_finished() {
                        spec_cancel.cancel();
                        spec_abort.abort();
                    }
                }
            }
            let prefix_fp = canonical_prefix_fingerprint(
                &st.messages[..preparation.first_kept_index],
            );
            if let Some(spec) = self.compaction_handle.as_ref().and_then(|handle| {
                handle.take_exact_speculative(&prefix_fp, preparation.first_kept_index)
            }) {
                return self.apply_speculative(
                    ctx,
                    st,
                    tools,
                    &policy,
                    (trigger.reason, trigger.build_next_request),
                    preparation,
                    spec,
                );
            }
            if let Some(spec) = self.compaction_handle.as_ref().and_then(|handle| {
                handle.peek_partial_speculative(st.messages, preparation.first_kept_index)
            }) {
                // Rolling compaction: at the automatic threshold, a checkpoint
                // that already brings the context under 70% of the trigger
                // (respecting `soft_compaction_window_cap`) is taken at its
                // earlier cut. No summarizer call; what it leaves is summarized
                // by the next compaction.
                let soft_window = ctx
                    .client
                    .adapter()
                    .soft_compaction_window_cap()
                    .map_or(st.config.context_window_tokens, |cap| {
                        st.config.context_window_tokens.min(cap)
                    });
                let soft_settings = policy.effective_settings_for_window(soft_window);
                let limit = soft_window.saturating_sub(soft_settings.reserve_tokens);
                let estimated_after = if trigger.reason == CompactionReason::Threshold {
                    let summary_msg = crate::context::compaction_summary_message(&spec.summary);
                    let fixed = Self::fixed_context_tokens(ctx.client.adapter(), tools);
                    let prefix_sys: u64 = st.messages[..spec.first_kept_index]
                        .iter()
                        .filter(|m| matches!(m.role.as_str(), "system" | "developer"))
                        .map(crate::context::estimate_tokens)
                        .sum();
                    let tail_tokens: u64 = st.messages[spec.first_kept_index..]
                        .iter()
                        .map(crate::context::estimate_tokens)
                        .sum();
                    fixed
                        .saturating_add(prefix_sys)
                        .saturating_add(crate::context::estimate_tokens(&summary_msg))
                        .saturating_add(tail_tokens)
                } else {
                    u64::MAX
                };
                if trigger.reason == CompactionReason::Threshold
                    && estimated_after.saturating_mul(10) < limit.saturating_mul(7)
                {
                    if let Some(spec) = self.compaction_handle.as_ref().and_then(|handle| {
                        handle.take_partial_speculative(st.messages, preparation.first_kept_index)
                    }) {
                        preparation.first_kept_index = spec.first_kept_index;
                        let mut spec_file_ops = crate::context::FileOperations::new();
                        spec_file_ops.add_previous(&crate::context::FileLists {
                            read_files: spec.read_files.clone(),
                            modified_files: spec.modified_files.clone(),
                        });
                        preparation.file_ops = spec_file_ops;
                        return self.apply_speculative(
                            ctx,
                            st,
                            tools,
                            &policy,
                            (trigger.reason, trigger.build_next_request),
                            preparation,
                            spec,
                        );
                    }
                }
                let history_end = if preparation.is_split_turn {
                    find_turn_start_index(st.messages, preparation.first_kept_index, 0)
                        .unwrap_or(preparation.first_kept_index)
                } else {
                    preparation.first_kept_index
                };
                if spec.first_kept_index < history_end && !preparation.messages_to_summarize.is_empty() {
                    let full_history_bytes: usize = preparation
                        .messages_to_summarize
                        .iter()
                        .map(|m| m.content.len())
                        .sum();
                    preparation.previous_summary = Some(spec.summary);
                    preparation.messages_to_summarize = st.messages
                        [spec.first_kept_index..history_end]
                        .iter()
                        .filter(|message| !matches!(message.role.as_str(), "system" | "developer"))
                        .cloned()
                        .collect();
                    let delta_bytes: usize = preparation
                        .messages_to_summarize
                        .iter()
                        .map(|m| m.content.len())
                        .sum();
                    partial_delta_is_small = delta_bytes.saturating_mul(2) < full_history_bytes;
                    partial_speculative_applied = true;
                }
            }
        } else if let Some((spec_cancel, join)) = st.mid_run_speculative.take() {
            spec_cancel.cancel();
            join.abort();
        }

        push_runtime_event(
            &mut self.app,
            &mut st.next_seq,
            crate::EventKind::ProviderPhase {
                phase: ProviderPhase::Compacting,
                elapsed_ms: 0,
                detail: None,
            },
        )?;
        let started = Instant::now();
        let (try_in_place, fast_model) =
            self.resolve_compaction_routing(ctx.client.adapter(), st, &policy);
        let skip_in_place_for_small_delta =
            partial_speculative_applied && (partial_delta_is_small || fast_model.is_some());
        let (working_set, pre_elided) = if !try_in_place || skip_in_place_for_small_delta {
            // Polling `ws_fut` first spawns `git diff --stat` in the OS, overlapping
            // it with CPU cloning and elision of the serialized compaction copy.
            let ws_fut = self.collect_compaction_working_set(
                ctx.cwd,
                ctx.mode.allows_mutation() && st.had_mutation,
            );
            let (ws, elided) = tokio::join!(ws_fut, async {
                prepare_elided_compaction_copy(&preparation)
            });
            (ws, elided)
        } else {
            let ws = self
                .collect_compaction_working_set(
                    ctx.cwd,
                    ctx.mode.allows_mutation() && st.had_mutation,
                )
                .await;
            (ws, None)
        };
        let effective_instructions =
            merge_compaction_instructions(instructions.as_deref(), working_set.as_deref());
        let in_place = if try_in_place && !skip_in_place_for_small_delta {
            self.summarize_in_place(
                ctx,
                st,
                tools,
                &preparation,
                effective_instructions.as_deref(),
            )
            .await
        } else {
            Ok(None)
        };
        let answers = match in_place {
            Ok(Some(answer)) => Ok(SummaryAnswers {
                history: None,
                turn_prefix: None,
                in_place_combined: Some(answer.text),
                usage: answer.usage,
            }),
            Ok(None) if self.is_cancelled() => Err(ProviderError::Cancelled),
            Ok(None) => {
                self.run_summary_calls_for_preparation(
                    ctx,
                    st,
                    &preparation,
                    pre_elided.as_ref(),
                    effective_instructions.as_deref(),
                    fast_model,
                )
                .await
            }
            Err(error) => Err(error),
        };
        let result = if self.is_cancelled() {
            Ok(CompactionOutcome::Cancelled)
        } else {
            answers.and_then(|answers| {
                self.finalize_compaction(
                    ctx,
                    st,
                    tools,
                    &policy,
                    CompactionResultInputs {
                        reason: trigger.reason,
                        preparation,
                        answers,
                        started,
                        build_next_request: trigger.build_next_request,
                    },
                )
            })
        };
        // A failed or cancelled compaction does not leave its manual request
        // queued: it would run again on the next prompt.
        if result.is_err() || matches!(result, Ok(CompactionOutcome::Cancelled)) {
            if let Some(handle) = &self.compaction_handle {
                handle.clear_manual();
            }
        }
        if matches!(result, Ok(CompactionOutcome::Cancelled)) {
            st.next_seq = self.observed_next_seq(st.next_seq);
        }
        result
    }

    /// Finishes a compaction from a stored checkpoint, with no summarizer call.
    #[allow(clippy::too_many_arguments)]
    fn apply_speculative<A: ProviderAdapter>(
        &mut self,
        ctx: &LoopCtx<'_, A>,
        st: &mut LoopState<'_>,
        tools: &[Value],
        policy: &CompactionPolicy,
        (reason, build_next_request): (CompactionReason, bool),
        preparation: CompactionPreparation,
        spec: SpeculativeCompaction,
    ) -> Result<CompactionOutcome, ProviderError> {
        let answers = SummaryAnswers {
            history: None,
            turn_prefix: None,
            in_place_combined: Some(spec.summary),
            usage: crate::UsageBreakdown {
                uncached_input_tokens: spec.input_tokens,
                output_tokens: spec.output_tokens,
                ..crate::UsageBreakdown::default()
            },
        };
        let result = self.finalize_compaction(
            ctx,
            st,
            tools,
            policy,
            CompactionResultInputs {
                reason,
                preparation,
                answers,
                started: Instant::now(),
                build_next_request,
            },
        );
        if result.is_err() {
            if let Some(handle) = &self.compaction_handle {
                handle.clear_manual();
            }
        }
        result
    }

    fn resolve_compaction_routing<A: ProviderAdapter>(
        &self,
        adapter: &A,
        st: &LoopState<'_>,
        policy: &CompactionPolicy,
    ) -> (bool, Option<(String, u64)>) {
        let provider_name = crate::provider::provider_kind_name(adapter.kind());
        let active_model = adapter.model();
        let warm_cache = self.compaction_handle.as_ref().is_some_and(|handle| {
            handle.has_warm_cache(provider_name, active_model, current_unix_secs())
        });
        let fast_model = match &policy.summary_model {
            SummaryModelPolicy::Same => None,
            SummaryModelPolicy::Explicit(model_id) => {
                let failed = self
                    .compaction_handle
                    .as_ref()
                    .is_some_and(|handle| handle.is_fast_model_failed(provider_name, model_id));
                (!failed).then(|| (model_id.clone(), st.config.context_window_tokens))
            }
            SummaryModelPolicy::Auto => adapter
                .fast_compaction_model()
                .filter(|(fast_id, _)| {
                    !self
                        .compaction_handle
                        .as_ref()
                        .is_some_and(|handle| handle.is_fast_model_failed(provider_name, fast_id))
                })
                .map(|(fast_id, fast_window)| (fast_id.to_owned(), fast_window)),
        };
        let try_in_place = !matches!(policy.summary_model, SummaryModelPolicy::Explicit(_))
            && adapter.stream_wire() != crate::provider::StreamWire::Acp
            && (warm_cache || fast_model.is_none());
        (try_in_place, fast_model)
    }

    /// Runs a side-effect-free speculative compaction over the live history so a
    /// subsequent automatic threshold compaction or bare `/compact` finishes in
    /// < 5 ms. Never emits UI events, mutates session history, or touches journals.
    pub(super) async fn run_speculative_compaction_inner<A: ProviderAdapter + Send + Sync + 'static>(
        &mut self,
        ctx: &LoopCtx<'_, A>,
        messages: &mut Vec<ProviderMessage>,
        config: AgentLoopConfig,
        anchor: Option<UsageAnchor>,
        channel: mode::ChannelFrame,
        had_mutation: bool,
    ) -> Result<Option<SpeculativeCompaction>, ProviderError> {
        let saved_sender = self.app.replace_event_sender(None);
        let saved_journal = self.app.run_journal.take();
        let next_seq = self.observed_next_seq(1);
        let result = self
            .run_speculative_compaction_body(
                ctx,
                messages,
                config,
                anchor,
                channel,
                next_seq,
                had_mutation,
            )
            .await;
        self.app.replace_event_sender(saved_sender);
        self.app.run_journal = saved_journal;
        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_speculative_compaction_body<A: ProviderAdapter + Send + Sync + 'static>(
        &mut self,
        ctx: &LoopCtx<'_, A>,
        messages: &mut Vec<ProviderMessage>,
        config: AgentLoopConfig,
        anchor: Option<UsageAnchor>,
        channel: mode::ChannelFrame,
        next_seq: u64,
        had_mutation: bool,
    ) -> Result<Option<SpeculativeCompaction>, ProviderError> {
        let policy = self.compaction_policy();
        if self.is_cancelled() || !config.context_compaction_enabled || !policy.enabled || !policy.speculative {
            return Ok(None);
        }
        if self.is_already_compacted(messages) {
            return Ok(None);
        }
        let tools = self.workspace_tool_definitions_for(
            ctx.mode,
            ctx.cwd,
            config.stable_tool_envelope,
        );
        let mut st = LoopState::new(messages, next_seq, config, anchor, channel);
        st.had_mutation = had_mutation;
        let usage = self.context_usage(ctx.client.adapter(), &st, &tools);
        let soft_window = ctx
            .client
            .adapter()
            .soft_compaction_window_cap()
            .map_or(st.config.context_window_tokens, |cap| {
                st.config.context_window_tokens.min(cap)
            });
        let effective_settings = policy.effective_settings_for_window(soft_window);
        let Some(mut preparation) = prepare_compaction(st.messages, &effective_settings, usage)
        else {
            return Ok(None);
        };
        preparation.settings.reserve_tokens = policy.reserve_tokens;
        let prefix_fp =
            canonical_prefix_fingerprint(&st.messages[..preparation.first_kept_index]);
        if self
            .compaction_handle
            .as_ref()
            .is_some_and(|handle| handle.has_speculative_for(&prefix_fp, preparation.first_kept_index))
        {
            return Ok(None);
        }
        let working_set = self
            .collect_compaction_working_set(ctx.cwd, ctx.mode.allows_mutation() && st.had_mutation)
            .await;
        let (try_in_place, fast_model) =
            self.resolve_compaction_routing(ctx.client.adapter(), &st, &policy);
        let in_place = if try_in_place {
            self.summarize_in_place(ctx, &mut st, &tools, &preparation, working_set.as_deref())
                .await
        } else {
            Ok(None)
        };
        let answers = match in_place {
            Ok(Some(answer)) => SummaryAnswers {
                history: None,
                turn_prefix: None,
                in_place_combined: Some(answer.text),
                usage: answer.usage,
            },
            Ok(None) if self.is_cancelled() => return Ok(None),
            Ok(None) => {
                self.run_summary_calls_for_preparation(
                    ctx,
                    &mut st,
                    &preparation,
                    None,
                    working_set.as_deref(),
                    fast_model,
                )
                .await?
            }
            Err(error) => return Err(error),
        };
        if self.is_cancelled() {
            return Ok(None);
        }
        let raw_text = match answers.in_place_combined {
            Some(combined) => combined,
            None => preparation
                .assemble_summary(answers.history.as_deref(), answers.turn_prefix.as_deref())
                .map_err(|message| ProviderError::invalid(message))?,
        };
        let redacted = self.redact_sensitive(&raw_text);
        let file_lists = crate::context::compute_file_lists(&preparation.file_ops);
        let open_todos = self.collect_open_todo_labels();
        let summary = crate::context::validate_and_repair_summary(
            &redacted,
            &file_lists.modified_files,
            &open_todos,
        );
        Ok(Some(SpeculativeCompaction {
            canonical_prefix_fingerprint: prefix_fp,
            first_kept_index: preparation.first_kept_index,
            summary,
            read_files: file_lists.read_files,
            modified_files: file_lists.modified_files,
            tokens_before: preparation.tokens_before,
            input_tokens: answers.usage.total_input_tokens(),
            output_tokens: answers.usage.output_tokens,
            created_at_unix_secs: current_unix_secs(),
        }))
    }

    /// The history summary asked for in place: the turn's own request (its
    /// system prompt, tools and channel overlay over the history before the
    /// cut, which the provider has just cached) followed by the summary
    /// instruction, so that history is read from the cache instead of being
    /// sent again as one serialized message. Only where Slim steers the
    /// provider's prompt cache (a cache key or explicit breakpoints): there
    /// the prefix is known to be cached. `None` when it does not apply, does
    /// not fit or brings no usable summary (a tool call among them); the
    /// serialized summary then runs as before.
    async fn summarize_in_place<A: ProviderAdapter>(
        &mut self,
        ctx: &LoopCtx<'_, A>,
        st: &mut LoopState<'_>,
        tools: &[Value],
        preparation: &CompactionPreparation,
        instructions: Option<&str>,
    ) -> Result<Option<SummaryAnswer>, ProviderError> {
        let adapter = ctx.client.adapter();
        let capabilities = adapter.capabilities();
        let provider_name = crate::provider::provider_kind_name(adapter.kind());
        let has_observed_warm_cache = self.compaction_handle.as_ref().is_some_and(|handle| {
            handle.has_warm_cache(provider_name, adapter.model(), current_unix_secs())
        });
        if adapter.stream_wire() == crate::provider::StreamWire::Acp
            || !(capabilities.supports_prompt_cache_key
                || capabilities.supports_explicit_cache_breakpoints
                || capabilities.supports_prompt_cache_options
                || has_observed_warm_cache)
        {
            return Ok(None);
        }
        let Some((prompt, output_cap)) = preparation.in_place_summary_prompt(instructions) else {
            return Ok(None);
        };
        let Some(prefix) = st.messages.get(..preparation.first_kept_index) else {
            return Ok(None);
        };
        let mut messages = prefix.to_vec();
        // Avoid consecutive `user` messages when the cut lands right after a
        // steer/reminder user message.
        if let Some(last) = messages.last_mut().filter(|m| m.role == "user") {
            if !last.content.is_empty() {
                last.content.push_str("\n\n");
            }
            last.content.push_str(&prompt);
        } else {
            messages.push(ProviderMessage::user(prompt));
        }
        let calibration_eligible = messages_are_text_only(&messages);
        let Ok(request) = self
            .prepare_loop_request(ctx.client, &mut messages, tools, ctx.mode, &st.channel)
            .and_then(|request| ctx.client.prepare_in_place_compaction(request, output_cap))
        else {
            return Ok(None);
        };
        let provider = crate::provider::provider_kind_name(adapter.kind());
        let model = adapter.model();
        let window = st.config.context_window_tokens;
        let estimated_chars = request
            .serialized_chars
            .saturating_sub(super::request_estimate::image_payload_discount_chars(&messages));
        let estimated_tokens =
            self.token_estimator
                .estimate(provider, model, estimated_chars);
        let output_room = request.output_token_limit().unwrap_or(output_cap);
        if estimated_tokens.saturating_add(output_room) > window {
            return Ok(None);
        }
        let request = if capabilities.supports_previous_response_id {
            request.with_estimated_tokens(estimated_tokens)
        } else {
            request
                .with_estimated_tokens(estimated_tokens)
                .with_turn_routing(&st.routing)
        };
        let ProviderRequestComponents {
            system_bytes,
            tool_schema_bytes,
            history_bytes,
            tool_result_bytes,
            ..
        } = request.components;
        let snapshot = SummarySnapshotMeta {
            provider: provider.into(),
            model: model.into(),
            system_bytes,
            history_bytes,
            tool_result_bytes,
            serialized_chars: request.serialized_chars,
            estimated_tokens,
            context_window_tokens: window,
            sent_output_limit: request.output_token_limit(),
        };
        if push_runtime_event(
            &mut self.app,
            &mut st.next_seq,
            crate::EventKind::ContextSnapshot {
                request_kind: crate::RequestKind::Compaction,
                provider: provider.into(),
                model: model.into(),
                system_bytes,
                tool_schema_bytes,
                history_bytes,
                tool_result_bytes,
                serialized_chars: request.serialized_chars,
                estimated_tokens,
                context_window_tokens: window,
                context_tokens: estimated_tokens,
            },
        )
        .is_err()
        {
            return Ok(None);
        }
        let call = PreparedSummaryCall {
            request,
            estimated_tokens,
            snapshot,
        };
        let raw = execute_summary_stream(
            ctx.client,
            call,
            self.cancellation.clone(),
            self.app.run_journal.clone(),
            self.app.event_sender(),
            calibration_eligible,
        )
        .await;
        let result = self.finish_summary_stream(raw, &mut st.next_seq);
        st.next_seq = self.observed_next_seq(st.next_seq);
        match result {
            Ok(answer) => Ok(Some(answer)),
            Err(_) if self.is_cancelled() => Err(ProviderError::Cancelled),
            Err(error) if should_fallback_from_in_place_summary(&error) => {
                let _ = push_runtime_event(
                    &mut self.app,
                    &mut st.next_seq,
                    crate::EventKind::ProviderPhase {
                        phase: ProviderPhase::Compacting,
                        elapsed_ms: 0,
                        detail: Some(format!(
                            "in-place summary unavailable ({}); summarizing the serialized history",
                            provider_retry_reason(&error)
                        )),
                    },
                );
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// Summarizes the preparation's spans with cache-aware fast-model routing
    /// and automatic transparent fallback to the session's active model if the
    /// fast sibling is rejected by the provider.
    async fn run_summary_calls_for_preparation<A: ProviderAdapter>(
        &mut self,
        ctx: &LoopCtx<'_, A>,
        st: &mut LoopState<'_>,
        preparation: &CompactionPreparation,
        pre_elided: Option<&CompactionPreparation>,
        instructions: Option<&str>,
        fast_model: Option<(String, u64)>,
    ) -> Result<SummaryAnswers, ProviderError> {
        let model_override = fast_model
            .as_ref()
            .map(|(model, window)| (model.as_str(), *window));
        match self
            .run_summary_calls_inner(
                ctx,
                st,
                preparation,
                pre_elided,
                instructions,
                model_override,
            )
            .await
        {
            Ok(answers) => Ok(answers),
            Err(error)
                if model_override.is_some()
                    && !self.is_cancelled()
                    && is_fast_model_rejection(&error) =>
            {
                if let (Some(handle), Some((fast_id, _))) =
                    (&self.compaction_handle, fast_model.as_ref())
                {
                    let provider_name = crate::provider::provider_kind_name(ctx.client.adapter().kind());
                    handle.mark_fast_model_failed(provider_name, fast_id);
                }
                self.run_summary_calls_inner(ctx, st, preparation, pre_elided, instructions, None)
                    .await
            }
            Err(error) => Err(error),
        }
    }

    async fn run_summary_calls_inner<A: ProviderAdapter>(
        &mut self,
        ctx: &LoopCtx<'_, A>,
        st: &mut LoopState<'_>,
        preparation: &CompactionPreparation,
        pre_elided: Option<&CompactionPreparation>,
        instructions: Option<&str>,
        model_override: Option<(&str, u64)>,
    ) -> Result<SummaryAnswers, ProviderError> {
        let local_elided = if pre_elided.is_some() {
            None
        } else {
            prepare_elided_compaction_copy(preparation)
        };
        let serialized_prep = pre_elided
            .or(local_elided.as_ref())
            .unwrap_or(preparation);
        let requests = serialized_prep.summary_requests(instructions);
        let mut answers = SummaryAnswers::default();
        let mut truncation_raises = 0_u32;
        let target_override = model_override.map(|(model, _)| model);
        let effective_window = model_override
            .map(|(_, window)| st.config.context_window_tokens.min(window))
            .unwrap_or(st.config.context_window_tokens);

        // When both history and turn_prefix exist and each fits a single call,
        // run them concurrently via `tokio::join!` instead of serially (~45% faster).
        if let (Some(hist_req), Some(prefix_req)) =
            (requests.history.as_ref(), requests.turn_prefix.as_ref())
        {
            let fits_single = |req: &SummaryRequest, span: &[ProviderMessage]| {
                if span.len() <= 1 {
                    return true;
                }
                let provider = crate::provider::provider_kind_name(ctx.client.adapter().kind());
                let model = target_override.unwrap_or_else(|| ctx.client.adapter().model());
                let output_room = req.max_output_tokens.min(st.config.context_reserve_tokens);
                let approx = self
                    .token_estimator
                    .estimate(provider, model, req.prompt.len() as u64);
                approx.saturating_add(output_room) <= effective_window
            };
            if fits_single(hist_req, &serialized_prep.messages_to_summarize)
                && fits_single(prefix_req, &serialized_prep.turn_prefix_messages)
            {
                let limits = (effective_window, st.config.context_reserve_tokens);
                let hist_call = self.build_summary_call(
                    ctx.client,
                    hist_req,
                    limits,
                    None,
                    target_override,
                )?;
                let prefix_call = self.build_summary_call(
                    ctx.client,
                    prefix_req,
                    limits,
                    None,
                    target_override,
                )?;
                let cancel = self.cancellation.clone();
                let journal = self.app.run_journal.clone();
                let live = self.app.event_sender();
                let (raw_hist, raw_prefix) = tokio::join!(
                    execute_summary_stream(ctx.client, hist_call, cancel.clone(), journal.clone(), live.clone(), true),
                    execute_summary_stream(ctx.client, prefix_call, cancel, journal, live, true),
                );
                st.next_seq = self.observed_next_seq(st.next_seq);
                // Record telemetry and completion events for BOTH completed sibling
                // streams before propagating any retry or error on either leg.
                let hist_initial = self.finish_parallel_leg(raw_hist, &mut st.next_seq)?;
                let prefix_initial = self.finish_parallel_leg(raw_prefix, &mut st.next_seq)?;
                let hist_answer = self
                    .resolve_or_retry_leg(
                        ctx,
                        st,
                        hist_req,
                        hist_initial,
                        effective_window,
                        target_override,
                        &mut truncation_raises,
                    )
                    .await?;
                let prefix_answer = self
                    .resolve_or_retry_leg(
                        ctx,
                        st,
                        prefix_req,
                        prefix_initial,
                        effective_window,
                        target_override,
                        &mut truncation_raises,
                    )
                    .await?;
                answers.usage.absorb(hist_answer.usage);
                answers.usage.absorb(prefix_answer.usage);
                answers.history = Some(hist_answer.text);
                answers.turn_prefix = Some(prefix_answer.text);
                return Ok(answers);
            }
        }

        if let Some(request) = &requests.history {
            let answer = self
                .summarize_span_or_chunked(
                    ctx,
                    st,
                    request,
                    &serialized_prep.messages_to_summarize,
                    serialized_prep.settings.reserve_tokens,
                    instructions,
                    serialized_prep.previous_summary.as_deref(),
                    model_override,
                    &mut truncation_raises,
                )
                .await?;
            answers.usage.absorb(answer.usage);
            answers.history = Some(answer.text);
        }
        if let Some(request) = &requests.turn_prefix {
            let answer = self
                .summarize_span_or_chunked(
                    ctx,
                    st,
                    request,
                    &serialized_prep.turn_prefix_messages,
                    serialized_prep.settings.reserve_tokens,
                    None,
                    None,
                    model_override,
                    &mut truncation_raises,
                )
                .await?;
            answers.usage.absorb(answer.usage);
            answers.turn_prefix = Some(answer.text);
        }
        Ok(answers)
    }

    fn finish_parallel_leg(
        &mut self,
        raw: RawSummaryStream,
        next_seq: &mut u64,
    ) -> Result<(Option<u64>, Result<SummaryAnswer, ProviderError>), ProviderError> {
        let sent_limit = raw.snapshot.sent_output_limit;
        self.emit_summary_snapshot(&raw.snapshot, next_seq)?;
        let outcome = self.finish_summary_stream(raw, next_seq);
        Ok((sent_limit, outcome))
    }

    #[allow(clippy::too_many_arguments)]
    async fn resolve_or_retry_leg<A: ProviderAdapter>(
        &mut self,
        ctx: &LoopCtx<'_, A>,
        st: &mut LoopState<'_>,
        request: &SummaryRequest,
        initial: (Option<u64>, Result<SummaryAnswer, ProviderError>),
        effective_window: u64,
        model_override: Option<&str>,
        truncation_raises: &mut u32,
    ) -> Result<SummaryAnswer, ProviderError> {
        let (sent_limit, outcome) = initial;
        match outcome {
            Ok(answer) => Ok(answer),
            Err(error)
                if !self.is_cancelled()
                    && *truncation_raises < MAX_COMPACTION_TRUNCATION_RAISES
                    && is_truncated_summary(&error) =>
            {
                let raise_cap = if sent_limit
                    .is_some_and(|sent| sent >= INITIAL_IN_PLACE_SUMMARY_MAX_TOKENS)
                {
                    request.max_output_tokens.max(32_768)
                } else {
                    request.max_output_tokens
                };
                let Some(raised) = sent_limit.and_then(|sent| {
                    raised_summary_limit(
                        sent,
                        raise_cap,
                        effective_window,
                        ctx.client.known_max_output_tokens(),
                    )
                }) else {
                    return Err(error);
                };
                *truncation_raises += 1;
                self.summarize_with_retry_from(
                    ctx,
                    st,
                    request,
                    effective_window,
                    model_override,
                    Some(raised),
                    truncation_raises,
                )
                .await
            }
            Err(error)
                if !self.is_cancelled()
                    && st.recovery.can_retry(st.recovery.compaction_recoveries)
                    && recoverable_provider_error(&error) =>
            {
                let delay = match provider_recovery_delay(
                    &error,
                    st.recovery.compaction_recoveries + 1,
                    st.recovery.provider_recovery_wait,
                    st.config.provider_recovery_backoff,
                ) {
                    Ok(delay) => delay,
                    Err(blocked) => {
                        return Err(annotate_provider_recovery_error(
                            blocked,
                            "compaction",
                            1,
                            st.recovery.automatic_recoveries,
                            st.recovery.compaction_recoveries,
                            "retry wait budget exhausted",
                        ))
                    }
                };
                st.recovery.compaction_recoveries += 1;
                st.recovery.automatic_recoveries += 1;
                st.recovery.provider_recovery_wait += delay;
                self.announce_retry(
                    &mut st.next_seq,
                    &error,
                    RetryNotice {
                        phase: ProviderPhase::Compacting,
                        detail: format!(
                            "Retrying foreground compaction ({}/{MAX_PROVIDER_RECOVERIES}); waiting {} ms",
                            st.recovery.compaction_recoveries,
                            delay.as_millis()
                        ),
                        attempt: st.recovery.compaction_recoveries,
                        limit: MAX_PROVIDER_RECOVERIES,
                        wait: delay,
                    },
                )?;
                if self.sleep_or_cancel(delay).await {
                    return Err(ProviderError::Cancelled);
                }
                self.summarize_with_retry(
                    ctx,
                    st,
                    request,
                    effective_window,
                    model_override,
                    truncation_raises,
                )
                .await
            }
            Err(error) => Err(error),
        }
    }

    /// Runs a single summary request when it fits the target window; when a
    /// multi-message span exceeds the window, partitions it into window-sized
    /// chunks, summarizes up to 4 chunks in parallel (Map), and merges them in
    /// one final Reduce call instead of serial rolling chains.
    #[allow(clippy::too_many_arguments)]
    async fn summarize_span_or_chunked<A: ProviderAdapter>(
        &mut self,
        ctx: &LoopCtx<'_, A>,
        st: &mut LoopState<'_>,
        full_request: &SummaryRequest,
        span_messages: &[ProviderMessage],
        reserve_tokens: u64,
        instructions: Option<&str>,
        initial_previous_summary: Option<&str>,
        model_override: Option<(&str, u64)>,
        truncation_raises: &mut u32,
    ) -> Result<SummaryAnswer, ProviderError> {
        let target_override = model_override.map(|(model, _)| model);
        let window = model_override
            .map(|(_, w)| st.config.context_window_tokens.min(w))
            .unwrap_or(st.config.context_window_tokens);
        let output_room = full_request
            .max_output_tokens
            .min(st.config.context_reserve_tokens);
        let provider = crate::provider::provider_kind_name(ctx.client.adapter().kind());
        let model = target_override.unwrap_or_else(|| ctx.client.adapter().model());
        let approx_tokens = self
            .token_estimator
            .estimate(provider, model, full_request.prompt.len() as u64);
        if span_messages.len() <= 1 || approx_tokens.saturating_add(output_room) <= window {
            return self
                .summarize_with_retry(
                    ctx,
                    st,
                    full_request,
                    window,
                    target_override,
                    truncation_raises,
                )
                .await;
        }
        let target_chunk_tokens = window
            .saturating_sub(output_room)
            .saturating_mul(55)
            .saturating_div(100)
            .max(2_048);
        let chunks = partition_messages_into_chunks(span_messages, target_chunk_tokens);
        let substantial_chunks = chunks
            .iter()
            .filter(|chunk| {
                let tokens: u64 = chunk
                    .iter()
                    .map(crate::context::estimate_tokens)
                    .sum();
                tokens >= 512
            })
            .count();
        if chunks.len() <= 1 || substantial_chunks < 2 {
            return self
                .summarize_with_retry(
                    ctx,
                    st,
                    full_request,
                    window,
                    target_override,
                    truncation_raises,
                )
                .await;
        }
        let chunk_requests: Vec<SummaryRequest> = chunks
            .iter()
            .map(|chunk| {
                crate::context::build_history_summary_request(
                    *chunk,
                    reserve_tokens,
                    instructions,
                    None,
                )
            })
            .collect();
        let limits = (window, st.config.context_reserve_tokens);
        let mut total_usage = crate::UsageBreakdown::default();
        let mut chunk_summaries = Vec::with_capacity(chunk_requests.len());

        for batch in chunk_requests.chunks(MAX_PARALLEL_COMPACTION_CHUNKS) {
            if self.is_cancelled() {
                return Err(ProviderError::Cancelled);
            }
            let mut prepared_batch = Vec::with_capacity(batch.len());
            for req in batch {
                prepared_batch.push(self.build_summary_call(
                    ctx.client,
                    req,
                    limits,
                    None,
                    target_override,
                )?);
            }
            let cancel = self.cancellation.clone();
            let journal = self.app.run_journal.clone();
            let live = self.app.event_sender();
            let futures = prepared_batch.into_iter().map(|call| {
                execute_summary_stream(ctx.client, call, cancel.clone(), journal.clone(), live.clone(), true)
            });
            let raws = futures_util::future::join_all(futures).await;
            st.next_seq = self.observed_next_seq(st.next_seq);
            let mut finished_legs = Vec::with_capacity(raws.len());
            for raw in raws {
                finished_legs.push(self.finish_parallel_leg(raw, &mut st.next_seq)?);
            }
            for (req, initial) in batch.iter().zip(finished_legs.into_iter()) {
                let answer = self
                    .resolve_or_retry_leg(
                        ctx,
                        st,
                        req,
                        initial,
                        window,
                        target_override,
                        truncation_raises,
                    )
                    .await?;
                total_usage.absorb(answer.usage);
                chunk_summaries.push(answer.text);
            }
        }

        let merge_request = build_chunk_merge_summary_request(
            &chunk_summaries,
            reserve_tokens,
            instructions,
            initial_previous_summary,
        );
        let merged = self
            .summarize_with_retry(
                ctx,
                st,
                &merge_request,
                window,
                target_override,
                truncation_raises,
            )
            .await?;
        total_usage.absorb(merged.usage);
        Ok(SummaryAnswer {
            text: merged.text,
            usage: total_usage,
        })
    }

    /// One summarization call, retried a bounded number of times on
    /// recoverable provider errors, and once with a higher output limit when
    /// the summary ran into the limit it was sent with (capped across the
    /// compaction by `MAX_COMPACTION_TRUNCATION_RAISES`).
    async fn summarize_with_retry<A: ProviderAdapter>(
        &mut self,
        ctx: &LoopCtx<'_, A>,
        st: &mut LoopState<'_>,
        request: &SummaryRequest,
        effective_window: u64,
        model_override: Option<&str>,
        truncation_raises: &mut u32,
    ) -> Result<SummaryAnswer, ProviderError> {
        self.summarize_with_retry_from(
            ctx,
            st,
            request,
            effective_window,
            model_override,
            None,
            truncation_raises,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn summarize_with_retry_from<A: ProviderAdapter>(
        &mut self,
        ctx: &LoopCtx<'_, A>,
        st: &mut LoopState<'_>,
        request: &SummaryRequest,
        effective_window: u64,
        model_override: Option<&str>,
        initial_raised_limit: Option<u64>,
        truncation_raises: &mut u32,
    ) -> Result<SummaryAnswer, ProviderError> {
        let mut attempts = 0_u32;
        let mut raised_limit = initial_raised_limit;
        loop {
            attempts += 1;
            let mut sent_limit = None;
            let result = self
                .summarize_once(
                    ctx.client,
                    request,
                    (effective_window, st.config.context_reserve_tokens),
                    raised_limit,
                    model_override,
                    (&mut st.next_seq, &mut sent_limit),
                )
                .await;
            match result {
                Err(error)
                    if raised_limit.is_none()
                        && *truncation_raises < MAX_COMPACTION_TRUNCATION_RAISES
                        && is_truncated_summary(&error)
                        && !self.is_cancelled() =>
                {
                    // Allow doubling when the initial cap was constrained by `INITIAL_IN_PLACE_SUMMARY_MAX_TOKENS` /
                    // `INITIAL_HISTORY_SUMMARY_MAX_TOKENS`, while honoring small explicit reserves (< 8k).
                    let raise_cap = if sent_limit.is_some_and(|sent| sent >= INITIAL_IN_PLACE_SUMMARY_MAX_TOKENS) {
                        request.max_output_tokens.max(32_768)
                    } else {
                        request.max_output_tokens
                    };
                    let Some(raised) = sent_limit.and_then(|sent| {
                        raised_summary_limit(
                            sent,
                            raise_cap,
                            effective_window,
                            ctx.client.known_max_output_tokens(),
                        )
                    }) else {
                        return Err(error);
                    };
                    st.next_seq = self.observed_next_seq(st.next_seq);
                    *truncation_raises += 1;
                    raised_limit = Some(raised);
                }
                Err(error)
                    if st.recovery.can_retry(st.recovery.compaction_recoveries)
                        && recoverable_provider_error(&error)
                        && !self.is_cancelled() =>
                {
                    st.next_seq = self.observed_next_seq(st.next_seq);
                    let delay = match provider_recovery_delay(
                        &error,
                        st.recovery.compaction_recoveries + 1,
                        st.recovery.provider_recovery_wait,
                        st.config.provider_recovery_backoff,
                    ) {
                        Ok(delay) => delay,
                        Err(blocked) => {
                            return Err(annotate_provider_recovery_error(
                                blocked,
                                "compaction",
                                attempts,
                                st.recovery.automatic_recoveries,
                                st.recovery.compaction_recoveries,
                                "retry wait budget exhausted",
                            ))
                        }
                    };
                    st.recovery.compaction_recoveries += 1;
                    st.recovery.automatic_recoveries += 1;
                    st.recovery.provider_recovery_wait += delay;
                    self.announce_retry(
                        &mut st.next_seq,
                        &error,
                        RetryNotice {
                            phase: ProviderPhase::Compacting,
                            detail: format!("Retrying foreground compaction ({compaction_recoveries}/{MAX_PROVIDER_RECOVERIES}); waiting {} ms", delay.as_millis(), compaction_recoveries = st.recovery.compaction_recoveries),
                            attempt: st.recovery.compaction_recoveries,
                            limit: MAX_PROVIDER_RECOVERIES,
                            wait: delay,
                        },
                    )?;
                    if self.sleep_or_cancel(delay).await {
                        return Err(ProviderError::Cancelled);
                    }
                }
                Err(error) if recoverable_provider_error(&error) => {
                    return Err(annotate_provider_recovery_error(
                        error,
                        "compaction",
                        attempts,
                        st.recovery.automatic_recoveries,
                        st.recovery.compaction_recoveries,
                        if st.recovery.automatic_recoveries >= MAX_AUTOMATIC_RECOVERIES {
                            "global automatic recovery limit reached"
                        } else {
                            "consecutive compaction recovery limit reached"
                        },
                    ));
                }
                result => return result,
            }
        }
    }

    /// Sends one summarization request and records every request event.
    async fn summarize_once<A: ProviderAdapter>(
        &mut self,
        client: &HttpProviderClient<A>,
        request: &SummaryRequest,
        limits: (u64, u64),
        raised_limit: Option<u64>,
        model_override: Option<&str>,
        (next_seq, sent_limit): (&mut u64, &mut Option<u64>),
    ) -> Result<SummaryAnswer, ProviderError> {
        let call = self.build_summary_call(client, request, limits, raised_limit, model_override)?;
        *sent_limit = call.request.output_token_limit();
        self.emit_summary_snapshot(&call.snapshot, next_seq)?;
        let raw = execute_summary_stream(
            client,
            call,
            self.cancellation.clone(),
            self.app.run_journal.clone(),
            self.app.event_sender(),
            true,
        )
        .await;
        self.finish_summary_stream(raw, next_seq)
    }

    fn emit_summary_snapshot(
        &mut self,
        snapshot: &SummarySnapshotMeta,
        next_seq: &mut u64,
    ) -> Result<(), ProviderError> {
        push_runtime_event(
            &mut self.app,
            next_seq,
            crate::EventKind::ContextSnapshot {
                request_kind: crate::RequestKind::Compaction,
                provider: snapshot.provider.clone(),
                model: snapshot.model.clone(),
                system_bytes: snapshot.system_bytes,
                tool_schema_bytes: 0,
                history_bytes: snapshot.history_bytes,
                tool_result_bytes: snapshot.tool_result_bytes,
                serialized_chars: snapshot.serialized_chars,
                estimated_tokens: snapshot.estimated_tokens,
                context_window_tokens: snapshot.context_window_tokens,
                context_tokens: snapshot.estimated_tokens,
            },
        )
    }

    fn finish_summary_stream(
        &mut self,
        mut raw: RawSummaryStream,
        next_seq: &mut u64,
    ) -> Result<SummaryAnswer, ProviderError> {
        self.record_compaction_stream(&mut raw.collected, raw.estimated_tokens, next_seq)?;
        if raw.early_tool_abort {
            push_runtime_event(
                &mut self.app,
                next_seq,
                crate::EventKind::RequestCompleted {
                    provider_latency_ms: raw.latency_ms,
                    cancelled: false,
                    failed: true,
                },
            )?;
            self.calibrate_latest_request(raw.calibration_eligible, raw.cache_ttl_secs);
            return Err(ProviderError::invalid("summary provider attempted to call a tool"));
        }
        let validation_result = if raw.stream_result.is_ok() {
            raw.collected.validate()
        } else {
            Ok(())
        };
        let request_failed = raw.stream_result.is_err() || validation_result.is_err();
        let request_cancelled = matches!(&raw.stream_result, Err(ProviderError::Cancelled));
        push_runtime_event(
            &mut self.app,
            next_seq,
            crate::EventKind::RequestCompleted {
                provider_latency_ms: raw.latency_ms,
                cancelled: request_cancelled,
                failed: request_failed,
            },
        )?;
        self.calibrate_latest_request(raw.calibration_eligible, raw.cache_ttl_secs);
        if let Err(error) = raw.stream_result {
            return Err(self.redact_provider_error(error));
        }
        validation_result?;
        Ok(SummaryAnswer {
            text: raw.collected.text,
            usage: raw.collected.usage,
        })
    }

    /// Builds the wire request of a summarization call without emitting UI
    /// events yet so concurrent calls can prepare cleanly before running.
    fn build_summary_call<A: ProviderAdapter>(
        &self,
        client: &HttpProviderClient<A>,
        request: &SummaryRequest,
        (window, reserve): (u64, u64),
        raised_limit: Option<u64>,
        model_override: Option<&str>,
    ) -> Result<PreparedSummaryCall, ProviderError> {
        let provider = crate::provider::provider_kind_name(client.adapter().kind());
        let model = model_override.unwrap_or_else(|| client.adapter().model());
        let output_room = raised_limit.unwrap_or_else(|| request.max_output_tokens.min(reserve));
        let prepare = |request: &SummaryRequest| -> Result<(PreparedProviderRequest, u64), _> {
            let messages = request.messages();
            let prepared = match raised_limit {
                Some(limit) => client.prepare_compaction_messages_with_model(
                    &messages,
                    limit,
                    true,
                    model_override,
                )?,
                None => client.prepare_compaction_messages_with_model(
                    &messages,
                    request.max_output_tokens,
                    false,
                    model_override,
                )?,
            };
            let tokens = self
                .token_estimator
                .estimate(provider, model, prepared.serialized_chars);
            Ok::<_, ProviderError>((prepared, tokens))
        };
        let fits = |tokens: u64| tokens.saturating_add(output_room) <= window;

        let (mut prepared, mut estimated_tokens) = prepare(request)?;
        if !fits(estimated_tokens) {
            let fixed = request.prompt.len() - request.conversation_bytes();
            let mut smallest = request.clone();
            smallest.bound_conversation(fixed);
            let (smallest_request, smallest_tokens) = prepare(&smallest)?;
            if !fits(smallest_tokens) {
                return Err(ProviderError::invalid("compaction request still exceeds context window"));
            }
            let (small_len, full_len) = (smallest.prompt.len(), request.prompt.len());
            if small_len >= full_len {
                (prepared, estimated_tokens) = (smallest_request, smallest_tokens);
            } else {
                let growth_per_mille = u128::from(
                    prepared
                        .serialized_chars
                        .saturating_sub(smallest_request.serialized_chars),
                ) * 1_100
                    / full_len.saturating_sub(small_len).max(1) as u128;
                let modeled_tokens = |length: usize| {
                    let grown =
                        length.saturating_sub(small_len) as u128 * growth_per_mille / 1_000;
                    let chars = u128::from(smallest_request.serialized_chars) + grown;
                    self.token_estimator.estimate(
                        provider,
                        model,
                        u64::try_from(chars).unwrap_or(u64::MAX),
                    )
                };
                let (mut low, mut high) = (small_len, full_len);
                while high.saturating_sub(low) > 256 {
                    let middle = low + (high - low) / 2;
                    if fits(modeled_tokens(middle)) {
                        low = middle;
                    } else {
                        high = middle;
                    }
                }
                (prepared, estimated_tokens) = (smallest_request, smallest_tokens);
                let mut length = low;
                for _ in 0..8 {
                    if length <= small_len {
                        break;
                    }
                    let mut trial = request.clone();
                    trial.bound_conversation(length);
                    let (trial_request, trial_tokens) = prepare(&trial)?;
                    if fits(trial_tokens) {
                        (prepared, estimated_tokens) = (trial_request, trial_tokens);
                        break;
                    }
                    length = small_len + (length - small_len) / 10 * 9;
                }
            }
        }
        prepared.estimated_tokens = estimated_tokens;
        let ProviderRequestComponents {
            system_bytes,
            history_bytes,
            tool_result_bytes,
            ..
        } = prepared.components;
        Ok(PreparedSummaryCall {
            snapshot: SummarySnapshotMeta {
                provider: provider.into(),
                model: model.into(),
                system_bytes,
                history_bytes,
                tool_result_bytes,
                serialized_chars: prepared.serialized_chars,
                estimated_tokens,
                context_window_tokens: window,
                sent_output_limit: prepared.output_token_limit(),
            },
            request: prepared,
            estimated_tokens,
        })
    }

    /// Records what the summary stream reported: latencies, the usage
    /// breakdown, and the terminal usage or its absence.
    fn record_compaction_stream(
        &mut self,
        collected: &mut CompactionSummary,
        estimated_input_tokens: u64,
        next_seq: &mut u64,
    ) -> Result<(), ProviderError> {
        if let Some(elapsed_ms) = collected.time_to_first_byte_ms {
            push_runtime_event(
                &mut self.app,
                next_seq,
                crate::EventKind::ProviderPhase {
                    phase: ProviderPhase::FirstByte,
                    elapsed_ms,
                    detail: None,
                },
            )?;
        }
        if let Some(elapsed_ms) = collected.time_to_first_semantic_ms {
            push_runtime_event(
                &mut self.app,
                next_seq,
                crate::EventKind::ProviderPhase {
                    phase: ProviderPhase::FirstSemantic,
                    elapsed_ms,
                    detail: None,
                },
            )?;
        }
        for usage in &collected.breakdown_events {
            push_runtime_event(
                &mut self.app,
                next_seq,
                crate::EventKind::UsageBreakdown { usage: *usage },
            )?;
        }
        if collected.usage_events.is_empty() {
            collected.usage.usage_unknown = true;
            push_runtime_event(
                &mut self.app,
                next_seq,
                crate::EventKind::CompactionUsageUnknown {
                    estimated_input_tokens,
                    reason: "terminal_usage_unavailable".into(),
                },
            )?;
        } else {
            for usage_event in &collected.usage_events {
                let kind = if usage_event.input_known && usage_event.output_known {
                    crate::EventKind::Usage {
                        input_tokens: usage_event.input_tokens,
                        output_tokens: usage_event.output_tokens,
                    }
                } else {
                    crate::EventKind::UsagePartial {
                        input_tokens: usage_event.input_tokens,
                        output_tokens: usage_event.output_tokens,
                        input_known: usage_event.input_known,
                        output_known: usage_event.output_known,
                    }
                };
                push_runtime_event(&mut self.app, next_seq, kind)?;
            }
        }
        Ok(())
    }

    /// Joins the answers, appends the file lists within the persistence
    /// limits, swaps the history, records the commit and announces the
    /// compaction.
    fn finalize_compaction<A: ProviderAdapter>(
        &mut self,
        ctx: &LoopCtx<'_, A>,
        st: &mut LoopState<'_>,
        tools: &[Value],
        policy: &CompactionPolicy,
        inputs: CompactionResultInputs,
    ) -> Result<CompactionOutcome, ProviderError> {
        let CompactionResultInputs {
            reason,
            preparation,
            answers,
            started,
            build_next_request,
        } = inputs;
        let text = match answers.in_place_combined {
            Some(combined) => combined,
            None => preparation
                .assemble_summary(answers.history.as_deref(), answers.turn_prefix.as_deref())
                .map_err(|message| ProviderError::invalid(message))?,
        };
        // The summarizer saw redacted history; its answer is redacted again
        // before it is stored or shown to the model.
        let text = self.redact_sensitive(&text);
        let file_lists = crate::context::compute_file_lists(&preparation.file_ops);
        let open_todos = self.collect_open_todo_labels();
        let text = crate::context::validate_and_repair_summary(
            &text,
            &file_lists.modified_files,
            &open_todos,
        );
        let fitted =
            fit_summary_for_persistence(&text, &preparation.file_ops, policy.summary_max_bytes)
                .map_err(|message| ProviderError::InvalidResponse { message })?;
        let first_kept_index = preparation.first_kept_index;
        let canonical_prefix_fingerprint =
            canonical_prefix_fingerprint(&st.messages[..first_kept_index]);
        let mut compacted = apply_compaction(st.messages, first_kept_index, &fitted.summary);
        // The rewritten history is a new prefix: the overlay is anchored again.
        let channel = self.rebuilt_channel_frame(ctx.mode, &compacted);
        let request = if build_next_request {
            Some(Box::new(self.prepare_loop_request(
                ctx.client,
                &mut compacted,
                tools,
                ctx.mode,
                &channel,
            )?))
        } else {
            None
        };
        let tokens_after = estimate_context_tokens(
            &compacted,
            ContextUsage {
                anchor: None,
                fixed_tokens: Self::fixed_context_tokens(ctx.client.adapter(), tools),
            },
        )
        .tokens;
        let duration_ms = elapsed_millis(started);
        push_runtime_event(
            &mut self.app,
            &mut st.next_seq,
            crate::EventKind::CompactionState {
                state: crate::context::CompactionStatus::Applied,
                reason,
                tokens_before: preparation.tokens_before,
                tokens_after,
                duration_ms,
            },
        )?;
        push_runtime_event(
            &mut self.app,
            &mut st.next_seq,
            crate::EventKind::CompactionCompleted,
        )?;
        if let Some(handle) = &self.compaction_handle {
            let commit = CompactionCommit {
                summary: fitted.summary,
                canonical_prefix_fingerprint,
                first_kept_index,
                tokens_before: preparation.tokens_before,
                tokens_after,
                input_tokens: answers.usage.total_input_tokens(),
                output_tokens: answers.usage.output_tokens,
                duration_ms,
                reason,
                read_files: fitted.files.read_files,
                modified_files: fitted.files.modified_files,
            };
            let (persisted, persist_error_detail) = match self.app.run_journal.as_ref() {
                None => (false, None),
                Some(journal) => match journal.lock() {
                    Ok(mut guard) => match guard.record_compaction_commit(&commit) {
                        Ok(saved) => (saved, None),
                        Err(error) => (
                            false,
                            Some(format!("failed to persist compaction commit: {error}")),
                        ),
                    },
                    Err(_) => (
                        false,
                        Some("failed to persist compaction commit: run journal lock poisoned".into()),
                    ),
                },
            };
            if let Some(detail) = persist_error_detail {
                let _ = push_runtime_event(
                    &mut self.app,
                    &mut st.next_seq,
                    crate::EventKind::ProviderPhase {
                        phase: ProviderPhase::Compacting,
                        elapsed_ms: 0,
                        detail: Some(detail),
                    },
                );
            }
            handle.commit_detailed_with_persisted(commit, persisted);
            handle.clear_manual();
            // The summary replaces what the last response's usage described.
            handle.clear_usage_anchor();
            handle.mark_compacted(&compacted);
        }
        *st.messages = compacted;
        st.channel = channel;
        st.usage_anchor = None;
        st.awaiting_response = true;
        // Compaction replaced the prefix, so queued deferred MCP promotions can
        // safely apply without an extra cache-bust penalty.
        self.flush_pending_mcp_promotions();
        self.frozen_promoted_direct_mcp_tools = Some(self.promoted_direct_mcp_tools.clone());
        st.governor.forget_compacted_evidence();
        Ok(CompactionOutcome::Applied(request))
    }

    pub(super) fn calibrate_latest_request(
        &mut self,
        calibration_eligible: bool,
        cache_ttl_secs: u64,
    ) {
        let events = self.app.events();
        let Some((start, provider, model, serialized_chars)) = events
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, event)| match &event.kind {
                crate::EventKind::ContextSnapshot {
                    provider,
                    model,
                    serialized_chars,
                    ..
                } => Some((index, provider.as_str(), model.as_str(), *serialized_chars)),
                _ => None,
            })
        else {
            return;
        };
        let ledger = UsageTotals::from_events(&events[start..], false);
        let Some(request) = ledger
            .requests
            .first()
            .filter(|request| !request.cancelled && !request.response_cache_hit)
        else {
            return;
        };
        if calibration_eligible
            && crate::provider::usage_measures_serialized_request(provider)
            && request.usable_for_calibration()
        {
            let total_input = request.total_input_tokens();
            self.token_estimator
                .observe(provider, model, serialized_chars, total_input);
            if let Some(handle) = &self.compaction_handle {
                handle.observe_token_calibration(provider, model, serialized_chars, total_input);
            }
        }
        let cached = request
            .cache_read_tokens
            .saturating_add(request.cache_write_tokens);
        if cached > 0 {
            self.prompt_cache_active = true;
            if let Some(handle) = &self.compaction_handle {
                handle.record_warm_cache(
                    provider,
                    model,
                    current_unix_secs(),
                    cache_ttl_secs,
                    cached,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{AnthropicAdapter, OpenAiCompatibleAdapter, ProviderConfig};

    #[test]
    fn effective_request_cache_ttl_secs_records_300s_vs_3600s_for_anthropic() {
        let official = AnthropicAdapter::new(ProviderConfig::anthropic(
            "https://api.anthropic.com/v1/messages",
            "claude-sonnet-4-6",
            "key",
        ))
        .expect("official anthropic adapter");
        assert_eq!(effective_request_cache_ttl_secs(&official, false), 300);
        assert_eq!(effective_request_cache_ttl_secs(&official, true), 3600);

        let custom = AnthropicAdapter::new(ProviderConfig::anthropic(
            "http://127.0.0.1:8080/v1/messages",
            "claude-sonnet-4-6",
            "key",
        ))
        .expect("custom anthropic adapter");
        assert_eq!(effective_request_cache_ttl_secs(&custom, false), 300);
        assert_eq!(effective_request_cache_ttl_secs(&custom, true), 300);

        let openai = OpenAiCompatibleAdapter::new(ProviderConfig::openai(
            "https://api.openai.com/v1/chat/completions",
            "gpt-5",
            "key",
        ))
        .expect("openai adapter");
        assert_eq!(
            effective_request_cache_ttl_secs(&openai, true),
            openai.warm_cache_ttl_secs()
        );

        let mut runtime = Runtime::new();
        let handle = CompactionHandle::default();
        runtime.set_compaction_handle(handle.clone());
        let mut seq = 1u64;
        push_runtime_event(
            &mut runtime.app,
            &mut seq,
            crate::EventKind::ContextSnapshot {
                request_kind: crate::RequestKind::ProviderTurn,
                provider: "anthropic".into(),
                model: "claude-sonnet-4-6".into(),
                system_bytes: 100,
                tool_schema_bytes: 100,
                history_bytes: 1000,
                tool_result_bytes: 0,
                serialized_chars: 1200,
                estimated_tokens: 300,
                context_window_tokens: 200_000,
                context_tokens: 300,
            },
        )
        .unwrap();
        push_runtime_event(
            &mut runtime.app,
            &mut seq,
            crate::EventKind::UsageBreakdown {
                usage: crate::UsageBreakdown {
                    uncached_input_tokens: 100,
                    cache_write_tokens: 0,
                    cache_read_tokens: 5_000,
                    output_tokens: 50,
                    ..Default::default()
                },
            },
        )
        .unwrap();

        runtime.calibrate_latest_request(false, effective_request_cache_ttl_secs(&official, false));
        let now = current_unix_secs();
        let short = handle.warm_caches(now);
        assert_eq!(short.len(), 1);
        assert_eq!(short[0].ttl_secs, 300);

        runtime.calibrate_latest_request(false, effective_request_cache_ttl_secs(&official, true));
        let promoted = handle.warm_caches(now);
        assert_eq!(promoted.len(), 1);
        assert_eq!(promoted[0].ttl_secs, 3600);
    }

    #[tokio::test]
    async fn summarize_in_place_429_does_not_immediately_run_unbacked_off_fallback() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let rate_limited = ProviderError::Http {
            status: 429,
            retry_after: None,
            message: "rate limited".into(),
        };
        assert!(!should_fallback_from_in_place_summary(&rate_limited));
        assert!(!should_fallback_from_in_place_summary(&ProviderError::Http {
            status: 503,
            retry_after: None,
            message: "overloaded".into(),
        }));
        assert!(!should_fallback_from_in_place_summary(&ProviderError::Cancelled));
        assert!(should_fallback_from_in_place_summary(&ProviderError::Http {
            status: 400,
            retry_after: None,
            message: "unsupported parameter".into(),
        }));

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let _ = listener.set_nonblocking(false);
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                let mut line = String::new();
                let mut len = 0usize;
                loop {
                    line.clear();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("content-length") {
                            len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                let mut body = vec![0u8; len];
                let _ = std::io::Read::read_exact(&mut reader, &mut body);
                let resp = r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#;
                write!(
                    stream,
                    "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nRetry-After: 120\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp}",
                    resp.len()
                )
                .unwrap();
                break;
            }
        });

        let root = crate::runtime::temp_root::TempRoot::new("in-place-429-no-fallback");
        let endpoint = format!("http://{addr}/v1/messages");
        let adapter = AnthropicAdapter::new(ProviderConfig::anthropic(
            &endpoint,
            "claude-sonnet-4-6",
            "key",
        ))
        .expect("anthropic adapter");
        let client = HttpProviderClient::new(adapter, std::time::Duration::from_secs(5))
            .expect("client");
        let mut runtime = Runtime::new();
        let handle = CompactionHandle::new(CompactionPolicy {
            enabled: true,
            reserve_tokens: 1_000,
            keep_recent_tokens: 100,
            summary_model: SummaryModelPolicy::Same,
            ..CompactionPolicy::default()
        });
        runtime.set_compaction_handle(handle);
        let mut messages = Vec::new();
        for i in 0..8 {
            messages.push(ProviderMessage::user(format!("user turn {i} {}", "a".repeat(300))));
            messages.push(ProviderMessage::assistant(
                format!("assistant turn {i} {}", "b".repeat(300)),
                Vec::new(),
            ));
        }
        let ctx = LoopCtx::new(&client, &[], crate::OperatingMode::Auto, &root, 0);
        let mut st = LoopState::new(
            &mut messages,
            1,
            AgentLoopConfig {
                context_window_tokens: 100_000,
                context_reserve_tokens: 1_000,
                ..AgentLoopConfig::default()
            },
            None,
            mode::ChannelFrame::default(),
        );
        let result = runtime
            .compact_for_turn(
                &ctx,
                &mut st,
                &[],
                CompactionTrigger {
                    reason: CompactionReason::Manual,
                    required: true,
                    usage: ContextUsage {
                        anchor: None,
                        fixed_tokens: 0,
                    },
                    build_next_request: false,
                },
            )
            .await;
        server.join().expect("server");
        assert!(result.is_err(), "429 must propagate instead of falling back");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "must NOT immediately fire unbacked-off fallback after in-place 429"
        );
    }

    #[test]
    fn finalize_compaction_keeps_compaction_recoveries_run_scoped_and_flushes_mcp() {
        let root = crate::runtime::temp_root::TempRoot::new("compaction-recoveries-run-scoped");
        let adapter = AnthropicAdapter::new(ProviderConfig::anthropic(
            "https://api.anthropic.com/v1/messages",
            "claude-sonnet-4-6",
            "key",
        ))
        .expect("anthropic adapter");
        let client = HttpProviderClient::new(adapter, std::time::Duration::from_secs(5))
            .expect("client");
        let mut runtime = Runtime::new();
        runtime.prompt_cache_active = true;
        runtime.promote_mcp_direct_tool("mcp__srv__deferred", None);
        assert!(runtime
            .pending_promoted_direct_mcp_tools
            .contains("mcp__srv__deferred"));

        let policy = CompactionPolicy {
            enabled: true,
            reserve_tokens: 1_000,
            keep_recent_tokens: 100,
            ..CompactionPolicy::default()
        };
        let mut messages = Vec::new();
        for i in 0..6 {
            messages.push(ProviderMessage::user(format!("u{i} {}", "x".repeat(250))));
            messages.push(ProviderMessage::assistant(
                format!("a{i} {}", "y".repeat(250)),
                Vec::new(),
            ));
        }
        let prep = prepare_compaction(
            &messages,
            &policy.settings(),
            ContextUsage {
                anchor: None,
                fixed_tokens: 0,
            },
        )
        .expect("preparation");
        let ctx = LoopCtx::new(&client, &[], crate::OperatingMode::Auto, &root, 0);
        let mut st = LoopState::new(
            &mut messages,
            1,
            AgentLoopConfig {
                context_window_tokens: 100_000,
                context_reserve_tokens: 1_000,
                ..AgentLoopConfig::default()
            },
            None,
            mode::ChannelFrame::default(),
        );
        st.recovery.compaction_recoveries = 2;
        let outcome = runtime
            .finalize_compaction(
                &ctx,
                &mut st,
                &[],
                &policy,
                CompactionResultInputs {
                    reason: CompactionReason::Manual,
                    preparation: prep,
                    answers: SummaryAnswers {
                        history: None,
                        turn_prefix: None,
                        in_place_combined: Some("## Goal\nKeep counter\n".into()),
                        usage: crate::UsageBreakdown::default(),
                    },
                    started: Instant::now(),
                    build_next_request: false,
                },
            )
            .expect("finalize");
        assert!(matches!(outcome, CompactionOutcome::Applied(None)));
        assert_eq!(
            st.recovery.compaction_recoveries, 2,
            "compaction_recoveries must stay run-scoped across compactions"
        );
        assert!(runtime
            .promoted_direct_mcp_tools
            .contains("mcp__srv__deferred"));
        assert!(runtime.pending_promoted_direct_mcp_tools.is_empty());
    }

    #[test]
    fn elide_completed_call_arguments_shrinks_summary_prompt_and_keeps_failures() {
        use sha2::{Digest, Sha256};
        let content = "pub fn big() {}\n".repeat(80);
        let hash = format!("{:x}", Sha256::digest(content.as_bytes()));
        let mut msgs = vec![
            ProviderMessage::user("edit"),
            ProviderMessage::assistant(
                "",
                vec![
                    ProviderToolCall {
                        id: "w-ok".into(),
                        name: "write".into(),
                        arguments: serde_json::json!({"path":"ok.rs","content":content}).to_string(),
                    },
                    ProviderToolCall {
                        id: "w-err".into(),
                        name: "write".into(),
                        arguments: serde_json::json!({"path":"err.rs","content":"KEEP_ME_UNIQUE_FAILURE_BODY\n".repeat(30)}).to_string(),
                    },
                ],
            ),
            ProviderMessage::tool(
                "write",
                "w-ok",
                format!("written ok.rs; bytes={}; sha256={}; exists=true;", content.len(), &hash[..12]),
            ),
            ProviderMessage::tool("write", "w-err", "error: permission denied"),
        ];
        super::mode::elide_completed_call_arguments_in_place(&mut msgs);
        let serialized = crate::context::serialize_conversation(&msgs);
        assert!(serialized.contains("successful write content elided"), "{serialized}");
        assert!(serialized.contains("KEEP_ME_UNIQUE_FAILURE_BODY"), "{serialized}");
    }

    #[test]
    fn compaction_elides_old_discovery_outputs_preserving_counts() {
        let big_search = format!(
            "[src/a.rs]\n1: UNIQUE_DISCOVERY_BODY\n2: second\n{}",
            "  pad context line here\n".repeat(25)
        );
        let mut msgs = vec![
            ProviderMessage::user("search"),
            ProviderMessage::assistant(
                "",
                vec![ProviderToolCall {
                    id: "s1".into(),
                    name: "search".into(),
                    arguments: r#"{"query":"UNIQUE_DISCOVERY_BODY"}"#.into(),
                }],
            ),
            ProviderMessage::tool("search", "s1", big_search),
            ProviderMessage::assistant("done inspecting", vec![]),
        ];
        super::history_elision::elide_explored_discovery_outputs(&mut msgs);
        let serialized = crate::context::serialize_conversation(&msgs);
        assert!(serialized.contains("[elided search output ("), "{serialized}");
        assert!(serialized.contains("1 files, 2 hits"), "{serialized}");
        assert!(!serialized.contains("UNIQUE_DISCOVERY_BODY\n2: second"), "{serialized}");
    }

    #[test]
    fn compaction_trims_stale_tool_outputs_without_touching_turn_prefix() {
        let large = "header line\n".to_owned() + &"middle filler line\n".repeat(250) + "final error line\n";
        let history = vec![
            ProviderMessage::user("old"),
            ProviderMessage::tool("shell", "h0", large.clone()),
            ProviderMessage::tool("shell", "h1", "ok"),
            ProviderMessage::tool("shell", "h2", "ok"),
            ProviderMessage::tool("shell", "h3", "ok"),
            ProviderMessage::tool("shell", "h4", "ok"),
        ];
        let turn_prefix = vec![
            ProviderMessage::tool("shell", "p0", large.clone()),
        ];
        let live_snapshot = history[1].content.clone();
        let mut copy_hist = history.clone();
        super::history_elision::trim_stale_tool_outputs_for_compaction(&mut copy_hist);
        assert!(copy_hist[1].content.contains("[compaction trimmed "));
        assert_eq!(history[1].content, live_snapshot);
        assert_eq!(turn_prefix[0].content, large);
    }

    #[tokio::test]
    async fn acp_skips_in_place_compaction_even_with_warm_cache() {
        let cred = crate::provider::AgyCredential {
            access: "ya29.test".into(),
            refresh: String::new(),
            expires_ms: u64::MAX / 2,
            email: None,
            account_id: None,
        };
        let policy = CompactionPolicy {
            enabled: true,
            reserve_tokens: 1_000,
            keep_recent_tokens: 100,
            summary_model: SummaryModelPolicy::Auto,
            ..CompactionPolicy::default()
        };
        let handle = CompactionHandle::new(policy.clone());
        let now = current_unix_secs();
        let mut runtime = Runtime::new();
        runtime.set_compaction_handle(handle.clone());
        let root = crate::runtime::temp_root::TempRoot::new("acp-no-in-place-compact");

        for (model, expect_fast) in [
            ("gemini-3.8-flash", false),
            ("gemini-4-carbon", true),
        ] {
            handle.record_warm_cache("antigravity-cli", model, now, 300, 20_000);
            let adapter = crate::provider::AntigravityCliAdapter::new(
                ProviderConfig::openai(
                    crate::provider::ANTIGRAVITY_DEFAULT_BASE_URL,
                    model,
                    "",
                ),
                cred.clone(),
                root.to_path_buf(),
            );
            let client =
                HttpProviderClient::new(adapter, std::time::Duration::from_secs(5)).expect("client");
            let mut messages = vec![
                ProviderMessage::user("first ".repeat(120)),
                ProviderMessage::assistant("reply ".repeat(120), Vec::new()),
                ProviderMessage::user("second ".repeat(120)),
                ProviderMessage::assistant("reply2 ".repeat(120), Vec::new()),
            ];
            let ctx = LoopCtx::new(&client, &[], crate::OperatingMode::Auto, &root, 0);
            let mut st = LoopState::new(
                &mut messages,
                1,
                AgentLoopConfig {
                    context_window_tokens: 100_000,
                    context_reserve_tokens: 1_000,
                    ..AgentLoopConfig::default()
                },
                None,
                mode::ChannelFrame::default(),
            );
            let (try_in_place, fast_model) =
                runtime.resolve_compaction_routing(ctx.client.adapter(), &st, &policy);
            assert!(
                !try_in_place,
                "ACP model {model} must skip in-place compaction even when cache is warm"
            );
            assert_eq!(fast_model.is_some(), expect_fast);

            let prep = prepare_compaction(
                st.messages,
                &policy.effective_settings_for_window(100_000),
                ContextUsage {
                    anchor: None,
                    fixed_tokens: 0,
                },
            )
            .expect("compaction prep");
            let in_place = runtime
                .summarize_in_place(&ctx, &mut st, &[], &prep, None)
                .await
                .expect("summarize_in_place should succeed with None");
            assert!(
                in_place.is_none(),
                "summarize_in_place must return None for ACP model {model}"
            );
        }
    }
}
