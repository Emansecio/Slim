use super::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AgentLoopConfig {
    /// Run ceiling, uncapped unless configured: a run ends on the provider, on
    /// the time budget or on the no-progress guards, never on a turn count of
    /// its own accord.
    pub max_turns: usize,
    /// Per-turn mutating native action slots; then_run reserves a second slot.
    pub max_mutating_tool_calls: usize,
    /// Per-turn read batch cap (read/list/search). Not a run total.
    pub max_read_tool_calls: usize,
    /// Cumulative native action slots reserved across the run; then_run reserves a second slot.
    pub max_total_tool_calls: usize,
    pub max_result_bytes: usize,
    pub context_window_tokens: u64,
    /// What the context gate keeps free for the answer: the request's output
    /// limit when the wire carries one.
    pub context_reserve_tokens: u64,
    /// When positive, a request's reserve (and its output limit) shrinks to
    /// the room left in the window, never below this floor, instead of
    /// compacting while that room is still ample. Zero keeps the reserve
    /// fixed; a truncation recovery's raised limit also does.
    pub context_reserve_floor_tokens: u64,
    pub context_compaction_enabled: bool,
    /// First automatic provider-recovery delay; it doubles per attempt (at most 16x).
    /// A provider's retry-after still wins when it is longer.
    pub provider_recovery_backoff: std::time::Duration,
    /// Wall-clock budget of one run. From three quarters on, tuning-only
    /// patches are refused; once spent, the run asks for its final answer.
    pub time_budget: Option<std::time::Duration>,
    /// Opt-in latency optimization: after a workspace mutation and a clean
    /// verification check pass, lower model reasoning effort for follow-up turns
    /// on supported OpenAI/Codex adapters without altering prompt-cache prefixes.
    pub adaptive_reasoning: bool,
    /// Preserve the canonical Auto tool schema envelope across ReadOnly/Plan/Auto
    /// mode switches (gating mutations locally at admission) so KV-cache prefixes
    /// remain intact across `Plan -> Auto` transitions.
    pub stable_tool_envelope: bool,
    /// Opt-in cache keep-alive pings before TTL expiry (OFF by default).
    pub cache_keep_alive: bool,
    /// Maximum session idle duration allowed for cache keep-alive pings (seconds, capped at 900).
    pub cache_keep_alive_max_secs: u64,
    /// Optional cumulative total token cap for bounded subagent/task runs.
    pub max_total_tokens: Option<u64>,
    /// Prompt the agent once per unvalidated mutation wave before concluding a
    /// run so planned changes, checks, and visual outputs are verified.
    pub verify_before_finish: bool,
}

impl AgentLoopConfig {
    /// Turns are not capped unless configured (`max_turns`, `SLIM_MAX_TURNS`).
    pub const DEFAULT_MAX_TURNS: usize = usize::MAX;
    /// Tool calls are not capped unless configured: the time budget and the
    /// no-progress guards end a run that stops advancing.
    pub const DEFAULT_MAX_MUTATING_TOOL_CALLS: usize = usize::MAX;
    pub const DEFAULT_MAX_READ_TOOL_CALLS: usize = usize::MAX;
    pub const DEFAULT_MAX_TOTAL_TOOL_CALLS: usize = usize::MAX;
    /// What the results of one tool batch may present in total, before the
    /// window squeeze: the results share it in proportion to their own caps.
    /// A cap above this (`max_result_bytes`, the read presentation size) keeps
    /// a lone result whole.
    pub const DEFAULT_MAX_BATCH_RESULT_BYTES: usize = 24 * 1024;
    pub const DEFAULT_PROVIDER_RECOVERY_BACKOFF: std::time::Duration =
        std::time::Duration::from_millis(500);
}

impl Default for AgentLoopConfig {
    fn default() -> Self {
        Self {
            max_turns: Self::DEFAULT_MAX_TURNS,
            max_mutating_tool_calls: Self::DEFAULT_MAX_MUTATING_TOOL_CALLS,
            max_read_tool_calls: Self::DEFAULT_MAX_READ_TOOL_CALLS,
            max_total_tool_calls: Self::DEFAULT_MAX_TOTAL_TOOL_CALLS,
            max_result_bytes: 12 * 1024,
            context_window_tokens: 32_000,
            context_reserve_tokens: 4_096,
            context_reserve_floor_tokens: 0,
            context_compaction_enabled: true,
            provider_recovery_backoff: Self::DEFAULT_PROVIDER_RECOVERY_BACKOFF,
            time_budget: None,
            adaptive_reasoning: true,
            stable_tool_envelope: false,
            cache_keep_alive: false,
            cache_keep_alive_max_secs: 900,
            max_total_tokens: None,
            verify_before_finish: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AgentLoopStop {
    ProviderCompleted,
    ProviderTruncated,
    ProviderFiltered,
    TurnLimit,
    ToolLimit,
    /// `time_budget` elapsed.
    TimeLimit,
    /// `max_total_tokens` budget exhausted.
    TokenLimit,
    RepeatedFailedTool,
    /// The causal ledger asked to stop (repeated evidence / stagnant turns):
    /// continuing would only burn turns without progress.
    NoProgress,
    Cancelled,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentLoopResult {
    pub next_seq: u64,
    pub turns: usize,
    pub stop: AgentLoopStop,
    pub tool_results: Vec<ToolResult>,
    pub usage: UsageTotals,
}

pub(super) struct ProviderTurnResult {
    pub(super) next_seq: u64,
    pub(super) blocks_tools: bool,
    pub(super) stop: ProviderTurnStop,
    pub(super) responses_reasoning: Vec<crate::provider::ResponsesReasoning>,
    pub(super) chat_reasoning: Option<crate::provider::ChatReasoning>,
}

impl ProviderTurnResult {
    /// The assistant message for this turn; moves the reasoning state into it.
    pub(super) fn take_assistant_message(
        &mut self,
        text: String,
        calls: Vec<ProviderToolCall>,
    ) -> ProviderMessage {
        let mut assistant = ProviderMessage::assistant(text, calls);
        assistant.responses_reasoning = std::mem::take(&mut self.responses_reasoning);
        assistant.chat_reasoning = self.chat_reasoning.take();
        assistant
    }
}
