use crate::context::CompactionStatus;
use crate::{CausalAnomalyKind, EventKind, ProviderPhase, RequestKind, SessionEvent};
use serde::{Deserialize, Serialize};

/// `add(&mut $t.$field, $value, &mut $t.overflowed)`: saturating counter bump
/// on a ledger that owns its own overflow flag.
macro_rules! bump {
    ($t:expr, $field:ident, $value:expr) => {
        add(&mut $t.$field, $value, &mut $t.overflowed)
    };
}

/// Saturating `$dst.f += $src.f` for each listed field; overflow is recorded
/// in `$flag`.
macro_rules! sum {
    ($dst:expr, $src:expr, $flag:expr; $($field:ident),+ $(,)?) => {
        $(add(&mut $dst.$field, $src.$field, $flag);)+
    };
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct RequestUsage {
    pub request_kind: RequestKind,
    pub provider: String,
    pub model: String,
    pub uncached_input_tokens: u64,
    pub cache_write_tokens: u64,
    #[serde(default)]
    pub cache_write_5m_tokens: u64,
    #[serde(default)]
    pub cache_write_1h_tokens: u64,
    pub cache_read_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub usage_unknown: bool,
    pub response_cache_hit: bool,
    pub system_bytes: u64,
    pub tool_schema_bytes: u64,
    pub history_bytes: u64,
    pub tool_result_bytes: u64,
    pub provider_latency_ms: u64,
    pub time_to_first_byte_ms: u64,
    pub time_to_first_semantic_ms: u64,
    pub tool_latency_ms: u64,
    pub retry_count: u64,
    pub cancelled: bool,
    pub estimated_input_tokens: u64,
    pub estimation_error_tokens: i64,
    pub failed: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub queued_tool_continuation: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub cumulative_usage: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl RequestUsage {
    pub fn total_input_tokens(&self) -> u64 {
        self.checked_input_tokens().0
    }

    pub fn total_tokens(&self) -> u64 {
        self.total_input_tokens().saturating_add(self.output_tokens)
    }

    /// Whether the request's input tokens are a measured provider figure that
    /// may train the token estimator.
    pub(crate) fn usable_for_calibration(&self) -> bool {
        !self.usage_unknown
            && !self.response_cache_hit
            && !self.cancelled
            && !self.failed
            && !self.queued_tool_continuation
            && !self.cumulative_usage
    }

    fn input_tokens_overflowed(&self) -> bool {
        self.checked_input_tokens().1
    }

    fn checked_input_tokens(&self) -> (u64, bool) {
        input_token_total(
            self.uncached_input_tokens,
            self.cache_write_tokens,
            self.cache_read_tokens,
        )
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct UsageTotals {
    pub requests: Vec<RequestUsage>,
    pub uncached_input_tokens: u64,
    pub cache_write_tokens: u64,
    #[serde(default)]
    pub cache_write_5m_tokens: u64,
    #[serde(default)]
    pub cache_write_1h_tokens: u64,
    pub cache_read_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub usage_unknown: bool,
    pub system_bytes: u64,
    pub tool_schema_bytes: u64,
    pub history_bytes: u64,
    pub tool_result_bytes: u64,
    pub provider_latency_ms: u64,
    pub tool_latency_ms: u64,
    pub retry_count: u64,
    pub cancelled_requests: u64,
    pub provider_turns: u64,
    pub tool_calls_executed: u64,
    /// Calls whose result was already in the active context and was replaced
    /// by a pointer. Post-compaction reacquisitions are counted separately.
    pub tool_calls_reused: u64,
    pub tool_calls_suppressed: u64,
    pub no_progress_turns: u64,
    pub no_progress_tokens: u64,
    pub duplicate_evidence_bytes_avoided: u64,
    pub compaction_input_tokens: u64,
    pub compaction_output_tokens: u64,
    #[serde(default)]
    pub compaction_cache_read_tokens: u64,
    #[serde(default)]
    pub compaction_cache_write_tokens: u64,
    pub compaction_tokens_saved: u64,
    pub post_compaction_reacquisitions: u64,
    pub estimation_error_tokens: i64,
    pub validated_completion: bool,
    pub overflowed: bool,
}

#[derive(Default)]
struct OpenRequest {
    usage: RequestUsage,
    fallback_input_tokens: u64,
    fallback_output_tokens: u64,
    saw_breakdown: bool,
    saw_terminal_usage: bool,
    saw_partial_usage: bool,
    input_usage_known: bool,
    output_usage_known: bool,
    no_progress: bool,
    queued_tool_continuation: bool,
}

impl OpenRequest {
    fn apply(&mut self, kind: &EventKind, overflowed: &mut bool) {
        match kind {
            EventKind::UsageBreakdown { usage } => {
                self.saw_breakdown = true;
                if !usage.usage_unknown {
                    if usage.total_input_tokens() > 0 {
                        self.input_usage_known = true;
                    }
                    if usage.output_tokens > 0 {
                        self.output_usage_known = true;
                    }
                }
                sum!(
                    self.usage, usage, overflowed;
                    uncached_input_tokens, cache_write_tokens, cache_read_tokens,
                    output_tokens, reasoning_tokens
                );
                self.usage.usage_unknown |= usage.usage_unknown;
            }
            EventKind::CumulativeUsage { usage } => {
                self.saw_breakdown = true;
                self.saw_terminal_usage = true;
                self.input_usage_known |= !usage.usage_unknown;
                self.output_usage_known |= !usage.usage_unknown;
                self.usage.cumulative_usage = true;
                sum!(
                    self.usage, usage, overflowed;
                    uncached_input_tokens, cache_write_tokens, cache_read_tokens,
                    output_tokens, reasoning_tokens
                );
                self.usage.usage_unknown |= usage.usage_unknown;
            }
            EventKind::UsagePartial {
                input_tokens,
                output_tokens,
                input_known,
                output_known,
            } => {
                self.add_fallback(*input_tokens, *output_tokens, overflowed);
                self.saw_partial_usage = true;
                self.input_usage_known |= *input_known;
                self.output_usage_known |= *output_known;
            }
            EventKind::Usage {
                input_tokens,
                output_tokens,
            } => {
                self.add_fallback(*input_tokens, *output_tokens, overflowed);
                let non_sentinel = *input_tokens > 0 || *output_tokens > 0;
                if !self.saw_partial_usage || non_sentinel {
                    self.input_usage_known = true;
                    self.output_usage_known = true;
                }
                self.saw_terminal_usage = true;
            }
            EventKind::ResponseCacheHit => {
                self.usage.response_cache_hit = true;
                self.saw_terminal_usage = true;
                self.input_usage_known = true;
                self.output_usage_known = true;
            }
            EventKind::ProviderPhase {
                phase, elapsed_ms, ..
            } => match phase {
                ProviderPhase::FirstByte => self.usage.time_to_first_byte_ms = *elapsed_ms,
                ProviderPhase::FirstSemantic => self.usage.time_to_first_semantic_ms = *elapsed_ms,
                _ => {}
            },
            EventKind::RequestCompleted {
                provider_latency_ms,
                cancelled,
                failed,
            } => {
                self.usage.provider_latency_ms = *provider_latency_ms;
                self.usage.cancelled = *cancelled;
                self.usage.failed = *failed;
            }
            EventKind::ToolQueueContinuation => {
                self.queued_tool_continuation = true;
                self.usage.queued_tool_continuation = true;
            }
            _ => {}
        }
    }

    /// Records Anthropic cache-creation TTL breakdown (`5m` vs `1h`) on this request.
    /// Not double-counted in `total_input_tokens()`.
    #[cfg_attr(not(test), allow(dead_code))]
    fn apply_cache_write_ttl(
        &mut self,
        ephemeral_5m_tokens: Option<u64>,
        ephemeral_1h_tokens: Option<u64>,
        overflowed: &mut bool,
    ) {
        if let Some(tokens) = ephemeral_5m_tokens {
            add(&mut self.usage.cache_write_5m_tokens, tokens, overflowed);
        }
        if let Some(tokens) = ephemeral_1h_tokens {
            add(&mut self.usage.cache_write_1h_tokens, tokens, overflowed);
        }
    }

    fn add_fallback(&mut self, input_tokens: u64, output_tokens: u64, overflowed: &mut bool) {
        add(&mut self.fallback_input_tokens, input_tokens, overflowed);
        add(&mut self.fallback_output_tokens, output_tokens, overflowed);
    }

    /// Settles the request's usage once no more events can reach it: a
    /// provider breakdown wins over the terminal/partial fallback counters.
    fn resolve_usage(&mut self) {
        if !self.saw_breakdown {
            self.usage.uncached_input_tokens = self.fallback_input_tokens;
            self.usage.output_tokens = self.fallback_output_tokens;
        }
        let pure_queued_drain = self.queued_tool_continuation
            && !self.saw_breakdown
            && !self.saw_terminal_usage
            && !self.saw_partial_usage;
        if !pure_queued_drain {
            self.usage.usage_unknown |=
                !self.saw_terminal_usage || !self.input_usage_known || !self.output_usage_known;
            if !self.usage.usage_unknown
                && !self.usage.response_cache_hit
                && !self.usage.cumulative_usage
            {
                self.usage.estimation_error_tokens = signed_difference(
                    self.usage.estimated_input_tokens,
                    self.usage.total_input_tokens(),
                );
            }
        }
    }
}

/// Folds a session's events into a ledger. Provider requests are delimited by
/// `ContextSnapshot`.
struct LedgerBuilder {
    totals: UsageTotals,
    open: Option<OpenRequest>,
    next_retry: u64,
}

impl LedgerBuilder {
    fn new(validated_completion: bool) -> Self {
        Self {
            totals: UsageTotals {
                validated_completion,
                ..UsageTotals::default()
            },
            open: None,
            next_retry: 0,
        }
    }

    fn apply(&mut self, kind: &EventKind) {
        match kind {
            EventKind::ContextSnapshot {
                request_kind,
                provider,
                model,
                system_bytes,
                tool_schema_bytes,
                history_bytes,
                tool_result_bytes,
                estimated_tokens,
                ..
            } => self.on_snapshot(RequestUsage {
                request_kind: *request_kind,
                provider: provider.clone(),
                model: model.clone(),
                system_bytes: *system_bytes,
                tool_schema_bytes: *tool_schema_bytes,
                history_bytes: *history_bytes,
                tool_result_bytes: *tool_result_bytes,
                estimated_input_tokens: *estimated_tokens,
                ..RequestUsage::default()
            }),
            EventKind::UsageBreakdown { .. }
            | EventKind::CumulativeUsage { .. }
            | EventKind::UsagePartial { .. }
            | EventKind::Usage { .. }
            | EventKind::ResponseCacheHit
            | EventKind::ProviderPhase { .. }
            | EventKind::RequestCompleted { .. }
            | EventKind::ToolQueueContinuation => {
                if let Some(request) = &mut self.open {
                    request.apply(kind, &mut self.totals.overflowed);
                }
            }
            EventKind::ToolFinished { .. }
            | EventKind::ToolEvidenceReused { .. }
            | EventKind::ToolEvidenceElided { .. }
            | EventKind::ToolCallsSuppressed { .. }
            | EventKind::CausalAnomalyDetected { .. } => self.on_tool(kind),
            EventKind::CompactionUsageUnknown { .. } | EventKind::CompactionState { .. } => {
                self.on_compaction(kind)
            }
            _ => {}
        }
    }

    fn on_snapshot(&mut self, mut usage: RequestUsage) {
        self.close_open();
        if usage.request_kind == RequestKind::ProviderTurn {
            usage.retry_count = self.next_retry;
        }
        self.open = Some(OpenRequest {
            usage,
            ..OpenRequest::default()
        });
    }

    fn on_tool(&mut self, kind: &EventKind) {
        let totals = &mut self.totals;
        match kind {
            EventKind::ToolFinished { duration_ms, .. } => {
                bump!(totals, tool_calls_executed, 1);
                bump!(totals, tool_latency_ms, *duration_ms);
                if let Some(request) = &mut self.open {
                    add(
                        &mut request.usage.tool_latency_ms,
                        *duration_ms,
                        &mut totals.overflowed,
                    );
                }
            }
            EventKind::ToolEvidenceReused {
                original_bytes,
                emitted_bytes,
                post_compaction,
            } => {
                bump!(
                    totals,
                    duplicate_evidence_bytes_avoided,
                    original_bytes.saturating_sub(*emitted_bytes)
                );
                // A post-compaction event is a reacquisition (the tool ran
                // again); only in-context duplicates are reused calls.
                if *post_compaction {
                    bump!(totals, post_compaction_reacquisitions, 1);
                } else {
                    bump!(totals, tool_calls_reused, 1);
                }
            }
            EventKind::ToolEvidenceElided {
                original_bytes,
                emitted_bytes,
                ..
            } => bump!(
                totals,
                duplicate_evidence_bytes_avoided,
                original_bytes.saturating_sub(*emitted_bytes)
            ),
            EventKind::ToolCallsSuppressed { count } => {
                bump!(totals, tool_calls_suppressed, *count)
            }
            EventKind::CausalAnomalyDetected {
                kind: CausalAnomalyKind::StagnantTurn | CausalAnomalyKind::NoProgressCandidate,
                ..
            } => {
                bump!(totals, no_progress_turns, 1);
                if let Some(request) = &mut self.open {
                    request.no_progress = true;
                }
            }
            _ => {}
        }
    }

    fn on_compaction(&mut self, kind: &EventKind) {
        match kind {
            EventKind::CompactionUsageUnknown { .. } => self.totals.usage_unknown = true,
            EventKind::CompactionState {
                state,
                tokens_before,
                tokens_after,
                ..
            } => match state {
                CompactionStatus::Applied => bump!(
                    self.totals,
                    compaction_tokens_saved,
                    tokens_before.saturating_sub(*tokens_after)
                ),
                CompactionStatus::Idle => {}
            },
            _ => {}
        }
    }

    /// Settles the open provider request, remembering the retry count the
    /// next provider turn inherits.
    fn close_open(&mut self) {
        if let Some(previous) = self.open.take() {
            let previous_kind = previous.usage.request_kind;
            let retry_count = self.totals.finish_request(previous);
            if previous_kind == RequestKind::ProviderTurn {
                self.next_retry = retry_count;
            }
        }
    }

    fn finish(mut self) -> UsageTotals {
        self.close_open();
        self.totals.mark_input_overflow();
        self.totals
    }
}

/// The run's token budget figure (uncached + cache write + cache read +
/// output tokens of its provider turns), folded incrementally: each call
/// applies only the events appended since the previous one, so checking the
/// budget every turn no longer rescans the whole run. It equals the same sum
/// over `UsageTotals::from_events` of the run's events.
#[derive(Default)]
pub(crate) struct BudgetMeter {
    ledger: Option<LedgerBuilder>,
    cursor: usize,
}

impl BudgetMeter {
    /// Tokens spent by the events from `start` on.
    pub(crate) fn spent(&mut self, events: &[SessionEvent], start: usize) -> u64 {
        let ledger = self.ledger.get_or_insert_with(|| {
            self.cursor = start;
            LedgerBuilder::new(false)
        });
        if let Some(new) = events.get(self.cursor..) {
            for event in new {
                ledger.apply(&event.kind);
            }
            self.cursor = events.len();
        }
        ledger.budget_tokens()
    }
}

impl LedgerBuilder {
    /// The budget sum `finish()` would report, without settling the open
    /// request: its usage is resolved the same way, on the side.
    fn budget_tokens(&self) -> u64 {
        let totals = &self.totals;
        let mut fields = [
            totals.uncached_input_tokens,
            totals.cache_write_tokens,
            totals.cache_read_tokens,
            totals.output_tokens,
        ];
        if let Some(open) = self
            .open
            .as_ref()
            .filter(|open| open.usage.request_kind != RequestKind::Compaction)
        {
            let (uncached, output) = if open.saw_breakdown {
                (open.usage.uncached_input_tokens, open.usage.output_tokens)
            } else {
                (open.fallback_input_tokens, open.fallback_output_tokens)
            };
            let open_fields = [
                uncached,
                open.usage.cache_write_tokens,
                open.usage.cache_read_tokens,
                output,
            ];
            for (field, value) in fields.iter_mut().zip(open_fields) {
                *field = field.saturating_add(value);
            }
        }
        fields.into_iter().fold(0, u64::saturating_add)
    }
}

impl UsageTotals {
    pub fn from_events(events: &[SessionEvent], validated_completion: bool) -> Self {
        let mut ledger = LedgerBuilder::new(validated_completion);
        for event in events {
            ledger.apply(&event.kind);
        }
        ledger.finish()
    }

    pub fn total_input_tokens(&self) -> u64 {
        self.checked_input_tokens().0
    }

    /// Fraction of input tokens served from prompt cache (`0.0` when input is zero).
    pub fn cache_hit_ratio(&self) -> f64 {
        let total = self.total_input_tokens();
        if total == 0 {
            0.0
        } else {
            self.cache_read_tokens as f64 / total as f64
        }
    }

    fn checked_input_tokens(&self) -> (u64, bool) {
        input_token_total(
            self.uncached_input_tokens,
            self.cache_write_tokens,
            self.cache_read_tokens,
        )
    }

    fn mark_input_overflow(&mut self) {
        let totals_overflowed = self.checked_input_tokens().1;
        let request_overflowed = self
            .requests
            .iter()
            .any(RequestUsage::input_tokens_overflowed);
        self.overflowed |= totals_overflowed || request_overflowed;
    }

    /// Settles a request and returns the retry count its successor inherits.
    fn finish_request(&mut self, mut open: OpenRequest) -> u64 {
        open.resolve_usage();
        let retry = if open.usage.failed || open.usage.cancelled {
            open.usage.retry_count.saturating_add(1)
        } else {
            0
        };
        if open.usage.request_kind == RequestKind::Compaction {
            self.push_compaction_request(open.usage);
        } else {
            self.fold_provider_turn(open.usage, open.no_progress);
        }
        retry
    }

    fn fold_provider_turn(&mut self, usage: RequestUsage, no_progress: bool) {
        if !usage.queued_tool_continuation {
            bump!(self, provider_turns, 1);
        }
        sum!(
            self, usage, &mut self.overflowed;
            uncached_input_tokens, cache_write_tokens, cache_write_5m_tokens,
            cache_write_1h_tokens, cache_read_tokens, output_tokens,
            reasoning_tokens, system_bytes, tool_schema_bytes, history_bytes,
            tool_result_bytes, provider_latency_ms
        );
        self.retry_count = self.retry_count.max(usage.retry_count);
        self.fold_outcome(&usage);
        if no_progress {
            bump!(self, no_progress_tokens, usage.total_tokens());
        }
        self.requests.push(usage);
    }

    /// Adds a compaction request. Its input-token overflow reaches
    /// `overflowed` through `mark_input_overflow` when the ledger finishes.
    fn push_compaction_request(&mut self, request: RequestUsage) {
        bump!(self, compaction_input_tokens, request.total_input_tokens());
        bump!(self, compaction_output_tokens, request.output_tokens);
        bump!(self, compaction_cache_read_tokens, request.cache_read_tokens);
        bump!(self, compaction_cache_write_tokens, request.cache_write_tokens);
        self.fold_outcome(&request);
        self.requests.push(request);
    }

    /// Outcome fields shared by every settled request. The estimation error
    /// is only ever non-zero for a request with known usage.
    fn fold_outcome(&mut self, request: &RequestUsage) {
        self.estimation_error_tokens = self
            .estimation_error_tokens
            .saturating_add(request.estimation_error_tokens);
        self.usage_unknown |= request.usage_unknown;
        if request.cancelled {
            bump!(self, cancelled_requests, 1);
        }
    }
}

/// Sum of the three input-token buckets, saturated at `u64::MAX` (the flag
/// reports that saturation).
fn input_token_total(
    uncached_input_tokens: u64,
    cache_write_tokens: u64,
    cache_read_tokens: u64,
) -> (u64, bool) {
    uncached_input_tokens
        .checked_add(cache_write_tokens)
        .and_then(|total| total.checked_add(cache_read_tokens))
        .map_or((u64::MAX, true), |total| (total, false))
}

fn add(slot: &mut u64, value: u64, overflowed: &mut bool) {
    let (sum, did_overflow) = slot.overflowing_add(value);
    *slot = if did_overflow { u64::MAX } else { sum };
    *overflowed |= did_overflow;
}

fn signed_difference(estimated: u64, actual: u64) -> i64 {
    let difference = i128::from(estimated) - i128::from(actual);
    difference.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

#[cfg(test)]
mod budget_meter_tests {
    use super::*;

    fn snapshot(request_kind: RequestKind) -> EventKind {
        EventKind::ContextSnapshot {
            request_kind,
            provider: "p".into(),
            model: "m".into(),
            system_bytes: 1,
            tool_schema_bytes: 1,
            history_bytes: 1,
            tool_result_bytes: 0,
            serialized_chars: 1,
            estimated_tokens: 10,
            context_window_tokens: 1_000,
            context_tokens: 10,
        }
    }

    fn breakdown(uncached: u64, write: u64, read: u64, output: u64) -> EventKind {
        EventKind::UsageBreakdown {
            usage: crate::UsageBreakdown {
                uncached_input_tokens: uncached,
                cache_write_tokens: write,
                cache_read_tokens: read,
                output_tokens: output,
                reasoning_tokens: 0,
                usage_unknown: false,
            },
        }
    }

    fn budget_by_rescan(events: &[SessionEvent], start: usize) -> u64 {
        let spent = UsageTotals::from_events(&events[start..], false);
        spent
            .uncached_input_tokens
            .saturating_add(spent.cache_write_tokens)
            .saturating_add(spent.cache_read_tokens)
            .saturating_add(spent.output_tokens)
    }

    #[test]
    fn incremental_budget_equals_a_rescan_after_every_event() {
        let kinds = vec![
            breakdown(999, 0, 0, 999), // before the run: ignored
            snapshot(RequestKind::ProviderTurn),
            breakdown(100, 20, 300, 40),
            snapshot(RequestKind::ProviderTurn),
            EventKind::Usage {
                input_tokens: 70,
                output_tokens: 5,
            },
            snapshot(RequestKind::Compaction),
            EventKind::Usage {
                input_tokens: 5_000,
                output_tokens: 500,
            },
            snapshot(RequestKind::ProviderTurn),
            EventKind::Usage {
                input_tokens: 11,
                output_tokens: 1,
            },
            breakdown(8, 0, 2, 3),
            snapshot(RequestKind::ProviderTurn),
            breakdown(u64::MAX, 1, 0, 0),
        ];
        let events: Vec<SessionEvent> = kinds
            .into_iter()
            .enumerate()
            .map(|(seq, kind)| SessionEvent::new(seq as u64, kind))
            .collect();
        let mut meter = BudgetMeter::default();
        for end in 1..=events.len() {
            assert_eq!(
                meter.spent(&events[..end], 1),
                budget_by_rescan(&events[..end], 1),
                "after {end} events"
            );
        }
    }

    #[test]
    fn queued_tool_continuation_skips_provider_turn_and_calibration_without_tainting_usage_unknown()
    {
        let kinds = vec![
            snapshot(RequestKind::ProviderTurn),
            breakdown(100, 0, 50, 20),
            EventKind::Usage {
                input_tokens: 150,
                output_tokens: 20,
            },
            EventKind::RequestCompleted {
                provider_latency_ms: 40,
                cancelled: false,
                failed: false,
            },
            snapshot(RequestKind::ProviderTurn),
            EventKind::ToolQueueContinuation,
            EventKind::RequestCompleted {
                provider_latency_ms: 5,
                cancelled: false,
                failed: false,
            },
            snapshot(RequestKind::ProviderTurn),
            breakdown(200, 0, 100, 30),
            EventKind::Usage {
                input_tokens: 300,
                output_tokens: 30,
            },
            EventKind::RequestCompleted {
                provider_latency_ms: 50,
                cancelled: false,
                failed: false,
            },
        ];
        let events: Vec<SessionEvent> = kinds
            .into_iter()
            .enumerate()
            .map(|(seq, kind)| SessionEvent::new(seq as u64, kind))
            .collect();
        let totals = UsageTotals::from_events(&events, false);
        assert_eq!(totals.provider_turns, 2);
        assert!(!totals.usage_unknown);
        assert_eq!(totals.requests.len(), 3);
        assert!(totals.requests[0].usable_for_calibration());
        assert!(totals.requests[1].queued_tool_continuation);
        assert!(!totals.requests[1].usage_unknown);
        assert_eq!(totals.requests[1].estimation_error_tokens, 0);
        assert!(!totals.requests[1].usable_for_calibration());
        assert!(totals.requests[2].usable_for_calibration());
    }

    #[test]
    fn cumulative_usage_preserves_billing_totals_without_skewing_estimation_error_or_calibration() {
        let kinds = vec![
            snapshot(RequestKind::ProviderTurn),
            EventKind::ContextUsage {
                used_tokens: 56_528,
                window_tokens: Some(1_000_000),
            },
            EventKind::CumulativeUsage {
                usage: crate::UsageBreakdown {
                    uncached_input_tokens: 61_837,
                    cache_write_tokens: 0,
                    cache_read_tokens: 402_830,
                    output_tokens: 15_080,
                    reasoning_tokens: 3_107,
                    usage_unknown: false,
                },
            },
            EventKind::RequestCompleted {
                provider_latency_ms: 8_185,
                cancelled: false,
                failed: false,
            },
        ];
        let events: Vec<SessionEvent> = kinds
            .into_iter()
            .enumerate()
            .map(|(seq, kind)| SessionEvent::new(seq as u64, kind))
            .collect();
        let totals = UsageTotals::from_events(&events, false);
        assert!(!totals.usage_unknown);
        assert_eq!(totals.uncached_input_tokens, 61_837);
        assert_eq!(totals.cache_read_tokens, 402_830);
        assert_eq!(totals.output_tokens, 15_080);
        assert_eq!(totals.reasoning_tokens, 3_107);
        assert_eq!(totals.requests.len(), 1);
        assert!(totals.requests[0].cumulative_usage);
        assert!(!totals.requests[0].usable_for_calibration());
        assert_eq!(totals.requests[0].estimation_error_tokens, 0);
    }

    #[test]
    fn usage_totals_tracks_cache_ttl_buckets_compaction_cache_and_hit_ratio() {
        let mut totals = UsageTotals::default();
        assert_eq!(totals.cache_hit_ratio(), 0.0);

        let mut open = OpenRequest::default();
        let mut overflowed = false;
        open.usage.request_kind = RequestKind::ProviderTurn;
        open.usage.uncached_input_tokens = 250;
        open.usage.cache_write_tokens = 150;
        open.usage.cache_read_tokens = 600;
        open.apply_cache_write_ttl(Some(100), Some(50), &mut overflowed);
        open.saw_breakdown = true;
        open.saw_terminal_usage = true;
        open.input_usage_known = true;
        open.output_usage_known = true;
        totals.finish_request(open);

        assert!(!overflowed);
        assert_eq!(totals.cache_write_5m_tokens, 100);
        assert_eq!(totals.cache_write_1h_tokens, 50);
        assert!((totals.cache_hit_ratio() - 0.6).abs() < 1e-9);

        let events: Vec<SessionEvent> = vec![
            snapshot(RequestKind::Compaction),
            breakdown(200, 40, 160, 50),
            EventKind::RequestCompleted {
                provider_latency_ms: 10,
                cancelled: false,
                failed: false,
            },
        ]
        .into_iter()
        .enumerate()
        .map(|(seq, kind)| SessionEvent::new(seq as u64, kind))
        .collect();
        let compacted = UsageTotals::from_events(&events, false);
        assert_eq!(compacted.compaction_cache_read_tokens, 160);
        assert_eq!(compacted.compaction_cache_write_tokens, 40);
        assert_eq!(compacted.cache_read_tokens, 0);
        assert_eq!(compacted.cache_write_tokens, 0);
    }

    #[test]
    fn vertex_multichunk_partial_then_breakdown_and_usage_resolves_known() {
        let events: Vec<SessionEvent> = vec![
            snapshot(RequestKind::ProviderTurn),
            EventKind::UsagePartial {
                input_tokens: 100,
                output_tokens: 15,
                input_known: false,
                output_known: false,
            },
            EventKind::UsageBreakdown {
                usage: crate::UsageBreakdown {
                    uncached_input_tokens: 60,
                    cache_write_tokens: 0,
                    cache_read_tokens: 40,
                    output_tokens: 20,
                    reasoning_tokens: 8,
                    usage_unknown: false,
                },
            },
            EventKind::Usage {
                input_tokens: 100,
                output_tokens: 20,
            },
            EventKind::RequestCompleted {
                provider_latency_ms: 25,
                cancelled: false,
                failed: false,
            },
        ]
        .into_iter()
        .enumerate()
        .map(|(seq, kind)| SessionEvent::new(seq as u64, kind))
        .collect();
        let totals = UsageTotals::from_events(&events, false);
        assert!(!totals.usage_unknown);
        assert_eq!(totals.uncached_input_tokens, 60);
        assert_eq!(totals.cache_read_tokens, 40);
        assert_eq!(totals.output_tokens, 20);
        assert_eq!(totals.reasoning_tokens, 8);
    }

    #[test]
    fn anthropic_missing_message_start_with_zero_sentinel_stays_usage_unknown() {
        let events: Vec<SessionEvent> = vec![
            snapshot(RequestKind::ProviderTurn),
            breakdown(0, 0, 0, 7),
            EventKind::UsagePartial {
                input_tokens: 0,
                output_tokens: 7,
                input_known: false,
                output_known: true,
            },
            EventKind::Usage {
                input_tokens: 0,
                output_tokens: 0,
            },
            EventKind::RequestCompleted {
                provider_latency_ms: 25,
                cancelled: false,
                failed: false,
            },
        ]
        .into_iter()
        .enumerate()
        .map(|(seq, kind)| SessionEvent::new(seq as u64, kind))
        .collect();
        let totals = UsageTotals::from_events(&events, false);
        assert!(totals.usage_unknown);
    }
}
