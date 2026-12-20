use std::collections::{HashSet, VecDeque};
use std::sync::Arc;

use slim_core::OperatingMode;

use crate::api::{
    BlockId, CatalogSource, ContentRequestId, InteractionRequestId, LoginProvider, ModelAlias,
    OpenCodeModelView, PromptAdmission, PromptGeneration, PromptId, PromptOrigin, ReasoningEffort,
    SensitiveText, SessionId, ToolBatchId, ToolCallId, TranscriptMessage, TranscriptRole,
    UiCommand, UiEvent,
};
use crate::block::{
    Block, BlockKind, BlockLifecycle, FoldState, InteractionRequestKind, InteractionRequestState,
    PendingContentPage, ToolState,
};
use crate::composer::Composer;
use crate::inspector::{InspectorScroll, InspectorState, SearchState};

/// Immediate offline fallback for the OpenCode Go picker. The live catalog
/// still replaces it after refresh, so the picker is never Codex-only while
/// the network request is pending or unavailable.
fn default_open_code_models() -> Vec<OpenCodeModelView> {
    slim_core::provider::open_code_models()
        .iter()
        .map(|model| OpenCodeModelView {
            id: model.id.to_owned(),
            name: model.name.to_owned(),
            context_window_tokens: model.context_window.unwrap_or_default(),
            max_output_tokens: model.max_output_tokens.unwrap_or_default() as u64,
            reasoning_levels: model
                .reasoning_levels
                .iter()
                .filter_map(|level| ReasoningEffort::parse(level))
                .collect(),
            accepts_images: model.accepts_images,
        })
        .collect()
}

/// Populates a vec of `OpenCodeModelView` from the static ClinePass model catalog.
fn default_clinepass_models() -> Vec<OpenCodeModelView> {
    slim_core::provider::clinepass_models()
        .iter()
        .map(|m| OpenCodeModelView {
            id: m.id.to_owned(),
            name: m.name.to_owned(),
            context_window_tokens: m.context_window,
            max_output_tokens: m.max_output_tokens as u64,
            reasoning_levels: slim_core::provider::gateway_reasoning_levels(
                slim_core::provider::ProviderKind::ClinePass,
                m.id,
            )
            .iter()
            .filter_map(|level| ReasoningEffort::parse(level))
            .collect(),
            accepts_images: m.accepts_images,
        })
        .collect()
}

fn default_command_code_models() -> Vec<OpenCodeModelView> {
    slim_core::provider::command_code_models()
        .iter()
        .map(|m| OpenCodeModelView {
            id: m.id.to_owned(),
            name: m.name.to_owned(),
            context_window_tokens: m.context_window,
            max_output_tokens: 0,
            reasoning_levels: slim_core::provider::gateway_reasoning_levels(
                slim_core::provider::ProviderKind::CommandCode,
                m.id,
            )
            .iter()
            .filter_map(|level| ReasoningEffort::parse(level))
            .collect(),
            accepts_images: false,
        })
        .collect()
}

fn default_open_design_models() -> Vec<OpenCodeModelView> {
    slim_core::provider::open_design_models()
        .iter()
        .map(|m| OpenCodeModelView {
            id: m.id.to_owned(),
            name: m.name.to_owned(),
            context_window_tokens: m.context_window,
            max_output_tokens: u64::from(m.max_output_tokens),
            reasoning_levels: slim_core::provider::gateway_reasoning_levels(
                slim_core::provider::ProviderKind::OpenDesign,
                m.id,
            )
            .iter()
            .filter_map(|level| ReasoningEffort::parse(level))
            .collect(),
            accepts_images: m.accepts_images,
        })
        .collect()
}

fn default_devin_models() -> Vec<OpenCodeModelView> {
    slim_core::provider::devin_models()
        .iter()
        .map(|m| OpenCodeModelView {
            id: m.id.to_owned(),
            name: m.name.to_owned(),
            context_window_tokens: m.context_window,
            max_output_tokens: u64::from(m.max_output_tokens),
            reasoning_levels: slim_core::provider::gateway_reasoning_levels(
                slim_core::provider::ProviderKind::Devin,
                m.id,
            )
            .iter()
            .filter_map(|level| ReasoningEffort::parse(level))
            .collect(),
            accepts_images: m.accepts_images,
        })
        .collect()
}

fn default_antigravity_models() -> Vec<OpenCodeModelView> {
    slim_core::provider::antigravity_models()
        .iter()
        .map(|m| OpenCodeModelView {
            id: m.id.to_owned(),
            name: m.display_name.to_owned(),
            context_window_tokens: m.context_window,
            max_output_tokens: u64::from(m.max_output_tokens),
            reasoning_levels: m
                .reasoning_levels
                .iter()
                .filter_map(|level| ReasoningEffort::parse(level))
                .collect(),
            accepts_images: true,
        })
        .collect()
}

fn default_qoder_models() -> Vec<OpenCodeModelView> {
    slim_core::provider::qoder_models()
        .iter()
        .map(|m| OpenCodeModelView {
            id: m.id.to_owned(),
            name: m.display_name.to_owned(),
            context_window_tokens: m.context_window,
            max_output_tokens: u64::from(m.max_output_tokens),
            reasoning_levels: m
                .reasoning_levels
                .iter()
                .filter_map(|level| ReasoningEffort::parse(level))
                .collect(),
            accepts_images: true,
        })
        .collect()
}

fn default_vertex_models() -> Vec<OpenCodeModelView> {
    slim_core::provider::vertex_models()
        .iter()
        .map(|m| OpenCodeModelView {
            id: m.id.to_owned(),
            name: m.name.to_owned(),
            context_window_tokens: m.context_window,
            max_output_tokens: u64::from(m.max_output_tokens),
            reasoning_levels: m
                .reasoning_levels
                .iter()
                .filter_map(|level| ReasoningEffort::parse(level))
                .collect(),
            accepts_images: m.accepts_images,
        })
        .collect()
}

/// Offline Codex seed for the picker: the account's `/codex/models` catalog
/// replaces it as soon as the TUI refreshes it.
fn default_codex_models() -> Vec<OpenCodeModelView> {
    slim_core::provider::codex_models()
        .iter()
        .map(|m| OpenCodeModelView {
            id: m.id.to_owned(),
            name: m.name.to_owned(),
            context_window_tokens: m.context_window,
            max_output_tokens: u64::from(m.max_output_tokens),
            reasoning_levels: m
                .reasoning_levels
                .iter()
                .filter_map(|level| ReasoningEffort::parse(level))
                .collect(),
            accepts_images: true,
        })
        .collect()
}

fn default_zen_models() -> Vec<OpenCodeModelView> {
    slim_core::provider::zen_models()
        .iter()
        .map(|m| OpenCodeModelView {
            id: m.id.to_owned(),
            name: m.name.to_owned(),
            context_window_tokens: m.context_window.unwrap_or_default(),
            max_output_tokens: m.max_output_tokens.unwrap_or_default() as u64,
            reasoning_levels: m
                .reasoning_levels
                .iter()
                .filter_map(|level| ReasoningEffort::parse(level))
                .collect(),
            accepts_images: m.accepts_images,
        })
        .collect()
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RevisionSet {
    /// Transcript blocks: a draft edit is `composer`, not this.
    pub content: u64,
    /// Composer draft text and cursor edits; memos over the transcript do
    /// not depend on it.
    pub composer: u64,
    pub fold: u64,
    pub theme: u64,
    pub viewport: u64,
    pub focus: u64,
    pub status: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScrollAnchor {
    pub block_id: BlockId,
    pub row_offset: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FollowMode {
    LiveEdge { prompt_id: Option<BlockId> },
    Pinned(ScrollAnchor),
    Top,
}

impl Default for FollowMode {
    fn default() -> Self {
        Self::LiveEdge { prompt_id: None }
    }
}

/// Stable scroll state (§13.3): pinned views address a block/physical row,
/// while live edge may page-fill from the most recently submitted prompt.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ScrollState {
    pub mode: FollowMode,
    pub unseen: u32,
    /// The current pin was set by the mouse wheel. The wheel only moves the
    /// viewport: a view it left resting on a block does not select that
    /// block, so no marker or `Enter` hint is drawn for it. Keyboard
    /// navigation, search and a click pin without this flag and select again.
    pub pointer: bool,
}

impl ScrollState {
    pub fn is_pinned(&self) -> bool {
        matches!(self.mode, FollowMode::Pinned(_) | FollowMode::Top)
    }

    pub fn is_live_edge(&self) -> bool {
        matches!(self.mode, FollowMode::LiveEdge { .. })
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FrameClock {
    pub frame: u64,
    pub elapsed_ms: u64,
}

/// Info toasts expire on the injected clock (§15.8). Errors that become blocks
/// are not stored here.
pub const INFO_TOAST_TTL_MS: u64 = 5_000;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum NotificationPriority {
    #[default]
    Info,
    Warning,
    Error,
}

impl NotificationPriority {
    fn rank(self) -> u8 {
        match self {
            Self::Info => 0,
            Self::Warning => 1,
            Self::Error => 2,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Notification {
    pub message: String,
    pub created_ms: u64,
    pub repeat_count: u32,
    pub priority: NotificationPriority,
}

impl Notification {
    pub fn as_str(&self) -> &str {
        &self.message
    }

    fn is_visible(&self, now_ms: u64) -> bool {
        now_ms.saturating_sub(self.created_ms) < INFO_TOAST_TTL_MS
    }
}

impl std::ops::Deref for Notification {
    type Target = str;

    fn deref(&self) -> &str {
        &self.message
    }
}

impl AsRef<str> for Notification {
    fn as_ref(&self) -> &str {
        &self.message
    }
}

impl From<&str> for Notification {
    fn from(message: &str) -> Self {
        Self {
            message: message.to_owned(),
            created_ms: 0,
            repeat_count: 1,
            priority: NotificationPriority::Info,
        }
    }
}

impl From<String> for Notification {
    fn from(message: String) -> Self {
        Self {
            message,
            created_ms: 0,
            repeat_count: 1,
            priority: NotificationPriority::Info,
        }
    }
}

impl PartialEq<str> for Notification {
    fn eq(&self, other: &str) -> bool {
        self.message == other
    }
}

impl PartialEq<&str> for Notification {
    fn eq(&self, other: &&str) -> bool {
        self.message == *other
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ActivityPhase {
    Thinking,
    Responding,
    AwaitingProvider,
    PreparingTool(String),
    QueuedTool(String),
    RunningTool(String),
    WaitingForInput,
    External(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActivityState {
    pub phase: ActivityPhase,
    pub started_ms: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConfirmedSetting {
    Model,
    Effort,
    Mode,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CancellationPhase {
    Requested,
    InProgress,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CancellationState {
    pub run_id: u64,
    pub phase: CancellationPhase,
    pub requested_ms: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RetryState {
    pub attempt: u32,
    pub limit: u32,
    pub wait_ms: u64,
    pub scheduled_ms: u64,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActivityTimelineEntry {
    pub timestamp_ms: u64,
    pub phase: ActivityPhase,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RunOutcomeKind {
    Completed,
    Interrupted,
    Failed,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExecutionSummary {
    pub run_id: u64,
    pub started_ms: u64,
    pub ended_ms: u64,
    pub duration_ms: u64,
    pub outcome: RunOutcomeKind,
    pub pending_count: usize,
}

const MAX_ACTIVITY_TIMELINE: usize = 64;
/// Prompts kept for Up/Down recall (DESIGN §15.3).
const MAX_PROMPT_HISTORY: usize = 100;
/// Ceiling on the `@` candidate list kept in memory (host already bounds it).
const MAX_WORKSPACE_FILES: usize = 50_000;
const MAX_EXECUTION_HISTORY: usize = 32;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ProviderTimingState {
    pub headers_ms: Option<u64>,
    pub first_byte_ms: Option<u64>,
    pub first_semantic_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct TerminalTail {
    run_id: u64,
    lifecycle: BlockLifecycle,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum LoginStage {
    #[default]
    Providers,
    ApiKey(SensitiveText),
    ManualCode(SensitiveText),
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LoginOverlay {
    pub selected: usize,
    pub stage: LoginStage,
    pub in_progress: bool,
    pub progress: Option<String>,
    pub auth_url: Option<SensitiveText>,
    pub user_code: Option<SensitiveText>,
}

impl LoginOverlay {
    pub fn provider(&self) -> LoginProvider {
        match self.selected {
            0 => LoginProvider::Anthropic,
            1 => LoginProvider::OpenAiCodex,
            2 => LoginProvider::OpenCodeGo,
            3 => LoginProvider::ClinePass,
            4 => LoginProvider::CommandCode,
            5 => LoginProvider::Xai,
            6 => LoginProvider::OpenCodeZen,
            7 => LoginProvider::OpenDesign,
            8 => LoginProvider::Devin,
            9 => LoginProvider::AntigravityCli,
            10 => LoginProvider::QoderCli,
            11 => LoginProvider::GoogleVertex,
            // The provider list navigates 0..=11, so this arm is only a clamp.
            _ => LoginProvider::GoogleVertex,
        }
    }
}

/// Grouped model overlay (G233/G234): each provider is a collapsible group;
/// Space toggles collapse; the filter narrows across all groups.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ModelOverlay {
    pub selected: usize,
    pub viewport_start: usize,
    /// Case-insensitive substring filter typed by the user (§15.7-style).
    pub filter: String,
    /// Collapsed state per group: 0 = OpenAI Codex, 1 = OpenCode Go,
    /// 2 = ClinePass, 3 = Command Code, 4 = OpenCode Zen, 5 = Open Design,
    /// 6 = Devin.
    pub collapsed: [bool; 10],
    /// Edits made in the picker are local until Enter confirms the model.
    pub pending_efforts: Vec<(EffortTarget, ReasoningEffort)>,
    pub pending_fast: bool,
    /// A catalog refresh removed the focused model. Require a deliberate
    /// navigation key before Enter can apply a different row.
    pub selection_lost: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JobsOverlay {
    pub selected: usize,
    pub detail: bool,
    pub output: String,
    pub page_start: u64,
    pub next_offset: u64,
    pub truncated: bool,
    pub requested: (Option<u64>, Option<u64>),
    pub scroll: InspectorScroll,
}
impl Default for JobsOverlay {
    fn default() -> Self {
        Self {
            selected: 0,
            detail: false,
            output: String::new(),
            page_start: 0,
            next_offset: 0,
            truncated: false,
            requested: (None, None),
            scroll: InspectorScroll::FromEnd(0),
        }
    }
}

/// Destructive `/mcp` action armed on a server; `y`/`Enter` confirms, any
/// other key cancels.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum McpConfirm {
    /// Remove the server from its config file.
    Remove(String),
    /// Delete the server's stored OAuth credentials.
    Logout(String),
}

impl McpConfirm {
    pub fn name(&self) -> &str {
        match self {
            Self::Remove(name) | Self::Logout(name) => name,
        }
    }
}

/// Sign-in panel of an HTTP MCP server: the authorization URL to open and the
/// field for a redirect URL pasted from a browser on another machine.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct McpSignIn {
    pub name: String,
    pub url: crate::api::SensitiveText,
    pub browser_opened: bool,
    /// Pasted redirect URL (carries the authorization code: never printed in
    /// `Debug`).
    pub input: crate::api::SensitiveText,
}

/// Longest pasted redirect URL the sign-in field takes.
pub const MCP_SIGNIN_INPUT_MAX_CHARS: usize = 4_096;

/// `/mcp` overlay: server list with inline confirmations, a notice row for
/// the host's latest message (toasts are hidden while it is open) and, on top
/// of the list, the sign-in panel.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct McpOverlay {
    pub selected: usize,
    pub viewport_start: usize,
    /// Armed destructive action.
    pub confirm: Option<McpConfirm>,
    /// Last host notification seen while the overlay was open.
    pub notice: Option<String>,
    pub signin: Option<McpSignIn>,
    /// The overlay exists only to carry the sign-in panel (`/mcp login` typed
    /// with the manager closed): it closes when the sign-in ends.
    pub signin_only: bool,
}

/// A single flattened row in the grouped overlay.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ModelRow {
    /// Collapsible group header, carrying the group index.
    Header(usize),
    /// An OpenAI Codex catalog model, carrying its index into
    /// `AppState::codex_models`.
    Codex(usize),
    /// An OpenCode Go catalog model, carrying its index into
    /// `AppState::open_code_models`.
    Catalog(usize),
    /// A ClinePass model, carrying its index into `AppState::cline_pass_models`.
    ClinePass(usize),
    /// A Command Code model, carrying its index into
    /// `AppState::command_code_models`.
    CommandCode(usize),
    /// An OpenCode Zen free-tier model, carrying its index into
    /// `AppState::zen_models`.
    Zen(usize),
    /// An Open Design model, carrying its index into
    /// `AppState::open_design_models`.
    OpenDesign(usize),
    /// A Devin model, carrying its index into `AppState::devin_models`.
    Devin(usize),
    /// An Antigravity CLI model, carrying its index into `AppState::antigravity_models`.
    Antigravity(usize),
    /// A Qoder CLI model, carrying its index into `AppState::qoder_models`.
    Qoder(usize),
    /// A Google Vertex AI model, carrying its index into `AppState::vertex_models`.
    Vertex(usize),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModelChoice {
    pub target: EffortTarget,
    pub name: String,
    pub id: String,
    pub levels: Vec<ReasoningEffort>,
    pub context_window_tokens: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub accepts_images: Option<bool>,
}

/// Borrowed view of the ten provider catalogs shown in the model overlay.
/// Built by `AppState::model_catalogs`; `groups()` is in group order.
#[derive(Clone, Copy, Debug)]
pub struct ModelCatalogs<'a> {
    pub codex: &'a [OpenCodeModelView],
    pub opencode: &'a [OpenCodeModelView],
    pub clinepass: &'a [OpenCodeModelView],
    pub command_code: &'a [OpenCodeModelView],
    pub zen: &'a [OpenCodeModelView],
    pub open_design: &'a [OpenCodeModelView],
    pub devin: &'a [OpenCodeModelView],
    pub antigravity: &'a [OpenCodeModelView],
    pub qoder: &'a [OpenCodeModelView],
    pub vertex: &'a [OpenCodeModelView],
}

impl<'a> ModelCatalogs<'a> {
    /// The provider catalogs in overlay group order (groups 0..=9).
    pub fn groups(&self) -> [&'a [OpenCodeModelView]; 10] {
        [
            self.codex,
            self.opencode,
            self.clinepass,
            self.command_code,
            self.zen,
            self.open_design,
            self.devin,
            self.antigravity,
            self.qoder,
            self.vertex,
        ]
    }

    /// Rows a group lists when unfiltered.
    pub fn group_size(&self, group: usize) -> usize {
        self.groups().get(group).map_or(0, |models| models.len())
    }
}

impl ModelRow {
    pub fn choice(&self, catalogs: &ModelCatalogs<'_>) -> Option<ModelChoice> {
        let ModelCatalogs {
            codex,
            opencode,
            clinepass,
            command_code,
            zen,
            open_design,
            devin,
            antigravity,
            qoder,
            vertex,
        } = *catalogs;
        let catalog_choice = |model: &OpenCodeModelView, target| ModelChoice {
            target,
            name: model.name.clone(),
            id: model.id.clone(),
            levels: model.reasoning_levels.clone(),
            context_window_tokens: (model.context_window_tokens > 0)
                .then_some(model.context_window_tokens),
            max_output_tokens: (model.max_output_tokens > 0).then_some(model.max_output_tokens),
            accepts_images: Some(model.accepts_images),
        };
        match self {
            Self::Header(_) => None,
            Self::Codex(index) => codex
                .get(*index)
                .map(|model| catalog_choice(model, EffortTarget::Codex(model.id.clone()))),
            Self::Catalog(index) => opencode
                .get(*index)
                .map(|model| catalog_choice(model, EffortTarget::OpenCodeGo(model.id.clone()))),
            Self::ClinePass(index) => clinepass
                .get(*index)
                .map(|model| catalog_choice(model, EffortTarget::ClinePass(model.id.clone()))),
            Self::CommandCode(index) => command_code
                .get(*index)
                .map(|model| catalog_choice(model, EffortTarget::CommandCode(model.id.clone()))),
            Self::Zen(index) => zen
                .get(*index)
                .map(|model| catalog_choice(model, EffortTarget::Zen(model.id.clone()))),
            Self::OpenDesign(index) => open_design
                .get(*index)
                .map(|model| catalog_choice(model, EffortTarget::OpenDesign(model.id.clone()))),
            Self::Devin(index) => devin
                .get(*index)
                .map(|model| catalog_choice(model, EffortTarget::Devin(model.id.clone()))),
            Self::Antigravity(index) => antigravity
                .get(*index)
                .map(|model| catalog_choice(model, EffortTarget::Antigravity(model.id.clone()))),
            Self::Qoder(index) => qoder
                .get(*index)
                .map(|model| catalog_choice(model, EffortTarget::Qoder(model.id.clone()))),
            Self::Vertex(index) => vertex
                .get(*index)
                .map(|model| catalog_choice(model, EffortTarget::Vertex(model.id.clone()))),
        }
    }
}

impl ModelOverlay {
    /// Builds the flattened row list respecting the filter and collapsed state.
    ///
    /// Groups left empty by the filter are dropped entirely; an empty result is
    /// the signal the overlay renders as "no model".
    pub fn rows(&self, catalogs: &ModelCatalogs<'_>) -> Vec<ModelRow> {
        let ModelCatalogs {
            codex: codex_models,
            opencode: opencode_models,
            clinepass: clinepass_models,
            command_code: command_code_models,
            zen: zen_models,
            open_design: open_design_models,
            devin: devin_models,
            antigravity: antigravity_models,
            qoder: qoder_models,
            vertex: vertex_models,
        } = *catalogs;
        let query = self.filter.to_lowercase();
        let mut out = Vec::new();
        let keep = |id: &str, name: &str| {
            query.is_empty()
                || id.to_lowercase().contains(&query)
                || name.to_lowercase().contains(&query)
        };
        let push_group = |out: &mut Vec<ModelRow>, group: usize, rows: Vec<ModelRow>| {
            if rows.is_empty() {
                return;
            }
            if query.is_empty() {
                out.push(ModelRow::Header(group));
            }
            if !(self.collapsed[group] && query.is_empty()) {
                out.extend(rows);
            }
        };

        // Group 0: OpenAI Codex models of the signed-in account
        push_group(
            &mut out,
            0,
            codex_models
                .iter()
                .enumerate()
                .filter(|(_, model)| keep(&model.id, &model.name))
                .map(|(index, _)| ModelRow::Codex(index))
                .collect(),
        );

        // Group 1: OpenCode Go catalog
        push_group(
            &mut out,
            1,
            opencode_models
                .iter()
                .enumerate()
                .filter(|(_, model)| keep(&model.id, &model.name))
                .map(|(index, _)| ModelRow::Catalog(index))
                .collect(),
        );

        // Group 2: ClinePass catalog
        push_group(
            &mut out,
            2,
            clinepass_models
                .iter()
                .enumerate()
                .filter(|(_, model)| keep(&model.id, &model.name))
                .map(|(index, _)| ModelRow::ClinePass(index))
                .collect(),
        );

        // Group 3: Command Code catalog
        push_group(
            &mut out,
            3,
            command_code_models
                .iter()
                .enumerate()
                .filter(|(_, model)| keep(&model.id, &model.name))
                .map(|(index, _)| ModelRow::CommandCode(index))
                .collect(),
        );

        // Group 4: OpenCode Zen free-tier catalog
        push_group(
            &mut out,
            4,
            zen_models
                .iter()
                .enumerate()
                .filter(|(_, model)| keep(&model.id, &model.name))
                .map(|(index, _)| ModelRow::Zen(index))
                .collect(),
        );

        // Group 5: Open Design catalog
        push_group(
            &mut out,
            5,
            open_design_models
                .iter()
                .enumerate()
                .filter(|(_, model)| keep(&model.id, &model.name))
                .map(|(index, _)| ModelRow::OpenDesign(index))
                .collect(),
        );

        // Group 6: Devin catalog
        push_group(
            &mut out,
            6,
            devin_models
                .iter()
                .enumerate()
                .filter(|(_, model)| keep(&model.id, &model.name))
                .map(|(index, _)| ModelRow::Devin(index))
                .collect(),
        );

        // Group 7: Antigravity CLI catalog
        push_group(
            &mut out,
            7,
            antigravity_models
                .iter()
                .enumerate()
                .filter(|(_, model)| keep(&model.id, &model.name))
                .map(|(index, _)| ModelRow::Antigravity(index))
                .collect(),
        );

        // Group 8: Qoder CLI catalog
        push_group(
            &mut out,
            8,
            qoder_models
                .iter()
                .enumerate()
                .filter(|(_, model)| keep(&model.id, &model.name))
                .map(|(index, _)| ModelRow::Qoder(index))
                .collect(),
        );

        // Group 9: Google Vertex AI catalog
        push_group(
            &mut out,
            9,
            vertex_models
                .iter()
                .enumerate()
                .filter(|(_, model)| keep(&model.id, &model.name))
                .map(|(index, _)| ModelRow::Vertex(index))
                .collect(),
        );

        out
    }

    /// Toggles the collapsed state of a provider group.
    pub fn toggle_collapsed(&mut self, group: usize) {
        if group < self.collapsed.len() {
            self.collapsed[group] = !self.collapsed[group];
        }
    }

    pub fn pending_effort(
        &self,
        choice: &ModelChoice,
        current: ReasoningEffort,
    ) -> ReasoningEffort {
        if let Some((_, effort)) = self
            .pending_efforts
            .iter()
            .find(|(target, _)| target == &choice.target)
        {
            return *effort;
        }
        if choice.levels.contains(&current) {
            current
        } else {
            choice.levels.first().copied().unwrap_or(current)
        }
    }

    pub fn set_pending_effort(&mut self, target: EffortTarget, effort: ReasoningEffort) {
        if let Some((_, current)) = self
            .pending_efforts
            .iter_mut()
            .find(|(existing, _)| existing == &target)
        {
            *current = effort;
        } else {
            self.pending_efforts.push((target, effort));
        }
    }

    /// Returns a fresh overlay with the selection positioned at the currently
    /// active model, or the first non-header row as fallback.
    pub fn for_current(
        current_model: &str,
        active_provider: Option<LoginProvider>,
        catalogs: &ModelCatalogs<'_>,
    ) -> Self {
        let ModelCatalogs {
            codex: codex_models,
            opencode: opencode_models,
            clinepass: clinepass_models,
            command_code: command_code_models,
            zen: zen_models,
            open_design: open_design_models,
            devin: devin_models,
            antigravity: antigravity_models,
            qoder: qoder_models,
            vertex: vertex_models,
        } = *catalogs;
        let provider_group = active_provider.and_then(|provider| match provider {
            LoginProvider::OpenAiCodex
                if codex_models.iter().any(|model| model.id == current_model) =>
            {
                Some(0)
            }
            LoginProvider::OpenCodeGo
                if opencode_models
                    .iter()
                    .any(|model| model.id == current_model) =>
            {
                Some(1)
            }
            LoginProvider::ClinePass
                if clinepass_models
                    .iter()
                    .any(|model| model.id == current_model) =>
            {
                Some(2)
            }
            LoginProvider::CommandCode
                if command_code_models
                    .iter()
                    .any(|model| model.id == current_model) =>
            {
                Some(3)
            }
            LoginProvider::OpenCodeZen
                if zen_models.iter().any(|model| model.id == current_model) =>
            {
                Some(4)
            }
            LoginProvider::OpenDesign
                if open_design_models
                    .iter()
                    .any(|model| model.id == current_model) =>
            {
                Some(5)
            }
            LoginProvider::Devin if devin_models.iter().any(|model| model.id == current_model) => {
                Some(6)
            }
            LoginProvider::AntigravityCli
                if antigravity_models
                    .iter()
                    .any(|model| model.id == current_model) =>
            {
                Some(7)
            }
            LoginProvider::QoderCli if qoder_models.iter().any(|model| model.id == current_model) => {
                Some(8)
            }
            LoginProvider::GoogleVertex
                if vertex_models.iter().any(|model| model.id == current_model) =>
            {
                Some(9)
            }
            _ => None,
        });
        let active_group = if let Some(group) = provider_group {
            group
        } else if codex_models.iter().any(|model| model.id == current_model) {
            0
        } else if opencode_models
            .iter()
            .any(|model| model.id == current_model)
        {
            1
        } else if clinepass_models
            .iter()
            .any(|model| model.id == current_model)
        {
            2
        } else if command_code_models
            .iter()
            .any(|model| model.id == current_model)
        {
            3
        } else if zen_models.iter().any(|model| model.id == current_model) {
            4
        } else if open_design_models
            .iter()
            .any(|model| model.id == current_model)
        {
            5
        } else if devin_models.iter().any(|model| model.id == current_model) {
            6
        } else if antigravity_models
            .iter()
            .any(|model| model.id == current_model)
        {
            7
        } else if qoder_models.iter().any(|model| model.id == current_model) {
            8
        } else if vertex_models.iter().any(|model| model.id == current_model) {
            9
        } else {
            active_provider.map_or(0, |provider| match provider {
                LoginProvider::OpenAiCodex | LoginProvider::Anthropic => 0,
                LoginProvider::OpenCodeGo => 1,
                LoginProvider::ClinePass => 2,
                LoginProvider::CommandCode => 3,
                LoginProvider::OpenCodeZen => 4,
                LoginProvider::OpenDesign => 5,
                // xAI tem grupo próprio adiado no /models; cai no grupo 0.
                LoginProvider::Xai => 0,
                LoginProvider::Devin => 6,
                LoginProvider::AntigravityCli => 7,
                LoginProvider::QoderCli => 8,
                LoginProvider::GoogleVertex => 9,
            })
        };
        let mut overlay = Self {
            collapsed: [true; 10],
            ..Self::default()
        };
        overlay.collapsed[active_group] = false;
        let rows = overlay.rows(catalogs);
        overlay.selected = rows
            .iter()
            .position(|row| {
                row.choice(catalogs).is_some_and(|choice| {
                    choice.id == current_model
                        && active_provider
                            .is_none_or(|provider| choice.target.provider() == provider)
                })
            })
            .unwrap_or_else(|| {
                rows.iter()
                    .position(|r| !matches!(r, ModelRow::Header(_)))
                    .unwrap_or(0)
            });
        overlay
    }
}

/// Slash autocomplete state (W7): `query` is the text after `/` in the token
/// under edit; `selected` indexes into the filtered command list.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SlashSuggestions {
    pub query: String,
    pub selected: usize,
}

/// `@file` completion state: `start..end` is the char span of the token under
/// edit, `matches` indexes `AppState::workspace_files` best-first.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MentionSuggestions {
    pub query: String,
    pub selected: usize,
    pub start: usize,
    pub end: usize,
    pub matches: Vec<usize>,
}

/// Destination of a confirmed effort choice. Codex aliases also carry the
/// Normal/Fast speed toggle; provider-catalog models send model + effort only,
/// because speed is a Codex service tier.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EffortTarget {
    /// Codex catalog model id (`UiCommand::SetModel` with `OpenAiCodex`).
    Codex(String),
    /// OpenCode Go catalog model (`UiCommand::SetModel` with `OpenCodeGo`).
    OpenCodeGo(String),
    /// OpenCode Zen catalog model (`UiCommand::SetModel` with `OpenCodeZen`).
    Zen(String),
    ClinePass(String),
    CommandCode(String),
    Xai(String),
    OpenDesign(String),
    Devin(String),
    Antigravity(String),
    Qoder(String),
    Vertex(String),
    Anthropic(String),
}

impl EffortTarget {
    pub fn provider(&self) -> LoginProvider {
        match self {
            Self::Codex(_) => LoginProvider::OpenAiCodex,
            Self::OpenCodeGo(_) => LoginProvider::OpenCodeGo,
            Self::Zen(_) => LoginProvider::OpenCodeZen,
            Self::ClinePass(_) => LoginProvider::ClinePass,
            Self::CommandCode(_) => LoginProvider::CommandCode,
            Self::Xai(_) => LoginProvider::Xai,
            Self::OpenDesign(_) => LoginProvider::OpenDesign,
            Self::Devin(_) => LoginProvider::Devin,
            Self::Antigravity(_) => LoginProvider::AntigravityCli,
            Self::Qoder(_) => LoginProvider::QoderCli,
            Self::Vertex(_) => LoginProvider::GoogleVertex,
            Self::Anthropic(_) => LoginProvider::Anthropic,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EffortOverlay {
    pub target: EffortTarget,
    /// Levels offered for this target, snapshotted when the step opens so a
    /// catalog refresh underneath cannot desync the list from `selected`.
    pub levels: Vec<ReasoningEffort>,
    pub selected: usize,
    pub fast: bool,
}

impl EffortOverlay {
    /// Step for a Codex catalog model: Tab toggles Normal/Fast (G239: the
    /// parent model overlay stays alive so Esc returns to it).
    pub fn for_codex(
        model: String,
        levels: Vec<ReasoningEffort>,
        preferred: ReasoningEffort,
        fast: bool,
    ) -> Self {
        Self::with_levels(EffortTarget::Codex(model), levels, preferred, fast)
    }

    /// Step for a provider catalog model whose declared levels are not empty;
    /// models without a reasoning knob keep the direct selection path.
    pub fn for_catalog(
        target: EffortTarget,
        levels: Vec<ReasoningEffort>,
        preferred: ReasoningEffort,
    ) -> Self {
        Self::with_levels(target, levels, preferred, false)
    }

    fn with_levels(
        target: EffortTarget,
        levels: Vec<ReasoningEffort>,
        preferred: ReasoningEffort,
        fast: bool,
    ) -> Self {
        let selected = levels
            .iter()
            .position(|level| *level == preferred)
            .unwrap_or(0);
        Self {
            target,
            levels,
            selected,
            fast,
        }
    }

    pub fn levels(&self) -> &[ReasoningEffort] {
        &self.levels
    }

    pub fn effort(&self) -> ReasoningEffort {
        self.levels
            .get(self.selected)
            .copied()
            .unwrap_or(ReasoningEffort::High)
    }

    /// Codex-only Normal/Fast toggle: other providers' catalog models have no
    /// service tier, so the step must not offer Tab for them.
    pub fn speed_toggle(&self) -> bool {
        matches!(self.target, EffortTarget::Codex(_))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AppState {
    pub session_id: Option<SessionId>,
    pub cwd: String,
    pub mode: OperatingMode,
    pub model: String,
    pub effort: ReasoningEffort,
    /// Last effective model/effort/mode change and its semantic clock time.
    /// Focus movement in an overlay never updates this value.
    pub confirmed_setting: Option<(ConfirmedSetting, u64)>,
    /// One short visual acknowledgement after moving through a picker.
    pub menu_focus_at_ms: Option<u64>,
    pub codex_fast: bool,
    pub auth_provider: Option<LoginProvider>,
    pub authenticated: bool,
    pub login_overlay: Option<LoginOverlay>,
    pub model_overlay: Option<ModelOverlay>,
    pub codex_models: Vec<OpenCodeModelView>,
    pub open_code_models: Vec<OpenCodeModelView>,
    pub cline_pass_models: Vec<OpenCodeModelView>,
    pub command_code_models: Vec<OpenCodeModelView>,
    pub zen_models: Vec<OpenCodeModelView>,
    pub open_design_models: Vec<OpenCodeModelView>,
    pub devin_models: Vec<OpenCodeModelView>,
    pub antigravity_models: Vec<OpenCodeModelView>,
    pub qoder_models: Vec<OpenCodeModelView>,
    pub vertex_models: Vec<OpenCodeModelView>,
    pub codex_catalog_source: Option<CatalogSource>,
    pub open_code_catalog_source: Option<CatalogSource>,
    pub cline_pass_catalog_source: Option<CatalogSource>,
    pub command_code_catalog_source: Option<CatalogSource>,
    pub zen_catalog_source: Option<CatalogSource>,
    pub open_design_catalog_source: Option<CatalogSource>,
    pub devin_catalog_source: Option<CatalogSource>,
    pub antigravity_catalog_source: Option<CatalogSource>,
    pub qoder_catalog_source: Option<CatalogSource>,
    pub vertex_catalog_source: Option<CatalogSource>,
    /// Bumped whenever a model catalog Vec is replaced; render memos key on it
    /// because catalog swaps can otherwise reuse a stale row list.
    pub catalog_revision: u64,
    skill_names: Vec<String>,
    /// Bumped whenever `skill_names` is replaced so render memos can key on
    /// the skill list without re-scanning it.
    skills_revision: u64,
    pub mcp_overlay: Option<McpOverlay>,
    pub jobs_overlay: Option<JobsOverlay>,
    pub jobs: Vec<slim_core::runtime::ShellJobInfo>,
    pub job_exit_confirm: Option<UiCommand>,
    pub mcp_servers: Vec<crate::api::McpServerView>,
    /// Bumped on every `McpServersChanged` so render memos key on it.
    pub mcp_revision: u64,
    pub effort_overlay: Option<EffortOverlay>,
    /// Command palette query while open (None = closed).
    pub palette_query: Option<String>,
    pub palette_selected: usize,
    pub palette_viewport_start: usize,
    /// Slash autocomplete while the token under edit matches a command
    /// (None = closed). Triggered by `/` anywhere in the draft.
    pub slash_suggestions: Option<SlashSuggestions>,
    /// `@` file completion (None = closed). Triggered by a token starting with `@`.
    pub mention_suggestions: Option<MentionSuggestions>,
    /// Workspace files offered to `@` completion (host order, no whitespace in paths).
    pub workspace_files: Vec<String>,
    pub workspace_files_loaded: bool,
    pub workspace_files_truncated: bool,
    /// The list may miss files created since it was fetched; refetched on next open.
    workspace_files_stale: bool,
    workspace_files_request: Option<u64>,
    next_workspace_files_request: u64,
    /// Set when the popup needs a fetch; `reduce` turns it into a command.
    wants_workspace_files: bool,
    /// Request id of the `!command` the host is running for the user (None = idle).
    pub user_shell: Option<u64>,
    next_user_shell_id: u64,
    /// `/resume` or `/rewind` list while open (None = closed).
    pub session_picker: Option<crate::session_picker::SessionPicker>,
    next_session_request_id: u64,
    /// Name given with `/rename`; shown in the session rail.
    pub session_title: Option<String>,
    pub inspector: InspectorState,
    pub search: Option<SearchState>,
    blocks: Vec<Block>,
    /// Index of the most recent `BlockKind::User` block (or 0 when none exists).
    active_turn_start: usize,
    /// Lowest block index modified since the last `clear_dirty_from_block`.
    dirty_from_block: usize,
    /// `revisions.content` when `clear_dirty_from_block` last ran.
    dirty_base_content_rev: u64,
    /// Index of the prompt block currently drawing the pending agent header.
    awaiting_agent: Option<usize>,
    /// Prompts sent in this conversation, oldest first (DESIGN §15.3: 100).
    prompt_history: VecDeque<String>,
    /// Position while recalling with Up/Down, counted from the newest (0).
    history_cursor: Option<usize>,
    /// The draft the user was typing when recall started.
    history_stash: String,
    /// Composer revision right after a recall: an edit changes it and ends recall.
    history_revision: u64,
    block_ids: HashSet<Arc<str>>,
    pub notifications: Vec<Notification>,
    /// Bounded compact history; transient expiry only affects `notifications`.
    pub notification_history: Vec<Notification>,
    pub composer: Composer,
    pub attachment_labels: Vec<String>,
    pub todo_items: Vec<crate::api::TodoItemView>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub input_tokens_overflowed: bool,
    pub output_tokens_overflowed: bool,
    pub context_tokens: u64,
    pub context_window_tokens: u64,
    pub context_exact: bool,
    /// Tokens before and after the compaction whose completion block is next.
    compaction_tokens: Option<(u64, u64)>,
    context_run_id: Option<u64>,
    context_request_id: Option<u64>,
    pub stream_output_chars: u64,
    request_context_base_tokens: u64,
    request_usage: Option<(u64, u64)>,
    request_usage_finalized: bool,
    request_usage_overflowed: bool,
    request_estimate_open: bool,
    pub working: bool,
    /// Whether the terminal window has focus (crossterm focus events; true
    /// until the terminal says otherwise). Motion pauses without it.
    pub terminal_focused: bool,
    prompt_preparation: Option<PromptPreparationState>,
    cancelling_preparation: Option<PromptPreparationState>,
    active_prompt_admission: Option<PromptAdmission>,
    prompt_generation: u64,
    next_prompt_id: u64,
    cancel_run_after_prompt_start: Option<u64>,
    active_run_id: Option<u64>,
    latest_run_assistant: Option<BlockId>,
    terminal_tail: Option<TerminalTail>,
    thinking_open: bool,
    snapshot_resync_needed: bool,
    pub(crate) run_started_ms: Option<u64>,
    pub todo_dock_open: bool,
    /// `None` keeps the historical auto-open behavior until the user makes a
    /// deliberate Ctrl+T choice; thereafter content updates preserve it.
    pub todo_dock_user_preference: Option<bool>,
    pub todo_focused: bool,
    pub todo_selected: usize,
    pub todo_title_offset: usize,
    /// Reception time of the last actual change, not a heartbeat.
    pub todo_updated_ms: Option<u64>,
    /// Scroll position for the currently pending approval/question block.
    /// This is separate from the inspector scroll so a decision stays tied to
    /// its own viewport while the transcript continues to move.
    pub approval_scroll: InspectorScroll,
    /// Runtime updates this before dispatching a decision key.  A tiny
    /// approval viewport keeps the decision disabled until its content can be
    /// read; the reducer never mutates terminal rendering state itself.
    pub approval_content_accessible: bool,
    /// FIFO of prompts submitted (or steered) while a run is active (§7.4);
    /// drained one-per-turn at run boundaries.
    pub(crate) queued_prompts: VecDeque<String>,
    /// Explicit cancellation pauses automatic queue draining until resumed.
    pub queue_paused: bool,
    /// Calls admitted by the scheduler but not yet announced as executor
    /// blocks. The pair of opaque identities avoids collapsing parallel calls
    /// that share a tool name.
    admitted_tool_calls: Vec<(crate::api::ToolBatchId, crate::api::ToolCallId, String)>,
    pub scroll: ScrollState,
    pub clock: FrameClock,
    pub activity: Option<ActivityState>,
    pub activity_timeline: VecDeque<ActivityTimelineEntry>,
    pub provider_timings: ProviderTimingState,
    /// Timestamp of the last non-empty semantic payload received from the
    /// provider (text or reasoning). Redraws and clock ticks never update it.
    pub last_provider_content_ms: Option<u64>,
    /// Timestamp of the last tool lifecycle/progress event observed for the
    /// active run. It is independent from provider content timing.
    pub last_tool_progress_ms: Option<u64>,
    pub retry: Option<RetryState>,
    pub cancellation: Option<CancellationState>,
    pub last_execution: Option<ExecutionSummary>,
    pub execution_history: VecDeque<ExecutionSummary>,
    pub reasoning_classification: Option<slim_core::ReasoningClassification>,
    pub max_mutating_tool_calls: usize,
    pub max_read_tool_calls: usize,
    pub max_turns: usize,
    pub tools_used_read: usize,
    pub tools_used_mutating: usize,
    pub turns_used: usize,
    tool_budget_warned: bool,
    turn_budget_warned: bool,
    pub next_block_id: u64,
    next_content_request_id: u64,
    pub shutdown: bool,
    pub revisions: RevisionSet,
    /// Content revision at which `pending_interaction` last found nothing.
    no_interaction_at: std::cell::Cell<Option<u64>>,
    /// Completed request throughput in tenths of tok/s, timed by the runtime.
    pub last_tok_per_sec: Option<u64>,
    pub last_tok_per_sec_estimated: bool,
    pub selection: Option<crate::selection::ScreenSelection>,
    pub selection_area: Option<ratatui::layout::Rect>,
    pub selection_text: String,
}

/// Admission currently preparing credentials. The reducer installs this
/// before emitting the worker command so another Enter cannot send the same
/// prompt again before the worker round-trip.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PromptPreparationState {
    pub admission: PromptAdmission,
    pub prompt: String,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            session_id: None,
            cwd: String::new(),
            mode: OperatingMode::Auto,
            model: ModelAlias::Sol.id().into(),
            effort: ReasoningEffort::High,
            confirmed_setting: None,
            menu_focus_at_ms: None,
            codex_fast: false,
            auth_provider: None,
            authenticated: false,
            login_overlay: None,
            model_overlay: None,
            codex_models: default_codex_models(),
            open_code_models: default_open_code_models(),
            cline_pass_models: default_clinepass_models(),
            command_code_models: default_command_code_models(),
            zen_models: default_zen_models(),
            open_design_models: default_open_design_models(),
            devin_models: default_devin_models(),
            antigravity_models: default_antigravity_models(),
            qoder_models: default_qoder_models(),
            vertex_models: default_vertex_models(),
            codex_catalog_source: None,
            open_code_catalog_source: None,
            cline_pass_catalog_source: None,
            command_code_catalog_source: None,
            zen_catalog_source: None,
            open_design_catalog_source: None,
            devin_catalog_source: None,
            antigravity_catalog_source: None,
            qoder_catalog_source: None,
            vertex_catalog_source: None,
            catalog_revision: 0,
            skill_names: Vec::new(),
            skills_revision: 0,
            mcp_overlay: None,
            jobs_overlay: None,
            jobs: Vec::new(),
            job_exit_confirm: None,
            mcp_servers: Vec::new(),
            mcp_revision: 0,
            effort_overlay: None,
            palette_query: None,
            palette_selected: 0,
            palette_viewport_start: 0,
            slash_suggestions: None,
            mention_suggestions: None,
            workspace_files: Vec::new(),
            workspace_files_loaded: false,
            workspace_files_truncated: false,
            workspace_files_stale: false,
            workspace_files_request: None,
            next_workspace_files_request: 1,
            wants_workspace_files: false,
            user_shell: None,
            next_user_shell_id: 1,
            session_picker: None,
            next_session_request_id: 1,
            session_title: None,
            inspector: InspectorState::default(),
            search: None,
            blocks: Vec::new(),
            active_turn_start: 0,
            dirty_from_block: 0,
            dirty_base_content_rev: 0,
            awaiting_agent: None,
            prompt_history: VecDeque::new(),
            history_cursor: None,
            history_stash: String::new(),
            history_revision: 0,
            block_ids: HashSet::new(),
            notifications: Vec::new(),
            notification_history: Vec::new(),
            composer: Composer::default(),
            attachment_labels: Vec::new(),
            todo_items: Vec::new(),
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            input_tokens_overflowed: false,
            output_tokens_overflowed: false,
            context_tokens: 0,
            context_window_tokens: 0,
            context_exact: false,
            compaction_tokens: None,
            context_run_id: None,
            context_request_id: None,
            stream_output_chars: 0,
            request_context_base_tokens: 0,
            request_usage: None,
            request_usage_finalized: false,
            request_usage_overflowed: false,
            request_estimate_open: false,
            working: false,
            terminal_focused: true,
            prompt_preparation: None,
            cancelling_preparation: None,
            active_prompt_admission: None,
            prompt_generation: 1,
            next_prompt_id: 1,
            cancel_run_after_prompt_start: None,
            queued_prompts: VecDeque::new(),
            queue_paused: false,
            admitted_tool_calls: Vec::new(),
            active_run_id: None,
            latest_run_assistant: None,
            terminal_tail: None,
            thinking_open: false,
            snapshot_resync_needed: false,
            run_started_ms: None,
            todo_dock_open: false,
            todo_dock_user_preference: None,
            todo_focused: false,
            todo_selected: 0,
            todo_title_offset: 0,
            todo_updated_ms: None,
            approval_scroll: InspectorScroll::default(),
            approval_content_accessible: true,
            scroll: ScrollState::default(),
            clock: FrameClock::default(),
            activity: None,
            activity_timeline: VecDeque::new(),
            provider_timings: ProviderTimingState::default(),
            last_provider_content_ms: None,
            last_tool_progress_ms: None,
            retry: None,
            cancellation: None,
            last_execution: None,
            execution_history: VecDeque::new(),
            reasoning_classification: None,
            max_mutating_tool_calls: UiEvent::DEFAULT_MAX_MUTATING_TOOL_CALLS,
            max_read_tool_calls: UiEvent::DEFAULT_MAX_READ_TOOL_CALLS,
            max_turns: UiEvent::DEFAULT_MAX_TURNS,
            tools_used_read: 0,
            tools_used_mutating: 0,
            turns_used: 0,
            tool_budget_warned: false,
            turn_budget_warned: false,
            next_block_id: 0,
            next_content_request_id: 1,
            shutdown: false,
            revisions: RevisionSet::default(),
            no_interaction_at: std::cell::Cell::new(None),
            last_tok_per_sec: None,
            last_tok_per_sec_estimated: false,
            selection: None,
            selection_area: None,
            selection_text: String::new(),
        }
    }
}

impl AppState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn prompt_preparation(&self) -> Option<&PromptPreparationState> {
        self.prompt_preparation.as_ref()
    }

    pub(crate) fn current_prompt_preparation(&self) -> Option<&PromptPreparationState> {
        self.prompt_preparation
            .as_ref()
            .or(self.cancelling_preparation.as_ref())
    }

    pub fn prompt_is_busy(&self) -> bool {
        self.prompt_preparation.is_some() || self.cancelling_preparation.is_some()
    }

    pub(crate) fn begin_prompt_preparation(
        &mut self,
        prompt: String,
        origin: PromptOrigin,
    ) -> Option<PromptAdmission> {
        if self.prompt_is_busy() || self.working {
            return None;
        }
        let next_prompt_id = self.next_prompt_id.checked_add(1)?;
        let next_generation = self.prompt_generation.checked_add(1)?;
        let admission = PromptAdmission {
            id: PromptId(self.next_prompt_id),
            generation: PromptGeneration(self.prompt_generation),
            origin,
        };
        self.next_prompt_id = next_prompt_id;
        self.prompt_generation = next_generation;
        self.prompt_preparation = Some(PromptPreparationState { admission, prompt });
        self.revisions.status += 1;
        Some(admission)
    }

    pub(crate) fn cancel_prompt_preparation(&mut self) -> Option<PromptAdmission> {
        let preparation = self.prompt_preparation.take()?;
        let admission = preparation.admission;
        self.cancelling_preparation = Some(preparation);
        self.revisions.status += 1;
        Some(admission)
    }

    fn finish_prompt_preparation(
        &mut self,
        admission: PromptAdmission,
        failure: Option<String>,
    ) -> bool {
        let preparation = if self
            .prompt_preparation
            .as_ref()
            .is_some_and(|preparation| preparation.admission == admission)
        {
            self.prompt_preparation.take()
        } else if self
            .cancelling_preparation
            .as_ref()
            .is_some_and(|preparation| preparation.admission == admission)
        {
            self.cancelling_preparation.take()
        } else {
            return false;
        };
        let Some(preparation) = preparation else {
            return false;
        };
        if preparation.admission.origin == PromptOrigin::Direct && self.composer.is_empty() {
            self.composer.insert_text(preparation.prompt);
            self.revisions.content += 1;
        } else {
            self.enqueue_queued_prompt_front(preparation.prompt);
            self.queue_paused = true;
        }
        if let Some(message) = failure {
            self.push_notification_with_priority(message, NotificationPriority::Error);
        }
        self.activity = None;
        self.activity_timeline.clear();
        self.revisions.status += 1;
        true
    }

    fn accept_prompt_run_terminal(&mut self, admission: PromptAdmission, run_id: u64) -> bool {
        if self
            .active_run_id
            .is_some_and(|active_run_id| active_run_id != run_id)
            || self
                .terminal_tail
                .is_some_and(|terminal| terminal.run_id >= run_id)
        {
            return false;
        }
        if self.active_prompt_admission == Some(admission) {
            self.active_prompt_admission = None;
            return true;
        }
        let cancelled = self
            .cancelling_preparation
            .as_ref()
            .is_some_and(|preparation| preparation.admission == admission);
        let preparing = self
            .prompt_preparation
            .as_ref()
            .is_some_and(|preparation| preparation.admission == admission);
        if !cancelled && !preparing {
            return false;
        }
        self.prompt_preparation = None;
        self.cancelling_preparation = None;
        if cancelled {
            self.queue_paused = true;
        }
        true
    }

    pub(crate) fn take_cancelled_prompt_run_start(&mut self) -> Option<u64> {
        self.cancel_run_after_prompt_start.take()
    }

    pub(crate) fn skill_names(&self) -> &[String] {
        &self.skill_names
    }

    /// Monotonic counter bumped on every `skill_names` replacement; slash
    /// suggestion memos key on it instead of scanning the list per frame.
    pub(crate) fn skills_revision(&self) -> u64 {
        self.skills_revision
    }

    /// Workspace plus its already-discovered skill names (discovery runs off
    /// the UI thread, at the event producer).
    fn set_workspace(&mut self, cwd: String, skill_names: Vec<String>) {
        self.cwd = cwd;
        if self.skill_names != skill_names {
            self.skill_names = skill_names;
            self.skills_revision = self.skills_revision.wrapping_add(1);
        }
    }

    fn mark_blocks_dirty_from(&mut self, index: usize) {
        self.dirty_from_block = self.dirty_from_block.min(index);
    }

    fn mark_blocks_removed(&mut self) {
        self.dirty_from_block = 0;
    }

    pub(crate) fn dirty_from_block(&self) -> usize {
        self.dirty_from_block
    }

    pub(crate) fn dirty_base_content_rev(&self) -> u64 {
        self.dirty_base_content_rev
    }

    pub(crate) fn clear_dirty_from_block(&mut self) {
        self.dirty_from_block = self.blocks.len();
        self.dirty_base_content_rev = self.revisions.content;
    }

    pub(crate) fn active_turn_blocks(&self) -> &[Block] {
        &self.blocks[self.active_turn_start.min(self.blocks.len())..]
    }

    fn recompute_active_turn_start(&mut self) {
        self.active_turn_start = self
            .blocks
            .iter()
            .rposition(|block| matches!(block.kind(), BlockKind::User(_)))
            .unwrap_or(0);
    }

    fn note_block_inserted(&mut self, index: usize) {
        if matches!(self.blocks[index].kind(), BlockKind::User(_)) {
            if index >= self.active_turn_start {
                self.active_turn_start = index;
            }
        } else if index <= self.active_turn_start
            && self
                .blocks
                .get(self.active_turn_start + 1)
                .is_some_and(|block| matches!(block.kind(), BlockKind::User(_)))
        {
            self.active_turn_start += 1;
        }
    }

    pub(crate) fn enqueue_queued_prompt_front(&mut self, text: String) {
        let id = self.fresh_id("queued");
        let mut block = Block::new(
            id,
            BlockKind::QueuedUser(text.clone()),
            BlockLifecycle::Complete,
        );
        block.started_ms = Some(self.clock.elapsed_ms);
        let insertion = self
            .blocks
            .iter()
            .position(|existing| matches!(existing.kind(), BlockKind::QueuedUser(_)))
            .unwrap_or(self.blocks.len());
        self.blocks.insert(insertion, block);
        self.note_block_inserted(insertion);
        self.mark_blocks_dirty_from(insertion);
        self.queued_prompts.push_front(text);
        self.note_new_content();
        self.revisions.content += 1;
    }

    pub fn apply_snapshot(&mut self, session_id: SessionId, cwd: String, skill_names: Vec<String>) {
        self.session_id = Some(session_id);
        self.set_workspace(cwd, skill_names);
        self.thinking_open = false;
        self.snapshot_resync_needed = false;
        self.last_provider_content_ms = None;
        self.last_tool_progress_ms = None;
        self.retry = None;
        self.cancellation = None;
        self.reasoning_classification = None;
        self.confirmed_setting = None;
        self.activity_timeline.clear();
        self.admitted_tool_calls.clear();
        self.approval_scroll = InspectorScroll::default();
        self.approval_content_accessible = true;
        self.last_execution = None;
        self.execution_history.clear();
        self.scroll = ScrollState::default();
        self.last_tok_per_sec = None;
        self.last_tok_per_sec_estimated = false;
        self.revisions.status += 1;
        self.revisions.viewport += 1;
    }

    /// Replaces the conversation with `messages`. Without a `session_id` (the
    /// `/new` reset) the view is that of a clean start: no session until the
    /// first prompt creates one.
    fn restore_session(
        &mut self,
        session_id: Option<SessionId>,
        cwd: String,
        messages: Vec<TranscriptMessage>,
        skill_names: Vec<String>,
    ) {
        self.session_id = session_id;
        self.jobs.clear();
        self.jobs_overlay = None;
        self.job_exit_confirm = None;
        self.session_picker = None;
        self.session_title = None;
        self.set_workspace(cwd, skill_names);
        self.blocks.clear();
        self.awaiting_agent = None;
        self.prompt_history.clear();
        self.history_cursor = None;
        self.block_ids.clear();
        self.notifications.clear();
        self.notification_history.clear();
        self.queued_prompts.clear();
        self.queue_paused = false;
        self.todo_items.clear();
        self.todo_dock_open = false;
        self.todo_dock_user_preference = None;
        self.todo_focused = false;
        self.todo_selected = 0;
        self.todo_title_offset = 0;
        self.todo_updated_ms = None;
        self.inspector = InspectorState::default();
        self.search = None;
        self.slash_suggestions = None;
        self.mention_suggestions = None;
        self.working = false;
        self.prompt_preparation = None;
        self.cancelling_preparation = None;
        self.active_prompt_admission = None;
        self.cancel_run_after_prompt_start = None;
        self.prompt_generation = self.prompt_generation.saturating_add(1);
        self.active_run_id = None;
        self.latest_run_assistant = None;
        self.terminal_tail = None;
        self.thinking_open = false;
        self.snapshot_resync_needed = false;
        self.run_started_ms = None;
        self.activity = None;
        self.last_provider_content_ms = None;
        self.last_tool_progress_ms = None;
        self.retry = None;
        self.cancellation = None;
        self.reasoning_classification = None;
        self.confirmed_setting = None;
        self.activity_timeline.clear();
        self.admitted_tool_calls.clear();
        self.approval_scroll = InspectorScroll::default();
        self.approval_content_accessible = true;
        self.last_execution = None;
        self.execution_history.clear();
        self.input_tokens = 0;
        self.output_tokens = 0;
        self.input_tokens_overflowed = false;
        self.output_tokens_overflowed = false;
        self.context_tokens = 0;
        self.context_window_tokens = 0;
        self.context_exact = false;
        self.compaction_tokens = None;
        self.context_run_id = None;
        self.context_request_id = None;
        self.stream_output_chars = 0;
        self.request_context_base_tokens = 0;
        self.request_usage = None;
        self.request_usage_finalized = false;
        self.request_usage_overflowed = false;
        self.request_estimate_open = false;
        self.provider_timings = ProviderTimingState::default();
        self.last_tok_per_sec = None;
        self.last_tok_per_sec_estimated = false;
        self.turns_used = 0;
        self.turn_budget_warned = false;
        self.reset_this_turn_tool_budget();
        self.scroll = ScrollState::default();

        let mut saw_user = false;
        for message in messages {
            let id = self.fresh_id(match message.role {
                TranscriptRole::User => "user",
                TranscriptRole::Assistant => "assistant",
                TranscriptRole::Tool { .. } => "tool",
            });
            let mut block = match message.role {
                TranscriptRole::User => {
                    self.remember_prompt(&message.text);
                    let mut block =
                        Block::new(id, BlockKind::User(message.text), BlockLifecycle::Complete);
                    if saw_user {
                        block.set_turn_boundary_before(true);
                    }
                    saw_user = true;
                    block
                }
                TranscriptRole::Assistant => Block::new(
                    id,
                    BlockKind::Assistant(message.text),
                    BlockLifecycle::Complete,
                ),
                TranscriptRole::Tool {
                    batch_id,
                    call_id,
                    name,
                    arguments,
                } => Block::new(
                    id,
                    BlockKind::Tool(ToolState {
                        historical: true,
                        batch_id,
                        call_id,
                        name,
                        materialized_output: format!(
                            "Arguments:\n{arguments}\n\nResult (saved):\n{}",
                            message.text
                        ),
                        ..ToolState::default()
                    }),
                    BlockLifecycle::Complete,
                ),
            };
            block.fold = if matches!(block.kind(), BlockKind::Tool(_)) {
                FoldState::Collapsed
            } else {
                FoldState::Auto
            };
            self.blocks.push(block);
        }
        // Every turn is planned against the transcript as restored, then the
        // rows go in with the blocks in a single pass.
        let plans: Vec<(usize, crate::work::WorkState)> = (0..self.blocks.len())
            .filter(|index| matches!(self.blocks[*index].kind(), BlockKind::User(_)))
            .filter_map(|prompt| crate::work::plan_turn(&self.blocks, prompt))
            .collect();
        if !plans.is_empty() {
            let mut rows = Vec::with_capacity(plans.len());
            for (at, work) in plans {
                let id = self.fresh_id("work");
                let mut row = Block::new(id, BlockKind::Work(work), BlockLifecycle::Complete);
                row.fold = FoldState::Collapsed;
                rows.push((at, row));
            }
            let restored = std::mem::take(&mut self.blocks);
            let mut folded = Vec::with_capacity(restored.len() + rows.len());
            let mut rows = rows.into_iter().peekable();
            for (index, block) in restored.into_iter().enumerate() {
                while let Some((_, row)) = rows.next_if(|(at, _)| *at == index) {
                    folded.push(row);
                }
                folded.push(block);
            }
            self.blocks = folded;
        }
        self.recompute_active_turn_start();
        self.mark_blocks_removed();
        self.revisions.content += 1;
        self.revisions.status += 1;
        self.revisions.viewport += 1;
    }

    /// Folds the work of the finished turn whose prompt is at `prompt` under
    /// one collapsed row, when it has any to fold (`crate::work`).
    fn fold_turn_work(&mut self, prompt: Option<usize>) {
        let Some((at, work)) =
            prompt.and_then(|prompt| crate::work::plan_turn(&self.blocks, prompt))
        else {
            return;
        };
        let id = self.fresh_id("work");
        let mut row = Block::new(id, BlockKind::Work(work), BlockLifecycle::Complete);
        row.fold = FoldState::Collapsed;
        self.blocks.insert(at, row);
        self.note_block_inserted(at);
        self.mark_blocks_dirty_from(at);
    }

    pub fn push_notification(&mut self, message: String) {
        self.push_notification_with_priority(message, NotificationPriority::Info);
    }

    pub(crate) fn push_notification_with_priority(
        &mut self,
        message: String,
        priority: NotificationPriority,
    ) {
        self.prune_notifications();
        let now = self.clock.elapsed_ms;
        if let Some(notification) = self.notifications.last_mut() {
            if notification.message == message && notification.priority == priority {
                notification.repeat_count = notification.repeat_count.saturating_add(1);
                notification.created_ms = now;
                if let Some(history) = self.notification_history.last_mut() {
                    if history.message == message && history.priority == priority {
                        history.repeat_count = history.repeat_count.saturating_add(1);
                        history.created_ms = now;
                    }
                }
                return;
            }
        }
        if self.notifications.len() == 100 {
            self.notifications.remove(0);
        }
        let repeat_count = if let Some(history) = self.notification_history.last_mut() {
            if history.message == message && history.priority == priority {
                history.repeat_count = history.repeat_count.saturating_add(1);
                history.created_ms = now;
                history.repeat_count
            } else {
                1
            }
        } else {
            1
        };
        let notification = Notification {
            message,
            created_ms: now,
            repeat_count,
            priority,
        };
        self.notifications.push(notification.clone());
        if self.notification_history.last().is_none_or(|history| {
            history.message != notification.message || history.priority != notification.priority
        }) {
            if self.notification_history.len() == 100 {
                self.notification_history.remove(0);
            }
            self.notification_history.push(notification);
        }
    }

    fn maybe_warn_tool_budget(&mut self) {
        if self.tool_budget_warned {
            return;
        }
        let read_threshold = ((self.max_read_tool_calls as f64) * 0.8).ceil() as usize;
        let mutating_threshold = ((self.max_mutating_tool_calls as f64) * 0.8).ceil() as usize;
        let read_hit = self.max_read_tool_calls > 0 && self.tools_used_read >= read_threshold;
        let mutating_hit =
            self.max_mutating_tool_calls > 0 && self.tools_used_mutating >= mutating_threshold;
        if read_hit || mutating_hit {
            self.tool_budget_warned = true;
            self.push_notification_with_priority(
                format!(
                    "Limite de ferramentas: leitura {}/{}, alteração {}/{} — perto do limite desta execução",
                    self.tools_used_read,
                    self.max_read_tool_calls,
                    self.tools_used_mutating,
                    self.max_mutating_tool_calls
                ),
                NotificationPriority::Warning,
            );
        }
    }

    fn maybe_warn_turn_budget(&mut self) {
        // An uncapped run has no limit to be near: the guard covers it, like
        // it does for the tool budgets.
        if self.turn_budget_warned
            || !crate::view_model::budget_near_limit(self.turns_used, self.max_turns)
        {
            return;
        }
        self.turn_budget_warned = true;
        self.push_notification_with_priority(
            format!(
                "Limite de turnos: {}/{} — perto do limite da execução",
                self.turns_used, self.max_turns
            ),
            NotificationPriority::Warning,
        );
    }

    fn reset_this_turn_tool_budget(&mut self) {
        self.tools_used_read = 0;
        self.tools_used_mutating = 0;
        self.tool_budget_warned = false;
    }

    pub fn prune_notifications(&mut self) {
        let now = self.clock.elapsed_ms;
        self.notifications
            .retain(|notification| notification.is_visible(now));
    }

    pub fn visible_notifications(&self) -> impl Iterator<Item = &Notification> {
        let now = self.clock.elapsed_ms;
        self.notifications
            .iter()
            .filter(move |notification| notification.is_visible(now))
    }

    pub fn visible_toast_tail(&self, limit: usize) -> Vec<&Notification> {
        if limit == 0 {
            return Vec::new();
        }
        self.visible_notifications()
            .max_by_key(|notification| (notification.priority.rank(), notification.created_ms))
            .into_iter()
            .collect()
    }

    pub fn notification_history(&self) -> &[Notification] {
        &self.notification_history
    }

    fn dismiss_notifications_starting_with(&mut self, prefix: &str) {
        self.notifications
            .retain(|notification| !notification.message.starts_with(prefix));
    }

    fn dismiss_no_provider_notifications(&mut self) {
        self.notifications.retain(|notification| {
            !notification.message.starts_with("No provider connected")
                && !notification
                    .message
                    .starts_with("Nenhum provedor conectado")
        });
    }

    pub fn snapshot_resync_needed(&self) -> bool {
        self.snapshot_resync_needed
    }

    pub fn blocks(&self) -> &[Block] {
        &self.blocks
    }

    /// The newest approval or question still waiting for the user. A
    /// request is only created by `apply_interaction_request`, which bumps
    /// the content revision, so a transcript found without one at the current
    /// revision is not scanned again until the revision moves: the frame and
    /// key paths that ask several times a frame pay one scan per change.
    pub fn pending_interaction(&self) -> Option<&InteractionRequestState> {
        if self.no_interaction_at.get() == Some(self.revisions.content) {
            return None;
        }
        let found = self.blocks.iter().rev().find_map(|block| {
            (block.lifecycle == BlockLifecycle::Pending)
                .then(|| match block.kind() {
                    BlockKind::InteractionRequest(state) if state.acknowledgement.is_none() => {
                        Some(state)
                    }
                    _ => None,
                })
                .flatten()
        });
        if found.is_none() {
            self.no_interaction_at.set(Some(self.revisions.content));
        }
        found
    }

    pub(crate) fn mark_interaction_response_pending(
        &mut self,
        request_id: &InteractionRequestId,
    ) -> bool {
        let changed_index = self
            .blocks
            .iter_mut()
            .enumerate()
            .rev()
            .find(|(_, block)| {
                block.lifecycle == BlockLifecycle::Pending
                    && matches!(block.kind(), BlockKind::InteractionRequest(state)
                        if &state.request_id == request_id && state.acknowledgement.is_none())
            })
            .and_then(|(index, block)| block.mark_interaction_response_pending().then_some(index));
        if let Some(index) = changed_index {
            self.mark_blocks_dirty_from(index);
            self.revisions.content += 1;
            self.revisions.status += 1;
        }
        changed_index.is_some()
    }

    pub(crate) fn move_question_selection(
        &mut self,
        request_id: &InteractionRequestId,
        forward: bool,
    ) -> bool {
        let changed_index = self
            .blocks
            .iter_mut()
            .enumerate()
            .rev()
            .find(|(_, block)| {
                matches!(block.kind(), BlockKind::InteractionRequest(state)
                if &state.request_id == request_id && state.acknowledgement.is_none())
            })
            .and_then(|(index, block)| block.move_question_selection(forward).then_some(index));
        if let Some(index) = changed_index {
            self.mark_blocks_dirty_from(index);
            self.revisions.content += 1;
        }
        changed_index.is_some()
    }

    pub(crate) fn select_question_option(
        &mut self,
        request_id: &InteractionRequestId,
        index: usize,
    ) -> bool {
        let changed_index = self
            .blocks
            .iter_mut()
            .enumerate()
            .rev()
            .find(|(_, block)| {
                matches!(block.kind(), BlockKind::InteractionRequest(state)
                if &state.request_id == request_id && state.acknowledgement.is_none())
            })
            .and_then(|(block_index, block)| {
                block.select_question_option(index).then_some(block_index)
            });
        if let Some(block_index) = changed_index {
            self.mark_blocks_dirty_from(block_index);
            self.revisions.content += 1;
        }
        changed_index.is_some()
    }

    pub(crate) fn activate_custom_question_answer(
        &mut self,
        request_id: &InteractionRequestId,
    ) -> bool {
        let changed_index = self
            .blocks
            .iter_mut()
            .enumerate()
            .rev()
            .find(|(_, block)| {
                matches!(block.kind(), BlockKind::InteractionRequest(state)
                if &state.request_id == request_id && state.acknowledgement.is_none())
            })
            .and_then(|(index, block)| block.activate_custom_question_answer().then_some(index));
        if let Some(index) = changed_index {
            self.mark_blocks_dirty_from(index);
            self.revisions.content += 1;
        }
        changed_index.is_some()
    }

    pub(crate) fn deactivate_custom_question_answer(
        &mut self,
        request_id: &InteractionRequestId,
    ) -> bool {
        let changed_index = self
            .blocks
            .iter_mut()
            .enumerate()
            .rev()
            .find(|(_, block)| {
                matches!(block.kind(), BlockKind::InteractionRequest(state)
                if &state.request_id == request_id && state.acknowledgement.is_none())
            })
            .and_then(|(index, block)| block.deactivate_custom_question_answer().then_some(index));
        if let Some(index) = changed_index {
            self.mark_blocks_dirty_from(index);
            self.revisions.content += 1;
        }
        changed_index.is_some()
    }

    pub(crate) fn record_question_answer(
        &mut self,
        request_id: &InteractionRequestId,
        answer: String,
    ) {
        let changed_index = self
            .blocks
            .iter_mut()
            .enumerate()
            .rev()
            .find(|(_, block)| {
                matches!(block.kind(), BlockKind::InteractionRequest(state)
                if &state.request_id == request_id)
            })
            .and_then(|(index, block)| block.record_question_answer(answer).then_some(index));
        if let Some(index) = changed_index {
            self.mark_blocks_dirty_from(index);
            self.revisions.content += 1;
        }
    }

    /// The foldable block addressed by the stable scroll anchor. Live edge
    /// intentionally has no focused block so Enter keeps its composer role.
    pub fn selected_block_id(&self) -> Option<&BlockId> {
        if self.scroll.pointer {
            return None;
        }
        let id = match &self.scroll.mode {
            FollowMode::Pinned(anchor) => &anchor.block_id,
            FollowMode::Top => &self.blocks.first()?.id,
            FollowMode::LiveEdge { .. } => return None,
        };
        let index = self.blocks.iter().position(|block| &block.id == id)?;
        // A block folded away with its turn's work is reached through the row
        // that folds it: that is the row the view shows there.
        if let Some(row) = crate::work::collapsed_row_over(&self.blocks, index) {
            return Some(&self.blocks[row].id);
        }
        let block = &self.blocks[index];
        let foldable = match block.kind() {
            BlockKind::Thinking(_) | BlockKind::Work(_) => true,
            BlockKind::Tool(tool) => {
                tool.content_handle.is_some()
                    || tool.has_expanded_body()
                    || crate::block::consecutive_settled_tool_span(&self.blocks, index).is_some_and(
                        |(start, end)| crate::block::is_tool_group(&self.blocks, start, end),
                    )
                    || crate::block::consecutive_identical_failed_tool_span(&self.blocks, index)
                        .is_some_and(|(start, end)| end.saturating_sub(start) > 1)
            }
            BlockKind::QueuedUser(_) => true,
            _ => false,
        };
        foldable.then_some(&block.id)
    }

    pub fn toggle_block(&mut self, id: &BlockId) -> bool {
        let Some(block) = self
            .blocks
            .iter_mut()
            .find(|block| &block.id == id && matches!(block.kind(), BlockKind::Thinking(_)))
        else {
            return false;
        };
        block.fold = match block.fold {
            FoldState::Expanded => FoldState::Collapsed,
            FoldState::Auto | FoldState::Collapsed => FoldState::Expanded,
        };
        if let FollowMode::Pinned(anchor) = &mut self.scroll.mode {
            if &anchor.block_id == id {
                anchor.row_offset = 0;
            }
        }
        self.revisions.fold += 1;
        true
    }

    /// Opens or closes the folded work of a turn. A pinned view that rests on
    /// a block of that work moves to the row, which is where the block is
    /// while the work is closed and stays the way back to it once open.
    fn toggle_work(&mut self, row: usize) -> bool {
        if !matches!(self.blocks[row].kind(), BlockKind::Work(_)) {
            return false;
        }
        let end = crate::work::span_end(&self.blocks, row);
        let block = &mut self.blocks[row];
        block.fold = match block.fold {
            FoldState::Expanded => FoldState::Collapsed,
            FoldState::Auto | FoldState::Collapsed => FoldState::Expanded,
        };
        let opened = block.fold == FoldState::Expanded;
        let row_id = block.id.clone();
        if let FollowMode::Pinned(anchor) = &mut self.scroll.mode {
            let inside = self.blocks[row + 1..end]
                .iter()
                .any(|member| member.id == anchor.block_id);
            if anchor.block_id == row_id || (inside && !opened) {
                anchor.block_id = row_id;
                anchor.row_offset = 0;
            }
        }
        self.revisions.fold += 1;
        true
    }

    /// Activates a foldable block. Thinking toggles synchronously; tool output
    /// pages are requested causally and materialized only by a matching event.
    pub fn activate_block(&mut self, id: &BlockId) -> (bool, Option<UiCommand>) {
        let Some(index) = self.blocks.iter().position(|block| &block.id == id) else {
            return (false, None);
        };
        // The row of a turn's work opens and closes it; a block folded inside
        // it opens it first, because nothing else of it is on screen.
        let row = crate::work::collapsed_row_over(&self.blocks, index)
            .or_else(|| matches!(self.blocks[index].kind(), BlockKind::Work(_)).then_some(index));
        if let Some(row) = row {
            return (self.toggle_work(row), None);
        }
        if matches!(self.blocks[index].kind(), BlockKind::Thinking(_)) {
            let tool_group = self.blocks[..index]
                .iter()
                .rposition(crate::block::is_settled_tool)
                .and_then(|tool_index| {
                    crate::block::consecutive_settled_tool_span(&self.blocks, tool_index)
                })
                .filter(|(start, end)| {
                    *start < index
                        && index < *end
                        && crate::block::is_tool_group(&self.blocks, *start, *end)
                });
            if let Some((start, _)) = tool_group {
                self.blocks[start].group_expanded = true;
                self.mark_blocks_dirty_from(start);
                return (self.toggle_block(id), None);
            }
            let target = crate::block::consecutive_complete_thinking_span(&self.blocks, index)
                .filter(|(start, end)| end.saturating_sub(*start) > 1)
                .map(|(start, _)| self.blocks[start].id.clone())
                .unwrap_or_else(|| id.clone());
            return (self.toggle_block(&target), None);
        }

        if let Some((start, _)) = crate::block::consecutive_queued_user_span(&self.blocks, index) {
            let leader = &mut self.blocks[start];
            leader.fold = if leader.fold == FoldState::Expanded {
                FoldState::Collapsed
            } else {
                FoldState::Expanded
            };
            if let FollowMode::Pinned(anchor) = &mut self.scroll.mode {
                anchor.block_id = leader.id.clone();
                anchor.row_offset = 0;
            }
            self.mark_blocks_dirty_from(start);
            self.revisions.fold += 1;
            return (true, None);
        }

        if !matches!(self.blocks[index].kind(), BlockKind::Tool(_)) {
            return (false, None);
        }
        let grouped = crate::block::consecutive_settled_tool_span(&self.blocks, index)
            .filter(|(start, end)| crate::block::is_tool_group(&self.blocks, *start, *end))
            .or_else(|| {
                crate::block::consecutive_identical_failed_tool_span(&self.blocks, index)
                    .filter(|(start, end)| end.saturating_sub(*start) > 1)
            });
        if let Some((start, _end)) = grouped {
            let member_selected = self.blocks[start].group_expanded
                && (start != index
                    || matches!(&self.scroll.mode, FollowMode::Pinned(anchor)
                        if &anchor.block_id == id && anchor.row_offset > 0));
            if !member_selected {
                let leader_id = self.blocks[start].id.clone();
                self.blocks[start].group_expanded = !self.blocks[start].group_expanded;
                if let FollowMode::Pinned(anchor) = &mut self.scroll.mode {
                    anchor.block_id = leader_id;
                    anchor.row_offset = 0;
                }
                self.mark_blocks_dirty_from(start);
                self.revisions.fold += 1;
                return (true, None);
            }
        }
        let BlockKind::Tool(tool) = self.blocks[index].kind() else {
            unreachable!("tool checked above");
        };
        let was_expanded = self.blocks[index].fold == FoldState::Expanded;
        let has_materialized_output = !tool.materialized_output.is_empty();
        let pending = tool.pending_page.is_some();
        let next_cursor = tool.next_cursor;
        let handle = tool.content_handle.clone();

        if !was_expanded {
            self.blocks[index].fold = FoldState::Expanded;
            self.mark_blocks_dirty_from(index);
            self.revisions.fold += 1;
            if has_materialized_output || pending || handle.is_none() {
                return (true, None);
            }
        } else if pending {
            return (false, None);
        } else if (has_materialized_output && next_cursor.is_none()) || handle.is_none() {
            self.blocks[index].fold = FoldState::Collapsed;
            self.mark_blocks_dirty_from(index);
            self.revisions.fold += 1;
            return (true, None);
        }

        let Some(next_request_id) = self.next_content_request_id.checked_add(1) else {
            self.push_notification_with_priority(
                "Identidade da solicitação de conteúdo esgotada".into(),
                NotificationPriority::Error,
            );
            self.revisions.status += 1;
            return (true, None);
        };
        let request_id = ContentRequestId(self.next_content_request_id);
        self.next_content_request_id = next_request_id;
        let cursor = if has_materialized_output {
            next_cursor
        } else {
            None
        };
        let tool = self.blocks[index]
            .tool_state_mut()
            .expect("tool checked above");
        tool.pending_page = Some(PendingContentPage { request_id, cursor });
        self.blocks[index].touch_tool_content();
        self.mark_blocks_dirty_from(index);
        self.revisions.content += 1;
        let command = UiCommand::RequestContentPage {
            handle: handle.expect("tool handle checked above"),
            request_id,
            cursor,
        };
        (true, Some(command))
    }

    /// Append-only public boundary. Duplicate IDs are rejected so a caller
    /// cannot replace cached content while reusing its generation key.
    pub fn append_block(&mut self, mut block: Block) -> bool {
        if !self.block_ids.insert(block.id.0.clone()) {
            return false;
        }
        if matches!(block.kind(), BlockKind::User(_))
            && self
                .blocks
                .iter()
                .any(|existing| matches!(existing.kind(), BlockKind::User(_)))
        {
            block.set_turn_boundary_before(true);
        }
        let prompt_id = matches!(block.kind(), BlockKind::User(_)).then(|| block.id.clone());
        let pushed_index = self.blocks.len();
        self.blocks.push(block);
        self.note_block_inserted(pushed_index);
        self.mark_blocks_dirty_from(pushed_index);
        self.note_new_content();
        if self.scroll.is_live_edge() {
            if let Some(prompt_id) = prompt_id {
                self.scroll.mode = FollowMode::LiveEdge {
                    prompt_id: Some(prompt_id),
                };
            }
        }
        self.revisions.content += 1;
        self.sync_awaiting_agent();
        true
    }

    /// Stable monotonic block ids (spec §2 "blocos tipados com IDs e revisions
    /// estáveis"); index-based ids collided after removals.
    fn fresh_id(&mut self, kind: &str) -> String {
        loop {
            let id = format!("{kind}-{}", self.next_block_id);
            self.next_block_id += 1;
            if self.block_ids.insert(Arc::from(id.as_str())) {
                return id;
            }
        }
    }

    /// Enqueues a prompt while a run is active (§7.4): visible `QueuedUser`
    /// block in FIFO order; drained one-per-turn at run boundaries.
    pub(crate) fn enqueue_queued_prompt(&mut self, text: String) {
        let id = self.fresh_id("queued");
        let mut block = Block::new(
            id,
            BlockKind::QueuedUser(text.clone()),
            BlockLifecycle::Complete,
        );
        block.started_ms = Some(self.clock.elapsed_ms);
        let pushed_index = self.blocks.len();
        self.blocks.push(block);
        self.mark_blocks_dirty_from(pushed_index);
        self.queued_prompts.push_back(text);
        self.note_new_content();
        self.revisions.content += 1;
    }

    pub fn queue_len(&self) -> usize {
        self.queued_prompts.len()
    }

    pub fn queued_prompt(&self, index: usize) -> Option<&str> {
        self.queued_prompts.get(index).map(String::as_str)
    }

    /// Removes one queued prompt by its current FIFO position. The position
    /// is zero-based internally; callers that show human positions should
    /// convert at the boundary instead of persisting an index in the block.
    pub(crate) fn remove_queued_prompt(&mut self, index: usize) -> Option<String> {
        let prompt = self.queued_prompts.remove(index)?;
        let block_index = self
            .blocks
            .iter()
            .enumerate()
            .filter(|(_, block)| matches!(block.kind(), BlockKind::QueuedUser(_)))
            .nth(index)
            .map(|(index, _)| index);
        if let Some(block_index) = block_index {
            let block = self.blocks.remove(block_index);
            self.block_ids.remove(&block.id.0);
            if block_index < self.active_turn_start {
                self.active_turn_start -= 1;
            } else if block_index == self.active_turn_start {
                self.recompute_active_turn_start();
            }
            self.mark_blocks_removed();
        }
        self.revisions.content += 1;
        Some(prompt)
    }

    pub(crate) fn take_queued_prompt_for_edit(&mut self, index: usize) -> Option<String> {
        self.remove_queued_prompt(index)
    }

    /// Pops the next queued prompt and removes its `QueuedUser` block.
    pub(crate) fn pop_queued_prompt(&mut self) -> Option<String> {
        let prompt = self.queued_prompts.pop_front()?;
        // Blocks are pushed in enqueue order, so the first remaining QueuedUser
        // block in `self.blocks` is the FIFO head (no reordering of blocks).
        // Removed the previous `kind_text()` probe: Block has no such accessor.
        if let Some(index) = self
            .blocks
            .iter()
            .position(|block| matches!(block.kind(), BlockKind::QueuedUser(_)))
        {
            let block = self.blocks.remove(index);
            self.block_ids.remove(&block.id.0);
            if index < self.active_turn_start {
                self.active_turn_start -= 1;
            } else if index == self.active_turn_start {
                self.recompute_active_turn_start();
            }
            self.mark_blocks_removed();
            self.revisions.content += 1;
        }
        Some(prompt)
    }

    /// Returns names of admitted calls that have not reached executor blocks.
    /// The pair of opaque identities prevents one parallel call from hiding
    /// another; names are used only for the compact activity label.
    fn queued_tool_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .admitted_tool_calls
            .iter()
            .map(|(_, _, name)| name.clone())
            .collect();
        names.extend(
            self.active_turn_blocks()
                .iter()
                .filter(|block| block.lifecycle == BlockLifecycle::Pending)
                .filter_map(|block| match block.kind() {
                    BlockKind::Tool(tool) if !tool.historical => Some(tool.name.clone()),
                    _ => None,
                }),
        );
        names
    }

    fn running_tool_names(&self) -> Vec<String> {
        self.active_turn_blocks()
            .iter()
            .filter(|block| block.lifecycle == BlockLifecycle::Streaming)
            .filter_map(|block| match block.kind() {
                BlockKind::Tool(tool) if !tool.historical => Some(tool.name.clone()),
                _ => None,
            })
            .collect()
    }

    /// Re-derives the visible tool phase after a lifecycle terminal.  A
    /// completed call must not hide another call that is still running.
    fn refresh_tool_activity(&mut self) {
        if self.terminal_tail.is_some() {
            return;
        }
        if let Some(name) = self.running_tool_names().into_iter().next() {
            self.transition_activity(ActivityPhase::RunningTool(name));
        } else if let Some(name) = self.queued_tool_names().into_iter().next() {
            self.transition_activity(ActivityPhase::QueuedTool(name));
        } else if self.working {
            self.transition_activity(ActivityPhase::AwaitingProvider);
        }
    }

    fn request_cancellation(&mut self, run_id: u64) {
        if self.active_run_id != Some(run_id) || self.terminal_tail.is_some() {
            return;
        }
        if self.cancellation.is_none() {
            self.cancellation = Some(CancellationState {
                run_id,
                phase: CancellationPhase::Requested,
                requested_ms: self.clock.elapsed_ms,
            });
            self.revisions.status += 1;
        }
    }

    pub(crate) fn request_cancel_active_run(&mut self) {
        if let Some(run_id) = self.active_run_id {
            self.request_cancellation(run_id);
        }
    }

    fn start_cancellation(&mut self, run_id: u64) {
        if self.active_run_id != Some(run_id) || self.terminal_tail.is_some() {
            return;
        }
        let requested_ms = self
            .cancellation
            .filter(|cancellation| cancellation.run_id == run_id)
            .map(|cancellation| cancellation.requested_ms)
            .unwrap_or(self.clock.elapsed_ms);
        self.cancellation = Some(CancellationState {
            run_id,
            phase: CancellationPhase::InProgress,
            requested_ms,
        });
        self.revisions.status += 1;
    }

    fn pending_todo_count(&self) -> usize {
        self.todo_items
            .iter()
            .filter(|item| {
                !matches!(
                    item.status,
                    crate::api::TodoItemStatus::Completed | crate::api::TodoItemStatus::Cancelled
                )
            })
            .count()
    }

    fn finish_execution(&mut self, run_id: u64, outcome: RunOutcomeKind, pending_count: usize) {
        let ended_ms = self.clock.elapsed_ms;
        let started_ms = self.run_started_ms.unwrap_or(ended_ms);
        let summary = ExecutionSummary {
            run_id,
            started_ms,
            ended_ms,
            duration_ms: ended_ms.saturating_sub(started_ms),
            outcome,
            pending_count,
        };
        self.last_execution = Some(summary.clone());
        if self.execution_history.len() == MAX_EXECUTION_HISTORY {
            self.execution_history.pop_front();
        }
        self.execution_history.push_back(summary);
    }

    /// Closes the turn with what it changed, when it changed anything.
    fn append_turn_receipt(&mut self, outcome: crate::receipt::ReceiptOutcome) {
        let receipt = crate::receipt::turn_receipt(&self.blocks, outcome);
        if !receipt.is_worth_showing() {
            return;
        }
        let id = self.fresh_id("receipt");
        let pushed_index = self.blocks.len();
        self.blocks.push(Block::new(
            id,
            BlockKind::Receipt(receipt),
            BlockLifecycle::Complete,
        ));
        self.mark_blocks_dirty_from(pushed_index);
        self.note_new_content();
    }

    /// A call still being written reports `Preparing tool · <name> · <size>` as it
    /// grows. When the current activity is already that tool's preparation, only
    /// the size changes: the phase clock and the timeline stay put, so one long
    /// call does not look like a new phase every KiB. Returns whether it did.
    fn refresh_preparing_tool_size(&mut self, label: &str) -> bool {
        const PREFIX: &str = "Preparing tool · ";
        let tool = |label: &str| {
            label
                .strip_prefix(PREFIX)
                .and_then(|rest| rest.split(" · ").next())
                .map(str::to_owned)
        };
        let Some(next) = tool(label) else {
            return false;
        };
        let Some(activity) = self.activity.as_mut() else {
            return false;
        };
        let ActivityPhase::External(current) = &mut activity.phase else {
            return false;
        };
        if tool(current).as_deref() != Some(next.as_str()) || current == label {
            return current == label;
        }
        label.clone_into(current);
        if let Some(entry) = self.activity_timeline.back_mut() {
            if matches!(&entry.phase, ActivityPhase::External(last) if tool(last).as_deref() == Some(next.as_str()))
            {
                entry.phase = ActivityPhase::External(label.to_owned());
            }
        }
        self.revisions.status += 1;
        true
    }

    fn transition_activity(&mut self, phase: ActivityPhase) {
        if self.activity.as_ref().map(|activity| &activity.phase) == Some(&phase) {
            return;
        }
        if self.activity_timeline.len() == MAX_ACTIVITY_TIMELINE {
            self.activity_timeline.pop_front();
        }
        self.activity_timeline.push_back(ActivityTimelineEntry {
            timestamp_ms: self.clock.elapsed_ms,
            phase: phase.clone(),
        });
        self.activity = Some(ActivityState {
            phase,
            started_ms: self.clock.elapsed_ms,
        });
        self.revisions.status += 1;
    }

    fn apply_interaction_request(&mut self, request: InteractionRequestState) {
        if let Some(existing) = self.blocks.iter().find_map(|block| match block.kind() {
            BlockKind::InteractionRequest(existing)
                if existing.request_id == request.request_id =>
            {
                Some(existing)
            }
            _ => None,
        }) {
            if existing.same_request(&request) {
                return;
            }
            self.lifecycle_anomaly("Identidade conflitante da solicitação de interação ignorada");
            return;
        }

        let id = self.fresh_id("interaction");
        let mut block = Block::new(
            id,
            BlockKind::InteractionRequest(request),
            BlockLifecycle::Pending,
        );
        block.started_ms = Some(self.clock.elapsed_ms);
        let pushed_index = self.blocks.len();
        self.blocks.push(block);
        self.mark_blocks_dirty_from(pushed_index);
        self.approval_scroll = InspectorScroll::default();
        self.approval_content_accessible = false;
        self.slash_suggestions = None;
        self.mention_suggestions = None;
        // G220/§16.4: the pending interaction owns the keyboard. Search,
        // palette and inspector dispatch before it and would keep stealing
        // (or, for the inspector, silently forwarding) its keys.
        if self.search.take().is_some()
            || self.palette_query.take().is_some()
            || self.inspector.active.take().is_some()
        {
            self.inspector.scroll.top();
            self.revisions.focus += 1;
        }
        self.note_new_content();
        if self.terminal_tail.is_none() {
            self.transition_activity(ActivityPhase::WaitingForInput);
        }
        self.revisions.content += 1;
    }

    fn acknowledge_interaction(
        &mut self,
        request_id: &InteractionRequestId,
        accepted: bool,
        message: String,
    ) {
        let ack_idx = self
            .blocks
            .iter()
            .enumerate()
            .rev()
            .find(|(_, block)| {
                block.lifecycle == BlockLifecycle::Pending
                    && matches!(block.kind(), BlockKind::InteractionRequest(state)
                        if &state.request_id == request_id && state.acknowledgement.is_none())
            })
            .map(|(index, _)| index);
        let acknowledged = ack_idx
            .is_some_and(|index| self.blocks[index].acknowledge_interaction(accepted, message));
        if !acknowledged {
            return;
        }
        if let Some(index) = ack_idx {
            self.mark_blocks_dirty_from(index);
        }

        if self.pending_interaction().is_some() {
            if self.terminal_tail.is_none() {
                self.transition_activity(ActivityPhase::WaitingForInput);
            }
        } else if self.working && self.terminal_tail.is_none() {
            self.transition_activity(ActivityPhase::AwaitingProvider);
        } else {
            self.activity = None;
        }
        self.approval_scroll = InspectorScroll::default();
        self.approval_content_accessible = true;
        self.revisions.content += 1;
        self.revisions.status += 1;
    }

    fn apply_usage_estimate(
        &mut self,
        run_id: Option<u64>,
        request_id: u64,
        context_tokens: u64,
        context_window_tokens: u64,
    ) {
        if let Some(incoming_run_id) = run_id {
            let stale_terminal = self
                .terminal_tail
                .is_some_and(|terminal| terminal.run_id >= incoming_run_id);
            let older_than_active = self
                .active_run_id
                .is_some_and(|active_run_id| incoming_run_id < active_run_id);
            let older_than_context = self
                .context_run_id
                .is_some_and(|context_run_id| incoming_run_id < context_run_id);
            let stale_request = self.context_run_id == run_id
                && self
                    .context_request_id
                    .is_some_and(|current| request_id < current);
            let conflicting_identity = self.context_run_id == run_id
                && self.context_request_id == Some(request_id)
                && self.context_window_tokens != 0
                && self.context_window_tokens != context_window_tokens;
            if stale_terminal
                || older_than_active
                || older_than_context
                || stale_request
                || conflicting_identity
            {
                return;
            }
        } else if self.context_window_tokens == context_window_tokens
            && (self.request_estimate_open
                || self
                    .context_request_id
                    .is_some_and(|current| request_id <= current))
        {
            // Legacy providerless snapshots may seed the next idle request,
            // but cannot replace an active/newer correlated identity.
            return;
        }
        let same_identity = self.request_estimate_open
            && self.context_run_id == run_id
            && self.context_request_id == Some(request_id)
            && self.context_window_tokens == context_window_tokens;
        self.context_run_id = run_id;
        self.context_request_id = Some(request_id);
        self.context_window_tokens = context_window_tokens;
        if same_identity {
            self.context_tokens = self.context_tokens.max(context_tokens);
            self.request_context_base_tokens = self.request_context_base_tokens.max(context_tokens);
        } else {
            self.context_tokens = context_tokens;
            self.request_context_base_tokens = context_tokens;
            self.request_estimate_open = true;
            self.last_tok_per_sec = None;
            self.last_tok_per_sec_estimated = false;
            self.provider_timings.first_semantic_ms = None;
            if run_id.is_some() {
                self.turns_used = self.turns_used.saturating_add(1);
                self.reset_this_turn_tool_budget();
                self.maybe_warn_turn_budget();
            }
        }
        self.context_exact = false;
        self.stream_output_chars = 0;
        self.request_usage = None;
        self.request_usage_finalized = false;
        self.request_usage_overflowed = false;
        self.revisions.status += 1;
    }

    fn note_request_usage(&mut self, input_tokens: u64, output_tokens: u64, finalized: bool) {
        let (total_input, input_total_overflowed) = self.input_tokens.overflowing_add(input_tokens);
        let (total_output, output_total_overflowed) =
            self.output_tokens.overflowing_add(output_tokens);
        self.input_tokens = if input_total_overflowed {
            u64::MAX
        } else {
            total_input
        };
        self.output_tokens = if output_total_overflowed {
            u64::MAX
        } else {
            total_output
        };
        self.input_tokens_overflowed |= input_total_overflowed;
        self.output_tokens_overflowed |= output_total_overflowed;
        let (request_input, request_output) = self.request_usage.unwrap_or((0, 0));
        let (request_input, input_overflowed) = request_input.overflowing_add(input_tokens);
        let (request_output, output_overflowed) = request_output.overflowing_add(output_tokens);
        self.request_usage_overflowed |= input_overflowed || output_overflowed;
        self.request_usage = Some((
            if input_overflowed {
                u64::MAX
            } else {
                request_input
            },
            if output_overflowed {
                u64::MAX
            } else {
                request_output
            },
        ));
        // Provider normalization emits terminal Usage only for complete
        // accounting (including an additive-zero Anthropic marker).
        self.request_usage_finalized |= finalized;
        self.revisions.status += 1;
    }

    fn project_request_usage(&mut self) {
        if !self.request_usage_finalized {
            return;
        }
        if let Some((input_tokens, output_tokens)) = self.request_usage {
            let (context_tokens, overflowed) = input_tokens.overflowing_add(output_tokens);
            self.request_usage_overflowed |= overflowed;
            self.context_tokens = if overflowed { u64::MAX } else { context_tokens };
            self.request_context_base_tokens = self.context_tokens;
            self.context_exact = false;
            self.stream_output_chars = 0;
            self.revisions.status += 1;
        }
    }

    fn close_request_usage(&mut self, successful: bool) {
        let had_current_request = self.request_estimate_open || self.request_usage.is_some();
        self.project_request_usage();
        if successful && self.request_usage_finalized && !self.request_usage_overflowed {
            self.context_exact = true;
        } else if had_current_request {
            self.context_exact = false;
        }
        self.request_usage = None;
        self.request_usage_finalized = false;
        self.request_usage_overflowed = false;
        self.request_estimate_open = false;
    }

    fn note_stream_output_chars(&mut self, chars: u64) {
        if chars == 0 {
            return;
        }
        self.stream_output_chars = self.stream_output_chars.saturating_add(chars);
        let estimate = self.request_context_base_tokens.saturating_add(
            slim_core::context::estimate_text_tokens_from_chars(self.stream_output_chars),
        );
        if estimate > self.context_tokens || self.context_exact {
            self.context_tokens = self.context_tokens.max(estimate);
            self.context_exact = false;
            self.revisions.status += 1;
        }
    }

    fn recalculate_tok_per_sec(&mut self, provider_latency_ms: u64) {
        self.last_tok_per_sec = None;
        self.last_tok_per_sec_estimated = false;
        self.revisions.status += 1;
        let Some(ms) = self
            .provider_timings
            .first_semantic_ms
            .and_then(|start| provider_latency_ms.checked_sub(start))
            .filter(|ms| *ms > 0)
        else {
            return;
        };
        if self.request_usage_overflowed {
            return;
        }
        let estimated = !self.request_usage_finalized;
        let output_tokens = self
            .request_usage
            .filter(|_| !estimated)
            .map(|(_, out)| out)
            .unwrap_or_else(|| {
                slim_core::context::estimate_text_tokens_from_chars(self.stream_output_chars)
            });
        if output_tokens > 0 {
            let tenths = (u128::from(output_tokens) * 10_000 / u128::from(ms))
                .min(u128::from(u64::MAX)) as u64;
            self.last_tok_per_sec = Some(tenths);
            self.last_tok_per_sec_estimated = estimated;
        }
    }

    fn terminalize_streaming(&mut self, lifecycle: BlockLifecycle) {
        // Lifecycle changes are content changes for the height/selection memos;
        // callers bump too, but the invariant lives here so a future caller
        // cannot forget it.
        self.revisions.content += 1;
        let mut first_dirty: Option<usize> = None;
        for (index, block) in self.blocks.iter_mut().enumerate() {
            if block.lifecycle == BlockLifecycle::Streaming
                && matches!(
                    block.kind(),
                    BlockKind::Assistant(_) | BlockKind::Thinking(_) | BlockKind::Tool(_)
                )
            {
                block.lifecycle = lifecycle;
                if lifecycle != BlockLifecycle::Streaming {
                    block.ended_ms = Some(self.clock.elapsed_ms);
                }
                first_dirty.get_or_insert(index);
            }
        }
        if let Some(index) = first_dirty {
            self.mark_blocks_dirty_from(index);
        }
    }

    fn terminalize_latest_assistant(&mut self, lifecycle: BlockLifecycle) {
        let Some(id) = self.latest_run_assistant.take() else {
            return;
        };
        self.revisions.content += 1;
        if let Some(index) = self.blocks.iter().rposition(|block| {
            block.id == id
                && matches!(
                    block.lifecycle,
                    BlockLifecycle::Streaming | BlockLifecycle::Complete
                )
        }) {
            let block = &mut self.blocks[index];
            block.lifecycle = lifecycle;
            if lifecycle != BlockLifecycle::Streaming {
                block.ended_ms = Some(self.clock.elapsed_ms);
            }
            self.mark_blocks_dirty_from(index);
        }
    }

    /// A lifecycle event that contradicts the transcript (orphan, duplicate or
    /// conflicting identity): ignored, but flagged so the host resyncs.
    fn lifecycle_anomaly(&mut self, message: &str) {
        self.snapshot_resync_needed = true;
        self.push_notification_with_priority(message.into(), NotificationPriority::Error);
        self.revisions.status += 1;
    }

    /// Swaps in a freshly loaded provider catalog while the model overlay keeps
    /// its cursor on the same model.
    fn replace_model_catalog(&mut self, apply: impl FnOnce(&mut Self)) {
        let focused = self.focused_model_target();
        apply(self);
        self.catalog_revision += 1;
        self.restore_model_focus(focused);
        self.revisions.status += 1;
    }

    /// The user asked to cancel this very run (as opposed to it ending by itself).
    fn explicitly_cancelled(&self, run_id: u64) -> bool {
        self.cancellation
            .is_some_and(|cancellation| cancellation.run_id == run_id)
    }

    /// Tail shared by every run terminal: nothing is running anymore. An
    /// explicit cancel also pauses the prompt queue. `thinking_open` is left to
    /// the caller. Call after `finish_execution`, which reads `run_started_ms`.
    fn clear_run_state(&mut self, explicitly_cancelled: bool) {
        self.working = false;
        self.run_started_ms = None;
        self.activity = None;
        self.cancellation = None;
        self.retry = None;
        if explicitly_cancelled {
            self.queue_paused = true;
        }
    }

    fn accept_terminal(&mut self, run_id: u64, lifecycle: BlockLifecycle) -> bool {
        if self.active_run_id.is_some_and(|active| active != run_id) {
            return false;
        }
        if self
            .terminal_tail
            .is_some_and(|terminal| terminal.run_id >= run_id)
        {
            // The first accepted terminal for a run is authoritative. Later
            // equal-ID outcomes are duplicates/conflicts and cannot rewrite it.
            return false;
        }
        self.active_run_id = None;
        self.terminal_tail = Some(TerminalTail { run_id, lifecycle });
        true
    }

    fn terminal_tail_lifecycle(&self) -> Option<BlockLifecycle> {
        self.terminal_tail.map(|terminal| terminal.lifecycle)
    }

    /// New content while the user is pinned away from live edge increments the
    /// unseen counter (spec §13.3).
    fn note_new_content(&mut self) {
        if self.scroll.is_pinned() {
            self.scroll.unseen = self.scroll.unseen.saturating_add(1);
        }
    }

    /// Borrowed view of the provider catalogs backing the model overlay.
    pub fn model_catalogs(&self) -> ModelCatalogs<'_> {
        ModelCatalogs {
            codex: &self.codex_models,
            opencode: &self.open_code_models,
            clinepass: &self.cline_pass_models,
            command_code: &self.command_code_models,
            zen: &self.zen_models,
            open_design: &self.open_design_models,
            devin: &self.devin_models,
            antigravity: &self.antigravity_models,
            qoder: &self.qoder_models,
            vertex: &self.vertex_models,
        }
    }

    fn focused_model_target(&self) -> Option<EffortTarget> {
        let overlay = self.model_overlay.as_ref()?;
        if overlay.selection_lost {
            return None;
        }
        overlay
            .rows(&self.model_catalogs())
            .get(overlay.selected)?
            .choice(&self.model_catalogs())
            .map(|choice| choice.target)
    }

    fn restore_model_focus(&mut self, focused: Option<EffortTarget>) {
        // Field-level borrows: the overlay is mutated while the catalogs are read.
        let catalogs = ModelCatalogs {
            codex: &self.codex_models,
            opencode: &self.open_code_models,
            clinepass: &self.cline_pass_models,
            command_code: &self.command_code_models,
            zen: &self.zen_models,
            open_design: &self.open_design_models,
            devin: &self.devin_models,
            antigravity: &self.antigravity_models,
            qoder: &self.qoder_models,
            vertex: &self.vertex_models,
        };
        let Some(overlay) = self.model_overlay.as_mut() else {
            return;
        };
        let rows = overlay.rows(&catalogs);
        if let Some(target) = focused {
            if let Some(index) = rows.iter().position(|row| {
                row.choice(&catalogs)
                    .is_some_and(|choice| choice.target == target)
            }) {
                overlay.selected = index;
                overlay.selection_lost = false;
            } else {
                overlay.selected = overlay.selected.min(rows.len().saturating_sub(1));
                overlay.selection_lost = true;
            }
        } else {
            overlay.selected = overlay.selected.min(rows.len().saturating_sub(1));
        }
    }

    pub fn apply_event(&mut self, event: UiEvent) {
        if matches!(
            event,
            UiEvent::ToolEnded { .. }
                | UiEvent::ToolStepEnded { .. }
                | UiEvent::WorkspaceChanged { .. }
        ) {
            self.workspace_files_stale = true;
        }
        self.apply_event_inner(event);
        self.sync_awaiting_agent();
    }

    /// Keeps the `● Slim` header under the last prompt while its run is active
    /// and the agent has produced nothing yet. The header then belongs to the
    /// first agent block, which sits in the same row, so nothing jumps. The
    /// scan stops at the first agent output, so it is O(1) mid-turn.
    fn sync_awaiting_agent(&mut self) {
        let mut target = None;
        for (index, block) in self.blocks.iter().enumerate().rev() {
            match block.kind() {
                BlockKind::User(_) => {
                    target = self.working.then_some(index);
                    break;
                }
                BlockKind::Assistant(_) | BlockKind::Thinking(_) | BlockKind::Tool(_) => break,
                _ => {}
            }
        }
        if self.awaiting_agent == target {
            return;
        }
        let mut changed = false;
        let mut min_dirty = usize::MAX;
        if let Some(previous) = self.awaiting_agent.take() {
            if let Some(block) = self.blocks.get_mut(previous) {
                if block.set_awaiting_agent(false) {
                    changed = true;
                    min_dirty = min_dirty.min(previous);
                }
            }
        }
        if let Some(index) = target {
            if self.blocks[index].set_awaiting_agent(true) {
                changed = true;
                min_dirty = min_dirty.min(index);
            }
        }
        self.awaiting_agent = target;
        if changed {
            self.mark_blocks_dirty_from(min_dirty);
            self.revisions.content += 1;
        }
    }

    /// Remembers a submitted prompt for Up/Down recall. Consecutive repeats
    /// collapse; the history keeps the newest [`MAX_PROMPT_HISTORY`].
    pub(crate) fn remember_prompt(&mut self, prompt: &str) {
        let prompt = prompt.trim();
        if prompt.is_empty() {
            return;
        }
        self.history_cursor = None;
        self.history_stash.clear();
        if self
            .prompt_history
            .back()
            .is_some_and(|last| last == prompt)
        {
            return;
        }
        if self.prompt_history.len() == MAX_PROMPT_HISTORY {
            self.prompt_history.pop_front();
        }
        self.prompt_history.push_back(prompt.to_owned());
    }

    /// Whether Up/Down recall prompts instead of scrolling: while a recalled
    /// prompt is untouched in the composer, in both directions; and to start,
    /// on `Up` with an empty composer at the live edge.
    /// Re-derives `@` completion from the composer after a draft edit. The
    /// ranked list is reused while the token text is unchanged (cursor moves).
    pub(crate) fn sync_mention_suggestions(&mut self) {
        self.derive_mention_suggestions(false);
    }

    fn derive_mention_suggestions(&mut self, force: bool) {
        if self.pending_interaction().is_some() {
            self.mention_suggestions = None;
            return;
        }
        let Some((start, end, query)) = self.composer.token_at_cursor('@') else {
            self.mention_suggestions = None;
            return;
        };
        if (!self.workspace_files_loaded || self.workspace_files_stale)
            && self.workspace_files_request.is_none()
        {
            self.wants_workspace_files = true;
        }
        let previous = self.mention_suggestions.take();
        let (matches, selected) = match previous {
            Some(previous) if !force && previous.query == query => {
                (previous.matches, previous.selected)
            }
            _ => (crate::mention::rank(&self.workspace_files, &query), 0),
        };
        // Once the list is known, no candidate means nothing to offer; while
        // it loads the popup stays open with a placeholder row.
        if self.workspace_files_loaded && matches.is_empty() {
            return;
        }
        self.mention_suggestions = Some(MentionSuggestions {
            query,
            selected: selected.min(matches.len().saturating_sub(1)),
            start,
            end,
            matches,
        });
    }

    /// Opens the `/resume` or `/rewind` list and returns the command that
    /// fills it. `None` when request ids are exhausted.
    pub(crate) fn open_session_picker(
        &mut self,
        kind: crate::session_picker::PickerKind,
    ) -> Option<UiCommand> {
        use crate::session_picker::PickerKind;
        let request_id = self.next_session_request_id;
        self.next_session_request_id = request_id.checked_add(1)?;
        self.session_picker = Some(crate::session_picker::SessionPicker::new(kind, request_id));
        self.slash_suggestions = None;
        self.mention_suggestions = None;
        self.revisions.focus += 1;
        Some(match kind {
            PickerKind::Resume => UiCommand::ListSessions { request_id },
            PickerKind::Rewind => UiCommand::ListTurns { request_id },
        })
    }

    /// Marks a `!command` as running and returns its request id.
    pub(crate) fn begin_user_shell(&mut self) -> Option<u64> {
        let request_id = self.next_user_shell_id;
        self.next_user_shell_id = request_id.checked_add(1)?;
        self.user_shell = Some(request_id);
        Some(request_id)
    }

    /// Command that fetches the workspace file list, when the popup asked for it.
    pub(crate) fn take_workspace_files_request(&mut self) -> Option<UiCommand> {
        if !std::mem::take(&mut self.wants_workspace_files) {
            return None;
        }
        let request_id = self.next_workspace_files_request;
        self.next_workspace_files_request = request_id.wrapping_add(1).max(1);
        self.workspace_files_request = Some(request_id);
        self.workspace_files_stale = false;
        Some(UiCommand::RequestWorkspaceFiles { request_id })
    }

    pub fn history_recall_applies(&self, older: bool) -> bool {
        if self.recalling_prompt() {
            return true;
        }
        older
            && !self.prompt_history.is_empty()
            && self.composer.is_empty()
            && self.scroll.is_live_edge()
    }

    fn recalling_prompt(&self) -> bool {
        self.history_cursor.is_some() && self.composer.revision() == self.history_revision
    }

    /// Puts an older (`Up`) or newer (`Down`) prompt in the composer. Passing
    /// the newest one restores the draft that was being typed.
    pub(crate) fn recall_prompt(&mut self, older: bool) -> bool {
        let len = self.prompt_history.len();
        if len == 0 {
            return false;
        }
        let current = self
            .recalling_prompt()
            .then_some(self.history_cursor)
            .flatten();
        let target = match (current, older) {
            (None, true) => {
                self.history_stash = self.composer.payload();
                Some(0)
            }
            (Some(index), true) => Some((index + 1).min(len - 1)),
            (Some(0), false) => None,
            (Some(index), false) => Some(index - 1),
            (None, false) => return false,
        };
        let text = match target {
            Some(index) => self.prompt_history[len - 1 - index].clone(),
            None => std::mem::take(&mut self.history_stash),
        };
        self.composer.clear();
        self.composer.insert_text(text);
        self.history_cursor = target;
        self.history_revision = self.composer.revision();
        self.slash_suggestions = None;
        self.mention_suggestions = None;
        self.revisions.content += 1;
        true
    }

    pub fn running_jobs(&self) -> usize {
        self.jobs
            .iter()
            .filter(|j| matches!(j.state.as_str(), "running" | "interrupting" | "cancelling"))
            .count()
    }

    fn apply_event_inner(&mut self, event: UiEvent) {
        match event {
            UiEvent::JobsChanged { jobs } => {
                let selected = self
                    .jobs_overlay
                    .as_ref()
                    .and_then(|o| self.jobs.get(o.selected))
                    .map(|j| j.id.clone());
                self.jobs = jobs;
                if let Some(overlay) = &mut self.jobs_overlay {
                    let found = selected.and_then(|id| self.jobs.iter().position(|j| j.id == id));
                    if found.is_none() {
                        *overlay = JobsOverlay::default();
                    }
                    overlay.selected = found.unwrap_or(0).min(self.jobs.len().saturating_sub(1));
                }
                self.revisions.status += 1;
            }
            UiEvent::JobOutput {
                id,
                offset,
                before,
                output,
            } => {
                if let Some(overlay) = &mut self.jobs_overlay {
                    if overlay.detail
                        && overlay.requested == (offset, before)
                        && self.jobs.get(overlay.selected).is_some_and(|j| j.id == id)
                    {
                        overlay.output = output.text;
                        overlay.page_start = output.start_offset;
                        overlay.next_offset = output.next_offset;
                        overlay.truncated = output.next_offset < output.output_bytes;
                        self.revisions.status += 1;
                    }
                }
            }
            UiEvent::SessionSnapshot {
                session_id,
                cwd,
                skill_names,
            } => self.apply_snapshot(session_id, cwd, skill_names),
            UiEvent::SessionRestored {
                session_id,
                cwd,
                messages,
                skill_names,
            } => self.restore_session(Some(session_id), cwd, messages, skill_names),
            UiEvent::SessionCleared { cwd, skill_names } => {
                self.restore_session(None, cwd, Vec::new(), skill_names);
            }
            UiEvent::WorkspaceChanged { cwd, skill_names } => {
                self.set_workspace(cwd, skill_names);
                self.revisions.status += 1;
            }
            UiEvent::AttachmentsChanged { labels } => {
                self.attachment_labels = labels;
                self.revisions.content += 1;
            }
            UiEvent::PromptPreparationCancelled { admission } => {
                self.finish_prompt_preparation(admission, None);
            }
            UiEvent::PromptPreparationFailed { admission, message } => {
                self.finish_prompt_preparation(admission, Some(message));
            }
            UiEvent::PromptPreparationHandled {
                admission,
                restore_draft,
            } => {
                if self
                    .cancelling_preparation
                    .as_ref()
                    .is_some_and(|preparation| preparation.admission == admission)
                {
                    self.finish_prompt_preparation(admission, None);
                } else if self
                    .prompt_preparation
                    .as_ref()
                    .is_some_and(|preparation| preparation.admission == admission)
                {
                    self.prompt_preparation = None;
                    self.activity = None;
                    self.activity_timeline.clear();
                    if let Some(text) = restore_draft.filter(|_| self.composer.is_empty()) {
                        self.composer.insert_text(text);
                        self.revisions.content += 1;
                    }
                    self.revisions.status += 1;
                }
            }
            UiEvent::PromptRunStarted {
                admission,
                run_id,
                max_mutating_tool_calls,
                max_read_tool_calls,
                max_turns,
            } => {
                let cancelled = self
                    .cancelling_preparation
                    .as_ref()
                    .is_some_and(|preparation| preparation.admission == admission);
                let active = self
                    .prompt_preparation
                    .as_ref()
                    .is_some_and(|preparation| preparation.admission == admission);
                if active || cancelled {
                    self.prompt_preparation = None;
                    self.cancelling_preparation = None;
                    self.active_prompt_admission = Some(admission);
                    if cancelled {
                        self.queue_paused = true;
                        self.cancel_run_after_prompt_start = Some(run_id);
                    }
                    self.apply_event(UiEvent::RunStarted {
                        run_id,
                        max_mutating_tool_calls,
                        max_read_tool_calls,
                        max_turns,
                    });
                } else if self
                    .terminal_tail
                    .is_some_and(|terminal| terminal.run_id >= run_id)
                {
                    // An expedited correlated terminal may overtake this start
                    // on the control lane. Reuse the run tombstone so the late
                    // start cannot reopen the completed run.
                    self.apply_event(UiEvent::RunStarted {
                        run_id,
                        max_mutating_tool_calls,
                        max_read_tool_calls,
                        max_turns,
                    });
                }
            }
            UiEvent::PromptRunCompleted { admission, run_id } => {
                if self.accept_prompt_run_terminal(admission, run_id) {
                    self.apply_event(UiEvent::RunCompleted { run_id });
                }
            }
            UiEvent::PromptRunStopped {
                admission,
                run_id,
                message,
            } => {
                if self.accept_prompt_run_terminal(admission, run_id) {
                    self.apply_event(UiEvent::RunStopped { run_id, message });
                }
            }
            UiEvent::PromptRunCancelled { admission, run_id } => {
                if self.accept_prompt_run_terminal(admission, run_id) {
                    self.apply_event(UiEvent::RunCancelled { run_id });
                }
            }
            UiEvent::PromptRunFailed {
                admission,
                run_id,
                message,
            } => {
                if let Some(run_id) = run_id {
                    if self.accept_prompt_run_terminal(admission, run_id) {
                        self.apply_event(UiEvent::RunFailed {
                            run_id: Some(run_id),
                            message,
                        });
                    }
                } else {
                    self.finish_prompt_preparation(admission, Some(message));
                }
            }
            UiEvent::RunStarted {
                run_id,
                max_mutating_tool_calls,
                max_read_tool_calls,
                max_turns,
            } => {
                if self
                    .terminal_tail
                    .is_some_and(|terminal| terminal.run_id >= run_id)
                {
                    // This start was already overtaken by its expedited
                    // terminal, or is older than the latest terminal. Preserve
                    // the newest truthful tail outcome.
                } else {
                    // A genuine new run is an output boundary even if an
                    // upstream terminal was lost.
                    self.terminalize_streaming(BlockLifecycle::Cancelled);
                    self.terminal_tail = None;
                    self.thinking_open = false;
                    self.active_run_id = Some(run_id);
                    self.latest_run_assistant = None;
                    self.working = true;
                    self.run_started_ms = Some(self.clock.elapsed_ms);
                    self.activity = None;
                    self.activity_timeline.clear();
                    self.last_provider_content_ms = None;
                    self.last_tool_progress_ms = None;
                    self.retry = None;
                    self.cancellation = None;
                    self.reasoning_classification = None;
                    self.admitted_tool_calls.clear();
                    self.last_tok_per_sec = None;
                    self.last_tok_per_sec_estimated = false;
                    self.max_mutating_tool_calls = max_mutating_tool_calls;
                    self.max_read_tool_calls = max_read_tool_calls;
                    self.max_turns = max_turns;
                    // ContextSnapshot owns request-accounting reset and may
                    // arrive on control before this ordered RunStarted. Only
                    // clear stale accounting when no fresh snapshot is open.
                    let stale_other_run = self
                        .context_run_id
                        .is_some_and(|context_run_id| context_run_id != run_id)
                        && !self.context_exact;
                    if stale_other_run {
                        self.context_tokens = 0;
                        self.context_window_tokens = 0;
                        self.request_context_base_tokens = 0;
                        self.context_run_id = None;
                        self.context_request_id = None;
                        self.request_estimate_open = false;
                    }
                    let fresh_snapshot = self.request_estimate_open
                        && self
                            .context_run_id
                            .is_none_or(|context_run_id| context_run_id == run_id);
                    if !fresh_snapshot {
                        self.stream_output_chars = 0;
                        self.request_usage = None;
                        self.request_usage_finalized = false;
                        self.request_usage_overflowed = false;
                        self.request_estimate_open = false;
                        self.turns_used = 0;
                        self.turn_budget_warned = false;
                        self.reset_this_turn_tool_budget();
                    }
                    self.revisions.status += 1;
                }
            }
            UiEvent::RunCompleted { run_id } => {
                if self.accept_terminal(run_id, BlockLifecycle::Complete) {
                    let explicitly_cancelled = self.explicitly_cancelled(run_id);
                    self.terminalize_streaming(BlockLifecycle::Complete);
                    self.latest_run_assistant = None;
                    self.close_request_usage(true);
                    let pending = self.pending_todo_count();
                    self.finish_execution(run_id, RunOutcomeKind::Completed, pending);
                    self.append_turn_receipt(crate::receipt::ReceiptOutcome::Completed);
                    self.fold_turn_work(
                        self.blocks
                            .iter()
                            .rposition(|block| matches!(block.kind(), BlockKind::User(_))),
                    );
                    if pending > 0 {
                        let id = self.fresh_id("pending-tasks");
                        let pushed_index = self.blocks.len();
                        self.blocks.push(Block::new(
                            id,
                            BlockKind::System(format!(
                                "Execução encerrada; {pending} tarefa(s) registrada(s) continuam pendentes."
                            )),
                            BlockLifecycle::Complete,
                        ));
                        self.mark_blocks_dirty_from(pushed_index);
                        self.note_new_content();
                    }
                    self.thinking_open = false;
                    self.clear_run_state(explicitly_cancelled);
                    self.request_estimate_open = false;
                    self.revisions.content += 1;
                    self.revisions.status += 1;
                }
            }
            UiEvent::RunStopped { run_id, message } => {
                if self.accept_terminal(run_id, BlockLifecycle::Cancelled) {
                    let explicitly_cancelled = self.explicitly_cancelled(run_id);
                    self.terminalize_streaming(BlockLifecycle::Cancelled);
                    self.terminalize_latest_assistant(BlockLifecycle::Cancelled);
                    self.close_request_usage(false);
                    let pending_count = self.pending_todo_count();
                    self.finish_execution(run_id, RunOutcomeKind::Interrupted, pending_count);
                    self.thinking_open = false;
                    self.clear_run_state(explicitly_cancelled);
                    self.request_estimate_open = false;
                    let id = self.fresh_id("stop");
                    let mut block =
                        Block::new(id, BlockKind::System(message), BlockLifecycle::Complete);
                    block.fold = FoldState::Collapsed;
                    let pushed_index = self.blocks.len();
                    self.blocks.push(block);
                    self.mark_blocks_dirty_from(pushed_index);
                    self.note_new_content();
                    self.append_turn_receipt(crate::receipt::ReceiptOutcome::Interrupted);
                    self.turns_used = 0;
                    self.turn_budget_warned = false;
                    self.reset_this_turn_tool_budget();
                    self.revisions.content += 1;
                    self.revisions.status += 1;
                }
            }
            UiEvent::RunCancelled { run_id } => {
                if self.accept_terminal(run_id, BlockLifecycle::Cancelled) {
                    let explicitly_cancelled = self.explicitly_cancelled(run_id);
                    let pending_count = self.pending_todo_count();
                    self.terminalize_streaming(BlockLifecycle::Cancelled);
                    self.terminalize_latest_assistant(BlockLifecycle::Cancelled);
                    self.close_request_usage(false);
                    self.finish_execution(run_id, RunOutcomeKind::Interrupted, pending_count);
                    self.append_turn_receipt(crate::receipt::ReceiptOutcome::Interrupted);
                    self.thinking_open = false;
                    self.clear_run_state(explicitly_cancelled);
                    self.push_notification("Execução cancelada".into());
                    self.revisions.content += 1;
                    self.revisions.status += 1;
                }
            }
            UiEvent::RunFailed { run_id, message } => {
                let terminal_run_id = run_id.or(self.active_run_id);
                let accepted = terminal_run_id
                    .is_none_or(|run_id| self.accept_terminal(run_id, BlockLifecycle::Failed));
                if accepted {
                    let explicitly_cancelled =
                        terminal_run_id.is_some_and(|run_id| self.explicitly_cancelled(run_id));
                    self.terminalize_streaming(BlockLifecycle::Failed);
                    self.terminalize_latest_assistant(BlockLifecycle::Failed);
                    self.close_request_usage(false);
                    if let Some(run_id) = terminal_run_id {
                        let pending_count = self.pending_todo_count();
                        self.finish_execution(run_id, RunOutcomeKind::Failed, pending_count);
                    }
                    self.thinking_open = false;
                    self.clear_run_state(explicitly_cancelled);
                    let id = self.fresh_id("error");
                    let failure_message = if terminal_run_id.is_some() {
                        format_run_failure_message(&message)
                    } else {
                        message
                    };
                    let pushed_index = self.blocks.len();
                    self.blocks.push(Block::new(
                        id,
                        BlockKind::Error(failure_message),
                        BlockLifecycle::Failed,
                    ));
                    self.mark_blocks_dirty_from(pushed_index);
                    self.note_new_content();
                    self.revisions.content += 1;
                    self.revisions.status += 1;
                }
            }
            UiEvent::UserMessageAdded { text } => {
                let id = self.fresh_id("user");
                let mut block = Block::new(id, BlockKind::User(text), BlockLifecycle::Complete);
                block.started_ms = Some(self.clock.elapsed_ms);
                if self
                    .blocks
                    .iter()
                    .any(|existing| matches!(existing.kind(), BlockKind::User(_)))
                {
                    block.set_turn_boundary_before(true);
                }
                let prompt_id = block.id.clone();
                let pushed_index = self.blocks.len();
                self.blocks.push(block);
                self.note_block_inserted(pushed_index);
                self.mark_blocks_dirty_from(pushed_index);
                self.note_new_content();
                if self.scroll.is_live_edge() {
                    self.scroll.mode = FollowMode::LiveEdge {
                        prompt_id: Some(prompt_id),
                    };
                }
                self.revisions.content += 1;
            }
            UiEvent::RestoreDraft { text } => {
                if self.composer.is_empty() {
                    self.composer.insert_text(text);
                    self.revisions.content += 1;
                }
            }
            UiEvent::AssistantDelta { text } => {
                let output_chars = text.chars().count() as u64;
                // RunStarted is the authority for working state; buffered
                // deltas after a terminal preserve its truthful outcome without
                // reviving activity or a streaming lifecycle.
                let terminal_tail = self.terminal_tail_lifecycle();
                if terminal_tail.is_none() {
                    if !text.is_empty() {
                        self.last_provider_content_ms = Some(self.clock.elapsed_ms);
                        self.retry = None;
                    }
                    // The streaming redactor may retain a possible secret
                    // prefix until the provider closes the turn. If a tool has
                    // already been announced, that safe tail still belongs to
                    // the current assistant block and must not bounce the
                    // activity back from "Preparing tool" to "Responding".
                    let preparing_tool = matches!(
                        self.activity.as_ref().map(|activity| &activity.phase),
                        Some(ActivityPhase::PreparingTool(_) | ActivityPhase::QueuedTool(_))
                    ) || matches!(
                        self.activity.as_ref().map(|activity| &activity.phase),
                        Some(ActivityPhase::External(label))
                            if label == "Preparing tool" || label.starts_with("Preparing tool ·")
                    );
                    if !preparing_tool {
                        self.transition_activity(ActivityPhase::Responding);
                    }
                    self.note_stream_output_chars(output_chars);
                }
                let lifecycle = terminal_tail.unwrap_or(BlockLifecycle::Streaming);
                if let Some(block) = self.blocks.last_mut().filter(|block| {
                    (block.lifecycle == BlockLifecycle::Streaming
                        || terminal_tail == Some(block.lifecycle))
                        && matches!(block.kind(), BlockKind::Assistant(_))
                }) {
                    block.append_text(&text);
                    block.lifecycle = lifecycle;
                    if lifecycle != BlockLifecycle::Streaming {
                        block.ended_ms = Some(self.clock.elapsed_ms);
                    }
                    let dirty_index = self.blocks.len() - 1;
                    self.mark_blocks_dirty_from(dirty_index);
                } else {
                    let id = self.fresh_id("assistant");
                    let mut block = Block::new(id, BlockKind::Assistant(text), lifecycle);
                    if lifecycle == BlockLifecycle::Streaming {
                        block.started_ms = Some(self.clock.elapsed_ms);
                    } else {
                        block.ended_ms = Some(self.clock.elapsed_ms);
                    }
                    let pushed_index = self.blocks.len();
                    self.blocks.push(block);
                    self.mark_blocks_dirty_from(pushed_index);
                }
                self.latest_run_assistant = self.blocks.last().map(|block| block.id.clone());
                self.note_new_content();
                self.revisions.content += 1;
            }
            UiEvent::AssistantEnded => {
                // The provider's accounting fence precedes the run outcome.
                // Project the actual count as approximate now; only
                // RunCompleted may promote it to exact.
                self.project_request_usage();
                self.request_estimate_open = false;
                if let Some(index) = self.blocks.iter().rposition(|block| {
                    block.lifecycle == BlockLifecycle::Streaming
                        && matches!(block.kind(), BlockKind::Assistant(_))
                }) {
                    let block = &mut self.blocks[index];
                    block.lifecycle = BlockLifecycle::Complete;
                    block.ended_ms = Some(self.clock.elapsed_ms);
                    self.mark_blocks_dirty_from(index);
                }
                self.revisions.content += 1;
            }
            UiEvent::ThinkingStarted => {
                if self.terminal_tail.is_none() {
                    self.thinking_open = true;
                    self.transition_activity(ActivityPhase::Thinking);
                    let started_ms = self
                        .activity
                        .as_ref()
                        .map(|activity| activity.started_ms)
                        .unwrap_or(self.clock.elapsed_ms);
                    if let Some(block) = self.blocks.iter_mut().rev().find(|block| {
                        block.lifecycle == BlockLifecycle::Streaming
                            && matches!(block.kind(), BlockKind::Thinking(_))
                    }) {
                        block.started_ms.get_or_insert(started_ms);
                    }
                }
            }
            UiEvent::ThinkingDelta { text } => {
                if text.trim().is_empty() {
                    let terminal_tail = self.terminal_tail_lifecycle();
                    let would_append = self.blocks.last().is_some_and(|block| {
                        (block.lifecycle == BlockLifecycle::Streaming
                            || terminal_tail == Some(block.lifecycle))
                            && matches!(block.kind(), BlockKind::Thinking(_))
                    });
                    if !would_append {
                        return;
                    }
                }
                let output_chars = text.chars().count() as u64;
                let terminal_tail = self.terminal_tail_lifecycle();
                let classification = self.reasoning_classification;
                if terminal_tail.is_none() && !self.thinking_open {
                    if !self.snapshot_resync_needed {
                        self.snapshot_resync_needed = true;
                        let message =
                            "Lacuna no fluxo de raciocínio: o delta chegou antes do início; é necessária a ressincronização do snapshot";
                        let id = self.fresh_id("reasoning-gap");
                        let pushed_index = self.blocks.len();
                        self.blocks.push(Block::new(
                            id,
                            BlockKind::Error(message.into()),
                            BlockLifecycle::Failed,
                        ));
                        self.mark_blocks_dirty_from(pushed_index);
                        self.push_notification_with_priority(
                            message.into(),
                            NotificationPriority::Error,
                        );
                        self.note_new_content();
                        self.revisions.content += 1;
                        self.revisions.status += 1;
                    }
                    return;
                }
                if terminal_tail.is_none() {
                    if !text.is_empty() {
                        self.last_provider_content_ms = Some(self.clock.elapsed_ms);
                        self.retry = None;
                    }
                    self.transition_activity(ActivityPhase::Thinking);
                    self.note_stream_output_chars(output_chars);
                }
                let lifecycle = terminal_tail.unwrap_or(BlockLifecycle::Streaming);
                let thinking_started_ms = self
                    .activity
                    .as_ref()
                    .filter(|activity| activity.phase == ActivityPhase::Thinking)
                    .map(|activity| activity.started_ms)
                    .unwrap_or(self.clock.elapsed_ms);
                if let Some(block) = self.blocks.last_mut().filter(|block| {
                    (block.lifecycle == BlockLifecycle::Streaming
                        || terminal_tail == Some(block.lifecycle))
                        && matches!(block.kind(), BlockKind::Thinking(_))
                }) {
                    block.append_text(&text);
                    block.lifecycle = lifecycle;
                    if lifecycle == BlockLifecycle::Streaming {
                        block.started_ms.get_or_insert(thinking_started_ms);
                    } else {
                        block.ended_ms = Some(self.clock.elapsed_ms);
                    }
                    if block.reasoning_classification.is_none() {
                        block.reasoning_classification = classification;
                    }
                    let dirty_index = self.blocks.len() - 1;
                    self.mark_blocks_dirty_from(dirty_index);
                } else {
                    let mut block = Block::new(
                        self.fresh_id("thinking"),
                        BlockKind::Thinking(text),
                        lifecycle,
                    );
                    block.fold = FoldState::Collapsed;
                    if lifecycle == BlockLifecycle::Streaming {
                        block.started_ms = Some(thinking_started_ms);
                    } else {
                        block.ended_ms = Some(self.clock.elapsed_ms);
                    }
                    block.reasoning_classification = classification;
                    let pushed_index = self.blocks.len();
                    self.blocks.push(block);
                    self.mark_blocks_dirty_from(pushed_index);
                }
                self.note_new_content();
                self.revisions.content += 1;
            }
            UiEvent::ThinkingClassificationChanged { classification } => {
                self.reasoning_classification = Some(classification);
                if let Some(index) = self.blocks.iter().rposition(|block| {
                    block.lifecycle == BlockLifecycle::Streaming
                        && matches!(block.kind(), BlockKind::Thinking(_))
                }) {
                    self.blocks[index].reasoning_classification = Some(classification);
                    self.mark_blocks_dirty_from(index);
                }
                self.revisions.content += 1;
                self.revisions.status += 1;
            }
            UiEvent::ThinkingEnded => {
                let lifecycle_was_open = std::mem::take(&mut self.thinking_open);
                if let Some(index) = self.blocks.iter().rposition(|block| {
                    block.lifecycle == BlockLifecycle::Streaming
                        && matches!(block.kind(), BlockKind::Thinking(_))
                }) {
                    let block = &mut self.blocks[index];
                    block.lifecycle = BlockLifecycle::Complete;
                    block.ended_ms = Some(self.clock.elapsed_ms);
                    self.mark_blocks_dirty_from(index);
                }
                let before_len = self.blocks.len();
                self.blocks.retain(|block| {
                    if let BlockKind::Thinking(text) = block.kind() {
                        !text.trim().is_empty()
                    } else {
                        true
                    }
                });
                if self.blocks.len() != before_len {
                    self.recompute_active_turn_start();
                    self.mark_blocks_removed();
                }
                let was_thinking = matches!(
                    self.activity.as_ref().map(|activity| &activity.phase),
                    Some(ActivityPhase::Thinking)
                );
                if lifecycle_was_open
                    && was_thinking
                    && self.working
                    && self.terminal_tail.is_none()
                {
                    self.transition_activity(ActivityPhase::AwaitingProvider);
                }
                self.revisions.content += 1;
            }
            UiEvent::UsageEstimate {
                request_id,
                context_tokens,
                context_window_tokens,
            } => self.apply_usage_estimate(None, request_id, context_tokens, context_window_tokens),
            UiEvent::UsageEstimateForRun {
                run_id,
                request_id,
                context_tokens,
                context_window_tokens,
            } => self.apply_usage_estimate(
                Some(run_id),
                request_id,
                context_tokens,
                context_window_tokens,
            ),
            UiEvent::UsagePartial {
                input_tokens,
                output_tokens,
            } => self.note_request_usage(input_tokens, output_tokens, false),
            UiEvent::Usage {
                input_tokens,
                output_tokens,
            } => self.note_request_usage(input_tokens, output_tokens, true),
            UiEvent::UsageBreakdown {
                cache_read_tokens,
                cache_write_tokens,
                ..
            } => {
                self.cache_read_tokens = self.cache_read_tokens.saturating_add(cache_read_tokens);
                self.cache_write_tokens =
                    self.cache_write_tokens.saturating_add(cache_write_tokens);
                self.revisions.status += 1;
            }
            UiEvent::ContextUsage {
                used_tokens,
                window_tokens,
            } => {
                if used_tokens > 0 {
                    self.context_tokens = used_tokens;
                    self.request_context_base_tokens = used_tokens;
                    self.context_exact = true;
                    if let Some(window) = window_tokens.filter(|&w| w > 0) {
                        if self.context_window_tokens == 0 {
                            self.context_window_tokens = window;
                        }
                    }
                    self.revisions.status += 1;
                }
            }
            UiEvent::CumulativeUsage {
                uncached_input_tokens,
                cache_read_tokens,
                cache_write_tokens,
                output_tokens,
                ..
            } => {
                let total_in = uncached_input_tokens
                    .saturating_add(cache_read_tokens)
                    .saturating_add(cache_write_tokens);
                let (next_in, in_ovf) = self.input_tokens.overflowing_add(total_in);
                let (next_out, out_ovf) = self.output_tokens.overflowing_add(output_tokens);
                self.input_tokens = if in_ovf { u64::MAX } else { next_in };
                self.output_tokens = if out_ovf { u64::MAX } else { next_out };
                self.input_tokens_overflowed |= in_ovf;
                self.output_tokens_overflowed |= out_ovf;
                self.cache_read_tokens = self.cache_read_tokens.saturating_add(cache_read_tokens);
                self.cache_write_tokens =
                    self.cache_write_tokens.saturating_add(cache_write_tokens);
                self.revisions.status += 1;
            }
            UiEvent::RequestCompleted {
                provider_latency_ms,
            } => self.recalculate_tok_per_sec(provider_latency_ms),
            UiEvent::ModeChanged { mode } => {
                if self.mode != mode {
                    self.mode = mode;
                    self.confirmed_setting = Some((ConfirmedSetting::Mode, self.clock.elapsed_ms));
                }
                self.revisions.status += 1;
            }
            UiEvent::ModelChanged { model } => {
                if self.model != model {
                    self.model = model;
                    self.confirmed_setting = Some((ConfirmedSetting::Model, self.clock.elapsed_ms));
                }
                self.model_overlay = None;
                self.revisions.status += 1;
            }
            UiEvent::CodexCatalogLoaded { models, source } => {
                self.replace_model_catalog(|state| {
                    state.codex_models = models;
                    state.codex_catalog_source = Some(source);
                });
            }
            UiEvent::OpenCodeCatalogLoaded { models, source } => {
                self.replace_model_catalog(|state| {
                    state.open_code_models = models;
                    state.open_code_catalog_source = Some(source);
                });
            }
            UiEvent::ClinePassCatalogLoaded { models, source } => {
                self.replace_model_catalog(|state| {
                    state.cline_pass_models = models;
                    state.cline_pass_catalog_source = Some(source);
                });
            }
            UiEvent::CommandCodeCatalogLoaded { models, source } => {
                self.replace_model_catalog(|state| {
                    state.command_code_models = models;
                    state.command_code_catalog_source = Some(source);
                });
            }
            UiEvent::OpenDesignCatalogLoaded { models, source } => {
                self.replace_model_catalog(|state| {
                    state.open_design_models = models;
                    state.open_design_catalog_source = Some(source);
                });
            }
            UiEvent::DevinCatalogLoaded { models, source } => {
                self.replace_model_catalog(|state| {
                    state.devin_models = models;
                    state.devin_catalog_source = Some(source);
                });
            }
            UiEvent::AntigravityCatalogLoaded { models, source } => {
                self.replace_model_catalog(|state| {
                    state.antigravity_models = models;
                    state.antigravity_catalog_source = Some(source);
                });
            }
            UiEvent::QoderCatalogLoaded { models, source } => {
                self.replace_model_catalog(|state| {
                    state.qoder_models = models;
                    state.qoder_catalog_source = Some(source);
                });
            }
            UiEvent::VertexCatalogLoaded { models, source } => {
                self.replace_model_catalog(|state| {
                    state.vertex_models = models;
                    state.vertex_catalog_source = Some(source);
                });
            }
            UiEvent::ZenCatalogLoaded { models, source } => {
                self.replace_model_catalog(|state| {
                    state.zen_models = models;
                    state.zen_catalog_source = Some(source);
                });
            }
            UiEvent::McpServersChanged { servers } => {
                // Snapshots can reorder or drop entries (a server removed via
                // config or /mcp remove): keep the cursor on the same server
                // by name, not on the same numeric index.
                let selected_name = self.mcp_overlay.as_ref().and_then(|overlay| {
                    self.mcp_servers
                        .get(overlay.selected)
                        .map(|server| server.name.clone())
                });
                self.mcp_servers = servers;
                self.mcp_revision += 1;
                if let Some(overlay) = self.mcp_overlay.as_mut() {
                    overlay.selected = selected_name
                        .and_then(|name| {
                            self.mcp_servers
                                .iter()
                                .position(|server| server.name == name)
                        })
                        .unwrap_or_else(|| {
                            overlay
                                .selected
                                .min(self.mcp_servers.len().saturating_sub(1))
                        });
                    if let Some(confirm) = overlay.confirm.as_ref() {
                        if !self
                            .mcp_servers
                            .iter()
                            .any(|server| server.name == confirm.name())
                        {
                            overlay.confirm = None;
                        }
                    }
                }
                self.revisions.status += 1;
            }
            UiEvent::CodexSpeedChanged { fast } => {
                self.codex_fast = fast;
                self.revisions.status += 1;
            }
            UiEvent::EffortChanged { effort } => {
                if self.effort != effort {
                    self.effort = effort;
                    self.confirmed_setting =
                        Some((ConfirmedSetting::Effort, self.clock.elapsed_ms));
                }
                self.effort_overlay = None;
                self.revisions.status += 1;
            }
            UiEvent::AuthStateChanged {
                provider,
                authenticated,
            } => {
                self.auth_provider = provider;
                self.authenticated = authenticated;
                if authenticated {
                    self.login_overlay = None;
                    self.dismiss_no_provider_notifications();
                } else {
                    self.dismiss_notifications_starting_with("Connected:");
                }
                self.revisions.status += 1;
            }
            UiEvent::LoginProgress { message } => {
                if let Some(overlay) = self.login_overlay.as_mut() {
                    overlay.in_progress = true;
                    overlay.progress = Some(message);
                }
                self.revisions.status += 1;
            }
            UiEvent::LoginFailed { message } => {
                // G251: a terminal failure must release the overlay — input
                // stays blocked while `in_progress`, so leaving it set would
                // freeze the login dialog on the error message.
                if let Some(overlay) = self.login_overlay.as_mut() {
                    overlay.in_progress = false;
                    overlay.progress = Some(message);
                    if matches!(overlay.stage, LoginStage::ManualCode(_)) {
                        overlay.stage = LoginStage::Providers;
                        overlay.auth_url = None;
                        overlay.user_code = None;
                    }
                }
                self.revisions.status += 1;
            }
            UiEvent::LoginUrl { url, user_code } => {
                if let Some(overlay) = self.login_overlay.as_mut() {
                    if user_code
                        .as_ref()
                        .is_some_and(|code| code.expose() == "__MANUAL_CODE__")
                    {
                        overlay.in_progress = false;
                        overlay.auth_url = Some(url);
                        overlay.user_code = None;
                        overlay.stage = LoginStage::ManualCode(SensitiveText::default());
                        overlay.progress = Some(
                            "Navegador aberto. Cole o código ou URL de callback e pressione Enter."
                                .into(),
                        );
                    } else {
                        overlay.in_progress = true;
                        overlay.auth_url = Some(url);
                        overlay.user_code = user_code;
                    }
                }
                self.revisions.status += 1;
            }
            UiEvent::ToolStarted {
                batch_id,
                call_id,
                name,
                arguments_summary,
            } => {
                self.admitted_tool_calls
                    .retain(|(active_batch, active_call, _)| {
                        active_batch != &batch_id || active_call != &call_id
                    });
                if tool_block_mut(&mut self.blocks, &batch_id, &call_id).is_some() {
                    self.lifecycle_anomaly(
                        "Identidade duplicada do ciclo de vida da ferramenta ignorada",
                    );
                    return;
                }
                let id = self.fresh_id("tool");
                let lifecycle = self
                    .terminal_tail_lifecycle()
                    .unwrap_or(BlockLifecycle::Streaming);
                let mut block = Block::new(
                    id,
                    BlockKind::Tool(ToolState {
                        historical: false,
                        batch_id,
                        call_id,
                        name,
                        arguments_summary,
                        preview: String::new(),
                        duration_ms: None,
                        content_handle: None,
                        materialized_output: String::new(),
                        next_cursor: None,
                        pending_page: None,
                        edit_diff: None,
                        program_source: None,
                    }),
                    lifecycle,
                );
                if lifecycle == BlockLifecycle::Streaming {
                    block.started_ms = Some(self.clock.elapsed_ms);
                }
                let pushed_index = self.blocks.len();
                self.blocks.push(block);
                self.mark_blocks_dirty_from(pushed_index);
                if lifecycle == BlockLifecycle::Streaming {
                    self.retry = None;
                    self.refresh_tool_activity();
                    self.last_tool_progress_ms = Some(self.clock.elapsed_ms);
                }
                self.note_new_content();
                self.revisions.content += 1;
            }
            UiEvent::ToolPrepared {
                batch_id: _,
                call_id: _,
                name,
            } => {
                if self.terminal_tail.is_none() {
                    if self.running_tool_names().is_empty() {
                        self.transition_activity(ActivityPhase::PreparingTool(name));
                    } else {
                        self.refresh_tool_activity();
                    }
                }
                self.last_tool_progress_ms = Some(self.clock.elapsed_ms);
            }
            UiEvent::ToolAdmitted {
                batch_id,
                call_id,
                name,
            } => {
                if self.terminal_tail.is_none() {
                    if !self
                        .admitted_tool_calls
                        .iter()
                        .any(|(active_batch, active_call, _)| {
                            active_batch == &batch_id && active_call == &call_id
                        })
                    {
                        self.admitted_tool_calls
                            .push((batch_id, call_id, name.clone()));
                    }
                    if self.running_tool_names().is_empty() {
                        self.transition_activity(ActivityPhase::QueuedTool(name));
                    } else {
                        self.refresh_tool_activity();
                    }
                }
                self.last_tool_progress_ms = Some(self.clock.elapsed_ms);
            }
            UiEvent::ToolOutput {
                batch_id,
                call_id,
                name: _,
                output: preview,
                content_handle,
            } => {
                let found = if let Some((index, block)) =
                    tool_block_index_mut(&mut self.blocks, &batch_id, &call_id)
                {
                    block.set_tool_preview(preview);
                    if let Some(state) = block.tool_state_mut() {
                        if content_handle.is_some() {
                            state.materialized_output.clear();
                            state.next_cursor = None;
                            state.pending_page = None;
                            state.content_handle = content_handle;
                        }
                    }
                    self.mark_blocks_dirty_from(index);
                    true
                } else {
                    false
                };
                if !found {
                    self.lifecycle_anomaly(
                        "Progresso órfão do ciclo de vida da ferramenta ignorado",
                    );
                } else {
                    self.last_tool_progress_ms = Some(self.clock.elapsed_ms);
                }
                self.revisions.content += 1;
            }
            UiEvent::ToolProgress {
                batch_id,
                call_id,
                name: _,
                preview,
                content_handle,
            } => {
                let found = if let Some((index, block)) =
                    tool_block_index_mut(&mut self.blocks, &batch_id, &call_id)
                {
                    let merged = match block.kind() {
                        BlockKind::Tool(state) => {
                            merge_tool_progress_preview(&state.preview, &preview)
                        }
                        _ => preview,
                    };
                    block.set_tool_preview(merged);
                    if let Some(state) = block.tool_state_mut() {
                        // Process summaries are projected through the same
                        // progress lane after ToolOutput. A missing handle
                        // means "leave the existing inspector attachment";
                        // only a newly supplied handle replaces it.
                        if content_handle.is_some() {
                            // A shell job can publish its final output through
                            // the same handle as its launch acknowledgment.
                            // Discard any page already loaded from that handle.
                            state.materialized_output.clear();
                            state.next_cursor = None;
                            state.pending_page = None;
                            state.content_handle = content_handle;
                        }
                    }
                    self.mark_blocks_dirty_from(index);
                    true
                } else {
                    false
                };
                if !found {
                    self.lifecycle_anomaly(
                        "Progresso órfão do ciclo de vida da ferramenta ignorado",
                    );
                } else {
                    self.last_tool_progress_ms = Some(self.clock.elapsed_ms);
                }
                self.revisions.content += 1;
            }
            UiEvent::ToolDiff {
                batch_id,
                call_id,
                diff,
            } => {
                let mut dirty_index = None;
                let found = tool_block_index_mut(&mut self.blocks, &batch_id, &call_id)
                    .is_some_and(|(index, block)| {
                        dirty_index = Some(index);
                        block.set_tool_diff(diff)
                    });
                if let Some(index) = dirty_index {
                    self.mark_blocks_dirty_from(index);
                }
                if !found {
                    self.lifecycle_anomaly("Diff órfão do ciclo de vida da ferramenta ignorado");
                }
                self.revisions.content += 1;
            }
            UiEvent::ToolSource {
                batch_id,
                call_id,
                source,
            } => {
                let mut dirty_index = None;
                let found = tool_block_index_mut(&mut self.blocks, &batch_id, &call_id)
                    .is_some_and(|(index, block)| {
                        dirty_index = Some(index);
                        block.set_tool_source(source)
                    });
                if let Some(index) = dirty_index {
                    self.mark_blocks_dirty_from(index);
                }
                if !found {
                    self.lifecycle_anomaly("Código órfão do ciclo de vida da ferramenta ignorado");
                }
                self.revisions.content += 1;
            }
            UiEvent::ToolStepEnded {
                batch_id,
                call_id,
                name,
                success,
                duration_ms,
                output,
                diff,
            } => {
                self.apply_event_inner(UiEvent::ToolOutput {
                    batch_id: batch_id.clone(),
                    call_id: call_id.clone(),
                    name: name.clone(),
                    output,
                    content_handle: None,
                });
                if let Some(diff) = diff {
                    self.apply_event_inner(UiEvent::ToolDiff {
                        batch_id: batch_id.clone(),
                        call_id: call_id.clone(),
                        diff,
                    });
                }
                self.apply_event_inner(UiEvent::ToolEnded {
                    batch_id,
                    call_id,
                    name,
                    success,
                    duration_ms,
                });
            }
            UiEvent::ToolEnded {
                batch_id,
                call_id,
                name,
                success,
                duration_ms,
            } => {
                self.admitted_tool_calls
                    .retain(|(active_batch, active_call, _)| {
                        active_batch != &batch_id || active_call != &call_id
                    });
                let mut duplicate_terminal = false;
                let ended = if let Some((index, block)) =
                    tool_block_index_mut(&mut self.blocks, &batch_id, &call_id)
                {
                    let transitioned = block.lifecycle == BlockLifecycle::Streaming;
                    if transitioned {
                        block.lifecycle = if success {
                            BlockLifecycle::Complete
                        } else {
                            BlockLifecycle::Failed
                        };
                        block.ended_ms = Some(self.clock.elapsed_ms);
                    }
                    if let Some(state) = block.tool_state_mut() {
                        if state.duration_ms.is_none() {
                            state.duration_ms = Some(duration_ms);
                        } else {
                            duplicate_terminal = true;
                        }
                    }
                    self.mark_blocks_dirty_from(index);
                    transitioned
                } else {
                    self.lifecycle_anomaly(
                        "Finalização órfã do ciclo de vida da ferramenta ignorada",
                    );
                    false
                };
                if duplicate_terminal {
                    self.lifecycle_anomaly(
                        "Finalização duplicada do ciclo de vida da ferramenta ignorada",
                    );
                }
                if ended && self.working {
                    self.refresh_tool_activity();
                }
                if ended {
                    self.last_tool_progress_ms = Some(self.clock.elapsed_ms);
                    if slim_core::tool_call_is_read_only(&name) {
                        self.tools_used_read += 1;
                    } else {
                        self.tools_used_mutating += 1;
                    }
                    self.maybe_warn_tool_budget();
                }
                self.revisions.content += 1;
            }
            UiEvent::ActivityChanged { label } => {
                if self.terminal_tail.is_none() {
                    if label.trim().is_empty() {
                        self.activity = None;
                        self.revisions.status += 1;
                    } else {
                        self.transition_activity(ActivityPhase::External(label));
                    }
                }
            }
            UiEvent::ProviderPhaseChanged {
                phase,
                label,
                elapsed_ms,
            } => {
                // A real provider phase supersedes any scheduled retry.  The
                // retry event is emitted before the next phase, so clearing
                // here also handles phases such as Compaction/Headers.
                self.retry = None;
                match phase {
                    slim_core::ProviderPhase::Connecting => {
                        self.provider_timings = ProviderTimingState::default();
                    }
                    slim_core::ProviderPhase::HeadersReceived => {
                        self.provider_timings.headers_ms = Some(elapsed_ms);
                    }
                    slim_core::ProviderPhase::FirstByte => {
                        self.provider_timings.first_byte_ms = Some(elapsed_ms);
                    }
                    slim_core::ProviderPhase::FirstSemantic => {
                        self.provider_timings.first_semantic_ms = Some(elapsed_ms);
                    }
                    slim_core::ProviderPhase::Compacting => {}
                    // The model is writing a tool call (or the run reports
                    // on its shell jobs): each of these is the provider
                    // producing, so the run is not shown as stalled while
                    // the announced size keeps growing.
                    slim_core::ProviderPhase::PreparingTool => {
                        self.last_provider_content_ms = Some(self.clock.elapsed_ms);
                    }
                }
                // FirstSemantic is a timing fence shared by text, reasoning,
                // usage and tool-call events. The following semantic event owns
                // the visible activity, so do not briefly mislabel tool-only
                // turns as a textual response.
                if self.terminal_tail.is_none() && phase != slim_core::ProviderPhase::FirstSemantic
                {
                    if phase == slim_core::ProviderPhase::PreparingTool
                        && self.refresh_preparing_tool_size(&label)
                    {
                        return;
                    }
                    self.transition_activity(ActivityPhase::External(label));
                }
            }
            UiEvent::RetryScheduled {
                attempt,
                limit,
                wait_ms,
                reason,
            } => {
                if self.terminal_tail.is_none() {
                    self.retry = Some(RetryState {
                        attempt,
                        limit,
                        wait_ms,
                        scheduled_ms: self.clock.elapsed_ms,
                        reason,
                    });
                    self.transition_activity(ActivityPhase::External(
                        "Nova tentativa agendada".into(),
                    ));
                    self.revisions.status += 1;
                }
            }
            UiEvent::CancellationRequested { run_id } => self.request_cancellation(run_id),
            UiEvent::CancellationStarted { run_id } => self.start_cancellation(run_id),
            UiEvent::ApprovalRequired {
                request_id,
                summary,
                persisted,
            } => self.apply_interaction_request(InteractionRequestState::new(
                request_id,
                InteractionRequestKind::Approval { summary },
                persisted,
            )),
            UiEvent::InputRequired {
                request_id,
                prompt,
                options,
                persisted,
            } => self.apply_interaction_request(InteractionRequestState::new(
                request_id,
                InteractionRequestKind::Input { prompt, options },
                persisted,
            )),
            UiEvent::QuestionRequired {
                request_id,
                question,
                options,
                persisted,
            } => self.apply_interaction_request(InteractionRequestState::new(
                request_id,
                InteractionRequestKind::Question { question, options },
                persisted,
            )),
            UiEvent::InteractionAcknowledged {
                request_id,
                accepted,
                message,
            } => self.acknowledge_interaction(&request_id, accepted, message),
            UiEvent::QueuedUserAdded { text, position: _ } => {
                let id = self.fresh_id("queued");
                let mut block = Block::new(
                    id,
                    BlockKind::QueuedUser(text.clone()),
                    BlockLifecycle::Pending,
                );
                block.started_ms = Some(self.clock.elapsed_ms);
                let pushed_index = self.blocks.len();
                self.blocks.push(block);
                self.mark_blocks_dirty_from(pushed_index);
                self.queued_prompts.push_back(text);
                self.note_new_content();
                self.revisions.content += 1;
            }
            UiEvent::TodoChanged { items } => {
                let selected_id = self
                    .todo_items
                    .get(self.todo_selected)
                    .and_then(|item| item.id);
                if self.todo_items != items {
                    self.todo_updated_ms = Some(self.clock.elapsed_ms);
                }
                self.todo_items = items;
                self.todo_selected = selected_id
                    .and_then(|id| self.todo_items.iter().position(|item| item.id == Some(id)))
                    .unwrap_or(
                        self.todo_selected
                            .min(self.todo_items.len().saturating_sub(1)),
                    );
                if self.todo_items.is_empty() {
                    self.todo_focused = false;
                    self.todo_title_offset = 0;
                }
                self.todo_dock_open = self.todo_dock_user_preference.unwrap_or(false);
                self.revisions.status += 1;
            }
            UiEvent::SessionTitleChanged { title } => {
                self.session_title = title.filter(|title| !title.trim().is_empty());
                self.revisions.status += 1;
            }
            UiEvent::SessionsListed {
                request_id,
                now_ms,
                items,
                error,
            } => {
                if let Some(picker) = self
                    .session_picker
                    .as_mut()
                    .filter(|picker| picker.request_id == request_id)
                {
                    match error {
                        Some(message) => picker.fail(message),
                        None => picker.set_sessions(now_ms, items),
                    }
                    self.revisions.focus += 1;
                }
            }
            UiEvent::TurnsListed {
                request_id,
                items,
                error,
            } => {
                if let Some(picker) = self
                    .session_picker
                    .as_mut()
                    .filter(|picker| picker.request_id == request_id)
                {
                    match error {
                        Some(message) => picker.fail(message),
                        None => picker.set_turns(items),
                    }
                    self.revisions.focus += 1;
                }
            }
            UiEvent::UserShellFinished { request_id } => {
                if self.user_shell == Some(request_id) {
                    self.user_shell = None;
                    self.revisions.status += 1;
                }
            }
            UiEvent::WorkspaceFiles {
                request_id,
                paths,
                truncated,
            } => {
                if self.workspace_files_request != Some(request_id) {
                    return;
                }
                self.workspace_files_request = None;
                // A path with whitespace cannot round-trip through a `@token`.
                self.workspace_files = paths
                    .into_iter()
                    .filter(|path| !path.chars().any(char::is_whitespace))
                    .take(MAX_WORKSPACE_FILES)
                    .collect();
                self.workspace_files_loaded = true;
                self.workspace_files_truncated = truncated;
                self.derive_mention_suggestions(true);
                self.revisions.status += 1;
            }
            UiEvent::ContentPageLoaded {
                handle,
                request_id,
                cursor,
                text,
                next_cursor,
            } => {
                let Some(block_index) = self.blocks.iter().rposition(|block| {
                    matches!(block.kind(), BlockKind::Tool(state)
                        if state.content_handle.as_ref() == Some(&handle)
                            && state.pending_page.as_ref().is_some_and(|pending|
                                pending.request_id == request_id && pending.cursor == cursor))
                }) else {
                    return;
                };
                let cursor_start = cursor.map_or(0, |cursor| cursor.0);
                let expected_next = u64::try_from(text.len())
                    .ok()
                    .and_then(|len| cursor_start.checked_add(len));
                let invalid_page = text.len() > 16 * 1024
                    || next_cursor.is_some_and(|next| {
                        next.0 <= cursor_start || Some(next.0) != expected_next
                    });
                if invalid_page {
                    if let Some(state) = self.blocks[block_index].tool_state_mut() {
                        state.pending_page = None;
                    }
                    self.blocks[block_index].touch_tool_content();
                    self.mark_blocks_dirty_from(block_index);
                    self.revisions.content += 1;
                    self.push_notification_with_priority(
                        "Limite da página de conteúdo inválido".into(),
                        NotificationPriority::Error,
                    );
                    self.revisions.status += 1;
                } else if self.blocks[block_index].append_tool_page(&text, next_cursor) {
                    self.mark_blocks_dirty_from(block_index);
                    self.revisions.content += 1;
                } else {
                    if let Some(state) = self.blocks[block_index].tool_state_mut() {
                        state.pending_page = None;
                    }
                    self.blocks[block_index].touch_tool_content();
                    self.mark_blocks_dirty_from(block_index);
                    self.revisions.content += 1;
                    self.push_notification_with_priority(
                        "A página de conteúdo excede o limite de bloco de 2 MiB".into(),
                        NotificationPriority::Error,
                    );
                    self.revisions.status += 1;
                }
            }
            UiEvent::ContentPageFailed {
                handle,
                request_id,
                cursor,
                message,
            } => {
                let Some(block_index) = self.blocks.iter().rposition(|block| {
                    matches!(block.kind(), BlockKind::Tool(state)
                        if state.content_handle.as_ref() == Some(&handle)
                            && state.pending_page.as_ref().is_some_and(|pending|
                                pending.request_id == request_id && pending.cursor == cursor))
                }) else {
                    return;
                };
                if let Some(state) = self.blocks[block_index].tool_state_mut() {
                    state.pending_page = None;
                }
                self.blocks[block_index].touch_tool_content();
                self.mark_blocks_dirty_from(block_index);
                self.revisions.content += 1;
                self.push_notification_with_priority(message, NotificationPriority::Error);
                self.revisions.status += 1;
            }
            UiEvent::Notification { message } => {
                if message.starts_with("Connected:") {
                    self.dismiss_no_provider_notifications();
                }
                // Toasts are hidden while /mcp is open: its notice row is the
                // only place the host's answer to an action can be read.
                if let Some(overlay) = self.mcp_overlay.as_mut() {
                    overlay.notice = Some(message.clone());
                }
                self.push_notification(message);
                self.revisions.status += 1;
            }
            UiEvent::McpAuthorization {
                name,
                url,
                browser_opened,
            } => {
                // Same keyboard rules as the /mcp command: search owns keys
                // before overlays do.
                self.search = None;
                let overlay = self.mcp_overlay.get_or_insert_with(|| McpOverlay {
                    signin_only: true,
                    ..McpOverlay::default()
                });
                overlay.confirm = None;
                overlay.notice = None;
                overlay.signin = Some(McpSignIn {
                    name,
                    url,
                    browser_opened,
                    input: crate::api::SensitiveText::default(),
                });
                self.revisions.status += 1;
                self.revisions.focus += 1;
            }
            UiEvent::McpLoginEnded { name } => {
                let mut close = false;
                if let Some(overlay) = self.mcp_overlay.as_mut() {
                    if overlay
                        .signin
                        .as_ref()
                        .is_some_and(|signin| signin.name == name)
                    {
                        overlay.signin = None;
                        close = overlay.signin_only;
                    }
                }
                if close {
                    self.mcp_overlay = None;
                }
                self.revisions.status += 1;
                self.revisions.focus += 1;
            }
            UiEvent::CompactionCompleted => {
                let text = match self.compaction_tokens.take() {
                    Some((before, after)) => format!(
                        "compactação concluída · {} → {} tokens",
                        crate::view_model::format_token_count(before),
                        crate::view_model::format_token_count(after)
                    ),
                    None => "compactação concluída".to_owned(),
                };
                let id = self.fresh_id("compaction");
                let mut block = Block::new(id, BlockKind::System(text), BlockLifecycle::Complete);
                block.fold = FoldState::Collapsed;
                let pushed_index = self.blocks.len();
                self.blocks.push(block);
                self.mark_blocks_dirty_from(pushed_index);
                self.note_new_content();
                self.revisions.content += 1;
            }
            UiEvent::CompactionState {
                state: slim_core::context::CompactionStatus::Applied,
                tokens_before,
                tokens_after,
                ..
            } => {
                self.compaction_tokens = Some((tokens_before, tokens_after));
                self.context_tokens = tokens_after;
                self.request_context_base_tokens = tokens_after;
                self.context_exact = false;
                self.request_usage = None;
                self.request_usage_finalized = false;
                self.request_usage_overflowed = false;
                self.request_estimate_open = false;
                self.revisions.status += 1;
            }
            UiEvent::CompactionState { .. } => {}
            UiEvent::FatalError { run_id, message } => {
                let terminal_run_id = run_id.or(self.active_run_id);
                let explicitly_cancelled =
                    terminal_run_id.is_some_and(|run_id| self.explicitly_cancelled(run_id));
                let accepted = terminal_run_id
                    .is_none_or(|run_id| self.accept_terminal(run_id, BlockLifecycle::Failed));
                if accepted {
                    self.terminalize_streaming(BlockLifecycle::Failed);
                    self.terminalize_latest_assistant(BlockLifecycle::Failed);
                    self.close_request_usage(false);
                    if let Some(run_id) = terminal_run_id {
                        let pending_count = self.pending_todo_count();
                        self.finish_execution(run_id, RunOutcomeKind::Failed, pending_count);
                    }
                    // Unlike the run terminals, a fatal error has always left
                    // `thinking_open` alone (RunStarted resets it).
                    self.clear_run_state(explicitly_cancelled);
                    let id = self.fresh_id("error");
                    let pushed_index = self.blocks.len();
                    self.blocks.push(Block::new(
                        id,
                        BlockKind::Error(message),
                        BlockLifecycle::Failed,
                    ));
                    self.mark_blocks_dirty_from(pushed_index);
                    self.note_new_content();
                    self.revisions.content += 1;
                    self.revisions.status += 1;
                }
            }
            UiEvent::SubagentsChanged { .. }
            | UiEvent::SubagentUsageDelta { .. }
            | UiEvent::ContextTelemetry { .. }
            | UiEvent::CacheDriftDetected { .. }
            | UiEvent::SpeculativeCompactionReady { .. } => {}
            UiEvent::Shutdown => self.shutdown = true,
        }
    }
}

/// The tool block of one call, identified by (batch, call).
fn tool_block_mut<'a>(
    blocks: &'a mut [Block],
    batch_id: &ToolBatchId,
    call_id: &ToolCallId,
) -> Option<&'a mut Block> {
    blocks.iter_mut().rev().find(|block| {
        matches!(block.kind(), BlockKind::Tool(state)
            if &state.batch_id == batch_id && &state.call_id == call_id)
    })
}

fn tool_block_index_mut<'a>(
    blocks: &'a mut [Block],
    batch_id: &ToolBatchId,
    call_id: &ToolCallId,
) -> Option<(usize, &'a mut Block)> {
    blocks.iter_mut().enumerate().rev().find(|(_, block)| {
        matches!(block.kind(), BlockKind::Tool(state)
            if &state.batch_id == batch_id && &state.call_id == call_id)
    })
}

impl InteractionRequestState {
    /// A request that just arrived: nothing answered, nothing pending.
    fn new(
        request_id: InteractionRequestId,
        kind: InteractionRequestKind,
        persisted: bool,
    ) -> Self {
        Self {
            request_id,
            kind,
            persisted,
            response_pending: false,
            acknowledgement: None,
            selected_question_option: 0,
            custom_question_answer: false,
            answered: None,
        }
    }
}

fn format_run_failure_message(message: &str) -> String {
    format!("{message}\nEnvie uma nova mensagem nesta conversa para continuar.")
}

fn merge_tool_progress_preview(existing: &str, incoming: &str) -> String {
    if existing.starts_with("exit ") && incoming.starts_with("exit ") {
        if let Some((_, existing_reason)) = existing.split_once(" · ") {
            let reason = existing_reason.trim();
            if !reason.is_empty() && !incoming.contains(reason) {
                let mut merged = format!("{incoming} · {reason}");
                if merged.chars().count() > 512 {
                    merged = merged.chars().take(512).collect();
                }
                return merged;
            }
        }
    }
    incoming.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_turn_blocks_tracks_mutations_and_tool_queries_across_turns() {
        let mut state = AppState::new();
        state.apply_event(UiEvent::UserMessageAdded {
            text: "turn 1".into(),
        });
        state.apply_event(UiEvent::ToolStarted {
            batch_id: ToolBatchId("b1".into()),
            call_id: ToolCallId("c1".into()),
            name: "read".into(),
            arguments_summary: "path=a.rs".into(),
        });
        assert_eq!(state.running_tool_names(), vec!["read".to_string()]);

        // Turn 2 starts: turn 1's running tool is outside active_turn_blocks.
        state.apply_event(UiEvent::UserMessageAdded {
            text: "turn 2".into(),
        });
        assert_eq!(state.running_tool_names(), Vec::<String>::new());

        state.apply_event(UiEvent::ToolAdmitted {
            batch_id: ToolBatchId("b2".into()),
            call_id: ToolCallId("c0".into()),
            name: "write".into(),
        });
        assert_eq!(state.queued_tool_names(), vec!["write".to_string()]);
        state.apply_event(UiEvent::ToolStarted {
            batch_id: ToolBatchId("b2".into()),
            call_id: ToolCallId("c2".into()),
            name: "shell".into(),
            arguments_summary: "command=ls".into(),
        });
        assert_eq!(state.running_tool_names(), vec!["shell".to_string()]);

        // Inserting and removing a queued prompt keeps turn 2's running tool active.
        state.enqueue_queued_prompt_front("queued".into());
        assert_eq!(state.running_tool_names(), vec!["shell".to_string()]);

        let removed = state.remove_queued_prompt(0);
        assert_eq!(removed.as_deref(), Some("queued"));
        assert_eq!(state.running_tool_names(), vec!["shell".to_string()]);

        // Reverse tool lookup finds the newest matching block and updates it.
        let found = tool_block_mut(
            &mut state.blocks,
            &ToolBatchId("b2".into()),
            &ToolCallId("c2".into()),
        );
        assert!(found.is_some());

        // SessionRestored recomputes active_turn_start accurately.
        state.apply_event(UiEvent::SessionRestored {
            session_id: SessionId("s1".into()),
            cwd: "/tmp".into(),
            messages: vec![TranscriptMessage {
                role: TranscriptRole::User,
                text: "restored turn".into(),
            }],
            skill_names: Vec::new(),
        });
        assert_eq!(state.active_turn_blocks().len(), 1);
    }

    #[test]
    fn compaction_state_updates_context_tokens_and_clears_open_request_usage() {
        let mut state = AppState::default();
        state.apply_event(UiEvent::RunStarted {
            run_id: 1,
            max_mutating_tool_calls: 0,
            max_read_tool_calls: 0,
            max_turns: 0,
        });
        state.apply_event(UiEvent::UsageEstimate {
            request_id: 1,
            context_tokens: 150_000,
            context_window_tokens: 200_000,
        });
        state.apply_event(UiEvent::Usage {
            input_tokens: 5_000,
            output_tokens: 500,
        });
        state.apply_event(UiEvent::CompactionState {
            state: slim_core::context::CompactionStatus::Applied,
            reason: slim_core::context::CompactionReason::Manual,
            tokens_before: 150_000,
            tokens_after: 18_000,
            duration_ms: 400,
        });
        state.apply_event(UiEvent::CompactionCompleted);
        state.apply_event(UiEvent::RunCompleted { run_id: 1 });

        assert_eq!(state.context_tokens, 18_000);
        assert_eq!(state.context_window_tokens, 200_000);
    }

    #[test]
    fn context_usage_tracks_window_while_cumulative_usage_only_updates_billing_totals() {
        let mut state = AppState::default();
        state.apply_event(UiEvent::RunStarted {
            run_id: 1,
            max_mutating_tool_calls: 0,
            max_read_tool_calls: 0,
            max_turns: 0,
        });
        state.apply_event(UiEvent::UsageEstimate {
            request_id: 1,
            context_tokens: 23_475,
            context_window_tokens: 1_000_000,
        });
        state.apply_event(UiEvent::ContextUsage {
            used_tokens: 58_160,
            window_tokens: Some(1_000_000),
        });
        state.apply_event(UiEvent::CumulativeUsage {
            uncached_input_tokens: 61_837,
            cache_read_tokens: 402_830,
            cache_write_tokens: 0,
            output_tokens: 15_080,
            reasoning_tokens: 3_107,
        });
        state.apply_event(UiEvent::RunCompleted { run_id: 1 });

        assert_eq!(state.context_tokens, 58_160);
        assert_eq!(state.context_window_tokens, 1_000_000);
        assert_eq!(state.input_tokens, 464_667);
        assert_eq!(state.output_tokens, 15_080);
        assert_eq!(state.cache_read_tokens, 402_830);
    }

    #[test]
    fn content_page_failed_invalidates_wrap_cache_loading_note() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut state = AppState::new();
        let batch_id = ToolBatchId("b1".into());
        let call_id = ToolCallId("c1".into());
        let handle = crate::api::ContentHandle("page-handle".into());
        state.apply_event(UiEvent::ToolStarted {
            batch_id: batch_id.clone(),
            call_id: call_id.clone(),
            name: "read".into(),
            arguments_summary: "big.log".into(),
        });
        state.apply_event(UiEvent::ToolProgress {
            batch_id: batch_id.clone(),
            call_id: call_id.clone(),
            name: "read".into(),
            preview: "truncated".into(),
            content_handle: Some(handle.clone()),
        });
        state.apply_event(UiEvent::ToolEnded {
            batch_id,
            call_id,
            name: "read".into(),
            success: true,
            duration_ms: 10,
        });

        let tool_id = state.blocks.last().expect("tool block").id.clone();
        let (changed, cmd) = state.activate_block(&tool_id);
        assert!(changed);
        let Some(UiCommand::RequestContentPage {
            handle: req_handle,
            request_id,
            cursor,
        }) = cmd
        else {
            panic!("expected RequestContentPage");
        };
        assert_eq!(req_handle, handle);

        let caps = crate::theme::Capabilities {
            color_depth: crate::theme::ColorDepth::TrueColor,
            mouse: false,
            clipboard: false,
            images: false,
            reduced_motion: false,
        };
        let mut cache = crate::render::WrapCache::default();
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("terminal");

        let buffer_text = |terminal: &Terminal<TestBackend>| -> String {
            let buf = terminal.backend().buffer();
            (0..buf.area.height)
                .map(|y| {
                    (0..buf.area.width)
                        .map(|x| buf[(x, y)].symbol())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };

        terminal
            .draw(|frame| crate::runtime::render_frame(frame, &state, caps, &mut cache))
            .expect("first draw");
        assert!(buffer_text(&terminal).contains("carregando…"));
        let height_before = cache
            .height_index(
                state.blocks(),
                state.revisions.content,
                state.revisions.fold,
                80,
                state.dirty_from_block(),
                state.dirty_base_content_rev(),
            )
            .total_rows;
        state.clear_dirty_from_block();

        state.apply_event(UiEvent::ContentPageFailed {
            handle,
            request_id,
            cursor,
            message: "page error".into(),
        });

        terminal
            .draw(|frame| crate::runtime::render_frame(frame, &state, caps, &mut cache))
            .expect("second draw");
        assert!(!buffer_text(&terminal).contains("carregando…"));
        let height_after = cache
            .height_index(
                state.blocks(),
                state.revisions.content,
                state.revisions.fold,
                80,
                state.dirty_from_block(),
                state.dirty_base_content_rev(),
            )
            .total_rows;
        assert_eq!(height_after, height_before - 1);
    }

    #[test]
    fn tool_progress_process_status_preserves_shell_failure_reason() {
        let mut state = AppState::new();
        state.apply_event(UiEvent::ToolStarted {
            batch_id: ToolBatchId("b1".into()),
            call_id: ToolCallId("c1".into()),
            name: "shell".into(),
            arguments_summary: "command=cargo test".into(),
        });
        state.apply_event(UiEvent::ToolOutput {
            batch_id: ToolBatchId("b1".into()),
            call_id: ToolCallId("c1".into()),
            name: "shell".into(),
            output: "exit 1 · Access denied".into(),
            content_handle: None,
        });
        state.apply_event(UiEvent::ToolProgress {
            batch_id: ToolBatchId("b1".into()),
            call_id: ToolCallId("c1".into()),
            name: "shell".into(),
            preview: "exit 1 · timed out".into(),
            content_handle: None,
        });
        let tool = state
            .blocks()
            .iter()
            .find_map(|block| match block.kind() {
                BlockKind::Tool(state) => Some(state),
                _ => None,
            })
            .expect("tool state");
        assert_eq!(tool.preview, "exit 1 · timed out · Access denied");
    }
}
