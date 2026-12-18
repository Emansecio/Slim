use crate::protocol::OperatingMode;
use crate::provider::{ProviderPhase, UsageBreakdown};
use crate::QuestionOption;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CausalProgressKind {
    WorkspaceChanged,
    ValidationGreen,
    NewEvidence,
    DiagnosticsChanged,
    DistinctFailure,
    ExternalInput,
    DependencyChanged,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CausalBoundaryKind {
    PotentiallyVolatile,
    Unclassifiable,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CausalAnomalyKind {
    ReusableEvidence,
    RepeatedFailure,
    RedundantValidation,
    StagnantTurn,
    NoProgressCandidate,
    /// Consecutive turns whose only edits retuned numbers or colours.
    TuningLoop,
}

/// Ordered from least to most trusted: `Low < Medium < High`.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CausalConfidence {
    Low,
    Medium,
    High,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CausalShadowAction {
    Observe,
    WouldReuse,
    WouldReject,
    WouldWarn,
    WouldStop,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestKind {
    #[default]
    ProviderTurn,
    Compaction,
}

/// Provider-declared meaning of the reasoning stream.  Adapters only emit a
/// classification when their wire protocol identifies the exposed content;
/// an absent event intentionally leaves the UI unclassified.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningClassification {
    Summary,
    Text,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SessionEvent {
    pub seq: u64,
    pub kind: EventKind,
}

impl SessionEvent {
    pub fn new(seq: u64, kind: EventKind) -> Self {
        Self { seq, kind }
    }
}

impl EventKind {
    /// The event that reports a failed automatic compaction: the run goes on
    /// with the history it has. The detail is the live activity label, and
    /// [`EventKind::auto_compaction_failure`] lets an interface keep it.
    pub fn auto_compaction_failed(reason: &str) -> Self {
        Self::ProviderPhase {
            phase: ProviderPhase::Compacting,
            elapsed_ms: 0,
            detail: Some(format!("{AUTO_COMPACTION_FAILED_PREFIX}{reason}")),
        }
    }

    /// The message of a failed automatic compaction, when this event is one.
    pub fn auto_compaction_failure(&self) -> Option<&str> {
        match self {
            Self::ProviderPhase {
                phase: ProviderPhase::Compacting,
                detail: Some(detail),
                ..
            } if detail.starts_with(AUTO_COMPACTION_FAILED_PREFIX) => Some(detail),
            _ => None,
        }
    }

    /// A history that did not fit the window even after compaction was cut
    /// down (`detail` says what), and the run went on with it.
    pub fn context_trimmed(detail: &str) -> Self {
        Self::ProviderPhase {
            phase: ProviderPhase::Compacting,
            elapsed_ms: 0,
            detail: Some(format!("{CONTEXT_TRIMMED_PREFIX}{detail}")),
        }
    }

    /// Routine context pruning (proactive observation masking or pre-compaction
    /// micro-prune). Recorded in the event stream for telemetry without firing
    /// post-run overflow warnings.
    pub fn context_pruned(detail: &str) -> Self {
        Self::ProviderPhase {
            phase: ProviderPhase::Compacting,
            elapsed_ms: 0,
            detail: Some(detail.to_owned()),
        }
    }

    /// The message of a history cut down to fit the window, when this event
    /// is one.
    pub fn context_trim_notice(&self) -> Option<&str> {
        match self {
            Self::ProviderPhase {
                phase: ProviderPhase::Compacting,
                detail: Some(detail),
                ..
            } if detail.starts_with(CONTEXT_TRIMMED_PREFIX) => Some(detail),
            _ => None,
        }
    }
}

/// Start of the `ProviderPhase::Compacting` detail that reports a failed
/// automatic compaction.
const AUTO_COMPACTION_FAILED_PREFIX: &str = "Auto-compaction failed: ";

/// Start of the `ProviderPhase::Compacting` detail that reports a history cut
/// down because it did not fit the window.
const CONTEXT_TRIMMED_PREFIX: &str = "Context trimmed to fit the window: ";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type")]
pub enum EventKind {
    ShellJobChanged {
        job: crate::runtime::ShellJobInfo,
    },
    SessionStarted {
        session_id: String,
    },
    ModeChanged {
        mode: OperatingMode,
    },
    AssistantTextDelta {
        text: String,
    },
    ReasoningDelta {
        text: String,
    },
    /// Adapter-known classification for the following reasoning stream.
    ReasoningClassification {
        classification: ReasoningClassification,
    },
    ThinkingStarted,
    ThinkingEnded,
    ProviderPhase {
        phase: ProviderPhase,
        #[serde(default)]
        elapsed_ms: u64,
        #[serde(default)]
        detail: Option<String>,
    },
    /// A retry has been scheduled; the wait is a delay, not work progress.
    RetryScheduled {
        attempt: u32,
        limit: u32,
        wait_ms: u64,
        #[serde(default)]
        reason: Option<String>,
    },
    AssistantEnded {
        reason: String,
    },
    UsagePartial {
        input_tokens: u64,
        output_tokens: u64,
        #[serde(default)]
        input_known: bool,
        #[serde(default)]
        output_known: bool,
    },
    UsageBreakdown {
        usage: UsageBreakdown,
    },
    ContextUsage {
        used_tokens: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window_tokens: Option<u64>,
    },
    CumulativeUsage {
        usage: UsageBreakdown,
    },
    Usage {
        input_tokens: u64,
        output_tokens: u64,
    },
    ResponseCacheHit,
    ToolQueueContinuation,
    GoalAssurance {
        verified: bool,
    },
    ToolStarted {
        #[serde(default)]
        batch_id: String,
        #[serde(default)]
        call_id: String,
        name: String,
        #[serde(default)]
        arguments: String,
    },
    /// Tool arguments and policy checks completed, before executor admission.
    ToolPrepared {
        #[serde(default)]
        batch_id: String,
        #[serde(default)]
        call_id: String,
        name: String,
    },
    /// The call was admitted to an execution segment/pool.
    ToolAdmitted {
        #[serde(default)]
        batch_id: String,
        #[serde(default)]
        call_id: String,
        name: String,
    },
    ToolCall {
        name: String,
        arguments: String,
    },
    ProviderToolCall {
        id: String,
        name: String,
        arguments: String,
    },
    ToolOutput {
        #[serde(default)]
        batch_id: String,
        #[serde(default)]
        call_id: String,
        name: String,
        output: String,
    },
    /// Final output of a shell job whose initial ToolOutput acknowledged its
    /// launch. It shares the original call identity without creating a second
    /// provider tool result.
    ToolJobOutput {
        #[serde(default)]
        batch_id: String,
        #[serde(default)]
        call_id: String,
        name: String,
        output: String,
    },
    ToolProgress {
        #[serde(default)]
        batch_id: String,
        #[serde(default)]
        call_id: String,
        name: String,
        preview: String,
    },
    /// Facts from the native process backing a tool call. These describe the
    /// process boundary only; they do not determine the surrounding task's
    /// semantic success.
    ToolProcessFinished {
        #[serde(default)]
        batch_id: String,
        #[serde(default)]
        call_id: String,
        name: String,
        process: crate::process::ProcessExecutionFacts,
    },
    /// Line view of the edits a successful `patch` applied, for display.
    /// It follows the call's `ToolOutput` and precedes its `ToolFinished`.
    ToolEditApplied {
        #[serde(default)]
        batch_id: String,
        #[serde(default)]
        call_id: String,
        name: String,
        diff: ToolEditDiff,
    },
    ToolFinished {
        #[serde(default)]
        batch_id: String,
        #[serde(default)]
        call_id: String,
        name: String,
        success: bool,
        #[serde(default)]
        duration_ms: u64,
    },
    /// One call a `codemode` program made (`slim.<tool>` or
    /// `mcp.<server>.<tool>`), nested under the codemode call it belongs to.
    /// Display only: steps are not provider tool calls, so they never reach
    /// the durable session, the usage totals or the provider conversation.
    ToolStepStarted {
        batch_id: String,
        /// The codemode call.
        call_id: String,
        /// Unique within the session.
        step_id: String,
        /// As the program named it.
        name: String,
        /// Redacted JSON arguments.
        arguments: String,
    },
    /// Outcome of a [`EventKind::ToolStepStarted`] step. `output` is the
    /// redacted result (or error), bounded; `diff` is the edit a successful
    /// `slim.patch` applied.
    ToolStepFinished {
        batch_id: String,
        call_id: String,
        step_id: String,
        name: String,
        success: bool,
        duration_ms: u64,
        output: String,
        diff: Option<ToolEditDiff>,
    },
    ToolEvidenceReused {
        #[serde(default)]
        original_bytes: u64,
        #[serde(default)]
        emitted_bytes: u64,
        #[serde(default)]
        post_compaction: bool,
    },
    ToolEvidenceElided {
        #[serde(default)]
        count: u64,
        #[serde(default)]
        original_bytes: u64,
        #[serde(default)]
        emitted_bytes: u64,
    },
    ToolCallsSuppressed {
        #[serde(default)]
        count: u64,
    },
    CacheDriftDetected {
        #[serde(default)]
        provider: String,
        #[serde(default)]
        model: String,
        #[serde(default)]
        hit_ratio_pct: u8,
        #[serde(default)]
        input_tokens: u64,
        #[serde(default)]
        cache_read_tokens: u64,
        #[serde(default)]
        cause: String,
    },
    CausalProgressObserved {
        #[serde(default)]
        batch_id: Box<str>,
        #[serde(default)]
        call_id: Box<str>,
        kind: CausalProgressKind,
        tool_name: Box<str>,
        call_fingerprint: Box<str>,
        evidence_id: Box<str>,
        workspace_revision: u64,
    },
    CausalBoundaryObserved {
        #[serde(default)]
        batch_id: Box<str>,
        #[serde(default)]
        call_id: Box<str>,
        kind: CausalBoundaryKind,
        tool_name: Box<str>,
        call_fingerprint: Box<str>,
        uncertainty_epoch: u64,
    },
    CausalAnomalyDetected {
        #[serde(default)]
        batch_id: Box<str>,
        #[serde(default)]
        call_id: Box<str>,
        kind: CausalAnomalyKind,
        tool_name: Box<str>,
        call_fingerprint: Box<str>,
        evidence_id: Box<str>,
        workspace_revision: u64,
        occurrence: u32,
        confidence: CausalConfidence,
        action: CausalShadowAction,
    },
    ArtifactStored {
        id: String,
        size: u64,
    },
    CompactionCompleted,
    CompactionUsageUnknown {
        #[serde(default)]
        estimated_input_tokens: u64,
        #[serde(default)]
        reason: String,
    },
    CompactionState {
        state: crate::context::CompactionStatus,
        reason: crate::context::CompactionReason,
        #[serde(default)]
        tokens_before: u64,
        #[serde(default)]
        tokens_after: u64,
        #[serde(default)]
        duration_ms: u64,
    },
    /// Per-turn wire-size snapshot emitted before each provider request so
    /// token-economy regressions are observable in the session log.
    ContextSnapshot {
        #[serde(default)]
        request_kind: RequestKind,
        #[serde(default)]
        provider: String,
        #[serde(default)]
        model: String,
        #[serde(default)]
        system_bytes: u64,
        #[serde(default, alias = "tools_bytes")]
        tool_schema_bytes: u64,
        history_bytes: u64,
        #[serde(default)]
        tool_result_bytes: u64,
        #[serde(default)]
        serialized_chars: u64,
        #[serde(default)]
        estimated_tokens: u64,
        #[serde(default)]
        context_window_tokens: u64,
        /// Effective context size the model holds for this request: the last
        /// provider-reported usage anchor plus the estimated trailing messages
        /// (or the full local estimate without an anchor). Stateful providers
        /// (ACP) keep the real context on their side, so `estimated_tokens` of
        /// the local request may be far smaller. Zero on legacy records.
        #[serde(default)]
        context_tokens: u64,
    },
    RequestCompleted {
        #[serde(default)]
        provider_latency_ms: u64,
        #[serde(default)]
        cancelled: bool,
        #[serde(default)]
        failed: bool,
    },
    ApprovalRequired {
        #[serde(default)]
        request_id: String,
        #[serde(default)]
        summary: String,
        #[serde(default)]
        persisted: bool,
    },
    InputRequired {
        #[serde(default)]
        request_id: String,
        #[serde(default)]
        prompt: String,
        #[serde(default)]
        options: Vec<String>,
        #[serde(default)]
        persisted: bool,
    },
    QuestionRequired {
        #[serde(default)]
        request_id: String,
        #[serde(default)]
        question: String,
        #[serde(default)]
        options: Vec<QuestionOption>,
        #[serde(default)]
        persisted: bool,
    },
    InteractionAcknowledged {
        #[serde(default)]
        request_id: String,
        accepted: bool,
        #[serde(default)]
        message: String,
    },
    SubagentActivity {
        message: String,
    },
    TodoChanged {
        items: Vec<TodoChangedItem>,
    },
    TerminalError {
        message: String,
    },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TodoChangedItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Older event logs did not include task identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    pub title: String,
    pub status: String,
}

/// Changed lines of one file after a successful `patch`, bounded for display.
/// Lines carry no line endings; hunks are ordered by position.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ToolEditDiff {
    /// Workspace-relative path of the patched file.
    pub path: String,
    pub hunks: Vec<ToolEditHunk>,
    /// Lines beyond the display bound were omitted.
    #[serde(default)]
    pub truncated: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ToolEditHunk {
    /// 1-based line of the first changed line in the patched file.
    pub start_line: usize,
    pub removed: Vec<String>,
    pub added: Vec<String>,
}
