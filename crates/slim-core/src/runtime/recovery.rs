use super::agent_loop::LoopState;
use super::overflow::is_context_overflow_message;
use super::*;

/// Retries after an output-limit truncation and after rejected tool arguments.
pub(super) const MAX_TRUNCATION_RECOVERIES: u32 = 2;

pub(super) const MAX_ARGUMENT_REPAIRS: u32 = 2;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ProviderTurnStop {
    Normal,
    Truncated,
    ContextWindowExceeded,
    Filtered,
}

impl ProviderTurnStop {
    pub(super) fn error_message(self) -> &'static str {
        match self {
            Self::Normal => "provider turn did not stop with a non-normal reason",
            Self::Truncated => "provider response was truncated",
            Self::ContextWindowExceeded => "provider response exceeded the model context window",
            Self::Filtered => "provider response was filtered",
        }
    }

    pub(super) fn ensure_normal(self) -> Result<(), ProviderError> {
        if self == Self::Normal {
            Ok(())
        } else {
            Err(ProviderError::invalid(self.error_message()))
        }
    }
}

pub(super) fn classify_provider_stop_reason(
    raw_stop_reason: &str,
    sensitive_values: &[String],
) -> Result<ProviderTurnStop, ProviderError> {
    let stop_reason = raw_stop_reason.trim().to_ascii_lowercase();
    match stop_reason.as_str() {
        "stop" | "tool_calls" | "function_call" | "end_turn" | "tool_use" | "stop_sequence"
        | "completed" | "complete" => Ok(ProviderTurnStop::Normal),
        "model_context_window_exceeded" => Ok(ProviderTurnStop::ContextWindowExceeded),
        reason
            if reason == "length"
                || reason == "incomplete"
                || reason.contains("max_tokens")
                || reason.contains("max_output_tokens")
                || reason.contains("max_completion_tokens")
                || reason.contains("truncat") =>
        {
            Ok(ProviderTurnStop::Truncated)
        }
        reason if reason.contains("filter") || matches!(reason, "safety" | "refusal") => {
            Ok(ProviderTurnStop::Filtered)
        }
        _ => {
            let reason: String = redact_values(sensitive_values, raw_stop_reason.trim())
                .chars()
                .take(128)
                .collect();
            Err(ProviderError::invalid(format!("unsupported stop reason: {reason}")))
        }
    }
}

/// Recovery counters for one agent-loop run; each bounds one recovery kind.
///
/// | recovery                  | counter scope       | resets                         | limit                        |
/// |---------------------------|---------------------|--------------------------------|------------------------------|
/// | any automatic recovery    | episode             | progress                       | `MAX_AUTOMATIC_RECOVERIES`   |
/// | retry-after wait          | episode             | progress                       | provider backoff cap         |
/// | truncated response        | episode             | progress                       | `MAX_TRUNCATION_RECOVERIES`  |
/// | tool argument repair      | episode             | progress                       | `MAX_ARGUMENT_REPAIRS`       |
/// | context overflow          | episode             | progress                       | one                          |
/// | provider retry            | consecutive         | next successful provider turn  | `MAX_PROVIDER_RECOVERIES`    |
/// | empty response            | consecutive         | next successful provider turn  | one                          |
/// | foreground compaction     | run                 | never                          | `MAX_PROVIDER_RECOVERIES`    |
/// | raised output limit       | run                 | never                          | bounded by the context window|
/// | context reserve           | run                 | never                          | follows the raised limit     |
///
/// An episode ends when the governor observes real progress
/// (`renew_after_progress`); the run-wide counters never renew.
pub(super) struct RecoveryBudget {
    pub(super) initial_context_reserve: u64,
    /// The single overflow recovery of this run was spent (a limit).
    pub(super) overflow_retry_used: bool,
    /// Next `shrink_history_to_fit` step to apply on overflow fallback.
    pub(super) overflow_shrink_step: usize,
    /// The next preflight compacts because of that overflow (consumed there).
    pub(super) overflow_compaction_pending: bool,
    pub(super) provider_recoveries: u32,
    pub(super) truncation_recoveries: u32,
    pub(super) recovery_output_limit: Option<u64>,
    pub(super) strict_clamp_retry_used: bool,
    pub(super) strict_clamped_output_limit: Option<u64>,
    pub(super) compaction_recoveries: u32,
    pub(super) argument_repairs: u32,
    pub(super) provider_recovery_wait: std::time::Duration,
    pub(super) automatic_recoveries: u32,
    pub(super) provider_attempts: u32,
    pub(super) empty_recovery_used: bool,
}

impl RecoveryBudget {
    pub(super) fn new(initial_context_reserve: u64) -> Self {
        Self {
            initial_context_reserve,
            overflow_retry_used: false,
            overflow_shrink_step: 0,
            overflow_compaction_pending: false,
            provider_recoveries: 0,
            truncation_recoveries: 0,
            recovery_output_limit: None,
            strict_clamp_retry_used: false,
            strict_clamped_output_limit: None,
            compaction_recoveries: 0,
            argument_repairs: 0,
            provider_recovery_wait: std::time::Duration::ZERO,
            automatic_recoveries: 0,
            provider_attempts: 0,
            empty_recovery_used: false,
        }
    }

    /// Opens a new recovery episode after the run proved progress: the
    /// episode-scoped counters in the table above restart. Consecutive limits,
    /// the empty-response one-shot, foreground compaction retries, the raised
    /// output limit and the context reserve keep bounding the whole run.
    pub(super) fn renew_after_progress(&mut self) {
        self.automatic_recoveries = 0;
        self.provider_recovery_wait = std::time::Duration::ZERO;
        self.truncation_recoveries = 0;
        self.argument_repairs = 0;
        self.overflow_retry_used = false;
        self.overflow_shrink_step = 0;
        self.strict_clamp_retry_used = false;
        self.strict_clamped_output_limit = None;
    }

    /// Another retry fits under the given consecutive counter's limit and the
    /// episode-wide automatic limit.
    pub(super) fn can_retry(&self, consecutive: u32) -> bool {
        consecutive < MAX_PROVIDER_RECOVERIES
            && self.automatic_recoveries < MAX_AUTOMATIC_RECOVERIES
    }
}

/// True for governor observations that show the task advanced. A distinct
/// failure or a changed dependency is activity, not progress, and repeated
/// evidence never reaches this point because the governor does not report it.
pub(super) fn proves_task_progress(kind: crate::CausalProgressKind) -> bool {
    matches!(
        kind,
        crate::CausalProgressKind::WorkspaceChanged
            | crate::CausalProgressKind::ValidationGreen
            | crate::CausalProgressKind::NewEvidence
            | crate::CausalProgressKind::DiagnosticsChanged
            | crate::CausalProgressKind::ExternalInput
    )
}

/// What the loop does after a provider attempt.
pub(super) enum ProviderAttempt {
    Completed(ProviderTurnResult),
    /// Resend the current turn; it does not consume the turn budget.
    Retry,
    /// A correction request that counts as a new model turn.
    NextTurn,
}

pub(super) fn is_output_limit_rejection(error: &ProviderError) -> bool {
    let (Some(400 | 422), Some(message)) = (error.status(), error.message()) else {
        return false;
    };
    let lower = message.to_ascii_lowercase();
    ["max_tokens", "max_output_tokens", "max_completion_tokens"]
        .iter()
        .any(|key| lower.contains(key))
}

/// Pi's overflow patterns over the error text, plus the provider's own error
/// code. Pi matches the text of any failed response; Slim also knows the HTTP
/// status, and a request the provider rejected can only overflow when it was
/// rejected as a client error: a server failure, an authentication or
/// permission failure, a timeout and rate limiting (401, 403, 408, 429) are
/// never an overflow, whatever their wording.
pub(super) fn is_context_overflow_error(error: &ProviderError) -> bool {
    if error.status().is_some_and(|status| {
        !(400..500).contains(&status) || matches!(status, 401 | 403 | 408 | 429)
    }) {
        return false;
    }
    if let ProviderError::Api { metadata, .. } = error {
        let is_overflow_code = |raw: &str| {
            matches!(
                raw.trim().to_ascii_lowercase().as_str(),
                "context_length_exceeded"
                    | "context_window_exceeded"
                    | "model_context_window_exceeded"
                    | "prompt_too_long"
                    | "request_too_large"
            )
        };
        if metadata.detail_code.as_deref().is_some_and(is_overflow_code)
            || metadata.code.as_deref().is_some_and(is_overflow_code)
            || metadata.error_type.as_deref().is_some_and(is_overflow_code)
        {
            return true;
        }
    }
    matches!(
        error,
        ProviderError::Api { .. }
            | ProviderError::TransientRemote { .. }
            | ProviderError::Remote { .. }
            | ProviderError::Http { .. }
            | ProviderError::InvalidResponse { .. }
    ) && error.message().is_some_and(is_context_overflow_message)
}

/// Pi's text for an overflow that survived its one compact-and-retry.
const OVERFLOW_RECOVERY_FAILED_SUFFIX: &str = "; context overflow recovery failed after one compact-and-retry attempt. Try reducing context or switching to a larger-context model.";

// Retry only the current request. Tool calls already emitted in this request
// are not repeated. Partial assistant text is preserved and the model is told
// to continue. Auth, spend-cap, cancellation, malformed calls and empty
// completions stay terminal. Post-send transport timeouts are uncertain at the
// HTTP layer (`safe_to_retry: false`) but are safe to reissue here when no tool
// effects exist.
pub(super) fn recoverable_provider_error(error: &ProviderError) -> bool {
    error.is_recoverable_for_retry()
}

pub(super) const MAX_AUTOMATIC_RECOVERIES: u32 = 8;

/// Failure texts that double as identities: created where the failure is
/// detected and compared by the recovery policy.
pub(super) const NO_STOP_REASON_MESSAGE: &str = "provider stream ended without a stop reason";

pub(super) const EMPTY_RESPONSE_MESSAGE: &str =
    "provider completed without assistant text or tool calls";

pub(super) fn is_empty_provider_response(error: &ProviderError) -> bool {
    error.diagnostic().kind == crate::provider::ProviderErrorKind::EmptyResponse
}

pub(super) fn annotate_provider_recovery_error(
    error: ProviderError,
    scope: &str,
    attempts: u32,
    automatic_recoveries: u32,
    consecutive_recoveries: u32,
    reason: &str,
) -> ProviderError {
    let suffix = format!(
        "; automatic recovery stopped ({reason}): {scope} attempts={attempts}; automatic recoveries={automatic_recoveries}/{MAX_AUTOMATIC_RECOVERIES}; consecutive {scope} recoveries={consecutive_recoveries}/{MAX_PROVIDER_RECOVERIES}; work remains pending"
    );
    error.with_suffix(&suffix)
}

pub(super) fn request_emitted_tools(app: &AppHandle, event_start: usize) -> bool {
    app.events()
        .get(event_start..)
        .unwrap_or_default()
        .iter()
        .any(|event| {
            matches!(
                event.kind,
                crate::EventKind::ProviderToolCall { .. }
                    | crate::EventKind::ToolCall { .. }
                    | crate::EventKind::ToolOutput { .. }
                    | crate::EventKind::ToolStarted { .. }
            )
        })
}

pub(super) const MAX_PROVIDER_RECOVERIES: u32 = 4;

pub(super) const MAX_PROVIDER_RECOVERY_WAIT: std::time::Duration =
    std::time::Duration::from_secs(60);

const FAST_TRANSPORT_FIRST_RETRY: std::time::Duration = std::time::Duration::from_millis(100);

pub(super) fn provider_recovery_backoff(
    base: std::time::Duration,
    attempt: u32,
) -> std::time::Duration {
    let shift = attempt.saturating_sub(1).min(4);
    base.saturating_mul(1u32 << shift)
}

fn is_rate_limit_or_overload(error: &ProviderError) -> bool {
    if matches!(error.status(), Some(429 | 529)) {
        return true;
    }
    matches!(
        error,
        ProviderError::Api { metadata, .. }
            if matches!(
                metadata.classification_code(),
                Some(
                    "rate_limit_error"
                        | "rate_limit_exceeded"
                        | "too_many_requests"
                        | "slow_down"
                        | "overloaded_error"
                        | "overloaded"
                        | "server_is_overloaded"
                )
            )
    )
}

pub(super) fn requested_provider_recovery_delay(
    error: &ProviderError,
    attempt: u32,
    base: std::time::Duration,
) -> std::time::Duration {
    let explicit_retry_after = match error {
        ProviderError::Api { metadata, .. } => metadata.retry_after,
        ProviderError::Http { retry_after, .. } => *retry_after,
        _ => None,
    };
    if let Some(delay) = explicit_retry_after {
        return delay;
    }
    let backoff = if attempt == 1 && !is_rate_limit_or_overload(error) {
        base.min(FAST_TRANSPORT_FIRST_RETRY)
    } else {
        provider_recovery_backoff(base, attempt)
    };
    // Add small bounded jitter (0..=20%) on rate-limit/overload or >=2nd
    // attempt so parallel Swarm workers do not collide on retry.
    if backoff.is_zero() || (attempt == 1 && !is_rate_limit_or_overload(error)) {
        return backoff;
    }
    let jitter_cap_ms = (backoff.as_millis() as u64 / 5).max(1);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let jitter_ms = nanos % (jitter_cap_ms + 1);
    backoff.saturating_add(std::time::Duration::from_millis(jitter_ms))
}

pub(super) fn provider_recovery_delay(
    error: &ProviderError,
    attempt: u32,
    waited: std::time::Duration,
    base: std::time::Duration,
) -> Result<std::time::Duration, ProviderError> {
    let requested = requested_provider_recovery_delay(error, attempt, base);
    let remaining = MAX_PROVIDER_RECOVERY_WAIT.saturating_sub(waited);
    if requested > remaining {
        return Err(retry_wait_budget_exceeded(error, requested, remaining));
    }
    Ok(requested)
}

pub(super) fn provider_retry_reason(error: &ProviderError) -> String {
    match error {
        ProviderError::Transport { message, .. }
        | ProviderError::TransientRemote { message }
        | ProviderError::Remote { message }
        | ProviderError::Http { message, .. }
        | ProviderError::Api { message, .. }
        | ProviderError::InvalidResponse { message } => message.clone(),
        ProviderError::MalformedToolCall => "malformed tool call".into(),
        ProviderError::Cancelled => "cancelled".into(),
    }
}

pub(super) fn retry_wait_budget_exceeded(
    error: &ProviderError,
    requested: std::time::Duration,
    remaining: std::time::Duration,
) -> ProviderError {
    let suffix = format!(
        "; automatic retry requires a wait of {} ms, exceeding the remaining wait budget of {} ms; no early retry was sent; work remains pending",
        requested.as_millis(),
        remaining.as_millis()
    );
    match error {
        // Not recoverable, so it never waits; kept unannotated.
        ProviderError::Remote { .. } => error.clone(),
        other => other.clone().with_suffix(&suffix),
    }
}

pub(super) fn has_causal_provider_output(app: &AppHandle, event_start: usize) -> bool {
    app.events()
        .get(event_start..)
        .unwrap_or_default()
        .iter()
        .any(|event| {
            matches!(
                &event.kind,
                crate::EventKind::AssistantTextDelta { .. }
                    | crate::EventKind::ReasoningDelta { .. }
                    | crate::EventKind::ProviderToolCall { .. }
                    | crate::EventKind::ToolCall { .. }
                    | crate::EventKind::ToolOutput { .. }
            )
        })
}

/// Safety margin and floor for strict-window `max_tokens` clamping (aligned
/// with Harness Leaderboard `meter.py`: `window - server_input - 256`, min 1024).
const STRICT_CLAMP_MARGIN: u64 = 256;
const STRICT_CLAMP_MIN_TOKENS: u64 = 1_024;

fn parse_first_u64(text: &str) -> Option<u64> {
    let start = text.find(|c: char| c.is_ascii_digit())?;
    let digits: String = text[start..]
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == ',')
        .filter(char::is_ascii_digit)
        .collect();
    digits.parse::<u64>().ok()
}

fn parse_u64_before(text: &str, needle: &str) -> Option<u64> {
    let pos = text.find(needle)?;
    let prefix = text[..pos].trim_end();
    let start = prefix
        .rfind(|c: char| !c.is_ascii_digit() && c != ',')
        .map_or(0, |idx| idx + 1);
    let digits: String = prefix[start..]
        .chars()
        .filter(char::is_ascii_digit)
        .collect();
    digits.parse::<u64>().ok()
}

/// Computes a safe clamped `max_tokens` ceiling when a strict route rejects a
/// turn with HTTP 400/422 because `input + max_tokens > window` or because the
/// requested `max_tokens` exceeds a gateway ceiling.
pub(super) fn strict_clamp_output_limit(
    error: &ProviderError,
    configured_window: u64,
    current_output_limit: Option<u64>,
) -> Option<u64> {
    if !matches!(error.status(), Some(400 | 422)) {
        return None;
    }
    let current = current_output_limit?;
    if current <= STRICT_CLAMP_MIN_TOKENS {
        return None;
    }
    let message = error.message()?;
    let lower = message.to_ascii_lowercase();

    // 1. Strict `input + max_tokens > context_limit` messages reporting exact input count.
    let server_window = lower
        .find("maximum context length is ")
        .and_then(|i| parse_first_u64(&lower[i + 26..]))
        .or_else(|| {
            lower
                .find("context limit: ")
                .and_then(|i| {
                    let tail = &lower[i + 15..];
                    tail.find('>').and_then(|gt| parse_first_u64(&tail[gt + 1..]))
                })
        })
        .unwrap_or(configured_window);
    let server_input = parse_u64_before(&lower, " in the messages")
        .or_else(|| {
            lower
                .find("messages resulted in ")
                .and_then(|i| parse_first_u64(&lower[i + 21..]))
        })
        .or_else(|| {
            lower
                .find("prompt is too long: ")
                .and_then(|i| parse_first_u64(&lower[i + 20..]))
        })
        .or_else(|| {
            lower
                .find("context limit: ")
                .and_then(|i| parse_first_u64(&lower[i + 15..]))
        });
    if let Some(input) = server_input {
        let effective_window = if configured_window > 0 {
            server_window.min(configured_window)
        } else {
            server_window
        };
        let room = effective_window
            .saturating_sub(input)
            .saturating_sub(STRICT_CLAMP_MARGIN);
        if room >= STRICT_CLAMP_MIN_TOKENS && room < current {
            return Some(room);
        }
        return None;
    }

    // 2. Gateway rejected our default `max_tokens` ceiling directly: prefer any
    // explicit ceiling stated in the error message, otherwise halve safely.
    if is_output_limit_rejection(error) && current > 4_096 {
        let parsed_cap = ["<= ", "at most ", "cannot exceed ", "limit of ", "maximum is ", "max is "]
            .iter()
            .find_map(|needle| {
                lower
                    .find(needle)
                    .and_then(|i| parse_first_u64(&lower[i + needle.len()..]))
            })
            .filter(|&cap| cap >= STRICT_CLAMP_MIN_TOKENS && cap < current);
        let capped = parsed_cap.unwrap_or_else(|| (current / 2).max(4_096));
        if capped < current {
            return Some(capped);
        }
    }
    None
}

/// What the loop knows about the provider attempt being settled.
pub(super) struct AttemptCtx {
    pub(super) event_start: usize,
    pub(super) current_output_limit: Option<u64>,
}

/// The phase and attempt counters a scheduled retry announces.
pub(super) struct RetryNotice {
    pub(super) phase: ProviderPhase,
    pub(super) detail: String,
    pub(super) attempt: u32,
    pub(super) limit: u32,
    pub(super) wait: std::time::Duration,
}

/// Why an unrecovered provider error was not retried automatically.
pub(super) fn terminal_recovery_reason(
    error: &ProviderError,
    recovery: &RecoveryBudget,
    tools_emitted: bool,
) -> &'static str {
    if is_empty_provider_response(error) && recovery.empty_recovery_used {
        "repeated empty provider response"
    } else if tools_emitted {
        "tool effects were emitted; request was not replayed"
    } else if recovery.automatic_recoveries >= MAX_AUTOMATIC_RECOVERIES {
        "global automatic recovery limit reached"
    } else if recovery.provider_recoveries >= MAX_PROVIDER_RECOVERIES {
        "consecutive provider recovery limit reached"
    } else {
        "automatic recovery stopped"
    }
}

impl Runtime {
    /// Applies the recovery policy to one provider attempt. Transport retries
    /// resend the current turn; a correction request is a new model turn.
    /// The recoveries are tried in a fixed order; the first whose guard holds
    /// settles the attempt.
    pub(super) async fn settle_provider_attempt(
        &mut self,
        result: Result<ProviderTurnResult, ProviderError>,
        st: &mut LoopState<'_>,
        attempt: &AttemptCtx,
    ) -> Result<ProviderAttempt, ProviderError> {
        let error = match result {
            Ok(turn) => {
                st.recovery.provider_recoveries = 0;
                st.recovery.empty_recovery_used = false;
                st.recovery.strict_clamped_output_limit = None;
                return Ok(ProviderAttempt::Completed(turn));
            }
            Err(error) => error,
        };
        let event_start = attempt.event_start;
        let recovery = &st.recovery;
        if is_empty_provider_response(&error)
            && !recovery.empty_recovery_used
            && recovery.can_retry(recovery.provider_recoveries)
            && !request_emitted_tools(&self.app, event_start)
        {
            return self.settle_empty_response(&error, st);
        }
        if recovery.recovery_output_limit.is_some()
            && recovery.truncation_recoveries < MAX_TRUNCATION_RECOVERIES
            && is_output_limit_rejection(&error)
            && !has_causal_provider_output(&self.app, event_start)
        {
            return self.settle_output_limit_rejection(st);
        }
        if matches!(error, ProviderError::MalformedToolCall)
            && self.pending_argument_repair.is_some()
        {
            return self.settle_argument_repair(st, attempt).await;
        }
        if !st.recovery.strict_clamp_retry_used
            && st.recovery.can_retry(st.recovery.provider_recoveries)
            && !has_causal_provider_output(&self.app, event_start)
        {
            if let Some(clamped) = strict_clamp_output_limit(
                &error,
                st.config.context_window_tokens,
                attempt.current_output_limit,
            ) {
                st.recovery.strict_clamp_retry_used = true;
                st.recovery.strict_clamped_output_limit = Some(clamped);
                st.recovery.automatic_recoveries += 1;
                self.uncommitted_event_start = None;
                push_runtime_event(
                    &mut self.app,
                    &mut st.next_seq,
                    crate::EventKind::ProviderPhase {
                        phase: ProviderPhase::Connecting,
                        elapsed_ms: 0,
                        detail: Some(format!(
                            "Clamped max_tokens to {clamped} for strict context window"
                        )),
                    },
                )?;
                return Ok(ProviderAttempt::Retry);
            }
        }
        let overflow = is_context_overflow_error(&error)
            && !has_causal_provider_output(&self.app, event_start);
        // Pi compacts for an overflow only when compaction is enabled; with it
        // off the next request would be the rejected one again.
        if overflow && !st.recovery.overflow_retry_used {
            let can_compact = st.config.context_compaction_enabled
                && self.compaction_policy().enabled
                && self.compaction_handle.is_some()
                && self.has_compactable_history(st.messages, st.config.context_window_tokens);
            if can_compact {
                return self.settle_context_overflow(st);
            }
            if shrink_history_for_overflow(st.messages, &mut st.recovery.overflow_shrink_step) {
                st.usage_anchor = None;
                if let Some(handle) = &self.compaction_handle {
                    handle.clear_usage_anchor();
                }
                st.governor.forget_compacted_evidence();
                st.recovery.overflow_retry_used = true;
                st.routing.reset_delta_chain();
                st.next_seq = self.observed_next_seq(st.next_seq);
                return Ok(ProviderAttempt::Retry);
            }
        }
        let error = if overflow && st.recovery.overflow_retry_used {
            error.with_suffix(OVERFLOW_RECOVERY_FAILED_SUFFIX)
        } else {
            error
        };
        if st.recovery.can_retry(st.recovery.provider_recoveries)
            && recoverable_provider_error(&error)
            && !request_emitted_tools(&self.app, event_start)
        {
            return self.settle_transport_retry(&error, st, attempt).await;
        }
        self.settle_unrecovered(error, st, attempt).await
    }

    fn settle_empty_response(
        &mut self,
        error: &ProviderError,
        st: &mut LoopState<'_>,
    ) -> Result<ProviderAttempt, ProviderError> {
        st.recovery.empty_recovery_used = true;
        st.recovery.automatic_recoveries += 1;
        st.recovery.provider_recoveries += 1;
        st.routing.reset_delta_chain();
        self.append_conversation_message(st.messages, ProviderMessage::user(
            "The provider returned an empty response. Produce an effective answer or make the needed tool call; do not return an empty response.",
        ))?;
        self.uncommitted_event_start = None;
        push_runtime_event(
            &mut self.app,
            &mut st.next_seq,
            crate::EventKind::ThinkingEnded,
        )?;
        self.announce_retry(
            &mut st.next_seq,
            error,
            RetryNotice {
                phase: ProviderPhase::Connecting,
                detail: format!(
                    "Recovering empty provider response ({automatic_recoveries}/{MAX_AUTOMATIC_RECOVERIES})",
                    automatic_recoveries = st.recovery.automatic_recoveries,
                ),
                attempt: st.recovery.automatic_recoveries,
                limit: MAX_AUTOMATIC_RECOVERIES,
                wait: std::time::Duration::ZERO,
            },
        )?;
        Ok(ProviderAttempt::Retry)
    }

    fn settle_output_limit_rejection(
        &mut self,
        st: &mut LoopState<'_>,
    ) -> Result<ProviderAttempt, ProviderError> {
        // Unknown gateways may accept a smaller ceiling than our
        // fallback. Use the last recovery at the original limit.
        st.recovery.truncation_recoveries = MAX_TRUNCATION_RECOVERIES;
        st.recovery.recovery_output_limit = None;
        st.config.context_reserve_tokens = st.recovery.initial_context_reserve;
        self.uncommitted_event_start = None;
        push_runtime_event(&mut self.app, &mut st.next_seq, crate::EventKind::ProviderPhase {
            phase: ProviderPhase::Connecting,
            elapsed_ms: 0,
            detail: Some(format!("Provider rejected the larger output budget; continuing at the original limit (recovery {MAX_TRUNCATION_RECOVERIES}/{MAX_TRUNCATION_RECOVERIES})")),
        })?;
        Ok(ProviderAttempt::Retry)
    }

    async fn settle_argument_repair(
        &mut self,
        st: &mut LoopState<'_>,
        attempt: &AttemptCtx,
    ) -> Result<ProviderAttempt, ProviderError> {
        let note = self.pending_argument_repair.take().unwrap_or_default();
        st.routing.reset_delta_chain();
        let partial = assistant_text_since(&self.app, attempt.event_start);
        if !partial.is_empty() {
            self.append_conversation_message(
                st.messages,
                ProviderMessage::assistant(partial, Vec::new()),
            )?;
        }
        self.append_conversation_message(st.messages, ProviderMessage::user(format!(
            "[Tool argument validation]\nThe entire previous tool batch was rejected before execution. No tools from that batch ran. Correct the arguments as JSON objects before requesting tools again.\n{note}"
        )))?;
        self.uncommitted_event_start = None;
        push_runtime_event(
            &mut self.app,
            &mut st.next_seq,
            crate::EventKind::AssistantEnded {
                reason: "tool_arguments_rejected".into(),
            },
        )?;
        if st.recovery.argument_repairs >= MAX_ARGUMENT_REPAIRS
            || st.turn + 1 >= st.config.max_turns
        {
            return Err(ProviderError::invalid(format!(
                "tool arguments remain invalid after {argument_repairs} repair retries or the configured turn limit; rejected batch was not executed; task remains pending: {note}",
                argument_repairs = st.recovery.argument_repairs,
            )));
        }
        st.recovery.argument_repairs += 1;
        push_runtime_event(
            &mut self.app,
            &mut st.next_seq,
            crate::EventKind::ThinkingEnded,
        )?;
        push_runtime_event(&mut self.app, &mut st.next_seq, crate::EventKind::ProviderPhase {
            phase: ProviderPhase::Connecting, elapsed_ms: 0,
            detail: Some(format!("Repairing tool arguments ({argument_repairs}/{MAX_ARGUMENT_REPAIRS}); rejected batch was not executed", argument_repairs = st.recovery.argument_repairs)),
        })?;
        Ok(ProviderAttempt::NextTurn)
    }

    /// One compact-and-retry per episode: the failed request left no assistant
    /// message in the history, so the next request compacts it and is resent.
    fn settle_context_overflow(
        &mut self,
        st: &mut LoopState<'_>,
    ) -> Result<ProviderAttempt, ProviderError> {
        st.recovery.overflow_retry_used = true;
        st.recovery.overflow_compaction_pending = true;
        st.routing.reset_delta_chain();
        st.next_seq = self.observed_next_seq(st.next_seq);
        Ok(ProviderAttempt::Retry)
    }

    async fn settle_transport_retry(
        &mut self,
        error: &ProviderError,
        st: &mut LoopState<'_>,
        attempt: &AttemptCtx,
    ) -> Result<ProviderAttempt, ProviderError> {
        let event_start = attempt.event_start;
        let delay = match provider_recovery_delay(
            error,
            st.recovery.provider_recoveries + 1,
            st.recovery.provider_recovery_wait,
            st.config.provider_recovery_backoff,
        ) {
            Ok(delay) => delay,
            Err(blocked) => {
                if self
                    .wait_for_manual_retry(
                        error,
                        event_start,
                        st.config.provider_recovery_backoff,
                        &mut st.next_seq,
                    )
                    .await?
                {
                    return Ok(ProviderAttempt::Retry);
                }
                return Err(annotate_provider_recovery_error(
                    blocked,
                    "provider",
                    st.recovery.provider_attempts,
                    st.recovery.automatic_recoveries,
                    st.recovery.provider_recoveries,
                    "retry wait budget exhausted",
                ));
            }
        };
        st.recovery.provider_recovery_wait += delay;
        st.recovery.provider_recoveries += 1;
        st.recovery.automatic_recoveries += 1;
        let partial = assistant_text_since(&self.app, event_start);
        if !partial.is_empty() {
            self.append_conversation_message(
                st.messages,
                ProviderMessage::assistant(format!("[Interrupted turn]\n{partial}"), Vec::new()),
            )?;
            self.append_conversation_message(st.messages, ProviderMessage::user(
                "The provider failed while generating the previous response. Continue from the preserved partial response and existing tool results. Do not repeat completed actions or claim that the interrupted response completed the task."
            ))?;
            push_runtime_event(
                &mut self.app,
                &mut st.next_seq,
                crate::EventKind::AssistantEnded {
                    reason: "interrupted".into(),
                },
            )?;
        }
        self.uncommitted_event_start = None;
        push_runtime_event(
            &mut self.app,
            &mut st.next_seq,
            crate::EventKind::ThinkingEnded,
        )?;
        self.announce_retry(
            &mut st.next_seq,
            error,
            RetryNotice {
                phase: ProviderPhase::Connecting,
                detail: format!(
                    "Retrying provider ({provider_recoveries}/{MAX_PROVIDER_RECOVERIES}); waiting {} ms",
                    delay.as_millis(),
                    provider_recoveries = st.recovery.provider_recoveries,
                ),
                attempt: st.recovery.provider_recoveries,
                limit: MAX_PROVIDER_RECOVERIES,
                wait: delay,
            },
        )?;
        if self.sleep_or_cancel(delay).await {
            return Err(ProviderError::Cancelled);
        }
        Ok(ProviderAttempt::Retry)
    }

    /// No automatic recovery applies: offers the manual retry, otherwise
    /// fails with the error annotated with why nothing was retried.
    async fn settle_unrecovered(
        &mut self,
        error: ProviderError,
        st: &mut LoopState<'_>,
        attempt: &AttemptCtx,
    ) -> Result<ProviderAttempt, ProviderError> {
        let recovery_reason = terminal_recovery_reason(
            &error,
            &st.recovery,
            request_emitted_tools(&self.app, attempt.event_start),
        );
        if self
            .wait_for_manual_retry(
                &error,
                attempt.event_start,
                st.config.provider_recovery_backoff,
                &mut st.next_seq,
            )
            .await?
        {
            return Ok(ProviderAttempt::Retry);
        }
        Err(
            if recoverable_provider_error(&error) || is_empty_provider_response(&error) {
                annotate_provider_recovery_error(
                    error,
                    "provider",
                    st.recovery.provider_attempts,
                    st.recovery.automatic_recoveries,
                    st.recovery.provider_recoveries,
                    recovery_reason,
                )
            } else {
                error
            },
        )
    }

    /// Announces a scheduled retry: the phase, then the attempt with its
    /// redacted reason.
    pub(super) fn announce_retry(
        &mut self,
        next_seq: &mut u64,
        error: &ProviderError,
        notice: RetryNotice,
    ) -> Result<(), ProviderError> {
        let reason = self.redact_sensitive(&provider_retry_reason(error));
        push_runtime_event(
            &mut self.app,
            next_seq,
            crate::EventKind::ProviderPhase {
                phase: notice.phase,
                elapsed_ms: 0,
                detail: Some(notice.detail),
            },
        )?;
        push_runtime_event(
            &mut self.app,
            next_seq,
            crate::EventKind::RetryScheduled {
                attempt: notice.attempt,
                limit: notice.limit,
                wait_ms: duration_millis(notice.wait),
                reason: Some(reason),
            },
        )
    }

    /// Waits out a retry delay, cut short by cancellation; reports whether the
    /// run is cancelled afterwards.
    pub(super) async fn sleep_or_cancel(&self, delay: std::time::Duration) -> bool {
        tokio::select! {
            _ = tokio::time::sleep(delay) => {},
            _ = CancellationToken::cancelled_or_pending(self.cancellation.clone()) => {},
        }
        self.is_cancelled()
    }
}

/// Advances `shrink_history_to_fit` across steps until meaningful bytes (>= 5%
/// of message payload) are freed or all elision steps are exhausted, so a tiny
/// step-0 reasoning drop does not burn the single overflow retry while leaving
/// huge tool results unshrunk.
pub(super) fn shrink_history_for_overflow(
    messages: &mut [ProviderMessage],
    step: &mut usize,
) -> bool {
    let initial_bytes = super::message_payload_bytes(messages) as u64;
    let min_freed = (initial_bytes / 20).max(1);
    let mut freed = 0u64;
    let mut changed = false;
    while let Some(stats) = super::history_elision::shrink_history_to_fit(messages, step) {
        changed = true;
        freed = freed.saturating_add(stats.original_bytes.saturating_sub(stats.emitted_bytes));
        if freed >= min_freed {
            break;
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shrink_history_for_overflow_advances_past_tiny_reasoning_to_cut_large_tool_result() {
        let mut earlier = ProviderMessage::assistant(
            "checking",
            vec![ProviderToolCall {
                id: "call-1".into(),
                name: "read".into(),
                arguments: "{}".into(),
            }],
        );
        earlier.chat_reasoning = Some(crate::provider::ChatReasoning {
            scope_id: 1,
            model: "m".into(),
            provenance: 0,
            content: "tiny".into(),
            details: Vec::new(),
        });
        let huge = "x".repeat(40 * 1024);
        let mut messages = vec![
            ProviderMessage::user("go"),
            earlier,
            ProviderMessage::tool("read", "call-1", huge.clone()),
            ProviderMessage::assistant("ok", Vec::new()),
        ];
        let mut step = 0usize;
        assert!(shrink_history_for_overflow(&mut messages, &mut step));
        assert!(messages[1].chat_reasoning.is_none());
        assert!(
            messages[2].content.len() < huge.len() / 2,
            "must advance past tiny step-0 reasoning drop to cap huge tool output: len={}",
            messages[2].content.len()
        );
        assert!(step >= 3, "step must persist past step 0 and 2: {step}");
    }

    #[tokio::test]
    async fn settle_transport_retry_cancels_immediately_when_sleep_or_cancel_fires() {
        let mut runtime = Runtime::new();
        let cancel = CancellationToken::new();
        cancel.cancel();
        runtime.set_cancellation_token(cancel);
        let mut messages = vec![ProviderMessage::user("go")];
        let mut st = LoopState::new(
            &mut messages,
            1,
            AgentLoopConfig {
                provider_recovery_backoff: std::time::Duration::from_millis(50),
                ..AgentLoopConfig::default()
            },
            None,
            super::super::mode::ChannelFrame::default(),
        );
        let attempt = AttemptCtx {
            event_start: 0,
            current_output_limit: None,
        };
        let error = ProviderError::Transport {
            safe_to_retry: true,
            message: "connection reset".into(),
        };
        let outcome = runtime
            .settle_transport_retry(&error, &mut st, &attempt)
            .await;
        assert!(
            matches!(outcome, Err(ProviderError::Cancelled)),
            "cancelled wait must return Err(Cancelled) instead of retrying"
        );
    }

    #[test]
    fn strict_clamp_output_limit_handles_sglang_anthropic_and_gateway_caps() {
        let sglang_err = ProviderError::Http {
            status: 400,
            retry_after: None,
            message: "This model's maximum context length is 262144 tokens. However, you requested 270000 tokens (200000 in the messages, 70000 in the completion).".into(),
        };
        assert_eq!(
            strict_clamp_output_limit(&sglang_err, 262_144, Some(65_536)),
            Some(262_144 - 200_000 - 256)
        );

        let anthropic_err = ProviderError::Http {
            status: 400,
            retry_after: None,
            message: "input length and max_tokens exceed context limit: 190000 + 20000 > 200000".into(),
        };
        assert_eq!(
            strict_clamp_output_limit(&anthropic_err, 200_000, Some(20_000)),
            Some(200_000 - 190_000 - 256)
        );

        // When room is below STRICT_CLAMP_MIN_TOKENS (1024), return None so compaction runs instead.
        let full_err = ProviderError::Http {
            status: 400,
            retry_after: None,
            message: "This model's maximum context length is 131072 tokens. However, your messages resulted in 130500 tokens.".into(),
        };
        assert_eq!(strict_clamp_output_limit(&full_err, 131_072, Some(16_384)), None);

        // Generic max_tokens ceiling rejection parses explicit ceiling directly.
        let cap_err = ProviderError::Http {
            status: 400,
            retry_after: None,
            message: "max_tokens must be <= 16384".into(),
        };
        assert_eq!(
            strict_clamp_output_limit(&cap_err, 200_000, Some(65_536)),
            Some(16_384)
        );
        // Without a stated ceiling, halves down safely.
        let generic_cap_err = ProviderError::Http {
            status: 400,
            retry_after: None,
            message: "max_tokens value is too large".into(),
        };
        assert_eq!(
            strict_clamp_output_limit(&generic_cap_err, 200_000, Some(65_536)),
            Some(32_768)
        );
    }
}
