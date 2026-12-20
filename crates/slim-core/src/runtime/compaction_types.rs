use super::*;

#[derive(Clone, Copy)]
pub(super) struct CompactionUsageEvent {
    pub(super) input_tokens: u64,
    pub(super) output_tokens: u64,
    pub(super) input_known: bool,
    pub(super) output_known: bool,
}

#[derive(Default)]
pub(super) struct CompactionSummary {
    pub(super) text: String,
    pub(super) usage: crate::UsageBreakdown,
    pub(super) fallback_input_tokens: u64,
    pub(super) fallback_output_tokens: u64,
    pub(super) usage_events: Vec<CompactionUsageEvent>,
    pub(super) breakdown_events: Vec<crate::UsageBreakdown>,
    pub(super) time_to_first_byte_ms: Option<u64>,
    pub(super) time_to_first_semantic_ms: Option<u64>,
    pub(super) breakdown_seen: bool,
    pub(super) stop_reason: Option<String>,
    pub(super) saw_tool_call: bool,
}

impl CompactionSummary {
    /// Terminal/partial counters are only a fallback for a stream without a
    /// provider breakdown.
    fn add_counts(&mut self, input_tokens: u64, output_tokens: u64) {
        if !self.breakdown_seen {
            self.fallback_input_tokens =
                self.fallback_input_tokens.saturating_add(input_tokens);
            self.fallback_output_tokens =
                self.fallback_output_tokens.saturating_add(output_tokens);
            self.usage.uncached_input_tokens = self.fallback_input_tokens;
            self.usage.output_tokens = self.fallback_output_tokens;
        }
    }

    pub(super) fn push(&mut self, event: ProviderEvent) {
        match event {
            ProviderEvent::TextDelta(delta) => self.text.push_str(&delta),
            ProviderEvent::Usage {
                input_tokens,
                output_tokens,
            } => {
                self.add_counts(input_tokens, output_tokens);
                self.usage_events.push(CompactionUsageEvent {
                    input_tokens,
                    output_tokens,
                    input_known: true,
                    output_known: true,
                });
            }
            ProviderEvent::UsagePartial {
                input_tokens,
                output_tokens,
                input_complete,
                output_complete,
            } => {
                self.add_counts(input_tokens, output_tokens);
                self.usage_events.push(CompactionUsageEvent {
                    input_tokens,
                    output_tokens,
                    input_known: input_complete,
                    output_known: output_complete,
                });
            }
            ProviderEvent::Stopped { reason } => self.stop_reason = Some(reason),
            ProviderEvent::ToolCallStart { .. }
            | ProviderEvent::ToolCallDelta { .. }
            | ProviderEvent::ToolCallInputDelta { .. }
            | ProviderEvent::ToolCallProgress { .. }
            | ProviderEvent::ToolCallComplete { .. }
            | ProviderEvent::ToolCall { .. } => self.saw_tool_call = true,
            ProviderEvent::UsageBreakdown { usage } | ProviderEvent::CumulativeUsage { usage } => {
                if !self.breakdown_seen {
                    let prev_unknown = self.usage.usage_unknown;
                    self.breakdown_seen = true;
                    self.usage = usage;
                    self.usage.usage_unknown |= prev_unknown;
                } else {
                    self.usage.absorb(usage);
                }
                self.breakdown_events.push(usage);
            }
            ProviderEvent::ContextUsage { .. }
            | ProviderEvent::CacheWriteTtl { .. }
            | ProviderEvent::ResponseCacheHit
            | ProviderEvent::ToolQueueContinuation
            | ProviderEvent::ResponseId(_) => {}
            ProviderEvent::Phase {
                phase: ProviderPhase::FirstByte,
                elapsed_ms,
            } => {
                self.time_to_first_byte_ms.get_or_insert(elapsed_ms);
            }
            ProviderEvent::Phase {
                phase: ProviderPhase::FirstSemantic,
                elapsed_ms,
            } => {
                self.time_to_first_semantic_ms.get_or_insert(elapsed_ms);
            }
            ProviderEvent::ReasoningDelta(_)
            | ProviderEvent::ResponsesReasoning(_)
            | ProviderEvent::ChatReasoning(_)
            | ProviderEvent::ThinkingBlock { .. }
            | ProviderEvent::ReasoningStarted
            | ProviderEvent::ReasoningEnded
            | ProviderEvent::Phase { .. }
            | ProviderEvent::Heartbeat
            | ProviderEvent::ContentBlockStop { .. } => {}
        }
    }

    /// Pi's checks of a summarization response: a terminal stop, no tool
    /// call, not cut short, not filtered, and some text.
    pub(super) fn validate(&self) -> Result<(), ProviderError> {
        let raw_reason = self.stop_reason.as_deref().ok_or_else(|| {
            ProviderError::invalid("summary provider stream ended without a stop reason")
                })?;
        let normalized = raw_reason.trim().to_ascii_lowercase();
        if self.saw_tool_call
            || matches!(
                normalized.as_str(),
                "tool_calls" | "function_call" | "tool_use"
            )
        {
            return Err(ProviderError::invalid("summary provider attempted to call a tool"));
        }
        let stop = classify_provider_stop_reason(raw_reason, &[]).map_err(|error| match error {
            ProviderError::InvalidResponse { message } => ProviderError::invalid(format!(
                "summary provider returned an invalid stop reason: {message}"
            )),
            other => other,
        })?;
        match stop {
            ProviderTurnStop::Normal => {}
            ProviderTurnStop::Truncated | ProviderTurnStop::ContextWindowExceeded => {
                return Err(ProviderError::invalid(SUMMARY_TRUNCATED));
            }
            ProviderTurnStop::Filtered => {
                return Err(ProviderError::invalid("summary provider response was filtered"));
            }
        }
        if self.text.trim().is_empty() {
            return Err(ProviderError::invalid("summary provider returned an empty summary"));
        }
        Ok(())
    }
}

/// The failure of a summary that ran into its output limit.
pub(super) const SUMMARY_TRUNCATED: &str = "summary provider response was truncated (its output cap derives from compaction.reserve_tokens: 80% for the history, 50% for a split turn; raise compaction.reserve_tokens)";

/// Whether `error` is a summary cut short by its output limit.
pub(super) fn is_truncated_summary(error: &ProviderError) -> bool {
    matches!(error, ProviderError::InvalidResponse { message } if message == SUMMARY_TRUNCATED)
}

/// Why this turn compacts before sending its request, and what its context
/// estimate may rely on.
#[derive(Clone, Copy)]
pub(super) struct CompactionTrigger {
    pub(super) reason: CompactionReason,
    /// The turn cannot go on without the compaction: a manual or overflow
    /// request, or a request that does not fit the context gate. Otherwise
    /// the trigger is Pi's soft line, and a failed compaction is reported and
    /// the request is sent as it is.
    pub(super) required: bool,
    pub(super) usage: ContextUsage,
    /// Whether `finalize_compaction` should build the next provider request
    /// (`true` for live loop turns, `false` for lone `/compact` runs).
    pub(super) build_next_request: bool,
}

pub(super) enum CompactionOutcome {
    /// History was replaced; `Some(request)` carries the pre-built turn request
    /// when `build_next_request` was requested.
    Applied(Option<Box<PreparedProviderRequest>>),
    Skipped,
    Cancelled,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vertex_multichunk_breakdown_replaces_partial_fallback_without_double_counting() {
        let mut summary = CompactionSummary::default();
        summary.push(ProviderEvent::UsagePartial {
            input_tokens: 100,
            output_tokens: 15,
            input_complete: false,
            output_complete: false,
        });
        summary.push(ProviderEvent::UsageBreakdown {
            usage: crate::UsageBreakdown {
                uncached_input_tokens: 60,
                cache_write_tokens: 0,
                cache_read_tokens: 40,
                output_tokens: 20,
                reasoning_tokens: 8,
                usage_unknown: false,
            },
        });
        summary.push(ProviderEvent::Usage {
            input_tokens: 100,
            output_tokens: 20,
        });
        assert_eq!(summary.usage.uncached_input_tokens, 60);
        assert_eq!(summary.usage.cache_read_tokens, 40);
        assert_eq!(summary.usage.output_tokens, 20);
        assert_eq!(summary.usage.reasoning_tokens, 8);
        assert!(!summary.usage.usage_unknown);
    }

    #[test]
    fn fallback_counts_apply_when_no_breakdown_arrives() {
        let mut summary = CompactionSummary::default();
        summary.push(ProviderEvent::UsagePartial {
            input_tokens: 40,
            output_tokens: 5,
            input_complete: true,
            output_complete: false,
        });
        summary.push(ProviderEvent::Usage {
            input_tokens: 10,
            output_tokens: 15,
        });
        assert_eq!(summary.usage.uncached_input_tokens, 50);
        assert_eq!(summary.usage.output_tokens, 20);
    }
}
