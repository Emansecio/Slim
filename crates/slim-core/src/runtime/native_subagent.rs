//! Ad-hoc parallel subagents inside a normal conversation (depth 1, up to 6 concurrent).
//!
//! Subagents inherit the parent conversation's model/provider client and operating mode
//! (unless `readonly: true` is requested), stream live steps and text into a shared
//! [`SubagentRegistry`], and support real-time pause/resume, immediate `steer` or
//! queued `queue` interventions (from both the user UI and the parent agent), and
//! individual cancellation.

use std::collections::VecDeque;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};

use super::*;
use crate::events::EventKind;
use crate::model::SessionEventSender;
use crate::provider::{
    provider_kind_name, HttpProviderClient, ProviderAdapter, ProviderContentBlock, ProviderError,
    ProviderKind, ProviderMessage,
};
use crate::tools::ToolResult;

/// Maximum concurrent active subagents per conversation.
pub const MAX_CONCURRENT_SUBAGENTS: usize = 6;
const DEFAULT_SUBAGENT_MAX_TURNS: usize = 40;
const DEFAULT_SUBAGENT_TIMEOUT_MS: u64 = 600_000;
const MAX_SUBAGENT_STEPS_STORED: usize = 48;
const MAX_RETAINED_CONVERSATIONS: usize = 8;
const MAX_RETAINED_TERMINAL_ENTRIES: usize = 64;
const MAX_LIVE_TEXT_BYTES: usize = 16 * 1024;
const MAX_LIVE_THINKING_BYTES: usize = 4 * 1024;
const MAX_RESULT_CHARS: usize = 12_000;
const MIN_SUBAGENT_RESULT_CHARS: usize = 500;
const MAX_SUBAGENT_RESULT_CHARS: usize = 64_000;
static WORKTREE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentModelTier {
    #[default]
    Same,
    Fast,
    Deep,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentIsolation {
    #[default]
    Shared,
    Worktree,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentOutputFormat {
    #[default]
    Markdown,
    Json,
    DiffOnly,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SubagentResumeOutcome {
    Unpaused,
    Steered,
    AlreadyActive,
    Relaunched,
    RelaunchedWithoutHistory,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentStatus {
    Queued,
    Running,
    Paused,
    Completed,
    Cancelled,
    Failed,
}

impl SubagentStatus {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Cancelled | Self::Failed)
    }

    pub fn is_active(self) -> bool {
        matches!(self, Self::Queued | Self::Running | Self::Paused)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentDelivery {
    /// Immediate intervention at the next turn/step boundary (auto-resumes if paused).
    Steer,
    /// Queued follow-up executed right after the current turn completes (auto-resumes if paused).
    Queue,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SubagentStep {
    pub id: String,
    pub name: String,
    pub target: String,
    pub running: bool,
    pub is_error: bool,
    pub duration_ms: u64,
    pub preview: String,
    #[serde(default)]
    pub started_elapsed_ms: u64,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct SubagentUsageDelta {
    pub uncached_input_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SubagentInfo {
    pub id: String,
    pub role: String,
    pub prompt_summary: String,
    pub mode: crate::OperatingMode,
    pub status: SubagentStatus,
    pub activity: String,
    pub steps: Vec<SubagentStep>,
    pub live_text: String,
    #[serde(default)]
    pub thinking: bool,
    #[serde(default)]
    pub live_thinking: String,
    pub result: Option<String>,
    pub error: Option<String>,
    pub elapsed_ms: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default)]
    pub uncached_input_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    #[serde(default)]
    pub reasoning_tokens: u64,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub model_tier: SubagentModelTier,
    #[serde(default)]
    pub worktree_path: Option<String>,
    #[serde(default)]
    pub turns_used: usize,
    #[serde(default)]
    pub max_turns: usize,
    #[serde(default)]
    pub total_steps: usize,
    #[serde(default)]
    pub update_seq: u64,
    #[serde(default)]
    pub tool_call_id: Option<String>,
    pub pending_steers: usize,
    pub queued_messages: usize,
}

#[derive(Debug)]
struct PauseSlot {
    slots: Arc<Semaphore>,
    permit: Mutex<Option<OwnedSemaphorePermit>>,
}

/// Cooperative pause gate checked before provider turns and tool batches.
/// When bound to the registry semaphore, pausing releases the concurrency slot
/// so other queued subagents can proceed and re-acquires it upon resume.
#[derive(Clone, Debug)]
pub struct PauseGate {
    tx: Arc<watch::Sender<bool>>,
    // Keep at least one live receiver so `tx.send(...)` always updates state even before any waiter subscribes.
    _keep_alive: watch::Receiver<bool>,
    slot: Option<Arc<PauseSlot>>,
}

impl Default for PauseGate {
    fn default() -> Self {
        let (tx, rx) = watch::channel(false);
        Self {
            tx: Arc::new(tx),
            _keep_alive: rx,
            slot: None,
        }
    }
}

impl PauseGate {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn with_slots(slots: Arc<Semaphore>) -> Self {
        let (tx, rx) = watch::channel(false);
        Self {
            tx: Arc::new(tx),
            _keep_alive: rx,
            slot: Some(Arc::new(PauseSlot {
                slots,
                permit: Mutex::new(None),
            })),
        }
    }

    pub(crate) fn store_permit(&self, permit: OwnedSemaphorePermit) {
        if let Some(slot) = &self.slot {
            *lock_mutex(&slot.permit) = Some(permit);
        }
    }

    pub(crate) fn release_permit(&self) {
        if let Some(slot) = &self.slot {
            let _ = lock_mutex(&slot.permit).take();
        }
    }

    pub(crate) fn has_permit(&self) -> bool {
        self.slot
            .as_ref()
            .is_some_and(|slot| lock_mutex(&slot.permit).is_some())
    }

    pub fn pause(&self) {
        let _ = self.tx.send(true);
    }

    pub fn resume(&self) {
        let _ = self.tx.send(false);
    }

    pub fn is_paused(&self) -> bool {
        *self.tx.borrow()
    }

    /// Blocks while paused until resumed (`true`) or cancelled (`false`).
    /// If holding a concurrency slot, releases it while paused and re-acquires
    /// a slot before resuming work.
    pub async fn wait_if_paused(&self, cancel: &CancellationToken) -> bool {
        if cancel.is_cancelled() {
            return false;
        }
        if !self.is_paused() {
            return true;
        }
        let held_slot = self
            .slot
            .as_ref()
            .and_then(|s| lock_mutex(&s.permit).take())
            .is_some();
        let mut rx = self.tx.subscribe();
        loop {
            if cancel.is_cancelled() {
                return false;
            }
            if !*rx.borrow_and_update() {
                if !held_slot {
                    return true;
                }
                let Some(slot) = &self.slot else {
                    return true;
                };
                let permit = tokio::select! {
                    _ = cancel.cancelled() => return false,
                    p = Arc::clone(&slot.slots).acquire_owned() => match p {
                        Ok(p) => p,
                        Err(_) => return false,
                    },
                };
                if cancel.is_cancelled() {
                    return false;
                }
                if !self.is_paused() {
                    *lock_mutex(&slot.permit) = Some(permit);
                    return true;
                }
                drop(permit);
                continue;
            }
            tokio::select! {
                _ = cancel.cancelled() => return false,
                changed = rx.changed() => {
                    if changed.is_err() {
                        return !cancel.is_cancelled();
                    }
                }
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct SubagentSpawnRequest {
    pub role: String,
    pub prompt: String,
    pub readonly: bool,
    pub max_turns: usize,
    pub model_tier: SubagentModelTier,
    pub isolation: SubagentIsolation,
    pub output_format: SubagentOutputFormat,
    pub max_result_chars: Option<usize>,
    pub fork_context: bool,
    pub fork_messages: Option<Vec<ProviderMessage>>,
    pub fork_channel_anchors: Vec<(usize, crate::OperatingMode, String)>,
    pub max_tokens: Option<u64>,
    pub timeout_ms: Option<u64>,
    pub tool_call_id: Option<String>,
}

impl Default for SubagentSpawnRequest {
    fn default() -> Self {
        Self {
            role: String::new(),
            prompt: String::new(),
            readonly: false,
            max_turns: DEFAULT_SUBAGENT_MAX_TURNS,
            model_tier: SubagentModelTier::Same,
            isolation: SubagentIsolation::Shared,
            output_format: SubagentOutputFormat::Markdown,
            max_result_chars: None,
            fork_context: false,
            fork_messages: None,
            fork_channel_anchors: Vec::new(),
            max_tokens: None,
            timeout_ms: None,
            tool_call_id: None,
        }
    }
}

#[derive(Clone)]
struct SubagentSavedConfig {
    role: String,
    readonly: bool,
    max_turns: usize,
    model_tier: SubagentModelTier,
    isolation: SubagentIsolation,
    output_format: SubagentOutputFormat,
    max_result_chars: usize,
    max_tokens: Option<u64>,
    timeout_ms: Option<u64>,
    was_forked: bool,
}

#[derive(Clone, Debug)]
pub(super) struct WorktreeHandle {
    pub repo_toplevel: PathBuf,
    pub wt_root: PathBuf,
    pub wt_cwd: PathBuf,
    pub base_head: String,
}

/// Canonical provider key aligned with `auth.json` and Slim Desktop `accounts.rs`.
pub fn canonical_subagent_provider_key(kind: ProviderKind) -> &'static str {
    match kind {
        ProviderKind::ClinePass => "clinepass",
        other => provider_kind_name(other),
    }
}

/// Non-generic runtime context inherited from the parent agent loop so a
/// configured cross-provider [`SubagentClientFactory`] can execute a child
/// subagent on an independent [`HttpProviderClient`].
#[derive(Clone)]
pub struct SubagentRuntimeContext {
    pub(super) mode: crate::OperatingMode,
    pub(super) cwd: PathBuf,
    pub(super) base_config: AgentLoopConfig,
    pub(super) artifact_store: Option<ArtifactStore>,
    pub(super) sensitive_values: SensitiveValues,
    pub(super) mcp: Option<Arc<McpManager>>,
    pub(super) compaction_policy: crate::context::CompactionPolicy,
    pub(super) initial_workspace_snapshot: Option<String>,
    pub(super) skill_discovery: Option<(PathBuf, Option<crate::skills::DiscoveryResult>)>,
    pub(super) parent_tools: Option<Arc<[Value]>>,
    pub(super) parent_tool_registry: crate::tools::ToolRegistry,
    pub(super) parent_warm_caches: Vec<crate::context::WarmCacheEntry>,
    pub(super) parent_compaction_handle: Option<crate::context::CompactionHandle>,
    pub(super) parent_provider_kind: ProviderKind,
    pub(super) parent_model: String,
}

impl SubagentRuntimeContext {
    pub fn parent_provider_kind(&self) -> ProviderKind {
        self.parent_provider_kind
    }

    pub fn parent_model(&self) -> &str {
        &self.parent_model
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    pub fn set_context_window_tokens(&mut self, tokens: u64) {
        if tokens > 0 {
            self.base_config.context_window_tokens = tokens;
        }
    }
}

pub enum SubagentClientRunOutcome {
    Done(Result<String, String>),
    Disabled(SubagentRunArgs),
    FallbackToParent {
        reason: String,
        args: SubagentRunArgs,
    },
}

pub trait SubagentClientFactory: Send + Sync {
    fn try_run(
        &self,
        ctx: SubagentRuntimeContext,
        args: SubagentRunArgs,
    ) -> Pin<Box<dyn Future<Output = SubagentClientRunOutcome> + Send + 'static>>;
}

pub struct SubagentRunArgs {
    pub(super) id: String,
    pub(super) role: String,
    pub(super) prompt: String,
    pub(super) readonly: bool,
    pub(super) max_turns: usize,
    pub(super) model_tier: SubagentModelTier,
    pub(super) isolation: SubagentIsolation,
    pub(super) output_format: SubagentOutputFormat,
    pub(super) max_result_chars: usize,
    pub(super) fork_messages: Option<Vec<ProviderMessage>>,
    pub(super) fork_channel_anchors: Vec<(usize, crate::OperatingMode, String)>,
    pub(super) max_tokens: Option<u64>,
    pub(super) timeout_ms: Option<u64>,
    pub(super) resume_messages: Option<Vec<ProviderMessage>>,
    pub(super) resume_channel_anchors: Vec<(usize, crate::OperatingMode, String)>,
    pub(super) resume_warm_caches: Vec<crate::context::WarmCacheEntry>,
    pub(super) previous_provider: Option<String>,
    pub(super) previous_model: Option<String>,
    pub(super) was_forked: bool,
    pub(super) existing_worktree: Option<WorktreeHandle>,
    pub(super) cancel: CancellationToken,
    pub(super) pause: PauseGate,
    pub(super) steer: SteerInbox,
    pub(super) registry: SubagentRegistry,
}

impl SubagentRunArgs {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn role(&self) -> &str {
        &self.role
    }

    pub fn readonly(&self) -> bool {
        self.readonly
    }

    pub fn isolation(&self) -> SubagentIsolation {
        self.isolation
    }

    pub fn registry(&self) -> &SubagentRegistry {
        &self.registry
    }

    pub fn worktree_cwd(&self) -> Option<&Path> {
        self.existing_worktree
            .as_ref()
            .map(|wt| wt.wt_cwd.as_path())
    }
}

/// A batch needs a copy of the parent's history only when a call actually asks
/// for `fork_context: true`.
pub(super) fn needs_fork_context(calls: &[ProviderToolCall]) -> bool {
    calls.iter().any(|call| {
        call.name == "subagent"
            && serde_json::from_str::<Value>(&call.arguments)
                .ok()
                .and_then(|v| v.get("fork_context").and_then(Value::as_bool))
                == Some(true)
    })
}

pub(super) fn sanitize_fork_context(messages: &[ProviderMessage]) -> Vec<ProviderMessage> {
    let mut out = messages.to_vec();
    while let Some(last) = out.last() {
        if last.role == "assistant" && !last.tool_calls.is_empty() {
            out.pop();
        } else {
            break;
        }
    }
    out
}

fn effective_max_result_chars(requested: Option<usize>) -> usize {
    requested
        .unwrap_or(MAX_RESULT_CHARS)
        .clamp(MIN_SUBAGENT_RESULT_CHARS, MAX_SUBAGENT_RESULT_CHARS)
}

fn take_last_chars(text: &str, count: usize) -> &str {
    if count == 0 {
        return "";
    }
    let total = text.chars().count();
    if count >= total {
        return text;
    }
    let skip = total - count;
    let byte_start = text
        .char_indices()
        .nth(skip)
        .map_or(text.len(), |(idx, _)| idx);
    &text[byte_start..]
}

fn apply_result_limit_and_spill(
    text: &str,
    max_chars: usize,
    subagent_id: &str,
    store: Option<&ArtifactStore>,
) -> (String, Option<crate::context::ArtifactHandle>) {
    let limit = max_chars.clamp(MIN_SUBAGENT_RESULT_CHARS, MAX_SUBAGENT_RESULT_CHARS);
    let total_chars = text.chars().count();
    if total_chars <= limit {
        return (text.to_owned(), None);
    }
    let artifact = store.and_then(|s| {
        s.put(&format!("subagent-{subagent_id}"), text.as_bytes())
            .ok()
    });
    let footer = match artifact.as_ref() {
        Some(handle) => format!(
            "\n\n[Saída completa salva no artefato {} ({total_chars} chars). Use artifact_read para inspecionar trechos específicos.]",
            handle.id
        ),
        None => format!("\n\n[Saída truncada: {total_chars} chars]"),
    };
    let sep = "\n\n... [trecho intermediário omitido] ...\n\n";
    let body_budget = limit.saturating_sub(footer.chars().count() + sep.chars().count());
    let head_len = (body_budget * 3) / 5;
    let tail_len = body_budget.saturating_sub(head_len);
    let head: String = text.chars().take(head_len).collect();
    let tail = take_last_chars(text, tail_len);
    (format!("{head}{sep}{tail}{footer}"), artifact)
}

async fn run_git_checked(dir: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.arg("-C").arg(dir).args(args).kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(10), cmd.output())
        .await
        .map_err(|_| format!("git {:?} expirou após 10s", args))?
        .map_err(|err| format!("falha ao executar git: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        return Err(if detail.is_empty() {
            format!(
                "git {:?} falhou com status {:?}",
                args,
                output.status.code()
            )
        } else {
            detail
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

async fn create_subagent_worktree(
    repo_cwd: &Path,
    subagent_id: &str,
) -> Result<WorktreeHandle, String> {
    // Combine `--show-toplevel` and `HEAD` into a single git subprocess.
    let rev_parse = run_git_checked(repo_cwd, &["rev-parse", "--show-toplevel", "HEAD"])
        .await
        .map_err(|detail| {
            if detail.to_ascii_lowercase().contains("not a git repository") {
                "isolation: 'worktree' requer um repositório Git válido.".to_owned()
            } else {
                "isolation: 'worktree' requer ao menos um commit (HEAD válido) no repositório."
                    .to_owned()
            }
        })?;
    let mut lines = rev_parse.lines();
    let toplevel_raw = lines
        .next()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .ok_or_else(|| "isolation: 'worktree' requer um repositório Git válido.".to_owned())?;
    let base_head = lines
        .next()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .ok_or_else(|| {
            "isolation: 'worktree' requer ao menos um commit (HEAD válido) no repositório."
                .to_owned()
        })?
        .to_owned();
    let repo_toplevel =
        std::fs::canonicalize(toplevel_raw).unwrap_or_else(|_| PathBuf::from(toplevel_raw));
    let canon_cwd = std::fs::canonicalize(repo_cwd).unwrap_or_else(|_| repo_cwd.to_path_buf());
    let seq = WORKTREE_SEQ.fetch_add(1, Ordering::Relaxed);
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let wt_root = std::env::temp_dir().join(format!(
        "slim-wt-{}-{subagent_id}-{seq}-{ts}",
        std::process::id()
    ));
    let wt_root_str = wt_root.to_string_lossy().into_owned();
    run_git_checked(
        &repo_toplevel,
        &["worktree", "add", "--detach", &wt_root_str, "HEAD"],
    )
    .await
    .map_err(|err| format!("Falha ao criar worktree isolado: {err}"))?;
    let rel = canon_cwd
        .strip_prefix(&repo_toplevel)
        .unwrap_or(Path::new(""));
    let wt_cwd = if rel.as_os_str().is_empty() {
        wt_root.clone()
    } else {
        wt_root.join(rel)
    };
    Ok(WorktreeHandle {
        repo_toplevel,
        wt_root,
        wt_cwd,
        base_head,
    })
}

async fn finalize_subagent_worktree(
    wt: &WorktreeHandle,
    remove_if_clean: bool,
) -> (bool, Option<String>) {
    if !wt.wt_root.exists() {
        return (false, None);
    }
    let (status_res, head_res) = tokio::join!(
        run_git_checked(&wt.wt_root, &["status", "--porcelain"]),
        run_git_checked(&wt.wt_root, &["rev-parse", "HEAD"]),
    );
    let status = status_res.unwrap_or_default();
    let head = head_res.unwrap_or_else(|_| wt.base_head.clone());
    let short_status = status.trim();
    if short_status.is_empty() && head == wt.base_head {
        if remove_if_clean {
            let wt_str = wt.wt_root.to_string_lossy().into_owned();
            let _ = run_git_checked(
                &wt.repo_toplevel,
                &["worktree", "remove", "--force", &wt_str],
            )
                    .await;
            // Defer `worktree prune` off the critical path; `remove --force`
            // already deleted the worktree directory and its admin entry.
            let repo_toplevel = wt.repo_toplevel.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    if repo_toplevel.exists() {
                        let _ = run_git_checked(&repo_toplevel, &["worktree", "prune"]).await;
                    }
                });
            }
        }
        return (false, None);
    }
    let range = (head != wt.base_head).then(|| format!("{}..HEAD", wt.base_head));
    let (commits_res, stat_res) = tokio::join!(
        async {
            if let Some(range) = range.as_deref() {
                run_git_checked(&wt.wt_root, &["log", "--oneline", "-n", "10", range])
                    .await
                    .ok()
            } else {
                None
            }
        },
        async {
            if !short_status.is_empty() {
                run_git_checked(&wt.wt_root, &["diff", "--stat"]).await.ok()
            } else {
                None
            }
        },
    );
    let mut parts = Vec::new();
    if let Some(commits) = commits_res.filter(|c| !c.is_empty()) {
        parts.push(format!("Commits:\n{commits}"));
    }
    // Reuse already-fetched `status --porcelain` (same compact `XY path` format
    // as `status --short`) instead of spawning a second `git status` process.
    if !short_status.is_empty() {
        parts.push(format!("Status:\n{short_status}"));
    }
    if let Some(stat) = stat_res.filter(|s| !s.is_empty()) {
        parts.push(format!("Diff:\n{stat}"));
    }
    let joined = parts.join("\n");
    let clipped: String = joined.chars().take(1_500).collect();
    (true, Some(clipped))
}

pub(super) trait SubagentSpawner: Send + Sync {
    fn run(
        &self,
        args: SubagentRunArgs,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'static>>;
}

pub(super) struct ConcreteSubagentSpawner<A: ProviderAdapter + Send + Sync + 'static> {
    pub client: HttpProviderClient<A>,
    pub mode: crate::OperatingMode,
    pub cwd: PathBuf,
    pub base_config: AgentLoopConfig,
    pub artifact_store: Option<ArtifactStore>,
    pub sensitive_values: SensitiveValues,
    pub mcp: Option<Arc<McpManager>>,
    pub compaction_policy: crate::context::CompactionPolicy,
    pub initial_workspace_snapshot: Option<String>,
    pub skill_discovery: Option<(PathBuf, Option<crate::skills::DiscoveryResult>)>,
    pub parent_tools: Option<Arc<[Value]>>,
    pub parent_tool_registry: crate::tools::ToolRegistry,
    pub parent_warm_caches: Vec<crate::context::WarmCacheEntry>,
    pub parent_compaction_handle: Option<crate::context::CompactionHandle>,
}

/// Ensures an isolated git worktree exists when `isolation == Worktree && !readonly`
/// before building a provider client that binds to the child working directory.
pub async fn prepare_subagent_worktree(
    ctx: &SubagentRuntimeContext,
    args: &mut SubagentRunArgs,
) -> Result<PathBuf, String> {
    if let Some(wt) = args.existing_worktree.as_ref() {
        if !wt.wt_cwd.exists() {
            return Err(format!(
                "Worktree preservado do subagente não existe mais em: {}",
                wt.wt_root.display()
            ));
        }
        return Ok(wt.wt_cwd.clone());
    }
    if args.isolation == SubagentIsolation::Worktree && !args.readonly {
        let wt = create_subagent_worktree(&ctx.cwd, &args.id).await?;
        args.registry.set_worktree(&args.id, wt.clone());
        let wt_cwd = wt.wt_cwd.clone();
        args.existing_worktree = Some(wt);
        return Ok(wt_cwd);
    }
    Ok(ctx.cwd.clone())
}

fn sanitize_cross_provider_messages(
    messages: &mut Vec<ProviderMessage>,
    target_kind: ProviderKind,
    target_wire_kind: ProviderKind,
    accepts_images: bool,
) {
    let fold_developer =
        target_kind == ProviderKind::Anthropic || target_wire_kind == ProviderKind::Anthropic;
    for msg in messages.iter_mut() {
        msg.responses_reasoning.clear();
        msg.chat_reasoning = None;
        if !accepts_images {
            for block in &mut msg.content_blocks {
                if matches!(block, ProviderContentBlock::Image { .. }) {
                    *block = ProviderContentBlock::Text("[image omitted]".to_owned());
                }
            }
        }
        if fold_developer && msg.role == "developer" {
            msg.role = "user".to_owned();
            if !msg.content.trim().is_empty() && !msg.content.starts_with("[developer]") {
                msg.content = format!("[developer] {}", msg.content);
            }
        }
    }
    // Drop any orphaned tool results whose matching assistant tool call is missing.
    let mut active_tool_ids = std::collections::HashSet::<String>::new();
    let mut filtered = Vec::with_capacity(messages.len());
    for msg in messages.drain(..) {
        if msg.role == "assistant" {
            active_tool_ids.clear();
            for tc in &msg.tool_calls {
                active_tool_ids.insert(tc.id.clone());
            }
            filtered.push(msg);
        } else if msg.role == "tool" {
            if msg
                .tool_call_id
                .as_deref()
                .is_some_and(|id| active_tool_ids.contains(id))
            {
                filtered.push(msg);
            }
        } else {
            active_tool_ids.clear();
            filtered.push(msg);
        }
    }
    *messages = filtered;
}

fn is_subagent_custom_turn0_fallback_error(error: &ProviderError) -> bool {
    if matches!(error, ProviderError::Cancelled)
        || super::recovery::is_context_overflow_error(error)
    {
        return false;
    }
    if super::compaction_foreground::is_fast_model_rejection(error) {
        return true;
    }
    match error {
        ProviderError::Http { status, .. } => matches!(status, 400 | 401 | 403 | 404 | 422),
        ProviderError::Api { metadata, .. } => {
            if metadata
                .status
                .is_some_and(|status| matches!(status, 400 | 401 | 403 | 404 | 422))
            {
                return true;
            }
            [
                metadata.code.as_deref(),
                metadata.error_type.as_deref(),
                metadata.detail_code.as_deref(),
            ]
            .into_iter()
            .flatten()
            .any(|code| {
                matches!(
                    code.trim().to_ascii_lowercase().as_str(),
                    "authentication_error"
                        | "unauthorized"
                        | "unauthorized_error"
                        | "forbidden"
                        | "permission_denied"
                        | "invalid_api_key"
                        | "invalid_token"
                        | "expired_token"
                        | "invalid_request"
                        | "invalid_request_error"
                        | "bad_request"
                        | "invalid_argument"
                        | "invalid_parameter"
                        | "invalid_model"
                        | "model_not_found"
                        | "insufficient_quota"
                        | "quota_exceeded"
                        | "organization_spend_limit_exceeded"
                        | "project_spend_limit_exceeded"
                        | "credit_balance_exhausted"
                        | "enforced_spend_limit_reached"
                )
            })
        }
        ProviderError::InvalidResponse { .. } => true,
        _ => false,
    }
}

struct FallbackArgsTemplate {
    id: String,
    role: String,
    prompt: String,
    readonly: bool,
    max_turns: usize,
    model_tier: SubagentModelTier,
    isolation: SubagentIsolation,
    output_format: SubagentOutputFormat,
    max_result_chars: usize,
    fork_messages: Option<Vec<ProviderMessage>>,
    fork_channel_anchors: Vec<(usize, crate::OperatingMode, String)>,
    max_tokens: Option<u64>,
    timeout_ms: Option<u64>,
    resume_messages: Option<Vec<ProviderMessage>>,
    resume_channel_anchors: Vec<(usize, crate::OperatingMode, String)>,
    resume_warm_caches: Vec<crate::context::WarmCacheEntry>,
    previous_provider: Option<String>,
    previous_model: Option<String>,
    was_forked: bool,
    cancel: CancellationToken,
    pause: PauseGate,
    steer: SteerInbox,
    registry: SubagentRegistry,
}

impl FallbackArgsTemplate {
    fn capture(args: &SubagentRunArgs) -> Self {
        Self {
            id: args.id.clone(),
            role: args.role.clone(),
            prompt: args.prompt.clone(),
            readonly: args.readonly,
            max_turns: args.max_turns,
            model_tier: args.model_tier,
            isolation: args.isolation,
            output_format: args.output_format,
            max_result_chars: args.max_result_chars,
            fork_messages: args.fork_messages.clone(),
            fork_channel_anchors: args.fork_channel_anchors.clone(),
            max_tokens: args.max_tokens,
            timeout_ms: args.timeout_ms,
            resume_messages: args.resume_messages.clone(),
            resume_channel_anchors: args.resume_channel_anchors.clone(),
            resume_warm_caches: args.resume_warm_caches.clone(),
            previous_provider: args.previous_provider.clone(),
            previous_model: args.previous_model.clone(),
            was_forked: args.was_forked,
            cancel: args.cancel.clone(),
            pause: args.pause.clone(),
            steer: args.steer.clone(),
            registry: args.registry.clone(),
        }
    }

    fn into_run_args(self, existing_worktree: Option<WorktreeHandle>) -> SubagentRunArgs {
        SubagentRunArgs {
            id: self.id,
            role: self.role,
            prompt: self.prompt,
            readonly: self.readonly,
            max_turns: self.max_turns,
            model_tier: self.model_tier,
            isolation: self.isolation,
            output_format: self.output_format,
            max_result_chars: self.max_result_chars,
            fork_messages: self.fork_messages,
            fork_channel_anchors: self.fork_channel_anchors,
            max_tokens: self.max_tokens,
            timeout_ms: self.timeout_ms,
            resume_messages: self.resume_messages,
            resume_channel_anchors: self.resume_channel_anchors,
            resume_warm_caches: self.resume_warm_caches,
            previous_provider: self.previous_provider,
            previous_model: self.previous_model,
            was_forked: self.was_forked,
            existing_worktree,
            cancel: self.cancel,
            pause: self.pause,
            steer: self.steer,
            registry: self.registry,
        }
    }
}

pub async fn run_subagent_with_client<A: ProviderAdapter + Send + Sync + 'static>(
    client: HttpProviderClient<A>,
    ctx: SubagentRuntimeContext,
    mut args: SubagentRunArgs,
    respect_exact_model: bool,
) -> SubagentClientRunOutcome {
    let fallback_tpl = respect_exact_model.then(|| FallbackArgsTemplate::capture(&args));
    let mode = ctx.mode;
    let parent_cwd = ctx.cwd.clone();
    let cwd = match prepare_subagent_worktree(&ctx, &mut args).await {
        Ok(cwd) => cwd,
        Err(err) => return SubagentClientRunOutcome::Done(Err(err)),
    };
    let active_worktree = args.existing_worktree;
    let base_window = ctx.base_config.context_window_tokens;
    let mut config = ctx.base_config.clone();
    config.max_turns = if args.max_turns == 0 {
        DEFAULT_SUBAGENT_MAX_TURNS
    } else {
        args.max_turns
    };
    let total_time_budget = args
        .timeout_ms
        .map(|ms| Duration::from_millis(ms.clamp(5_000, 1_800_000)))
        .or_else(|| config.time_budget)
        .or(Some(Duration::from_millis(DEFAULT_SUBAGENT_TIMEOUT_MS)));
    config.time_budget = total_time_budget;
    if let Some(toks) = args.max_tokens {
        config.max_total_tokens = Some(toks.max(1_000));
    }

    let target_kind = client.adapter().kind();
    let target_wire_kind = client.adapter().wire_kind();
    let target_provider_key = canonical_subagent_provider_key(target_kind);
    let target_model = client.adapter().model().to_owned();
    let accepts_images = client.adapter().accepts_tool_result_images();
    let same_provider_and_model =
        target_kind == ctx.parent_provider_kind && target_model == ctx.parent_model;
    let resume_same_provider_and_model = args
        .previous_provider
        .as_deref()
        .is_none_or(|prev| prev == target_provider_key)
        && args
            .previous_model
            .as_deref()
            .is_none_or(|prev| prev == target_model);

    let mut runtime = Runtime::new();
    if active_worktree.is_none() {
        runtime.tools = ctx.parent_tool_registry;
    } else {
        runtime.index_workspace_root = Some(parent_cwd);
    }
    runtime.subagent_depth = 1;
    runtime.artifact_store = ctx.artifact_store.clone();
    runtime.sensitive_values = ctx.sensitive_values;
    runtime.mcp = ctx.mcp;
    runtime.preseeded_workspace_snapshot = ctx.initial_workspace_snapshot.clone();
    runtime.preseeded_skill_discovery = ctx.skill_discovery;

    let allow_frozen_envelope = if args.resume_messages.is_some() {
        args.was_forked && resume_same_provider_and_model
    } else {
        (args.fork_messages.is_some() || args.was_forked) && same_provider_and_model
    };
    if allow_frozen_envelope {
        // Keep `history_recall` in the frozen tool envelope even when the child
        // has no archive so `tools_fingerprint` stays byte-identical with the
        // parent; calling it without an archive returns an explicit error.
        runtime.frozen_tools_override = ctx.parent_tools;
        config.stable_tool_envelope = true;
    }

    if respect_exact_model {
        if args.model_tier == SubagentModelTier::Deep {
            runtime.deep_reasoning = true;
        }
        args.registry
            .set_provider_and_model(&args.id, target_provider_key, &target_model);
    } else {
        // Default is strictly `SubagentModelTier::Same`, even when `readonly: true`.
        match args.model_tier {
            SubagentModelTier::Fast => {
                if let Some((fast_id, fast_window)) = client.adapter().fast_compaction_model() {
                    runtime.model_override = Some(fast_id.to_owned());
                    config.context_window_tokens = config.context_window_tokens.min(fast_window);
                    args.registry
                        .set_provider_and_model(&args.id, target_provider_key, fast_id);
                } else {
                    args.registry.set_provider_and_model(
                        &args.id,
                        target_provider_key,
                        &target_model,
                    );
                }
            }
            SubagentModelTier::Deep => {
                runtime.deep_reasoning = true;
                args.registry
                    .set_provider_and_model(&args.id, target_provider_key, &target_model);
            }
            SubagentModelTier::Same => {
                args.registry
                    .set_provider_and_model(&args.id, target_provider_key, &target_model);
            }
        }
    }

    let compaction_handle = crate::context::CompactionHandle::new(ctx.compaction_policy);
    if let Some(snapshot) = ctx.initial_workspace_snapshot {
        compaction_handle.set_initial_workspace_snapshot(snapshot);
    }
    if same_provider_and_model {
        if let Some(parent_handle) = &ctx.parent_compaction_handle {
            compaction_handle.seed_failed_fast_models(parent_handle.export_failed_fast_models());
        }
        if args.fork_messages.is_some() || args.was_forked {
            compaction_handle.seed_warm_caches(ctx.parent_warm_caches);
        }
    }
    if resume_same_provider_and_model && !args.resume_warm_caches.is_empty() {
        compaction_handle.seed_warm_caches(args.resume_warm_caches);
    }
    runtime.set_compaction_handle(compaction_handle);
    runtime.set_cancellation_token(args.cancel.clone());
    runtime.set_steer_inbox(args.steer.clone());
    runtime.set_pause_gate(args.pause.clone());

    let (ev_tx, ev_rx) = SessionEventSender::bounded(256, args.cancel.clone());
    runtime.app.set_event_sender(ev_tx);

    // Spawn async live event consumer forwarding child events into SubagentRegistry
    // without pinning a dedicated blocking OS thread per active subagent.
    let reg_ev = args.registry.clone();
    let id_ev = args.id.clone();
    let ev_task = tokio::spawn(async move {
        const STREAM_EMIT_INTERVAL: Duration = Duration::from_millis(80);
        let mut last_text_flush = Instant::now();
        let mut dirty_text = false;
        loop {
            let next_event = if dirty_text {
                let wait = STREAM_EMIT_INTERVAL.saturating_sub(last_text_flush.elapsed());
                if wait.is_zero() {
                    dirty_text = false;
                    last_text_flush = Instant::now();
                    let _ = reg_ev.emit_change_throttled(STREAM_EMIT_INTERVAL);
                    continue;
                }
                tokio::select! {
                    ev = ev_rx.recv_async() => Some(ev),
                    _ = tokio::time::sleep(wait) => None,
                }
            } else {
                Some(ev_rx.recv_async().await)
            };
            match next_event {
                Some(Some(event)) => {
                    let urgent = reg_ev.apply_child_event(&id_ev, &event.kind);
                    if urgent {
                        dirty_text = false;
                        last_text_flush = Instant::now();
                        reg_ev.emit_change();
                    } else {
                        dirty_text = true;
                        if last_text_flush.elapsed() >= STREAM_EMIT_INTERVAL {
                            dirty_text = false;
                            last_text_flush = Instant::now();
                            let _ = reg_ev.emit_change_throttled(STREAM_EMIT_INTERVAL);
                        }
                    }
                }
                None => {
                    if dirty_text {
                        dirty_text = false;
                        last_text_flush = Instant::now();
                        let _ = reg_ev.emit_change_throttled(STREAM_EMIT_INTERVAL);
                    }
                }
                Some(None) => break,
            }
        }
        if dirty_text {
            reg_ev.emit_change();
        }
    });

    let mut messages = if let Some(mut resumed) = args.resume_messages {
        if resume_same_provider_and_model {
            if let Some(handle) = runtime.compaction_handle.as_ref() {
                if !args.resume_channel_anchors.is_empty() {
                    handle.seed_channel_anchors(&resumed, args.resume_channel_anchors);
                }
            }
        } else {
            sanitize_cross_provider_messages(
                &mut resumed,
                target_kind,
                target_wire_kind,
                accepts_images,
            );
        }
        resumed.push(ProviderMessage::user(args.prompt));
        resumed
    } else {
        let format_hint = match args.output_format {
            SubagentOutputFormat::Markdown => "",
            SubagentOutputFormat::Json => "\n\nOutput contract: return ONLY valid JSON in your final response (no prose outside JSON).",
            SubagentOutputFormat::DiffOnly => "\n\nOutput contract: return ONLY unified diffs (`git diff` style) or, if no files changed, a concise `path:line-range` findings list.",
        };
        let tree_hint = if active_worktree.is_some() {
            "You work in your own git worktree."
        } else {
            "You share this working tree with the main agent and other subagents: stay within your subtask and never run destructive git (reset, stash, checkout of files you did not change)."
        };
        let budget_hint = super::agent_loop::format_initial_budget_limits(&config)
            .map(|line| format!("\n{line}"))
            .unwrap_or_default();
        let system_hint = format!(
            "[Subagent role: \"{}\"]\n\
             You are an ad-hoc subagent working on a delegated subtask. {tree_hint}\n\
             Only your final response returns to the main agent, cut to {} characters: put every finding in it, concise and high-signal, citing exact file paths and line numbers instead of pasting large raw excerpts. Return only verified facts, `file:line` references, and concise conclusions without step-by-step narration.{budget_hint}{format_hint}",
            args.role, args.max_result_chars
        );
        let user_msg = ProviderMessage::user(format!("{system_hint}\n\n---\n\n{}", args.prompt));
        if let Some(mut forked) = args.fork_messages.filter(|m| !m.is_empty()) {
            if same_provider_and_model {
                if let Some(handle) = runtime.compaction_handle.as_ref() {
                    handle.seed_channel_anchors(&forked, args.fork_channel_anchors);
                }
            } else {
                sanitize_cross_provider_messages(
                    &mut forked,
                    target_kind,
                    target_wire_kind,
                    accepts_images,
                );
            }
            forked.push(user_msg);
            forked
        } else {
            vec![user_msg]
        }
    };

    let mut next_seq = 1u64;
    let mut final_text = String::new();
    let mut retried_fast_fallback = false;
    let mut fallback_reason: Option<String> = None;
    let mut loop_outcome: Result<String, String>;
    let overall_started = Instant::now();
    let mut remaining_turns = config.max_turns;
    let initial_tokens_budget = config.max_total_tokens;
    let initial_spent_tokens = args
        .registry
        .get(&args.id)
        .map_or(0, |s| s.input_tokens.saturating_add(s.output_tokens));

    loop {
        let was_paused = args.pause.is_paused();
        if !args.pause.wait_if_paused(&args.cancel).await {
            loop_outcome = Err("Subagente cancelado.".to_owned());
            break;
        }
        if was_paused {
            args.registry.mark_running(&args.id);
        }
        let mut iter_config = config.clone();
        iter_config.max_turns = remaining_turns;
        if let Some(total_budget) = total_time_budget {
            let rem = total_budget.saturating_sub(overall_started.elapsed());
            if rem.is_zero() {
                let dropped = args.registry.force_close(&args.id);
                loop_outcome = Err(format_budget_stop_error(
                    "Limite de tempo do subagente atingido.",
                    &final_text,
                    dropped,
                    args.max_result_chars,
                ));
                break;
            }
            iter_config.time_budget = Some(rem);
        }
        if let Some(tok_budget) = initial_tokens_budget {
            let now_spent = args
                .registry
                .get(&args.id)
                .map_or(0, |s| s.input_tokens.saturating_add(s.output_tokens));
            let used_here = now_spent.saturating_sub(initial_spent_tokens);
            let rem = tok_budget.saturating_sub(used_here);
            if rem == 0 {
                let dropped = args.registry.force_close(&args.id);
                loop_outcome = Err(format_budget_stop_error(
                    "Limite de tokens do subagente atingido.",
                    &final_text,
                    dropped,
                    args.max_result_chars,
                ));
                break;
            }
            iter_config.max_total_tokens = Some(rem);
        }
        let res = runtime
            .run_agent_loop_with_messages(&client, &messages, mode, &cwd, next_seq, iter_config)
            .await;

        match res {
            Ok(done) => {
                next_seq = done.next_seq;
                remaining_turns = remaining_turns.saturating_sub(done.turns);
                if done.stop == AgentLoopStop::Cancelled || args.cancel.is_cancelled() {
                    loop_outcome = Err("Subagente cancelado.".to_owned());
                    break;
                }
                if let Some(reply) = last_assistant_text(runtime.conversation()) {
                    final_text = reply;
                }
                if let Some(stop_reason) = budget_stop_reason(done.stop) {
                    let dropped = args.registry.force_close(&args.id);
                    loop_outcome = Err(format_budget_stop_error(
                        stop_reason,
                        &final_text,
                        dropped,
                        args.max_result_chars,
                    ));
                    break;
                }
                if remaining_turns == 0 {
                    if args.registry.close_if_idle(&args.id) {
                        loop_outcome = Ok(final_text);
                    } else {
                        let dropped = args.registry.force_close(&args.id);
                        loop_outcome = Err(format_budget_stop_error(
                            "Limite de turnos do subagente atingido antes de processar instruções pendentes.",
                            &final_text,
                            dropped,
                            args.max_result_chars,
                        ));
                    }
                    break;
                }
                let next = loop {
                    let late_steers = args.steer.drain();
                    if !late_steers.is_empty() {
                        break Some((late_steers, "Processando orientação recebida…"));
                    }
                    if let Some(queued) = args.registry.pop_queued_message(&args.id) {
                        break Some((vec![queued], "Processando próxima instrução da fila…"));
                    }
                    // Nothing waiting: close under the registry lock, so a message
                    // accepted after the drains above is never silently dropped.
                    if args.registry.close_if_idle(&args.id) {
                        break None;
                    }
                };
                let Some((pending, activity)) = next else {
                    loop_outcome = Ok(final_text);
                    break;
                };
                messages = runtime.conversation().to_vec();
                messages.extend(pending.into_iter().map(ProviderMessage::user));
                args.registry.append_live_separator(&args.id);
                args.registry.set_activity(&args.id, activity);
                continue;
            }
            Err(ProviderError::Cancelled) => {
                loop_outcome = Err("Subagente cancelado.".to_owned());
                break;
            }
            Err(err)
                if respect_exact_model
                    && !args.cancel.is_cancelled()
                    && runtime.conversation().len() <= messages.len()
                    && is_subagent_custom_turn0_fallback_error(&err) =>
            {
                let reason = provider_retry_reason(&err);
                fallback_reason = Some(reason.clone());
                loop_outcome = Err(reason);
                break;
            }
            Err(err)
                if !respect_exact_model
                    && runtime.model_override.is_some()
                    && !retried_fast_fallback
                    && !args.cancel.is_cancelled()
                    && runtime.conversation().len() <= messages.len()
                    && super::compaction_foreground::is_fast_model_rejection(&err) =>
            {
                retried_fast_fallback = true;
                if let Some(failed_model) = runtime.model_override.as_deref() {
                    let prov = provider_kind_name(client.adapter().kind());
                    if let Some(parent_handle) = &ctx.parent_compaction_handle {
                        parent_handle.mark_fast_model_failed(prov, failed_model);
                    }
                    if let Some(handle) = &runtime.compaction_handle {
                        handle.mark_fast_model_failed(prov, failed_model);
                    }
                }
                next_seq = runtime.observed_next_seq(next_seq);
                runtime.model_override = None;
                config.context_window_tokens = base_window;
                args.registry
                    .set_provider_and_model(&args.id, target_provider_key, &target_model);
                args.registry
                    .set_activity(&args.id, "Modelo rápido indisponível; usando modelo ativo…");
                continue;
            }
            Err(err) => {
                loop_outcome = Err(provider_retry_reason(&err));
                break;
            }
        }
    }

    if let (Some(reason), Some(tpl)) = (fallback_reason, fallback_tpl) {
        drop(runtime);
        let _ = ev_task.await;
        return SubagentClientRunOutcome::FallbackToParent {
            reason,
            args: tpl.into_run_args(active_worktree),
        };
    }

    let conv = runtime.conversation().to_vec();
    if !conv.is_empty() {
        let now_unix = super::compaction_foreground::current_unix_secs();
        let (anchors, warm_caches) = runtime
            .compaction_handle
            .as_ref()
            .map(|h| (h.export_channel_anchors(&conv), h.warm_caches(now_unix)))
            .unwrap_or_default();
        args.registry
            .save_conversation_with_anchors(&args.id, conv, anchors, warm_caches);
    }
    drop(runtime);
    let _ = ev_task.await;

    if let Some(wt) = active_worktree.as_ref() {
        let (kept, summary) = finalize_subagent_worktree(wt, true).await;
        if !kept {
            args.registry.clear_worktree(&args.id);
        } else {
            let note = match summary {
                Some(summary) if !summary.trim().is_empty() => format!(
                    "[Worktree isolado preservado em: {}]\n{summary}",
                    wt.wt_root.display()
                ),
                _ => format!("[Worktree isolado preservado em: {}]", wt.wt_root.display()),
            };
            match &mut loop_outcome {
                Ok(text) => {
                    if !text.trim().is_empty() {
                        text.push_str("\n\n");
                    }
                    text.push_str(&note);
                }
                Err(err) => {
                    if !err.trim().is_empty() {
                        err.push_str("\n\n");
                    }
                    err.push_str(&note);
                }
            }
        }
    }

    if let Ok(ref mut text) = loop_outcome {
        let (limited, artifact) = apply_result_limit_and_spill(
            text,
            args.max_result_chars,
            &args.id,
            ctx.artifact_store.as_ref(),
        );
        *text = limited;
        if let Some(handle) = artifact {
            args.registry.record_spilled_artifact(handle);
        }
    }

    SubagentClientRunOutcome::Done(loop_outcome)
}

impl<A: ProviderAdapter + Send + Sync + 'static> SubagentSpawner for ConcreteSubagentSpawner<A> {
    fn run(
        &self,
        args: SubagentRunArgs,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'static>> {
        let client = if args.fork_messages.is_some() || args.was_forked {
            self.client.fork_conversation_for_context()
        } else {
            self.client.fork_conversation()
        };
        let ctx = SubagentRuntimeContext {
            mode: self.mode,
            cwd: self.cwd.clone(),
            base_config: self.base_config.clone(),
            artifact_store: self.artifact_store.clone(),
            sensitive_values: self.sensitive_values.clone(),
            mcp: self.mcp.clone(),
            compaction_policy: self.compaction_policy.clone(),
            initial_workspace_snapshot: self.initial_workspace_snapshot.clone(),
            skill_discovery: self.skill_discovery.clone(),
            parent_tools: self.parent_tools.clone(),
            parent_tool_registry: self.parent_tool_registry.clone(),
            parent_warm_caches: self.parent_warm_caches.clone(),
            parent_compaction_handle: self.parent_compaction_handle.clone(),
            parent_provider_kind: client.adapter().kind(),
            parent_model: client.adapter().model().to_owned(),
        };
        let factory = args.registry.client_factory();
        Box::pin(async move {
            let args = if let Some(factory) = factory {
                match factory.try_run(ctx.clone(), args).await {
                    SubagentClientRunOutcome::Done(res) => return res,
                    SubagentClientRunOutcome::Disabled(args) => args,
                    SubagentClientRunOutcome::FallbackToParent { reason, args } => {
                        args.registry.emit_notice(format!(
                            "Subagente {} ({}): provedor padrão indisponível ({reason}); usando modelo titular.",
                            args.id, args.role
                        ));
                        args.registry.set_activity(
                            &args.id,
                            &format!(
                                "Provedor padrão indisponível ({reason}); usando modelo titular…"
                            ),
                        );
                        args
                    }
                }
            } else {
                args
            };
            match run_subagent_with_client(client, ctx, args, false).await {
                SubagentClientRunOutcome::Done(res) => res,
                SubagentClientRunOutcome::Disabled(_)
                | SubagentClientRunOutcome::FallbackToParent { .. } => {
                    Err("Falha inesperada ao executar subagente no cliente titular.".to_owned())
                }
            }
        })
    }
}

fn budget_stop_reason(stop: AgentLoopStop) -> Option<&'static str> {
    match stop {
        AgentLoopStop::TimeLimit => Some("Limite de tempo do subagente atingido."),
        AgentLoopStop::TokenLimit => Some("Limite de tokens do subagente atingido."),
        AgentLoopStop::TurnLimit => Some("Limite de turnos do subagente atingido."),
        AgentLoopStop::ToolLimit => {
            Some("Limite de chamadas de ferramentas do subagente atingido.")
        }
        AgentLoopStop::RepeatedFailedTool => {
            Some("Subagente interrompido por falhas repetidas em ferramenta.")
        }
        AgentLoopStop::NoProgress => Some("Subagente interrompido por falta de progresso."),
        AgentLoopStop::ProviderCompleted
        | AgentLoopStop::ProviderTruncated
        | AgentLoopStop::ProviderFiltered
        | AgentLoopStop::Cancelled => None,
    }
}

fn format_budget_stop_error(
    reason: &str,
    partial_text: &str,
    dropped_messages: usize,
    max_result_chars: usize,
) -> String {
    let mut out = reason.to_owned();
    if dropped_messages > 0 {
        out.push_str(&format!(
            " ({dropped_messages} instrução(ões) pendente(s) na fila não executada(s))."
        ));
    }
    let trimmed = partial_text.trim();
    if !trimmed.is_empty() {
        let cap = max_result_chars.saturating_sub(out.chars().count().saturating_add(32));
        if cap > 0 {
            let clipped: String = trimmed.chars().take(cap).collect();
            out.push_str("\n\nResultado parcial:\n");
            out.push_str(&clipped);
        }
    }
    out
}

fn last_assistant_text(messages: &[ProviderMessage]) -> Option<String> {
    messages.iter().rev().find_map(|msg| {
        if msg.role == "assistant" && !msg.content.trim().is_empty() {
            Some(msg.content.trim().to_owned())
        } else {
            None
        }
    })
}

struct SubagentEntry {
    info: SubagentInfo,
    /// `None` while still `Queued`; set when the concurrency slot is acquired.
    started_at: Option<Instant>,
    prior_elapsed: Duration,
    finished_at: Option<Instant>,
    paused_at: Option<Instant>,
    paused_duration: Duration,
    has_slot: bool,
    collected: bool,
    /// The run saw nothing left to process and is ending: no more messages.
    closing: bool,
    /// The parent was already told this finished subagent awaits collection.
    announced: bool,
    turn_had_breakdown: bool,
    cancel: CancellationToken,
    pause: PauseGate,
    steer: SteerInbox,
    followup_queue: VecDeque<String>,
    done_tx: watch::Sender<bool>,
    _done_rx: watch::Receiver<bool>,
    saved_conversation: Vec<ProviderMessage>,
    saved_channel_anchors: Vec<(usize, crate::OperatingMode, String)>,
    saved_warm_caches: Vec<crate::context::WarmCacheEntry>,
    saved_config: SubagentSavedConfig,
    worktree: Option<WorktreeHandle>,
}

impl SubagentEntry {
    fn active_elapsed_ms(&self) -> u64 {
        let current = match self.started_at {
            Some(started) => {
                let active_end = self.finished_at.unwrap_or_else(Instant::now);
                let wall = active_end.saturating_duration_since(started);
                let current_pause = self.paused_at.map_or(Duration::ZERO, |at| {
                    active_end.saturating_duration_since(at)
                });
                let total_paused = self.paused_duration.saturating_add(current_pause);
                wall.saturating_sub(total_paused)
            }
            None => Duration::ZERO,
        };
        self.prior_elapsed.saturating_add(current).as_millis() as u64
    }

    fn snapshot(&self) -> SubagentInfo {
        let mut info = self.info.clone();
        info.elapsed_ms = self.active_elapsed_ms();
        info.pending_steers = self.steer.len();
        info.queued_messages = self.followup_queue.len();
        info
    }
}

fn append_capped_utf8(dst: &mut String, chunk: &str, max_bytes: usize) {
    dst.push_str(chunk);
    if dst.len() > max_bytes {
        let mut cut = dst.len() - max_bytes;
        while !dst.is_char_boundary(cut) && cut < dst.len() {
            cut += 1;
        }
        dst.drain(..cut);
    }
}

type ChangeCallback = Arc<dyn Fn(Vec<SubagentInfo>) + Send + Sync>;
type UsageCallback = Arc<dyn Fn(SubagentUsageDelta) + Send + Sync>;
type NoticeCallback = Arc<dyn Fn(String) + Send + Sync>;

struct RegistryInner {
    entries: Vec<SubagentEntry>,
    spawner: Option<Arc<dyn SubagentSpawner>>,
    client_factory: Option<Arc<dyn SubagentClientFactory>>,
    on_change: Option<ChangeCallback>,
    on_usage: Option<UsageCallback>,
    on_notice: Option<NoticeCallback>,
    default_mode: crate::OperatingMode,
    spilled_artifacts: Vec<crate::context::ArtifactHandle>,
    spilled_artifact_ids: std::collections::HashSet<String>,
    last_emit_at: Option<Instant>,
}

/// Session-scoped live registry of ad-hoc subagents (up to 6 concurrent).
/// How a parent's wait on one subagent ended (see `SubagentRegistry::wait_all`).
#[derive(Clone, Debug)]
pub enum SubagentWait {
    Done(Box<SubagentInfo>),
    /// The registry no longer knows the subagent.
    Gone,
    /// The user wrote to the parent first: the subagent is still running in the background.
    Released,
    /// The caller's wait was cancelled (e.g., CodeMode cell timeout or parent cancel) while the
    /// subagent had not reached a terminal status yet.
    WaitCancelled(Box<SubagentInfo>),
}

/// Tool result for a subagent the parent stopped waiting for because the user wrote to it.
fn released_wait_text(id: &str) -> String {
    format!(
        "O usuário enviou uma mensagem durante a espera: o subagente {id} segue trabalhando em segundo plano. Atenda a mensagem e depois use subagent_control (status ou wait) para acompanhar ou recolher o resultado."
    )
}

/// Tool result for one finished wait; `Err` carries the failure text.
fn subagent_wait_result(id: &str, waited: &SubagentWait) -> Result<String, String> {
    match waited {
        SubagentWait::Done(info) => {
            let (ok, text) = format_subagent_outcome(info);
            if ok {
                Ok(text)
            } else {
                Err(text)
            }
        }
        SubagentWait::Gone => Err(format!("Subagente {id} desapareceu.")),
        SubagentWait::Released => Ok(released_wait_text(id)),
        SubagentWait::WaitCancelled(info) => Err(format!(
            "[subagent {} · {}] espera interrompida/cancelada enquanto status={:?} · {}",
            info.id, info.role, info.status, info.activity
        )),
    }
}

#[derive(Clone)]
pub struct SubagentRegistry {
    inner: Arc<Mutex<RegistryInner>>,
    next_id: Arc<AtomicU64>,
    slots: Arc<Semaphore>,
    total_tokens_spent: Arc<AtomicU64>,
}

impl Default for SubagentRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl PartialEq for SubagentRegistry {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}
impl Eq for SubagentRegistry {}

impl std::fmt::Debug for SubagentRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubagentRegistry").finish()
    }
}

fn unpause_subagent_entry(e: &mut SubagentEntry, slots_free: bool, running_activity: &str) {
    if let Some(paused_at) = e.paused_at.take() {
        e.paused_duration = e.paused_duration.saturating_add(paused_at.elapsed());
    }
    e.has_slot = e.pause.has_permit();
    e.pause.resume();
    if e.has_slot || slots_free {
        e.info.status = SubagentStatus::Running;
        e.info.activity = running_activity.to_owned();
    } else {
        e.info.status = SubagentStatus::Queued;
        e.info.activity = "Aguardando vaga…".to_owned();
    }
}

impl SubagentRegistry {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(RegistryInner {
                entries: Vec::new(),
                spawner: None,
                client_factory: None,
                on_change: None,
                on_usage: None,
                on_notice: None,
                default_mode: crate::OperatingMode::Auto,
                spilled_artifacts: Vec::new(),
                spilled_artifact_ids: std::collections::HashSet::new(),
                last_emit_at: None,
            })),
            next_id: Arc::new(AtomicU64::new(1)),
            slots: Arc::new(Semaphore::new(MAX_CONCURRENT_SUBAGENTS)),
            total_tokens_spent: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn set_on_change(&self, cb: ChangeCallback) {
        lock_mutex(&self.inner).on_change = Some(cb);
    }

    pub fn set_on_usage(&self, cb: UsageCallback) {
        lock_mutex(&self.inner).on_usage = Some(cb);
    }

    pub fn set_on_notice(&self, cb: NoticeCallback) {
        lock_mutex(&self.inner).on_notice = Some(cb);
    }

    pub fn emit_notice(&self, message: String) {
        let cb = lock_mutex(&self.inner).on_notice.clone();
        if let Some(cb) = cb {
            cb(message);
        }
    }

    pub fn set_client_factory(&self, factory: Arc<dyn SubagentClientFactory>) {
        lock_mutex(&self.inner).client_factory = Some(factory);
    }

    pub fn client_factory(&self) -> Option<Arc<dyn SubagentClientFactory>> {
        lock_mutex(&self.inner).client_factory.clone()
    }

    pub fn total_tokens_spent(&self) -> u64 {
        self.total_tokens_spent.load(Ordering::Relaxed)
    }

    pub(crate) fn record_spilled_artifact(&self, handle: crate::context::ArtifactHandle) {
        let mut guard = lock_mutex(&self.inner);
        if guard.spilled_artifact_ids.insert(handle.id.clone()) {
            guard.spilled_artifacts.push(handle);
        }
    }

    pub(crate) fn has_spilled_artifact(&self, id: &str) -> bool {
        lock_mutex(&self.inner).spilled_artifact_ids.contains(id)
    }

    pub(crate) fn spilled_artifacts_since(
        &self,
        offset: usize,
    ) -> (Vec<crate::context::ArtifactHandle>, usize) {
        let guard = lock_mutex(&self.inner);
        let len = guard.spilled_artifacts.len();
        let start = if offset <= len { offset } else { 0 };
        (guard.spilled_artifacts[start..].to_vec(), len)
    }

    #[cfg(test)]
    pub(crate) fn spilled_artifacts(&self) -> Vec<crate::context::ArtifactHandle> {
        lock_mutex(&self.inner).spilled_artifacts.clone()
    }

    pub(super) fn set_spawner(
        &self,
        spawner: Arc<dyn SubagentSpawner>,
        mode: crate::OperatingMode,
    ) {
        let mut guard = lock_mutex(&self.inner);
        guard.spawner = Some(spawner);
        guard.default_mode = mode;
    }

    pub fn list(&self) -> Vec<SubagentInfo> {
        let guard = lock_mutex(&self.inner);
        guard.entries.iter().map(SubagentEntry::snapshot).collect()
    }

    pub fn get(&self, id: &str) -> Option<SubagentInfo> {
        let guard = lock_mutex(&self.inner);
        guard
            .entries
            .iter()
            .find(|e| e.info.id == id)
            .map(SubagentEntry::snapshot)
    }

    fn emit_change(&self) {
        let (cb, snap) = {
            let mut guard = lock_mutex(&self.inner);
            let Some(cb) = guard.on_change.clone() else {
                return;
            };
            guard.last_emit_at = Some(Instant::now());
            let snap: Vec<SubagentInfo> =
                guard.entries.iter().map(SubagentEntry::snapshot).collect();
            (cb, snap)
        };
        cb(snap);
    }

    /// Global emission throttle across all concurrent subagents for non-urgent streaming text/
    /// thinking deltas, preventing N parallel subagents from multiplying full-snapshot clones.
    fn emit_change_throttled(&self, min_interval: Duration) -> bool {
        let (cb, snap) = {
            let mut guard = lock_mutex(&self.inner);
            let Some(cb) = guard.on_change.clone() else {
                return false;
            };
            let now = Instant::now();
            if guard
                .last_emit_at
                .is_some_and(|last| now.saturating_duration_since(last) < min_interval)
            {
                return false;
            }
            guard.last_emit_at = Some(now);
            let snap: Vec<SubagentInfo> =
                guard.entries.iter().map(SubagentEntry::snapshot).collect();
            (cb, snap)
        };
        cb(snap);
        true
    }

    /// Spawns a new subagent running on a tokio task (bounded by `MAX_CONCURRENT_SUBAGENTS`).
    pub fn spawn(
        &self,
        req: SubagentSpawnRequest,
        parent_cancel: Option<CancellationToken>,
    ) -> Result<String, String> {
        let (spawner, mode) = {
            let guard = lock_mutex(&self.inner);
            let Some(spawner) = guard.spawner.clone() else {
                return Err("Subagentes indisponíveis neste contexto de execução.".to_owned());
            };
            let mode = guard.default_mode;
            (spawner, mode)
        };

        let n = self.next_id.fetch_add(1, Ordering::Relaxed);
        let id = format!("sub-{n}");
        let role = {
            let trimmed = req.role.trim();
            if trimmed.is_empty() {
                format!("Subagente {n}")
            } else {
                trimmed.chars().take(64).collect()
            }
        };
        let prompt_summary: String = req
            .prompt
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("")
            .trim()
            .chars()
            .take(180)
            .collect();
        let max_turns = if req.max_turns == 0 {
            DEFAULT_SUBAGENT_MAX_TURNS
        } else {
            req.max_turns
        };
        let max_result_chars = effective_max_result_chars(req.max_result_chars);
        let fork_messages = if req.fork_context {
            req.fork_messages
        } else {
            None
        };
        let was_forked = fork_messages.is_some();
        let saved_config = SubagentSavedConfig {
            role: role.clone(),
            readonly: req.readonly,
            max_turns,
            model_tier: req.model_tier,
            isolation: req.isolation,
            output_format: req.output_format,
            max_result_chars,
            max_tokens: req.max_tokens,
            timeout_ms: req.timeout_ms,
            was_forked,
        };

        let cancel = CancellationToken::new();
        let pause = PauseGate::with_slots(Arc::clone(&self.slots));
        let steer = SteerInbox::default();
        let (done_tx, done_rx) = watch::channel(false);

        let entry = SubagentEntry {
            info: SubagentInfo {
                id: id.clone(),
                role: role.clone(),
                prompt_summary,
                mode,
                status: SubagentStatus::Queued,
                activity: "Aguardando vaga…".to_owned(),
                steps: Vec::new(),
                live_text: String::new(),
                thinking: false,
                live_thinking: String::new(),
                result: None,
                error: None,
                elapsed_ms: 0,
                input_tokens: 0,
                output_tokens: 0,
                uncached_input_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
                provider: None,
                model: None,
                model_tier: req.model_tier,
                worktree_path: None,
                turns_used: 0,
                max_turns,
                total_steps: 0,
                update_seq: 1,
                tool_call_id: req.tool_call_id,
                pending_steers: 0,
                queued_messages: 0,
            },
            started_at: None,
            prior_elapsed: Duration::ZERO,
            finished_at: None,
            paused_at: None,
            paused_duration: Duration::ZERO,
            has_slot: false,
            collected: false,
            closing: false,
            announced: false,
            turn_had_breakdown: false,
            cancel: cancel.clone(),
            pause: pause.clone(),
            steer: steer.clone(),
            followup_queue: VecDeque::new(),
            done_tx: done_tx.clone(),
            _done_rx: done_rx.clone(),
            saved_conversation: Vec::new(),
            saved_channel_anchors: Vec::new(),
            saved_warm_caches: Vec::new(),
            saved_config,
            worktree: None,
        };

        {
            let mut guard = lock_mutex(&self.inner);
            guard.entries.push(entry);
            prune_retained_entries(&mut guard.entries);
        }
        self.emit_change();

        let run_args = SubagentRunArgs {
            id: id.clone(),
            role,
            prompt: req.prompt,
            readonly: req.readonly,
            max_turns,
            model_tier: req.model_tier,
            isolation: req.isolation,
            output_format: req.output_format,
            max_result_chars,
            fork_messages,
            fork_channel_anchors: req.fork_channel_anchors,
            max_tokens: req.max_tokens,
            timeout_ms: req.timeout_ms,
            resume_messages: None,
            resume_channel_anchors: Vec::new(),
            resume_warm_caches: Vec::new(),
            previous_provider: None,
            previous_model: None,
            was_forked,
            existing_worktree: None,
            cancel: cancel.clone(),
            pause: pause.clone(),
            steer,
            registry: self.clone(),
        };

        self.spawn_entry_task(
            id.clone(),
            spawner,
            run_args,
            cancel,
            pause,
            done_rx,
            parent_cancel,
        );

        Ok(id)
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_entry_task(
        &self,
        task_id: String,
        spawner: Arc<dyn SubagentSpawner>,
        run_args: SubagentRunArgs,
        cancel: CancellationToken,
        pause: PauseGate,
        done_rx: watch::Receiver<bool>,
        parent_cancel: Option<CancellationToken>,
    ) {
        // Cascade cancellation from parent to child, without child cancelling parent.
        if let Some(parent) = parent_cancel {
            let child_c = cancel.clone();
            let mut done_c = done_rx;
            tokio::spawn(async move {
                tokio::select! {
                    _ = parent.cancelled() => child_c.cancel(),
                    _ = done_c.wait_for(|&done| done) => {}
                }
            });
        }

        let reg = self.clone();
        let slots = Arc::clone(&self.slots);

        struct SubagentTaskGuard {
            reg: SubagentRegistry,
            id: String,
            pause: PauseGate,
            finished: bool,
        }

        impl Drop for SubagentTaskGuard {
            fn drop(&mut self) {
                if !self.finished {
                    self.pause.release_permit();
                    self.reg.finish_entry(
                        &self.id,
                        SubagentStatus::Failed,
                        None,
                        Some("Subagente interrompido por erro interno (panic).".to_owned()),
                    );
                }
            }
        }

        tokio::spawn(async move {
            let mut task_guard = SubagentTaskGuard {
                reg: reg.clone(),
                id: task_id.clone(),
                pause: pause.clone(),
                finished: false,
            };
            // A paused subagent never holds a concurrency slot (up to 6 parallel):
            // it waits out the pause first, and gives the slot back when the pause
            // arrived while it was queued for one.
            let permit = loop {
                if !pause.wait_if_paused(&cancel).await {
                    reg.finish_entry(
                        &task_id,
                        SubagentStatus::Cancelled,
                        None,
                        Some("Cancelado".into()),
                    );
                    task_guard.finished = true;
                    return;
                }
                let permit = tokio::select! {
                    _ = cancel.cancelled() => None,
                    p = Arc::clone(&slots).acquire_owned() => p.ok(),
                };
                let Some(permit) = permit.filter(|_| !cancel.is_cancelled()) else {
                    reg.finish_entry(
                        &task_id,
                        SubagentStatus::Cancelled,
                        None,
                        Some("Cancelado".into()),
                    );
                    task_guard.finished = true;
                    return;
                };
                if !pause.is_paused() {
                    break permit;
                }
            };
            pause.store_permit(permit);
            reg.mark_running(&task_id);

            let outcome = spawner.run(run_args).await;
            pause.release_permit();
            match outcome {
                Ok(text) => {
                    if cancel.is_cancelled() {
                        reg.finish_entry(
                            &task_id,
                            SubagentStatus::Cancelled,
                            None,
                            Some("Cancelado".into()),
                        );
                    } else {
                        reg.finish_entry(&task_id, SubagentStatus::Completed, Some(text), None);
                    }
                }
                Err(err) => {
                    let status = if cancel.is_cancelled() {
                        SubagentStatus::Cancelled
                    } else {
                        SubagentStatus::Failed
                    };
                    reg.finish_entry(&task_id, status, None, Some(err));
                }
            }
            task_guard.finished = true;
        });
    }

    pub fn set_provider_and_model(&self, id: &str, provider: &str, model: &str) {
        {
            let mut guard = lock_mutex(&self.inner);
            if let Some(e) = guard.entries.iter_mut().find(|e| e.info.id == id) {
                e.info.provider = Some(provider.to_owned());
                e.info.model = Some(model.to_owned());
            }
        }
        self.emit_change();
    }

    fn set_worktree(&self, id: &str, wt: WorktreeHandle) {
        {
            let mut guard = lock_mutex(&self.inner);
            if let Some(e) = guard.entries.iter_mut().find(|e| e.info.id == id) {
                e.info.worktree_path = Some(wt.wt_root.to_string_lossy().into_owned());
                e.worktree = Some(wt);
            }
        }
        self.emit_change();
    }

    fn clear_worktree(&self, id: &str) {
        {
            let mut guard = lock_mutex(&self.inner);
            if let Some(e) = guard.entries.iter_mut().find(|e| e.info.id == id) {
                e.info.worktree_path = None;
                e.worktree = None;
            }
        }
        self.emit_change();
    }

    #[cfg(test)]
    fn save_conversation(&self, id: &str, conv: Vec<ProviderMessage>) {
        self.save_conversation_with_anchors(id, conv, Vec::new(), Vec::new());
    }

    fn save_conversation_with_anchors(
        &self,
        id: &str,
        conv: Vec<ProviderMessage>,
        anchors: Vec<(usize, crate::OperatingMode, String)>,
        warm_caches: Vec<crate::context::WarmCacheEntry>,
    ) {
        let mut guard = lock_mutex(&self.inner);
        if let Some(e) = guard.entries.iter_mut().find(|e| e.info.id == id) {
            e.saved_conversation = conv;
            e.saved_channel_anchors = anchors;
            e.saved_warm_caches = warm_caches;
        }
        prune_retained_conversations(&mut guard.entries);
    }

    fn mark_running(&self, id: &str) {
        {
            let mut guard = lock_mutex(&self.inner);
            if let Some(e) = guard.entries.iter_mut().find(|e| e.info.id == id) {
                e.has_slot = true;
                if e.started_at.is_none() {
                    e.started_at = Some(Instant::now());
                }
                if !e.info.status.is_terminal() {
                    e.info.status = if e.pause.is_paused() {
                        SubagentStatus::Paused
                    } else {
                        SubagentStatus::Running
                    };
                    if e.info.activity == "Aguardando vaga…" {
                        e.info.activity = "Iniciando…".to_owned();
                    }
                    e.info.update_seq = e.info.update_seq.saturating_add(1);
                }
            }
        }
        self.emit_change();
    }

    fn append_live_separator(&self, id: &str) {
        {
            let mut guard = lock_mutex(&self.inner);
            if let Some(e) = guard.entries.iter_mut().find(|e| e.info.id == id) {
                if !e.info.live_text.trim().is_empty() {
                    e.info.live_text.push_str("\n\n---\n\n");
                }
            }
        }
        self.emit_change();
    }

    pub fn reset(&self) {
        let worktrees: Vec<WorktreeHandle> = {
            let mut guard = lock_mutex(&self.inner);
            let mut wts = Vec::new();
            for e in &mut guard.entries {
                if !e.info.status.is_terminal() {
                    e.pause.resume();
                    e.cancel.cancel();
                }
                if let Some(wt) = e.worktree.take() {
                    wts.push(wt);
                }
                let _ = e.done_tx.send(true);
            }
            guard.entries.clear();
            guard.spilled_artifacts.clear();
            guard.spilled_artifact_ids.clear();
            wts
        };
        self.total_tokens_spent.store(0, Ordering::Relaxed);
        self.emit_change();
        if !worktrees.is_empty() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let mut pruned_repos = std::collections::HashSet::new();
                    for wt in worktrees {
                        if wt.wt_root.exists() {
                            let wt_str = wt.wt_root.to_string_lossy().into_owned();
                            let _ = run_git_checked(
                                &wt.repo_toplevel,
                                &["worktree", "remove", "--force", &wt_str],
                            )
                            .await;
                            pruned_repos.insert(wt.repo_toplevel);
                        }
                    }
                    for repo_toplevel in pruned_repos {
                        if repo_toplevel.exists() {
                            let _ = run_git_checked(&repo_toplevel, &["worktree", "prune"]).await;
                        }
                    }
                });
            }
        }
    }

    fn mark_collected(&self, ids: &[String]) {
        if ids.is_empty() {
            return;
        }
        let mut guard = lock_mutex(&self.inner);
        for e in &mut guard.entries {
            if ids.iter().any(|id| id == &e.info.id) && e.info.status.is_terminal() {
                e.collected = true;
            }
        }
    }

    pub fn set_activity(&self, id: &str, activity: &str) {
        {
            let mut guard = lock_mutex(&self.inner);
            if let Some(e) = guard.entries.iter_mut().find(|e| e.info.id == id) {
                e.info.activity = activity.to_owned();
            }
        }
        self.emit_change();
    }

    fn pop_queued_message(&self, id: &str) -> Option<String> {
        let msg = {
            let mut guard = lock_mutex(&self.inner);
            let e = guard.entries.iter_mut().find(|e| e.info.id == id)?;
            let next = e.followup_queue.pop_front();
            e.info.queued_messages = e.followup_queue.len();
            next
        };
        if msg.is_some() {
            self.emit_change();
        }
        msg
    }

    fn finish_entry(
        &self,
        id: &str,
        status: SubagentStatus,
        result: Option<String>,
        error: Option<String>,
    ) {
        let done_tx = {
            let mut guard = lock_mutex(&self.inner);
            let Some(e) = guard.entries.iter_mut().find(|e| e.info.id == id) else {
                return;
            };
            let now = Instant::now();
            if let Some(paused_at) = e.paused_at.take() {
                e.paused_duration = e
                    .paused_duration
                    .saturating_add(now.saturating_duration_since(paused_at));
            }
            e.has_slot = false;
            e.pause.release_permit();
            e.info.status = status;
            e.info.thinking = false;
            e.info.activity = match status {
                SubagentStatus::Completed => "Concluído".to_owned(),
                SubagentStatus::Cancelled => "Cancelado".to_owned(),
                SubagentStatus::Failed => "Falhou".to_owned(),
                _ => e.info.activity.clone(),
            };
            e.finished_at = Some(now);
            let final_elapsed = e.active_elapsed_ms();
            for step in &mut e.info.steps {
                if step.running {
                    step.running = false;
                    if step.duration_ms == 0 {
                        step.duration_ms = final_elapsed.saturating_sub(step.started_elapsed_ms);
                    }
                }
            }
            if let Some(text) = result {
                let clipped: String = text.chars().take(e.saved_config.max_result_chars).collect();
                e.info.result = Some(clipped);
                // Once final `result` is stored, drop streaming buffers to avoid cloning up to
                // 20 KiB per finished subagent on every subsequent `emit_change`.
                e.info.live_text.clear();
                e.info.live_text.shrink_to_fit();
                e.info.live_thinking.clear();
                e.info.live_thinking.shrink_to_fit();
            }
            if let Some(err) = error {
                e.info.error = Some(err);
            }
            let tx = e.done_tx.clone();
            prune_retained_entries(&mut guard.entries);
            tx
        };
        let _ = done_tx.send(true);
        self.emit_change();
    }

    /// Updates live status/steps/text from a child `EventKind`. Returns `true` when
    /// an immediate UI notification is warranted (status/step transition).
    fn apply_child_event(&self, id: &str, kind: &EventKind) -> bool {
        let mut usage_delta: Option<(UsageCallback, SubagentUsageDelta)> = None;
        let urgent = {
            let mut guard = lock_mutex(&self.inner);
            let on_usage = guard.on_usage.clone();
            let Some(e) = guard.entries.iter_mut().find(|e| e.info.id == id) else {
                return false;
            };
            e.info.update_seq = e.info.update_seq.saturating_add(1);
            match kind {
                EventKind::ThinkingStarted => {
                    e.info.thinking = true;
                    e.info.live_thinking.clear();
                    e.info.activity = "Pensando…".to_owned();
                    true
                }
                EventKind::ReasoningDelta { text } => {
                    if !text.is_empty() {
                        e.info.thinking = true;
                        append_capped_utf8(
                            &mut e.info.live_thinking,
                            text,
                            MAX_LIVE_THINKING_BYTES,
                        );
                        if e.info.activity.is_empty()
                            || e.info.activity == "Iniciando…"
                            || e.info.activity == "Conectando ao modelo…"
                        {
                            e.info.activity = "Pensando…".to_owned();
                        }
                    }
                    false
                }
                EventKind::ThinkingEnded => {
                    e.info.thinking = false;
                    true
                }
                EventKind::ProviderPhase { phase, detail, .. } => {
                    if matches!(
                        phase,
                        crate::ProviderPhase::Connecting | crate::ProviderPhase::PreparingTool
                    ) {
                        e.info.thinking = false;
                    }
                    e.info.activity = match (phase, detail.as_deref()) {
                        (crate::ProviderPhase::Connecting, _) => "Conectando ao modelo…".to_owned(),
                        (crate::ProviderPhase::PreparingTool, Some(d)) if !d.is_empty() => {
                            format!("Preparando {d}")
                        }
                        (crate::ProviderPhase::PreparingTool, _) => {
                            "Preparando ferramenta…".to_owned()
                        }
                        (crate::ProviderPhase::FirstSemantic, _) if e.info.thinking => {
                            "Pensando…".to_owned()
                        }
                        (crate::ProviderPhase::FirstSemantic, _) => "Respondendo…".to_owned(),
                        (_, Some(d)) if !d.is_empty() => d.to_owned(),
                        _ => e.info.activity.clone(),
                    };
                    true
                }
                EventKind::ToolStarted {
                    call_id,
                    name,
                    arguments,
                    ..
                } => {
                    e.info.thinking = false;
                    let started_elapsed_ms = e.active_elapsed_ms();
                    let target = short_tool_target(name, arguments);
                    e.info.activity = if target.is_empty() {
                        format!("Executando {name}")
                    } else {
                        format!("{name} · {target}")
                    };
                    e.info.total_steps = e.info.total_steps.saturating_add(1);
                    if e.info.steps.len() >= MAX_SUBAGENT_STEPS_STORED {
                        e.info.steps.remove(0);
                    }
                    e.info.steps.push(SubagentStep {
                        id: call_id.clone(),
                        name: name.clone(),
                        target,
                        running: true,
                        is_error: false,
                        duration_ms: 0,
                        preview: String::new(),
                        started_elapsed_ms,
                    });
                    true
                }
                EventKind::ToolProgress {
                    call_id, preview, ..
                } => {
                    let line = preview.trim();
                    if !line.is_empty() {
                        if let Some(step) = e.info.steps.iter_mut().rev().find(|s| s.id == *call_id)
                        {
                            step.preview = line.chars().take(160).collect();
                        }
                        e.info.activity = line.chars().take(120).collect();
                    }
                    false
                }
                EventKind::ToolOutput {
                    call_id, output, ..
                } => {
                    if let Some(step) = e.info.steps.iter_mut().rev().find(|s| s.id == *call_id) {
                        let first = output
                            .lines()
                            .find(|l| !l.trim().is_empty())
                            .unwrap_or("")
                            .trim();
                        step.preview = first.chars().take(160).collect();
                    }
                    false
                }
                EventKind::ToolFinished {
                    call_id,
                    success,
                    duration_ms,
                    ..
                } => {
                    if let Some(step) = e.info.steps.iter_mut().rev().find(|s| s.id == *call_id) {
                        step.running = false;
                        step.is_error = !*success;
                        step.duration_ms = *duration_ms;
                    }
                    e.info.pending_steers = e.steer.len();
                    true
                }
                EventKind::AssistantTextDelta { text } => {
                    e.info.thinking = false;
                    append_capped_utf8(&mut e.info.live_text, text, MAX_LIVE_TEXT_BYTES);
                    if matches!(
                        e.info.activity.as_str(),
                        "Iniciando…" | "Pensando…" | "Conectando ao modelo…" | "Respondendo…"
                    ) {
                        e.info.activity = "Escrevendo resposta…".to_owned();
                    }
                    false
                }
                EventKind::UsageBreakdown { usage } | EventKind::CumulativeUsage { usage } => {
                    e.turn_had_breakdown = true;
                    let total_in = usage.total_input_tokens();
                    let total_out = usage.output_tokens;
                    e.info.uncached_input_tokens = e
                        .info
                        .uncached_input_tokens
                        .saturating_add(usage.uncached_input_tokens);
                    e.info.cache_read_tokens = e
                        .info
                        .cache_read_tokens
                        .saturating_add(usage.cache_read_tokens);
                    e.info.cache_write_tokens = e
                        .info
                        .cache_write_tokens
                        .saturating_add(usage.cache_write_tokens);
                    e.info.reasoning_tokens = e
                        .info
                        .reasoning_tokens
                        .saturating_add(usage.reasoning_tokens);
                    e.info.input_tokens = e.info.input_tokens.saturating_add(total_in);
                    e.info.output_tokens = e.info.output_tokens.saturating_add(total_out);
                    self.total_tokens_spent
                        .fetch_add(total_in.saturating_add(total_out), Ordering::Relaxed);
                    if let Some(cb) = on_usage {
                        usage_delta = Some((
                            cb,
                            SubagentUsageDelta {
                                uncached_input_tokens: usage.uncached_input_tokens,
                                cache_read_tokens: usage.cache_read_tokens,
                                cache_write_tokens: usage.cache_write_tokens,
                                output_tokens: total_out,
                                reasoning_tokens: usage.reasoning_tokens,
                                provider: e.info.provider.clone(),
                                model: e.info.model.clone(),
                            },
                        ));
                    }
                    true
                }
                EventKind::Usage {
                    input_tokens,
                    output_tokens,
                } => {
                    e.info.turns_used = e.info.turns_used.saturating_add(1);
                    if !std::mem::take(&mut e.turn_had_breakdown) {
                        e.info.input_tokens = e.info.input_tokens.saturating_add(*input_tokens);
                        e.info.output_tokens = e.info.output_tokens.saturating_add(*output_tokens);
                        e.info.uncached_input_tokens =
                            e.info.uncached_input_tokens.saturating_add(*input_tokens);
                        self.total_tokens_spent.fetch_add(
                            input_tokens.saturating_add(*output_tokens),
                            Ordering::Relaxed,
                        );
                        if let Some(cb) = on_usage {
                            usage_delta = Some((
                                cb,
                                SubagentUsageDelta {
                                    uncached_input_tokens: *input_tokens,
                                    cache_read_tokens: 0,
                                    cache_write_tokens: 0,
                                    output_tokens: *output_tokens,
                                    reasoning_tokens: 0,
                                    provider: e.info.provider.clone(),
                                    model: e.info.model.clone(),
                                },
                            ));
                        }
                    }
                    true
                }
                _ => false,
            }
        };
        if let Some((cb, delta)) = usage_delta {
            cb(delta);
        }
        urgent
    }

    pub fn pause(&self, id: &str) -> Result<(), String> {
        {
            let mut guard = lock_mutex(&self.inner);
            let e = guard
                .entries
                .iter_mut()
                .find(|e| e.info.id == id)
                .ok_or_else(|| format!("Subagente \"{id}\" não encontrado."))?;
            if e.info.status.is_terminal() {
                return Err(format!("Subagente \"{id}\" já terminou."));
            }
            e.pause.pause();
            if e.paused_at.is_none() {
                e.paused_at = Some(Instant::now());
            }
            e.info.status = SubagentStatus::Paused;
            e.info.activity = "Pausado".to_owned();
        }
        self.emit_change();
        Ok(())
    }

    pub fn resume(&self, id: &str) -> Result<(), String> {
        self.resume_with_message(id, None, None).map(|_| ())
    }

    pub fn resume_with_message(
        &self,
        id: &str,
        message: Option<String>,
        parent_cancel: Option<CancellationToken>,
    ) -> Result<SubagentResumeOutcome, String> {
        let trimmed = message
            .map(|m| m.trim().to_owned())
            .filter(|m| !m.is_empty());
        let slots_free = self.slots.available_permits() > 0;
        let relaunch = {
            let mut guard = lock_mutex(&self.inner);
            let spawner_opt = guard.spawner.clone();
            let e = guard
                .entries
                .iter_mut()
                .find(|e| e.info.id == id)
                .ok_or_else(|| format!("Subagente \"{id}\" não encontrado."))?;
            if !e.info.status.is_terminal() {
                if let Some(msg) = trimmed {
                    if e.closing {
                        return Err(format!("Subagente \"{id}\" está concluindo; repita o resume com 'message' em instantes."));
                    }
                    if !e.steer.push(msg) {
                        return Err("Caixa de intervenção do subagente está cheia.".to_owned());
                    }
                    e.info.pending_steers = e.steer.len();
                    if e.pause.is_paused() {
                        unpause_subagent_entry(e, slots_free, "Retomando com nova instrução…");
                    } else {
                        let outcome = SubagentResumeOutcome::Steered;
                        drop(guard);
                        self.emit_change();
                        return Ok(outcome);
                    }
                } else if e.info.status == SubagentStatus::Paused {
                    unpause_subagent_entry(e, slots_free, "Retomando…");
                } else {
                    return Ok(SubagentResumeOutcome::AlreadyActive);
                }
                drop(guard);
                self.emit_change();
                return Ok(SubagentResumeOutcome::Unpaused);
            }

            let Some(msg) = trimmed else {
                return Err(format!(
                    "Subagente \"{id}\" já terminou. Passe 'message' em resume para continuar a partir do histórico salvo."
                ));
            };
            let Some(spawner) = spawner_opt else {
                return Err("Subagentes indisponíveis neste contexto de execução.".to_owned());
            };
            let cancel = CancellationToken::new();
            let pause = PauseGate::with_slots(Arc::clone(&self.slots));
            let steer = SteerInbox::default();
            let (done_tx, done_rx) = watch::channel(false);

            e.prior_elapsed = Duration::from_millis(e.active_elapsed_ms());
            e.started_at = None;
            e.finished_at = None;
            e.paused_at = None;
            e.paused_duration = Duration::ZERO;
            e.has_slot = false;
            e.collected = false;
            e.closing = false;
            e.announced = false;
            e.turn_had_breakdown = false;
            e.cancel = cancel.clone();
            e.pause = pause.clone();
            e.steer = steer.clone();
            e.done_tx = done_tx;
            e._done_rx = done_rx.clone();
            e.info.status = SubagentStatus::Queued;
            e.info.activity = "Retomando com nova instrução…".to_owned();
            e.info.error = None;
            e.info.result = None;
            e.info.update_seq = e.info.update_seq.saturating_add(1);
            if !e.info.live_text.trim().is_empty() {
                e.info.live_text.push_str("\n\n---\n\n");
            }
            let saved = e.saved_config.clone();
            e.info.max_turns = e.info.turns_used.saturating_add(saved.max_turns);
            let has_history = !e.saved_conversation.is_empty();
            let run_args = SubagentRunArgs {
                id: id.to_owned(),
                role: saved.role,
                prompt: msg,
                readonly: saved.readonly,
                max_turns: saved.max_turns,
                model_tier: saved.model_tier,
                isolation: saved.isolation,
                output_format: saved.output_format,
                max_result_chars: saved.max_result_chars,
                fork_messages: None,
                fork_channel_anchors: Vec::new(),
                max_tokens: saved.max_tokens,
                timeout_ms: saved.timeout_ms,
                resume_messages: has_history.then(|| e.saved_conversation.clone()),
                resume_channel_anchors: if has_history {
                    e.saved_channel_anchors.clone()
                } else {
                    Vec::new()
                },
                resume_warm_caches: if has_history {
                    e.saved_warm_caches.clone()
                } else {
                    Vec::new()
                },
                previous_provider: e.info.provider.clone(),
                previous_model: e.info.model.clone(),
                was_forked: saved.was_forked,
                existing_worktree: e.worktree.clone(),
                cancel: cancel.clone(),
                pause: pause.clone(),
                steer,
                registry: self.clone(),
            };
            (spawner, run_args, cancel, pause, done_rx, has_history)
        };
        self.emit_change();
        let (spawner, run_args, cancel, pause, done_rx, has_history) = relaunch;
        self.spawn_entry_task(
            id.to_owned(),
            spawner,
            run_args,
            cancel,
            pause,
            done_rx,
            parent_cancel,
        );
        Ok(if has_history {
            SubagentResumeOutcome::Relaunched
        } else {
            SubagentResumeOutcome::RelaunchedWithoutHistory
        })
    }

    /// Sends an intervention message to a subagent without needing to pause it.
    /// If the subagent IS paused, automatically resumes it with the new instruction.
    pub fn send_message(
        &self,
        id: &str,
        message: String,
        delivery: SubagentDelivery,
    ) -> Result<(), String> {
        let trimmed = message.trim().to_owned();
        if trimmed.is_empty() {
            return Err("Mensagem vazia para o subagente.".to_owned());
        }
        let slots_free = self.slots.available_permits() > 0;
        {
            let mut guard = lock_mutex(&self.inner);
            let e = guard
                .entries
                .iter_mut()
                .find(|e| e.info.id == id)
                .ok_or_else(|| format!("Subagente \"{id}\" não encontrado."))?;
            if e.info.status.is_terminal() {
                return Err(format!("Subagente \"{id}\" já terminou."));
            }
            if e.closing {
                return Err(format!(
                    "Subagente \"{id}\" está concluindo; continue com resume e 'message'."
                ));
            }
            match delivery {
                SubagentDelivery::Steer => {
                    if !e.steer.push(trimmed) {
                        return Err("Caixa de intervenção do subagente está cheia.".to_owned());
                    }
                    e.info.pending_steers = e.steer.len();
                }
                SubagentDelivery::Queue => {
                    if e.followup_queue.len() >= 8 {
                        return Err("Fila do subagente está cheia.".to_owned());
                    }
                    e.followup_queue.push_back(trimmed);
                    e.info.queued_messages = e.followup_queue.len();
                }
            }
            // Auto-resume when intervening on a paused subagent!
            if e.pause.is_paused() {
                unpause_subagent_entry(e, slots_free, "Retomando com nova instrução…");
            }
        }
        self.emit_change();
        Ok(())
    }

    pub fn cancel(&self, id: &str) -> Result<(), String> {
        {
            let mut guard = lock_mutex(&self.inner);
            let e = guard
                .entries
                .iter_mut()
                .find(|e| e.info.id == id)
                .ok_or_else(|| format!("Subagente \"{id}\" não encontrado."))?;
            if e.info.status.is_terminal() {
                return Ok(());
            }
            e.pause.resume();
            e.cancel.cancel();
            e.info.activity = "Cancelando…".to_owned();
        }
        self.emit_change();
        Ok(())
    }

    pub fn cancel_all(&self) {
        let mut any = false;
        {
            let mut guard = lock_mutex(&self.inner);
            for e in &mut guard.entries {
                if !e.info.status.is_terminal() {
                    e.pause.resume();
                    e.cancel.cancel();
                    any = true;
                }
            }
        }
        if any {
            self.emit_change();
        }
    }

    /// Waits for every subagent in `ids` at once, in the given order. A user message arriving in
    /// `inbox` releases the parent: whoever has not finished keeps running and comes back as
    /// `Released`, so the parent can answer the message instead of sitting blocked.
    pub async fn wait_all(
        &self,
        ids: &[String],
        parent_cancel: Option<&CancellationToken>,
        inbox: Option<&SteerInbox>,
    ) -> Vec<SubagentWait> {
        let mut join_set = tokio::task::JoinSet::new();
        for (pos, id) in ids.iter().enumerate() {
            let (reg, id, cancel) = (self.clone(), id.clone(), parent_cancel.cloned());
            join_set.spawn(async move { (pos, reg.wait_one(&id, cancel.as_ref()).await) });
        }
        let message = async {
            match inbox {
                Some(inbox) => inbox.arrived().await,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(message);
        let mut waited: Vec<Option<SubagentWait>> = vec![None; ids.len()];
        let mut released = false;
        loop {
            tokio::select! {
                // A subagent that finished in the same instant still reports its result.
                biased;
                joined = join_set.join_next() => match joined {
                    Some(Ok((pos, info))) => {
                        waited[pos] = Some(match info {
                            None => SubagentWait::Gone,
                            Some(info) if info.status.is_terminal() => {
                                SubagentWait::Done(Box::new(info))
                            }
                            Some(info) => SubagentWait::WaitCancelled(Box::new(info)),
                        });
                    }
                    Some(Err(_)) => {}
                    None => break,
                },
                _ = &mut message => {
                    released = true;
                    break;
                }
            }
        }
        // Dropping the set only stops the waiters; the subagents themselves keep running.
        let pending = if released {
            SubagentWait::Released
        } else {
            SubagentWait::Gone
        };
        waited
            .into_iter()
            .map(|w| w.unwrap_or_else(|| pending.clone()))
            .collect()
    }

    /// Waits until the specified subagent completes (or parent cancellation triggers).
    pub async fn wait_one(
        &self,
        id: &str,
        parent_cancel: Option<&CancellationToken>,
    ) -> Option<SubagentInfo> {
        let mut rx = {
            let guard = lock_mutex(&self.inner);
            let e = guard.entries.iter().find(|e| e.info.id == id)?;
            if e.info.status.is_terminal() {
                return Some(e.snapshot());
            }
            e.done_tx.subscribe()
        };
        match parent_cancel {
            Some(cancel) => {
                tokio::select! {
                    biased;
                    _ = rx.wait_for(|&done| done) => self.get(id),
                    _ = cancel.cancelled() => self.get(id),
                }
            }
            None => {
                let _ = rx.wait_for(|&done| done).await;
                self.get(id)
            }
        }
    }

    fn uncollected_or_active_ids(&self) -> Vec<String> {
        let guard = lock_mutex(&self.inner);
        guard
            .entries
            .iter()
            .filter(|e| e.info.status.is_active() || !e.collected)
            .map(|e| e.info.id.clone())
            .collect()
    }

    /// Marks the subagent as closing when no steer or queued message waits for
    /// it. `false`: something arrived after the caller's last drain.
    fn close_if_idle(&self, id: &str) -> bool {
        let mut guard = lock_mutex(&self.inner);
        let Some(e) = guard.entries.iter_mut().find(|e| e.info.id == id) else {
            return true;
        };
        e.closing = e.steer.is_empty() && e.followup_queue.is_empty();
        e.closing
    }

    /// Closes the subagent unconditionally (e.g., on budget stop) and returns how
    /// many queued/steered messages remained unprocessed.
    fn force_close(&self, id: &str) -> usize {
        let mut guard = lock_mutex(&self.inner);
        let Some(e) = guard.entries.iter_mut().find(|e| e.info.id == id) else {
            return 0;
        };
        e.closing = true;
        let dropped = e.steer.drain().len() + e.followup_queue.len();
        e.followup_queue.clear();
        e.info.pending_steers = 0;
        e.info.queued_messages = 0;
        dropped
    }

    /// Finished subagents the parent has neither collected nor been told
    /// about, as `id (role)`; each is reported once.
    pub(super) fn take_unannounced_terminal(&self) -> Vec<String> {
        let mut guard = lock_mutex(&self.inner);
        guard
            .entries
            .iter_mut()
            .filter(|e| e.info.status.is_terminal() && !e.collected && !e.announced)
            .map(|e| {
                e.announced = true;
                format!("{} ({})", e.info.id, e.info.role)
            })
            .collect()
    }

    fn is_uncollected_terminal(&self, id: &str) -> bool {
        let guard = lock_mutex(&self.inner);
        guard
            .entries
            .iter()
            .find(|e| e.info.id == id)
            .is_some_and(|e| e.info.status.is_terminal() && !e.collected)
    }
}

fn prune_retained_conversations(entries: &mut [SubagentEntry]) {
    let mut kept = 0usize;
    for entry in entries.iter_mut().rev() {
        if !entry.saved_conversation.is_empty() {
            kept += 1;
            if kept > MAX_RETAINED_CONVERSATIONS {
                entry.saved_conversation.clear();
                entry.saved_conversation.shrink_to_fit();
                entry.saved_channel_anchors.clear();
                entry.saved_channel_anchors.shrink_to_fit();
                entry.saved_warm_caches.clear();
                entry.saved_warm_caches.shrink_to_fit();
            }
        }
    }
}

fn prune_retained_entries(entries: &mut Vec<SubagentEntry>) {
    // Strip bulky streaming/step payloads from older terminal entries (even those retaining a
    // worktree or not yet collected) so snapshots stay compact in long sessions.
    let mut terminal_seen = 0usize;
    for e in entries.iter_mut().rev() {
        if e.info.status.is_terminal() {
            terminal_seen += 1;
            if terminal_seen > 16 {
                e.info.live_text.clear();
                e.info.live_text.shrink_to_fit();
                e.info.live_thinking.clear();
                e.info.live_thinking.shrink_to_fit();
                if e.collected && !e.info.steps.is_empty() {
                    e.info.steps.clear();
                    e.info.steps.shrink_to_fit();
                }
            }
        }
    }

    let collected_terminal = entries
        .iter()
        .filter(|e| e.info.status.is_terminal() && e.collected)
        .count();
    if collected_terminal > MAX_RETAINED_TERMINAL_ENTRIES {
        let mut to_drop = collected_terminal - MAX_RETAINED_TERMINAL_ENTRIES;
        entries.retain(|e| {
            if to_drop > 0 && e.info.status.is_terminal() && e.collected && e.worktree.is_none() {
                to_drop -= 1;
                false
            } else {
                true
            }
        });
    }

    // Hard cap on all terminal entries without preserved worktrees (even uncollected) so
    // background fire-and-forget subagents cannot grow the registry unboundedly.
    let hard_cap = MAX_RETAINED_TERMINAL_ENTRIES.saturating_mul(2);
    let total_terminal = entries
        .iter()
        .filter(|e| e.info.status.is_terminal() && e.worktree.is_none())
        .count();
    if total_terminal > hard_cap {
        let mut to_drop = total_terminal - hard_cap;
        entries.retain(|e| {
            if to_drop > 0 && e.info.status.is_terminal() && e.worktree.is_none() {
                to_drop -= 1;
                false
            } else {
                true
            }
        });
    }
}

fn short_tool_target(name: &str, arguments: &str) -> String {
    let Ok(val) = serde_json::from_str::<Value>(arguments) else {
        return String::new();
    };
    let pick = match name {
        "read" | "write" | "patch" | "list" => val.get("path").and_then(Value::as_str),
        "search" => val
            .get("query")
            .or_else(|| val.get("pattern"))
            .and_then(Value::as_str),
        "shell" => val.get("command").and_then(Value::as_str),
        _ => val
            .get("path")
            .or_else(|| val.get("command"))
            .or_else(|| val.get("name"))
            .and_then(Value::as_str),
    };
    pick.map(|s| {
        s.lines()
            .next()
            .unwrap_or("")
            .trim()
            .chars()
            .take(64)
            .collect()
    })
        .unwrap_or_default()
}

pub(super) fn subagent_definition() -> Value {
    json!({
        "name": "subagent",
        "description": "Spawn isolated background subagent (always runs in background; <=6 parallel per turn). Returns its id immediately; use subagent_control anytime to check status, wait, interrupt, pause, resume, message, or cancel. Inherits model/permissions unless readonly:true. For simple readonly:true search/discovery, prefer model_tier:'fast'. Self-contained prompt (or fork_context:true to inherit warm prefix). Supports model_tier, isolation:'worktree', output_format, max_result_chars (default 12000; oversized spills to artifact), max_turns, max_tokens, timeout_ms.",
        "input_schema": {
            "type": "object",
            "properties": {
                "role": {"type": "string"},
                "prompt": {"type": "string"},
                "readonly": {"type": "boolean"},
                "max_turns": {"type": "integer", "minimum": 1},
                "model_tier": {"type": "string", "enum": ["same", "fast", "deep"]},
                "isolation": {"type": "string", "enum": ["shared", "worktree"]},
                "output_format": {"type": "string", "enum": ["markdown", "json", "diff_only"]},
                "max_result_chars": {"type": "integer", "minimum": 500, "maximum": 64000},
                "fork_context": {"type": "boolean"},
                "max_tokens": {"type": "integer", "minimum": 1000},
                "timeout_ms": {"type": "integer", "minimum": 5000, "maximum": 1800000}
            },
            "required": ["role", "prompt"],
            "additionalProperties": false
        }
    })
}

pub(super) fn subagent_control_definition() -> Value {
    json!({
        "name": "subagent_control",
        "description": "Inspect or control background subagents anytime: status (optional id; includes progress/result preview when id is set), wait (optional id, timeout_ms), interrupt (pauses or steers immediately if message is provided), pause, resume (unpauses or continues finished id with message), message (sends steer/queue message anytime; resumes finished id with history), cancel.",
        "input_schema": {
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["status", "wait", "interrupt", "pause", "resume", "message", "cancel"]},
                "id": {"type": "string"},
                "message": {"type": "string"},
                "delivery": {"type": "string", "enum": ["steer", "queue"]},
                "timeout_ms": {"type": "integer", "minimum": 1}
            },
            "required": ["action"],
            "additionalProperties": false
        }
    })
}

#[derive(Deserialize)]
pub(super) struct SubagentInput {
    role: String,
    prompt: String,
    #[serde(default)]
    pub(super) readonly: bool,
    #[serde(default)]
    max_turns: Option<usize>,
    #[serde(default)]
    model_tier: SubagentModelTier,
    #[serde(default)]
    isolation: SubagentIsolation,
    #[serde(default)]
    output_format: SubagentOutputFormat,
    #[serde(default)]
    max_result_chars: Option<usize>,
    #[serde(default)]
    fork_context: bool,
    #[serde(default)]
    max_tokens: Option<u64>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

impl SubagentInput {
    #[cfg(test)]
    pub(super) fn into_spawn_request(
        self,
        active_fork: Option<&[ProviderMessage]>,
    ) -> SubagentSpawnRequest {
        self.into_spawn_request_with_anchors(active_fork, &[])
    }

    pub(super) fn into_spawn_request_with_anchors(
        self,
        active_fork: Option<&[ProviderMessage]>,
        anchors: &[(usize, crate::OperatingMode, String)],
    ) -> SubagentSpawnRequest {
        SubagentSpawnRequest {
            role: self.role,
            prompt: self.prompt,
            readonly: self.readonly,
            max_turns: self.max_turns.unwrap_or(DEFAULT_SUBAGENT_MAX_TURNS),
            model_tier: self.model_tier,
            isolation: self.isolation,
            output_format: self.output_format,
            max_result_chars: self.max_result_chars,
            fork_context: self.fork_context,
            fork_messages: self
                .fork_context
                .then(|| active_fork.map(<[ProviderMessage]>::to_vec))
                .flatten(),
            fork_channel_anchors: if self.fork_context {
                anchors.to_vec()
            } else {
                Vec::new()
            },
            max_tokens: self.max_tokens,
            timeout_ms: self.timeout_ms,
            tool_call_id: None,
        }
    }
}

#[derive(Deserialize)]
pub(super) struct SubagentControlInput {
    pub(super) action: String,
    #[serde(default)]
    pub(super) id: Option<String>,
    #[serde(default)]
    pub(super) message: Option<String>,
    #[serde(default)]
    pub(super) delivery: Option<String>,
    #[serde(default)]
    pub(super) timeout_ms: Option<u64>,
}

pub(super) async fn execute_subagent_request(
    registry: &SubagentRegistry,
    req: SubagentSpawnRequest,
    lifetime_cancel: Option<&CancellationToken>,
) -> Result<String, String> {
    let id = registry.spawn(req, lifetime_cancel.cloned())?;
    Ok(format!(
        "Subagente {id} iniciado em segundo plano. Use subagent_control (status, wait, interrupt, pause, resume, message, cancel) para acompanhar, intervir ou aguardar."
    ))
}

pub(super) async fn execute_subagent_control_action(
    registry: &SubagentRegistry,
    parsed: SubagentControlInput,
    lifetime_cancel: Option<CancellationToken>,
    wait_cancel: Option<&CancellationToken>,
    steer_inbox: Option<&SteerInbox>,
) -> Result<String, String> {
    match parsed.action.as_str() {
        "status" => {
            let detailed = parsed.id.is_some();
            let list = match parsed.id.as_deref() {
                Some(id) => registry.get(id).into_iter().collect::<Vec<_>>(),
                None => registry.list(),
            };
            if list.is_empty() {
                return Ok("Nenhum subagente encontrado.".to_owned());
            }
            let lines: Vec<String> = list
                .iter()
                .map(|s| {
                    let tok_note = if s.input_tokens > 0 || s.output_tokens > 0 {
                        if s.cache_read_tokens > 0 {
                            format!(
                                " · in={} out={} cache_read={}",
                                s.input_tokens, s.output_tokens, s.cache_read_tokens
                            )
                        } else {
                            format!(" · in={} out={}", s.input_tokens, s.output_tokens)
                        }
                    } else {
                        String::new()
                    };
                    let ready_note = if registry.is_uncollected_terminal(&s.id) {
                        " · resultado pronto (use wait)"
                    } else {
                        ""
                    };
                    let model_note = s
                        .model
                        .as_deref()
                        .map(|m| format!(" · model={m}"))
                        .unwrap_or_default();
                    let wt_note = s
                        .worktree_path
                        .as_deref()
                        .map(|wt| format!(" · worktree={wt}"))
                        .unwrap_or_default();
                    let header = format!(
                        "• {} ({}) · {:?} · {} passos · {} ms{}{}{}{} · {}",
                        s.id,
                        s.role,
                        s.status,
                        s.steps.len(),
                        s.elapsed_ms,
                        tok_note,
                        model_note,
                        wt_note,
                        ready_note,
                        s.activity
                    );
                    if !detailed {
                        return header;
                    }
                    let preview_source = s
                        .result
                        .as_deref()
                        .filter(|t| !t.trim().is_empty())
                        .or_else(|| s.error.as_deref().filter(|t| !t.trim().is_empty()))
                        .or_else(|| (!s.live_text.trim().is_empty()).then_some(s.live_text.as_str()));
                    if let Some(body) = preview_source {
                        let preview: String = body.trim().chars().take(1_200).collect();
                        format!("{header}\n{preview}")
                    } else {
                        header
                    }
                })
                .collect();
            Ok(lines.join("\n"))
        }
        "wait" => {
            let explicit_id = parsed.id.is_some();
            let ids: Vec<String> = match parsed.id {
                Some(id) => vec![id],
                None => registry.uncollected_or_active_ids(),
            };
            if ids.is_empty() {
                return Ok("Nenhum subagente ativo ou pendente de coleta.".to_owned());
            }
            let (waited, timed_out) = match parsed.timeout_ms.filter(|&ms| ms > 0) {
                Some(ms) => match tokio::time::timeout(
                    Duration::from_millis(ms),
                    registry.wait_all(&ids, wait_cancel, steer_inbox),
                )
                .await
                {
                    Ok(w) => (w, false),
                    Err(_) => {
                        let snap = ids
                            .iter()
                            .map(|id| match registry.get(id) {
                                Some(info) if info.status.is_terminal() => {
                                    SubagentWait::Done(Box::new(info))
                                }
                                Some(_) => SubagentWait::Released,
                                None => SubagentWait::Gone,
                            })
                            .collect();
                        (snap, true)
                    }
                },
                None => (
                    registry
                        .wait_all(&ids, wait_cancel, steer_inbox)
                        .await,
                    false,
                ),
            };
            let done_ids: Vec<String> = ids
                .iter()
                .zip(&waited)
                .filter_map(|(id, w)| matches!(w, SubagentWait::Done(_)).then(|| id.clone()))
                .collect();
            registry.mark_collected(&done_ids);
            if explicit_id && waited.len() == 1 && matches!(waited[0], SubagentWait::Gone) {
                return Err(format!("Subagente \"{}\" não encontrado.", ids[0]));
            }
            let all_wait_cancelled = !waited.is_empty()
                && waited
                    .iter()
                    .all(|w| matches!(w, SubagentWait::WaitCancelled(_)));
            let parts: Vec<String> = ids
                .iter()
                .zip(&waited)
                .filter(|(_, w)| !matches!(w, SubagentWait::Gone))
                .map(|(id, w)| match w {
                    SubagentWait::Released if timed_out => match registry.get(id) {
                        Some(info) => format!(
                            "[subagent {} · {}] ainda ativo após timeout ({:?} · {} passos · {} ms · {}); segue rodando em segundo plano.",
                            info.id,
                            info.role,
                            info.status,
                            info.steps.len(),
                            info.elapsed_ms,
                            info.activity
                        ),
                        None => format!("Subagente {id} desapareceu."),
                    },
                    _ => subagent_wait_result(id, w).unwrap_or_else(|text| text),
                })
                .collect();
            if all_wait_cancelled {
                Err(parts.join("\n\n"))
            } else {
                Ok(parts.join("\n\n"))
            }
        }
        "interrupt" => match parsed.id.as_deref() {
            Some(id) => {
                let msg = parsed.message.filter(|m| !m.trim().is_empty());
                if let Some(msg) = msg {
                    if registry.get(id).is_some_and(|s| s.status.is_terminal()) {
                        match registry.resume_with_message(id, Some(msg), lifetime_cancel)? {
                            SubagentResumeOutcome::Relaunched => Ok(format!(
                                "Subagente {id} retomado em segundo plano com a nova instrução."
                            )),
                            SubagentResumeOutcome::RelaunchedWithoutHistory => Ok(format!(
                                "Subagente {id} reiniciado em segundo plano com a nova instrução."
                            )),
                            _ => Ok(format!("Subagente {id} interrompido com nova instrução (steer).")),
                        }
                    } else {
                        registry.send_message(id, msg, SubagentDelivery::Steer)?;
                        Ok(format!(
                            "Subagente {id} interrompido com nova instrução (steer)."
                        ))
                    }
                } else {
                    registry
                        .pause(id)
                        .map(|()| format!("Subagente {id} interrompido e pausado."))
                }
            }
            None => Err("Informe o id do subagente para interromper.".to_owned()),
        },
        "pause" => match parsed.id.as_deref() {
            Some(id) => registry.pause(id).map(|()| format!("Subagente {id} pausado.")),
            None => Err("Informe o id do subagente para pausar.".to_owned()),
        },
        "resume" => match parsed.id.as_deref() {
            Some(id) => match registry.resume_with_message(id, parsed.message, lifetime_cancel)? {
                SubagentResumeOutcome::Unpaused => Ok(format!("Subagente {id} retomado.")),
                SubagentResumeOutcome::Steered => Ok(format!(
                    "Subagente {id} já ativo; instrução entregue via steer."
                )),
                SubagentResumeOutcome::AlreadyActive => {
                    Ok(format!("Subagente {id} já está ativo."))
                }
                SubagentResumeOutcome::Relaunched => Ok(format!(
                    "Subagente {id} retomado em segundo plano com o histórico salvo. Use subagent_control(action='wait', id='{id}') para aguardar o resultado."
                )),
                SubagentResumeOutcome::RelaunchedWithoutHistory => Ok(format!(
                    "Subagente {id} reiniciado em segundo plano sem histórico anterior (o histórico salvo já foi descartado ou estava vazio). Use subagent_control(action='wait', id='{id}') para aguardar o resultado."
                )),
            },
            None => Err("Informe o id do subagente para retomar.".to_owned()),
        },
        "message" => {
            let delivery = match parsed.delivery.as_deref() {
                Some("queue") => SubagentDelivery::Queue,
                _ => SubagentDelivery::Steer,
            };
            match (parsed.id.as_deref(), parsed.message) {
                (Some(id), Some(msg)) => {
                    if registry.get(id).is_some_and(|s| s.status.is_terminal()) {
                        match registry.resume_with_message(id, Some(msg), lifetime_cancel)? {
                            SubagentResumeOutcome::Relaunched => Ok(format!(
                                "Mensagem entregue: subagente {id} retomado em segundo plano com o histórico salvo."
                            )),
                            SubagentResumeOutcome::RelaunchedWithoutHistory => Ok(format!(
                                "Mensagem entregue: subagente {id} reiniciado em segundo plano."
                            )),
                            _ => Ok(format!("Mensagem enviada para {id}.")),
                        }
                    } else {
                        registry.send_message(id, msg, delivery)?;
                        let kind = if delivery == SubagentDelivery::Queue {
                            "colocada na fila de"
                        } else {
                            "enviada (steer) para"
                        };
                        Ok(format!("Mensagem {kind} {id}."))
                    }
                }
                _ => Err("Informe id e message para enviar uma mensagem ao subagente.".to_owned()),
            }
        }
        "cancel" => match parsed.id.as_deref() {
            Some(id) => registry
                .cancel(id)
                .map(|()| format!("Subagente {id} cancelado.")),
            None => Err("Informe o id do subagente para cancelar.".to_owned()),
        },
        other => Err(format!("Ação desconhecida: {other}")),
    }
}

fn format_subagent_outcome(info: &SubagentInfo) -> (bool, String) {
    match info.status {
        SubagentStatus::Completed => {
            let body = info
                .result
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("(subagente concluiu sem texto de saída)");
            let model_tag = match (
                info.provider.as_deref().filter(|p| !p.trim().is_empty()),
                info.model.as_deref().filter(|m| !m.trim().is_empty()),
            ) {
                (Some(prov), Some(model)) => format!(" · {prov}/{model}"),
                (None, Some(model)) => format!(" · {model}"),
                _ => String::new(),
            };
            (
                true,
                format!(
                    "[subagent {} · {}{} · {} passos · {} ms]\n{}",
                    info.id,
                    info.role,
                    model_tag,
                    info.steps.len(),
                    info.elapsed_ms,
                    body
                ),
            )
        }
        SubagentStatus::Cancelled => (
            false,
            format!(
                "[subagent {} · {}] cancelado ({})",
                info.id,
                info.role,
                info.error.as_deref().unwrap_or("cancelado")
            ),
        ),
        SubagentStatus::Failed => (
            false,
            format!(
                "[subagent {} · {}] falhou: {}",
                info.id,
                info.role,
                info.error.as_deref().unwrap_or("erro desconhecido")
            ),
        ),
        other => (
            false,
            format!(
                "[subagent {} · {}] interrompido (status={other:?} · {})",
                info.id, info.role, info.activity
            ),
        ),
    }
}

impl Runtime {
    pub fn set_subagents(&mut self, registry: SubagentRegistry) {
        self.subagents = Some(registry);
    }

    pub fn set_pause_gate(&mut self, gate: PauseGate) {
        self.pause_gate = Some(gate);
    }

    pub(super) async fn execute_subagent(
        &mut self,
        invocation: ToolInvocation<'_>,
        next_seq: u64,
    ) -> Result<(ToolResult, u64), ProviderError> {
        self.ensure_not_cancelled()?;
        let mut following = next_seq;
        let begun = self.begin_tool(invocation, &mut following)?;
        let Some(registry) = self.subagents.clone() else {
            let mut result = ToolResult::fail(
                invocation.name,
                "Subagentes não estão habilitados nesta execução.",
            );
            self.finish_tool(invocation, &mut result, begun, &mut following, None)?;
            return Ok((result, following));
        };
        if self.subagent_depth > 0 {
            let mut result = ToolResult::fail(
                invocation.name,
                "Subagentes não podem criar sub-subagentes (profundidade máxima = 1).",
            );
            self.finish_tool(invocation, &mut result, begun, &mut following, None)?;
            return Ok((result, following));
        }
        let parsed: SubagentInput = match serde_json::from_str(invocation.arguments) {
            Ok(v) => v,
            Err(err) => {
                let mut result =
                    ToolResult::fail(invocation.name, format!("Argumentos inválidos: {err}"));
                self.finish_tool(invocation, &mut result, begun, &mut following, None)?;
                return Ok((result, following));
            }
        };
        let mut req = parsed.into_spawn_request_with_anchors(
            self.active_fork_context.as_deref(),
            &self.active_fork_channel_anchors,
        );
        if !invocation.call_id.is_empty() {
            req.tool_call_id = Some(invocation.call_id.to_owned());
        }
        let parent_cancel = self.cancellation.clone();
        let mut result = match execute_subagent_request(&registry, req, parent_cancel.as_ref()).await
        {
            Ok(text) => ToolResult::ok(invocation.name, text),
            Err(text) => ToolResult::fail(invocation.name, text),
        };
        self.finish_tool(invocation, &mut result, begun, &mut following, None)?;
        Ok((result, following))
    }

    /// Runs a cluster of 2+ `subagent` calls from the same tool batch in true parallel!
    pub(super) async fn execute_subagent_cluster(
        &mut self,
        batch_id: &str,
        calls: &[ProviderToolCall],
        indices: &[usize],
        next_seq: &mut u64,
    ) -> Result<Vec<(usize, ToolResult)>, ProviderError> {
        self.ensure_not_cancelled()?;
        let registry = self.subagents.clone();
        let parent_cancel = self.cancellation.clone();
        let depth = self.subagent_depth;
        let active_fork = self.active_fork_context.clone();
        let active_anchors = self.active_fork_channel_anchors.clone();

        let mut begun_list = Vec::with_capacity(indices.len());
        let mut spawned: Vec<(usize, Result<String, String>)> = Vec::with_capacity(indices.len());

        // 1. Begin every tool call and spawn all subagents immediately in background.
        for &idx in indices {
            let call = &calls[idx];
            let inv = ToolInvocation::provider(batch_id, call);
            let begun = self.begin_tool(inv, next_seq)?;
            begun_list.push((idx, begun));

            if depth > 0 {
                spawned.push((
                    idx,
                    Err(
                        "Subagentes não podem criar sub-subagentes (profundidade máxima = 1)."
                            .to_owned(),
                    ),
                ));
                continue;
            }
            let Some(reg) = registry.as_ref() else {
                spawned.push((
                    idx,
                    Err("Subagentes não estão habilitados nesta execução.".to_owned()),
                ));
                continue;
            };
            match serde_json::from_str::<SubagentInput>(&call.arguments) {
                Ok(parsed) => {
                    let mut req = parsed
                        .into_spawn_request_with_anchors(active_fork.as_deref(), &active_anchors);
                    if !call.id.is_empty() {
                        req.tool_call_id = Some(call.id.clone());
                    }
                    match reg.spawn(req, parent_cancel.clone()) {
                        Ok(id) => spawned.push((idx, Ok(id))),
                        Err(err) => spawned.push((idx, Err(err))),
                    }
                }
                Err(err) => spawned.push((idx, Err(format!("Argumentos inválidos: {err}")))),
            }
        }

        // 2. Emit finish events immediately in deterministic batch order (subagents always run in background).
        let mut results = Vec::with_capacity(indices.len());
        for ((idx, outcome), (_, begun)) in spawned.into_iter().zip(begun_list.into_iter()) {
            let call = &calls[idx];
            let inv = ToolInvocation::provider(batch_id, call);
            let mut result = match outcome {
                Err(err) => ToolResult::fail(inv.name, err),
                Ok(id) => ToolResult::ok(
                    inv.name,
                    format!("Subagente {id} iniciado em segundo plano. Use subagent_control (status, wait, interrupt, pause, resume, message, cancel) para acompanhar, intervir ou aguardar."),
                ),
            };
            self.finish_tool(inv, &mut result, begun, next_seq, None)?;
            results.push((idx, result));
        }

        Ok(results)
    }

    pub(super) async fn execute_subagent_control(
        &mut self,
        invocation: ToolInvocation<'_>,
        next_seq: u64,
    ) -> Result<(ToolResult, u64), ProviderError> {
        self.ensure_not_cancelled()?;
        let mut following = next_seq;
        let begun = self.begin_tool(invocation, &mut following)?;
        let Some(registry) = self.subagents.clone() else {
            let mut result = ToolResult::fail(
                invocation.name,
                "Subagentes não estão habilitados nesta execução.",
            );
            self.finish_tool(invocation, &mut result, begun, &mut following, None)?;
            return Ok((result, following));
        };
        let parent_cancel = self.cancellation.clone();
        let mut result = match serde_json::from_str::<SubagentControlInput>(invocation.arguments) {
            Ok(parsed) => match execute_subagent_control_action(
                &registry,
                parsed,
                parent_cancel.clone(),
                parent_cancel.as_ref(),
                self.steer_inbox.as_ref(),
            )
            .await
            {
                Ok(text) => ToolResult::ok(invocation.name, text),
                Err(err) => ToolResult::fail(invocation.name, err),
            },
            Err(err) => ToolResult::fail(invocation.name, format!("Argumentos inválidos: {err}")),
        };
        self.finish_tool(invocation, &mut result, begun, &mut following, None)?;
        Ok((result, following))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct ScriptedSpawner {
        active: Arc<AtomicUsize>,
        peak: Arc<AtomicUsize>,
        delay: Duration,
    }

    impl SubagentSpawner for ScriptedSpawner {
        fn run(
            &self,
            args: SubagentRunArgs,
        ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'static>> {
            let active = Arc::clone(&self.active);
            let peak = Arc::clone(&self.peak);
            let delay = self.delay;
            Box::pin(async move {
                let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(cur, Ordering::SeqCst);
                let mut parts = vec![format!("prompt:{}", args.prompt)];
                loop {
                    if !args.pause.wait_if_paused(&args.cancel).await {
                        active.fetch_sub(1, Ordering::SeqCst);
                        return Err("cancelled".into());
                    }
                    tokio::select! {
                        _ = args.cancel.cancelled() => {
                            active.fetch_sub(1, Ordering::SeqCst);
                            return Err("cancelled".into());
                        }
                        _ = tokio::time::sleep(delay) => {}
                    }
                    if !args.pause.wait_if_paused(&args.cancel).await {
                        active.fetch_sub(1, Ordering::SeqCst);
                        return Err("cancelled".into());
                    }
                    for s in args.steer.drain() {
                        parts.push(format!("steer:{s}"));
                    }
                    if let Some(q) = args.registry.pop_queued_message(&args.id) {
                        parts.push(format!("queue:{q}"));
                        continue;
                    }
                    break;
                }
                active.fetch_sub(1, Ordering::SeqCst);
                Ok(parts.join("|"))
            })
        }
    }

    #[tokio::test]
    async fn a_user_message_releases_the_wait_and_the_subagents_keep_running() {
        let reg = SubagentRegistry::new();
        reg.set_spawner(
            Arc::new(ScriptedSpawner {
                active: Arc::new(AtomicUsize::new(0)),
                peak: Arc::new(AtomicUsize::new(0)),
                delay: Duration::from_millis(150),
            }),
            crate::OperatingMode::Auto,
        );
        let ids: Vec<String> = (0..2)
            .map(|i| {
                let req = SubagentSpawnRequest {
                    role: format!("Worker {i}"),
                    prompt: format!("task-{i}"),
                    readonly: false,
                    max_turns: 5,
                    ..SubagentSpawnRequest::default()
                };
                reg.spawn(req, None).unwrap()
            })
            .collect();

        // The user writes while the parent waits: the wait ends, nobody is cancelled.
        let inbox = SteerInbox::default();
        tokio::spawn({
            let inbox = inbox.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                inbox.push("e agora?".into());
            }
        });
        let waited = reg.wait_all(&ids, None, Some(&inbox)).await;
        assert!(
            waited.iter().all(|w| matches!(w, SubagentWait::Released)),
            "{waited:?}"
        );
        assert!(ids.iter().all(|id| reg.get(id).unwrap().status.is_active()));
        let text = subagent_wait_result(&ids[0], &waited[0]).unwrap();
        assert!(
            text.contains(&ids[0]) && text.contains("subagent_control"),
            "{text}"
        );
        // The message is still there for the loop to deliver.
        assert_eq!(inbox.drain(), vec!["e agora?".to_owned()]);

        // Waiting again (inbox empty) collects every result, in the order asked.
        let waited = reg.wait_all(&ids, None, Some(&inbox)).await;
        for (i, w) in waited.iter().enumerate() {
            let SubagentWait::Done(info) = w else {
                panic!("{w:?}")
            };
            assert_eq!(info.status, SubagentStatus::Completed);
            assert_eq!(info.id, ids[i]);
            assert!(subagent_wait_result(&ids[i], w)
                .unwrap()
                .contains(&format!("task-{i}")));
        }
        // Without an inbox nothing releases the wait; an unknown id is reported as gone.
        let gone = reg.wait_all(&["nope".to_owned()], None, None).await;
        assert!(matches!(gone[0], SubagentWait::Gone));
        assert!(subagent_wait_result("nope", &gone[0]).is_err());
    }

    #[tokio::test]
    async fn subagent_registry_runs_up_to_six_in_parallel_and_supports_pause_steer_queue_cancel() {
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let reg = SubagentRegistry::new();
        reg.set_spawner(
            Arc::new(ScriptedSpawner {
                active: Arc::clone(&active),
                peak: Arc::clone(&peak),
                delay: Duration::from_millis(60),
            }),
            crate::OperatingMode::Auto,
        );

        let mut ids = Vec::new();
        for i in 0..7 {
            let id = reg
                .spawn(
                    SubagentSpawnRequest {
                        role: format!("Worker {i}"),
                        prompt: format!("task-{i}"),
                        readonly: false,
                        max_turns: 5,
                        ..SubagentSpawnRequest::default()
                    },
                    None,
                )
                .unwrap();
            ids.push(id);
        }

        // Pause #0, send steer message (auto-resumes!) + queue message; cancel #1.
        reg.pause(&ids[0]).unwrap();
        assert_eq!(reg.get(&ids[0]).unwrap().status, SubagentStatus::Paused);
        reg.send_message(&ids[0], "foco".into(), SubagentDelivery::Steer)
            .unwrap();
        assert_eq!(reg.get(&ids[0]).unwrap().status, SubagentStatus::Running);
        reg.send_message(&ids[0], "depois".into(), SubagentDelivery::Queue)
            .unwrap();
        reg.cancel(&ids[1]).unwrap();

        let mut done = Vec::new();
        for id in &ids {
            done.push(reg.wait_one(id, None).await.unwrap());
        }
        assert!(peak.load(Ordering::SeqCst) <= MAX_CONCURRENT_SUBAGENTS);
        assert!(peak.load(Ordering::SeqCst) >= 2, "deve rodar em paralelo");
        assert_eq!(done[0].status, SubagentStatus::Completed);
        let r0 = done[0].result.as_deref().unwrap();
        assert!(
            r0.contains("steer:foco") && r0.contains("queue:depois"),
            "r0={r0}"
        );
        assert_eq!(done[1].status, SubagentStatus::Cancelled);
        for d in &done[2..] {
            assert_eq!(d.status, SubagentStatus::Completed);
        }
    }

    #[tokio::test]
    async fn wait_one_does_not_lose_immediate_completion_and_reset_clears_entries() {
        let reg = SubagentRegistry::new();
        reg.set_spawner(
            Arc::new(ScriptedSpawner {
                active: Arc::new(AtomicUsize::new(0)),
                peak: Arc::new(AtomicUsize::new(0)),
                delay: Duration::from_millis(0),
            }),
            crate::OperatingMode::Auto,
        );
        let id = reg
            .spawn(
                SubagentSpawnRequest {
                    role: "Fast".into(),
                    prompt: "quick".into(),
                    readonly: true,
                    max_turns: 2,
                    ..SubagentSpawnRequest::default()
                },
                None,
            )
            .unwrap();
        tokio::time::sleep(Duration::from_millis(15)).await;
        let info = tokio::time::timeout(Duration::from_millis(200), reg.wait_one(&id, None))
            .await
            .expect("must not deadlock on immediate completion")
            .unwrap();
        assert_eq!(info.status, SubagentStatus::Completed);
        assert!(!reg.uncollected_or_active_ids().is_empty());
        reg.mark_collected(std::slice::from_ref(&id));
        assert!(reg.uncollected_or_active_ids().is_empty());
        reg.reset();
        assert!(reg.list().is_empty());
    }

    #[tokio::test]
    async fn paused_queued_subagent_does_not_starve_slot_and_resumes_to_queued() {
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let reg = SubagentRegistry::new();
        reg.set_spawner(
            Arc::new(ScriptedSpawner {
                active: Arc::clone(&active),
                peak: Arc::clone(&peak),
                delay: Duration::from_millis(80),
            }),
            crate::OperatingMode::Auto,
        );
        for i in 0..MAX_CONCURRENT_SUBAGENTS {
            reg.spawn(
                SubagentSpawnRequest {
                    role: format!("Busy {i}"),
                    prompt: format!("busy-{i}"),
                    readonly: true,
                    max_turns: 2,
                    ..SubagentSpawnRequest::default()
                },
                None,
            )
            .unwrap();
        }
        // Let the 6 workers acquire all slots.
        tokio::time::sleep(Duration::from_millis(15)).await;
        let queued_id = reg
            .spawn(
                SubagentSpawnRequest {
                    role: "Queued".into(),
                    prompt: "q".into(),
                    readonly: true,
                    max_turns: 2,
                    ..SubagentSpawnRequest::default()
                },
                None,
            )
            .unwrap();
        assert_eq!(reg.get(&queued_id).unwrap().status, SubagentStatus::Queued);
        reg.pause(&queued_id).unwrap();
        assert_eq!(reg.get(&queued_id).unwrap().status, SubagentStatus::Paused);
        // Resuming while all 6 slots are still busy restores Queued rather than faking Running.
        reg.resume(&queued_id).unwrap();
        assert_eq!(reg.get(&queued_id).unwrap().status, SubagentStatus::Queued);
        let done = reg.wait_one(&queued_id, None).await.unwrap();
        assert_eq!(done.status, SubagentStatus::Completed);
    }

    fn scripted_registry(delay_ms: u64) -> SubagentRegistry {
        let reg = SubagentRegistry::new();
        reg.set_spawner(
            Arc::new(ScriptedSpawner {
                active: Arc::new(AtomicUsize::new(0)),
                peak: Arc::new(AtomicUsize::new(0)),
                delay: Duration::from_millis(delay_ms),
            }),
            crate::OperatingMode::Auto,
        );
        reg
    }

    fn spawn_scripted(reg: &SubagentRegistry, prompt: &str) -> String {
        reg.spawn(
            SubagentSpawnRequest {
                role: prompt.into(),
                prompt: prompt.into(),
                readonly: true,
                max_turns: 2,
                ..SubagentSpawnRequest::default()
            },
            None,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn paused_queued_subagents_give_their_slots_back() {
        let reg = scripted_registry(40);
        for i in 0..MAX_CONCURRENT_SUBAGENTS {
            spawn_scripted(&reg, &format!("busy-{i}"));
        }
        // Six more reach the wait for a slot, and are paused while they wait.
        let paused: Vec<String> = (0..MAX_CONCURRENT_SUBAGENTS)
            .map(|i| spawn_scripted(&reg, &format!("paused-{i}")))
            .collect();
        tokio::time::sleep(Duration::from_millis(10)).await;
        for id in &paused {
            reg.pause(id).unwrap();
        }
        let last = spawn_scripted(&reg, "last");
        // The busy ones end: the paused ones must not keep the slots they free.
        let done = tokio::time::timeout(Duration::from_millis(1500), reg.wait_one(&last, None))
            .await
            .expect("a paused subagent held a slot");
        assert_eq!(done.unwrap().status, SubagentStatus::Completed);
        reg.cancel_all();
    }

    #[tokio::test]
    async fn closing_subagent_refuses_late_messages() {
        let reg = scripted_registry(200);
        let id = spawn_scripted(&reg, "work");
        tokio::time::sleep(Duration::from_millis(10)).await;
        reg.send_message(&id, "one".into(), SubagentDelivery::Queue)
            .unwrap();
        assert!(
            !reg.close_if_idle(&id),
            "a queued message keeps the run open"
        );
        assert_eq!(reg.pop_queued_message(&id).as_deref(), Some("one"));
        assert!(reg.close_if_idle(&id));
        // Accepted now, it would never be read: the run already saw nothing left.
        assert!(reg
            .send_message(&id, "late".into(), SubagentDelivery::Steer)
            .is_err());
        assert!(reg
            .resume_with_message(&id, Some("late".into()), None)
            .is_err());
        reg.cancel_all();
    }

    #[tokio::test]
    async fn unannounced_terminal_subagents_are_reported_once() {
        let reg = scripted_registry(5);
        let id = spawn_scripted(&reg, "bg");
        assert!(reg.take_unannounced_terminal().is_empty(), "still working");
        for _ in 0..200 {
            if reg.get(&id).unwrap().status.is_terminal() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(reg.take_unannounced_terminal(), vec![format!("{id} (bg)")]);
        assert!(reg.take_unannounced_terminal().is_empty());
    }

    #[test]
    fn needs_fork_context_only_when_a_call_names_it() {
        let call = |name: &str, arguments: &str| ProviderToolCall {
            id: "c".into(),
            name: name.into(),
            arguments: arguments.into(),
        };
        assert!(needs_fork_context(&[call(
            "subagent",
            r#"{"role":"A","prompt":"p","fork_context":true}"#
        )]));
        assert!(!needs_fork_context(&[call(
            "subagent",
            r#"{"role":"A","prompt":"p"}"#
        )]));
        assert!(!needs_fork_context(&[call(
            "read",
            r#"{"path":"fork_context"}"#
        )]));
    }

    #[tokio::test]
    async fn subagent_control_wait_collects_background_handles_unknown_id_and_timeout() {
        let mut rt = Runtime::new();
        let reg = SubagentRegistry::new();
        reg.set_spawner(
            Arc::new(ScriptedSpawner {
                active: Arc::new(AtomicUsize::new(0)),
                peak: Arc::new(AtomicUsize::new(0)),
                delay: Duration::from_millis(20),
            }),
            crate::OperatingMode::Auto,
        );
        rt.set_subagents(reg.clone());

        let fast_id = reg
            .spawn(
                SubagentSpawnRequest {
                    role: "BgDone".into(),
                    prompt: "bg-fast".into(),
                    readonly: true,
                    max_turns: 2,
                    ..SubagentSpawnRequest::default()
                },
                None,
            )
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(reg.get(&fast_id).unwrap().status, SubagentStatus::Completed);

        let inv = |arguments: &'static str| ToolInvocation {
            batch_id: "b1",
            call_id: "c1",
            name: "subagent_control",
            arguments,
        };

        // Unknown id returns failure rather than empty Ok.
        let (missing, seq) = rt
            .execute_subagent_control(inv(r#"{"action":"wait","id":"nope"}"#), 1)
            .await
            .unwrap();
        assert!(!missing.success);

        // Wait with id=None collects the already-completed uncollected background result.
        let (collected, seq) = rt
            .execute_subagent_control(inv(r#"{"action":"wait"}"#), seq)
            .await
            .unwrap();
        assert!(collected.success);
        assert!(collected.output.contains("bg-fast"));

        // Second wait sees nothing left pending.
        let (empty, seq) = rt
            .execute_subagent_control(inv(r#"{"action":"wait"}"#), seq)
            .await
            .unwrap();
        assert!(empty.success);
        assert!(empty.output.contains("Nenhum subagente ativo ou pendente"));

        // Timeout reports active subagent without cancelling it.
        reg.set_spawner(
            Arc::new(ScriptedSpawner {
                active: Arc::new(AtomicUsize::new(0)),
                peak: Arc::new(AtomicUsize::new(0)),
                delay: Duration::from_millis(120),
            }),
            crate::OperatingMode::Auto,
        );
        let slow_id = reg
            .spawn(
                SubagentSpawnRequest {
                    role: "Slow".into(),
                    prompt: "slow".into(),
                    readonly: true,
                    max_turns: 2,
                    ..SubagentSpawnRequest::default()
                },
                None,
            )
            .unwrap();
        let slow_args =
            serde_json::json!({"action":"wait","id":slow_id,"timeout_ms":20}).to_string();
        let (timed, _) = rt
            .execute_subagent_control(
                ToolInvocation {
                    batch_id: "b1",
                    call_id: "c2",
                    name: "subagent_control",
                    arguments: &slow_args,
                },
                seq,
            )
            .await
            .unwrap();
        assert!(timed.success);
        assert!(timed.output.contains("timeout"));
        assert!(reg.get(&slow_id).unwrap().status.is_active());
        let done = reg.wait_one(&slow_id, None).await.unwrap();
        assert_eq!(done.status, SubagentStatus::Completed);
    }


    #[test]
    fn sanitize_fork_context_strips_unsettled_trailing_tool_call() {
        let messages = vec![
            ProviderMessage::user("initial task"),
            ProviderMessage::assistant(
                "",
                vec![crate::provider::ProviderToolCall {
                    id: "c1".into(),
                    name: "read".into(),
                    arguments: r#"{"path":"a.rs"}"#.into(),
                }],
            ),
            ProviderMessage::tool("read", "c1", "contents"),
            ProviderMessage::assistant(
                "spawning subagent",
                vec![crate::provider::ProviderToolCall {
                    id: "c2".into(),
                    name: "subagent".into(),
                    arguments: r#"{"role":"worker","prompt":"go"}"#.into(),
                }],
            ),
        ];
        let sanitized = sanitize_fork_context(&messages);
        assert_eq!(sanitized.len(), 3);
        assert_eq!(sanitized.last().unwrap().role, "tool");
    }

    #[test]
    fn apply_result_limit_and_spill_persists_large_output_to_artifact_store() {
        let dir = std::env::temp_dir().join(format!("slim-subagent-spill-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = ArtifactStore::new(&dir).unwrap();
        let big = format!("HEAD-{}-TAIL", "x".repeat(2_000));
        let (limited, handle) = apply_result_limit_and_spill(&big, 600, "sub-9", Some(&store));
        let handle = handle.expect("artifact handle");
        assert!(limited.contains(&handle.id));
        let reg = SubagentRegistry::new();
        reg.record_spilled_artifact(handle.clone());
        assert!(reg.has_spilled_artifact(&handle.id));
        assert_eq!(reg.spilled_artifacts().len(), 1);
        assert!(
            limited.chars().count() <= 600,
            "len={}",
            limited.chars().count()
        );
        assert!(limited.contains("HEAD-"));
        assert!(limited.contains("-TAIL"));
        assert!(limited.contains("artifact_read"));
        let entry = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .find(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
            .expect("artifact file");
        let saved = std::fs::read_to_string(entry.path()).unwrap();
        assert_eq!(saved, big);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn resume_with_message_continues_completed_subagent_from_saved_conversation() {
        struct ResumeSpawner;
        impl SubagentSpawner for ResumeSpawner {
            fn run(
                &self,
                args: SubagentRunArgs,
            ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'static>>
            {
                Box::pin(async move {
                    let prev_count = args.resume_messages.as_ref().map_or(0, Vec::len);
                    let mut conv = args.resume_messages.unwrap_or_default();
                    conv.push(ProviderMessage::user(args.prompt.clone()));
                    let reply = format!("prev={prev_count}|prompt={}", args.prompt);
                    conv.push(ProviderMessage::assistant(reply.clone(), Vec::new()));
                    args.registry.save_conversation(&args.id, conv);
                    Ok(reply)
                })
            }
        }

        let reg = SubagentRegistry::new();
        reg.set_spawner(Arc::new(ResumeSpawner), crate::OperatingMode::Auto);
        let id = reg
            .spawn(
                SubagentSpawnRequest {
                    role: "Resumable".into(),
                    prompt: "step1".into(),
                    ..SubagentSpawnRequest::default()
                },
                None,
            )
            .unwrap();
        let first = reg.wait_one(&id, None).await.unwrap();
        assert_eq!(first.status, SubagentStatus::Completed);
        assert_eq!(first.result.as_deref(), Some("prev=0|prompt=step1"));

        // Resuming a terminal subagent without a follow-up message fails cleanly.
        assert!(reg.resume_with_message(&id, None, None).is_err());

        // Resuming with a message relaunches using saved conversation (2 prior messages).
        let outcome = reg
            .resume_with_message(&id, Some("step2".into()), None)
            .unwrap();
        assert_eq!(outcome, SubagentResumeOutcome::Relaunched);
        assert_eq!(
            reg.get(&id).unwrap().result,
            None,
            "the old result leaves the screen"
        );
        let second = reg.wait_one(&id, None).await.unwrap();
        assert_eq!(second.status, SubagentStatus::Completed);
        assert_eq!(second.result.as_deref(), Some("prev=2|prompt=step2"));
    }

    #[tokio::test]
    async fn worktree_isolation_creates_isolates_and_cleans_empty_or_preserves_dirty_worktree() {
        let repo = std::env::temp_dir().join(format!("slim-wt-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        std::fs::create_dir_all(&repo).unwrap();
        run_git_checked(&repo, &["init"]).await.unwrap();
        run_git_checked(&repo, &["config", "user.name", "test"])
            .await
            .unwrap();
        run_git_checked(&repo, &["config", "user.email", "test@example.com"])
            .await
            .unwrap();
        std::fs::write(repo.join("a.txt"), "hello\n").unwrap();
        run_git_checked(&repo, &["add", "."]).await.unwrap();
        run_git_checked(&repo, &["commit", "-m", "init"])
            .await
            .unwrap();

        let clean = create_subagent_worktree(&repo, "clean").await.unwrap();
        assert!(clean.wt_cwd.join("a.txt").exists());
        let (kept_clean, summary_clean) = finalize_subagent_worktree(&clean, true).await;
        assert!(!kept_clean);
        assert!(summary_clean.is_none());
        assert!(!clean.wt_root.exists());

        let dirty = create_subagent_worktree(&repo, "dirty").await.unwrap();
        std::fs::write(dirty.wt_cwd.join("b.txt"), "new change\n").unwrap();
        assert!(!repo.join("b.txt").exists());
        let (kept_dirty, summary_dirty) = finalize_subagent_worktree(&dirty, true).await;
        assert!(kept_dirty);
        assert!(dirty.wt_root.exists());
        assert!(summary_dirty.unwrap().contains("b.txt"));

        let wt_str = dirty.wt_root.to_string_lossy().into_owned();
        let _ = run_git_checked(
            &dirty.repo_toplevel,
            &["worktree", "remove", "--force", &wt_str],
        )
            .await;
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[tokio::test]
    async fn create_subagent_worktree_reports_non_git_and_unborn_head_errors() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let non_git =
            std::env::temp_dir().join(format!("slim-wt-nongit-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&non_git).unwrap();
        let err_non_git = create_subagent_worktree(&non_git, "ng").await.unwrap_err();
        assert!(
            err_non_git.contains("repositório Git válido"),
            "unexpected non-git error: {err_non_git}"
        );
        let _ = std::fs::remove_dir_all(&non_git);

        let unborn =
            std::env::temp_dir().join(format!("slim-wt-unborn-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&unborn).unwrap();
        run_git_checked(&unborn, &["init"]).await.unwrap();
        let err_unborn = create_subagent_worktree(&unborn, "ub").await.unwrap_err();
        assert!(
            err_unborn.contains("HEAD válido"),
            "unexpected unborn-HEAD error: {err_unborn}"
        );
        let _ = std::fs::remove_dir_all(&unborn);
    }

    #[test]
    fn subagent_turns_are_uncapped_by_default_and_preserve_large_values() {
        assert_eq!(
            SubagentSpawnRequest::default().max_turns,
            DEFAULT_SUBAGENT_MAX_TURNS
        );
        let default_req: SubagentInput =
            serde_json::from_str(r#"{"role":"Audit","prompt":"inspect"}"#).unwrap();
        assert_eq!(
            default_req.into_spawn_request(None).max_turns,
            DEFAULT_SUBAGENT_MAX_TURNS
        );

        let large_req: SubagentInput =
            serde_json::from_str(r#"{"role":"Audit","prompt":"inspect","max_turns":5000}"#)
                .unwrap();
        assert_eq!(large_req.into_spawn_request(None).max_turns, 5000);
    }


    #[tokio::test]
    async fn apply_child_event_streams_reasoning_and_tracks_step_start_elapsed() {
        struct HoldSpawner;
        impl SubagentSpawner for HoldSpawner {
            fn run(
                &self,
                args: SubagentRunArgs,
            ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'static>>
            {
                Box::pin(async move {
                    args.cancel.cancelled().await;
                    Ok("done".into())
                })
            }
        }
        let reg = SubagentRegistry::new();
        reg.set_spawner(Arc::new(HoldSpawner), crate::OperatingMode::Auto);
        let id = reg
            .spawn(
                SubagentSpawnRequest {
                    role: "Investigar".into(),
                    prompt: "analisar".into(),
                    ..Default::default()
                },
                None,
            )
            .unwrap();

        assert!(reg.apply_child_event(&id, &EventKind::ThinkingStarted));
        assert!(!reg.apply_child_event(
            &id,
            &EventKind::ReasoningDelta {
                text: "verificando auth.rs ".into(),
            },
        ));
        assert!(!reg.apply_child_event(
            &id,
            &EventKind::ReasoningDelta {
                text: "e tokens".into(),
            },
        ));
        let snap = reg.get(&id).unwrap();
        assert!(snap.thinking);
        assert_eq!(snap.live_thinking, "verificando auth.rs e tokens");
        assert_eq!(snap.activity, "Pensando…");

        assert!(reg.apply_child_event(&id, &EventKind::ThinkingEnded));
        assert!(!reg.get(&id).unwrap().thinking);

        assert!(reg.apply_child_event(
            &id,
            &EventKind::ToolStarted {
                batch_id: "b1".into(),
                call_id: "c1".into(),
                name: "read".into(),
                arguments: r#"{"path":"src/auth.rs"}"#.into(),
            },
        ));
        let snap = reg.get(&id).unwrap();
        assert_eq!(snap.steps.len(), 1);
        assert!(snap.steps[0].running);
        assert_eq!(snap.steps[0].target, "src/auth.rs");

        assert!(!reg.apply_child_event(
            &id,
            &EventKind::AssistantTextDelta {
                text: "Resposta pronta".into(),
            },
        ));
        let snap = reg.get(&id).unwrap();
        assert!(!snap.thinking);
        assert_eq!(snap.live_text, "Resposta pronta");

        let _ = reg.cancel(&id);
    }

    #[test]
    fn needs_fork_context_ignores_false_and_matches_true() {
        let mk = |name: &str, args: &str| ProviderToolCall {
            id: "c1".into(),
            name: name.into(),
            arguments: args.into(),
        };
        assert!(!needs_fork_context(&[mk(
            "subagent",
            r#"{"role":"A","prompt":"fork_context is cool","fork_context":false}"#
        )]));
        assert!(needs_fork_context(&[mk(
            "subagent",
            r#"{"role":"A","prompt":"hi","fork_context":true}"#
        )]));
    }

    #[tokio::test]
    async fn pause_gate_releases_slot_while_paused_and_reacquires_on_resume() {
        let slots = Arc::new(Semaphore::new(1));
        let gate = PauseGate::with_slots(Arc::clone(&slots));
        let cancel = CancellationToken::new();
        let permit = Arc::clone(&slots).acquire_owned().await.unwrap();
        gate.store_permit(permit);
        assert_eq!(slots.available_permits(), 0);

        gate.pause();
        let g2 = gate.clone();
        let c2 = cancel.clone();
        let waiter = tokio::spawn(async move { g2.wait_if_paused(&c2).await });

        // Wait briefly for waiter to drop the permit while paused.
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(slots.available_permits(), 1);

        // Another subagent can take and return the slot while the first is paused.
        let other = Arc::clone(&slots)
            .try_acquire_owned()
            .expect("slot free while paused");
        drop(other);

        gate.resume();
        assert!(waiter.await.unwrap());
        assert_eq!(slots.available_permits(), 0);
        gate.release_permit();
        assert_eq!(slots.available_permits(), 1);
    }

    #[tokio::test]
    async fn update_seq_advances_after_text_cap_and_usage_callback_fires_once() {
        let reg = SubagentRegistry::new();
        let deltas = Arc::new(Mutex::new(Vec::<SubagentUsageDelta>::new()));
        let d2 = Arc::clone(&deltas);
        reg.set_on_usage(Arc::new(move |delta| {
            d2.lock().unwrap().push(delta);
        }));
        reg.set_spawner(
            Arc::new(ScriptedSpawner {
                active: Arc::new(AtomicUsize::new(0)),
                peak: Arc::new(AtomicUsize::new(0)),
                delay: Duration::from_secs(5),
            }),
            crate::OperatingMode::Auto,
        );
        let id = reg
            .spawn(
                SubagentSpawnRequest {
                    role: "Stream".into(),
                    prompt: "stream".into(),
                    ..Default::default()
                },
                None,
            )
            .unwrap();

        // Saturate live_text past MAX_LIVE_TEXT_BYTES.
        let big = "a".repeat(MAX_LIVE_TEXT_BYTES + 128);
        reg.apply_child_event(&id, &EventKind::AssistantTextDelta { text: big });
        let seq1 = reg.get(&id).unwrap().update_seq;
        let len1 = reg.get(&id).unwrap().live_text.len();
        reg.apply_child_event(
            &id,
            &EventKind::AssistantTextDelta {
                text: "more bytes".into(),
            },
        );
        let snap2 = reg.get(&id).unwrap();
        assert_eq!(snap2.live_text.len(), len1);
        assert!(
            snap2.update_seq > seq1,
            "update_seq must advance even when live_text is capped"
        );

        // Breakdown + Usage pair (Antigravity/Codex/OpenAI) must not double count.
        reg.apply_child_event(
            &id,
            &EventKind::UsageBreakdown {
                usage: crate::UsageBreakdown {
                    uncached_input_tokens: 100,
                    cache_read_tokens: 400,
                    cache_write_tokens: 50,
                    output_tokens: 25,
                    reasoning_tokens: 10,
                    ..Default::default()
                },
            },
        );
        reg.apply_child_event(
            &id,
            &EventKind::Usage {
                input_tokens: 550,
                output_tokens: 25,
            },
        );
        assert_eq!(deltas.lock().unwrap().len(), 1);
        assert_eq!(reg.total_tokens_spent(), 575);
        let snap3 = reg.get(&id).unwrap();
        assert_eq!(snap3.turns_used, 1);
        assert_eq!(snap3.input_tokens, 550);
        assert_eq!(snap3.output_tokens, 25);
        assert_eq!(snap3.uncached_input_tokens, 100);
        assert_eq!(snap3.reasoning_tokens, 10);

        // Anthropic/Devin pattern: UsageBreakdown carries real totals, terminal Usage is (0, 0).
        reg.apply_child_event(
            &id,
            &EventKind::UsageBreakdown {
                usage: crate::UsageBreakdown {
                    uncached_input_tokens: 200,
                    cache_read_tokens: 700,
                    cache_write_tokens: 100,
                    output_tokens: 150,
                    reasoning_tokens: 0,
                    ..Default::default()
                },
            },
        );
        reg.apply_child_event(
            &id,
            &EventKind::Usage {
                input_tokens: 0,
                output_tokens: 0,
            },
        );
        assert_eq!(deltas.lock().unwrap().len(), 2);
        assert_eq!(reg.total_tokens_spent(), 575 + 1150);
        let snap4 = reg.get(&id).unwrap();
        assert_eq!(snap4.turns_used, 2);
        assert_eq!(snap4.input_tokens, 550 + 1000);
        assert_eq!(snap4.output_tokens, 25 + 150);
        assert_eq!(snap4.uncached_input_tokens, 300);
        assert_eq!(snap4.cache_read_tokens, 1100);
        assert_eq!(snap4.cache_write_tokens, 150);

        // Fallback pattern without UsageBreakdown: Usage populates input/output/uncached.
        reg.apply_child_event(
            &id,
            &EventKind::Usage {
                input_tokens: 300,
                output_tokens: 40,
            },
        );
        assert_eq!(deltas.lock().unwrap().len(), 3);
        assert_eq!(reg.total_tokens_spent(), 575 + 1150 + 340);
        let snap5 = reg.get(&id).unwrap();
        assert_eq!(snap5.turns_used, 3);
        assert_eq!(snap5.input_tokens, 550 + 1000 + 300);
        assert_eq!(snap5.output_tokens, 25 + 150 + 40);
        assert_eq!(snap5.uncached_input_tokens, 300 + 300);
        let _ = reg.cancel(&id);
    }

    #[tokio::test]
    async fn resume_with_message_omits_empty_saved_conversation() {
        use std::sync::atomic::AtomicBool;
        struct InspectSpawner {
            saw_none_resume: Arc<AtomicBool>,
        }
        impl SubagentSpawner for InspectSpawner {
            fn run(
                &self,
                args: SubagentRunArgs,
            ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'static>>
            {
                let flag = Arc::clone(&self.saw_none_resume);
                Box::pin(async move {
                    if args.resume_messages.is_none() {
                        flag.store(true, Ordering::SeqCst);
                    }
                    Ok("done".into())
                })
            }
        }
        let saw_none = Arc::new(AtomicBool::new(false));
        let reg = SubagentRegistry::new();
        reg.set_spawner(
            Arc::new(InspectSpawner {
                saw_none_resume: Arc::clone(&saw_none),
            }),
            crate::OperatingMode::Auto,
        );
        let id = reg
            .spawn(
                SubagentSpawnRequest {
                    role: "audit".into(),
                    prompt: "first".into(),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let _ = reg.wait_one(&id, None).await;
        // Simulate evicted/empty saved_conversation (e.g., after prune_retained_conversations).
        reg.save_conversation(&id, Vec::new());
        saw_none.store(false, Ordering::SeqCst);
        let outcome = reg
            .resume_with_message(&id, Some("follow-up".into()), None)
            .unwrap();
        assert_eq!(outcome, SubagentResumeOutcome::RelaunchedWithoutHistory);
        let _ = reg.wait_one(&id, None).await;
        assert!(
            saw_none.load(Ordering::SeqCst),
            "relaunch with empty saved_conversation must pass resume_messages: None"
        );
    }

    #[tokio::test]
    async fn wait_cancel_while_running_returns_err_instead_of_false_ok() {
        struct HoldSpawner;
        impl SubagentSpawner for HoldSpawner {
            fn run(
                &self,
                args: SubagentRunArgs,
            ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'static>>
            {
                Box::pin(async move {
                    args.cancel.cancelled().await;
                    Ok("never".into())
                })
            }
        }
        let reg = SubagentRegistry::new();
        reg.set_spawner(Arc::new(HoldSpawner), crate::OperatingMode::Auto);
        let lifetime_cancel = CancellationToken::new();
        let wait_cancel = CancellationToken::new();
        let wc = wait_cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            wc.cancel();
        });
        let res = execute_subagent_request(
            &reg,
            SubagentSpawnRequest {
                role: "Slow".into(),
                prompt: "work".into(),
                ..Default::default()
            },
            Some(&lifetime_cancel),
        )
        .await;
        assert!(
            res.is_ok(),
            "subagent spawn must always return immediately in background: {res:?}"
        );
        let spawned_msg = res.unwrap();
        assert!(spawned_msg.contains("segundo plano"), "{spawned_msg}");
        // Control wait must return Err when wait_cancel fires while still running.
        let wait_cancel2 = CancellationToken::new();
        wait_cancel2.cancel();
        let wait_res = execute_subagent_control_action(
            &reg,
            SubagentControlInput {
                action: "wait".into(),
                id: Some("sub-1".into()),
                message: None,
                delivery: None,
                timeout_ms: None,
            },
            Some(lifetime_cancel.clone()),
            Some(&wait_cancel2),
            None,
        )
        .await;
        assert!(
            wait_res.is_err(),
            "control wait cancelled while running must return Err: {wait_res:?}"
        );
        // Interrupt without message pauses the subagent; interrupt with message steers & resumes it.
        let int_pause = execute_subagent_control_action(
            &reg,
            SubagentControlInput {
                action: "interrupt".into(),
                id: Some("sub-1".into()),
                message: None,
                delivery: None,
                timeout_ms: None,
            },
            Some(lifetime_cancel.clone()),
            None,
            None,
        )
        .await
        .expect("interrupt pause");
        assert!(int_pause.contains("pausado"), "{int_pause}");
        assert_eq!(reg.get("sub-1").unwrap().status, SubagentStatus::Paused);

        let int_steer = execute_subagent_control_action(
            &reg,
            SubagentControlInput {
                action: "interrupt".into(),
                id: Some("sub-1".into()),
                message: Some("change course now".into()),
                delivery: None,
                timeout_ms: None,
            },
            Some(lifetime_cancel.clone()),
            None,
            None,
        )
        .await
        .expect("interrupt steer");
        assert!(int_steer.contains("steer"), "{int_steer}");
        assert_ne!(reg.get("sub-1").unwrap().status, SubagentStatus::Paused);
        lifetime_cancel.cancel();
    }

    #[tokio::test]
    async fn spawner_panic_releases_semaphore_slot_and_unblocks_wait_one() {
        struct PanicSpawner;
        impl SubagentSpawner for PanicSpawner {
            fn run(
                &self,
                _args: SubagentRunArgs,
            ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'static>>
            {
                Box::pin(async move {
                    panic!("simulated subagent panic");
                })
            }
        }
        let reg = SubagentRegistry::new();
        reg.set_spawner(Arc::new(PanicSpawner), crate::OperatingMode::Auto);
        assert_eq!(reg.slots.available_permits(), MAX_CONCURRENT_SUBAGENTS);
        let id = reg
            .spawn(
                SubagentSpawnRequest {
                    role: "Boom".into(),
                    prompt: "explode".into(),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let info = tokio::time::timeout(Duration::from_secs(2), reg.wait_one(&id, None))
            .await
            .expect("wait_one must not hang after panic")
            .expect("entry present");
        assert_eq!(info.status, SubagentStatus::Failed);
        assert!(info.error.as_deref().unwrap_or("").contains("panic"));
        assert_eq!(
            reg.slots.available_permits(),
            MAX_CONCURRENT_SUBAGENTS,
            "semaphore permit must be released on panic"
        );
    }

    #[tokio::test]
    async fn pause_and_resume_reflects_released_slot_when_pool_is_full() {
        struct PauseAwareSpawner {
            entered_pause: Arc<tokio::sync::Notify>,
        }
        impl SubagentSpawner for PauseAwareSpawner {
            fn run(
                &self,
                args: SubagentRunArgs,
            ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'static>>
            {
                let entered = Arc::clone(&self.entered_pause);
                Box::pin(async move {
                    loop {
                        if args.pause.is_paused() {
                            entered.notify_one();
                            if !args.pause.wait_if_paused(&args.cancel).await {
                                return Err("cancelled".into());
                            }
                            args.registry.mark_running(&args.id);
                        }
                        if args.cancel.is_cancelled() {
                            return Err("cancelled".into());
                        }
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
            }
        }
        let entered = Arc::new(tokio::sync::Notify::new());
        let reg = SubagentRegistry::new();
        reg.set_spawner(
            Arc::new(PauseAwareSpawner {
                entered_pause: Arc::clone(&entered),
            }),
            crate::OperatingMode::Auto,
        );
        let first = reg
            .spawn(
                SubagentSpawnRequest {
                    role: "First".into(),
                    prompt: "work".into(),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        tokio::time::sleep(Duration::from_millis(25)).await;
        reg.pause(&first).unwrap();
        tokio::time::timeout(Duration::from_secs(1), entered.notified())
            .await
            .unwrap();
        // Wait until permit is returned to semaphore.
        for _ in 0..40 {
            if reg.slots.available_permits() == MAX_CONCURRENT_SUBAGENTS {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(reg.slots.available_permits(), MAX_CONCURRENT_SUBAGENTS);

        // Fill all 6 slots with other permits so no slot is free.
        let mut held = Vec::new();
        for _ in 0..MAX_CONCURRENT_SUBAGENTS {
            held.push(Arc::clone(&reg.slots).try_acquire_owned().unwrap());
        }
        reg.resume(&first).unwrap();
        assert_eq!(
            reg.get(&first).unwrap().status,
            SubagentStatus::Queued,
            "resuming without a held permit and with 0 free slots must show Queued"
        );
        drop(held);
        reg.cancel_all();
    }

    #[tokio::test]
    async fn relaunch_updates_max_turns_and_reports_missing_history_and_budget_stops() {
        struct CountingSpawner;
        impl SubagentSpawner for CountingSpawner {
            fn run(
                &self,
                args: SubagentRunArgs,
            ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'static>>
            {
                Box::pin(async move {
                    args.registry.apply_child_event(
                        &args.id,
                        &EventKind::Usage {
                            input_tokens: 10,
                            output_tokens: 5,
                        },
                    );
                    args.registry.apply_child_event(
                        &args.id,
                        &EventKind::Usage {
                            input_tokens: 10,
                            output_tokens: 5,
                        },
                    );
                    Ok("done".into())
                })
            }
        }
        let reg = SubagentRegistry::new();
        reg.set_spawner(Arc::new(CountingSpawner), crate::OperatingMode::Auto);
        let id = reg
            .spawn(
                SubagentSpawnRequest {
                    role: "Counter".into(),
                    prompt: "first".into(),
                    max_turns: 2,
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let first = reg.wait_one(&id, None).await.unwrap();
        assert_eq!(first.turns_used, 2);
        assert_eq!(first.max_turns, 2);

        // Relaunch via control action when saved_conversation is empty: must NOT claim saved history.
        let msg = execute_subagent_control_action(
            &reg,
            SubagentControlInput {
                action: "resume".into(),
                id: Some(id.clone()),
                message: Some("more".into()),
                delivery: None,
                timeout_ms: None,
            },
            None,
            None,
            None,
        )
        .await
        .unwrap();
        assert!(msg.contains("sem histórico anterior"), "{msg}");
        let second = reg.wait_one(&id, None).await.unwrap();
        assert_eq!(second.turns_used, 4);
        assert_eq!(second.max_turns, 4);
        assert!(second.turns_used <= second.max_turns);

        // Budget stop helpers map non-completion stops to explicit errors with partial text.
        assert!(budget_stop_reason(AgentLoopStop::TimeLimit).is_some());
        assert!(budget_stop_reason(AgentLoopStop::TokenLimit).is_some());
        assert!(budget_stop_reason(AgentLoopStop::TurnLimit).is_some());
        assert!(budget_stop_reason(AgentLoopStop::NoProgress).is_some());
        assert!(budget_stop_reason(AgentLoopStop::RepeatedFailedTool).is_some());
        assert!(budget_stop_reason(AgentLoopStop::ProviderCompleted).is_none());
        let formatted =
            format_budget_stop_error("Limite de tempo atingido.", "achado parcial", 2, 500);
        assert!(formatted.contains("2 instrução(ões) pendente(s)"));
        assert!(formatted.contains("achado parcial"));
    }

    #[test]
    fn emit_change_throttled_caps_burst_emissions_across_subagents() {
        let reg = SubagentRegistry::new();
        let count = Arc::new(AtomicUsize::new(0));
        let c2 = Arc::clone(&count);
        reg.set_on_change(Arc::new(move |_| {
            c2.fetch_add(1, Ordering::SeqCst);
        }));
        assert!(reg.emit_change_throttled(Duration::from_millis(80)));
        assert!(!reg.emit_change_throttled(Duration::from_millis(80)));
        assert!(!reg.emit_change_throttled(Duration::from_millis(80)));
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn subagent_initial_prompt_exposes_real_time_turn_and_token_limits() {
        let mut config = AgentLoopConfig::default();
        config.max_turns = 25;
        config.time_budget = Some(Duration::from_millis(DEFAULT_SUBAGENT_TIMEOUT_MS));
        config.max_total_tokens = Some(75_000);
        let line = super::super::agent_loop::format_initial_budget_limits(&config)
            .expect("subagent budget line");
        assert!(line.contains("25 turns"), "{line}");
        assert!(line.contains("10.0 min wall time"), "{line}");
        assert!(line.contains("75000 total tokens"), "{line}");
    }

    #[tokio::test]
    async fn fast_model_rejection_fallback_preserves_monotonic_next_seq() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let seen_models = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_models_srv = Arc::clone(&seen_models);
        let server = std::thread::spawn(move || {
            for attempt in 0..2 {
                let (mut stream, _) = listener.accept().expect("accept");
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
                reader.read_exact(&mut body).expect("read body");
                let parsed: Value = serde_json::from_slice(&body).expect("json body");
                if let Some(model) = parsed.get("model").and_then(Value::as_str) {
                    seen_models_srv.lock().unwrap().push(model.to_owned());
                }
                if attempt == 0 {
                    let err_body =
                        r#"{"error":{"type":"not_found_error","message":"model not found"}}"#;
                    write!(
                        stream,
                        "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{err_body}",
                        err_body.len()
                    )
                    .unwrap();
                } else {
                    let sse = concat!(
                        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"text\":\"fallback ok\"}}\n\n",
                        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
                        "data: {\"type\":\"message_stop\"}\n\n"
                    );
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                        sse.len()
                    )
                    .unwrap();
                }
            }
        });

        let root = crate::runtime::temp_root::TempRoot::new("subagent-fast-fallback-seq");
        let base_url = format!("http://{addr}");
        let adapter = crate::provider::CommandCodeAdapter::new(
            &base_url,
            "claude-sonnet-4-6",
            "fixture-key",
            None,
        )
        .expect("adapter");
        let client = HttpProviderClient::new(adapter, Duration::from_secs(5)).expect("client");
        let parent_handle = crate::context::CompactionHandle::default();
        let reg = SubagentRegistry::new();
        reg.set_spawner(
            Arc::new(ConcreteSubagentSpawner {
                client,
                mode: crate::OperatingMode::Auto,
                cwd: root.to_path_buf(),
                base_config: AgentLoopConfig {
                    max_turns: 4,
                    provider_recovery_backoff: Duration::from_millis(2),
                    ..AgentLoopConfig::default()
                },
                artifact_store: None,
                sensitive_values: SensitiveValues::default(),
                mcp: None,
                compaction_policy: crate::context::CompactionPolicy::default(),
                initial_workspace_snapshot: None,
                skill_discovery: None,
                parent_tools: None,
                parent_tool_registry: Runtime::new().tools.clone(),
                parent_warm_caches: Vec::new(),
                parent_compaction_handle: Some(parent_handle.clone()),
            }),
            crate::OperatingMode::Auto,
        );

        let id = reg
            .spawn(
                SubagentSpawnRequest {
                    role: "Audit".into(),
                    prompt: "check".into(),
                    model_tier: SubagentModelTier::Fast,
                    max_turns: 4,
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let done = reg.wait_one(&id, None).await.unwrap();
        server.join().expect("server");

        assert_eq!(done.status, SubagentStatus::Completed);
        assert_eq!(done.model.as_deref(), Some("claude-sonnet-4-6"));
        assert!(
            done.result
                .as_deref()
                .is_some_and(|r| r.contains("fallback ok")),
            "{:?}",
            done.result
        );
        assert!(parent_handle.is_fast_model_failed("command-code", "claude-haiku-4-5-20251001"));
        let models = seen_models.lock().unwrap().clone();
        assert_eq!(
            models,
            vec![
                "claude-haiku-4-5-20251001".to_owned(),
                "claude-sonnet-4-6".to_owned()
            ]
        );
    }

    #[test]
    fn subagent_info_deserializes_without_provider_field() {
        let legacy = json!({
            "id": "sub-1",
            "role": "Worker",
            "prompt_summary": "test",
            "mode": "auto",
            "status": "completed",
            "activity": "Concluído",
            "steps": [],
            "live_text": "",
            "result": "ok",
            "error": null,
            "elapsed_ms": 10,
            "input_tokens": 1,
            "output_tokens": 2,
            "pending_steers": 0,
            "queued_messages": 0
        });
        let info: SubagentInfo = serde_json::from_value(legacy).expect("deserialize legacy");
        assert_eq!(info.provider, None);
        assert_eq!(info.model, None);
    }

    #[test]
    fn sanitize_cross_provider_messages_handles_developer_images_and_orphans() {
        let mut dev = ProviderMessage::user("Stay concise.");
        dev.role = "developer".into();
        let mut tool_ok = ProviderMessage::tool("read", "call-1", "ok");
        tool_ok.content_blocks = vec![ProviderContentBlock::image("image/png", "AAAA")];
        let mut msgs = vec![
            dev,
            ProviderMessage::assistant(
                "Checking",
                vec![ProviderToolCall {
                    id: "call-1".into(),
                    name: "read".into(),
                    arguments: "{}".into(),
                }],
            ),
            tool_ok,
            ProviderMessage::tool("read", "missing-call", "orphan"),
        ];
        sanitize_cross_provider_messages(
            &mut msgs,
            ProviderKind::Anthropic,
            ProviderKind::Anthropic,
            false,
        );
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0].role, "user");
        assert!(msgs[0].content.starts_with("[developer] "));
        assert!(matches!(
            msgs[2].content_blocks.as_slice(),
            [ProviderContentBlock::Text(t)] if t == "[image omitted]"
        ));
    }

    #[tokio::test]
    async fn client_factory_routes_cross_provider_even_on_fast_tier_and_survives_reset() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let seen_models = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_models_srv = Arc::clone(&seen_models);
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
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
            reader.read_exact(&mut body).expect("read body");
            let parsed: Value = serde_json::from_slice(&body).expect("json body");
            if let Some(model) = parsed.get("model").and_then(Value::as_str) {
                seen_models_srv.lock().unwrap().push(model.to_owned());
            }
            let sse = concat!(
                "data: {\"id\":\"1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"custom ok\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}\n\n",
                "data: [DONE]\n\n"
            );
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                sse.len()
            )
            .unwrap();
        });

        struct CustomFactory {
            endpoint: String,
            model: String,
        }
        impl SubagentClientFactory for CustomFactory {
            fn try_run(
                &self,
                ctx: SubagentRuntimeContext,
                args: SubagentRunArgs,
            ) -> Pin<Box<dyn Future<Output = SubagentClientRunOutcome> + Send + 'static>>
            {
                let endpoint = self.endpoint.clone();
                let model = self.model.clone();
                Box::pin(async move {
                    let cfg = crate::provider::ProviderConfig::openai(endpoint, model, "k");
                    let adapter = crate::provider::OpenAiCompatibleAdapter::new(cfg).unwrap();
                    let client = HttpProviderClient::new(adapter, Duration::from_secs(5)).unwrap();
                    run_subagent_with_client(client, ctx, args, true).await
                })
            }
        }

        let root = crate::runtime::temp_root::TempRoot::new("subagent-custom-factory");
        let parent_adapter =
            crate::provider::AnthropicAdapter::new(crate::provider::ProviderConfig::anthropic(
                "http://127.0.0.1:1",
                "claude-sonnet-4-6",
                "parent-key",
            ))
        .expect("parent adapter");
        let parent_client =
            HttpProviderClient::new(parent_adapter, Duration::from_secs(5)).expect("client");

        let reg = SubagentRegistry::new();
        let deltas = Arc::new(Mutex::new(Vec::<SubagentUsageDelta>::new()));
        let deltas_cb = Arc::clone(&deltas);
        reg.set_on_usage(Arc::new(move |d| deltas_cb.lock().unwrap().push(d)));
        let notices = Arc::new(Mutex::new(Vec::<String>::new()));
        let notices_cb = Arc::clone(&notices);
        reg.set_on_notice(Arc::new(move |n| notices_cb.lock().unwrap().push(n)));
        reg.set_client_factory(Arc::new(CustomFactory {
            endpoint: format!("http://{addr}"),
            model: "custom-fast-override".into(),
        }));
        reg.set_spawner(
            Arc::new(ConcreteSubagentSpawner {
                client: parent_client,
                mode: crate::OperatingMode::Auto,
                cwd: root.to_path_buf(),
                base_config: AgentLoopConfig {
                    max_turns: 4,
                    ..AgentLoopConfig::default()
                },
                artifact_store: None,
                sensitive_values: SensitiveValues::default(),
                mcp: None,
                compaction_policy: crate::context::CompactionPolicy::default(),
                initial_workspace_snapshot: None,
                skill_discovery: None,
                parent_tools: None,
                parent_tool_registry: Runtime::new().tools.clone(),
                parent_warm_caches: Vec::new(),
                parent_compaction_handle: None,
            }),
            crate::OperatingMode::Auto,
        );

        let id = reg
            .spawn(
                SubagentSpawnRequest {
                    role: "Worker".into(),
                    prompt: "hello".into(),
                    model_tier: SubagentModelTier::Fast,
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let done = reg.wait_one(&id, None).await.unwrap();
        server.join().expect("server");

        assert_eq!(done.status, SubagentStatus::Completed);
        assert_eq!(done.provider.as_deref(), Some("openai-compatible"));
        assert_eq!(done.model.as_deref(), Some("custom-fast-override"));
        assert_eq!(
            seen_models.lock().unwrap().as_slice(),
            &["custom-fast-override"]
        );
        assert!(notices.lock().unwrap().is_empty());
        let recorded_deltas = deltas.lock().unwrap();
        assert!(!recorded_deltas.is_empty());
        assert_eq!(
            recorded_deltas[0].provider.as_deref(),
            Some("openai-compatible")
        );
        assert_eq!(
            recorded_deltas[0].model.as_deref(),
            Some("custom-fast-override")
        );

        reg.reset();
        assert!(reg.client_factory().is_some());
        reg.emit_notice("preserved".into());
        assert_eq!(notices.lock().unwrap().as_slice(), &["preserved"]);
    }

    #[tokio::test]
    async fn turn0_custom_failure_falls_back_to_parent_with_notice() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;

        let custom_listener = TcpListener::bind("127.0.0.1:0").expect("bind custom");
        let custom_addr = custom_listener.local_addr().expect("custom addr");
        let parent_listener = TcpListener::bind("127.0.0.1:0").expect("bind parent");
        let parent_addr = parent_listener.local_addr().expect("parent addr");

        let custom_srv = std::thread::spawn(move || {
            let (mut stream, _) = custom_listener.accept().expect("accept");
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
            let _ = reader.read_exact(&mut body);
            let err_body = r#"{"error":{"message":"invalid api key"}}"#;
            write!(
                stream,
                "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{err_body}",
                err_body.len()
            )
            .unwrap();
        });

        let parent_srv = std::thread::spawn(move || {
            let (mut stream, _) = parent_listener.accept().expect("accept");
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
            let _ = reader.read_exact(&mut body);
            let sse = concat!(
                "data: {\"id\":\"1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"parent rescued\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            );
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                sse.len()
            )
            .unwrap();
        });

        struct FailingFactory {
            endpoint: String,
        }
        impl SubagentClientFactory for FailingFactory {
            fn try_run(
                &self,
                ctx: SubagentRuntimeContext,
                args: SubagentRunArgs,
            ) -> Pin<Box<dyn Future<Output = SubagentClientRunOutcome> + Send + 'static>>
            {
                let endpoint = self.endpoint.clone();
                Box::pin(async move {
                    let cfg = crate::provider::ProviderConfig::openai(
                        endpoint,
                        "custom-model",
                        "bad-key",
                    );
                    let adapter = crate::provider::OpenAiCompatibleAdapter::new(cfg).unwrap();
                    let client = HttpProviderClient::new(adapter, Duration::from_secs(5)).unwrap();
                    run_subagent_with_client(client, ctx, args, true).await
                })
            }
        }

        let root = crate::runtime::temp_root::TempRoot::new("subagent-turn0-fallback");
        let parent_adapter =
            crate::provider::OpenAiCompatibleAdapter::new(crate::provider::ProviderConfig::openai(
                format!("http://{parent_addr}"),
                "parent-model",
                "ok-key",
            ))
        .unwrap();
        let parent_client =
            HttpProviderClient::new(parent_adapter, Duration::from_secs(5)).unwrap();

        let reg = SubagentRegistry::new();
        let notices = Arc::new(Mutex::new(Vec::<String>::new()));
        let notices_cb = Arc::clone(&notices);
        reg.set_on_notice(Arc::new(move |n| notices_cb.lock().unwrap().push(n)));
        reg.set_client_factory(Arc::new(FailingFactory {
            endpoint: format!("http://{custom_addr}"),
        }));
        reg.set_spawner(
            Arc::new(ConcreteSubagentSpawner {
                client: parent_client,
                mode: crate::OperatingMode::Auto,
                cwd: root.to_path_buf(),
                base_config: AgentLoopConfig {
                    max_turns: 4,
                    provider_recovery_backoff: Duration::from_millis(2),
                    ..AgentLoopConfig::default()
                },
                artifact_store: None,
                sensitive_values: SensitiveValues::default(),
                mcp: None,
                compaction_policy: crate::context::CompactionPolicy::default(),
                initial_workspace_snapshot: None,
                skill_discovery: None,
                parent_tools: None,
                parent_tool_registry: Runtime::new().tools.clone(),
                parent_warm_caches: Vec::new(),
                parent_compaction_handle: None,
            }),
            crate::OperatingMode::Auto,
        );

        let id = reg
            .spawn(
                SubagentSpawnRequest {
                    role: "Reviewer".into(),
                    prompt: "check".into(),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let done = reg.wait_one(&id, None).await.unwrap();
        custom_srv.join().expect("custom");
        parent_srv.join().expect("parent");

        assert_eq!(done.status, SubagentStatus::Completed);
        assert_eq!(done.model.as_deref(), Some("parent-model"));
        assert!(done
            .result
            .as_deref()
            .is_some_and(|r| r.contains("parent rescued")));
        assert_eq!(notices.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn clinepass_fast_model_failure_uses_provider_kind_name_key() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = std::thread::spawn(move || {
            for attempt in 0..2 {
                let (mut stream, _) = listener.accept().expect("accept");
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
                let _ = reader.read_exact(&mut body);
                if attempt == 0 {
                    let err_body =
                        r#"{"error":{"code":"model_not_found","message":"model not found"}}"#;
                    write!(
                        stream,
                        "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{err_body}",
                        err_body.len()
                    )
                    .unwrap();
                } else {
                    let sse = concat!(
                        "data: {\"id\":\"1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"clinepass fallback ok\"},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: [DONE]\n\n"
                    );
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                        sse.len()
                    )
                    .unwrap();
                }
            }
        });

        let root = crate::runtime::temp_root::TempRoot::new("subagent-clinepass-fast-key");
        let endpoint = format!("http://{addr}/api/v1/chat/completions");
        let adapter = crate::provider::ClinePassAdapter::new(
            &endpoint,
            "cline-pass/qwen3.7-max",
            "fixture-key",
            None,
        )
        .expect("clinepass adapter");
        let client = HttpProviderClient::new(adapter, Duration::from_secs(5)).expect("client");
        let parent_handle = crate::context::CompactionHandle::default();
        let reg = SubagentRegistry::new();
        reg.set_spawner(
            Arc::new(ConcreteSubagentSpawner {
                client,
                mode: crate::OperatingMode::Auto,
                cwd: root.to_path_buf(),
                base_config: AgentLoopConfig {
                    max_turns: 4,
                    provider_recovery_backoff: Duration::from_millis(2),
                    ..AgentLoopConfig::default()
                },
                artifact_store: None,
                sensitive_values: SensitiveValues::default(),
                mcp: None,
                compaction_policy: crate::context::CompactionPolicy::default(),
                initial_workspace_snapshot: None,
                skill_discovery: None,
                parent_tools: None,
                parent_tool_registry: Runtime::new().tools.clone(),
                parent_warm_caches: Vec::new(),
                parent_compaction_handle: Some(parent_handle.clone()),
            }),
            crate::OperatingMode::Auto,
        );

        let id = reg
            .spawn(
                SubagentSpawnRequest {
                    role: "Audit".into(),
                    prompt: "check".into(),
                    model_tier: SubagentModelTier::Fast,
                    max_turns: 4,
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let done = reg.wait_one(&id, None).await.unwrap();
        server.join().expect("server");

        assert_eq!(done.status, SubagentStatus::Completed);
        assert!(parent_handle.is_fast_model_failed("cline-pass", "cline-pass/deepseek-v4-flash"));
        assert!(!parent_handle.is_fast_model_failed("clinepass", "cline-pass/deepseek-v4-flash"));
    }

    #[tokio::test]
    async fn fork_context_preserves_history_recall_in_child_tools_envelope() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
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
            let _ = reader.read_exact(&mut body);
            let sse = concat!(
                "data: {\"id\":\"1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            );
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                sse.len()
            )
            .unwrap();
            String::from_utf8_lossy(&body).into_owned()
        });

        let root = crate::runtime::temp_root::TempRoot::new("subagent-fork-history-recall");
        let endpoint = format!("http://{addr}/v1/chat/completions");
        let adapter = crate::provider::OpenAiCompatibleAdapter::new(
            crate::provider::ProviderConfig::openai(&endpoint, "gpt-test", "fixture-key"),
        )
        .expect("adapter");
        let client = HttpProviderClient::new(adapter, Duration::from_secs(5)).expect("client");
        let parent_tools: Arc<[Value]> = Arc::from(vec![
            json!({"name": "read", "description": "read", "parameters": {"type": "object"}}),
            json!({"name": "history_recall", "description": "recall", "parameters": {"type": "object"}}),
        ]);
        let reg = SubagentRegistry::new();
        reg.set_spawner(
            Arc::new(ConcreteSubagentSpawner {
                client,
                mode: crate::OperatingMode::Auto,
                cwd: root.to_path_buf(),
                base_config: AgentLoopConfig {
                    max_turns: 2,
                    ..AgentLoopConfig::default()
                },
                artifact_store: None,
                sensitive_values: SensitiveValues::default(),
                mcp: None,
                compaction_policy: crate::context::CompactionPolicy::default(),
                initial_workspace_snapshot: None,
                skill_discovery: None,
                parent_tools: Some(parent_tools),
                parent_tool_registry: Runtime::new().tools.clone(),
                parent_warm_caches: Vec::new(),
                parent_compaction_handle: None,
            }),
            crate::OperatingMode::Auto,
        );

        let id = reg
            .spawn(
                SubagentSpawnRequest {
                    role: "Forked".into(),
                    prompt: "check".into(),
                    fork_context: true,
                    fork_messages: Some(vec![ProviderMessage::user("parent context")]),
                    max_turns: 2,
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let done = reg.wait_one(&id, None).await.unwrap();
        let captured = server.join().expect("server");
        assert_eq!(done.status, SubagentStatus::Completed);
        assert!(
            captured.contains("history_recall"),
            "forked child must preserve history_recall in tools_fingerprint: {captured}"
        );
    }
}
