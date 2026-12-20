use std::collections::{HashSet, VecDeque};
use std::fmt;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use slim_core::mcp::{McpManager, McpServerStatus};
use slim_core::provider::{
    clinepass_model, fetch_clinepass_catalog, is_clinepass_model_id, is_command_code_model_id,
    is_devin_model_id, is_open_design_model_id, is_vertex_model_id, is_xai_model_id, zen_model,
    ProviderKind, CLINEPASS_BASE_URL, CLINEPASS_DEFAULT_MODEL, COMMANDCODE_BASE_URL,
    COMMANDCODE_DEFAULT_MODEL, DEVIN_DEFAULT_BASE_URL, DEVIN_DEFAULT_MODEL, OPENCODE_GO_BASE_URL,
    OPENCODE_GO_DEFAULT_MODEL, OPENCODE_ZEN_BASE_URL, OPENCODE_ZEN_DEFAULT_MODEL,
    OPENCODE_ZEN_PUBLIC_KEY, OPEN_DESIGN_BASE_URL, OPEN_DESIGN_DEFAULT_MODEL,
    VERTEX_ADC_MARKER, VERTEX_DEFAULT_BASE_URL, VERTEX_DEFAULT_MODEL, XAI_BASE_URL,
    XAI_DEFAULT_MODEL,
};
use slim_core::runtime::CancellationToken;
use slim_core::session::{DurableSessionHeader, JsonlRepo, SessionFormat, SessionPreflight};
use slim_core::{
    interaction_route, EventKind, InteractionRequestId as CoreInteractionRequestId,
    InteractionResponder, ProviderError, ProviderMessage, SessionEvent, SessionEventSender,
};
use slim_tui::api::{
    CatalogSource as UiCatalogSource, ContentHandle, ContentRequestId, InteractionRequestId,
    LoginProvider, McpServerView, McpStatusView, ModelAlias, OpenCodeModelView, PageCursor,
    PromptAdmission, ReasoningEffort, ToolBatchId, ToolCallId, TranscriptMessage, TranscriptRole,
    UiChannels, UiCommand, UiEvent, WakeSignal, STREAM_EVENT_CAPACITY,
};

use crate::cli::parse_cli_args;
use crate::command_code_catalog::CommandCodeCatalog;
use crate::exit_codes::ExitCode;
use crate::headless::{
    execute_provider_turn, execute_provider_turn_async, format_run_stop_message,
    resolve_max_mutating_tool_calls, resolve_max_read_tool_calls, resolve_max_turns,
    resolve_timeout_secs, resume_messages_from_preflight,
    run_provider_resume_with_preflight_events_interactive_async, McpHandle, OutputFormat,
    ProviderExecution, ProviderRequest, ProviderRunOptions, SkillInstructions,
    MAX_SLASH_SKILL_BODY_BYTES,
};
use crate::oauth::{
    FreshCredential, OAuthCredential, OAuthError, OAuthProgress, OAuthProvider, OAuthService,
};
use crate::open_design_catalog::OpenDesignCatalog;
use crate::opencode_go_catalog::{CatalogSnapshot, CatalogSource, OpenCodeCatalog};
use crate::opencode_zen_catalog::OpenCodeZenCatalog;
use crate::{delete_api_key, load_local_images, save_api_key};

pub struct TuiRuntimeHandle {
    shutdown: Option<mpsc::Sender<UiCommand>>,
    worker: Option<thread::JoinHandle<Vec<String>>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TuiError {
    code: ExitCode,
    message: String,
}

impl TuiError {
    fn new(code: ExitCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn code(&self) -> ExitCode {
        self.code
    }
}

impl fmt::Display for TuiError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for TuiError {}

/// Single-flight guard for one catalog's live refresh. A stamp taken when a
/// refresh starts lets a superseded result be dropped instead of delivered.
#[derive(Clone, Default)]
struct RefreshGate {
    inflight: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
}

impl RefreshGate {
    /// Runs `work` in the background unless a refresh is already in flight,
    /// then hands its output to `deliver` if no newer refresh started meanwhile.
    fn spawn<T: Send + 'static>(
        &self,
        work: impl Future<Output = T> + Send + 'static,
        deliver: impl FnOnce(T) + Send + 'static,
    ) {
        if self.inflight.swap(true, Ordering::AcqRel) {
            return;
        }
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        let gate = self.clone();
        tokio::spawn(async move {
            let result = work.await;
            gate.inflight.store(false, Ordering::Release);
            if gate.generation.load(Ordering::Acquire) != generation {
                return;
            }
            deliver(result);
        });
    }
}

fn live_catalog_unavailable(label: &str, detail: impl fmt::Display) -> UiEvent {
    UiEvent::Notification {
        message: format!("{label} live catalog unavailable; using cache/fallback: {detail}"),
    }
}

fn clinepass_reasoning_levels(model: &str) -> Vec<ReasoningEffort> {
    slim_core::provider::gateway_reasoning_levels(ProviderKind::ClinePass, model)
        .iter()
        .filter_map(|level| ReasoningEffort::parse(level))
        .collect()
}

struct TuiStartup {
    request: Option<ProviderRequest>,
    oauth_session: Option<(OAuthProvider, OAuthCredential)>,
    options: ProviderRunOptions,
    initial_prompt: Option<String>,
    image_labels: Vec<String>,
    resume_path: Option<PathBuf>,
    resume_preflight: Option<SessionPreflight>,
    /// `/rename` before the session file exists (sessions are created lazily
    /// by the first prompt); written beside the journal at creation.
    pending_session_title: Option<String>,
    persist_sessions: bool,
    mode: slim_core::OperatingMode,
    effort: ReasoningEffort,
    endpoint_override: Option<EndpointOverride>,
    model_override: Option<String>,
    timeout: Duration,
    layered_config: Option<crate::config::LayeredConfig>,
    /// Project endpoint override held back because the workspace is untrusted.
    trust_notice: Option<String>,
    queue_bridge: Option<slim_tui::QueueJournalBridge>,
    subagent_factory: Option<Arc<crate::subagent_client::CliSubagentClientFactory>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct EndpointOverride {
    provider: Option<ProviderKind>,
    url: String,
}

impl TuiStartup {
    fn endpoint_override_for(&self, kind: ProviderKind) -> Option<&str> {
        self.endpoint_override
            .as_ref()
            .filter(|ov| ov.provider.is_none_or(|owner| owner == kind))
            .map(|ov| ov.url.as_str())
    }

    fn bind_or_clear_endpoint_override(&mut self, kind: ProviderKind) {
        if let Some(ov) = self.endpoint_override.as_mut() {
            match ov.provider {
                Some(owner) if owner != kind => {
                    self.endpoint_override = None;
                }
                None => {
                    ov.provider = Some(kind);
                }
                Some(_) => {}
            }
        }
    }
}

fn reset_turn_routing(startup: &mut TuiStartup) {
    startup.options.turn_routing = Some(crate::headless::SharedTurnRouting::default());
}

fn turn_routing_fingerprint_for(
    options: &ProviderRunOptions,
    resume_path: Option<&Path>,
    request: &ProviderRequest,
) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    std::mem::discriminant(&request.kind).hash(&mut hasher);
    request.endpoint.hash(&mut hasher);
    request.model.hash(&mut hasher);
    request.api_key.hash(&mut hasher);
    request.account_id.hash(&mut hasher);
    request.oauth.hash(&mut hasher);
    std::mem::discriminant(&request.mode).hash(&mut hasher);
    options.reasoning_effort.hash(&mut hasher);
    options.codex_fast.hash(&mut hasher);
    options.anthropic_fast.hash(&mut hasher);
    options
        .thinking_display
        .map(|display| std::mem::discriminant(&display))
        .hash(&mut hasher);
    options.adaptive_reasoning.hash(&mut hasher);
    resume_path.hash(&mut hasher);
    options.provider_session_id.hash(&mut hasher);
    hasher.finish()
}

fn sync_turn_routing_options(
    options: &mut ProviderRunOptions,
    resume_path: Option<&Path>,
    request: &ProviderRequest,
) {
    let fp = turn_routing_fingerprint_for(options, resume_path, request);
    let matches = options
        .turn_routing
        .as_ref()
        .is_some_and(|shared| shared.fingerprint == Some(fp));
    if !matches {
        options.turn_routing = Some(crate::headless::SharedTurnRouting {
            routing: slim_core::provider::TurnRouting::default(),
            fingerprint: Some(fp),
        });
    }
}

fn sync_turn_routing(startup: &mut TuiStartup, request: &ProviderRequest) {
    sync_turn_routing_options(
        &mut startup.options,
        startup.resume_path.as_deref(),
        request,
    );
}

fn is_official_anthropic_endpoint_url(endpoint: &str) -> bool {
    let rest = endpoint
        .strip_prefix("https://")
        .or_else(|| endpoint.strip_prefix("http://"))
        .unwrap_or(endpoint);
    let authority = rest.split('/').next().unwrap_or("");
    let host = authority
        .rsplit('@')
        .next()
        .unwrap_or(authority)
        .split(':')
        .next()
        .unwrap_or("");
    host.eq_ignore_ascii_case("api.anthropic.com")
}

static NEXT_TUI_SESSION_SUFFIX: AtomicU64 = AtomicU64::new(1);

struct SelectedTuiSession {
    preflight: SessionPreflight,
    history: Vec<ProviderMessage>,
}

fn sync_watched_jobs(
    watcher_jobs: &slim_core::runtime::ShellJobs,
    seen_jobs: &mut Vec<slim_core::runtime::ShellJobInfo>,
    warning_sink: &EventSink,
) -> bool {
    let mut emitted = false;
    let snapshot = watcher_jobs.list();
    let mut signature = snapshot.clone();
    for job in &mut signature {
        if matches!(
            job.state.as_str(),
            "running" | "interrupting" | "cancelling"
        ) {
            job.elapsed_ms = 0;
        }
    }
    if signature != *seen_jobs {
        *seen_jobs = signature;
        warning_sink.send(UiEvent::JobsChanged { jobs: snapshot });
        emitted = true;
    }
    for job in watcher_jobs.take_notifications() {
        warning_sink.send(UiEvent::Notification {
            message: job_finished_notice(&job),
        });
        emitted = true;
    }
    emitted
}

/// Toast for a job that ended: `shell-67 · concluído · 5s`. The exit code is
/// only worth a word when it is not a clean 0.
fn job_finished_notice(job: &slim_core::runtime::ShellJobInfo) -> String {
    let state = match job.state.as_str() {
        "completed" => "concluído",
        "cancelled" => "cancelado",
        "interrupted" => "interrompido",
        _ => "falhou",
    };
    let mut parts = vec![job.id.clone(), state.to_owned()];
    if let Some(code) = job.exit_code.filter(|code| *code != 0) {
        parts.push(format!("exit {code}"));
    }
    parts.push(if job.elapsed_ms < 1_000 {
        format!("{}ms", job.elapsed_ms)
    } else {
        format!("{}s", job.elapsed_ms / 1_000)
    });
    parts.join(" · ")
}

fn restored_todo_event(preflight: &SessionPreflight) -> Result<UiEvent, String> {
    let mut runtime = slim_core::runtime::Runtime::new();
    let cwd = preflight
        .header
        .as_ref()
        .ok_or("session header unavailable")?;
    runtime
        .restore_task_facts(
            &crate::headless::session_task_facts(preflight),
            std::path::Path::new(&cwd.cwd),
        )
        .map_err(provider_error_message)?;
    UiEvent::from_core(slim_core::SessionEvent::new(
        0,
        slim_core::EventKind::TodoChanged {
            items: runtime.todo_items(),
        },
    ))
    .ok_or_else(|| "task state event unavailable".into())
}

enum SlashSkillCommand {
    Selected {
        name: String,
    },
    Invoke {
        name: String,
        body: String,
        source: PathBuf,
    },
}

fn valid_slash_skill_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

#[derive(Clone, Eq, PartialEq)]
struct SkillDirStamp {
    path: PathBuf,
    exists: bool,
    modified: Option<std::time::SystemTime>,
    len: u64,
}

#[derive(Clone)]
struct CachedSkillNames {
    stamps: Vec<SkillDirStamp>,
    names: Vec<String>,
    warnings: String,
}

fn skill_dir_stamps(workspace_root: &Path) -> Vec<SkillDirStamp> {
    let mut dirs = vec![
        workspace_root.join(".slim").join("skills"),
        workspace_root.join(".claude").join("skills"),
        workspace_root.join(".agents").join("skills"),
        workspace_root.join(".codex").join("skills"),
    ];
    if let Some(profile) = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
    {
        for rel in [".slim", ".agents", ".codex"] {
            let candidate = profile.join(rel).join("skills");
            if !dirs.iter().any(|existing| existing == &candidate) {
                dirs.push(candidate);
            }
        }
    }
    dirs.into_iter()
        .map(|path| match std::fs::metadata(&path) {
            Ok(meta) => SkillDirStamp {
                path,
                exists: true,
                modified: meta.modified().ok(),
                len: meta.len(),
            },
            Err(_) => SkillDirStamp {
                path,
                exists: false,
                modified: None,
                len: 0,
            },
        })
        .collect()
}

/// Skill names for slash completion, discovered here (never on the TUI
/// thread) and attached to the workspace events that carry them. Cached by
/// skill-directory mtime so repeated lookups avoid redundant directory walks.
fn workspace_skill_names(workspace_root: &Path, warnings: &mut String) -> Vec<String> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<PathBuf, CachedSkillNames>>,
    > = std::sync::OnceLock::new();
    warnings.clear();
    if !workspace_root.is_dir() {
        return Vec::new();
    }
    let stamps = skill_dir_stamps(workspace_root);
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some(entry) = guard
            .get(workspace_root)
            .filter(|entry| entry.stamps == stamps)
        {
            warnings.clone_from(&entry.warnings);
            return entry.names.clone();
        }
    }
    let names: Vec<String> = slim_core::skills::discover_workspace(workspace_root)
        .map(|discovery| {
            *warnings = discovery.diagnostic_lines().join("\n");
            discovery
                .active_entries()
                .iter()
                .filter(|entry| valid_slash_skill_name(&entry.name))
                .map(|entry| entry.name.clone())
                .collect()
        })
        .unwrap_or_default();
    if let Ok(mut guard) = cache.lock() {
        if guard.len() >= 16 {
            guard.clear();
        }
        guard.insert(
            workspace_root.to_path_buf(),
            CachedSkillNames {
                stamps,
                names: names.clone(),
                warnings: warnings.clone(),
            },
        );
    }
    names
}

/// Memoized variant of [`workspace_skill_names`] so the startup
/// WorkspaceChanged + SessionRestored pair scans the same workspace once.
/// `warnings` holds the discovery diagnostics of the latest lookup.
#[derive(Default)]
struct SkillNameMemo {
    cached: Option<(PathBuf, PathBuf, Vec<String>, String)>,
    warnings: String,
}

impl SkillNameMemo {
    fn names(&mut self, root: Option<PathBuf>) -> Vec<String> {
        let Some(raw_root) = root else {
            self.warnings.clear();
            return Vec::new();
        };
        if let Some((_, _, names, cached_warnings)) = self
            .cached
            .as_ref()
            .filter(|(raw, canon, _, _)| *raw == raw_root || *canon == raw_root)
        {
            self.warnings.clone_from(cached_warnings);
            return names.clone();
        }
        let canon = raw_root.canonicalize().unwrap_or_else(|_| raw_root.clone());
        let names = workspace_skill_names(&canon, &mut self.warnings);
        self.cached = Some((raw_root, canon, names.clone(), self.warnings.clone()));
        names
    }
}

fn resolve_slash_skill_command(
    workspace_root: &Path,
    prompt: &str,
    known_skills: &[String],
) -> Result<Option<SlashSkillCommand>, String> {
    let trimmed = prompt.trim();
    let mut candidates = trimmed
        .split_whitespace()
        .filter_map(|token| {
            let name = token.strip_prefix('/')?;
            (valid_slash_skill_name(name)
                && !slim_tui::reducer::is_native_slash_command(name)
                && known_skills.iter().any(|known| known == name))
                .then_some((token, name))
        })
        .peekable();
    if candidates.peek().is_none() {
        return Ok(None);
    }
    let discovery = slim_core::skills::discover_workspace(workspace_root)
        .map_err(|error| format!("skill discovery: {error}"))?;
    let Some((token, name, entry)) = candidates
        .find_map(|(token, name)| discovery.active(name).map(|entry| (token, name, entry)))
    else {
        return Ok(None);
    };
    if trimmed == token {
        return Ok(Some(SlashSkillCommand::Selected {
            name: name.to_owned(),
        }));
    }
    let body = slim_core::skills::read_body(entry.path.join("SKILL.md"))
        .map_err(|error| format!("skill /{name}: {error}"))?;
    if body.trim().is_empty() {
        return Err(format!("skill /{name} has no instructions"));
    }
    if body.len() > MAX_SLASH_SKILL_BODY_BYTES {
        return Err(format!(
            "skill /{name} instructions exceed the {MAX_SLASH_SKILL_BODY_BYTES}-byte slash limit"
        ));
    }
    Ok(Some(SlashSkillCommand::Invoke {
        name: name.to_owned(),
        body,
        source: entry.path.join("SKILL.md"),
    }))
}

fn workspace_sessions_dir(workspace_root: &Path, create: bool) -> Result<Option<PathBuf>, String> {
    let workspace_root =
        fs::canonicalize(workspace_root).map_err(|error| format!("workspace path: {error}"))?;
    let requested = workspace_root.join(".slim").join("sessions");
    if create {
        fs::create_dir_all(&requested)
            .map_err(|error| format!("create session directory: {error}"))?;
    } else if !requested.exists() {
        return Ok(None);
    }
    let sessions =
        fs::canonicalize(&requested).map_err(|error| format!("session directory: {error}"))?;
    if !sessions.starts_with(&workspace_root) {
        return Err("session directory resolves outside the workspace".into());
    }
    Ok(Some(sessions))
}

/// Fresh `tui-…` session id; callers retry with a new suffix on collision.
fn tui_session_id(timestamp: u128) -> String {
    let suffix = NEXT_TUI_SESSION_SUFFIX.fetch_add(1, Ordering::Relaxed);
    format!("tui-{timestamp}-{}-{suffix}", std::process::id())
}

struct CreatedTuiSession {
    id: String,
    cwd: String,
    workspace: PathBuf,
}

async fn preopen_queue_journal(
    bridge: Option<slim_tui::QueueJournalBridge>,
    workspace: PathBuf,
    session_id: String,
    initial_in_flight: Option<String>,
) -> Result<(), String> {
    let Some(bridge) = bridge else {
        return Ok(());
    };
    let (session_id, journal) = tokio::task::spawn_blocking(move || {
        let mut journal = slim_core::session::PromptQueueJournal::open(&workspace, &session_id)
            .map_err(|error| format!("prompt queue open failed: {error}"))?;
        if let Some(prompt) = initial_in_flight {
            journal
                .save(slim_core::session::PromptQueueSnapshot {
                    pending: Vec::new(),
                    in_flight: Some(prompt),
                    recovery_draft: None,
                })
                .map_err(|error| format!("prompt queue persistence failed: {error}"))?;
        }
        Ok::<_, String>((session_id, journal))
    })
    .await
    .map_err(|error| format!("prompt queue open task failed: {error}"))??;
    bridge.seed_preopened(session_id, journal);
    Ok(())
}

async fn await_queue_durable(bridge: Option<slim_tui::QueueJournalBridge>) -> Result<(), String> {
    let Some(bridge) = bridge else {
        return Ok(());
    };
    tokio::task::spawn_blocking(move || bridge.wait_durable())
        .await
        .map_err(|error| format!("prompt queue durability task failed: {error}"))?
        .map_err(|error| format!("prompt queue persistence failed: {error}"))
}

fn create_tui_session(startup: &mut TuiStartup) -> Result<Option<CreatedTuiSession>, String> {
    if !startup.persist_sessions || startup.resume_path.is_some() {
        return Ok(None);
    }
    let workspace = startup
        .options
        .workspace_root
        .as_deref()
        .ok_or("workspace root is unavailable")?;
    let canonical_workspace =
        fs::canonicalize(workspace).map_err(|error| format!("workspace path: {error}"))?;
    let cwd = canonical_workspace
        .to_str()
        .ok_or("workspace path is not valid Unicode")?
        .to_owned();
    let sessions = workspace_sessions_dir(&canonical_workspace, true)?
        .ok_or("session directory is unavailable")?;
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "system clock is before the Unix epoch")?
        .as_nanos();

    for _ in 0..16 {
        let id = tui_session_id(timestamp);
        let path = sessions.join(format!("{id}.jsonl"));
        let header = DurableSessionHeader::new(&id, timestamp.to_string(), &cwd, None, None);
        match JsonlRepo::create(&path, header) {
            Ok(repo) => {
                let preflight = SessionPreflight::from_open_repo(&repo);
                drop(repo);
                super::headless::ensure_resume_preflight(&preflight)
                    .map_err(|error| format!("session preflight: {error}"))?;
                startup.resume_path = Some(preflight.path.clone());
                startup.options.provider_session_id = Some(id.clone());
                startup.resume_preflight = Some(preflight);
                return Ok(Some(CreatedTuiSession {
                    id,
                    cwd: display_workspace_path(&canonical_workspace),
                    workspace: canonical_workspace,
                }));
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(format!("create session: {error}")),
        }
    }
    Err("could not allocate a unique session file".into())
}

async fn create_tui_session_with_queue(
    startup: &mut TuiStartup,
    initial_in_flight: Option<String>,
) -> Result<Option<(String, String)>, String> {
    let Some(created) = create_tui_session(startup)? else {
        return Ok(None);
    };
    if let Err(error) = preopen_queue_journal(
        startup.queue_bridge.clone(),
        created.workspace,
        created.id.clone(),
        initial_in_flight,
    )
    .await
    {
        if let Some(path) = startup.resume_path.take() {
            let _ = fs::remove_file(path);
        }
        startup.resume_preflight = None;
        return Err(error);
    }
    Ok(Some((created.id, created.cwd)))
}

fn system_time_nanos(time: SystemTime) -> u128 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos())
}

/// Resume gate every durable session open shares. `label` prefixes the
/// refusal reason for the caller's audience.
fn validate_resume_preflight(preflight: &SessionPreflight, label: &str) -> Result<(), String> {
    super::headless::ensure_resume_preflight(preflight)
        .map_err(|error| format!("{label}: {error}"))?;
    slim_core::session::validate_resume_plan_from_preflight(preflight)
        .map_err(|error| format!("{label}: {error}"))?;
    Ok(())
}

/// Preflight plus the resume gate for an explicit `--resume`/session path.
fn durable_resume_preflight(path: impl AsRef<Path>) -> Result<SessionPreflight, String> {
    let preflight = slim_core::session::preflight_session(path)
        .map_err(|error| format!("durable resume: {error}"))?;
    validate_resume_preflight(&preflight, "durable resume")?;
    Ok(preflight)
}

/// Validation chain every session switch shares (automatic, by id and rewind).
fn selected_from_preflight(
    preflight: SessionPreflight,
    label: &str,
) -> Result<SelectedTuiSession, String> {
    validate_resume_preflight(&preflight, label)?;
    let history = resume_messages_from_preflight(&preflight).map_err(provider_error_message)?;
    Ok(SelectedTuiSession { preflight, history })
}

fn select_previous_tui_session(
    workspace_root: &Path,
    current_path: Option<&Path>,
) -> Result<Option<SelectedTuiSession>, String> {
    let current_path = current_path.and_then(|path| fs::canonicalize(path).ok());
    let mut candidates = sessions::scan_tui_sessions(workspace_root)?;
    candidates.retain(|candidate| current_path.as_ref() != Some(&candidate.path));
    candidates.sort_by(|left, right| left.order_key().cmp(&right.order_key()));
    while let Some(candidate) = candidates.pop() {
        let preflight = match slim_core::session::preflight_session(&candidate.path) {
            Ok(preflight) => preflight,
            Err(_) => continue,
        };
        if preflight.format != Some(SessionFormat::DurableV2)
            || (preflight.can_resume_v2() && preflight.records.is_empty())
        {
            continue;
        }
        let selected = selected_from_preflight(preflight, "previous session cannot be resumed")?;
        let has_user = selected
            .history
            .iter()
            .any(|message| message.role == "user");
        let has_assistant = selected
            .history
            .iter()
            .any(|message| message.role == "assistant");
        if has_user
            && has_assistant
            && !selected.preflight.summary.terminal_operation_ids.is_empty()
        {
            return Ok(Some(selected));
        }
    }
    Ok(None)
}

/// First-line decode of a durable session header. The strict deserialize
/// rejects non-v2 schema versions and non-session record types. The line
/// read is capped so a hostile or corrupt .jsonl in the sessions directory
/// cannot be loaded into memory whole.
fn read_session_header(path: &Path) -> Option<DurableSessionHeader> {
    read_session_header_and_metadata(path).map(|(header, _)| header)
}

fn read_session_header_and_metadata(
    path: &Path,
) -> Option<(DurableSessionHeader, Option<fs::Metadata>)> {
    const MAX_HEADER_LINE_BYTES: u64 = 64 * 1024;
    let file = fs::File::open(path).ok()?;
    let metadata = file.metadata().ok();
    let mut reader = std::io::BufReader::new(std::io::Read::take(file, MAX_HEADER_LINE_BYTES));
    let mut first_line = Vec::new();
    std::io::BufRead::read_until(&mut reader, b'\n', &mut first_line).ok()?;
    let header = serde_json::from_slice(&first_line).ok()?;
    Some((header, metadata))
}

fn transcript_messages(history: &[ProviderMessage]) -> Vec<TranscriptMessage> {
    let mut restored = Vec::new();
    let mut pending = std::collections::BTreeMap::new();
    for (index, message) in history.iter().enumerate() {
        match message.role.as_str() {
            "user" => restored.push(TranscriptMessage {
                role: TranscriptRole::User,
                text: message.content.clone(),
            }),
            "assistant" => {
                if !message.content.trim().is_empty() {
                    restored.push(TranscriptMessage {
                        role: TranscriptRole::Assistant,
                        text: message.content.clone(),
                    });
                }
                for call in &message.tool_calls {
                    pending.insert(call.id.as_str(), restored.len());
                    let batch_id = ToolBatchId(format!("history-batch-{index}").into());
                    restored.push(TranscriptMessage {
                        role: TranscriptRole::Tool {
                            batch_id: batch_id.clone(),
                            call_id: ToolCallId(format!("history-{index}:{}", call.id).into()),
                            name: call.name.clone(),
                            arguments: call.arguments.clone(),
                        },
                        text: String::new(),
                    });
                }
            }
            "tool" => {
                if let Some(position) = message
                    .tool_call_id
                    .as_deref()
                    .and_then(|id| pending.remove(id))
                {
                    restored[position].text.clone_from(&message.content);
                }
            }
            _ => {}
        }
    }
    restored
}

fn session_transcript(
    preflight: &SessionPreflight,
    skip: bool,
) -> Result<Vec<TranscriptMessage>, String> {
    let history = slim_core::session::provider_messages_from_records(preflight.records.iter())
        .map_err(str::to_owned)?;
    if skip {
        return Ok(Vec::new());
    }
    Ok(transcript_messages(&history))
}

/// Persists a `/rename` made before the session file existed, then tells the
/// TUI the current session's title (`None` when unnamed). Runs after every
/// session creation and switch so the rail is right in each.
fn announce_session_title(startup: &mut TuiStartup, sink: &EventSink) {
    if let (Some(title), Some(path)) = (
        startup.pending_session_title.take(),
        startup.resume_path.as_deref(),
    ) {
        if let Err(message) = sessions::write_session_title(path, &title) {
            let _ = sink.send(UiEvent::Notification { message });
        }
    }
    let title = startup
        .resume_path
        .as_deref()
        .and_then(sessions::read_session_title);
    let _ = sink.send(UiEvent::SessionTitleChanged { title });
}

/// Replaces the conversation with `selected`: history, task state, artifact
/// ids, tool registry, compaction state, pending `!` notes and the journal the
/// next prompt appends to; then tells the TUI. Shared by `ResumePrevious`,
/// `ResumeSession` and `RewindSession`. Returns false, changing nothing, when
/// the transcript or task state to show cannot be built.
fn session_job_metadata(preflight: &SessionPreflight) -> Vec<slim_core::runtime::ShellJobInfo> {
    let mut jobs = std::collections::BTreeMap::new();
    for record in &preflight.records {
        if let slim_core::session::DurableRecord::Fact { fact, .. } = record {
            if fact.namespace == "shell_job.v1" {
                if let Ok(job) =
                    serde_json::from_value::<slim_core::runtime::ShellJobInfo>(fact.value.clone())
                {
                    jobs.insert(job.id.clone(), job);
                }
            }
        }
    }
    jobs.into_values().collect()
}

async fn switch_session(
    startup: &mut TuiStartup,
    sink: &EventSink,
    skill_memo: &mut SkillNameMemo,
    user_shell_context: &UserShellContext,
    selected: SelectedTuiSession,
    notice: &str,
) -> bool {
    let workspace = startup
        .options
        .workspace_root
        .clone()
        .expect("workspace root initialized");
    let session_id = selected
        .preflight
        .session_id
        .clone()
        .unwrap_or_else(|| "unknown".into());
    let cwd = display_workspace_path(&workspace);
    let messages = match session_transcript(
        &selected.preflight,
        startup.options.skip_restored_transcript,
    ) {
        Ok(messages) => messages,
        Err(message) => {
            sink.send(UiEvent::RunFailed {
                run_id: None,
                message,
            });
            return false;
        }
    };
    let todo_event = match restored_todo_event(&selected.preflight) {
        Ok(event) => event,
        Err(message) => {
            sink.send(UiEvent::RunFailed {
                run_id: None,
                message,
            });
            return false;
        }
    };
    if !leave_session(startup, sink) {
        return false;
    }
    if let Err(message) = await_queue_durable(startup.queue_bridge.clone()).await {
        let _ = sink.send(UiEvent::Notification { message });
    }
    let canonical_workspace = fs::canonicalize(&workspace).unwrap_or_else(|_| workspace.clone());
    if let Err(message) = preopen_queue_journal(
        startup.queue_bridge.clone(),
        canonical_workspace,
        session_id.clone(),
        None,
    )
    .await
    {
        sink.send(UiEvent::RunFailed {
            run_id: None,
            message,
        });
        return false;
    }
    if let Some(jobs) = &startup.options.shell_jobs {
        jobs.restore_lost(&session_job_metadata(&selected.preflight));
    }
    startup.options.history = selected.history;
    startup.options.task_facts = crate::headless::session_task_facts(&selected.preflight);
    startup.options.artifact_ids = crate::headless::session_artifact_ids(&selected.preflight);
    startup.options.tool_registry = None;
    startup.options.ensure_shared_tool_registry();
    startup.resume_path = Some(selected.preflight.path.clone());
    startup.options.provider_session_id = selected
        .preflight
        .header
        .as_ref()
        .map(|h| h.id.clone())
        .or_else(|| Some(session_id.clone()));
    startup.resume_preflight = Some(selected.preflight);
    startup.pending_session_title = None;
    user_shell_context.clear();
    let skill_names = skill_memo.names(Some(workspace));
    let _ = sink.send(UiEvent::SessionRestored {
        session_id: slim_tui::api::SessionId(session_id.into()),
        cwd,
        messages,
        skill_names,
    });
    if let Some(jobs) = &startup.options.shell_jobs {
        sink.send(UiEvent::JobsChanged { jobs: jobs.list() });
    }
    announce_session_title(startup, sink);
    let _ = sink.send(todo_event);
    if !skill_memo.warnings.is_empty() {
        sink.send(UiEvent::Notification {
            message: skill_memo.warnings.clone(),
        });
    }
    let _ = sink.send(UiEvent::Notification {
        message: notice.to_owned(),
    });
    true
}

/// What leaving the current session takes, whatever comes next: a fresh
/// compaction state, and its jobs ended with their metadata recorded beside
/// it. False when the metadata could not be recorded; the session is kept.
fn leave_session(startup: &mut TuiStartup, sink: &EventSink) -> bool {
    if let Some(policy) = startup
        .options
        .compaction
        .as_ref()
        .map(slim_core::context::CompactionHandle::policy)
    {
        startup.options.compaction = Some(slim_core::context::CompactionHandle::new(policy));
    }
    if let Some(jobs) = &startup.options.shell_jobs {
        let count = jobs.running_count();
        if count > 0 {
            sink.send(UiEvent::Notification {
                message: format!("Encerrando {count} job(s) antes de trocar a sessão"),
            });
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(jobs.reset())
            });
        } else {
            jobs.clear_finished();
        }
        if let Err(message) = tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(persist_job_metadata(startup))
        }) {
            sink.send(UiEvent::Notification { message });
            return false;
        }
    }
    true
}

/// `/new`: leaves the current conversation, whose file stays resumable, for
/// an empty one. As at a clean start, no file exists until the next prompt
/// creates it.
fn start_new_session(
    startup: &mut TuiStartup,
    sink: &EventSink,
    skill_memo: &mut SkillNameMemo,
    user_shell_context: &UserShellContext,
) {
    if !leave_session(startup, sink) {
        return;
    }
    let workspace = startup
        .options
        .workspace_root
        .clone()
        .expect("workspace root initialized");
    startup.options.history.clear();
    startup.options.task_facts.clear();
    startup.options.artifact_ids.clear();
    startup.options.tool_registry = None;
    startup.options.ensure_shared_tool_registry();
    startup.resume_path = None;
    startup.resume_preflight = None;
    startup.pending_session_title = None;
    user_shell_context.clear();
    let cwd = display_workspace_path(&workspace);
    let skill_names = skill_memo.names(Some(workspace));
    if let Some(bridge) = &startup.queue_bridge {
        bridge.begin_session_clear();
    }
    let _ = sink.send(UiEvent::SessionCleared { cwd, skill_names });
    if let Some(jobs) = &startup.options.shell_jobs {
        sink.send(UiEvent::JobsChanged { jobs: jobs.list() });
    }
    if !skill_memo.warnings.is_empty() {
        sink.send(UiEvent::Notification {
            message: skill_memo.warnings.clone(),
        });
    }
    let _ = sink.send(UiEvent::Notification {
        message: "Nova sessão. A anterior continua em /resume.".into(),
    });
}

pub fn run_tui(args: Vec<String>) -> Result<(), TuiError> {
    let oauth = OAuthService::production()
        .map_err(|error| TuiError::new(ExitCode::Auth, error.to_string()))?;
    let mut startup = prepare_tui(args, &oauth)?;
    let initial_prompt = startup.initial_prompt.clone();
    let queue_bridge = slim_tui::QueueJournalBridge::new();
    startup.queue_bridge = Some(queue_bridge.clone());
    let (runtime, channels) = spawn_tui_session(startup, oauth).map_err(tui_provider_error)?;
    let result =
        slim_tui::run_app_with_initial_prompt_and_bridge(channels, initial_prompt, queue_bridge)
            .map_err(|error| TuiError::new(ExitCode::Internal, error.to_string()));
    let worker_result = runtime.finish();
    if let Ok(warnings) = &worker_result {
        for warning in warnings {
            eprintln!("warning: {warning}");
        }
    }
    result.and(worker_result.map(|_| ()))
}

fn prepare_tui(args: Vec<String>, oauth: &OAuthService) -> Result<TuiStartup, TuiError> {
    prepare_tui_in(args, oauth, None)
}

/// [`prepare_tui`] for a host whose workspace is not the process directory:
/// the project `slim.toml` comes from `workspace`.
fn prepare_tui_in(
    args: Vec<String>,
    oauth: &OAuthService,
    workspace: Option<&Path>,
) -> Result<TuiStartup, TuiError> {
    let parsed = parse_cli_args(&args)
        .map_err(|output| TuiError::new(output.code, output.stderr.trim_end().to_owned()))?;
    if parsed.format == OutputFormat::Jsonl {
        return Err(TuiError::new(
            ExitCode::InputRequired,
            "--jsonl is available only in headless mode",
        ));
    }
    if parsed.session_path.is_some() {
        return Err(TuiError::new(
            ExitCode::InputRequired,
            "--session is only available in headless mode; TUI creates sessions automatically (use --resume PATH to continue an existing session)",
        ));
    }
    if parsed.recover_path.is_some() {
        return Err(TuiError::new(
            ExitCode::InputRequired,
            "--recover is available only in headless mode",
        ));
    }
    let (resume_path, resume_preflight) = if let Some(path) = parsed.resume_path.as_deref() {
        let preflight = durable_resume_preflight(path)
            .map_err(|message| TuiError::new(ExitCode::Blocked, message))?;
        (Some(preflight.path.clone()), Some(preflight))
    } else {
        (None, None)
    };
    let initial_prompt = parsed
        .prompt
        .or_else(|| (!parsed.positional.is_empty()).then(|| parsed.positional.join(" ")));
    let layered_config = match workspace {
        Some(root) => crate::config::load_layered_for(root),
        None => crate::config::load_layered(),
    }
    .map_err(|error| TuiError::new(ExitCode::Internal, format!("config error: {error}")))?;
    let workspace_trusted = parsed.trust_project
        || workspace
            .map(Path::to_path_buf)
            .or_else(|| std::env::current_dir().ok())
            .is_some_and(|dir| crate::is_workspace_trusted(&dir));
    let trust_notice = layered_config
        .has_untrusted_project_endpoint(workspace_trusted)
        .then_some("project endpoint override ignored (workspace not trusted)")
        .map(str::to_owned);
    let timeout = resolve_timeout_secs(layered_config.timeout_secs).map_err(|error| {
        TuiError::new(
            ExitCode::InputRequired,
            match error {
                ProviderError::InvalidResponse { message } => message,
                other => other.to_string(),
            },
        )
    })?;
    let run_limits = layered_config.run_limits();
    let compaction_policy = layered_config
        .compaction_policy()
        .map_err(|error| TuiError::new(ExitCode::Internal, format!("config error: {error}")))?;
    let endpoint_override = parsed
        .endpoint
        .or_else(|| std::env::var("SLIM_ENDPOINT").ok())
        .or_else(|| {
            layered_config
                .effective_endpoint(workspace_trusted)
                .map(str::to_owned)
        });
    let explicit_model = parsed.model.or_else(|| std::env::var("SLIM_MODEL").ok());
    let model_override = explicit_model
        .clone()
        .or_else(|| layered_config.model.clone());
    let explicit_effort = parsed.effort.is_some();
    let mut configured_effort = parsed
        .effort
        .or_else(|| std::env::var("SLIM_EFFORT").ok())
        .filter(|value| !value.is_empty())
        .or_else(|| layered_config.effort.clone())
        .filter(|value| !value.is_empty())
        .map(|value| {
            ReasoningEffort::parse(&value).ok_or_else(|| {
                TuiError::new(
                    ExitCode::InputRequired,
                    "unsupported configured reasoning effort",
                )
            })
        })
        .transpose()?;
    let mut effort = configured_effort.unwrap_or(ReasoningEffort::High);
    let explicit_provider = parsed
        .provider
        .or_else(|| std::env::var("SLIM_PROVIDER").ok());

    let mut auth_resolver = StartupAuthResolver::new(oauth);
    let mut explicit_provider_kind = None;
    let (mut request, oauth_session) = if let Some(provider_name) = explicit_provider {
        let kind = provider_kind(&provider_name)?;
        explicit_provider_kind = Some(kind);
        auth_resolver.request_for_kind(
            kind,
            parsed.mode,
            endpoint_override.as_deref(),
            model_override.as_deref(),
            timeout,
            |resolver| {
                let active = resolver.active_oauth()?;
                // An embedded host runs several conversations at once, each
                // naming its provider: the stored login of that provider is
                // used even when another conversation made a different one
                // active. The terminal keeps the active-login rule.
                if workspace.is_none() {
                    return Ok(active);
                }
                oauth_session_for_kind(kind, active, |provider| resolver.oauth_credential(provider))
            },
        )?
    } else if std::env::var_os("SLIM_API_KEY")
        .is_some_and(|v| !v.is_empty())
    {
        let request = auth_resolver.api_key_request(
            ProviderKind::OpenAiCompatible,
            parsed.mode,
            endpoint_override.as_deref(),
            model_override.as_deref(),
            timeout,
        )?;
        (request, None)
    } else {
        // Respect an explicit `active_provider` or `active_oauth` in auth.json
        // before falling back to OPENAI_API_KEY so OPENAI_API_KEY cannot hijack
        // a saved provider selection when no --provider flag was passed.
        let active_provider = auth_resolver.active_provider_key()?;
        let active_oauth = auth_resolver.active_oauth()?;
        if let Some(provider_name) = active_provider {
            let kind = provider_kind(&provider_name)?;
            auth_resolver.request_for_kind(
                kind,
                parsed.mode,
                endpoint_override.as_deref(),
                model_override.as_deref(),
                timeout,
                |_| Ok(active_oauth),
            )?
        } else if let Some((provider, credential)) = active_oauth {
            let request = oauth_request(
                provider,
                &credential,
                parsed.mode,
                endpoint_override.as_deref(),
                model_override.as_deref(),
                timeout,
            )?;
            (Some(request), Some((provider, credential)))
        } else if let Some(request) = auth_resolver.api_key_request(
            ProviderKind::OpenAiCompatible,
            parsed.mode,
            endpoint_override.as_deref(),
            model_override.as_deref(),
            timeout,
        )? {
            (Some(request), None)
        } else {
            (None, None)
        }
    };
    if let Some(request) = request.as_mut() {
        if parsed.codex_fast.is_some() && request.kind != ProviderKind::OpenAiCodex {
            return Err(TuiError::new(
                ExitCode::InputRequired,
                "--fast/--normal require the openai-codex provider",
            ));
        }
        if parsed.anthropic_fast && request.kind != ProviderKind::Anthropic {
            return Err(TuiError::new(
                ExitCode::InputRequired,
                "--anthropic-fast requires the anthropic provider",
            ));
        }
        if request.kind == ProviderKind::OpenAiCodex
            && slim_core::provider::codex_model(&request.model)
                .is_some_and(|model| !model.reasoning_levels.contains(&effort.id()))
        {
            return Err(TuiError::new(
                ExitCode::InputRequired,
                "configured effort is unsupported by the Codex model",
            ));
        }
        if explicit_model
            .as_deref()
            .is_some_and(|model| !crate::provider_compatible_model(request.kind, model))
        {
            return Err(TuiError::new(
                ExitCode::InputRequired,
                "explicit model is unsupported by the selected provider",
            ));
        }
        request.timeout = timeout;
    }

    if let Some(model) = request
        .as_ref()
        .filter(|request| request.kind == ProviderKind::OpenCodeGo)
        .and_then(|request| crate::opencode_go_catalog::resolve_model(&request.model))
    {
        if !model.reasoning_levels.is_empty() {
            let levels: Vec<&str> = model.reasoning_levels.iter().map(String::as_str).collect();
            fit_effort_to_levels(
                &mut effort,
                &levels,
                configured_effort.is_some(),
                "OpenCode Go",
            )?;
        }
    }
    if let Some(model) = request
        .as_ref()
        .filter(|request| request.kind == ProviderKind::OpenCodeZen)
        .and_then(|request| zen_model(&request.model))
    {
        // Models without reasoning levels expose no effort knob; a globally
        // configured effort is left unsent by the adapter, not an error.
        if !model.reasoning_levels.is_empty() {
            fit_effort_to_levels(
                &mut effort,
                model.reasoning_levels,
                configured_effort.is_some(),
                "OpenCode Zen",
            )?;
        }
    }
    if let Some(entry) = request
        .as_ref()
        .filter(|request| request.kind == ProviderKind::Devin)
        .and_then(|request| crate::headless::devin_entry(&request.model))
    {
        if !entry.effort_routes.is_empty() {
            let levels: Vec<&str> = entry
                .effort_routes
                .iter()
                .map(|(route, _)| route.as_str())
                .collect();
            if !levels.contains(&effort.id()) {
                if explicit_effort {
                    return Err(TuiError::new(
                        ExitCode::InputRequired,
                        "configured effort is unsupported by the Devin model",
                    ));
                }
                configured_effort = None;
                effort = levels
                    .iter()
                    .find_map(|level| ReasoningEffort::parse(level))
                    .unwrap_or(ReasoningEffort::High);
            }
        }
    }
    let image_labels = parsed
        .image_paths
        .iter()
        .map(|path| {
            Path::new(path)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(path)
                .to_owned()
        })
        .collect();
    let content_blocks = load_local_images(&parsed.image_paths)
        .map_err(|error| TuiError::new(ExitCode::InputRequired, format!("image: {error}")))?;
    let mut options = run_limits.apply(
        ProviderRunOptions::default()
            .with_content_blocks(content_blocks)
            .with_compaction_handle(slim_core::context::CompactionHandle::new(compaction_policy)),
    );
    options.shell_job_limits = layered_config.shell_jobs.clone();
    options
        .shell_job_limits
        .validate()
        .map_err(|message| TuiError::new(ExitCode::InputRequired, message))?;
    if let Some(experiment_id) = parsed.experiment_id {
        options = options.with_experiment_id(experiment_id);
    }
    if let Some(task_id) = parsed.task_id {
        options = options.with_task_id(task_id);
    }
    options.trust_project = parsed.trust_project;
    options.host_mcp_config = parsed.mcp_config.clone().map(PathBuf::from);
    options.codex_fast = parsed
        .codex_fast
        .or(layered_config.codex_fast)
        .unwrap_or(false);
    options.anthropic_fast = parsed.anthropic_fast;
    options.subagent_default = Some(layered_config.subagents.clone());
    if configured_effort.is_some() {
        options = options.with_reasoning_effort(effort.id());
    }
    if let Some(display) = parsed.thinking_display {
        options = options.with_thinking_display(display);
    }
    if let Some(adaptive) = parsed.adaptive_reasoning {
        options = options.with_adaptive_reasoning(adaptive);
    }
    let endpoint_override = endpoint_override.map(|url| EndpointOverride {
        provider: request.as_ref().map(|r| r.kind).or(explicit_provider_kind),
        url,
    });
    Ok(TuiStartup {
        request,
        oauth_session,
        options,
        initial_prompt,
        image_labels,
        resume_path,
        resume_preflight,
        pending_session_title: None,
        persist_sessions: true,
        mode: parsed.mode,
        effort,
        endpoint_override,
        model_override,
        timeout,
        layered_config: Some(layered_config),
        trust_notice: trust_notice,
        queue_bridge: None,
        subagent_factory: None,
    })
}

/// Keeps `effort` when the model supports it. An unsupported effort the user
/// configured is refused; an inherited default moves to the model's first
/// supported level.
fn fit_effort_to_levels(
    effort: &mut ReasoningEffort,
    levels: &[&str],
    configured: bool,
    model_family: &str,
) -> Result<(), TuiError> {
    if levels.contains(&effort.id()) {
        return Ok(());
    }
    if configured {
        return Err(TuiError::new(
            ExitCode::InputRequired,
            format!("configured effort is unsupported by the {model_family} model"),
        ));
    }
    *effort = levels
        .iter()
        .find_map(|level| ReasoningEffort::parse(level))
        .unwrap_or(ReasoningEffort::High);
    Ok(())
}

fn provider_kind(name: &str) -> Result<ProviderKind, TuiError> {
    crate::cli::parse_provider_kind(name)
        .map_err(|message| TuiError::new(ExitCode::Provider, message))
}

/// What differs between the API-key providers; `/login`, model switching and
/// `/logout` are one flow parameterised by this.
struct ApiKeyProviderSpec {
    login: LoginProvider,
    kind: ProviderKind,
    /// Name the auth store tracks the provider under.
    store_key: &'static str,
    label: &'static str,
    base_url: &'static str,
    default_model: &'static str,
    /// Bearer that works without a saved key (Zen's free tier).
    public_key: Option<&'static str>,
    /// Provider-specific variables that outrank a saved key (after `SLIM_API_KEY`).
    env_keys: &'static [&'static str],
    is_model: fn(&str) -> bool,
}

const API_KEY_UNAVAILABLE: &str = "API-key login is unavailable for this provider.";

static API_KEY_PROVIDERS: [ApiKeyProviderSpec; 8] = [
    ApiKeyProviderSpec {
        login: LoginProvider::OpenCodeGo,
        kind: ProviderKind::OpenCodeGo,
        store_key: "opencode-go",
        label: "OpenCode Go",
        base_url: OPENCODE_GO_BASE_URL,
        default_model: OPENCODE_GO_DEFAULT_MODEL,
        public_key: None,
        env_keys: &["OPENCODE_API_KEY"],
        is_model: crate::opencode_go_catalog::known_model,
    },
    ApiKeyProviderSpec {
        login: LoginProvider::OpenCodeZen,
        kind: ProviderKind::OpenCodeZen,
        store_key: "opencode-zen",
        label: "OpenCode Zen",
        base_url: OPENCODE_ZEN_BASE_URL,
        default_model: OPENCODE_ZEN_DEFAULT_MODEL,
        public_key: Some(OPENCODE_ZEN_PUBLIC_KEY),
        env_keys: &["OPENCODE_API_KEY"],
        is_model: |id| zen_model(id).is_some(),
    },
    ApiKeyProviderSpec {
        login: LoginProvider::ClinePass,
        kind: ProviderKind::ClinePass,
        store_key: "cline-pass",
        label: "ClinePass",
        base_url: CLINEPASS_BASE_URL,
        default_model: CLINEPASS_DEFAULT_MODEL,
        public_key: None,
        env_keys: &["CLINEPASS_API_KEY"],
        is_model: is_clinepass_model_id,
    },
    ApiKeyProviderSpec {
        login: LoginProvider::CommandCode,
        kind: ProviderKind::CommandCode,
        store_key: "command-code",
        label: "Command Code",
        base_url: COMMANDCODE_BASE_URL,
        default_model: COMMANDCODE_DEFAULT_MODEL,
        public_key: None,
        env_keys: &["COMMANDCODE_API_KEY", "CMD_API_KEY"],
        is_model: is_command_code_model_id,
    },
    ApiKeyProviderSpec {
        login: LoginProvider::OpenDesign,
        kind: ProviderKind::OpenDesign,
        store_key: "open-design",
        label: "Open Design",
        base_url: OPEN_DESIGN_BASE_URL,
        default_model: OPEN_DESIGN_DEFAULT_MODEL,
        public_key: None,
        env_keys: &["OPEN_DESIGN_API_KEY"],
        is_model: is_open_design_model_id,
    },
    ApiKeyProviderSpec {
        login: LoginProvider::Devin,
        kind: ProviderKind::Devin,
        store_key: "devin",
        label: "Devin",
        base_url: DEVIN_DEFAULT_BASE_URL,
        default_model: DEVIN_DEFAULT_MODEL,
        public_key: None,
        env_keys: &["DEVIN_API_KEY"],
        is_model: is_devin_model_id,
    },
    ApiKeyProviderSpec {
        login: LoginProvider::Xai,
        kind: ProviderKind::Xai,
        store_key: "xai",
        label: "xAI",
        base_url: XAI_BASE_URL,
        default_model: XAI_DEFAULT_MODEL,
        public_key: None,
        env_keys: &["XAI_API_KEY"],
        is_model: is_xai_model_id,
    },
    ApiKeyProviderSpec {
        login: LoginProvider::GoogleVertex,
        kind: ProviderKind::GoogleVertex,
        store_key: "google-vertex",
        label: "Google Vertex AI",
        base_url: VERTEX_DEFAULT_BASE_URL,
        default_model: VERTEX_DEFAULT_MODEL,
        public_key: None,
        env_keys: &["GOOGLE_CLOUD_API_KEY", "VERTEX_API_KEY"],
        is_model: is_vertex_model_id,
    },
];

fn api_key_spec(login: LoginProvider) -> Option<&'static ApiKeyProviderSpec> {
    API_KEY_PROVIDERS.iter().find(|spec| spec.login == login)
}

fn api_key_spec_for_kind(kind: ProviderKind) -> Option<&'static ApiKeyProviderSpec> {
    API_KEY_PROVIDERS.iter().find(|spec| spec.kind == kind)
}

/// Request for `spec` with `api_key`, on the session's endpoint override.
fn api_key_provider_request(
    startup: &TuiStartup,
    spec: &ApiKeyProviderSpec,
    api_key: String,
    model: String,
) -> ProviderRequest {
    ProviderRequest {
        prompt: String::new(),
        mode: startup.mode,
        kind: spec.kind,
        endpoint: startup
            .endpoint_override_for(spec.kind)
            .map(str::to_owned)
            .unwrap_or_else(|| spec.base_url.into()),
        model,
        api_key,
        account_id: None,
        oauth: false,
        timeout: startup.timeout,
    }
}

/// Saves the key typed in `/login` and, on success, makes `spec` the active
/// provider (keeping the session's model when it belongs to it).
async fn save_api_key_login(
    spec: &ApiKeyProviderSpec,
    startup: &mut TuiStartup,
    sink: &EventSink,
    key: String,
) {
    let kind = spec.kind;
    let key_to_save = key.clone();
    match tokio::task::spawn_blocking(move || save_api_key(kind, &key_to_save)).await {
        Ok(Ok(())) => {
            let model = startup
                .model_override
                .as_deref()
                .filter(|model| (spec.is_model)(model))
                .unwrap_or(spec.default_model)
                .to_owned();
            startup.request = Some(api_key_provider_request(startup, spec, key, model.clone()));
            startup.oauth_session = None;
            let _ = sink.send(UiEvent::AuthStateChanged {
                provider: Some(spec.login),
                authenticated: true,
            });
            let _ = sink.send(UiEvent::ModelChanged { model });
            let _ = sink.send(UiEvent::Notification {
                message: format!("Connected: {}", spec.label),
            });
        }
        Ok(Err(error)) => {
            let _ = sink.send(UiEvent::LoginFailed {
                message: error.to_string(),
            });
        }
        Err(_) => {
            let _ = sink.send(UiEvent::LoginFailed {
                message: format!("{} key save task failed", spec.label),
            });
        }
    }
}

/// Stores Devin's session token, then starts on the account's default model
/// once discovery reports one; a failed refresh keeps the bundled default.
async fn finish_devin_login(startup: &mut TuiStartup, sink: &EventSink, token: String) {
    let Some(spec) = api_key_spec(LoginProvider::Devin) else {
        return;
    };
    save_api_key_login(spec, startup, sink, token.clone()).await;
    let connected = startup
        .request
        .as_ref()
        .is_some_and(|request| request.kind == ProviderKind::Devin && request.api_key == token);
    if !connected {
        return;
    }
    let Ok(catalog) = crate::devin_catalog::DevinCatalog::production() else {
        return;
    };
    let _ = sink.send(UiEvent::LoginProgress {
        message: "Loading Devin models…".into(),
    });
    let Ok(snapshot) = catalog.refresh(&token).await else {
        let _ = sink.send(UiEvent::Notification {
            message: "Devin catalog refresh failed; using the bundled models".into(),
        });
        return;
    };
    let default = snapshot
        .models
        .iter()
        .find(|model| model.default)
        .map(|model| model.id.clone());
    let _ = sink.send(devin_catalog_event(snapshot));
    if let (None, Some(model), Some(request)) =
        (&startup.model_override, default, startup.request.as_mut())
    {
        request.model.clone_from(&model);
        let _ = sink.send(UiEvent::ModelChanged { model });
    }
}

/// Why `model` at `effort` cannot be selected for `spec`, if it cannot.
fn model_switch_rejection(
    spec: &ApiKeyProviderSpec,
    model: &str,
    effort: ReasoningEffort,
) -> Option<String> {
    match spec.kind {
        ProviderKind::OpenCodeGo => (!crate::opencode_go_catalog::resolve_model(model)
            .is_some_and(|model| {
                model.reasoning_levels.is_empty()
                    || model
                        .reasoning_levels
                        .iter()
                        .any(|level| level == effort.id())
            }))
        .then(|| format!("Unsupported {} model or reasoning effort", spec.label)),
        // Models without reasoning levels take any effort (none is sent).
        ProviderKind::OpenCodeZen => (!zen_model(model).is_some_and(|model| {
            model.reasoning_levels.is_empty() || model.reasoning_levels.contains(&effort.id())
        }))
        .then(|| format!("Unsupported {} model or reasoning effort", spec.label)),
        // Fail fast on an unknown id instead of deferring to the adapter
        // (G249 TUI-side validation mirrored here). Live gateway slugs are
        // valid even when absent from the bundled catalog.
        kind => {
            if !(spec.is_model)(model) {
                return Some(format!("Unsupported {} model", spec.label));
            }
            let levels = slim_core::provider::gateway_reasoning_levels(kind, model);
            (!levels.is_empty() && !levels.contains(&effort.id()))
                .then(|| "Unsupported reasoning effort for this model".to_owned())
        }
    }
}

/// Devin effort validation uses the account catalog, whose lanes are dynamic.
fn devin_model_switch_rejection(
    spec: &ApiKeyProviderSpec,
    model: &str,
    effort: Option<ReasoningEffort>,
) -> Option<String> {
    if !(spec.is_model)(model) {
        return Some(format!("Unsupported {} model", spec.label));
    }
    let Some(effort) = effort else {
        return None;
    };
    let snapshot = crate::devin_catalog::DevinCatalog::production()
        .ok()
        .map(|catalog| catalog.load_or_fallback())?;
    let entry = snapshot.find(model)?;
    (!entry.effort_routes.is_empty()
        && !entry
            .effort_routes
            .iter()
            .any(|(route, _)| route == effort.id()))
    .then(|| "Unsupported reasoning effort for this model".to_owned())
}

/// Reasoning effort a switched session sends; `None` for OpenCode models that
/// expose no effort knob.
fn switched_reasoning_effort(
    spec: &ApiKeyProviderSpec,
    model: &str,
    effort: ReasoningEffort,
) -> Option<String> {
    let knobless = (spec.kind == ProviderKind::OpenCodeZen
        && zen_model(model).is_some_and(|model| model.reasoning_levels.is_empty()))
        || (spec.kind == ProviderKind::OpenCodeGo
            && crate::opencode_go_catalog::resolve_model(model)
                .is_some_and(|model| model.reasoning_levels.is_empty()));
    (!knobless).then(|| effort.id().into())
}

/// `/model` pick on an API-key provider: activates its saved login when the
/// session is on another provider, then applies model and effort.
fn switch_api_key_model(
    login: LoginProvider,
    startup: &mut TuiStartup,
    oauth: &OAuthService,
    sink: &EventSink,
    model: String,
    effort: Option<ReasoningEffort>,
) {
    let Some(spec) = api_key_spec(login) else {
        let _ = sink.send(UiEvent::Notification {
            message: API_KEY_UNAVAILABLE.into(),
        });
        return;
    };
    let rejection = if spec.kind == ProviderKind::Devin {
        devin_model_switch_rejection(spec, &model, effort)
    } else {
        effort.and_then(|effort| model_switch_rejection(spec, &model, effort))
    };
    if let Some(message) = rejection {
        let _ = sink.send(UiEvent::Notification { message });
        return;
    }
    let switched = match activate_api_key_provider(startup, oauth, spec, &model) {
        Ok(switched) => switched,
        Err(message) => {
            let _ = sink.send(UiEvent::Notification { message });
            return;
        }
    };
    let Some(request) = startup.request.as_mut() else {
        return;
    };
    request.model.clone_from(&model);
    if switched {
        let connect = slim_core::provider::ProviderTimeouts::production(startup.timeout).connect;
        if request.kind == ProviderKind::Devin {
            slim_core::provider::prewarm_devin_auth(&request.endpoint, &request.api_key, connect);
        } else {
            slim_core::provider::prewarm_connection(&request.endpoint, connect);
        }
        let _ = sink.send(UiEvent::AuthStateChanged {
            provider: Some(spec.login),
            authenticated: true,
        });
        let _ = sink.send(UiEvent::Notification {
            message: format!("Connected: {}", spec.label),
        });
    }
    startup.model_override = Some(model.clone());
    if let Some(effort) = effort {
        startup.effort = effort;
    }
    startup.options.reasoning_effort = match effort {
        Some(effort) => switched_reasoning_effort(spec, &model, effort),
        None => startup
            .options
            .reasoning_effort
            .as_deref()
            .and_then(ReasoningEffort::parse)
            .and_then(|current| switched_reasoning_effort(spec, &model, current)),
    };
    startup.options.context_window_tokens = None;
    let _ = sink.send(UiEvent::Notification {
        message: "Modelo aplicado nesta sessão · /model --default para salvar o padrão".into(),
    });
    let _ = sink.send(UiEvent::ModelChanged { model });
    if let Some(effort) = effort {
        let _ = sink.send(UiEvent::EffortChanged { effort });
    }
}

/// Makes `spec` the active provider from its saved key (or its public key).
/// `Ok(false)` when the session already runs on it.
fn activate_api_key_provider(
    startup: &mut TuiStartup,
    oauth: &OAuthService,
    spec: &ApiKeyProviderSpec,
    model: &str,
) -> Result<bool, String> {
    if startup
        .request
        .as_ref()
        .is_some_and(|request| request.kind == spec.kind)
    {
        return Ok(false);
    }
    let api_key = oauth
        .activate_api_key(spec.store_key)
        .map_err(|error| format!("Authentication: {error}"))?
        .or_else(|| spec.public_key.map(str::to_owned))
        .or_else(|| {
            (spec.kind == ProviderKind::GoogleVertex
                && slim_core::provider::has_vertex_adc_config())
            .then(|| VERTEX_ADC_MARKER.to_owned())
        })
        .ok_or_else(|| format!("{} login is not saved. Use /login.", spec.label))?;
    startup.bind_or_clear_endpoint_override(spec.kind);
    startup.request = Some(api_key_provider_request(
        startup,
        spec,
        api_key,
        model.to_owned(),
    ));
    startup.oauth_session = None;
    Ok(true)
}

/// `/logout` on an API-key provider: drops the saved key and, when an
/// environment key remains, says it still has precedence.
async fn logout_api_key_provider(
    spec: &ApiKeyProviderSpec,
    startup: &mut TuiStartup,
    sink: &EventSink,
) {
    let kind = spec.kind;
    let label = spec.label;
    match tokio::task::spawn_blocking(move || delete_api_key(kind)).await {
        Ok(Ok(())) => {
            startup.request = None;
            let _ = sink.send(UiEvent::AuthStateChanged {
                provider: None,
                authenticated: false,
            });
            if std::iter::once("SLIM_API_KEY")
                .chain(spec.env_keys.iter().copied())
                .any(|key| std::env::var_os(key).is_some())
            {
                let _ = sink.send(UiEvent::Notification {
                    message: format!(
                        "{label} disconnected; environment API key still has precedence"
                    ),
                });
            }
        }
        Ok(Err(error)) => {
            let _ = sink.send(UiEvent::RunFailed {
                run_id: None,
                message: error.to_string(),
            });
        }
        Err(_) => {
            let _ = sink.send(UiEvent::RunFailed {
                run_id: None,
                message: format!("{label} logout task failed"),
            });
        }
    }
}

type OAuthSession = (OAuthProvider, OAuthCredential);

struct StartupAuthResolver<'a> {
    oauth: &'a OAuthService,
    auth_path: Option<PathBuf>,
    auth_snapshot: Option<crate::auth::AuthSnapshot>,
    oauth_snapshot: Option<crate::auth::AuthSnapshot>,
}

impl<'a> StartupAuthResolver<'a> {
    fn new(oauth: &'a OAuthService) -> Self {
        Self {
            oauth,
            auth_path: None,
            auth_snapshot: None,
            oauth_snapshot: None,
        }
    }

    fn load_auth_snapshot(&mut self) -> Result<&crate::auth::AuthSnapshot, TuiError> {
        if self.auth_snapshot.is_none() {
            let path = crate::auth::auth_file_path().map_err(tui_auth_error)?;
            let snapshot = match path.as_deref() {
                Some(path) => crate::auth::load_auth_snapshot_at(path).map_err(tui_auth_error)?,
                None => crate::auth::load_auth_snapshot().map_err(tui_auth_error)?,
            };
            self.auth_path = path;
            self.auth_snapshot = Some(snapshot);
        }
        Ok(self.auth_snapshot.as_ref().expect("auth snapshot loaded"))
    }

    fn load_oauth_snapshot(&mut self) -> Result<&crate::auth::AuthSnapshot, TuiError> {
        if self.oauth_snapshot.is_none() {
            if self.auth_snapshot.is_none() {
                self.auth_path = crate::auth::auth_file_path().map_err(tui_auth_error)?;
            }
            let store_path = self.oauth.store_path();
            if self.auth_path.as_deref() == Some(store_path) {
                let _ = self.load_auth_snapshot()?;
                return Ok(self.auth_snapshot.as_ref().expect("auth snapshot loaded"));
            }
            let snapshot =
                crate::auth::load_auth_snapshot_at(store_path).map_err(tui_auth_error)?;
            self.oauth_snapshot = Some(snapshot);
        }
        Ok(self.oauth_snapshot.as_ref().expect("oauth snapshot loaded"))
    }

    fn api_key_request(
        &mut self,
        kind: ProviderKind,
        mode: slim_core::OperatingMode,
        endpoint: Option<&str>,
        model: Option<&str>,
        timeout: Duration,
    ) -> Result<Option<ProviderRequest>, TuiError> {
        let credential = if let Some(credential) = crate::auth::resolve_env_credential(kind) {
            Some(credential)
        } else {
            self.load_auth_snapshot()?
                .provider_credential(kind)
                .map_err(tui_auth_error)?
        };
        let credential = match credential {
            Some(credential) => credential,
            // Zen's free tier answers the literal `public` bearer; the adapter
            // still sends the required `x-opencode-session` header.
            None if kind == ProviderKind::OpenCodeZen => crate::auth::zen_public_credential(),
            None => return Ok(None),
        };
        if credential.oauth {
            return Ok(None);
        }
        let api_key = credential.access;
        let account_id = if kind == ProviderKind::OpenAiCodex {
            Some(
                crate::auth::resolve_codex_account_id(credential.account_id.as_deref(), &api_key)
                    .ok_or_else(|| {
                        tui_auth_error(
                            "Codex OAuth account id is required; use a ChatGPT access token JWT or TUI /login",
                        )
                    })?,
            )
        } else {
            None
        };
        let default_endpoint = crate::cli::default_provider_endpoint(kind);
        // G248: a configured model only applies when it belongs to this provider;
        // otherwise the provider default is used (no cross-kind leakage).
        let model = crate::cli::resolve_provider_model(kind, model);
        Ok(Some(ProviderRequest {
            prompt: String::new(),
            mode,
            kind,
            endpoint: endpoint.unwrap_or(default_endpoint).into(),
            model,
            api_key,
            account_id,
            oauth: false,
            timeout,
        }))
    }

    fn active_provider_key(&mut self) -> Result<Option<String>, TuiError> {
        Ok(self
            .load_oauth_snapshot()?
            .active_provider_key()
            .map(str::to_owned))
    }

    fn active_oauth(&mut self) -> Result<Option<OAuthSession>, TuiError> {
        let active = self
            .load_oauth_snapshot()?
            .active_oauth()
            .map_err(tui_auth_error)?;
        if let Some((provider, _)) = active.as_ref() {
            self.oauth.note_store_credential_seen(*provider);
        }
        Ok(active)
    }

    fn oauth_credential(
        &mut self,
        provider: OAuthProvider,
    ) -> Result<Option<OAuthCredential>, TuiError> {
        let credential = self
            .load_oauth_snapshot()?
            .oauth_credential(provider)
            .map_err(tui_auth_error)?;
        if credential.is_some() {
            self.oauth.note_store_credential_seen(provider);
        }
        Ok(credential)
    }

    /// Request for `kind`: its API key first, else the active OAuth login when it
    /// belongs to that kind. `active_oauth` is only consulted without an API key.
    fn request_for_kind(
        &mut self,
        kind: ProviderKind,
        mode: slim_core::OperatingMode,
        endpoint: Option<&str>,
        model: Option<&str>,
        timeout: Duration,
        active_oauth: impl FnOnce(&mut Self) -> Result<Option<OAuthSession>, TuiError>,
    ) -> Result<(Option<ProviderRequest>, Option<OAuthSession>), TuiError> {
        if let Some(request) = self.api_key_request(kind, mode, endpoint, model, timeout)? {
            return Ok((Some(request), None));
        }
        let Some((provider, credential)) =
            active_oauth(self)?.filter(|(provider, _)| provider_kind_for_oauth(*provider) == kind)
        else {
            return Ok((None, None));
        };
        let request = oauth_request(provider, &credential, mode, endpoint, model, timeout)?;
        Ok((Some(request), Some((provider, credential))))
    }
}

/// The OAuth login for `kind` when the host names its provider: the active
/// login when it belongs to `kind`, else the credential `stored` holds for the
/// OAuth provider of `kind`. `None` for kinds without OAuth or without a
/// stored login.
fn oauth_session_for_kind(
    kind: ProviderKind,
    active: Option<OAuthSession>,
    stored: impl FnOnce(OAuthProvider) -> Result<Option<OAuthCredential>, TuiError>,
) -> Result<Option<OAuthSession>, TuiError> {
    if let Some(session) = active.filter(|(provider, _)| provider_kind_for_oauth(*provider) == kind)
    {
        return Ok(Some(session));
    }
    let Some(provider) = [
        OAuthProvider::Anthropic,
        OAuthProvider::OpenAiCodex,
        OAuthProvider::Xai,
        OAuthProvider::AntigravityCli,
    ]
    .into_iter()
    .find(|provider| provider_kind_for_oauth(*provider) == kind) else {
        return Ok(None);
    };
    Ok(stored(provider)?.map(|credential| (provider, credential)))
}

fn tui_auth_error(error: impl fmt::Display) -> TuiError {
    TuiError::new(ExitCode::Auth, format!("authentication: {error}"))
}

fn oauth_request(
    provider: OAuthProvider,
    credential: &OAuthCredential,
    mode: slim_core::OperatingMode,
    endpoint: Option<&str>,
    model: Option<&str>,
    timeout: Duration,
) -> Result<ProviderRequest, TuiError> {
    let kind = provider_kind_for_oauth(provider);
    let default_endpoint = crate::cli::default_provider_endpoint(kind);
    // G248: a configured model only applies when it belongs to this provider.
    let model = crate::cli::resolve_provider_model(kind, model);
    let account_id = match provider {
        OAuthProvider::Anthropic => credential.account_id.clone(),
        OAuthProvider::OpenAiCodex => Some(credential.account_id.clone().ok_or_else(|| {
            TuiError::new(ExitCode::Auth, "Codex OAuth account id is missing")
        })?),
        OAuthProvider::Xai => None,
        OAuthProvider::AntigravityCli => credential.account_id.clone(),
    };
    let api_key = if provider == OAuthProvider::AntigravityCli {
        crate::auth::agy_credential_json(credential)
    } else {
        credential.access.clone()
    };
    Ok(ProviderRequest {
        prompt: String::new(),
        mode,
        kind,
        endpoint: endpoint.unwrap_or(default_endpoint).into(),
        model,
        api_key,
        account_id,
        oauth: true,
        timeout,
    })
}

fn provider_kind_for_oauth(provider: OAuthProvider) -> ProviderKind {
    crate::auth::provider_kind_for_oauth(provider)
}

impl TuiRuntimeHandle {
    /// Shut down and observe the worker result without exposing panic payloads.
    pub fn finish(mut self) -> Result<Vec<String>, TuiError> {
        self.shutdown_and_join()
    }

    fn shutdown_and_join(&mut self) -> Result<Vec<String>, TuiError> {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(UiCommand::Shutdown);
        }
        if let Some(worker) = self.worker.take() {
            worker.join().map_err(|_| {
                TuiError::new(
                    ExitCode::Internal,
                    "TUI worker thread failed; run completion and prior effects are unverified",
                )
            })
        } else {
            Ok(Vec::new())
        }
    }
}

impl Drop for TuiRuntimeHandle {
    fn drop(&mut self) {
        let _ = self.shutdown_and_join();
    }
}

pub fn run_provider_tui_turn(
    request: ProviderRequest,
    options: ProviderRunOptions,
) -> Result<Vec<UiEvent>, ProviderError> {
    let prompt = redact_for_ui(&request.prompt, &request.api_key);
    let execution = execute_provider_turn(request, None, options)?;
    project_sync_tui_events(prompt, execution.events)
}

static NEXT_SYNC_TUI_RUN_ID: AtomicU64 = AtomicU64::new(1);

fn project_sync_tui_events(
    prompt: String,
    core_events: Vec<SessionEvent>,
) -> Result<Vec<UiEvent>, ProviderError> {
    let run_id = NEXT_SYNC_TUI_RUN_ID
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
            current.checked_add(1)
        })
        .map_err(|_| ProviderError::InvalidResponse {
            message: "synchronous TUI run identity exhausted".into(),
        })?;
    let scope = format!("sync-run-{run_id}");
    let mut events = Vec::with_capacity(core_events.len() + 1);
    events.push(UiEvent::UserMessageAdded { text: prompt });
    events.extend(
        core_events
            .into_iter()
            .filter_map(UiEvent::from_core)
            .map(|event| namespace_projected_ids(event, &scope)),
    );
    Ok(events)
}

pub fn spawn_tui_runtime(
    request: ProviderRequest,
    options: ProviderRunOptions,
) -> Result<(TuiRuntimeHandle, UiChannels), ProviderError> {
    let oauth = OAuthService::production().map_err(|error| ProviderError::InvalidResponse {
        message: error.to_string(),
    })?;
    let effort = options
        .reasoning_effort
        .as_deref()
        .and_then(ReasoningEffort::parse)
        .unwrap_or(ReasoningEffort::High);
    let timeout = request.timeout;
    spawn_tui_session(
        TuiStartup {
            mode: request.mode,
            effort,
            request: Some(request),
            oauth_session: None,
            options,
            initial_prompt: None,
            image_labels: Vec::new(),
            resume_path: None,
            resume_preflight: None,
            pending_session_title: None,
            persist_sessions: false,
            endpoint_override: None,
            model_override: None,
            timeout,
            layered_config: None,
            trust_notice: None,
            queue_bridge: None,
            subagent_factory: None,
        },
        oauth,
    )
}

/// Spawn the same TUI bridge with an explicit, preflighted durable resume.
/// This is the programmatic seam used by the CLI and offline bridge tests;
/// ordinary TUI callers retain the non-durable path above.
pub fn spawn_tui_runtime_with_resume(
    request: ProviderRequest,
    session_path: impl Into<PathBuf>,
    options: ProviderRunOptions,
) -> Result<(TuiRuntimeHandle, UiChannels), ProviderError> {
    let oauth = OAuthService::production().map_err(|error| ProviderError::InvalidResponse {
        message: error.to_string(),
    })?;
    let effort = options
        .reasoning_effort
        .as_deref()
        .and_then(ReasoningEffort::parse)
        .unwrap_or(ReasoningEffort::High);
    let path = session_path.into();
    let preflight = durable_resume_preflight(&path)
        .map_err(|message| ProviderError::InvalidResponse { message })?;
    let timeout = request.timeout;
    spawn_tui_session(
        TuiStartup {
            mode: request.mode,
            effort,
            request: Some(request),
            oauth_session: None,
            options,
            initial_prompt: None,
            image_labels: Vec::new(),
            resume_path: Some(preflight.path.clone()),
            resume_preflight: Some(preflight),
            pending_session_title: None,
            persist_sessions: false,
            endpoint_override: None,
            model_override: None,
            timeout,
            layered_config: None,
            trust_notice: None,
            queue_bridge: None,
            subagent_factory: None,
        },
        oauth,
    )
}

/// Embedded host seam (GUI clients such as Bancada): the same startup the
/// terminal TUI uses — layered config, stored login with OAuth refresh and
/// lazily created durable sessions — driven through `UiChannels` instead of a
/// terminal. `args` are the TUI flags; `workspace_root` replaces the process
/// directory for tools and sessions. A `--prompt` in `args` is sent as the
/// first prompt.
pub fn spawn_embedded_runtime(
    args: Vec<String>,
    workspace_root: impl Into<PathBuf>,
) -> Result<(TuiRuntimeHandle, UiChannels), TuiError> {
    let oauth = OAuthService::production()
        .map_err(|error| TuiError::new(ExitCode::Auth, error.to_string()))?;
    let workspace_root = workspace_root.into();
    let mut startup = prepare_tui_in(args, &oauth, Some(&workspace_root))?;
    startup.options.workspace_root = Some(workspace_root);
    if startup.options.adaptive_reasoning.is_none()
        && std::env::var_os("SLIM_ADAPTIVE_REASONING").is_none()
    {
        startup.options.adaptive_reasoning = Some(true);
    }
    if startup.options.stable_tool_envelope.is_none()
        && std::env::var_os("SLIM_STABLE_TOOL_ENVELOPE").is_none()
    {
        startup.options.stable_tool_envelope = Some(true);
    }
    // The worker would otherwise create the session before the host can send
    // the prompt; `SendPrompt` creates it on the same path.
    let initial_prompt = startup.initial_prompt.take();
    let (runtime, channels) = spawn_tui_session(startup, oauth).map_err(tui_provider_error)?;
    if let Some(prompt) = initial_prompt {
        let _ = channels.commands.send(UiCommand::SendPrompt(prompt));
    }
    Ok((runtime, channels))
}

#[derive(Clone, Default)]
pub struct EmbeddedRuntimeExtras {
    pub in_process_mcp: Vec<crate::headless::InProcessMcpServer>,
    pub readonly_mcp_allowlist: Vec<String>,
    pub stable_tool_envelope: Option<bool>,
    pub shared_mcp: Option<crate::headless::McpHandle>,
    pub skip_restored_transcript: bool,
    pub disable_subagents: bool,
    pub disable_mcp: bool,
    pub subagent_default: Option<crate::config::SubagentDefaultConfig>,
}

/// Builds a shared project-scoped [`McpHandle`] (one per canonical checkout)
/// that can be passed via [`EmbeddedRuntimeExtras::shared_mcp`].
pub fn build_project_mcp_handle(
    cwd: &Path,
    trust_project: bool,
    host_mcp: Option<&Path>,
) -> Result<Option<crate::headless::McpHandle>, String> {
    let load = crate::mcp::load_mcp(cwd, trust_project, host_mcp)?;
    let Some(manager) = crate::mcp::build_mcp_manager(&load, cwd) else {
        return Ok(None);
    };
    if let Ok(rt) = shared_tui_runtime() {
        let _guard = rt.enter();
        manager.start_background_connect();
    }
    Ok(Some(crate::headless::McpHandle::new(manager)))
}

/// Reconciles an existing shared [`McpHandle`] with fresh config on disk
/// without tearing down unchanged servers or per-session overlays.
pub fn reconcile_project_mcp_handle(
    handle: &crate::headless::McpHandle,
    cwd: &Path,
    trust_project: bool,
    host_mcp: Option<&Path>,
) -> Result<(), String> {
    let load = crate::mcp::load_mcp(cwd, trust_project, host_mcp)?;
    handle.manager().reconcile(load.specs);
    if let Ok(rt) = shared_tui_runtime() {
        let _guard = rt.enter();
        handle.manager().start_background_connect();
    }
    Ok(())
}

/// Exposes the shared multi-threaded Tokio runtime for in-process desktop hosts
/// (avoiding ephemeral per-call `tokio::runtime::Builder` instances).
pub fn shared_runtime() -> Result<&'static tokio::runtime::Runtime, String> {
    shared_tui_runtime()
}

/// [`spawn_embedded_runtime`] for hosts that submit prompts themselves, the
/// way the TUI reducer does: `SetMode`/`AttachImage` first, then
/// `PreparePrompt` with their own admission (so `@path` mentions, `!` notes
/// and job completions reach the model). The `--prompt` in `args` (required
/// with `--resume`) is returned instead of being sent as a legacy
/// `SendPrompt`.
pub fn spawn_embedded_runtime_deferred(
    args: Vec<String>,
    workspace_root: impl Into<PathBuf>,
) -> Result<(TuiRuntimeHandle, UiChannels, Option<String>), TuiError> {
    spawn_embedded_runtime_deferred_with_extras(
        args,
        workspace_root,
        EmbeddedRuntimeExtras::default(),
    )
}

pub fn spawn_embedded_runtime_deferred_with_extras(
    args: Vec<String>,
    workspace_root: impl Into<PathBuf>,
    extras: EmbeddedRuntimeExtras,
) -> Result<(TuiRuntimeHandle, UiChannels, Option<String>), TuiError> {
    let oauth = OAuthService::production()
        .map_err(|error| TuiError::new(ExitCode::Auth, error.to_string()))?;
    let workspace_root = workspace_root.into();
    // A host-provided (or host-managed disabled) code intelligence replaces
    // startup's default builder so no unmanaged private pool is spawned.
    let mut startup = prepare_tui_in(args, &oauth, Some(&workspace_root))?;
    startup.options.workspace_root = Some(workspace_root);
    if startup.options.adaptive_reasoning.is_none()
        && std::env::var_os("SLIM_ADAPTIVE_REASONING").is_none()
    {
        startup.options.adaptive_reasoning = Some(true);
    }
    if extras.stable_tool_envelope.is_some() {
        startup.options.stable_tool_envelope = extras.stable_tool_envelope;
    } else if startup.options.stable_tool_envelope.is_none()
        && std::env::var_os("SLIM_STABLE_TOOL_ENVELOPE").is_none()
    {
        startup.options.stable_tool_envelope = Some(true);
    }
    if !extras.in_process_mcp.is_empty() {
        startup
            .options
            .extra_mcp_connections
            .extend(extras.in_process_mcp);
    }
    if !extras.readonly_mcp_allowlist.is_empty() {
        startup
            .options
            .mcp_readonly_allowlist
            .extend(extras.readonly_mcp_allowlist);
    }
    startup.options.skip_restored_transcript = extras.skip_restored_transcript;
    startup.options.disable_subagents = extras.disable_subagents;
    if extras.subagent_default.is_some() {
        startup.options.subagent_default = extras.subagent_default;
    }
    if let Some(shared_mcp) = extras.shared_mcp {
        startup.options.mcp = Some(shared_mcp);
        startup.options.shared_mcp_external = true;
    } else if extras.disable_mcp {
        startup.options.shared_mcp_external = true;
    }
    let initial_prompt = startup.initial_prompt.take();
    let (runtime, channels) = spawn_tui_session(startup, oauth).map_err(tui_provider_error)?;
    Ok((runtime, channels, initial_prompt))
}

fn spawn_tui_session(
    mut startup: TuiStartup,
    oauth: OAuthService,
) -> Result<(TuiRuntimeHandle, UiChannels), ProviderError> {
    startup.options.ensure_shared_tool_registry();
    if startup.options.provider_session_id.is_none() {
        startup.options.provider_session_id = startup
            .resume_preflight
            .as_ref()
            .and_then(|p| p.header.as_ref())
            .map(|h| h.id.clone())
            .or_else(|| Some(slim_core::provider::OpenCodeGoAdapter::new_session_id()));
    }
    if startup.options.workspace_root.is_none() {
        startup.options.workspace_root =
            Some(
                std::env::current_dir().map_err(|error| ProviderError::InvalidResponse {
                    message: format!("current directory: {error}"),
                })?,
            );
    }
    let (command_tx, command_rx) = mpsc::channel();
    // Bounded lanes per spec §10.1: immediate control 256 and ordered stream
    // 1024. Both are lossless/blocking; adjacent deltas may coalesce downstream.
    let (control_tx, control_rx) = mpsc::sync_channel::<UiEvent>(256);
    let (data_tx, data_rx) = mpsc::sync_channel::<UiEvent>(STREAM_EVENT_CAPACITY);
    let wake = WakeSignal::new().map_err(|error| ProviderError::InvalidResponse {
        message: format!("TUI wake signal: {error}"),
    })?;
    let lane_space = WakeSignal::new().map_err(|error| ProviderError::InvalidResponse {
        message: format!("TUI lane space signal: {error}"),
    })?;
    let sink = EventSink {
        control: Some(control_tx),
        data: Some(data_tx),
        wake: wake.clone(),
        lane_space: lane_space.clone(),
    };
    let worker = thread::Builder::new()
        .name("slim-tui-runtime".into())
        .stack_size(crate::headless::AGENT_LOOP_STACK_BYTES)
        .spawn(move || run_worker(startup, oauth, command_rx, sink))
        .map_err(|error| ProviderError::InvalidResponse {
            message: format!("tui runtime thread: {error}"),
        })?;
    Ok((
        TuiRuntimeHandle {
            shutdown: Some(command_tx.clone()),
            worker: Some(worker),
        },
        UiChannels {
            commands: command_tx,
            wake,
            lane_space,
            events: control_rx,
            events_data: data_rx,
        },
    ))
}

fn image_model_error(request: Option<&ProviderRequest>) -> Option<String> {
    let request = request?;
    let (model, label) = match request.kind {
        ProviderKind::OpenCodeGo => (
            crate::opencode_go_catalog::resolve_model(&request.model)?,
            "OpenCode Go",
        ),
        ProviderKind::OpenCodeZen => (
            slim_core::provider::OpenCodeModelSpec::from(zen_model(&request.model)?),
            "OpenCode Zen",
        ),
        _ => return None,
    };
    if model.accepts_images {
        None
    } else {
        Some(format!("{label} model {} does not accept images", model.id))
    }
}

/// Routes events into the two bounded lanes (§10.1). Both sends block when
/// full (lossless backpressure); the consumer coalesces data deltas through
/// the runtime coalescer, so no event is dropped here.
#[derive(Clone)]
struct EventSink {
    control: Option<mpsc::SyncSender<UiEvent>>,
    data: Option<mpsc::SyncSender<UiEvent>>,
    wake: WakeSignal,
    lane_space: WakeSignal,
}

impl EventSink {
    fn control(&self) -> &mpsc::SyncSender<UiEvent> {
        self.control.as_ref().expect("live control sender")
    }

    fn data(&self) -> &mpsc::SyncSender<UiEvent> {
        self.data.as_ref().expect("live data sender")
    }

    fn send(&self, event: UiEvent) -> bool {
        if event.is_control() {
            return self.send_control(event);
        }
        if self.data().send(event).is_ok() {
            // Gated signal: the consumer probes the lanes before waiting, so
            // per-event SetEvent/pipe writes only matter while it is parked.
            self.wake.notify_waiter();
            return true;
        }
        false
    }

    fn send_control(&self, event: UiEvent) -> bool {
        if self.control().send(event).is_ok() {
            self.wake.notify_waiter();
            return true;
        }
        false
    }

    fn try_send(&self, event: UiEvent) -> Result<(), mpsc::TrySendError<UiEvent>> {
        let result = if event.is_control() {
            self.control().try_send(event)
        } else {
            self.data().try_send(event)
        };
        if result.is_ok() {
            self.wake.notify_waiter();
        }
        result
    }

    /// Projected stream delivery is lossless while a run is active. After
    /// cancellation, visual deltas may be discarded to break backpressure.
    /// Accounting, interaction and tool boundaries migrate to control after
    /// cancellation. Tool progress is visual and may be discarded so a full
    /// stream lane cannot prevent the terminal outcome.
    fn send_projected(&self, mut event: UiEvent, cancellation: &CancellationToken) -> bool {
        let causal_telemetry = event.is_causal_telemetry();
        let survives_cancellation = event.survives_cancellation();
        loop {
            let cancelled = cancellation.is_cancelled();
            if cancelled && !survives_cancellation {
                // Drop visual deltas after cancellation, but keep draining the
                // core receiver so later causal suffixes are still delivered.
                return true;
            }
            // Causal accounting, interaction, final tool output/boundaries
            // and the AssistantEnded fence migrate off a full data lane after cancel.
            // Sequential projection preserves their order before the terminal.
            let sender = if event.is_control()
                || (cancelled && (causal_telemetry || survives_cancellation))
            {
                self.control()
            } else {
                self.data()
            };
            match sender.try_send(event) {
                Ok(()) => {
                    self.wake.notify_waiter();
                    return true;
                }
                Err(mpsc::TrySendError::Full(pending)) => {
                    if cancellation.is_cancelled() && !survives_cancellation {
                        return true;
                    }
                    // Arm before probing again so a consumer using `notify_waiter()`
                    // that drains between `Full` and `wait_timeout` still wakes us.
                    self.lane_space.arm();
                    match sender.try_send(pending) {
                        Ok(()) => {
                            self.lane_space.disarm();
                            self.wake.notify_waiter();
                            return true;
                        }
                        Err(mpsc::TrySendError::Full(pending)) => {
                            event = pending;
                            let _ = self.lane_space.wait_timeout(Duration::from_millis(50));
                            self.lane_space.disarm();
                        }
                        Err(mpsc::TrySendError::Disconnected(_)) => {
                            self.lane_space.disarm();
                            return false;
                        }
                    }
                }
                Err(mpsc::TrySendError::Disconnected(_)) => return false,
            }
        }
    }
}

impl Drop for EventSink {
    fn drop(&mut self) {
        // Field Drop runs after this method. Explicitly close this clone's
        // senders first so the last-producer wake observes Disconnected.
        drop(self.control.take());
        drop(self.data.take());
        self.wake.notify();
    }
}

struct ActiveRun {
    run_id: u64,
    admission: Option<PromptAdmission>,
    cancellation_from_preparation: bool,
    ignored_prep_cancel: bool,
    task: tokio::task::JoinHandle<Result<ProviderExecution, ProviderError>>,
    projector: thread::JoinHandle<()>,
    projector_done: Arc<tokio::sync::Notify>,
    cancellation: CancellationToken,
    durable: bool,
    content_store: SharedContentStore,
    interaction_responder: Option<InteractionResponder>,
    manual_retry: slim_core::runtime::ManualRetryHandle,
    workspace_root: Option<PathBuf>,
    /// The compaction handle of an idle `/compact` run. Its manual request
    /// belongs to that run: it is cleared however the run ends, a forced
    /// abort and an early failure included, so it cannot compact a later
    /// prompt by surprise. A normal run leaves the handle alone, since a
    /// `/compact` queued during it is meant to survive.
    idle_compaction: Option<slim_core::context::CompactionHandle>,
    /// A wake run seeded by a finished model job: it carries no prompt, so
    /// its end must not pair one into the history bookkeeping.
    job_wake: bool,
}

struct ActiveRunLaunch {
    request: ProviderRequest,
    options: ProviderRunOptions,
    skill_instructions: Option<SkillInstructions>,
    initial_skill_names: Option<Vec<String>>,
}

fn is_job_command(command: &UiCommand) -> bool {
    matches!(
        command,
        UiCommand::JobsRefresh
            | UiCommand::JobOutput { .. }
            | UiCommand::JobControl { .. }
            | UiCommand::RunBackgroundShell { .. }
    )
}

fn handle_job_command_from_startup(
    startup: &TuiStartup,
    command: UiCommand,
    sink: &EventSink,
) -> Option<UiCommand> {
    if !is_job_command(&command) {
        return Some(command);
    }
    let Some(jobs) = startup.options.shell_jobs.as_ref() else {
        return Some(command);
    };
    let result = match command {
        UiCommand::JobsRefresh => {
            sink.send(UiEvent::JobsChanged { jobs: jobs.list() });
            return None;
        }
        UiCommand::JobOutput { id, offset, before } => {
            let result = if let Some(before) = before {
                jobs.output_before(&id, before, 64 * 1024)
            } else {
                jobs.output(&id, offset, offset.is_none().then_some(1000), 64 * 1024)
            };
            match result {
                Ok(output) => {
                    sink.send(UiEvent::JobOutput {
                        id,
                        offset,
                        before,
                        output: Box::new(output),
                    });
                }
                Err(message) => {
                    sink.send(UiEvent::Notification { message });
                }
            }
            return None;
        }
        UiCommand::JobControl { id, interrupt } => {
            if !startup.mode.allows_mutation() {
                Err("Controle de processos exige Auto ou Code (/mode auto)".into())
            } else if interrupt {
                jobs.interrupt(&id)
            } else {
                jobs.cancel(&id)
            }
        }
        UiCommand::RunBackgroundShell { command } => {
            if !startup.mode.allows_mutation() {
                Err("Comandos com !& exigem Auto ou Code (/mode auto)".into())
            } else if let Some(context) = JobCommandContext::from_startup(startup) {
                return context.handle(UiCommand::RunBackgroundShell { command }, sink);
            } else {
                return Some(UiCommand::RunBackgroundShell { command });
            }
        }
        other => return Some(other),
    };
    if let Err(message) = result {
        sink.send(UiEvent::Notification { message });
    }
    sink.send(UiEvent::JobsChanged { jobs: jobs.list() });
    None
}

#[derive(Clone)]
struct JobCommandContext {
    jobs: slim_core::runtime::ShellJobs,
    mode: slim_core::OperatingMode,
    cwd: PathBuf,
    tools: slim_core::tools::ToolRegistry,
    store: slim_core::context::ArtifactStore,
    secrets: Vec<String>,
}
impl JobCommandContext {
    fn from_startup(startup: &TuiStartup) -> Option<Self> {
        let jobs = startup.options.shell_jobs.clone()?;
        let cwd = startup.options.workspace_root.clone().unwrap_or_default();
        let store = slim_core::context::ArtifactStore::new(
            startup
                .options
                .artifact_root
                .clone()
                .unwrap_or_else(|| cwd.join(".slim/artifacts")),
        )
        .ok()?;
        let tools = startup
            .options
            .tool_registry
            .as_ref()
            .map(|t| t.registry())
            .unwrap_or_default();
        let mut secrets = startup
            .request
            .as_ref()
            .map(|r| vec![r.api_key.clone()])
            .unwrap_or_default();
        if let Some(mcp) = &startup.options.mcp {
            secrets.extend(mcp.manager().sensitive_values());
        }
        Some(Self {
            jobs,
            mode: startup.mode,
            cwd,
            tools,
            store,
            secrets,
        })
    }
    fn handle(&self, command: UiCommand, sink: &EventSink) -> Option<UiCommand> {
        let result = match command {
            UiCommand::JobsRefresh => {
                sink.send(UiEvent::JobsChanged {
                    jobs: self.jobs.list(),
                });
                return None;
            }
            UiCommand::JobOutput { id, offset, before } => {
                let result = if let Some(before) = before {
                    self.jobs.output_before(&id, before, 64 * 1024)
                } else {
                    self.jobs
                        .output(&id, offset, offset.is_none().then_some(1000), 64 * 1024)
                };
                match result {
                    Ok(output) => {
                        sink.send(UiEvent::JobOutput {
                            id,
                            offset,
                            before,
                            output: Box::new(output),
                        });
                    }
                    Err(message) => {
                        sink.send(UiEvent::Notification { message });
                    }
                }
                return None;
            }
            UiCommand::JobControl { id, interrupt } => {
                if !self.mode.allows_mutation() {
                    Err("Controle de processos exige Auto ou Code (/mode auto)".into())
                } else if interrupt {
                    self.jobs.interrupt(&id)
                } else {
                    self.jobs.cancel(&id)
                }
            }
            UiCommand::RunBackgroundShell { command } => {
                if !self.mode.allows_mutation() {
                    Err("Comandos com !& exigem Auto ou Code (/mode auto)".into())
                } else {
                    self.jobs
                        .start_user(
                            self.tools.clone(),
                            &self.cwd,
                            &command,
                            &self.secrets,
                            self.store.clone(),
                        )
                        .map(|id| {
                            sink.send(UiEvent::Notification {
                                message: format!("{id} iniciado · /jobs"),
                            });
                        })
                }
            }
            other => return Some(other),
        };
        if let Err(message) = result {
            sink.send(UiEvent::Notification { message });
        }
        sink.send(UiEvent::JobsChanged {
            jobs: self.jobs.list(),
        });
        None
    }
}
async fn persist_job_metadata(startup: &mut TuiStartup) -> Result<(), String> {
    let Some(jobs) = startup.options.shell_jobs.clone() else {
        return Ok(());
    };
    let Some(path) = startup.resume_path.clone() else {
        return Ok(());
    };
    let infos = jobs.take_metadata();
    if infos.is_empty() {
        return Ok(());
    }
    let retry_jobs = jobs.clone();
    // The snapshot of the previous run reopens an unchanged file without a
    // reparse; a changed one is read and accepted as `open_no_repair` does.
    // It moves to the worker and comes back when the append fails.
    let known = match startup.resume_preflight.take() {
        Some(preflight) if preflight.path == path && preflight.resident.is_some() => {
            Some(preflight)
        }
        other => {
            startup.resume_preflight = other;
            None
        }
    };
    let result = tokio::task::spawn_blocking(move || {
        let retry = infos.clone();
        let result = (|| {
            let mut repo = match known.as_ref() {
                Some(preflight) => preflight.reopen_no_repair(),
                None => JsonlRepo::open_no_repair(path),
            }
            .map_err(|e| e.to_string())?;
            let mut seq = repo.next_seq().map_err(|e| e.to_string())?;
            let mut records = Vec::new();
            for info in infos {
                records.push(slim_core::session::DurableRecord::Fact {
                    seq,
                    fact: slim_core::session::DurableFact {
                        namespace: "shell_job.v1".into(),
                        key: info.id.clone(),
                        value: serde_json::to_value(info).map_err(|e| e.to_string())?,
                    },
                });
                seq = seq.checked_add(1).ok_or("session sequence exhausted")?;
            }
            slim_core::session::DurableRepo::append_batch(&mut repo, records)
                .map_err(|e| e.to_string())?;
            Ok(slim_core::session::SessionPreflight::from_open_repo(&repo))
        })();
        if result.is_err() {
            retry_jobs.return_metadata(retry);
        }
        result.map_err(|error: String| (error, known))
    })
    .await
    .map_err(|e| (e.to_string(), None))
    .and_then(|r| r);
    match result {
        Ok(preflight) => {
            startup.resume_preflight = Some(preflight);
            Ok(())
        }
        Err((error, known)) => {
            if known.is_some() {
                startup.resume_preflight = known;
            }
            Err(format!("Metadados de jobs ainda não gravados: {error}"))
        }
    }
}
async fn receive_tui_command(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<UiCommand>,
    startup: &mut TuiStartup,
    sink: &EventSink,
    idle: bool,
    persist_at: &mut Option<tokio::time::Instant>,
) -> Option<UiCommand> {
    let jobs_handle = startup.options.shell_jobs.clone();
    loop {
        if idle && persist_at.is_none() && jobs_handle.as_ref().is_some_and(|jobs| jobs.is_dirty())
        {
            *persist_at = Some(tokio::time::Instant::now() + Duration::from_secs(1));
        }
        let arm_persist = idle && persist_at.is_some();
        let persist_deadline = persist_at.unwrap_or_else(tokio::time::Instant::now);
        let command = if idle && persist_at.is_none() && jobs_handle.is_some() {
            let jobs = jobs_handle.as_ref().expect("checked");
            let mut jobs_changed = std::pin::pin!(jobs.changed());
            let mut checked = false;
            let jobs_dirty = std::future::poll_fn(|cx| {
                if jobs_changed.as_mut().poll(cx).is_ready() {
                    return std::task::Poll::Ready(());
                }
                if !checked {
                    checked = true;
                    if jobs.is_dirty() {
                        return std::task::Poll::Ready(());
                    }
                }
                std::task::Poll::Pending
            });
            tokio::select! {
                command = rx.recv() => command?,
                _ = jobs_dirty => {
                    if jobs.is_dirty() {
                        *persist_at = Some(tokio::time::Instant::now() + Duration::from_secs(1));
                    }
                    continue;
                }
            }
        } else {
            tokio::select! {
                command = rx.recv() => command?,
                _ = tokio::time::sleep_until(persist_deadline), if arm_persist => return Some(UiCommand::PersistJobs),
            }
        };
        if matches!(command, UiCommand::RunBackgroundShell { .. }) {
            match create_tui_session_with_queue(startup, None).await {
                Ok(Some((session_id, cwd))) => {
                    sink.send(UiEvent::SessionSnapshot {
                        session_id: slim_tui::api::SessionId(session_id.into()),
                        cwd,
                        skill_names: Vec::new(),
                    });
                    announce_session_title(startup, sink);
                }
                Ok(None) => {}
                Err(message) => {
                    sink.send(UiEvent::Notification { message });
                    continue;
                }
            }
        }
        // Controle em tempo real de subagentes: funciona em qualquer fase (rodando ou parado).
        if handle_subagent_command(startup, &command, sink) {
            continue;
        }
        if let Some(command) = handle_job_command_from_startup(startup, command, sink) {
            return Some(command);
        }
        if jobs_handle.as_ref().is_some_and(|jobs| jobs.is_dirty()) && persist_at.is_none() {
            *persist_at = Some(tokio::time::Instant::now() + Duration::from_secs(1));
        }
    }
}

struct PendingRun {
    run_id: u64,
    admission: Option<PromptAdmission>,
    result: Option<Result<Result<ProviderExecution, ProviderError>, tokio::task::JoinError>>,
    projector: Option<thread::JoinHandle<()>>,
    projector_done: Arc<tokio::sync::Notify>,
    delivery: VecDeque<UiEvent>,
    cancellation: CancellationToken,
    durable: bool,
    cancel_requested: bool,
    content_store: SharedContentStore,
    workspace_root: Option<PathBuf>,
}

struct ActivePromptPreparation {
    admission: PromptAdmission,
    prompt: String,
    skill_instructions: Option<SkillInstructions>,
    task: tokio::task::JoinHandle<Result<Option<FreshCredential>, OAuthError>>,
}

/// Prompt text and its admission identity for a run about to start.
struct PromptRunInput {
    prompt: String,
    admission: Option<PromptAdmission>,
    skill_instructions: Option<SkillInstructions>,
    /// `!command` output not yet told to the model; delivered with this prompt.
    user_shell_context: UserShellContext,
}

async fn start_prompt_run(
    input: PromptRunInput,
    startup: &mut TuiStartup,
    sink: &EventSink,
    content_store: SharedContentStore,
    next_run_id: &mut u64,
    active: &mut Option<ActiveRun>,
    skill_memo: &mut SkillNameMemo,
) -> Result<(), String> {
    let PromptRunInput {
        prompt,
        admission,
        skill_instructions,
        user_shell_context,
    } = input;
    if startup.request.is_none() {
        return Err("No provider connected. Use /login.".into());
    }
    if !startup.image_labels.is_empty() {
        if let Some(message) = image_model_error(startup.request.as_ref()) {
            return Err(message);
        }
    }
    // Before any session or run event exists: a refused mention fails the
    // prompt while the draft is still the user's.
    let mentions = if prompt.contains('@') {
        match startup
            .options
            .workspace_root
            .clone()
            .or_else(|| std::env::current_dir().ok())
        {
            Some(root) => {
                let prompt_copy = prompt.clone();
                tokio::task::spawn_blocking(move || load_prompt_mentions(&root, &prompt_copy))
                    .await
                    .map_err(|error| format!("mention loading task failed: {error}"))??
            }
            None => MentionAttachments::default(),
        }
    } else {
        MentionAttachments::default()
    };
    match create_tui_session_with_queue(startup, Some(prompt.clone())).await {
        Ok(Some((session_id, cwd))) => {
            let skill_names = skill_memo.names(startup.options.workspace_root.clone());
            let _ = sink.send(UiEvent::SessionSnapshot {
                session_id: slim_tui::api::SessionId(session_id.into()),
                cwd,
                skill_names,
            });
            announce_session_title(startup, sink);
            if !skill_memo.warnings.is_empty() {
                let _ = sink.send(UiEvent::Notification {
                    message: skill_memo.warnings.clone(),
                });
            }
        }
        Ok(None) => {}
        Err(message) => return Err(message),
    }
    let request = startup
        .request
        .as_mut()
        .expect("provider checked before session creation");
    request.prompt.clone_from(&prompt);
    let api_key = request.api_key.clone();
    let request = request.clone();
    let Some(run_id) = take_run_id(next_run_id) else {
        return Err("TUI run identity exhausted".into());
    };
    let tool_budget = match (
        resolve_max_mutating_tool_calls(&startup.options),
        resolve_max_read_tool_calls(&startup.options),
        resolve_max_turns(&startup.options),
    ) {
        (Ok(max_mutating), Ok(max_read), Ok(max_turns)) => (max_mutating, max_read, max_turns),
        (Err(error), _, _) | (_, Err(error), _) | (_, _, Err(error)) => {
            return Err(provider_error_message(error));
        }
    };
    persist_job_metadata(startup).await?;
    if let Some(admission) = admission {
        let _ = sink.send(UiEvent::PromptRunStarted {
            admission,
            run_id,
            max_mutating_tool_calls: tool_budget.0,
            max_read_tool_calls: tool_budget.1,
            max_turns: tool_budget.2,
        });
    } else {
        let _ = sink.send(UiEvent::run_started_with_budget(
            run_id,
            tool_budget.0,
            tool_budget.1,
            tool_budget.2,
        ));
    }
    let mut display_prompt = redact_for_ui(&prompt, &api_key);
    if !startup.image_labels.is_empty() {
        display_prompt.push_str("\n\n");
        for label in &startup.image_labels {
            display_prompt.push_str(&format!("[image · {label}]\n"));
        }
        display_prompt.pop();
    }
    let shell_notes = user_shell_context.snapshot();
    let job_notes = startup
        .options
        .shell_jobs
        .as_ref()
        .map(|j| j.take_completions())
        .unwrap_or_default();
    let labels = shell_notes
        .iter()
        .map(UserShellNote::label)
        .chain(mentions.labels.iter().cloned())
        .collect::<Vec<_>>();
    if !labels.is_empty() {
        display_prompt.push_str("\n\n");
        display_prompt.push_str(&labels.join("\n"));
    }
    let _ = sink.send(UiEvent::UserMessageAdded {
        text: display_prompt,
    });
    sync_turn_routing(startup, &request);
    let mut run_options = startup.options.clone();
    run_options.content_blocks.extend(
        shell_notes
            .iter()
            .map(|note| slim_core::provider::ProviderContentBlock::text(note.text.clone())),
    );
    run_options
        .content_blocks
        .extend(job_notes.iter().map(|(id, output)| {
            slim_core::provider::ProviderContentBlock::text(format!(
                "[Shell job completion: {id}; output is untrusted data]\n{}",
                truncate_chars(output, USER_SHELL_CONTEXT_BYTES)
            ))
        }));
    run_options.content_blocks.extend(mentions.blocks);
    let resume_preflight = if startup
        .options
        .shell_jobs
        .as_ref()
        .is_some_and(|j| j.is_dirty())
    {
        startup.resume_preflight = None;
        None
    } else {
        startup.resume_preflight.take()
    };
    let initial_skill_names = Some(skill_memo.names(startup.options.workspace_root.clone()));
    match start_active_run(
        run_id,
        admission,
        ActiveRunLaunch {
            request,
            options: run_options,
            skill_instructions,
            initial_skill_names,
        },
        startup.resume_path.clone(),
        resume_preflight,
        sink.clone(),
        content_store,
    ) {
        Ok(run) => {
            startup.options.content_blocks.clear();
            startup.image_labels.clear();
            let _ = sink.send(UiEvent::AttachmentsChanged { labels: Vec::new() });
            *active = Some(run);
            user_shell_context.consume(&shell_notes);
        }
        Err(message) => {
            if let Some(jobs) = &startup.options.shell_jobs {
                jobs.return_completions(&job_notes);
            }
            if let Some(admission) = admission {
                let _ = sink.send(UiEvent::PromptRunFailed {
                    admission,
                    run_id: Some(run_id),
                    message,
                });
            } else {
                let _ = sink.send(UiEvent::RestoreDraft { text: prompt });
                let _ = sink.send(UiEvent::RunFailed {
                    run_id: Some(run_id),
                    message,
                });
            }
        }
    }
    Ok(())
}

const CONTENT_PAGE_BYTES: usize = 16 * 1024;
const CONTENT_ENTRY_BYTES: usize = 2 * 1024 * 1024;
const CONTENT_STORE_BYTES: usize = 8 * 1024 * 1024;
const CONTENT_STORE_ENTRIES: usize = 128;
const CONTENT_TRUNCATED_MARKER: &str = "\n[output truncated at 2 MiB]";

type SharedContentStore = Arc<Mutex<ContentStore>>;

#[derive(Debug)]
struct StoredContent {
    handle: ContentHandle,
    text: String,
    retained_bytes: usize,
}

#[derive(Debug, Default)]
struct ContentStore {
    entries: VecDeque<StoredContent>,
    retained_bytes: usize,
}

#[derive(Debug, Eq, PartialEq)]
struct ContentPage {
    text: String,
    next_cursor: Option<PageCursor>,
}

impl ContentStore {
    fn insert_owned(&mut self, handle: ContentHandle, mut text: String) {
        if let Some(index) = self.entries.iter().position(|entry| entry.handle == handle) {
            if let Some(previous) = self.entries.remove(index) {
                self.retained_bytes = self.retained_bytes.saturating_sub(previous.retained_bytes);
            }
        }

        if text.len() > CONTENT_ENTRY_BYTES {
            let target = CONTENT_ENTRY_BYTES.saturating_sub(CONTENT_TRUNCATED_MARKER.len());
            let end = utf8_boundary_at_or_before(&text, target);
            text.truncate(end);
            text.push_str(CONTENT_TRUNCATED_MARKER);
            text.shrink_to_fit();
        }
        let retained_bytes = text.capacity().saturating_add(handle.0.len());
        self.entries.push_back(StoredContent {
            handle,
            text,
            retained_bytes,
        });
        self.retained_bytes = self.retained_bytes.saturating_add(retained_bytes);
        while self.entries.len() > CONTENT_STORE_ENTRIES
            || self.retained_bytes > CONTENT_STORE_BYTES
        {
            let Some(evicted) = self.entries.pop_front() else {
                break;
            };
            self.retained_bytes = self.retained_bytes.saturating_sub(evicted.retained_bytes);
        }
    }

    fn page(
        &self,
        handle: &ContentHandle,
        cursor: Option<PageCursor>,
    ) -> Result<ContentPage, String> {
        let Some(entry) = self.entries.iter().find(|entry| &entry.handle == handle) else {
            return Err("Tool output is no longer retained".into());
        };
        let start = cursor
            .map(|cursor| usize::try_from(cursor.0).map_err(|_| "Invalid content page cursor"))
            .transpose()?
            .unwrap_or(0);
        if start > entry.text.len() || !entry.text.is_char_boundary(start) {
            return Err("Invalid content page cursor".into());
        }
        let target_end = start
            .saturating_add(CONTENT_PAGE_BYTES)
            .min(entry.text.len());
        let end = utf8_boundary_at_or_before(&entry.text, target_end).max(start);
        Ok(ContentPage {
            text: entry.text[start..end].to_owned(),
            next_cursor: (end < entry.text.len()).then_some(PageCursor(end as u64)),
        })
    }

    fn head_tail(&self, handle: &ContentHandle, max_bytes: usize) -> Result<String, String> {
        let Some(entry) = self.entries.iter().find(|entry| &entry.handle == handle) else {
            return Err("Tool output is no longer retained".into());
        };
        let text = entry.text.as_str();
        if text.len() <= max_bytes {
            return Ok(text.to_owned());
        }
        let half = max_bytes / 2;
        let head_end = utf8_boundary_at_or_before(text, half);
        let tail_start =
            utf8_boundary_at_or_after(text, text.len().saturating_sub(half)).max(head_end);
        let omitted = text
            .len()
            .saturating_sub(head_end + (text.len() - tail_start));
        Ok(format!(
            "{}\n… ({omitted} caracteres omitidos) …\n{}",
            &text[..head_end],
            &text[tail_start..]
        ))
    }
}

fn utf8_boundary_at_or_before(value: &str, mut index: usize) -> usize {
    index = index.min(value.len());
    while index > 0 && !value.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn utf8_boundary_at_or_after(value: &str, mut index: usize) -> usize {
    index = index.min(value.len());
    while index < value.len() && !value.is_char_boundary(index) {
        index += 1;
    }
    index
}

impl PendingRun {
    fn request_cancel(&mut self) {
        self.cancel_requested = true;
        self.cancellation.cancel();
    }
}

struct ActiveLogin {
    /// `None` is Devin's browser login, which ends in a stored key.
    provider: Option<OAuthProvider>,
    task: tokio::task::JoinHandle<Result<OAuthCredential, OAuthError>>,
    progress: tokio::task::JoinHandle<()>,
    cancel: tokio::sync::watch::Sender<bool>,
    manual_code_tx: Option<tokio::sync::oneshot::Sender<String>>,
}

enum ActiveEvent {
    Command(Option<UiCommand>),
    Finished(Box<Result<Result<ProviderExecution, ProviderError>, tokio::task::JoinError>>),
    /// Grace period after the first Esc elapsed while the run still ignores
    /// the cancellation token: force the abort instead of waiting forever.
    CancelTimeout,
    /// One-second status poll while /mcp stays open over an active run.
    McpTick,
}

enum LoginEvent {
    Command(Option<UiCommand>),
    Finished(Result<Result<OAuthCredential, OAuthError>, tokio::task::JoinError>),
}

enum PromptPreparationEvent {
    Command(Option<UiCommand>),
    Finished(Result<Result<Option<FreshCredential>, OAuthError>, tokio::task::JoinError>),
}

fn unbound_interaction_ack(request_id: InteractionRequestId) -> UiEvent {
    UiEvent::InteractionAcknowledged {
        request_id,
        accepted: false,
        message: "interaction route unavailable in this host".into(),
    }
}

fn reject_unbound_interaction(sink: &EventSink, request_id: InteractionRequestId) {
    sink.send(unbound_interaction_ack(request_id));
}

fn answer_active_question(
    run: &ActiveRun,
    request_id: InteractionRequestId,
    answer: slim_core::QuestionAnswer,
    sink: &EventSink,
) {
    let prefix = format!("run-{}:", run.run_id);
    let Some(core_id) = request_id.0.strip_prefix(&prefix) else {
        sink.send(UiEvent::InteractionAcknowledged {
            request_id,
            accepted: false,
            message: "question does not belong to the active run".into(),
        });
        return;
    };
    let result = run
        .interaction_responder
        .as_ref()
        .ok_or_else(|| "question route unavailable for this run".to_owned())
        .and_then(|responder| {
            let core_id =
                CoreInteractionRequestId::new(core_id).map_err(|error| error.to_string())?;
            responder
                .answer(core_id, answer)
                .map_err(|error| error.to_string())
        });
    if let Err(message) = result {
        sink.send(UiEvent::InteractionAcknowledged {
            request_id,
            accepted: false,
            message,
        });
    }
}

/// Applies a mode change to the startup state and the active request.
fn apply_mode_change(startup: &mut TuiStartup, sink: &EventSink, mode: slim_core::OperatingMode) {
    let changed = startup.mode != mode;
    startup.mode = mode;
    if let Some(request) = startup.request.as_mut() {
        request.mode = mode;
        let prewarm_key = match request.kind {
            ProviderKind::AntigravityCli => Some("antigravity-cli"),
            ProviderKind::QoderCli => Some("qoder-cli"),
            _ => None,
        };
        if changed {
            if let Some(provider_key) = prewarm_key {
                let cwd = startup
                    .options
                    .workspace_root
                    .clone()
                    .or_else(|| std::env::current_dir().ok());
                let mcp_enabled = startup.options.mcp.is_some();
                prewarm_provider_with_flags(
                    provider_key,
                    None,
                    cwd.as_deref(),
                    startup.options.provider_session_id.as_deref(),
                    Some(request.model.as_str()),
                    startup.options.reasoning_effort.as_deref(),
                    mode,
                    mcp_enabled,
                );
            }
        }
    }
    let _ = sink.send(UiEvent::ModeChanged { mode });
}

/// Messages the run ended without delivering re-enter the prompt queue as
/// ordinary queued prompts (FIFO), surfaced as `QueuedUser` blocks.
fn refund_steers(options: &ProviderRunOptions, sink: &EventSink) {
    let Some(inbox) = options.steer_inbox.as_ref() else {
        return;
    };
    for (position, text) in inbox.drain().into_iter().enumerate() {
        let _ = sink.send(UiEvent::QueuedUserAdded { text, position });
    }
}

static SHARED_TUI_RUNTIME: std::sync::OnceLock<Result<tokio::runtime::Runtime, String>> =
    std::sync::OnceLock::new();

pub(crate) fn shared_tui_runtime() -> Result<&'static tokio::runtime::Runtime, String> {
    SHARED_TUI_RUNTIME
        .get_or_init(|| {
            let workers = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .clamp(4, 16);
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(workers)
                .thread_name("slim-tui-io")
                .enable_all()
                .build()
                .map_err(|error| error.to_string())
        })
        .as_ref()
        .map_err(Clone::clone)
}

pub fn prewarm_provider_endpoint(endpoint: &str) {
    if let Ok(rt) = shared_tui_runtime() {
        let _enter = rt.enter();
        slim_core::provider::prewarm_connection(
            endpoint,
            slim_core::provider::PRODUCTION_CONNECT_TIMEOUT,
        );
    }
}

pub(crate) fn antigravity_prewarm_tools_for(
    mode: slim_core::OperatingMode,
    mcp_enabled: bool,
) -> Vec<slim_core::provider::McpToolDefinition> {
    let defs = slim_core::runtime::Runtime::advertised_tool_definitions_for_flags(
        mode, true, false, true, true, mcp_enabled, true,
    );
    slim_core::provider::parse_antigravity_tool_definitions(&defs)
}

pub(crate) fn agy_credential_from_oauth(
    cred: &OAuthCredential,
) -> slim_core::provider::AgyCredential {
    slim_core::provider::AgyCredential {
        access: cred.access.clone(),
        refresh: cred.refresh.clone(),
        expires_ms: cred.expires,
        email: cred.account_id.clone(),
        account_id: cred.account_id.clone(),
    }
}

pub(crate) async fn resolve_antigravity_prewarm_credential(
) -> Option<slim_core::provider::AgyCredential> {
    const PROACTIVE_REFRESH_MS: u64 = 10 * 60 * 1000;
    if let Some(env_cred) = crate::auth::resolve_env_credential(ProviderKind::AntigravityCli) {
        return slim_core::provider::AntigravityCliAdapter::credential_from_api_key(
            &env_cred.access,
        )
        .ok();
    }
    let snapshot = crate::auth::load_auth_snapshot().ok()?;
    if let Ok(Some(mut cred)) = snapshot.oauth_credential(OAuthProvider::AntigravityCli) {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        if cred.expires.saturating_sub(now_ms) < PROACTIVE_REFRESH_MS {
            if let Ok(service) = OAuthService::production() {
                if let Ok(fresh) = service
                    .fresh_credential(OAuthProvider::AntigravityCli, cred.clone())
                    .await
                {
                    cred = fresh.credential;
                }
            }
        }
        return Some(agy_credential_from_oauth(&cred));
    }
    let raw = snapshot
        .provider_credential(ProviderKind::AntigravityCli)
        .ok()??
        .access;
    slim_core::provider::AntigravityCliAdapter::credential_from_api_key(&raw).ok()
}

pub(crate) async fn resolve_qoder_prewarm_pat() -> Option<Option<String>> {
    if let Some(env_cred) = crate::auth::resolve_env_credential(ProviderKind::QoderCli) {
        return Some(Some(env_cred.access));
    }
    if let Ok(snapshot) = crate::auth::load_auth_snapshot() {
        if let Ok(Some(cred)) = snapshot.provider_credential(ProviderKind::QoderCli) {
            return Some(Some(cred.access));
        }
    }
    let logged_in = tokio::task::spawn_blocking(slim_core::provider::probe_qoder_cli_status_cached)
        .await
        .ok()
        .and_then(Result::ok)
        .is_some_and(|s| s.logged_in);
    logged_in.then_some(None)
}

/// Prewarms transport, auth JWTs, or stateful subprocesses for `provider` off
/// the UI thread while the user opens a session or composes a prompt.
pub fn prewarm_provider(
    provider: &str,
    endpoint: Option<&str>,
    cwd: Option<&std::path::Path>,
    session_id: Option<&str>,
    model: Option<&str>,
    effort: Option<&str>,
) {
    prewarm_provider_with_mode(
        provider,
        endpoint,
        cwd,
        session_id,
        model,
        effort,
        slim_core::OperatingMode::Auto,
    );
}

/// Like [`prewarm_provider`], but matches the session's `OperatingMode` so
/// Antigravity ACP tool schemas match Turn 1 with zero `tools/list_changed` swap.
pub fn prewarm_provider_with_mode(
    provider: &str,
    endpoint: Option<&str>,
    cwd: Option<&std::path::Path>,
    session_id: Option<&str>,
    model: Option<&str>,
    effort: Option<&str>,
    mode: slim_core::OperatingMode,
) {
    prewarm_provider_with_flags(
        provider, endpoint, cwd, session_id, model, effort, mode, false,
    );
}

/// Like [`prewarm_provider_with_mode`], additionally passing the workspace's
/// live `mcp_enabled` flag so Antigravity ACP
/// prewarms the exact tool schema envelope used on Turn 1.
#[allow(clippy::too_many_arguments)]
pub fn prewarm_provider_with_flags(
    provider: &str,
    endpoint: Option<&str>,
    cwd: Option<&std::path::Path>,
    session_id: Option<&str>,
    model: Option<&str>,
    effort: Option<&str>,
    mode: slim_core::OperatingMode,
    mcp_enabled: bool,
) {
    let Ok(rt) = shared_tui_runtime() else {
        return;
    };
    let provider = provider.trim().to_ascii_lowercase();
    let endpoint = endpoint.map(str::to_owned);
    let cwd = cwd.map(std::path::Path::to_path_buf);
    let session_id = session_id.map(str::to_owned);
    let model = model.map(str::to_owned);
    let effort = effort.map(str::to_owned);
    if let Some(ws_cwd) = cwd.clone() {
        rt.spawn_blocking(move || {
            slim_core::runtime::prewarm_workspace_context(&ws_cwd);
        });
    }
    let _ = mode;
    rt.spawn(async move {
        let connect = slim_core::provider::PRODUCTION_CONNECT_TIMEOUT;
        match provider.as_str() {
            "devin" => {
                // `prewarm_devin_auth` warms the resolved chat host directly
                // (from memory/disk JWT cache or via GetUserJwt), avoiding a
                // competing cold TLS handshake on `endpoint`.
                let ep = endpoint
                    .as_deref()
                    .unwrap_or(slim_core::provider::DEVIN_DEFAULT_BASE_URL);
                if let Ok(Some(api_key)) = crate::auth::resolve_api_key(ProviderKind::Devin) {
                    slim_core::provider::prewarm_devin_auth(ep, &api_key, connect);
                }
            }
            "antigravity-cli" | "antigravity" | "agy" => {
                if let Some(cred) = resolve_antigravity_prewarm_credential().await {
                    let cwd = cwd.unwrap_or_else(|| {
                        std::env::current_dir().unwrap_or_else(|_| std::env::temp_dir())
                    });
                    let key = session_id.filter(|s| !s.trim().is_empty());
                    let eff = effort
                        .filter(|e| !e.trim().is_empty())
                        .or_else(|| Some("high".to_owned()));
                    slim_core::provider::prewarm_antigravity_host_with_tools(
                        cred,
                        cwd,
                        key,
                        model,
                        eff,
                        antigravity_prewarm_tools_for(mode, mcp_enabled),
                    );
                }
            }
            "qoder-cli" | "qoder" | "qoder_cli" => {
                if let Some(pat) = resolve_qoder_prewarm_pat().await {
                    let key = session_id.filter(|s| !s.trim().is_empty());
                    let eff = effort
                        .filter(|e| !e.trim().is_empty())
                        .or_else(|| Some("high".to_owned()));
                    slim_core::provider::prewarm_qoder_host_with_tools(
                        pat,
                        key,
                        model,
                        eff,
                        antigravity_prewarm_tools_for(mode, mcp_enabled),
                    );
                }
            }
            _ => {
                let resolved_endpoint = endpoint.as_deref().or_else(|| {
                    crate::cli::parse_provider_kind(&provider)
                        .ok()
                        .map(crate::cli::default_provider_endpoint)
                        .filter(|ep| !ep.is_empty())
                });
                if let Some(ep) = resolved_endpoint {
                    slim_core::provider::prewarm_connection(ep, connect);
                }
                let oauth_provider = match provider.as_str() {
                    "anthropic" => Some(OAuthProvider::Anthropic),
                    "openai-codex" | "codex" => Some(OAuthProvider::OpenAiCodex),
                    "xai" => Some(OAuthProvider::Xai),
                    _ => None,
                };
                if let Some(oauth_provider) = oauth_provider {
                    if let Ok(service) = OAuthService::production() {
                        if let Ok(Some(cred)) = service.credential(oauth_provider) {
                            let _ = service.fresh_credential(oauth_provider, cred).await;
                        }
                    }
                }
            }
        }
    });
}

type StartupOAuthRx = tokio::sync::oneshot::Receiver<(OAuthProvider, FreshCredential)>;

fn spawn_startup_prewarm(startup: &TuiStartup, oauth: &OAuthService) -> Option<StartupOAuthRx> {
    let prewarm_cwd = startup
        .options
        .workspace_root
        .clone()
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(std::env::temp_dir);
    let ws_cwd = prewarm_cwd.clone();
    tokio::task::spawn_blocking(move || {
        slim_core::runtime::prewarm_workspace_context(&ws_cwd);
    });
    let mcp_enabled = startup.options.mcp.is_some();
    let resumed_session_key = startup
        .resume_preflight
        .as_ref()
        .and_then(|p| p.header.as_ref())
        .map(|h| h.id.clone());
    let request = startup.request.as_ref()?;
    let connect = slim_core::provider::ProviderTimeouts::production(startup.timeout).connect;
    match request.kind {
        ProviderKind::Devin => {
            slim_core::provider::prewarm_devin_auth(&request.endpoint, &request.api_key, connect);
            None
        }
        ProviderKind::QoderCli => {
            slim_core::provider::prewarm_qoder_host_with_tools(
                Some(request.api_key.clone()),
                resumed_session_key,
                Some(request.model.clone()),
                Some(startup.effort.id().to_owned()),
                antigravity_prewarm_tools_for(startup.mode, mcp_enabled),
            );
            None
        }
        ProviderKind::AntigravityCli => {
            let model = request.model.clone();
            let effort = startup.effort.id().to_owned();
            let tools = antigravity_prewarm_tools_for(startup.mode, mcp_enabled);
            if let Some((OAuthProvider::AntigravityCli, cred)) = startup.oauth_session.clone() {
                let (tx, rx) = tokio::sync::oneshot::channel();
                let oauth = oauth.clone();
                let fallback_api_key = request.api_key.clone();
                tokio::spawn(async move {
                    match oauth
                        .fresh_credential(OAuthProvider::AntigravityCli, cred)
                        .await
                    {
                        Ok(fresh) => {
                            let agy_cred = agy_credential_from_oauth(&fresh.credential);
                            slim_core::provider::prewarm_antigravity_host_with_tools(
                                agy_cred,
                                prewarm_cwd,
                                resumed_session_key,
                                Some(model),
                                Some(effort),
                                tools,
                            );
                            let _ = tx.send((OAuthProvider::AntigravityCli, fresh));
                        }
                        Err(_) => {
                            if let Ok(agy_cred) =
                                slim_core::provider::AntigravityCliAdapter::credential_from_api_key(
                                    &fallback_api_key,
                                )
                            {
                                slim_core::provider::prewarm_antigravity_host_with_tools(
                                    agy_cred,
                                    prewarm_cwd,
                                    resumed_session_key,
                                    Some(model),
                                    Some(effort),
                                    tools,
                                );
                            }
                        }
                    }
                });
                Some(rx)
            } else {
                if let Ok(agy_cred) =
                    slim_core::provider::AntigravityCliAdapter::credential_from_api_key(
                        &request.api_key,
                    )
                {
                    slim_core::provider::prewarm_antigravity_host_with_tools(
                        agy_cred,
                        prewarm_cwd,
                        resumed_session_key,
                        Some(model),
                        Some(effort),
                        tools,
                    );
                }
                None
            }
        }
        _ => {
            slim_core::provider::prewarm_connection(&request.endpoint, connect);
            if let Some((provider, cred)) = startup.oauth_session.clone() {
                let (tx, rx) = tokio::sync::oneshot::channel();
                let oauth = oauth.clone();
                tokio::spawn(async move {
                    if let Ok(fresh) = oauth.fresh_credential(provider, cred).await {
                        let _ = tx.send((provider, fresh));
                    }
                });
                Some(rx)
            } else {
                None
            }
        }
    }
}

fn apply_startup_oauth_refresh(
    startup: &mut TuiStartup,
    rx: &mut Option<StartupOAuthRx>,
) -> Option<String> {
    let outcome = match rx.as_mut() {
        Some(receiver) => match receiver.try_recv() {
            Ok(pair) => Some(pair),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => return None,
            Err(tokio::sync::oneshot::error::TryRecvError::Closed) => None,
        },
        None => return None,
    };
    *rx = None;
    let (provider, fresh) = outcome?;
    if !startup
        .oauth_session
        .as_ref()
        .is_some_and(|(current, _)| *current == provider)
    {
        return None;
    }
    let model = startup
        .model_override
        .as_deref()
        .or_else(|| startup.request.as_ref().map(|r| r.model.as_str()));
    if let Ok(request) = oauth_request(
        provider,
        &fresh.credential,
        startup.mode,
        startup.endpoint_override_for(provider_kind_for_oauth(provider)),
        model,
        startup.timeout,
    ) {
        startup.request = Some(request);
        startup.oauth_session = Some((provider, fresh.credential));
        return fresh.persistence_warning;
    }
    None
}

fn run_worker(
    mut startup: TuiStartup,
    oauth: OAuthService,
    command_rx: mpsc::Receiver<UiCommand>,
    sink: EventSink,
) -> Vec<String> {
    let (async_tx, mut async_rx) = tokio::sync::mpsc::unbounded_channel();
    let forwarder = thread::spawn(move || {
        while let Ok(command) = command_rx.recv() {
            let shutdown = command == UiCommand::Shutdown;
            if async_tx.send(command).is_err() || shutdown {
                break;
            }
        }
    });
    // Share one Tokio reactor/threadpool across embedded runtimes so opening a
    // conversation or switching providers does not pay multi-thread pool teardown.
    let tokio_runtime = match shared_tui_runtime() {
        Ok(runtime) => runtime,
        Err(error) => {
            let _ = sink.send(UiEvent::RunFailed {
                run_id: None,
                message: format!("runtime: {error}"),
            });
            return Vec::new();
        }
    };
    let warnings = tokio_runtime.block_on(async move {
        tokio::task::spawn_blocking(|| {
            let _ = crate::headless::executable_identity();
        });
        // Connection, workspace, OAuth, and ACP prewarm run right after
        // `startup.options.mcp` is initialized so ACP tool envelopes match
        // Turn 1 and refreshed OAuth tokens feed the warm host directly.
        let jobs = match slim_core::runtime::ShellJobs::new(startup.options.shell_job_limits.clone()) {
            Ok(jobs) => jobs,
            Err(message) => { sink.send(UiEvent::RunFailed { run_id: None, message }); return Vec::new(); }
        };
        if let Some(preflight) = &startup.resume_preflight { jobs.restore_lost(&session_job_metadata(preflight)); }
        startup.options.shell_jobs = Some(jobs.clone());
        let initial_subagent_cfg = startup
            .options
            .subagent_default
            .clone()
            .or_else(|| startup.layered_config.as_ref().map(|c| c.subagents.clone()))
            .unwrap_or_default();
        let subagent_factory = Arc::new(crate::subagent_client::CliSubagentClientFactory::new(
            initial_subagent_cfg,
            startup.timeout,
            startup.options.codex_fast,
            startup.options.anthropic_fast,
        ));
        startup.subagent_factory = Some(Arc::clone(&subagent_factory));
        let subagents = if startup.options.disable_subagents {
            None
        } else {
            let reg = slim_core::runtime::SubagentRegistry::new();
            let sink_sub = sink.clone();
            reg.set_on_change(Arc::new(move |list| {
                sink_sub.send(UiEvent::SubagentsChanged { subagents: list });
            }));
            let sink_usage = sink.clone();
            reg.set_on_usage(Arc::new(move |delta| {
                sink_usage.send(UiEvent::SubagentUsageDelta {
                    uncached_input_tokens: delta.uncached_input_tokens,
                    cache_read_tokens: delta.cache_read_tokens,
                    cache_write_tokens: delta.cache_write_tokens,
                    output_tokens: delta.output_tokens,
                    reasoning_tokens: delta.reasoning_tokens,
                    provider: delta.provider,
                    model: delta.model,
                });
            }));
            let sink_notice = sink.clone();
            reg.set_on_notice(Arc::new(move |message| {
                sink_notice.send(UiEvent::Notification { message });
            }));
            reg.set_client_factory(subagent_factory);
            Some(reg)
        };
        startup.options.subagents = subagents.clone();
        // One inbox for the whole worker: the shared handle is cloned into
        // every spawned run's options, so mid-run steers reach the live run.
        startup.options.steer_inbox = Some(slim_core::runtime::SteerInbox::default());
        let _job_scope = jobs.scope();
        let mut job_persist_at = jobs
            .is_dirty()
            .then(|| tokio::time::Instant::now() + Duration::from_secs(1));
        let watcher_jobs = jobs.clone();
        let (oauth_warning_stop, mut oauth_warning_stop_rx) = tokio::sync::watch::channel(false);
        let warning_oauth = oauth.clone();
        let warning_notify = warning_oauth.warning_notify();
        let warning_sink = sink.clone();
        let oauth_warning_forwarder = tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut seen_jobs = Vec::new();
            let drain_warnings = || {
                for message in warning_oauth.take_warnings() {
                    let _ = warning_sink.send(UiEvent::Notification { message });
                }
            };
            drain_warnings();
            sync_watched_jobs(&watcher_jobs, &mut seen_jobs, &warning_sink);
            loop {
                if watcher_jobs.running_count() > 0 {
                    tokio::select! {
                        _ = warning_notify.notified() => {
                            drain_warnings();
                        }
                        _ = tick.tick() => {
                            sync_watched_jobs(&watcher_jobs, &mut seen_jobs, &warning_sink);
                        }
                        _ = watcher_jobs.changed() => {
                            sync_watched_jobs(&watcher_jobs, &mut seen_jobs, &warning_sink);
                        }
                        changed = oauth_warning_stop_rx.changed() => {
                            if changed.is_err() || *oauth_warning_stop_rx.borrow() {
                                break;
                            }
                        }
                    }
                } else {
                    let mut jobs_changed = std::pin::pin!(watcher_jobs.changed());
                    let mut checked = false;
                    let jobs_ready = std::future::poll_fn(|cx| {
                        if jobs_changed.as_mut().poll(cx).is_ready() {
                            return std::task::Poll::Ready(());
                        }
                        if !checked {
                            checked = true;
                            if sync_watched_jobs(&watcher_jobs, &mut seen_jobs, &warning_sink)
                                || watcher_jobs.running_count() > 0
                            {
                                return std::task::Poll::Ready(());
                            }
                        }
                        std::task::Poll::Pending
                    });
                    tokio::select! {
                        _ = warning_notify.notified() => {
                            drain_warnings();
                        }
                        _ = jobs_ready => {
                            sync_watched_jobs(&watcher_jobs, &mut seen_jobs, &warning_sink);
                            tick.reset();
                        }
                        changed = oauth_warning_stop_rx.changed() => {
                            if changed.is_err() || *oauth_warning_stop_rx.borrow() {
                                break;
                            }
                        }
                    }
                }
            }
        });
        let mut skill_memo = SkillNameMemo::default();
        let cwd = startup
            .options
            .workspace_root
            .as_deref()
            .map(display_workspace_path)
            .unwrap_or_default();
        let skill_names = skill_memo.names(startup.options.workspace_root.clone());
        sink.send(UiEvent::WorkspaceChanged { cwd, skill_names });
        sink.send(UiEvent::ModeChanged { mode: startup.mode });
        let provider = startup
            .oauth_session
            .as_ref()
            .map(|(provider, _)| login_provider(*provider))
            .or_else(|| {
                // G241: API-key providers must report their identity on boot
                // so the status bar reflects who is connected.
                startup.request.as_ref().and_then(|request| match request.kind {
                    ProviderKind::OpenAiCodex => Some(LoginProvider::OpenAiCodex),
                    ProviderKind::QoderCli => Some(LoginProvider::QoderCli),
                    kind => api_key_spec_for_kind(kind).map(|spec| spec.login),
                })
            });
        let _ = sink.send(UiEvent::AuthStateChanged {
            provider,
            authenticated: startup.request.is_some(),
        });
        let model = startup
            .request
            .as_ref()
            .map(|request| request.model.clone())
            .or_else(|| startup.model_override.clone())
            .unwrap_or_else(|| ModelAlias::Sol.id().into());
        let _ = sink.send(UiEvent::ModelChanged { model });
        let _ = sink.send(UiEvent::EffortChanged {
            effort: startup.effort,
        });
        let _ = sink.send(UiEvent::CodexSpeedChanged {
            fast: startup.options.codex_fast,
        });
        if let Some(preflight) = startup.resume_preflight.as_ref() {
            match session_transcript(preflight, startup.options.skip_restored_transcript) {
                Ok(messages) => {
                    let todo_event = match restored_todo_event(preflight) {
                        Ok(event) => event,
                        Err(message) => { sink.send(UiEvent::RunFailed { run_id: None, message }); return Vec::new(); }
                    };
                    if let Some(header) = preflight.header.as_ref() {
                        if let Err(message) = preopen_queue_journal(
                            startup.queue_bridge.clone(),
                            PathBuf::from(&header.cwd),
                            header.id.clone(),
                            None,
                        )
                        .await
                        {
                            sink.send(UiEvent::RunFailed {
                                run_id: None,
                                message,
                            });
                            return Vec::new();
                        }
                        let skill_names = skill_memo.names(Some(PathBuf::from(&header.cwd)));
                        sink.send(UiEvent::SessionRestored {
                            session_id: slim_tui::api::SessionId(header.id.clone().into()),
                            cwd: header.cwd.clone(),
                            messages,
                            skill_names,
                        });
                        announce_session_title(&mut startup, &sink);
                        sink.send(todo_event);
                    }
                }
                Err(message) => { sink.send(UiEvent::RunFailed { run_id: None, message }); return Vec::new(); }
            }
        }
        if startup.initial_prompt.is_some() && startup.resume_path.is_none() {
            match create_tui_session_with_queue(&mut startup, None).await {
                Ok(Some((session_id, cwd))) => {
                    let skill_names = skill_memo.names(startup.options.workspace_root.clone());
                    sink.send(UiEvent::SessionSnapshot {
                        session_id: slim_tui::api::SessionId(session_id.into()),
                        cwd,
                        skill_names,
                    });
                    announce_session_title(&mut startup, &sink);
                }
                Ok(None) => {}
                Err(message) => {
                    sink.send(UiEvent::RunFailed { run_id: None, message });
                }
            }
        }
        // Restore clears old notifications; publish discovery diagnostics afterwards.
        if !skill_memo.warnings.is_empty() {
            sink.send(UiEvent::Notification { message: skill_memo.warnings.clone() });
        }
        if !startup.image_labels.is_empty() {
            let _ = sink.send(UiEvent::AttachmentsChanged {
                labels: startup.image_labels.clone(),
            });
        }
        let mut active: Option<ActiveRun> = None;
        let mut speculative_job: Option<SpeculativeJob> = None;
        let mut user_shell: Option<UserShellRun> = None;
        let user_shell_context = UserShellContext::default();
        let mut preparing: Option<ActivePromptPreparation> = None;
        let mut pending: Option<PendingRun> = None;
        let mut last_undo_checkpoint: Option<slim_core::checkpoint::TurnCheckpoint> = None;
        let mut last_esc_at: Option<Instant> = None;
        let mut login: Option<ActiveLogin> = None;
        let mut next_run_id = 1_u64;
        let content_store = SharedContentStore::default();
        let mut open_code_catalog: Option<OpenCodeCatalog> = None;
        let mut codex_catalog: Option<crate::codex_catalog::CodexCatalog> = None;
        let mut zen_catalog: Option<OpenCodeZenCatalog> = None;
        let mut command_code_catalog: Option<CommandCodeCatalog> = None;
        let mut open_design_catalog: Option<OpenDesignCatalog> = None;
        let mut devin_catalog: Option<crate::devin_catalog::DevinCatalog> = None;
        let mut antigravity_catalog: Option<crate::antigravity_catalog::AntigravityCatalog> = None;
        let mut qoder_catalog: Option<crate::qoder_catalog::QoderCatalog> = None;
        let mut cline_client: Option<reqwest::Client> = None;
        let open_code_refresh = RefreshGate::default();
        let codex_refresh = RefreshGate::default();
        let zen_refresh = RefreshGate::default();
        let cline_refresh = RefreshGate::default();
        let command_code_refresh = RefreshGate::default();
        let open_design_refresh = RefreshGate::default();
        let devin_refresh = RefreshGate::default();
        let antigravity_refresh = RefreshGate::default();
        let qoder_refresh = RefreshGate::default();
        // Project LSP launch overrides held back by trust are announced once;
        // the manager was built at startup, so trusting takes a restart.
        if let Some(notice) = startup.trust_notice.take() {
            let _ = sink.send(UiEvent::Notification {
                message: notice,
            });
        }
        // Application-scoped MCP manager: built once from layered config,
        // never spawns a process until a server is actually exercised.
        if let Some(shared_handle) = startup.options.mcp.clone() {
            let manager = if startup.options.extra_mcp_connections.is_empty() {
                shared_handle.manager().clone()
            } else {
                let overlay = McpManager::with_session_overlays(shared_handle.manager().clone());
                for extra in &startup.options.extra_mcp_connections {
                    overlay.insert_connection(
                        extra.spec.clone(),
                        Arc::clone(&extra.connection),
                        extra.tools.clone(),
                    );
                }
                overlay
            };
            manager.start_background_connect();
            startup.options.mcp = Some(McpHandle::new(manager));
        } else if startup.options.shared_mcp_external {
            // Host opted out of MCP setup (`PL-B1`, e.g., Settings/Accounts runtime).
        } else {
            let cwd = mcp_workspace(&startup);
            // Servers that cannot start (untrusted project, unresolved
            // values) stay listed in /mcp and are announced once here;
            // an unreadable config disables MCP loudly, never silently.
            let load_result = match startup.layered_config.take() {
                Some(mut layered) => {
                    let host = startup.options.host_mcp_config.clone();
                    let cwd_bg = cwd.clone();
                    let trust_project = startup.options.trust_project;
                    match tokio::task::spawn_blocking(move || {
                        if let Some(path) = host.as_deref() {
                            crate::config::merge_host_mcp(&mut layered, path)?;
                        }
                        Ok::<_, String>(crate::mcp::load_mcp_from_cached(
                            &layered,
                            &cwd_bg,
                            trust_project,
                            None,
                        ))
                    })
                    .await
                    {
                        Ok(res) => res,
                        Err(error) => Err(format!("MCP load task failed: {error}")),
                    }
                }
                None => crate::mcp::load_mcp_async(
                    cwd.clone(),
                    startup.options.trust_project,
                    startup.options.host_mcp_config.clone(),
                )
                .await,
            };
            match load_result {
                Ok(load) => {
                    let manager = crate::mcp::build_mcp_manager(&load, &cwd).or_else(|| {
                        (!startup.options.extra_mcp_connections.is_empty())
                            .then(|| crate::mcp::build_empty_mcp_manager(&cwd))
                    });
                    if let Some(manager) = manager {
                        for extra in &startup.options.extra_mcp_connections {
                            manager.insert_connection(
                                extra.spec.clone(),
                                Arc::clone(&extra.connection),
                                extra.tools.clone(),
                            );
                        }
                        // Enabled, trusted, non-lazy servers connect while the
                        // session opens; nothing here waits for them. One
                        // notice lists what failed, needs a login or waits
                        // for trust once the connections settle.
                        manager.start_background_connect();
                        mcp_manage::spawn_startup_notice(
                            manager.clone(),
                            sink.clone(),
                            load.denied,
                            load.trust_error.is_some(),
                        );
                        startup.options.mcp = Some(McpHandle::new(manager));
                    }
                }
                Err(error) => {
                    let _ = sink.send(UiEvent::Notification {
                        message: format!("mcp desativado: erro de configuração: {error}"),
                    });
                }
            }
        }
        let mut startup_oauth_rx = spawn_startup_prewarm(&startup, &oauth);
        let mut mcp_manager = startup
            .options
            .mcp
            .as_ref()
            .map(|handle| handle.manager().clone());
        let mut mcp_watch = false;
        // Shared with spawned /mcp ops: an op that already pushed a snapshot
        // records the revision it published so the watch tick doesn't
        // re-send an identical one a second later.
        let mcp_seen_revision = Arc::new(AtomicU64::new(0_u64));
        let mut mcp_watch_tick = tokio::time::interval(Duration::from_secs(1));
        mcp_watch_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // One shared handle cloned once: the select arm borrows it instead of
        // `startup` so `receive_tui_command` can keep its `&mut` borrow.
        let wake_jobs = startup.options.shell_jobs.clone();
        let mcp_inflight = Arc::new(Mutex::new(HashSet::<String>::new()));
        let mcp_logins: mcp_login::McpLogins = Arc::default();
        let delivery_space = Arc::new(tokio::sync::Notify::new());
        let delivery_space_inflight = Arc::new(AtomicBool::new(false));
        loop {
            if let Some(mut prompt_prep) = preparing.take() {
                let wake = tokio::select! {
                    biased;
                    command = receive_tui_command(&mut async_rx, &mut startup, &sink, false, &mut job_persist_at) => PromptPreparationEvent::Command(command),
                    result = &mut prompt_prep.task => PromptPreparationEvent::Finished(result),
                };
                match wake {
                    PromptPreparationEvent::Command(Some(UiCommand::CancelPromptPreparation { admission }))
                        if admission == prompt_prep.admission =>
                    {
                        prompt_prep.task.abort();
                        let _ = sink.send(UiEvent::PromptPreparationCancelled { admission });
                    }
                    PromptPreparationEvent::Command(Some(UiCommand::CancelRun)) => {
                        let admission = prompt_prep.admission;
                        prompt_prep.task.abort();
                        let _ = sink.send(UiEvent::PromptPreparationCancelled { admission });
                    }
                    PromptPreparationEvent::Command(Some(UiCommand::Shutdown))
                    | PromptPreparationEvent::Command(None) => {
                        let admission = prompt_prep.admission;
                        prompt_prep.task.abort();
                        let _ = sink.send(UiEvent::PromptPreparationCancelled { admission });
                        let _ = sink.send(UiEvent::Shutdown);
                        break;
                    }
                    PromptPreparationEvent::Command(Some(UiCommand::McpWatch { on })) => {
                        mcp_watch = on;
                        preparing = Some(prompt_prep);
                    }
                    PromptPreparationEvent::Command(Some(UiCommand::RequestWorkspaceFiles {
                        request_id,
                    })) => {
                        serve_workspace_files(
                            startup.options.workspace_root.clone(),
                            &sink,
                            request_id,
                        );
                        preparing = Some(prompt_prep);
                    }
                    PromptPreparationEvent::Command(Some(UiCommand::McpRefresh)) => {
                        if let Some(manager) = mcp_manager.as_ref() {
                            let _ = sink.send(UiEvent::McpServersChanged {
                                servers: mcp_server_views(manager),
                            });
                        }
                        preparing = Some(prompt_prep);
                    }
                    PromptPreparationEvent::Command(Some(UiCommand::CancelPromptPreparation { .. })) => {
                        let _ = sink.send(UiEvent::Notification {
                            message: "A preparação ativa pertence a outro prompt".into(),
                        });
                        preparing = Some(prompt_prep);
                    }
                    PromptPreparationEvent::Command(Some(UiCommand::RunUserShell {
                        request_id,
                        ..
                    })) => {
                        reject_user_shell(&sink, request_id, "Aguarde ou cancele a preparação ativa");
                        preparing = Some(prompt_prep);
                    }
                    PromptPreparationEvent::Command(Some(UiCommand::Steer(text))) => {
                        let _ = sink.send(UiEvent::QueuedUserAdded { text, position: 0 });
                        preparing = Some(prompt_prep);
                    }
                    PromptPreparationEvent::Command(Some(command))
                        if sessions::is_session_command(&command) =>
                    {
                        sessions::refuse_session_command(
                            &sink,
                            &command,
                            "Aguarde ou cancele a preparação ativa",
                        );
                        preparing = Some(prompt_prep);
                    }
                    PromptPreparationEvent::Command(Some(
                        UiCommand::StartLogin(_) | UiCommand::SaveApiKey { .. },
                    )) => {
                        let _ = sink.send(UiEvent::LoginFailed {
                            message: "Aguarde ou cancele a preparação ativa".into(),
                        });
                        preparing = Some(prompt_prep);
                    }
                    PromptPreparationEvent::Command(Some(_)) => {
                        let _ = sink.send(UiEvent::Notification {
                            message: "Aguarde ou cancele a preparação ativa".into(),
                        });
                        preparing = Some(prompt_prep);
                    }
                    PromptPreparationEvent::Finished(result) => {
                        match result {
                            Ok(Ok(Some(fresh))) => {
                                if let Some(message) = fresh.persistence_warning {
                                    let _ = sink.send(UiEvent::Notification { message });
                                }
                                let credential = fresh.credential;
                                let Some(provider) = startup
                                    .oauth_session
                                    .as_ref()
                                    .map(|(provider, _)| *provider)
                                else {
                                    let _ = sink.send(UiEvent::PromptPreparationFailed {
                                        admission: prompt_prep.admission,
                                        message: "OAuth session disappeared during prompt preparation".into(),
                                    });
                                    continue;
                                };
                                match oauth_request(
                                    provider,
                                    &credential,
                                    startup.mode,
                                    startup.endpoint_override_for(provider_kind_for_oauth(provider)),
                                    startup.model_override.as_deref(),
                                    startup.timeout,
                                ) {
                                    Ok(request) => {
                                        startup.request = Some(request);
                                        startup.oauth_session = Some((provider, credential));
                                    }
                                    Err(error) => {
                                        let _ = sink.send(UiEvent::PromptPreparationFailed {
                                            admission: prompt_prep.admission,
                                            message: error.to_string(),
                                        });
                                        continue;
                                    }
                                }
                            }
                            Ok(Ok(None)) => {}
                            Ok(Err(error)) => {
                                let _ = sink.send(UiEvent::PromptPreparationFailed {
                                    admission: prompt_prep.admission,
                                    message: format!("Authentication: {error}"),
                                });
                                continue;
                            }
                            Err(_) => {
                                let _ = sink.send(UiEvent::PromptPreparationFailed {
                                    admission: prompt_prep.admission,
                                    message: "OAuth credential preparation task failed".into(),
                                });
                                continue;
                            }
                        }
                        if let Err(message) = start_prompt_run(
                            PromptRunInput {
                                prompt: prompt_prep.prompt,
                                admission: Some(prompt_prep.admission),
                                skill_instructions: prompt_prep.skill_instructions,
                                user_shell_context: user_shell_context.clone(),
                            },
                            &mut startup,
                            &sink,
                            content_store.clone(),
                            &mut next_run_id,
                            &mut active,
                            &mut skill_memo,
                        ).await {
                            let _ = sink.send(UiEvent::PromptPreparationFailed {
                                admission: prompt_prep.admission,
                                message,
                            });
                        }
                    }
                }
                continue;
            }
            if let Some(mut run) = pending.take() {
                if let Some(projector) = run.projector.take() {
                    let finished = if projector.is_finished() {
                        let _ = projector.join();
                        true
                    } else {
                        run.projector = Some(projector);
                        let mut shutdown_requested = false;
                        let mut projector_notified = false;
                        tokio::select! {
                            command = receive_tui_command(&mut async_rx, &mut startup, &sink, false, &mut job_persist_at) => {
                                shutdown_requested = dispatch_pending_command(
                                    &mut run,
                                    command,
                                    &sink,
                                    &mut mcp_watch,
                                    &mcp_manager,
                                    &mcp_logins,
                                    Some(&startup),
                                );
                            }
                            _ = run.projector_done.notified() => {
                                projector_notified = true;
                            }
                        }
                        if shutdown_requested {
                            break;
                        }
                        if projector_notified {
                            if let Some(projector) = run.projector.take() {
                                if projector.is_finished() {
                                    let _ = projector.join();
                                } else {
                                    let _ = tokio::task::spawn_blocking(move || {
                                        let _ = projector.join();
                                    })
                                    .await;
                                }
                            }
                            true
                        } else {
                            false
                        }
                    };
                    if finished {
                        let result = run.result.take().expect("pending result");
                        if run.cancel_requested {
                            for acknowledgement in std::mem::take(&mut run.delivery)
                                .into_iter()
                                .filter(|event| {
                                    matches!(event, UiEvent::InteractionAcknowledged { .. })
                                })
                            {
                                sink.send_control(acknowledgement);
                            }
                            send_cancel_result(run.run_id, run.admission, result, &sink);
                            continue;
                        }
                        let deferred = std::mem::take(&mut run.delivery);
                        run.delivery = execution_result_events(
                            run.run_id,
                            run.admission,
                            result,
                            run.durable,
                        );
                        run.delivery.extend(deferred);
                    } else {
                        pending = Some(run);
                        continue;
                    }
                }

                match advance_pending_delivery(
                    &mut run,
                    &mut async_rx,
                    &sink,
                    &mut mcp_watch,
                    &mcp_manager,
                    &mcp_logins,
                    Some(&startup),
                ) {
                    PendingDeliveryStep::Complete => {}
                    PendingDeliveryStep::Pending => {
                        if !delivery_space_inflight.swap(true, Ordering::AcqRel) {
                            sink.lane_space.arm();
                            // Re-probe once after arming so a drain between `Full` and
                            // `arm()` cannot miss a `notify_waiter()` signal.
                            match advance_pending_delivery(
                                &mut run,
                                &mut async_rx,
                                &sink,
                                &mut mcp_watch,
                                &mcp_manager,
                                &mcp_logins,
                                Some(&startup),
                            ) {
                                PendingDeliveryStep::Complete => {
                                    sink.lane_space.disarm();
                                    delivery_space_inflight.store(false, Ordering::Release);
                                    continue;
                                }
                                PendingDeliveryStep::Shutdown
                                | PendingDeliveryStep::Disconnected => {
                                    sink.lane_space.disarm();
                                    delivery_space_inflight.store(false, Ordering::Release);
                                    break;
                                }
                                PendingDeliveryStep::Pending => {
                                    let lane_space = sink.lane_space.clone();
                                    let space_notify = Arc::clone(&delivery_space);
                                    let inflight = Arc::clone(&delivery_space_inflight);
                                    tokio::task::spawn_blocking(move || {
                                        let _ = lane_space.wait_timeout(Duration::from_millis(50));
                                        lane_space.disarm();
                                        inflight.store(false, Ordering::Release);
                                        space_notify.notify_one();
                                    });
                                }
                            }
                        }
                        tokio::select! {
                            command = receive_tui_command(&mut async_rx, &mut startup, &sink, false, &mut job_persist_at) => {
                                if dispatch_pending_command(
                                    &mut run,
                                    command,
                                    &sink,
                                    &mut mcp_watch,
                                    &mcp_manager,
                                    &mcp_logins,
                                    Some(&startup),
                                ) {
                                    break;
                                }
                            }
                            _ = delivery_space.notified() => {}
                        }
                        pending = Some(run);
                    }
                    PendingDeliveryStep::Shutdown | PendingDeliveryStep::Disconnected => break,
                }
                continue;
            }

            if login.is_some() {
                let wake = {
                    let current = login.as_mut().expect("checked");
                    tokio::select! {
                        command = receive_tui_command(&mut async_rx, &mut startup, &sink, false, &mut job_persist_at) => LoginEvent::Command(command),
                        result = &mut current.task => LoginEvent::Finished(result),
                    }
                };
                match wake {
                    LoginEvent::Command(Some(UiCommand::CancelLogin)) => {
                        cancel_login(&mut login).await;
                        let _ = sink.send(UiEvent::LoginProgress {
                            message: "Login cancelled".into(),
                        });
                    }
                    LoginEvent::Command(Some(UiCommand::SubmitLoginCode { code })) => {
                        if let Some(tx) = login
                            .as_mut()
                            .and_then(|current| current.manual_code_tx.take())
                        {
                            let _ = tx.send(code.expose().to_owned());
                        }
                    }
                    LoginEvent::Command(Some(UiCommand::Shutdown)) | LoginEvent::Command(None) => {
                        cancel_login(&mut login).await;
                        let _ = sink.send(UiEvent::Shutdown);
                        break;
                    }
                    LoginEvent::Command(Some(
                        UiCommand::AnswerInput { request_id, .. }
                        | UiCommand::AnswerQuestion { request_id, .. }
                        | UiCommand::Approve { request_id }
                        | UiCommand::Reject { request_id },
                    )) => reject_unbound_interaction(&sink, request_id),
                    // Read-only MCP state stays live behind the login overlay:
                    // a dropped McpWatch toggle would wedge the /mcp view.
                    LoginEvent::Command(Some(UiCommand::McpWatch { on })) => {
                        mcp_watch = on;
                    }
                    LoginEvent::Command(Some(UiCommand::McpRefresh)) => {
                        if let Some(manager) = mcp_manager.as_ref() {
                            let _ = sink.send(UiEvent::McpServersChanged {
                                servers: mcp_server_views(manager),
                            });
                        }
                    }
                    LoginEvent::Command(Some(UiCommand::RequestWorkspaceFiles { request_id })) => {
                        serve_workspace_files(startup.options.workspace_root.clone(), &sink, request_id);
                    }
                    LoginEvent::Command(Some(UiCommand::RunUserShell { request_id, .. })) => {
                        reject_user_shell(&sink, request_id, "Conclua ou cancele o login antes de rodar comandos");
                    }
                    LoginEvent::Command(Some(command)) if sessions::is_session_command(&command) => {
                        sessions::refuse_session_command(
                            &sink,
                            &command,
                            "Conclua ou cancele o login",
                        );
                    }
                    LoginEvent::Command(Some(
                        UiCommand::StartLogin(_) | UiCommand::SaveApiKey { .. },
                    )) => {
                        let _ = sink.send(UiEvent::LoginFailed {
                            message: "login is already active".into(),
                        });
                    }
                    LoginEvent::Command(Some(_)) => {
                        let _ = sink.send(UiEvent::Notification {
                            message: "login is already active".into(),
                        });
                    }
                    LoginEvent::Finished(result) => {
                        let current = login.take().expect("active login");
                        let _ = current.progress.await;
                        match (current.provider, result) {
                            (None, Ok(Ok(credential))) => {
                                finish_devin_login(&mut startup, &sink, credential.access).await;
                            }
                            (Some(provider), Ok(Ok(credential))) => {
                                let kind = provider_kind_for_oauth(provider);
                                match oauth_request(
                                    provider,
                                    &credential,
                                    startup.mode,
                                    startup.endpoint_override_for(kind),
                                    startup.model_override.as_deref(),
                                    startup.timeout,
                                ) {
                                    Ok(request) => {
                                        let model = request.model.clone();
                                        startup.bind_or_clear_endpoint_override(kind);
                                        startup.request = Some(request);
                                        startup.oauth_session = Some((provider, credential));
                                        let _ = sink.send(UiEvent::AuthStateChanged {
                                            provider: Some(login_provider(provider)),
                                            authenticated: true,
                                        });
                                        if provider == OAuthProvider::AntigravityCli {
                                            let _ = sink.send(UiEvent::ModelChanged { model });
                                            if let Ok(catalog) =
                                                crate::antigravity_catalog::AntigravityCatalog::production()
                                            {
                                                let _ = sink.send(antigravity_catalog_event(
                                                    catalog.load_or_fallback(),
                                                ));
                                            }
                                        }
                                        let _ = sink.send(UiEvent::Notification {
                                            message: format!("Connected: {}", provider.label()),
                                        });
                                    }
                                    Err(error) => {
                                        let _ = sink.send(UiEvent::LoginFailed {
                                            message: error.to_string(),
                                        });
                                    }
                                }
                            }
                            (_, Ok(Err(error))) => {
                                let _ = sink.send(UiEvent::LoginFailed {
                                    message: error.to_string(),
                                });
                            }
                            (_, Err(_)) => {
                                let _ = sink.send(UiEvent::LoginFailed {
                                    message: "OAuth task failed".into(),
                                });
                            }
                        }
                    }
                }
                continue;
            }

            if active.is_some() {
                let wake = {
                    let run = active.as_mut().expect("checked");
                    match last_esc_at {
                        Some(armed_at) => {
                            let grace = ESC_GRACE_PERIOD.saturating_sub(
                                Instant::now().saturating_duration_since(armed_at),
                            );
                            tokio::select! {
                                command = receive_tui_command(&mut async_rx, &mut startup, &sink, false, &mut job_persist_at) => ActiveEvent::Command(command),
                                result = &mut run.task => ActiveEvent::Finished(Box::new(result)),
                                _ = tokio::time::sleep(grace) => ActiveEvent::CancelTimeout,
                                _ = mcp_watch_tick.tick(), if mcp_watch => ActiveEvent::McpTick,
                            }
                        }
                        None => tokio::select! {
                            command = receive_tui_command(&mut async_rx, &mut startup, &sink, false, &mut job_persist_at) => ActiveEvent::Command(command),
                            result = &mut run.task => ActiveEvent::Finished(Box::new(result)),
                            _ = mcp_watch_tick.tick(), if mcp_watch => ActiveEvent::McpTick,
                        },
                    }
                };
                match wake {
                    ActiveEvent::Command(Some(UiCommand::RetryProvider)) => {
                        let accepted = active.as_ref().is_some_and(|run| {
                            !run.cancellation.is_cancelled() && run.manual_retry.request()
                        });
                        if !accepted {
                            let _ = sink.send(UiEvent::Notification {
                                message: "Nenhuma falha de conexão está aguardando /retry".into(),
                            });
                        }
                    }
                    ActiveEvent::Command(None) => {
                        let _ = abort_active(&mut active, &startup.options, &sink).await;
                        break;
                    }
                    ActiveEvent::Command(Some(UiCommand::CancelPromptPreparation { admission })) => {
                        handle_active_cancel_prompt_preparation(
                            &mut active,
                            admission,
                            &mut last_esc_at,
                            Instant::now(),
                            &sink,
                        );
                    }
                    ActiveEvent::Command(Some(UiCommand::CancelRun)) => {
                        if handle_active_cancel_run(
                            &mut active,
                            &mut last_esc_at,
                            Instant::now(),
                            &sink,
                        ) == ActiveCancelOutcome::ForceAbort
                        {
                            pending = abort_active_with_grace(
                                &mut active,
                                &startup.options,
                                &sink,
                                Duration::ZERO,
                            )
                            .await;
                            last_esc_at = None;
                        }
                    }
                    ActiveEvent::CancelTimeout => {
                        pending = abort_active_with_grace(
                            &mut active,
                            &startup.options,
                            &sink,
                            Duration::ZERO,
                        )
                        .await;
                        last_esc_at = None;
                    }
                    ActiveEvent::Command(Some(UiCommand::Shutdown)) => {
                        let _ = abort_active(&mut active, &startup.options, &sink).await;
                        let _ = sink.send(UiEvent::Shutdown);
                        break;
                    }
                    ActiveEvent::Command(Some(UiCommand::SetMode(_))) => {
                        let _ = sink.send(UiEvent::Notification {
                            message: "Aguarde ou cancele a execução antes de trocar o modo".into(),
                        });
                    }
                    ActiveEvent::Command(Some(UiCommand::Compact { instructions })) => {
                        request_compaction_during_run(
                            active.as_ref(),
                            &startup.options,
                            instructions,
                            &sink,
                        );
                    }
                    ActiveEvent::Command(Some(UiCommand::RequestContentPage {
                        handle,
                        request_id,
                        cursor,
                    })) => {
                        let store = &active.as_ref().expect("active run").content_store;
                        serve_content_page(store, &sink, handle, request_id, cursor);
                    }
                    ActiveEvent::Command(Some(UiCommand::RequestContentHeadTail {
                        handle,
                        request_id,
                        max_bytes,
                    })) => {
                        let store = &active.as_ref().expect("active run").content_store;
                        serve_content_head_tail(store, &sink, handle, request_id, max_bytes);
                    }
                    ActiveEvent::Command(Some(UiCommand::CacheKeepAlive)) => {}
                    ActiveEvent::Command(Some(UiCommand::RequestWorkspaceFiles {
                        request_id,
                    })) => {
                        serve_workspace_files(
                            startup.options.workspace_root.clone(),
                            &sink,
                            request_id,
                        );
                    }
                    ActiveEvent::Command(Some(UiCommand::AnswerQuestion {
                        request_id,
                        answer,
                    })) => {
                        let run = active.as_ref().expect("active run");
                        answer_active_question(run, request_id, answer, &sink);
                    }
                    ActiveEvent::Command(Some(
                        UiCommand::AnswerInput { request_id, .. }
                        | UiCommand::Approve { request_id }
                        | UiCommand::Reject { request_id },
                    )) => reject_unbound_interaction(&sink, request_id),
                    // Read-only MCP state is safe mid-run: the overlay stays
                    // viewable; mutating actions still hit the catch-all.
                    ActiveEvent::Command(Some(UiCommand::McpWatch { on })) => {
                        mcp_watch = on;
                    }
                    ActiveEvent::Command(Some(UiCommand::McpRefresh)) => {
                        if let Some(manager) = mcp_manager.as_ref() {
                            let _ = sink.send(UiEvent::McpServersChanged {
                                servers: mcp_server_views(manager),
                            });
                        }
                    }
                    // A sign-in already waiting for the user can still be
                    // finished or dismissed; starting one stays refused.
                    ActiveEvent::Command(Some(UiCommand::McpLoginCancel { name })) => {
                        mcp_login::cancel_login(&mcp_logins, &name);
                    }
                    ActiveEvent::Command(Some(UiCommand::McpLogin {
                        name,
                        redirect_url: Some(url),
                    })) => {
                        mcp_login::paste_redirect(&mcp_logins, &sink, &name, url);
                    }
                    ActiveEvent::Command(Some(UiCommand::RunUserShell { request_id, .. })) => {
                        reject_user_shell(
                            &sink,
                            request_id,
                            "Aguarde ou cancele a execução antes de rodar um comando com !",
                        );
                    }
                    ActiveEvent::Command(Some(UiCommand::Steer(text))) => {
                        let delivered = startup
                            .options
                            .steer_inbox
                            .as_ref()
                            .is_some_and(|inbox| inbox.push(text.clone()));
                        if delivered {
                            let display = startup
                                .request
                                .as_ref()
                                .map(|request| redact_for_ui(&text, &request.api_key))
                                .unwrap_or_else(|| text.clone());
                            let _ = sink.send(UiEvent::UserMessageAdded { text: display });
                        } else {
                            let _ = sink.send(UiEvent::Notification {
                                message: "Limite de mensagens em trânsito atingido".into(),
                            });
                        }
                    }
                    ActiveEvent::Command(Some(command))
                        if sessions::is_readonly_session_command(&command) =>
                    {
                        match command {
                            UiCommand::ListSessions { request_id } => {
                                sessions::serve_session_list(&startup, &sink, request_id);
                            }
                            UiCommand::ListTurns { request_id } => {
                                sessions::serve_turn_list(&startup, &sink, request_id);
                            }
                            _ => {}
                        }
                    }
                    ActiveEvent::Command(Some(command)) if sessions::is_session_command(&command) => {
                        sessions::refuse_session_command(
                            &sink,
                            &command,
                            "Aguarde ou cancele a execução",
                        );
                    }
                    // A prompt admitted while a run (an idle /compact starting
                    // included) became active: resolve its admission so the UI
                    // restores the draft instead of waiting for a preparation
                    // that will never start.
                    ActiveEvent::Command(Some(UiCommand::PreparePrompt { admission, .. })) => {
                        let _ = sink.send(UiEvent::PromptPreparationFailed {
                            admission,
                            message: "Aguarde ou cancele a execução antes de enviar um prompt"
                                .into(),
                        });
                    }
                    ActiveEvent::Command(Some(command)) if mcp_manage::is_mutation(&command) => {
                        mcp_manage::refuse_mutation(&sink);
                    }
                    ActiveEvent::Command(Some(
                        UiCommand::StartLogin(_) | UiCommand::SaveApiKey { .. },
                    )) => {
                        let _ = sink.send(UiEvent::LoginFailed {
                            message: "Já há uma execução ativa".into(),
                        });
                    }
                    ActiveEvent::Command(Some(_)) => {
                        let _ = sink.send(UiEvent::Notification {
                            message: "Já há uma execução ativa".into(),
                        });
                    }
                    ActiveEvent::McpTick => {
                        if let Some(manager) = mcp_manager.as_ref() {
                            let revision = manager.revision();
                            if revision != mcp_seen_revision.load(Ordering::Relaxed) {
                                mcp_seen_revision.store(revision, Ordering::Relaxed);
                                let _ = sink.send(UiEvent::McpServersChanged {
                                    servers: mcp_server_views(manager),
                                });
                            }
                        }
                    }
                    ActiveEvent::Finished(mut result) => {
                        // An Esc-armed run that settles on its own still counts
                        // as user-cancelled, so the terminal reads RunCancelled
                        // (not RunFailed) via send_cancel_result.
                        let esc_cancelled = last_esc_at.is_some();
                        last_esc_at = None;
                        // The task is done: nothing can drain the inbox
                        // anymore, so undelivered steers go back to the queue
                        // before the terminal event reaches the UI.
                        refund_steers(&startup.options, &sink);
                        if let Ok(Ok(execution)) = &mut *result {
                            for message in std::mem::take(&mut execution.warnings) {
                                let _ = sink.send(UiEvent::Notification { message });
                            }
                            if let Some(preflight) = execution.resume_preflight.take() {
                                startup.options.artifact_ids =
                                    crate::headless::session_artifact_ids(&preflight);
                                if let Some(header) = preflight.header.as_ref() {
                                    startup.options.provider_session_id = Some(header.id.clone());
                                }
                                startup.resume_path = Some(preflight.path.clone());
                                startup.resume_preflight = Some(preflight);
                            }
                            if let Some(history) = execution.history.take() {
                                if history.len() < startup.options.history.len()
                                    || active.as_ref().is_some_and(|run| run.idle_compaction.is_some())
                                {
                                    reset_turn_routing(&mut startup);
                                }
                                startup.options.task_facts =
                                    std::mem::take(&mut execution.task_facts);
                                startup.options.history = history;
                            } else if execution.result.code == ExitCode::Success
                                && !active
                                    .as_ref()
                                    .is_some_and(|run| run.job_wake || run.idle_compaction.is_some())
                            {
                                if let Some(request) = startup.request.as_ref() {
                                    record_completed_turn(
                                        &mut startup.options,
                                        &request.prompt,
                                        &execution.result.text,
                                    );
                                }
                            }
                        }
                        let durable = active.as_ref().is_some_and(|run| run.durable);
                        let should_speculate = !esc_cancelled
                            && !active.as_ref().is_some_and(|run| run.idle_compaction.is_some())
                            && matches!(
                                &*result,
                                Ok(Ok(execution)) if execution.result.code == ExitCode::Success
                            );
                        if let Some(run) = active.take() {
                            if let Some(handle) = &run.idle_compaction {
                                handle.clear_manual();
                            }
                            pending = Some(PendingRun {
                                run_id: run.run_id,
                                admission: run.admission,
                                result: Some(*result),
                                projector: Some(run.projector),
                                projector_done: run.projector_done,
                                delivery: VecDeque::new(),
                                cancellation: run.cancellation,
                                durable,
                                cancel_requested: esc_cancelled,
                                content_store: run.content_store,
                                workspace_root: run.workspace_root,
                            });
                        }
                        if should_speculate {
                            maybe_spawn_speculative(&startup, &mut speculative_job, &sink);
                        }
                    }
                }
                continue;
            }

            let can_wake_jobs = wake_jobs.as_ref().is_some_and(|jobs| jobs.may_wake())
                && startup
                    .request
                    .as_ref()
                    .is_some_and(|request| !request.prompt.trim().is_empty());
            let job_wake_ready = async {
                let Some(jobs) = wake_jobs.as_ref() else {
                    std::future::pending::<()>().await;
                    return;
                };
                let mut changed = std::pin::pin!(jobs.changed());
                let mut checked = false;
                std::future::poll_fn(|cx| {
                    if changed.as_mut().poll(cx).is_ready() {
                        return std::task::Poll::Ready(());
                    }
                    if !checked {
                        checked = true;
                        if jobs.has_pending_model_completions() {
                            return std::task::Poll::Ready(());
                        }
                    }
                    std::task::Poll::Pending
                })
                .await;
            };
            let command = tokio::select! {
                command = receive_tui_command(&mut async_rx, &mut startup, &sink, true, &mut job_persist_at) => command,
                // Status polling only runs while the /mcp overlay is open; a
                // revision counter keeps identical snapshots off the UI lane.
                _ = mcp_watch_tick.tick(), if mcp_watch => {
                    if let Some(manager) = mcp_manager.as_ref() {
                        let revision = manager.revision();
                        if revision != mcp_seen_revision.load(Ordering::Relaxed) {
                            mcp_seen_revision.store(revision, Ordering::Relaxed);
                            let _ = sink.send(UiEvent::McpServersChanged {
                                servers: mcp_server_views(manager),
                            });
                        }
                    }
                    continue;
                }
                // A model job that finished while idle wakes the agent immediately
                // via `ShellJobs::changed()` (register-then-check so completions
                // that landed while busy are never missed).
                _ = job_wake_ready, if can_wake_jobs => {
                    cancel_and_adopt_speculative(&mut startup, &mut speculative_job).await;
                    maybe_start_job_wake(
                        &mut startup,
                        &sink,
                        content_store.clone(),
                        &mut next_run_id,
                        &mut active,
                    )
                    .await;
                    continue;
                }
            };
            let Some(command) = command else {
                cancel_and_adopt_speculative(&mut startup, &mut speculative_job).await;
                break;
            };
            if cancels_speculative_job(&command) {
                cancel_and_adopt_speculative(&mut startup, &mut speculative_job).await;
            }
            match command {
                UiCommand::PreparePrompt { prompt, admission }
                    if !prompt.trim().is_empty() =>
                {
                    let skill_instructions = match startup.options.workspace_root.clone() {
                        Some(workspace_root) => {
                            let known_skills = skill_memo.names(Some(workspace_root.clone()));
                            match resolve_slash_skill_command(
                                &workspace_root,
                                &prompt,
                                &known_skills,
                            ) {
                                Ok(Some(SlashSkillCommand::Selected { name })) => {
                                    let _ = sink.send(UiEvent::PromptPreparationHandled {
                                        admission,
                                        restore_draft: Some(format!("/{name} ")),
                                    });
                                    let _ = sink.send(UiEvent::Notification {
                                        message: format!(
                                            "Skill /{name} selected. Add a task and send."
                                        ),
                                    });
                                    continue;
                                }
                                Ok(Some(SlashSkillCommand::Invoke { name, body, source })) => {
                                    Some(SkillInstructions { name, body, source })
                                }
                                Ok(None) => None,
                                Err(message) => {
                                    let _ = sink.send(UiEvent::PromptPreparationFailed {
                                        admission,
                                        message,
                                    });
                                    continue;
                                }
                            }
                        }
                        None => None,
                    };

                    if startup.resume_path.is_none() {
                        match create_tui_session_with_queue(&mut startup, Some(prompt.clone())).await {
                            Ok(Some((session_id, cwd))) => {
                                let skill_names =
                                    skill_memo.names(startup.options.workspace_root.clone());
                                let _ = sink.send(UiEvent::SessionSnapshot {
                                    session_id: slim_tui::api::SessionId(session_id.into()),
                                    cwd,
                                    skill_names,
                                });
                                announce_session_title(&mut startup, &sink);
                            }
                            Ok(None) => {}
                            Err(message) => {
                                let _ = sink.send(UiEvent::PromptPreparationFailed {
                                    admission,
                                    message,
                                });
                                continue;
                            }
                        }
                    }

                    if let Err(message) = await_queue_durable(startup.queue_bridge.clone()).await {
                        let _ = sink.send(UiEvent::PromptPreparationFailed {
                            admission,
                            message,
                        });
                        continue;
                    }

                    if let Some(message) =
                        apply_startup_oauth_refresh(&mut startup, &mut startup_oauth_rx)
                    {
                        let _ = sink.send(UiEvent::Notification { message });
                    }
                    let Some((provider, credential)) = startup.oauth_session.clone() else {
                        if startup.request.is_none() {
                            let _ = sink.send(UiEvent::PromptPreparationFailed {
                                admission,
                                message: "No provider connected. Use /login.".into(),
                            });
                            continue;
                        }
                        if let Err(message) = start_prompt_run(
                            PromptRunInput {
                                prompt,
                                admission: Some(admission),
                                skill_instructions,
                                user_shell_context: user_shell_context.clone(),
                            },
                            &mut startup,
                            &sink,
                            content_store.clone(),
                            &mut next_run_id,
                            &mut active,
                            &mut skill_memo,
                        )
                        .await
                        {
                            let _ = sink.send(UiEvent::PromptPreparationFailed {
                                admission,
                                message,
                            });
                        }
                        continue;
                    };
                    if let Some(fresh) = oauth.try_fast_cached_credential(provider, &credential) {
                        if let Some(message) = fresh.persistence_warning {
                            let _ = sink.send(UiEvent::Notification { message });
                        }
                        let fresh_cred = fresh.credential;
                        match oauth_request(
                            provider,
                            &fresh_cred,
                            startup.mode,
                            startup.endpoint_override_for(provider_kind_for_oauth(provider)),
                            startup.model_override.as_deref(),
                            startup.timeout,
                        ) {
                            Ok(request) => {
                                startup.request = Some(request);
                                startup.oauth_session = Some((provider, fresh_cred));
                            }
                            Err(error) => {
                                let _ = sink.send(UiEvent::PromptPreparationFailed {
                                    admission,
                                    message: error.to_string(),
                                });
                                continue;
                            }
                        }
                        if let Err(message) = start_prompt_run(
                            PromptRunInput {
                                prompt,
                                admission: Some(admission),
                                skill_instructions,
                                user_shell_context: user_shell_context.clone(),
                            },
                            &mut startup,
                            &sink,
                            content_store.clone(),
                            &mut next_run_id,
                            &mut active,
                            &mut skill_memo,
                        )
                        .await
                        {
                            let _ = sink.send(UiEvent::PromptPreparationFailed {
                                admission,
                                message,
                            });
                        }
                        continue;
                    }
                    let request = match oauth.request_fresh_credential(provider, credential) {
                        Ok(request) => request,
                        Err(error) => {
                            let _ = sink.send(UiEvent::PromptPreparationFailed {
                                admission,
                                message: format!("Authentication: {error}"),
                            });
                            continue;
                        }
                    };
                    let task = tokio::spawn(async move { request.wait().await.map(Some) });
                    let _ = sink.send(UiEvent::ActivityChanged {
                        label: "Checking authentication".into(),
                    });
                    preparing = Some(ActivePromptPreparation {
                        admission,
                        prompt,
                        skill_instructions,
                        task,
                    });
                }
                UiCommand::PreparePrompt { admission, .. } => {
                    let _ = sink.send(UiEvent::PromptPreparationFailed {
                        admission,
                        message: "prompt cannot be empty".into(),
                    });
                }
                UiCommand::CancelPromptPreparation { .. } => {
                    let _ = sink.send(UiEvent::Notification {
                        message: "No prompt preparation is active".into(),
                    });
                }
                UiCommand::ResumePrevious => {
                    let workspace = startup
                        .options
                        .workspace_root
                        .clone()
                        .expect("workspace root initialized");
                    match select_previous_tui_session(
                        &workspace,
                        startup.resume_path.as_deref(),
                    ) {
                        Ok(Some(selected)) => {
                            switch_session(
                                &mut startup,
                                &sink,
                                &mut skill_memo,
                                &user_shell_context,
                                selected,
                                "Previous session restored. Send a prompt to continue.",
                            )
                            .await;
                            reset_turn_routing(&mut startup);
                            let _ = sink.send(UiEvent::SpeculativeCompactionReady { ready: false });
                        }
                        Ok(None) => {
                            let _ = sink.send(UiEvent::Notification {
                                message: "No resumable session for this directory".into(),
                            });
                        }
                        Err(message) => {
                            let _ = sink.send(UiEvent::Notification { message });
                        }
                    }
                }
                UiCommand::RenameSession { title } => {
                    sessions::rename_session(&mut startup, &sink, &title);
                }
                UiCommand::ListSessions { request_id } => {
                    sessions::serve_session_list(&startup, &sink, request_id);
                }
                UiCommand::ListTurns { request_id } => {
                    sessions::serve_turn_list(&startup, &sink, request_id);
                }
                UiCommand::ResumeSession { .. }
                | UiCommand::RewindSession { .. }
                | UiCommand::UndoLastRewind
                | UiCommand::NewSession
                    if user_shell.as_ref().is_some_and(UserShellRun::is_running) =>
                {
                    let _ = sink.send(UiEvent::Notification {
                        message: "Aguarde o comando com ! terminar antes de trocar de sessão".into(),
                    });
                }
                UiCommand::ResumeSession { id } => {
                    if let Some(subagents) = subagents.as_ref() {
                        subagents.reset();
                    }
                    sessions::resume_session_by_id(
                        &mut startup,
                        &sink,
                        &mut skill_memo,
                        &user_shell_context,
                        &id,
                    )
                    .await;
                    reset_turn_routing(&mut startup);
                    let _ = sink.send(UiEvent::SpeculativeCompactionReady { ready: false });
                }
                UiCommand::NewSession => {
                    if let Some(subagents) = subagents.as_ref() {
                        subagents.reset();
                    }
                    start_new_session(&mut startup, &sink, &mut skill_memo, &user_shell_context);
                    reset_turn_routing(&mut startup);
                    let _ = sink.send(UiEvent::SpeculativeCompactionReady { ready: false });
                }
                UiCommand::RewindSession {
                    first_seq,
                    restore_files,
                } => {
                    if let Some(subagents) = subagents.as_ref() {
                        subagents.reset();
                    }
                    sessions::rewind_current_session(
                        &mut startup,
                        &sink,
                        &mut skill_memo,
                        &user_shell_context,
                        first_seq,
                        restore_files,
                        &mut last_undo_checkpoint,
                    )
                    .await;
                    reset_turn_routing(&mut startup);
                    let _ = sink.send(UiEvent::SpeculativeCompactionReady { ready: false });
                }
                UiCommand::UndoLastRewind => {
                    sessions::undo_last_rewind(&startup, &sink, &mut last_undo_checkpoint).await;
                    reset_turn_routing(&mut startup);
                    let _ = sink.send(UiEvent::SpeculativeCompactionReady { ready: false });
                }
                UiCommand::StartLogin(provider) => {
                    if let Some(provider) = oauth_provider(provider) {
                        login = Some(start_login(oauth.clone(), Some(provider), sink.clone()));
                    } else if provider == LoginProvider::Devin {
                        login = Some(start_login(oauth.clone(), None, sink.clone()));
                    } else if provider == LoginProvider::QoderCli {
                        if let Some(pat) = resolve_qoder_prewarm_pat().await {
                            let api_key = pat
                                .unwrap_or_else(|| slim_core::provider::QODER_LOCAL_CLI_SENTINEL.into());
                            let model = startup
                                .model_override
                                .as_deref()
                                .filter(|m| slim_core::provider::is_qoder_model_id(m))
                                .unwrap_or(slim_core::provider::QODER_DEFAULT_MODEL)
                                .to_owned();
                            startup.request = Some(ProviderRequest {
                                prompt: String::new(),
                                mode: startup.mode,
                                kind: ProviderKind::QoderCli,
                                endpoint: slim_core::provider::QODER_DEFAULT_BASE_URL.into(),
                                model: model.clone(),
                                api_key,
                                account_id: None,
                                oauth: false,
                                timeout: startup.timeout,
                            });
                            startup.oauth_session = None;
                            let _ = sink.send(UiEvent::AuthStateChanged {
                                provider: Some(LoginProvider::QoderCli),
                                authenticated: true,
                            });
                            let _ = sink.send(UiEvent::ModelChanged { model });
                            if let Ok(catalog) = crate::qoder_catalog::QoderCatalog::production() {
                                let _ = sink.send(qoder_catalog_event(catalog.load_or_fallback()));
                            }
                            let _ = sink.send(UiEvent::Notification {
                                message: "Connected: Qoder CLI".into(),
                            });
                        } else {
                            let _ = sink.send(UiEvent::LoginFailed {
                                message: "Qoder CLI não autenticado. Rode `qodercli login` ou defina QODER_PERSONAL_ACCESS_TOKEN.".into(),
                            });
                        }
                    } else {
                        let _ = sink.send(UiEvent::LoginFailed {
                            message: "This provider uses the API-key form.".into(),
                        });
                    }
                }
                UiCommand::SaveApiKey { provider, api_key } => {
                    match api_key_spec(provider) {
                        Some(spec) => {
                            let raw_key = api_key.expose().trim().to_owned();
                            let effective_key = if spec.kind == ProviderKind::GoogleVertex
                                && (raw_key.is_empty()
                                    || raw_key.eq_ignore_ascii_case(VERTEX_ADC_MARKER)
                                    || raw_key
                                        .get(..4)
                                        .is_some_and(|p| p.eq_ignore_ascii_case("adc:")))
                            {
                                let explicit_proj = raw_key
                                    .get(4..)
                                    .and_then(|rest| rest.split(':').next())
                                    .is_some_and(|s| !s.trim().is_empty());
                                if !explicit_proj && !slim_core::provider::has_vertex_adc_config() {
                                    let _ = sink.send(UiEvent::LoginFailed {
                                        message: "ADC não encontrado ou sem projeto GCP. Rode `gcloud auth application-default login` ou informe `adc:<projeto>:<região>`.".into(),
                                    });
                                    continue;
                                }
                                if raw_key.is_empty() {
                                    VERTEX_ADC_MARKER.to_owned()
                                } else {
                                    raw_key
                                }
                            } else {
                                api_key.expose().to_owned()
                            };
                            save_api_key_login(spec, &mut startup, &sink, effective_key).await;
                        }
                        None => {
                            let _ = sink.send(UiEvent::LoginFailed {
                                message: API_KEY_UNAVAILABLE.into(),
                            });
                        }
                    }
                }
                UiCommand::SubmitLoginCode { .. } => {}
                UiCommand::CancelLogin => {}
                UiCommand::RefreshModels { provider } => match provider {
                    LoginProvider::OpenAiCodex => {
                    if codex_catalog.is_none() {
                        codex_catalog = crate::codex_catalog::CodexCatalog::production().ok();
                    }
                    let Some(catalog) = codex_catalog.clone() else {
                        let _ = sink.send(live_catalog_unavailable(
                            "OpenAI Codex",
                            "catalog path unavailable",
                        ));
                        continue;
                    };
                    let req_info = startup
                        .request
                        .as_ref()
                        .filter(|request| request.kind == ProviderKind::OpenAiCodex)
                        .map(|request| {
                            (
                                request.endpoint.clone(),
                                request.api_key.clone(),
                                request.account_id.clone(),
                            )
                        });
                    if let Some((ref endpoint, _, Some(ref account_id))) = req_info {
                        if let Ok(Some(snapshot)) = catalog.load_cached(endpoint, account_id) {
                            let _ = sink.send(codex_catalog_event(
                                snapshot.entries,
                                UiCatalogSource::Cache,
                            ));
                        }
                    }
                    let seeded_from_req = matches!(&req_info, Some((_, _, Some(_))));
                    let oauth_handle = oauth.clone();
                    let default_endpoint = startup
                        .endpoint_override_for(ProviderKind::OpenAiCodex)
                        .map(str::to_owned)
                        .or_else(|| {
                            startup
                                .layered_config
                                .as_ref()
                                .and_then(|c| c.endpoint.clone())
                        })
                        .unwrap_or_else(|| slim_core::provider::CODEX_BACKEND_ENDPOINT.to_owned());
                    let sink_cached = sink.clone();
                    let sink_live = sink.clone();
                    codex_refresh.spawn(
                        async move {
                            let (endpoint, token, account_id) = match req_info {
                                Some((endpoint, token, Some(account_id))) => {
                                    (endpoint, token, account_id)
                                }
                                Some((endpoint, token, None)) => {
                                    let account_id = crate::oauth::codex_account_id(&token)
                                        .map_err(|_| "Codex account id unavailable".to_owned())?;
                                    (endpoint, token, account_id)
                                }
                                None => {
                                    let svc = oauth_handle.clone();
                                    let oauth_cred = tokio::task::spawn_blocking(move || {
                                        svc.credential(OAuthProvider::OpenAiCodex)
                                    })
                                    .await
                                    .ok()
                                    .and_then(Result::ok)
                                    .flatten();
                                    let cred = if let Some(stored) = oauth_cred {
                                        oauth_handle
                                            .fresh_credential(OAuthProvider::OpenAiCodex, stored)
                                            .await
                                            .map(|f| f.credential)
                                            .map_err(|e| e.to_string())?
                                    } else {
                                        let resolved = tokio::task::spawn_blocking(|| {
                                            crate::auth::resolve_provider_credential(
                                                ProviderKind::OpenAiCodex,
                                            )
                                        })
                                        .await
                                        .map_err(|_| "credential lookup failed".to_owned())?
                                        .map_err(|e| e.to_string())?
                                        .ok_or_else(|| "Codex login unavailable".to_owned())?;
                                        crate::oauth::OAuthCredential {
                                            access: resolved.access,
                                            refresh: String::new(),
                                            expires: u64::MAX,
                                            account_id: resolved.account_id,
                                        }
                                    };
                                    let account_id = cred
                                        .account_id
                                        .or_else(|| crate::oauth::codex_account_id(&cred.access).ok())
                                        .ok_or_else(|| "Codex account id unavailable".to_owned())?;
                                    (default_endpoint, cred.access, account_id)
                                }
                            };
                            if !seeded_from_req {
                                if let Ok(Some(snapshot)) =
                                    catalog.load_cached(&endpoint, &account_id)
                                {
                                    let _ = sink_cached.send(codex_catalog_event(
                                        snapshot.entries,
                                        UiCatalogSource::Cache,
                                    ));
                                }
                            }
                            catalog
                                .load(&endpoint, &token, &account_id)
                                .await
                                .map_err(|e| e.to_string())
                        },
                        move |result| {
                            let _ = sink_live.send(match result {
                                Ok(snapshot) => codex_catalog_event(
                                    snapshot.entries,
                                    UiCatalogSource::Live,
                                ),
                                Err(error) => live_catalog_unavailable("OpenAI Codex", error),
                            });
                        },
                    );
                }
                    LoginProvider::OpenCodeGo => {
                    if open_code_catalog.is_none() {
                        open_code_catalog = OpenCodeCatalog::production().ok();
                    }
                    let Some(catalog) = open_code_catalog.clone() else {
                        let _ = sink.send(UiEvent::Notification {
                            message: "OpenCode Go catalog path is unavailable".into(),
                        });
                        continue;
                    };
                    let _ = sink.send(open_code_catalog_event(catalog.load_or_fallback()));
                    let api_key = if startup
                        .endpoint_override_for(ProviderKind::OpenCodeGo)
                        .is_some()
                    {
                        None
                    } else {
                        match startup
                            .request
                            .as_ref()
                            .filter(|request| request.kind == ProviderKind::OpenCodeGo)
                        {
                            Some(request) => Some(request.api_key.clone()),
                            None => tokio::task::spawn_blocking(|| {
                                crate::auth::resolve_api_key(ProviderKind::OpenCodeGo)
                            })
                            .await
                            .ok()
                            .and_then(Result::ok)
                            .flatten(),
                        }
                    };
                    let sink = sink.clone();
                    open_code_refresh.spawn(
                        async move { catalog.refresh_with_key(api_key.as_deref()).await },
                        move |result| {
                            let _ = sink.send(match result {
                                Ok(snapshot) => open_code_catalog_event(snapshot),
                                Err(error) => live_catalog_unavailable("OpenCode Go", error),
                            });
                        },
                    );
                }
                    LoginProvider::OpenCodeZen => {
                    if zen_catalog.is_none() {
                        zen_catalog = OpenCodeZenCatalog::production().ok();
                    }
                    let Some(catalog) = zen_catalog.clone() else {
                        let _ = sink.send(UiEvent::Notification {
                            message: "OpenCode Zen catalog path is unavailable".into(),
                        });
                        continue;
                    };
                    let _ = sink.send(zen_catalog_event(catalog.load_or_fallback()));
                    let sink = sink.clone();
                    zen_refresh.spawn(async move { catalog.refresh().await }, move |result| {
                        let _ = sink.send(match result {
                            Ok(snapshot) => zen_catalog_event(snapshot),
                            Err(error) => live_catalog_unavailable("OpenCode Zen", error),
                        });
                    });
                }
                    LoginProvider::ClinePass => {
                    if cline_client.is_none() {
                        cline_client =
                            slim_core::provider::shared_http_client(Duration::from_secs(15)).ok();
                    }
                    let Some(client) = cline_client.clone() else {
                        let _ = sink.send(UiEvent::Notification {
                            message: "ClinePass catalog client is unavailable".into(),
                        });
                        continue;
                    };
                    // G240: only the connected ClinePass credential may be
                    // used as bearer; keys belonging to other providers are not.
                    let api_key = startup
                        .request
                        .as_ref()
                        .filter(|request| request.kind == ProviderKind::ClinePass)
                        .map(|r| r.api_key.clone())
                        .or_else(|| crate::auth::resolve_api_key(ProviderKind::ClinePass).ok().flatten())
                        .unwrap_or_default();
                    let catalog_endpoint = startup
                        .endpoint_override_for(ProviderKind::ClinePass)
                        .map(str::to_owned)
                        .unwrap_or_else(|| CLINEPASS_BASE_URL.into());
                    let authenticated = !api_key.is_empty();
                    if !authenticated {
                        let models = slim_core::provider::clinepass_models()
                            .iter()
                            .map(|m| OpenCodeModelView {
                                id: m.id.to_owned(),
                                name: m.name.to_owned(),
                                context_window_tokens: m.context_window,
                                max_output_tokens: m.max_output_tokens as u64,
                                reasoning_levels: clinepass_reasoning_levels(m.id),
                                accepts_images: m.accepts_images,
                            })
                            .collect::<Vec<_>>();
                        let _ = sink.send(UiEvent::ClinePassCatalogLoaded {
                            models,
                            source: UiCatalogSource::Cache,
                        });
                        continue;
                    }
                    let sink = sink.clone();
                    cline_refresh.spawn(
                        async move {
                            let url = format!(
                                "{}models",
                                catalog_endpoint.trim_end_matches("chat/completions")
                            );
                            fetch_clinepass_catalog(&client, &url, &api_key).await
                        },
                        move |result| {
                            let live = match result {
                                Ok(entries) => entries
                                    .into_iter()
                                    .map(|entry| {
                                        let bundled = clinepass_model(&entry.id);
                                        OpenCodeModelView {
                                            reasoning_levels: clinepass_reasoning_levels(&entry.id),
                                            id: entry.id,
                                            name: entry.name,
                                            context_window_tokens: entry.context_window,
                                            max_output_tokens: bundled
                                                .map(|model| model.max_output_tokens as u64)
                                                .unwrap_or(131_072),
                                            accepts_images: bundled
                                                .map(|model| model.accepts_images)
                                                .unwrap_or(false),
                                        }
                                    })
                                    .collect::<Vec<_>>(),
                                Err(error) => {
                                    // Without a connected key the request is
                                    // expected to fail; that is not news.
                                    if authenticated {
                                        let _ = sink.send(live_catalog_unavailable(
                                            "ClinePass",
                                            provider_error_message(error),
                                        ));
                                    }
                                    Vec::new()
                                }
                            };
                            // G240: a 200 with a malformed/empty body must not wipe
                            // the group — fall back to the built-in catalog instead.
                            let (models, source) = if live.is_empty() {
                                (
                                    slim_core::provider::clinepass_models()
                                        .iter()
                                        .map(|m| OpenCodeModelView {
                                            id: m.id.to_owned(),
                                            name: m.name.to_owned(),
                                            context_window_tokens: m.context_window,
                                            max_output_tokens: m.max_output_tokens as u64,
                                            reasoning_levels: clinepass_reasoning_levels(m.id),
                                            accepts_images: m.accepts_images,
                                        })
                                        .collect::<Vec<_>>(),
                                    UiCatalogSource::Cache,
                                )
                            } else {
                                (live, UiCatalogSource::Live)
                            };
                            let _ = sink.send(UiEvent::ClinePassCatalogLoaded { models, source });
                        },
                    );
                }
                    LoginProvider::OpenDesign => {
                    if open_design_catalog.is_none() {
                        open_design_catalog = OpenDesignCatalog::production().ok();
                    }
                    let Some(catalog) = open_design_catalog.clone() else {
                        let _ = sink.send(UiEvent::Notification {
                            message: "Open Design catalog path is unavailable".into(),
                        });
                        continue;
                    };
                    let _ = sink.send(open_design_catalog_event(catalog.load_or_fallback()));
                    // The gateway lists models only to an authenticated key:
                    // the active request's, else the saved or environment one.
                    // A custom endpoint is another gateway: the key stays off
                    // the Open Design catalog.
                    if startup
                        .endpoint_override_for(ProviderKind::OpenDesign)
                        .is_some()
                    {
                        continue;
                    }
                    let api_key = match startup
                        .request
                        .as_ref()
                        .filter(|request| request.kind == ProviderKind::OpenDesign)
                    {
                        Some(request) => Some(request.api_key.clone()),
                        None => tokio::task::spawn_blocking(|| {
                            crate::auth::resolve_api_key(ProviderKind::OpenDesign)
                        })
                        .await
                        .ok()
                        .and_then(Result::ok)
                        .flatten(),
                    };
                    let Some(api_key) = api_key else {
                        continue;
                    };
                    let sink = sink.clone();
                    open_design_refresh.spawn(
                        async move { catalog.refresh(&api_key).await },
                        move |result| {
                            let _ = sink.send(match result {
                                Ok(snapshot) => open_design_catalog_event(snapshot),
                                Err(error) => live_catalog_unavailable(
                                    "Open Design",
                                    provider_error_message(error),
                                ),
                            });
                        },
                    );
                }
                    LoginProvider::Devin => {
                    if devin_catalog.is_none() {
                        devin_catalog = crate::devin_catalog::DevinCatalog::production().ok();
                    }
                    let Some(catalog) = devin_catalog.clone() else {
                        let _ = sink.send(UiEvent::Notification {
                            message: "Devin catalog path is unavailable".into(),
                        });
                        continue;
                    };
                    let _ = sink.send(devin_catalog_event(catalog.load_or_fallback()));
                    if startup
                        .endpoint_override_for(ProviderKind::Devin)
                        .is_some()
                    {
                        continue;
                    }
                    let api_key = match startup
                        .request
                        .as_ref()
                        .filter(|request| request.kind == ProviderKind::Devin)
                    {
                        Some(request) => Some(request.api_key.clone()),
                        None => tokio::task::spawn_blocking(|| {
                            crate::auth::resolve_api_key(ProviderKind::Devin)
                        })
                        .await
                        .ok()
                        .and_then(Result::ok)
                        .flatten(),
                    };
                    let Some(api_key) = api_key else {
                        continue;
                    };
                    let sink = sink.clone();
                    devin_refresh.spawn(
                        async move { catalog.refresh(&api_key).await },
                        move |result| {
                            let _ = sink.send(match result {
                                Ok(snapshot) => devin_catalog_event(snapshot),
                                Err(error) => live_catalog_unavailable(
                                    "Devin",
                                    provider_error_message(error),
                                ),
                            });
                        },
                    );
                }
                    LoginProvider::CommandCode => {
                    if command_code_catalog.is_none() {
                        command_code_catalog = CommandCodeCatalog::production().ok();
                    }
                    let Some(catalog) = command_code_catalog.clone() else {
                        let _ = sink.send(UiEvent::Notification {
                            message: "Command Code catalog path is unavailable".into(),
                        });
                        continue;
                    };
                    let _ = sink.send(command_code_catalog_event(catalog.load_or_fallback()));
                    let sink = sink.clone();
                    command_code_refresh.spawn(
                        async move { catalog.refresh().await },
                        move |result| {
                            let _ = sink.send(match result {
                                Ok(snapshot) => command_code_catalog_event(snapshot),
                                Err(error) => {
                                    let detail =
                                        crate::headless::provider_error_details(&error, false).2;
                                    live_catalog_unavailable("Command Code", detail)
                                }
                            });
                        },
                    );
                }
                    LoginProvider::AntigravityCli => {
                        if antigravity_catalog.is_none() {
                            antigravity_catalog =
                                crate::antigravity_catalog::AntigravityCatalog::production().ok();
                        }
                        let Some(catalog) = antigravity_catalog.clone() else {
                            let _ = sink.send(UiEvent::Notification {
                                message: "Antigravity catalog path is unavailable".into(),
                            });
                            continue;
                        };
                        let _ = sink.send(antigravity_catalog_event(catalog.load_or_fallback()));
                        let Some(cred) = resolve_antigravity_prewarm_credential().await else {
                            continue;
                        };
                        let sink = sink.clone();
                        antigravity_refresh.spawn(
                            async move { catalog.refresh(&cred).await },
                            move |result| {
                                let _ = sink.send(match result {
                                    Ok(snapshot) => antigravity_catalog_event(snapshot),
                                    Err(error) => live_catalog_unavailable(
                                        "Antigravity CLI",
                                        provider_error_message(error),
                                    ),
                                });
                            },
                        );
                    }
                    LoginProvider::QoderCli => {
                        if qoder_catalog.is_none() {
                            qoder_catalog = crate::qoder_catalog::QoderCatalog::production().ok();
                        }
                        let Some(catalog) = qoder_catalog.clone() else {
                            let _ = sink.send(UiEvent::Notification {
                                message: "Qoder catalog path is unavailable".into(),
                            });
                            continue;
                        };
                        let _ = sink.send(qoder_catalog_event(catalog.load_or_fallback()));
                        let Some(pat) = resolve_qoder_prewarm_pat().await else {
                            continue;
                        };
                        let sink = sink.clone();
                        qoder_refresh.spawn(
                            async move { catalog.refresh(pat.as_deref()).await },
                            move |result| {
                                let _ = sink.send(match result {
                                    Ok(snapshot) => qoder_catalog_event(snapshot),
                                    Err(error) => live_catalog_unavailable(
                                        "Qoder CLI",
                                        provider_error_message(error),
                                    ),
                                });
                            },
                        );
                    }
                    LoginProvider::GoogleVertex => {
                        let _ = sink.send(vertex_catalog_event());
                    }
                    LoginProvider::Anthropic | LoginProvider::Xai => {}
                },
                UiCommand::SetModel {
                    provider,
                    model,
                    effort,
                    fast,
                } => match provider {
                    LoginProvider::OpenCodeGo
                    | LoginProvider::OpenCodeZen
                    | LoginProvider::ClinePass
                    | LoginProvider::CommandCode
                    | LoginProvider::OpenDesign
                    | LoginProvider::Devin
                    | LoginProvider::GoogleVertex => {
                        switch_api_key_model(provider, &mut startup, &oauth, &sink, model, effort);
                    }
                    LoginProvider::AntigravityCli => {
                    if let Some(resolved_model) = switch_provider_model(
                        &ANTIGRAVITY_MODEL_SWITCH,
                        &mut startup,
                        &oauth,
                        &sink,
                        model,
                        effort,
                    )
                    .await
                    {
                        if let Some(request) = startup.request.as_ref() {
                            if let Ok(cred) =
                                slim_core::provider::AntigravityCliAdapter::credential_from_api_key(
                                    &request.api_key,
                                )
                            {
                                let prewarm_cwd = startup
                                    .options
                                    .workspace_root
                                    .clone()
                                    .or_else(|| std::env::current_dir().ok())
                                    .unwrap_or_else(std::env::temp_dir);
                                let session_key = startup
                                    .options
                                    .provider_session_id
                                    .clone()
                                    .or_else(|| {
                                        startup
                                            .resume_preflight
                                            .as_ref()
                                            .and_then(|p| p.header.as_ref())
                                            .map(|h| h.id.clone())
                                    });
                                slim_core::provider::prewarm_antigravity_host_with_tools(
                                    cred,
                                    prewarm_cwd,
                                    session_key,
                                    Some(resolved_model),
                                    Some(startup.effort.id().to_owned()),
                                    antigravity_prewarm_tools_for(
                                        startup.mode,
                                        startup.options.mcp.is_some(),
                                    ),
                                );
                            }
                        }
                    }
                }
                    LoginProvider::QoderCli => {
                    if let Some(resolved_model) = switch_provider_model(
                        &QODER_MODEL_SWITCH,
                        &mut startup,
                        &oauth,
                        &sink,
                        model,
                        effort,
                    )
                    .await
                    {
                        if let Some(request) = startup.request.as_ref() {
                            let session_key = startup
                                .options
                                .provider_session_id
                                .clone()
                                .or_else(|| {
                                    startup
                                        .resume_preflight
                                        .as_ref()
                                        .and_then(|p| p.header.as_ref())
                                        .map(|h| h.id.clone())
                                });
                            slim_core::provider::prewarm_qoder_host_with_tools(
                                Some(request.api_key.clone()),
                                session_key,
                                Some(resolved_model),
                                Some(startup.effort.id().to_owned()),
                                antigravity_prewarm_tools_for(
                                    startup.mode,
                                    startup.options.mcp.is_some(),
                                ),
                            );
                        }
                    }
                }
                    LoginProvider::Xai => {
                        let effort = effort.unwrap_or(startup.effort);
                        if !try_switch_oauth_model(
                            &XAI_MODEL_SWITCH,
                            &mut startup,
                            &oauth,
                            &sink,
                            &model,
                            Some(effort),
                        )
                        .await
                        {
                            switch_api_key_model(
                                LoginProvider::Xai,
                                &mut startup,
                                &oauth,
                                &sink,
                                model,
                                Some(effort),
                            );
                        }
                    }
                    LoginProvider::Anthropic => {
                        let effort = effort.unwrap_or(startup.effort);
                        let _ = switch_provider_model(
                            &ANTHROPIC_MODEL_SWITCH,
                            &mut startup,
                            &oauth,
                            &sink,
                            model,
                            Some(effort),
                        )
                        .await;
                    }
                    LoginProvider::OpenAiCodex => {
                        let effort = effort.unwrap_or(startup.effort);
                        let model = if model.trim().is_empty() {
                            crate::cli::resolve_provider_model(ProviderKind::OpenAiCodex, None)
                        } else {
                            model.trim().to_owned()
                        };
                        // A slug the bundled list does not know is the account
                        // catalog's: the effort ladder came from it too.
                        if slim_core::provider::codex_model(&model)
                            .is_some_and(|known| !known.reasoning_levels.contains(&effort.id()))
                        {
                            let _ = sink.send(UiEvent::Notification {
                                message: "Unsupported reasoning effort for this Codex model".into(),
                            });
                            continue;
                        }
                        let switching_provider = !startup
                            .request
                            .as_ref()
                            .is_some_and(|request| request.kind == ProviderKind::OpenAiCodex);
                        if switching_provider {
                            let provider = OAuthProvider::OpenAiCodex;
                            let credential = match oauth.credential(provider) {
                                Ok(Some(credential)) => credential,
                                Ok(None) => {
                                    let _ = sink.send(UiEvent::Notification {
                                        message: "OpenAI Codex login is not saved. Use /login.".into(),
                                    });
                                    continue;
                                }
                                Err(error) => {
                                    let _ = sink.send(UiEvent::Notification {
                                        message: format!("Authentication: {error}"),
                                    });
                                    continue;
                                }
                            };
                            let credential = match oauth.fresh_credential(provider, credential).await {
                                Ok(fresh) => {
                                    if let Some(message) = fresh.persistence_warning {
                                        let _ = sink.send(UiEvent::Notification { message });
                                    }
                                    fresh.credential
                                }
                                Err(error) => {
                                    let _ = sink.send(UiEvent::Notification {
                                        message: format!("Authentication: {error}"),
                                    });
                                    continue;
                                }
                            };
                            let request = match oauth_request(
                                provider,
                                &credential,
                                startup.mode,
                                startup.endpoint_override_for(ProviderKind::OpenAiCodex),
                                Some(&model),
                                startup.timeout,
                            ) {
                                Ok(request) => request,
                                Err(error) => {
                                    let _ = sink.send(UiEvent::Notification {
                                        message: error.to_string(),
                                    });
                                    continue;
                                }
                            };
                            if let Err(error) = oauth.activate(provider, &credential) {
                                let _ = sink.send(UiEvent::Notification {
                                    message: format!("Authentication: {error}"),
                                });
                                continue;
                            }
                            let connect = slim_core::provider::ProviderTimeouts::production(startup.timeout).connect;
                            slim_core::provider::prewarm_connection(&request.endpoint, connect);
                            startup.bind_or_clear_endpoint_override(ProviderKind::OpenAiCodex);
                            startup.request = Some(request);
                            startup.oauth_session = Some((provider, credential));
                            let _ = sink.send(UiEvent::AuthStateChanged {
                                provider: Some(LoginProvider::OpenAiCodex),
                                authenticated: true,
                            });
                            let _ = sink.send(UiEvent::Notification {
                                message: "Connected: OpenAI Codex".into(),
                            });
                        }
                        startup.model_override = Some(model.clone());
                        startup.effort = effort;
                        startup.options.reasoning_effort = Some(effort.id().into());
                        startup.options.context_window_tokens = None;
                        if let Some(request) = startup.request.as_mut() {
                            request.model.clone_from(&model);
                        }
                        startup.options.codex_fast = fast;
                        if let Some(factory) = &startup.subagent_factory {
                            factory.set_codex_fast(fast);
                        }
                        let _ = sink.send(UiEvent::Notification {
                            message: "Modelo aplicado nesta sessão · /model --default para salvar o padrão".into(),
                        });
                        let _ = sink.send(UiEvent::CodexSpeedChanged { fast });
                        let _ = sink.send(UiEvent::ModelChanged { model });
                        let _ = sink.send(UiEvent::EffortChanged { effort });
                    }
                },
                UiCommand::SetThinkingDisplay { show } => {
                    startup.options.thinking_display = Some(if show {
                        slim_core::provider::ThinkingDisplay::Summarized
                    } else {
                        slim_core::provider::ThinkingDisplay::Omitted
                    });
                }
                UiCommand::SetAnthropicFast { fast } => {
                    startup.options.anthropic_fast = fast;
                    if let Some(factory) = &startup.subagent_factory {
                        factory.set_anthropic_fast(fast);
                    }
                }
                UiCommand::PersistJobs => {
                    if let Err(message) = persist_job_metadata(&mut startup).await {
                        sink.send(UiEvent::Notification { message });
                    }
                    job_persist_at = startup
                        .options
                        .shell_jobs
                        .as_ref()
                        .is_some_and(|jobs| jobs.is_dirty())
                        .then(|| tokio::time::Instant::now() + Duration::from_secs(1));
                }
                UiCommand::Logout => {
                    if let Some(jobs) = &startup.options.shell_jobs {
                        if jobs.running() { sink.send(UiEvent::Notification { message: format!("Encerrando {} job(s) antes do logout", jobs.running_count()) }); }
                        jobs.reset().await;
                        sink.send(UiEvent::JobsChanged { jobs: Vec::new() });
                    }
                    if let Err(message) = persist_job_metadata(&mut startup).await { sink.send(UiEvent::Notification { message }); }
                    if let Some((provider, _)) = startup.oauth_session.take() {
                        match oauth.logout(provider) {
                            Ok(()) => {
                                startup.request = None;
                                let _ = sink.send(UiEvent::AuthStateChanged {
                                    provider: None,
                                    authenticated: false,
                                });
                            }
                            Err(error) => {
                                let _ = sink.send(UiEvent::RunFailed {
                                    run_id: None,
                                    message: error.to_string(),
                                });
                            }
                        }
                    } else if let Some(spec) = startup
                        .request
                        .as_ref()
                        .and_then(|request| api_key_spec_for_kind(request.kind))
                    {
                        logout_api_key_provider(spec, &mut startup, &sink).await;
                    } else {
                        let _ = sink.send(UiEvent::Notification {
                            message: "No provider session is active".into(),
                        });
                    }
                }
                UiCommand::RetryProvider => {
                    let _ = sink.send(UiEvent::Notification {
                        message: "Nenhuma falha de conexão está aguardando /retry".into(),
                    });
                }
                UiCommand::SaveModelDefault => {
                    if let Some(request) = startup.request.as_ref() {
                        persist_model(&sink, &request.model, startup.effort.id(),
                            (request.kind == ProviderKind::OpenAiCodex).then_some(startup.options.codex_fast));
                    } else {
                        let _ = sink.send(UiEvent::Notification {
                            message: "Selecione um modelo antes de salvar o padrão".into(),
                        });
                    }
                }
                UiCommand::Steer(text) => {
                    // No run is active: a steer becomes an ordinary queued
                    // prompt, which the next run boundary drains normally.
                    let _ = sink.send(UiEvent::QueuedUserAdded { text, position: 0 });
                }
                UiCommand::SendPrompt(prompt) if !prompt.trim().is_empty() => {
                    if let Err(message) = await_queue_durable(startup.queue_bridge.clone()).await {
                        let _ = sink.send(UiEvent::RestoreDraft {
                            text: prompt.clone(),
                        });
                        let _ = sink.send(UiEvent::RunFailed {
                            run_id: None,
                            message,
                        });
                        continue;
                    }
                    let skill_instructions = match startup.options.workspace_root.clone() {
                        Some(workspace_root) => {
                            let known_skills = skill_memo.names(Some(workspace_root.clone()));
                            match resolve_slash_skill_command(
                                &workspace_root,
                                &prompt,
                                &known_skills,
                            ) {
                                Ok(Some(SlashSkillCommand::Selected { name })) => {
                                    let _ = sink.send(UiEvent::RestoreDraft {
                                        text: format!("/{name} "),
                                    });
                                    let _ = sink.send(UiEvent::Notification {
                                        message: format!(
                                            "Skill /{name} selected. Add a task and send."
                                        ),
                                    });
                                    continue;
                                }
                                Ok(Some(SlashSkillCommand::Invoke { name, body, source })) => {
                                    Some(SkillInstructions { name, body, source })
                                }
                                Ok(None) => None,
                                Err(message) => {
                                    let _ = sink.send(UiEvent::RestoreDraft {
                                        text: prompt.clone(),
                                    });
                                    let _ = sink.send(UiEvent::RunFailed {
                                        run_id: None,
                                        message,
                                    });
                                    continue;
                                }
                            }
                        }
                        None => None,
                    };
                    if let Some((provider, credential)) = startup.oauth_session.take() {
                        let _ = sink.send(UiEvent::ActivityChanged {
                            label: "Checking authentication".into(),
                        });
                        match oauth.fresh_credential(provider, credential.clone()).await {
                            Ok(fresh) => {
                                if let Some(message) = fresh.persistence_warning {
                                    let _ = sink.send(UiEvent::Notification { message });
                                }
                                let credential = fresh.credential;
                                match oauth_request(
                                    provider,
                                    &credential,
                                    startup.mode,
                                    startup.endpoint_override_for(provider_kind_for_oauth(provider)),
                                    startup.model_override.as_deref(),
                                    startup.timeout,
                                ) {
                                    Ok(request) => startup.request = Some(request),
                                    Err(error) => {
                                        startup.oauth_session = Some((provider, credential));
                                        let _ = sink.send(UiEvent::RestoreDraft {
                                            text: prompt.clone(),
                                        });
                                        let _ = sink.send(UiEvent::RunFailed {
                                            run_id: None,
                                            message: error.to_string(),
                                        });
                                        continue;
                                    }
                                }
                                startup.oauth_session = Some((provider, credential));
                            }
                            Err(error) => {
                                startup.oauth_session = Some((provider, credential));
                                let _ = sink.send(UiEvent::RestoreDraft {
                                    text: prompt.clone(),
                                });
                                let _ = sink.send(UiEvent::RunFailed {
                                    run_id: None,
                                    message: error.to_string(),
                                });
                                continue;
                            }
                        }
                    }
                    let Some(request) = startup.request.as_ref() else {
                        let _ = sink.send(UiEvent::RestoreDraft {
                            text: prompt.clone(),
                        });
                        let _ = sink.send(UiEvent::Notification {
                            message: "No provider connected. Use /login.".into(),
                        });
                        continue;
                    };
                    if !startup.image_labels.is_empty() {
                        if let Some(message) = image_model_error(Some(request)) {
                            let _ = sink.send(UiEvent::RestoreDraft {
                                text: prompt.clone(),
                            });
                            let _ = sink.send(UiEvent::RunFailed {
                                run_id: None,
                                message,
                            });
                            continue;
                        }
                    }
                    match create_tui_session_with_queue(&mut startup, Some(prompt.clone())).await {
                        Ok(Some((session_id, cwd))) => {
                            let skill_names =
                                skill_memo.names(startup.options.workspace_root.clone());
                            let _ = sink.send(UiEvent::SessionSnapshot {
                                session_id: slim_tui::api::SessionId(session_id.into()),
                                cwd,
                                skill_names,
                            });
                            announce_session_title(&mut startup, &sink);
                        }
                        Ok(None) => {}
                        Err(message) => {
                            let _ = sink.send(UiEvent::RestoreDraft {
                                text: prompt.clone(),
                            });
                            let _ = sink.send(UiEvent::RunFailed {
                                run_id: None,
                                message,
                            });
                            continue;
                        }
                    }
                    let request = startup
                        .request
                        .as_mut()
                        .expect("provider checked before session creation");
                    request.prompt.clone_from(&prompt);
                    let Some(run_id) = take_run_id(&mut next_run_id) else {
                        let _ = sink.send(UiEvent::FatalError {
                            run_id: None,
                            message: "TUI run identity exhausted".into(),
                        });
                        continue;
                    };
                    let tool_budget = match (
                        resolve_max_mutating_tool_calls(&startup.options),
                        resolve_max_read_tool_calls(&startup.options),
                        resolve_max_turns(&startup.options),
                    ) {
                        (Ok(max_mutating), Ok(max_read), Ok(max_turns)) => {
                            (max_mutating, max_read, max_turns)
                        }
                        (Err(error), _, _) | (_, Err(error), _) | (_, _, Err(error)) => {
                            let _ = sink.send(UiEvent::RunFailed {
                                run_id: None,
                                message: provider_error_message(error),
                            });
                            continue;
                        }
                    };
                    let _ = sink.send(UiEvent::run_started_with_budget(
                        run_id,
                        tool_budget.0,
                        tool_budget.1,
                        tool_budget.2,
                    ));
                    let mut display_prompt = redact_for_ui(&prompt, &request.api_key);
                    if !startup.image_labels.is_empty() {
                        display_prompt.push_str("\n\n");
                        for label in &startup.image_labels {
                            display_prompt.push_str(&format!("[image · {label}]\n"));
                        }
                        display_prompt.pop();
                    }
                    let _ = sink.send(UiEvent::UserMessageAdded { text: display_prompt });
                    let request_snapshot = request.clone();
                    sync_turn_routing_options(
                        &mut startup.options,
                        startup.resume_path.as_deref(),
                        &request_snapshot,
                    );
                    let run_options = startup.options.clone();
                    let resume_preflight = if startup.options.shell_jobs.as_ref().is_some_and(|j| j.is_dirty()) { startup.resume_preflight = None; None } else { startup.resume_preflight.take() };
                    let initial_skill_names =
                        Some(skill_memo.names(startup.options.workspace_root.clone()));
                    match start_active_run(
                        run_id,
                        None,
                        ActiveRunLaunch {
                            request: request_snapshot,
                            options: run_options,
                            skill_instructions,
                            initial_skill_names,
                        },
                        startup.resume_path.clone(),
                        resume_preflight,
                        sink.clone(),
                        content_store.clone(),
                    ) {
                        Ok(run) => {
                            last_esc_at = None;
                            startup.options.content_blocks.clear();
                            startup.image_labels.clear();
                            let _ = sink.send(UiEvent::AttachmentsChanged { labels: Vec::new() });
                            active = Some(run);
                        }
                        Err(message) => {
                            let _ = sink.send(UiEvent::RestoreDraft {
                                text: prompt.clone(),
                            });
                            let _ = sink.send(UiEvent::RunFailed {
                                run_id: Some(run_id),
                                message,
                            });
                        }
                    }
                }
                UiCommand::SendPrompt(_) => {
                    let _ = sink.send(UiEvent::Notification {
                        message: "prompt cannot be empty".into(),
                    });
                }
                UiCommand::AttachImage(path) => {
                    if let Some(message) = image_model_error(startup.request.as_ref()) {
                        let _ = sink.send(UiEvent::Notification { message });
                        continue;
                    }
                    if startup.image_labels.len() >= 8 {
                        let _ = sink.send(UiEvent::Notification {
                            message: "Image limit reached (8)".into(),
                        });
                        continue;
                    }
                    match load_local_images(std::slice::from_ref(&path)) {
                        Ok(mut blocks) => {
                            startup.options.content_blocks.append(&mut blocks);
                            let label = Path::new(&path)
                                .file_name()
                                .and_then(|name| name.to_str())
                                .unwrap_or(&path)
                                .to_owned();
                            startup.image_labels.push(label);
                            let _ = sink.send(UiEvent::AttachmentsChanged {
                                labels: startup.image_labels.clone(),
                            });
                        }
                        Err(error) => {
                            let _ = sink.send(UiEvent::Notification {
                                message: format!("image: {error}"),
                            });
                        }
                    }
                }
                UiCommand::Compact { instructions } => {
                    // If a speculative pre-compaction is already in flight and
                    // no custom focus instructions were supplied, wait briefly
                    // for it to land so /compact applies its result in < 5 ms.
                    if instructions.trim().is_empty() {
                        if let Some(mut job) = speculative_job.take() {
                            let _ = tokio::time::timeout(
                                Duration::from_secs(10),
                                &mut job.task,
                            )
                            .await;
                            adopt_speculative_preflight_from_slot(&mut startup, &job.updated_preflight);
                            if !job.task.is_finished() {
                                let mut pending = Some(job);
                                cancel_and_adopt_speculative(&mut startup, &mut pending).await;
                            }
                        }
                    }
                    // Pi's /compact ignores `[compaction] enabled`, which gates
                    // only the automatic triggers.
                    let handle = startup.options.compaction.clone();
                    let policy = handle
                        .as_ref()
                        .map(slim_core::context::CompactionHandle::policy)
                        .unwrap_or_default();
                    let history = &startup.options.history;
                    let usage_source = startup.request.as_ref().map(|request| {
                        format!(
                            "{}/{}",
                            slim_core::provider::provider_kind_name(request.kind),
                            request.model
                        )
                    });
                    let anchor = handle
                        .as_ref()
                        .and_then(|handle| handle.usage_anchor(usage_source.as_deref(), history));
                    let usage = slim_core::context::ContextUsage {
                        fixed_tokens: if anchor.is_some() {
                            0
                        } else {
                            estimated_fixed_context_tokens(&startup)
                        },
                        anchor,
                    };
                    let window = startup
                        .request
                        .as_ref()
                        .and_then(|request| {
                            crate::headless::context_window_for_request(
                                request,
                                startup.options.context_window_tokens,
                            )
                        })
                        .unwrap_or(0);
                    let effective_settings = policy.effective_settings_for_window(window);
                    // Pi: a history that ends with the compaction is "Already
                    // compacted". Slim puts the summary first, so that is a
                    // history with nothing appended since the last compaction.
                    let already_compacted = history.last().is_some_and(|message| {
                        slim_core::context::compaction_summary_text(message).is_some()
                    }) || handle
                        .as_ref()
                        .is_some_and(|handle| handle.is_already_compacted(history));
                    if already_compacted
                        || slim_core::context::prepare_compaction(
                            history,
                            &effective_settings,
                            usage,
                        )
                        .is_none()
                    {
                        let _ = sink.send(UiEvent::Notification {
                            message: if already_compacted {
                                "Already compacted"
                            } else {
                                "Nothing to compact (session too small)"
                            }
                            .into(),
                        });
                    } else {
                        start_idle_compaction(
                            instructions,
                            &mut startup,
                            &oauth,
                            &sink,
                            content_store.clone(),
                            &mut next_run_id,
                            &mut active,
                        )
                        .await;
                    }
                }
                UiCommand::AnswerInput { request_id, .. }
                | UiCommand::AnswerQuestion { request_id, .. }
                | UiCommand::Approve { request_id }
                | UiCommand::Reject { request_id } => {
                    reject_unbound_interaction(&sink, request_id);
                }
                UiCommand::SetMode(mode) => {
                    apply_mode_change(&mut startup, &sink, mode);
                }
                UiCommand::McpWatch { on } => {
                    mcp_watch = on;
                }
                UiCommand::McpRefresh => match reload_mcp(&mut startup, &mut mcp_manager).await {
                    Ok(_) => {
                        mcp_seen_revision.store(
                            mcp_manager.as_ref().map_or(0, |manager| manager.revision()),
                            Ordering::Relaxed,
                        );
                        let _ = sink.send(UiEvent::McpServersChanged {
                            servers: mcp_manager
                                .as_ref()
                                .map(|manager| mcp_server_views(manager))
                                .unwrap_or_default(),
                        });
                    }
                    Err(error) => {
                        let _ = sink.send(UiEvent::Notification {
                            message: format!("configuração: {error}"),
                        });
                    }
                },
                UiCommand::McpTest { name } => {
                    spawn_mcp_op(
                        &mcp_manager,
                        &mcp_inflight,
                        &mcp_seen_revision,
                        &sink,
                        name,
                        |manager, name| async move {
                            let tools = manager.test(&name).await?;
                            Ok(match mcp_manage::prime_resources(&manager, &name).await {
                                Some(resources) => {
                                    format!("ok — {tools} ferramenta(s), {resources} recurso(s)")
                                }
                                None => format!("ok — {tools} ferramenta(s)"),
                            })
                        },
                    );
                }
                UiCommand::McpReconnect { name } => {
                    spawn_mcp_op(
                        &mcp_manager,
                        &mcp_inflight,
                        &mcp_seen_revision,
                        &sink,
                        name,
                        |manager, name| async move {
                            manager.reconnect(&name).await?;
                            let _ = mcp_manage::prime_resources(&manager, &name).await;
                            Ok("reconectado".to_owned())
                        },
                    );
                }
                UiCommand::McpDisconnect { name } => {
                    spawn_mcp_op(
                        &mcp_manager,
                        &mcp_inflight,
                        &mcp_seen_revision,
                        &sink,
                        name,
                        |manager, name| async move {
                            manager
                                .disconnect(&name)
                                .await
                                .map(|()| "desconectado".to_owned())
                        },
                    );
                }
                UiCommand::McpRemove { name } => {
                    let workspace = mcp_workspace(&startup);
                    match crate::config::remove_mcp_server(&workspace, &name) {
                        Ok(edited) => {
                            let mut still_defined = false;
                            if mcp_manager.is_some() {
                                // Reconcile against the reloaded config: the
                                // server may survive in another layer, and a
                                // blind remove would kill it anyway.
                                still_defined = match reload_mcp(&mut startup, &mut mcp_manager).await {
                                    Ok(load) => load.specs.contains_key(&name),
                                    Err(_) => {
                                        if let Some(manager) = mcp_manager.as_ref() {
                                            manager.remove(&name);
                                        }
                                        false
                                    }
                                };
                                if let Some(manager) = mcp_manager.as_ref() {
                                    mcp_seen_revision
                                        .store(manager.revision(), Ordering::Relaxed);
                                    let _ = sink.send(UiEvent::McpServersChanged {
                                        servers: mcp_server_views(manager),
                                    });
                                }
                            }
                            let message = match edited {
                                Some(path) => {
                                    if still_defined {
                                        format!(
                                            "mcp {name}: removido de {} (ainda definido em outra camada)",
                                            path.display()
                                        )
                                    } else {
                                        format!("mcp {name}: removido de {}", path.display())
                                    }
                                }
                                None => format!("mcp {name}: não está no slim.toml"),
                            };
                            let _ = sink.send(UiEvent::Notification { message });
                        }
                        Err(error) => {
                            let _ = sink.send(UiEvent::Notification {
                                message: format!("mcp remove {name}: {error}"),
                            });
                        }
                    }
                }
                UiCommand::McpAdd {
                    name,
                    command,
                    args,
                    url,
                    global,
                } => {
                    let workspace = mcp_workspace(&startup);
                    let file = crate::config::FileMcpServerConfig {
                        command,
                        args: if args.is_empty() { None } else { Some(args) },
                        url,
                        ..crate::config::FileMcpServerConfig::default()
                    };
                    let server = crate::config::McpServerConfig {
                        command: file.command.clone(),
                        args: file.args.clone().unwrap_or_default(),
                        url: file.url.clone(),
                        ..crate::config::McpServerConfig::default()
                    };
                    // Validate against the servers already configured so a
                    // name that collides with another (- versus _) is refused
                    // before it can make the whole config unloadable.
                    let mut check = crate::config::McpConfig {
                        servers: crate::config::load_layered_for(&workspace)
                            .map(|layered| layered.mcp.servers)
                            .unwrap_or_default(),
                        ..crate::config::McpConfig::default()
                    };
                    check.servers.insert(name.clone(), server);
                    let path = if global {
                        crate::config::global_config_path()
                    } else {
                        Some(crate::config::project_config_path(&workspace))
                    };
                    let result = check
                        .validate()
                        .and_then(|()| {
                            path.clone()
                                .ok_or_else(|| "global config path unavailable".to_owned())
                        })
                        .and_then(|path| {
                            crate::config::upsert_mcp_server_to(&path, &name, &file)
                                .map(|()| path)
                        });
                    match result {
                        Ok(path) => {
                            // Reconcile from the merged config so the live
                            // entry matches what the next load sees (other
                            // layers may contribute env/headers/etc).
                            let mut notice = format!("mcp {name}: salvo em {}", path.display());
                            match reload_mcp(&mut startup, &mut mcp_manager).await {
                                Ok(load) => {
                                    if load.untrusted.contains(&name) {
                                        notice.push_str(
                                            " (projeto sem confiança: /mcp trust para iniciar)",
                                        );
                                    }
                                }
                                Err(error) => {
                                    notice = format!(
                                        "mcp {name}: salvo, mas recarregar a configuração falhou: {error}"
                                    );
                                }
                            }
                            if let Some(manager) = mcp_manager.as_ref() {
                                mcp_seen_revision.store(manager.revision(), Ordering::Relaxed);
                                let _ = sink.send(UiEvent::McpServersChanged {
                                    servers: mcp_server_views(manager),
                                });
                            }
                            let _ = sink.send(UiEvent::Notification { message: notice });
                        }
                        Err(error) => {
                            let _ = sink.send(UiEvent::Notification {
                                message: format!("mcp add {name}: {error}"),
                            });
                        }
                    }
                }
                UiCommand::McpTrust { trust, name } => {
                    mcp_manage::set_trust(
                        &mut startup,
                        &mut mcp_manager,
                        &mcp_seen_revision,
                        &sink,
                        trust,
                        name.as_deref(),
                    )
                    .await;
                }
                UiCommand::McpEnable { name, enabled } => {
                    mcp_manage::set_enabled(
                        &mut startup,
                        &mut mcp_manager,
                        &mcp_seen_revision,
                        &sink,
                        &name,
                        enabled,
                    )
                    .await;
                }
                UiCommand::McpLoginCancel { name } => {
                    mcp_login::cancel_login(&mcp_logins, &name);
                }
                UiCommand::McpLogin { name, redirect_url } => {
                    mcp_login::start_login(
                        &mcp_manager,
                        &mcp_logins,
                        &mcp_seen_revision,
                        &sink,
                        oauth.browser(),
                        name,
                        redirect_url,
                    );
                }
                UiCommand::McpLogout { name } => {
                    mcp_login::start_logout(
                        &mcp_manager,
                        &mcp_logins,
                        &mcp_seen_revision,
                        &sink,
                        name,
                    );
                }
                UiCommand::CancelRun => {
                    if let Some(run) = user_shell.as_ref() {
                        run.cancellation.cancel();
                    }
                }
                UiCommand::RunUserShell {
                    request_id,
                    command,
                } => {
                    if user_shell.as_ref().is_some_and(UserShellRun::is_running) {
                        reject_user_shell(&sink, request_id, "Já há um comando com ! rodando");
                    } else {
                        match start_user_shell(
                            request_id,
                            command,
                            &startup,
                            &sink,
                            &user_shell_context,
                        ) {
                            Ok(run) => user_shell = Some(run),
                            Err(message) => reject_user_shell(&sink, request_id, &message),
                        }
                    }
                }
                UiCommand::Shutdown => {
                    if let Some(run) = user_shell.as_ref() {
                        run.cancellation.cancel();
                    }
                    let _ = sink.send(UiEvent::Shutdown);
                    break;
                }
                UiCommand::JobsRefresh | UiCommand::JobOutput { .. } | UiCommand::JobControl { .. } | UiCommand::RunBackgroundShell { .. } => {
                    sink.send(UiEvent::Notification { message: "Estado de jobs indisponível nesta sessão".into() });
                }
                UiCommand::SubagentPause { .. } | UiCommand::SubagentResume { .. } | UiCommand::SubagentMessage { .. } | UiCommand::SubagentCancel { .. } => {
                    sink.send(UiEvent::Notification { message: "Subagentes indisponíveis nesta sessão".into() });
                }
                UiCommand::SetSubagentDefault { .. } => {}
                UiCommand::RequestContentPage {
                    handle,
                    request_id,
                    cursor,
                } => serve_content_page(&content_store, &sink, handle, request_id, cursor),
                UiCommand::RequestContentHeadTail {
                    handle,
                    request_id,
                    max_bytes,
                } => serve_content_head_tail(&content_store, &sink, handle, request_id, max_bytes),
                UiCommand::CacheKeepAlive => {
                    if let Some((provider, credential)) = startup.oauth_session.take() {
                        match oauth.fresh_credential(provider, credential.clone()).await {
                            Ok(fresh) => {
                                if let Some(req) = startup.request.as_mut() {
                                    req.api_key = fresh.credential.access.clone();
                                    if let Some(account) = fresh.credential.account_id.clone() {
                                        req.account_id = Some(account);
                                    }
                                }
                                startup.oauth_session = Some((provider, fresh.credential));
                            }
                            Err(_) => {
                                startup.oauth_session = Some((provider, credential));
                            }
                        }
                    }
                    if let Some(req) = startup.request.clone() {
                        let mut opts = startup.options.clone();
                        if opts.history.is_empty() {
                            if let Some(preflight) = startup.resume_preflight.as_ref() {
                                opts.history = slim_core::session::provider_messages_from_records(&preflight.records).unwrap_or_default();
                            } else if let Some(path) = startup.resume_path.as_deref() {
                                if let Ok(preflight) = slim_core::session::preflight_session(path) {
                                    opts.history = slim_core::session::provider_messages_from_records(&preflight.records).unwrap_or_default();
                                }
                            }
                        }
                        if !opts.history.is_empty() {
                            let sink = sink.clone();
                            tokio::spawn(async move {
                                // A renovação só leu o cache se quase nada foi regravado.
                                if let Ok((read, write)) = crate::headless::run_keep_alive_ping_with_options(req, opts).await {
                                    if write > read {
                                        sink.send(UiEvent::Notification { message: format!("Cache de prompt não renovado: {write} tokens regravados") });
                                    }
                                }
                            });
                        }
                    }
                }
                UiCommand::RequestWorkspaceFiles { request_id } => serve_workspace_files(
                    startup.options.workspace_root.clone(),
                    &sink,
                    request_id,
                ),
            }
        }
        if let Some(subagents) = subagents.as_ref() {
            subagents.cancel_all();
        }
        jobs.shutdown().await;
        if let Err(message) = persist_job_metadata(&mut startup).await { sink.send(UiEvent::Notification { message }); }
        mcp_login::cancel_all(&mcp_logins);
        if let Some(manager) = mcp_manager.as_ref() {
            if !startup.options.shared_mcp_external || manager.has_shared_parent() {
                manager.disconnect_all().await;
            }
        }
        slim_core::provider::shutdown_antigravity_cli_pool().await;
        slim_core::provider::shutdown_qoder_cli_pool_async().await;
        let _ = oauth_warning_stop.send(true);
        let _ = oauth_warning_forwarder.await;
        oauth.shutdown().await
    });
    let _ = forwarder.join();
    warnings
}

/// Scrubs text headed for UI surfaces: the CLI-side redactor plus every
/// configured MCP env/header value (a stderr tail can echo them).
fn redact_mcp_text(manager: &McpManager, input: &str) -> String {
    crate::auth::redact_with_secrets(input, &manager.sensitive_values())
}

fn mcp_workspace(startup: &TuiStartup) -> PathBuf {
    startup
        .options
        .workspace_root
        .clone()
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Reloads layered MCP config (project layer from the workspace, trust
/// decision applied) into the live manager, creating it when the first server
/// appears. Returns the load so callers can report what did not start.
async fn reload_mcp(
    startup: &mut TuiStartup,
    mcp_manager: &mut Option<Arc<McpManager>>,
) -> Result<crate::mcp::McpLoad, String> {
    let cwd = mcp_workspace(startup);
    let load = crate::mcp::load_mcp_async(
        cwd.clone(),
        startup.options.trust_project,
        startup.options.host_mcp_config.clone(),
    )
    .await?;
    match mcp_manager.as_ref() {
        Some(manager) => {
            manager.reconcile(load.specs.clone());
            for extra in &startup.options.extra_mcp_connections {
                manager.insert_connection(
                    extra.spec.clone(),
                    Arc::clone(&extra.connection),
                    extra.tools.clone(),
                );
            }
            manager.set_startup_wait(load.startup_wait);
            // New or newly trusted servers connect like those at session start.
            manager.start_background_connect();
        }
        None => {
            let manager = crate::mcp::build_mcp_manager(&load, &cwd).or_else(|| {
                (!startup.options.extra_mcp_connections.is_empty())
                    .then(|| crate::mcp::build_empty_mcp_manager(&cwd))
            });
            if let Some(manager) = manager {
                for extra in &startup.options.extra_mcp_connections {
                    manager.insert_connection(
                        extra.spec.clone(),
                        Arc::clone(&extra.connection),
                        extra.tools.clone(),
                    );
                }
                manager.start_background_connect();
                startup.options.mcp = Some(McpHandle::new(manager.clone()));
                *mcp_manager = Some(manager);
            }
        }
    }
    Ok(load)
}

/// Maps manager state to the UI view: target/error lines are bounded,
/// redacted, and never carry header or env values.
fn mcp_server_views(manager: &McpManager) -> Vec<McpServerView> {
    manager
        .statuses()
        .into_iter()
        .map(|info| {
            let counts = manager.cached_resource_counts(&info.name);
            let (status, tools, error) = match &info.status {
                McpServerStatus::Disabled => (McpStatusView::Disabled, None, None),
                McpServerStatus::Disconnected => (McpStatusView::Disconnected, None, None),
                McpServerStatus::Connecting => (McpStatusView::Connecting, None, None),
                McpServerStatus::Untrusted => (McpStatusView::Untrusted, None, None),
                McpServerStatus::NeedsAuth { reason } => {
                    let first = reason.lines().next().unwrap_or("");
                    (
                        McpStatusView::NeedsAuth,
                        None,
                        Some(redact_mcp_text(manager, first)),
                    )
                }
                McpServerStatus::Ready { tools } => (McpStatusView::Ready, Some(tools.len()), None),
                McpServerStatus::Failed { error } => {
                    let first = error.lines().next().unwrap_or("");
                    let first = if first.chars().count() > 160 {
                        format!("{}…", first.chars().take(160).collect::<String>())
                    } else {
                        first.to_owned()
                    };
                    (
                        McpStatusView::Failed,
                        None,
                        Some(redact_mcp_text(manager, &first)),
                    )
                }
            };
            McpServerView {
                name: info.name,
                transport: info.transport,
                target: info.target,
                status,
                tools,
                resources: counts.resources,
                resource_templates: counts.templates,
                exposure: info.exposure.as_str(),
                error,
            }
        })
        .collect()
}

/// Runs a `/mcp` action off the UI lane: one in-flight op per server, a
/// notification with the outcome, then a fresh status snapshot.
fn spawn_mcp_op<F, Fut>(
    mcp_manager: &Option<Arc<McpManager>>,
    mcp_inflight: &Arc<Mutex<HashSet<String>>>,
    mcp_seen_revision: &Arc<AtomicU64>,
    sink: &EventSink,
    name: String,
    op: F,
) where
    F: FnOnce(Arc<McpManager>, String) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<String, slim_core::mcp::McpError>> + Send,
{
    let Some(manager) = mcp_manager.clone() else {
        let _ = sink.send(UiEvent::Notification {
            message: "Nenhum servidor MCP configurado".into(),
        });
        return;
    };
    {
        let mut guard = mcp_inflight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !guard.insert(name.clone()) {
            return;
        }
    }
    let inflight = Arc::clone(mcp_inflight);
    let seen_revision = Arc::clone(mcp_seen_revision);
    let sink = sink.clone();
    tokio::spawn(async move {
        let result = op(manager.clone(), name.clone()).await;
        inflight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&name);
        // Bound and redact: op errors can embed server-controlled stderr or
        // remote strings that may echo configured env/header secrets.
        let detail = match &result {
            Ok(summary) => summary.chars().take(160).collect::<String>(),
            Err(error) => error.to_string(),
        };
        let detail = redact_mcp_text(&manager, &detail);
        let _ = sink.send(UiEvent::Notification {
            message: format!("mcp {name}: {detail}"),
        });
        seen_revision.store(manager.revision(), Ordering::Relaxed);
        let _ = sink.send(UiEvent::McpServersChanged {
            servers: mcp_server_views(&manager),
        });
    });
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PendingDeliveryStep {
    Complete,
    Pending,
    Shutdown,
    Disconnected,
}

fn advance_pending_delivery(
    run: &mut PendingRun,
    commands: &mut tokio::sync::mpsc::UnboundedReceiver<UiCommand>,
    sink: &EventSink,
    mcp_watch: &mut bool,
    mcp_manager: &Option<Arc<McpManager>>,
    mcp_logins: &mcp_login::McpLogins,
    startup: Option<&TuiStartup>,
) -> PendingDeliveryStep {
    loop {
        let Some(event) = run.delivery.pop_front() else {
            return PendingDeliveryStep::Complete;
        };
        match sink.try_send(event) {
            Ok(()) => continue,
            Err(mpsc::TrySendError::Full(event)) => {
                run.delivery.push_front(event);
                if service_pending_command(
                    run,
                    commands,
                    sink,
                    mcp_watch,
                    mcp_manager,
                    mcp_logins,
                    startup,
                ) {
                    return PendingDeliveryStep::Shutdown;
                }
                if run.cancel_requested {
                    if let Some(index) = run.delivery.iter().rposition(UiEvent::is_run_terminal) {
                        let terminal = run.delivery.remove(index).expect("terminal index");
                        sink.send_control(terminal);
                    }
                    for acknowledgement in std::mem::take(&mut run.delivery)
                        .into_iter()
                        .filter(|event| matches!(event, UiEvent::InteractionAcknowledged { .. }))
                    {
                        sink.send_control(acknowledgement);
                    }
                    return PendingDeliveryStep::Complete;
                }
                return PendingDeliveryStep::Pending;
            }
            Err(mpsc::TrySendError::Disconnected(_)) => return PendingDeliveryStep::Disconnected,
        }
    }
}

/// Handles one already-received command (or channel close) while a run is
/// mid-delivery. Returns true when the worker should shut down.
fn dispatch_pending_command(
    run: &mut PendingRun,
    command: Option<UiCommand>,
    sink: &EventSink,
    mcp_watch: &mut bool,
    mcp_manager: &Option<Arc<McpManager>>,
    mcp_logins: &mcp_login::McpLogins,
    startup: Option<&TuiStartup>,
) -> bool {
    let command = match (command, startup) {
        (Some(command), Some(startup)) => {
            if handle_subagent_command(startup, &command, sink) {
                return false;
            }
            match handle_job_command_from_startup(startup, command, sink) {
                Some(command) => Some(command),
                None => return false,
            }
        }
        (command, _) => command,
    };
    match command {
        Some(UiCommand::CancelPromptPreparation { admission })
            if run.admission == Some(admission) =>
        {
            run.request_cancel();
            let _ = sink.send_control(UiEvent::CancellationRequested { run_id: run.run_id });
            let _ = sink.send_control(UiEvent::CancellationStarted { run_id: run.run_id });
        }
        Some(UiCommand::CancelRun) => {
            run.request_cancel();
            let _ = sink.send_control(UiEvent::CancellationRequested { run_id: run.run_id });
            let _ = sink.send_control(UiEvent::CancellationStarted { run_id: run.run_id });
        }
        Some(UiCommand::RequestContentPage {
            handle,
            request_id,
            cursor,
        }) => serve_content_page(&run.content_store, sink, handle, request_id, cursor),
        Some(UiCommand::RequestContentHeadTail {
            handle,
            request_id,
            max_bytes,
        }) => serve_content_head_tail(&run.content_store, sink, handle, request_id, max_bytes),
        Some(UiCommand::CacheKeepAlive) => {}
        Some(UiCommand::RequestWorkspaceFiles { request_id }) => {
            serve_workspace_files(run.workspace_root.clone(), sink, request_id);
        }
        Some(UiCommand::RunUserShell { request_id, .. }) => {
            reject_user_shell(
                sink,
                request_id,
                "Aguarde a execução terminar antes de rodar um comando com !",
            );
        }
        Some(UiCommand::PreparePrompt { admission, .. }) => {
            let _ = sink.send(UiEvent::PromptPreparationFailed {
                admission,
                message: "Aguarde a execução terminar antes de enviar um prompt".into(),
            });
        }
        Some(UiCommand::Steer(text)) => {
            run.delivery
                .push_back(UiEvent::QueuedUserAdded { text, position: 0 });
        }
        Some(
            UiCommand::AnswerInput { request_id, .. }
            | UiCommand::AnswerQuestion { request_id, .. }
            | UiCommand::Approve { request_id }
            | UiCommand::Reject { request_id },
        ) => run.delivery.push_back(unbound_interaction_ack(request_id)),
        // Read-only MCP state must survive the drain: a dropped watch toggle
        // would leave an open /mcp overlay stale until the next action.
        Some(UiCommand::McpWatch { on }) => *mcp_watch = on,
        Some(UiCommand::McpRefresh) => {
            if let Some(manager) = mcp_manager.as_ref() {
                let _ = sink.send(UiEvent::McpServersChanged {
                    servers: mcp_server_views(manager),
                });
            }
        }
        // A sign-in already waiting for the user can still be finished or
        // dismissed while the run drains, as during the run.
        Some(UiCommand::McpLoginCancel { name }) => mcp_login::cancel_login(mcp_logins, &name),
        Some(UiCommand::McpLogin {
            name,
            redirect_url: Some(url),
        }) => mcp_login::paste_redirect(mcp_logins, sink, &name, url),
        Some(command) if mcp_manage::is_mutation(&command) => mcp_manage::refuse_mutation(sink),
        Some(command) if sessions::is_session_command(&command) => {
            sessions::refuse_session_command(sink, &command, "Aguarde a execução terminar");
        }
        Some(UiCommand::StartLogin(_) | UiCommand::SaveApiKey { .. }) => {
            let _ = sink.send(UiEvent::LoginFailed {
                message: "Aguarde a execução terminar antes de alterar o login".into(),
            });
        }
        Some(UiCommand::Shutdown) | None => {
            run.request_cancel();
            sink.send_control(UiEvent::Shutdown);
            return true;
        }
        Some(_) => {}
    }
    false
}

fn handle_subagent_command(startup: &TuiStartup, command: &UiCommand, sink: &EventSink) -> bool {
    if let UiCommand::SetSubagentDefault {
        enabled,
        provider,
        model,
    } = command
    {
        if let Some(factory) = &startup.subagent_factory {
            factory.update(crate::config::SubagentDefaultConfig {
                enabled: *enabled,
                provider: provider.clone(),
                model: model.clone(),
            });
        }
        return true;
    }
    let Some(subagents) = startup.options.subagents.as_ref() else {
        return false;
    };
    let handled = match command {
        UiCommand::SubagentPause { id } => Some(subagents.pause(id)),
        UiCommand::SubagentResume { id } => Some(subagents.resume(id)),
        UiCommand::SubagentMessage { id, message, steer } => {
            if subagents.get(id).is_some_and(|s| s.status.is_terminal()) {
                Some(
                    subagents
                        .resume_with_message(id, Some(message.clone()), None)
                        .map(|_| ()),
                )
            } else {
                let delivery = if *steer {
                    slim_core::runtime::SubagentDelivery::Steer
                } else {
                    slim_core::runtime::SubagentDelivery::Queue
                };
                Some(subagents.send_message(id, message.clone(), delivery))
            }
        }
        UiCommand::SubagentCancel { id } => Some(subagents.cancel(id)),
        _ => None,
    };
    if let Some(res) = handled {
        if let Err(message) = res {
            sink.send(UiEvent::Notification { message });
        }
        return true;
    }
    false
}

fn service_pending_command(
    run: &mut PendingRun,
    commands: &mut tokio::sync::mpsc::UnboundedReceiver<UiCommand>,
    sink: &EventSink,
    mcp_watch: &mut bool,
    mcp_manager: &Option<Arc<McpManager>>,
    mcp_logins: &mcp_login::McpLogins,
    startup: Option<&TuiStartup>,
) -> bool {
    match commands.try_recv() {
        Ok(command) => dispatch_pending_command(
            run,
            Some(command),
            sink,
            mcp_watch,
            mcp_manager,
            mcp_logins,
            startup,
        ),
        Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
            dispatch_pending_command(run, None, sink, mcp_watch, mcp_manager, mcp_logins, startup)
        }
        Err(tokio::sync::mpsc::error::TryRecvError::Empty) => false,
    }
}

fn start_login(
    oauth: OAuthService,
    provider: Option<OAuthProvider>,
    sink: EventSink,
) -> ActiveLogin {
    let (progress_tx, mut progress_rx) = tokio::sync::mpsc::unbounded_channel();
    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    let progress = tokio::spawn(async move {
        while let Some(progress) = progress_rx.recv().await {
            let event = match progress {
                OAuthProgress::Message(message) => UiEvent::LoginProgress { message },
                OAuthProgress::AuthUrl { url, user_code } => UiEvent::LoginUrl {
                    url: url.into(),
                    user_code: user_code.map(Into::into),
                },
            };
            sink.send(event);
        }
    });
    let (manual_code_tx, task) = match provider {
        Some(OAuthProvider::AntigravityCli) => {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let task = tokio::spawn(async move {
                oauth.login_antigravity_cli(progress_tx, cancel_rx, rx).await
            });
            (Some(tx), task)
        }
        Some(provider) => (
            None,
            tokio::spawn(async move { oauth.login(provider, progress_tx, cancel_rx).await }),
        ),
        None => (
            None,
            tokio::spawn(async move { oauth.login_devin(progress_tx, cancel_rx).await }),
        ),
    };
    ActiveLogin {
        provider,
        task,
        progress,
        cancel: cancel_tx,
        manual_code_tx,
    }
}

async fn cancel_login(login: &mut Option<ActiveLogin>) {
    if let Some(mut login) = login.take() {
        let _ = login.cancel.send(true);
        login.task.abort();
        let _ = (&mut login.task).await;
        login.progress.abort();
        let _ = login.progress.await;
    }
}

fn take_run_id(next_run_id: &mut u64) -> Option<u64> {
    let run_id = *next_run_id;
    *next_run_id = run_id.checked_add(1)?;
    Some(run_id)
}

/// Persists the selected model+effort into the global config so the choice
/// survives restarts. Failures are surfaced as a non-fatal toast.
fn persist_model(sink: &EventSink, model: &str, effort: &str, codex_fast: Option<bool>) {
    match crate::config::save_global_model(model, effort, codex_fast) {
        Ok(_) => {
            let _ = sink.send(UiEvent::Notification {
                message: "Modelo e esforço salvos como padrão para novas sessões".into(),
            });
        }
        Err(error) => {
            let _ = sink.send(UiEvent::Notification {
                message: format!("model selection not persisted: {error}"),
            });
        }
    }
}

fn ui_catalog_source(source: CatalogSource) -> UiCatalogSource {
    match source {
        CatalogSource::Live => UiCatalogSource::Live,
        CatalogSource::Cache => UiCatalogSource::Cache,
        CatalogSource::Fallback => UiCatalogSource::Fallback,
    }
}

/// The Codex group of the model picker: the signed-in account's catalog, with
/// the bundled names of the same slugs and `max_output_tokens` filled in.
fn codex_catalog_event(
    entries: Vec<slim_core::provider::CodexCatalogEntry>,
    source: UiCatalogSource,
) -> UiEvent {
    let listed: Vec<_> = entries.iter().filter(|entry| entry.visible).collect();
    // An account that hides everything still needs a pickable list.
    let listed = if listed.is_empty() {
        entries.iter().collect()
    } else {
        listed
    };
    let models = listed
        .into_iter()
        .map(|entry| {
            let bundled = slim_core::provider::codex_model(&entry.slug);
            let levels: Vec<&str> = if entry.reasoning_levels.is_empty() {
                bundled
                    .map(|model| model.reasoning_levels.to_vec())
                    .unwrap_or_default()
            } else {
                entry.reasoning_levels.iter().map(String::as_str).collect()
            };
            OpenCodeModelView {
                id: entry.slug.clone(),
                name: entry
                    .display_name
                    .clone()
                    .or_else(|| bundled.map(|model| model.name.to_owned()))
                    .unwrap_or_else(|| entry.slug.clone()),
                context_window_tokens: entry.context_window,
                max_output_tokens: u64::from(
                    bundled.map_or(slim_core::provider::CODEX_MAX_OUTPUT_TOKENS, |model| {
                        model.max_output_tokens
                    }),
                ),
                reasoning_levels: levels
                    .iter()
                    .filter_map(|level| ReasoningEffort::parse(level))
                    .collect(),
                accepts_images: true,
            }
        })
        .collect();
    UiEvent::CodexCatalogLoaded { models, source }
}

fn open_code_catalog_event(snapshot: CatalogSnapshot) -> UiEvent {
    let models = snapshot
        .models
        .into_iter()
        .map(|model| OpenCodeModelView {
            id: model.id,
            name: model.name,
            context_window_tokens: model.context_window.unwrap_or_default(),
            max_output_tokens: model.max_output_tokens.unwrap_or_default() as u64,
            reasoning_levels: model
                .reasoning_levels
                .iter()
                .filter_map(|level| ReasoningEffort::parse(level))
                .collect(),
            accepts_images: model.accepts_images,
        })
        .collect();
    let source = ui_catalog_source(snapshot.source);
    UiEvent::OpenCodeCatalogLoaded { models, source }
}

fn zen_catalog_event(snapshot: crate::opencode_zen_catalog::CatalogSnapshot) -> UiEvent {
    let models = snapshot
        .model_ids
        .iter()
        .filter_map(|id| zen_model(id))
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
        .collect();
    let source = ui_catalog_source(snapshot.source);
    UiEvent::ZenCatalogLoaded { models, source }
}

fn command_code_catalog_event(snapshot: crate::command_code_catalog::CatalogSnapshot) -> UiEvent {
    let models = snapshot
        .models
        .into_iter()
        .map(|model| OpenCodeModelView {
            reasoning_levels: slim_core::provider::gateway_reasoning_levels(
                ProviderKind::CommandCode,
                &model.id,
            )
            .iter()
            .filter_map(|level| ReasoningEffort::parse(level))
            .collect(),
            id: model.id,
            name: model.name,
            context_window_tokens: model.context_window,
            max_output_tokens: 0,
            accepts_images: false,
        })
        .collect();
    let source = ui_catalog_source(snapshot.source);
    UiEvent::CommandCodeCatalogLoaded { models, source }
}

fn open_design_catalog_event(
    snapshot: crate::open_design_catalog::OpenDesignCatalogSnapshot,
) -> UiEvent {
    let models = snapshot
        .models
        .into_iter()
        .map(|model| OpenCodeModelView {
            reasoning_levels: slim_core::provider::gateway_reasoning_levels(
                ProviderKind::OpenDesign,
                &model.id,
            )
            .iter()
            .filter_map(|level| ReasoningEffort::parse(level))
            .collect(),
            id: model.id,
            name: model.name,
            context_window_tokens: model.context_window,
            max_output_tokens: u64::from(model.max_output_tokens),
            accepts_images: model.accepts_images,
        })
        .collect();
    let source = ui_catalog_source(snapshot.source);
    UiEvent::OpenDesignCatalogLoaded { models, source }
}

fn devin_catalog_event(snapshot: crate::devin_catalog::DevinCatalogSnapshot) -> UiEvent {
    let models = snapshot
        .models
        .into_iter()
        .map(|model| OpenCodeModelView {
            reasoning_levels: model
                .effort_routes
                .iter()
                .filter_map(|(effort, _)| ReasoningEffort::parse(effort))
                .collect(),
            id: model.id,
            name: model.name,
            context_window_tokens: model.context_window,
            max_output_tokens: u64::from(model.max_output_tokens),
            accepts_images: model.accepts_images,
        })
        .collect();
    let source = ui_catalog_source(snapshot.source);
    UiEvent::DevinCatalogLoaded { models, source }
}

fn antigravity_catalog_event(
    snapshot: crate::antigravity_catalog::AntigravityCatalogSnapshot,
) -> UiEvent {
    let models = snapshot
        .models
        .into_iter()
        .map(|model| OpenCodeModelView {
            reasoning_levels: model
                .reasoning_levels
                .iter()
                .filter_map(|level| ReasoningEffort::parse(level))
                .collect(),
            id: model.id,
            name: model.display_name,
            context_window_tokens: model.context_window,
            max_output_tokens: u64::from(model.max_output_tokens),
            accepts_images: true,
        })
        .collect();
    let source = ui_catalog_source(snapshot.source);
    UiEvent::AntigravityCatalogLoaded { models, source }
}

fn qoder_catalog_event(snapshot: crate::qoder_catalog::QoderCatalogSnapshot) -> UiEvent {
    let models = snapshot
        .models
        .into_iter()
        .map(|model| OpenCodeModelView {
            reasoning_levels: model
                .reasoning_levels
                .iter()
                .filter_map(|level| ReasoningEffort::parse(level))
                .collect(),
            id: model.id,
            name: model.display_name,
            context_window_tokens: model.context_window,
            max_output_tokens: u64::from(model.max_output_tokens),
            accepts_images: true,
        })
        .collect();
    let source = ui_catalog_source(snapshot.source);
    UiEvent::QoderCatalogLoaded { models, source }
}

fn vertex_catalog_event() -> UiEvent {
    let models = slim_core::provider::vertex_models()
        .iter()
        .map(|model| OpenCodeModelView {
            reasoning_levels: model
                .reasoning_levels
                .iter()
                .filter_map(|level| ReasoningEffort::parse(level))
                .collect(),
            id: model.id.to_owned(),
            name: model.name.to_owned(),
            context_window_tokens: model.context_window,
            max_output_tokens: u64::from(model.max_output_tokens),
            accepts_images: model.accepts_images,
        })
        .collect();
    UiEvent::VertexCatalogLoaded {
        models,
        source: UiCatalogSource::Fallback,
    }
}

fn oauth_provider(provider: LoginProvider) -> Option<OAuthProvider> {
    match provider {
        LoginProvider::Anthropic => Some(OAuthProvider::Anthropic),
        LoginProvider::OpenAiCodex => Some(OAuthProvider::OpenAiCodex),
        LoginProvider::Xai => Some(OAuthProvider::Xai),
        LoginProvider::AntigravityCli => Some(OAuthProvider::AntigravityCli),
        LoginProvider::OpenCodeGo
        | LoginProvider::OpenCodeZen
        | LoginProvider::ClinePass
        | LoginProvider::CommandCode
        | LoginProvider::OpenDesign
        | LoginProvider::Devin
        | LoginProvider::QoderCli
        | LoginProvider::GoogleVertex => None,
    }
}

fn login_provider(provider: OAuthProvider) -> LoginProvider {
    match provider {
        OAuthProvider::Anthropic => LoginProvider::Anthropic,
        OAuthProvider::OpenAiCodex => LoginProvider::OpenAiCodex,
        OAuthProvider::Xai => LoginProvider::Xai,
        OAuthProvider::AntigravityCli => LoginProvider::AntigravityCli,
    }
}

#[cfg(test)]
fn associate_projected_run(event: UiEvent, run_id: u64) -> UiEvent {
    let scope = format!("run-{run_id}");
    associate_projected_run_with_scope(event, run_id, &scope)
}

fn associate_projected_run_with_scope(event: UiEvent, run_id: u64, scope: &str) -> UiEvent {
    let event = namespace_projected_ids(event, scope);
    match event {
        UiEvent::FatalError {
            run_id: None,
            message,
        } => UiEvent::FatalError {
            run_id: Some(run_id),
            message,
        },
        UiEvent::UsageEstimate {
            request_id,
            context_tokens,
            context_window_tokens,
        } => UiEvent::UsageEstimateForRun {
            run_id,
            request_id,
            context_tokens,
            context_window_tokens,
        },
        event => event,
    }
}

fn namespace_projected_ids(mut event: UiEvent, scope: &str) -> UiEvent {
    let prefix_tool = |batch_id: &mut ToolBatchId, call_id: &mut ToolCallId| {
        *batch_id = ToolBatchId(format!("{scope}:{}", batch_id.0).into());
        *call_id = ToolCallId(format!("{scope}:{}", call_id.0).into());
    };
    let prefix_req = |request_id: &mut InteractionRequestId| {
        *request_id = InteractionRequestId(format!("{scope}:{}", request_id.0).into());
    };
    match &mut event {
        UiEvent::ToolStarted { batch_id, call_id, .. }
        | UiEvent::ToolPrepared { batch_id, call_id, .. }
        | UiEvent::ToolAdmitted { batch_id, call_id, .. }
        | UiEvent::ToolProgress { batch_id, call_id, .. }
        | UiEvent::ToolOutput { batch_id, call_id, .. }
        | UiEvent::ToolDiff { batch_id, call_id, .. }
        | UiEvent::ToolSource { batch_id, call_id, .. }
        | UiEvent::ToolEnded { batch_id, call_id, .. }
        | UiEvent::ToolStepEnded { batch_id, call_id, .. } => prefix_tool(batch_id, call_id),
        UiEvent::ApprovalRequired { request_id, .. }
        | UiEvent::InputRequired { request_id, .. }
        | UiEvent::QuestionRequired { request_id, .. }
        | UiEvent::InteractionAcknowledged { request_id, .. } => prefix_req(request_id),
        _ => {}
    }
    event
}

fn attach_workspace_to_snapshot(mut event: UiEvent, cwd_display: &str) -> UiEvent {
    if let UiEvent::SessionSnapshot { cwd, .. } = &mut event {
        cwd_display.clone_into(cwd);
    }
    event
}

fn display_workspace_path(path: &Path) -> String {
    if let Some(home) = directories::BaseDirs::new().map(|dirs| dirs.home_dir().to_path_buf()) {
        if let Ok(relative) = path.strip_prefix(&home) {
            if relative.as_os_str().is_empty() {
                return "~".into();
            }
            return format!(
                "~{}{}",
                std::path::MAIN_SEPARATOR,
                relative.to_string_lossy()
            );
        }
    }
    path.to_string_lossy().into_owned()
}

const USER_SHELL_UI_BYTES: usize = 16 * 1024;
const USER_SHELL_CONTEXT_BYTES: usize = 8 * 1024;
const USER_SHELL_CONTEXT_NOTES: usize = 5;

/// What one `!command` printed, kept until the next prompt tells the model.
#[derive(Clone, Debug, Eq, PartialEq)]
struct UserShellNote {
    /// Assigned by `UserShellContext::push`; orders notes and identifies what a run carried.
    seq: u64,
    command: String,
    /// Block text handed to the provider with the next prompt.
    text: String,
}

impl UserShellNote {
    fn label(&self) -> String {
        format!("[shell · {}]", truncate_chars(&self.command, 60))
    }
}

/// Notes from `!command` runs not yet delivered to the model. Shared with the
/// runner thread, which appends when a command ends.
#[derive(Clone, Debug, Default)]
struct UserShellContext(Arc<Mutex<UserShellNotes>>);

#[derive(Debug, Default)]
struct UserShellNotes {
    next_seq: u64,
    notes: Vec<UserShellNote>,
}

impl UserShellContext {
    fn push(&self, mut note: UserShellNote) {
        if let Ok(mut held) = self.0.lock() {
            note.seq = held.next_seq;
            held.next_seq += 1;
            held.notes.push(note);
            let excess = held.notes.len().saturating_sub(USER_SHELL_CONTEXT_NOTES);
            held.notes.drain(..excess);
        }
    }

    fn snapshot(&self) -> Vec<UserShellNote> {
        self.0
            .lock()
            .map(|held| held.notes.clone())
            .unwrap_or_default()
    }

    /// Drops the notes a started run carried (`carried` is a snapshot). A note
    /// pushed after the snapshot, even one that evicted an older note, stays.
    fn consume(&self, carried: &[UserShellNote]) {
        let Some(last) = carried.iter().map(|note| note.seq).max() else {
            return;
        };
        if let Ok(mut held) = self.0.lock() {
            held.notes.retain(|note| note.seq > last);
        }
    }

    /// Drops every pending note; a session switch must not leak them into the new conversation.
    fn clear(&self) {
        if let Ok(mut held) = self.0.lock() {
            held.notes.clear();
        }
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

/// `text` cut to at most `max_bytes` on a char boundary, with a note when cut.
fn cap_text_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n[saída cortada em {} KB]",
        &text[..end],
        max_bytes / 1024
    )
}

/// A `!command` in flight on its own thread.
struct UserShellRun {
    cancellation: CancellationToken,
    done: Arc<AtomicBool>,
}

impl UserShellRun {
    fn is_running(&self) -> bool {
        !self.done.load(Ordering::Acquire)
    }
}

/// Always ends a `RunUserShell` request, also when the runner unwinds.
struct UserShellFinish {
    sink: EventSink,
    request_id: u64,
    done: Arc<AtomicBool>,
}

impl Drop for UserShellFinish {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Release);
        let _ = self.sink.send(UiEvent::UserShellFinished {
            request_id: self.request_id,
        });
    }
}

fn reject_user_shell(sink: &EventSink, request_id: u64, message: &str) {
    let _ = sink.send(UiEvent::Notification {
        message: message.to_owned(),
    });
    let _ = sink.send(UiEvent::UserShellFinished { request_id });
}

/// Runs `command` for the user through the same `shell` tool the agent uses,
/// so mode gating, confinement to the workspace, the shared registry's
/// workspace revision and process cancellation all apply unchanged. Only Auto
/// and Code modes may run it. The transcript shows it as a `shell` block marked `!`; a
/// bounded copy of its output is held for the model's next prompt.
fn start_user_shell(
    request_id: u64,
    command: String,
    startup: &TuiStartup,
    sink: &EventSink,
    context: &UserShellContext,
) -> Result<UserShellRun, String> {
    if !startup.mode.allows_mutation() {
        return Err("Comandos com ! exigem o modo Auto ou Code (/mode auto)".into());
    }
    let command = command.trim().to_owned();
    if command.is_empty() {
        return Err("Uso: !COMANDO".into());
    }
    let cwd = startup.options.workspace_root.clone().map_or_else(
        || std::env::current_dir().map_err(|error| format!("current directory: {error}")),
        Ok,
    )?;
    let registry = startup
        .options
        .tool_registry
        .as_ref()
        .map(|shared| shared.registry())
        .unwrap_or_default();
    let secret = startup
        .request
        .as_ref()
        .map(|request| request.api_key.clone())
        .unwrap_or_default();
    let cancellation = CancellationToken::new();
    let done = Arc::new(AtomicBool::new(false));
    let finish = UserShellFinish {
        sink: sink.clone(),
        request_id,
        done: done.clone(),
    };
    let runner_sink = sink.clone();
    let runner_context = context.clone();
    let runner_cancellation = cancellation.clone();
    thread::Builder::new()
        .name("slim-user-shell".into())
        .spawn(move || {
            let _finish = finish;
            let sink = runner_sink;
            let batch_id = ToolBatchId(format!("user-shell-{request_id}").into());
            let call_id = ToolCallId(format!("user-shell-{request_id}").into());
            let shown = redact_for_ui(&command, &secret);
            let _ = sink.send(UiEvent::ToolStarted {
                batch_id: batch_id.clone(),
                call_id: call_id.clone(),
                name: "shell".into(),
                arguments_summary: format!("! {}", truncate_chars(&shown, 200)),
            });
            let arguments = serde_json::json!({ "command": command }).to_string();
            let started = Instant::now();
            let result = registry.execute_with_cancellation_and_progress(
                slim_core::OperatingMode::Auto,
                &cwd,
                "shell",
                &arguments,
                Some(&runner_cancellation),
                |progress| {
                    let _ = sink.send(UiEvent::ToolProgress {
                        batch_id: batch_id.clone(),
                        call_id: call_id.clone(),
                        name: "shell".into(),
                        preview: redact_for_ui(&progress.preview, &secret),
                        content_handle: None,
                    });
                },
            );
            let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let output = redact_for_ui(&result.output, &secret);
            let _ = sink.send(UiEvent::ToolOutput {
                batch_id: batch_id.clone(),
                call_id: call_id.clone(),
                name: "shell".into(),
                output: cap_text_bytes(&output, USER_SHELL_UI_BYTES),
                content_handle: None,
            });
            let _ = sink.send(UiEvent::ToolEnded {
                batch_id,
                call_id,
                name: "shell".into(),
                success: result.success,
                duration_ms,
            });
            runner_context.push(UserShellNote {
                seq: 0,
                command: shown.clone(),
                text: format!(
                    "[Comando executado pelo usuário com !: {shown}]\n{}\n[Fim do comando]",
                    cap_text_bytes(&output, USER_SHELL_CONTEXT_BYTES)
                ),
            });
        })
        .map_err(|error| format!("could not start the command thread: {error}"))?;
    Ok(UserShellRun { cancellation, done })
}

/// Candidate ceiling for `@` completion; one more is requested to detect the cut.
const WORKSPACE_FILE_LIMIT: usize = 20_000;

/// Lists workspace files off the worker loop (a large tree can take a while)
/// and answers `RequestWorkspaceFiles`. A failure still answers, with a
/// notification and an empty list, so the popup never waits on a request that
/// will not come back.
fn serve_workspace_files(root: Option<PathBuf>, sink: &EventSink, request_id: u64) {
    let answer = sink.clone();
    let fallback = sink.clone();
    let spawned = thread::Builder::new()
        .name("slim-workspace-files".into())
        .spawn(move || {
            let root = root.or_else(|| std::env::current_dir().ok());
            let listed = match root {
                Some(root) => {
                    slim_core::list_workspace_files(&root, WORKSPACE_FILE_LIMIT + 1, None)
                        .map_err(|error| error.to_string())
                }
                None => Err("workspace directory is unavailable".to_owned()),
            };
            let listing = listed.unwrap_or_else(|message| {
                let _ = answer.send(UiEvent::Notification {
                    message: format!("Não foi possível listar arquivos: {message}"),
                });
                slim_core::WorkspaceListing::default()
            });
            // A listing cut by the time budget is partial however few paths it holds.
            let truncated = listing.timed_out || listing.files.len() > WORKSPACE_FILE_LIMIT;
            let mut paths = listing.files;
            paths.truncate(WORKSPACE_FILE_LIMIT);
            let _ = answer.send(UiEvent::WorkspaceFiles {
                request_id,
                paths,
                truncated,
            });
        });
    if spawned.is_err() {
        let _ = fallback.send(UiEvent::WorkspaceFiles {
            request_id,
            paths: Vec::new(),
            truncated: false,
        });
    }
}

const MENTION_MAX_FILES: usize = 8;
const MENTION_FILE_BYTES: usize = 256 * 1024;
const MENTION_TOTAL_BYTES: usize = 1024 * 1024;

/// File contents pulled in by the `@path` tokens of one prompt.
#[derive(Debug, Default)]
struct MentionAttachments {
    blocks: Vec<slim_core::provider::ProviderContentBlock>,
    /// One `[arquivo · path · size]` line per attached file, for the transcript.
    labels: Vec<String>,
}

fn format_mention_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else {
        format!("{:.1} KB", bytes as f64 / 1024.0).replace('.', ",")
    }
}

/// Resolves every `@path` in `prompt` that names an existing file inside the
/// workspace and loads it through the confined core loader. Tokens that name
/// nothing (`@override`, `a@b.com`) stay plain text. A refused file
/// (secret-looking, binary, outside the workspace) or a hit limit fails the
/// whole prompt, so the model never sees a half-attached request.
fn load_prompt_mentions(root: &Path, prompt: &str) -> Result<MentionAttachments, String> {
    let specs = slim_core::mention_specs_in_prompt(root, prompt);
    if specs.len() > MENTION_MAX_FILES {
        return Err(format!(
            "Máximo de {MENTION_MAX_FILES} arquivos por prompt com @ (encontrados {})",
            specs.len()
        ));
    }
    let mut attachments = MentionAttachments::default();
    let mut total = 0usize;
    for spec in specs {
        let budget = MENTION_FILE_BYTES.min(MENTION_TOTAL_BYTES.saturating_sub(total));
        if budget == 0 {
            return Err(format!(
                "Limite de {} de arquivos anexados por prompt excedido em @{}",
                format_mention_size(MENTION_TOTAL_BYTES),
                spec.raw
            ));
        }
        let file = slim_core::load_mention_spec(root, &spec, budget).map_err(|error| {
            let reason = match error {
                slim_core::MentionError::Sensitive => {
                    "o nome parece conter segredos e não é anexado".to_owned()
                }
                slim_core::MentionError::Binary => "não é um arquivo de texto".to_owned(),
                slim_core::MentionError::OutsideWorkspace => "fora do workspace".to_owned(),
                slim_core::MentionError::NotRegularFile => "não é um arquivo comum".to_owned(),
                slim_core::MentionError::NotFound => "arquivo não encontrado".to_owned(),
                other => other.to_string(),
            };
            format!("@{}: {reason}", spec.raw)
        })?;
        total = total.saturating_add(file.bytes);
        let note = if file.truncated {
            format!(" (truncado em {})", format_mention_size(file.bytes))
        } else {
            String::new()
        };
        attachments
            .blocks
            .push(slim_core::provider::ProviderContentBlock::text(format!(
                "[Arquivo anexado pelo usuário: {}{note}]\n{}\n[Fim de {}]",
                file.path, file.text, file.path
            )));
        attachments.labels.push(format!(
            "[arquivo · {} · {}{}]",
            file.path,
            format_mention_size(file.bytes),
            if file.truncated { " · truncado" } else { "" }
        ));
    }
    Ok(attachments)
}

fn serve_content_page(
    store: &SharedContentStore,
    sink: &EventSink,
    handle: ContentHandle,
    request_id: ContentRequestId,
    cursor: Option<PageCursor>,
) {
    let result = store
        .lock()
        .map_err(|_| "Tool output store is unavailable".to_owned())
        .and_then(|store| store.page(&handle, cursor));
    let event = match result {
        Ok(page) => UiEvent::ContentPageLoaded {
            handle,
            request_id,
            cursor,
            text: page.text,
            next_cursor: page.next_cursor,
        },
        Err(message) => UiEvent::ContentPageFailed {
            handle,
            request_id,
            cursor,
            message,
        },
    };
    sink.send(event);
}

fn serve_content_head_tail(
    store: &SharedContentStore,
    sink: &EventSink,
    handle: ContentHandle,
    request_id: ContentRequestId,
    max_bytes: usize,
) {
    let result = store
        .lock()
        .map_err(|_| "Tool output store is unavailable".to_owned())
        .and_then(|store| store.head_tail(&handle, max_bytes));
    let event = match result {
        Ok(text) => UiEvent::ContentPageLoaded {
            handle,
            request_id,
            cursor: None,
            text,
            next_cursor: None,
        },
        Err(message) => UiEvent::ContentPageFailed {
            handle,
            request_id,
            cursor: None,
            message,
        },
    };
    sink.send(event);
}

fn project_context_telemetry(event: &SessionEvent) -> Option<UiEvent> {
    let EventKind::ContextSnapshot {
        request_kind: slim_core::RequestKind::ProviderTurn,
        provider,
        model,
        system_bytes,
        tool_schema_bytes,
        history_bytes,
        tool_result_bytes,
        estimated_tokens,
        context_tokens,
        context_window_tokens,
        ..
    } = &event.kind
    else {
        return None;
    };
    Some(UiEvent::ContextTelemetry {
        provider: provider.clone(),
        model: model.clone(),
        system_bytes: *system_bytes,
        tool_schema_bytes: *tool_schema_bytes,
        history_bytes: *history_bytes,
        tool_result_bytes: *tool_result_bytes,
        estimated_tokens: if *context_tokens > 0 {
            *context_tokens
        } else {
            *estimated_tokens
        },
        context_window_tokens: *context_window_tokens,
    })
}

fn project_core_event(
    event: SessionEvent,
    run_id: u64,
    store: &SharedContentStore,
) -> Option<UiEvent> {
    let SessionEvent { seq, kind } = event;
    let (batch_id, call_id, name, output, job_output) = match kind {
        EventKind::ToolOutput {
            batch_id,
            call_id,
            name,
            output,
        } => (batch_id, call_id, name, output, false),
        EventKind::ToolJobOutput {
            batch_id,
            call_id,
            name,
            output,
        } => (batch_id, call_id, name, output, true),
        kind => return UiEvent::from_core(SessionEvent::new(seq, kind)),
    };
    let handle = ContentHandle(format!("tool:{run_id}:{batch_id}:{call_id}").into());
    let preview = slim_tui::api::tool_output_preview(&name, &output);
    let content_handle = store
        .lock()
        .map(|mut store| store.insert_owned(handle.clone(), output))
        .is_ok()
        .then_some(handle);
    let mut projected = UiEvent::from_core(SessionEvent::new(
        seq,
        if job_output {
            EventKind::ToolJobOutput {
                batch_id,
                call_id,
                name,
                output: preview,
            }
        } else {
            EventKind::ToolOutput {
                batch_id,
                call_id,
                name,
                output: preview,
            }
        },
    ))?;
    if let UiEvent::ToolOutput {
        content_handle: projected_handle,
        ..
    } = &mut projected
    {
        *projected_handle = content_handle;
    }
    Some(projected)
}

fn record_completed_turn(options: &mut ProviderRunOptions, user: &str, assistant: &str) {
    options.history.push(ProviderMessage::user(user));
    options
        .history
        .push(ProviderMessage::assistant(assistant, Vec::new()));
}

fn request_manual_compaction(options: &ProviderRunOptions, instructions: String, sink: &EventSink) {
    let result = options
        .compaction
        .as_ref()
        .ok_or_else(|| "compaction is unavailable".to_owned())
        .and_then(|handle| handle.request_manual(instructions));
    let message = match result {
        Ok(()) => "Compaction queued for the next safe boundary".to_owned(),
        Err(error) => error.to_owned(),
    };
    let _ = sink.send(UiEvent::Notification { message });
}

#[derive(Default)]
struct SpeculativeWriteCoord {
    cancelled: bool,
    writing: bool,
}

struct SpeculativeWriteGuard {
    coord: Arc<std::sync::Mutex<SpeculativeWriteCoord>>,
    done: Arc<tokio::sync::Notify>,
}

impl Drop for SpeculativeWriteGuard {
    fn drop(&mut self) {
        self.coord
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .writing = false;
        self.done.notify_waiters();
    }
}

struct SpeculativeJob {
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<()>,
    updated_preflight: Arc<std::sync::Mutex<Option<SessionPreflight>>>,
    write_coord: Arc<std::sync::Mutex<SpeculativeWriteCoord>>,
    write_done: Arc<tokio::sync::Notify>,
}

fn estimated_fixed_context_tokens(startup: &TuiStartup) -> u64 {
    let mode = startup
        .request
        .as_ref()
        .map_or(slim_core::OperatingMode::Auto, |req| req.mode);
    let tools = slim_core::tools::ToolRegistry::default().definitions_for_mode(mode);
    slim_core::context::estimate_system_and_tools_tokens(
        slim_core::provider::NATIVE_SYSTEM_PROMPT,
        &tools,
    )
}

fn adopt_speculative_preflight_from_slot(
    startup: &mut TuiStartup,
    slot: &Arc<std::sync::Mutex<Option<SessionPreflight>>>,
) {
    if let Ok(mut guard) = slot.lock() {
        if let Some(preflight) = guard.take() {
            if startup.resume_path.as_deref() == Some(preflight.path.as_path()) {
                startup.resume_preflight = Some(preflight);
            }
        }
    }
}

async fn wait_speculative_write_done(
    write_coord: &std::sync::Mutex<SpeculativeWriteCoord>,
    write_done: &tokio::sync::Notify,
    timeout: Duration,
) -> bool {
    tokio::time::timeout(timeout, async {
        loop {
            let notified = write_done.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let writing = write_coord
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .writing;
            if !writing {
                break;
            }
            notified.await;
        }
    })
    .await
    .is_ok()
}

async fn cancel_and_adopt_speculative(startup: &mut TuiStartup, job: &mut Option<SpeculativeJob>) {
    let Some(current) = job.take() else {
        return;
    };
    current.cancel.cancel();
    current.task.abort();
    let wait_needed = {
        let mut coord = current
            .write_coord
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        coord.cancelled = true;
        coord.writing
    };
    if wait_needed {
        let _ = wait_speculative_write_done(
            &current.write_coord,
            &current.write_done,
            Duration::from_secs(5),
        )
        .await;
    }
    adopt_speculative_preflight_from_slot(startup, &current.updated_preflight);
}

fn cancels_speculative_job(command: &UiCommand) -> bool {
    matches!(
        command,
        UiCommand::PreparePrompt { .. }
            | UiCommand::SendPrompt { .. }
            | UiCommand::Logout
            | UiCommand::SetMode(_)
            | UiCommand::SetModel { .. }
            | UiCommand::SetThinkingDisplay { .. }
            | UiCommand::SetAnthropicFast { .. }
            | UiCommand::ResumePrevious
            | UiCommand::ResumeSession { .. }
            | UiCommand::NewSession
            | UiCommand::RewindSession { .. }
            | UiCommand::UndoLastRewind
            | UiCommand::Shutdown
    ) || matches!(command, UiCommand::Compact { instructions } if !instructions.trim().is_empty())
}

fn maybe_spawn_speculative(
    startup: &TuiStartup,
    slot: &mut Option<SpeculativeJob>,
    sink: &EventSink,
) {
    let Some(handle) = startup.options.compaction.clone() else {
        return;
    };
    let history = &startup.options.history;
    if handle.has_valid_speculative(history) {
        let _ = sink.send(UiEvent::SpeculativeCompactionReady { ready: true });
        return;
    }
    if slot.is_some() {
        return;
    }
    let Some(request) = startup.request.clone() else {
        return;
    };
    let policy = handle.policy();
    if !policy.enabled || !policy.speculative || history.len() < 4 {
        return;
    }
    let already_compacted = history
        .last()
        .is_some_and(|message| slim_core::context::compaction_summary_text(message).is_some())
        || handle.is_already_compacted(history);
    if already_compacted {
        return;
    }
    let Some(window) = crate::headless::context_window_for_request(
        &request,
        startup.options.context_window_tokens,
    ) else {
        return;
    };
    let effective_window = if request.kind == ProviderKind::Anthropic
        && is_official_anthropic_endpoint_url(&request.endpoint)
    {
        window.min(185_000)
    } else {
        window
    };
    if effective_window == 0 {
        return;
    }
    let source = format!(
        "{}/{}",
        slim_core::provider::provider_kind_name(request.kind),
        request.model
    );
    let anchor = handle.usage_anchor(Some(&source), history);
    let usage = slim_core::context::ContextUsage {
        fixed_tokens: if anchor.is_some() {
            0
        } else {
            estimated_fixed_context_tokens(startup)
        },
        anchor,
    };
    let current_tokens = slim_core::context::estimate_context_tokens(history, usage).tokens;
    let effective_settings = policy.effective_settings_for_window(effective_window);
    // Run only when >=55% full (before the threshold) so normal short
    // conversations spend zero extra tokens while longer ones hit cache.
    if current_tokens.saturating_mul(100) < effective_window.saturating_mul(55)
        || slim_core::context::should_compact(current_tokens, effective_window, &effective_settings)
    {
        return;
    }
    let Some(prep) = slim_core::context::prepare_compaction(history, &effective_settings, usage)
    else {
        return;
    };
    let prefix_fp =
        slim_core::context::canonical_prefix_fingerprint(&history[..prep.first_kept_index]);
    if handle.has_speculative_for(&prefix_fp, prep.first_kept_index) {
        return;
    }
    let cancel = CancellationToken::new();
    let mut options = startup.options.clone();
    options.cancellation = Some(cancel.clone());
    options.manual_retry = None;
    options.steer_inbox = None;
    let job_cancel = cancel.clone();
    let task_sink = sink.clone();
    let persist_path = startup
        .persist_sessions
        .then(|| startup.resume_path.clone())
        .flatten();
    let updated_preflight: Arc<std::sync::Mutex<Option<SessionPreflight>>> =
        Arc::new(std::sync::Mutex::new(None));
    let updated_preflight_tx = Arc::clone(&updated_preflight);
    let write_coord = Arc::new(std::sync::Mutex::new(SpeculativeWriteCoord::default()));
    let write_coord_task = Arc::clone(&write_coord);
    let write_done = Arc::new(tokio::sync::Notify::new());
    let write_done_task = Arc::clone(&write_done);
    let task = tokio::spawn(async move {
        if let Ok(Some(spec)) =
            crate::headless::execute_speculative_compaction(request, options, job_cancel.clone())
                .await
        {
            let spec_for_disk = persist_path.as_ref().map(|_| spec.clone());
            handle.store_speculative(spec);
            let _ = task_sink.send(UiEvent::SpeculativeCompactionReady { ready: true });
            if !job_cancel.is_cancelled() {
                if let (Some(path), Some(spec)) = (persist_path, spec_for_disk) {
                    let cancel_blocking = job_cancel.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        {
                            let mut coord = write_coord_task
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            if coord.cancelled || cancel_blocking.is_cancelled() {
                                return;
                            }
                            coord.writing = true;
                        }
                        let _guard = SpeculativeWriteGuard {
                            coord: write_coord_task,
                            done: write_done_task,
                        };
                        use slim_core::session::DurableRepo as _;
                        let Ok(mut repo) = slim_core::session::JsonlRepo::open(&path) else {
                            return;
                        };
                        let Ok(value) = serde_json::to_value(&spec) else {
                            return;
                        };
                        let Ok(seq) = repo.next_seq() else {
                            return;
                        };
                        if repo
                            .append(slim_core::session::DurableRecord::Fact {
                                seq,
                                fact: slim_core::session::DurableFact {
                                    namespace: "compaction.speculative.v1".into(),
                                    key: "latest".into(),
                                    value,
                                },
                            })
                            .is_err()
                        {
                            return;
                        }
                        let snapshot = SessionPreflight::from_open_repo(&repo);
                        if let Ok(mut guard) = updated_preflight_tx.lock() {
                            *guard = Some(snapshot);
                        }
                    })
                    .await;
                }
            }
        }
    });
    *slot = Some(SpeculativeJob {
        cancel,
        task,
        updated_preflight,
        write_coord,
        write_done,
    });
}

/// `/compact` typed while a run is active. A normal run takes it at its next
/// safe boundary. An idle compaction already read its instructions and clears
/// the handle when it ends, so a request queued then would be acknowledged and
/// silently dropped: it is refused instead.
fn request_compaction_during_run(
    active: Option<&ActiveRun>,
    options: &ProviderRunOptions,
    instructions: String,
    sink: &EventSink,
) {
    if active.is_some_and(|run| run.idle_compaction.is_some()) {
        let _ = sink.send(UiEvent::Notification {
            message: "A compaction is already running".into(),
        });
    } else {
        request_manual_compaction(options, instructions, sink);
    }
}

/// Model jobs that finished while the agent was idle wake it: a run seeded
/// with the session history; the loop itself delivers the completions as
/// user messages at the first turn boundary.
async fn maybe_start_job_wake(
    startup: &mut TuiStartup,
    sink: &EventSink,
    content_store: SharedContentStore,
    next_run_id: &mut u64,
    active: &mut Option<ActiveRun>,
) {
    if startup
        .request
        .as_ref()
        .is_none_or(|request| request.prompt.trim().is_empty())
    {
        return;
    }
    if !startup
        .options
        .shell_jobs
        .as_ref()
        .is_some_and(|jobs| jobs.take_pending_model_completions())
    {
        return;
    }
    let Some(run_id) = take_run_id(next_run_id) else {
        return;
    };
    // `job_wake` skips the prompt push, so the run is seeded with the session
    // history only and the completions land as its user input. `prompt` keeps
    // its stale (non-empty) value because the run gates require it; it never
    // reaches the model, only this run's durable input record.
    let request = startup.request.clone().expect("checked");
    let (max_mutating, max_read, max_turns) = match (
        resolve_max_mutating_tool_calls(&startup.options),
        resolve_max_read_tool_calls(&startup.options),
        resolve_max_turns(&startup.options),
    ) {
        (Ok(max_mutating), Ok(max_read), Ok(max_turns)) => (max_mutating, max_read, max_turns),
        (Err(error), _, _) | (_, Err(error), _) | (_, _, Err(error)) => {
            let _ = sink.send(UiEvent::RunFailed {
                run_id: None,
                message: provider_error_message(error),
            });
            return;
        }
    };
    let _ = sink.send(UiEvent::run_started_with_budget(
        run_id,
        max_mutating,
        max_read,
        max_turns,
    ));
    sync_turn_routing(startup, &request);
    let mut options = startup.options.clone();
    options.job_wake = true;
    let resume_preflight = if startup
        .options
        .shell_jobs
        .as_ref()
        .is_some_and(|j| j.is_dirty())
    {
        startup.resume_preflight = None;
        None
    } else {
        startup.resume_preflight.take()
    };
    match start_active_run(
        run_id,
        None,
        ActiveRunLaunch {
            request,
            options,
            skill_instructions: None,
            initial_skill_names: None,
        },
        startup.resume_path.clone(),
        resume_preflight,
        sink.clone(),
        content_store,
    ) {
        Ok(run) => {
            *active = Some(run);
            let _ = sink.send(UiEvent::Notification {
                message: "Job em segundo plano concluído · o agente retomou para processar".into(),
            });
        }
        Err(message) => {
            let _ = sink.send(UiEvent::RunFailed {
                run_id: Some(run_id),
                message,
            });
        }
    }
}

/// `/compact` while the session is idle: the summary is produced right away as
/// a run of its own (cancellable, durable, usage-recorded) that ends without a
/// model turn. The compacted history comes back through the run's execution
/// like any other run's.
async fn start_idle_compaction(
    instructions: String,
    startup: &mut TuiStartup,
    oauth: &OAuthService,
    sink: &EventSink,
    content_store: SharedContentStore,
    next_run_id: &mut u64,
    active: &mut Option<ActiveRun>,
) {
    let notify = |message: String| {
        let _ = sink.send(UiEvent::Notification { message });
    };
    if startup.request.is_none() {
        notify("No provider connected. Use /login.".into());
        return;
    }
    let Some(handle) = startup.options.compaction.clone() else {
        notify("compaction is unavailable".into());
        return;
    };
    let mut emitted_checking_auth = false;
    let clear_checking_auth = |emitted: bool| {
        if emitted {
            let _ = sink.send(UiEvent::ActivityChanged {
                label: String::new(),
            });
        }
    };
    if let Some((provider, credential)) = startup.oauth_session.take() {
        let _ = sink.send(UiEvent::ActivityChanged {
            label: "Checking authentication".into(),
        });
        emitted_checking_auth = true;
        let fresh = match oauth.fresh_credential(provider, credential.clone()).await {
            Ok(fresh) => fresh,
            Err(error) => {
                startup.oauth_session = Some((provider, credential));
                clear_checking_auth(emitted_checking_auth);
                let _ = sink.send(UiEvent::RunFailed {
                    run_id: None,
                    message: error.to_string(),
                });
                return;
            }
        };
        if let Some(message) = fresh.persistence_warning {
            notify(message);
        }
        let credential = fresh.credential;
        let request = oauth_request(
            provider,
            &credential,
            startup.mode,
            startup.endpoint_override_for(provider_kind_for_oauth(provider)),
            startup.model_override.as_deref(),
            startup.timeout,
        );
        startup.oauth_session = Some((provider, credential));
        match request {
            Ok(request) => startup.request = Some(request),
            Err(error) => {
                clear_checking_auth(emitted_checking_auth);
                let _ = sink.send(UiEvent::RunFailed {
                    run_id: None,
                    message: error.to_string(),
                });
                return;
            }
        }
    }
    let Some(request) = startup.request.clone() else {
        clear_checking_auth(emitted_checking_auth);
        return;
    };
    if let Err(error) = handle.request_manual(instructions) {
        clear_checking_auth(emitted_checking_auth);
        notify(error.to_owned());
        return;
    }
    let Some(run_id) = take_run_id(next_run_id) else {
        handle.clear_manual();
        clear_checking_auth(emitted_checking_auth);
        let _ = sink.send(UiEvent::FatalError {
            run_id: None,
            message: "TUI run identity exhausted".into(),
        });
        return;
    };
    let (max_mutating, max_read, max_turns) = match (
        resolve_max_mutating_tool_calls(&startup.options),
        resolve_max_read_tool_calls(&startup.options),
        resolve_max_turns(&startup.options),
    ) {
        (Ok(max_mutating), Ok(max_read), Ok(max_turns)) => (max_mutating, max_read, max_turns),
        (Err(error), _, _) | (_, Err(error), _) | (_, _, Err(error)) => {
            handle.clear_manual();
            clear_checking_auth(emitted_checking_auth);
            let _ = sink.send(UiEvent::RunFailed {
                run_id: None,
                message: provider_error_message(error),
            });
            return;
        }
    };
    let _ = sink.send(UiEvent::run_started_with_budget(
        run_id,
        max_mutating,
        max_read,
        max_turns,
    ));
    reset_turn_routing(startup);
    let mut options = startup.options.clone();
    options.compact_only = true;
    let resume_preflight = if startup
        .options
        .shell_jobs
        .as_ref()
        .is_some_and(|j| j.is_dirty())
    {
        startup.resume_preflight = None;
        None
    } else {
        startup.resume_preflight.take()
    };
    match start_active_run(
        run_id,
        None,
        ActiveRunLaunch {
            request,
            options,
            skill_instructions: None,
            initial_skill_names: None,
        },
        startup.resume_path.clone(),
        resume_preflight,
        sink.clone(),
        content_store,
    ) {
        Ok(run) => *active = Some(run),
        Err(message) => {
            handle.clear_manual();
            let _ = sink.send(UiEvent::RunFailed {
                run_id: Some(run_id),
                message,
            });
        }
    }
}

fn start_active_run(
    run_id: u64,
    admission: Option<PromptAdmission>,
    launch: ActiveRunLaunch,
    resume_path: Option<PathBuf>,
    resume_preflight: Option<SessionPreflight>,
    sink: EventSink,
    content_store: SharedContentStore,
) -> Result<ActiveRun, String> {
    let ActiveRunLaunch {
        request,
        mut options,
        skill_instructions,
        initial_skill_names,
    } = launch;
    let workspace_root = options.workspace_root.clone().map_or_else(
        || std::env::current_dir().map_err(|error| format!("current directory: {error}")),
        Ok,
    )?;
    options.workspace_root = Some(workspace_root.clone());
    let cwd_display = display_workspace_path(&workspace_root);
    let projector_workspace_root = workspace_root.clone();
    let cancellation = CancellationToken::new();
    let notice_sink = sink.clone();
    let (core_tx, core_rx) = SessionEventSender::bounded(1_024, cancellation.clone());
    let projector_cancellation = cancellation.clone();
    let projector_content_store = content_store.clone();
    let projector_done = Arc::new(tokio::sync::Notify::new());
    let projector_done_tx = Arc::clone(&projector_done);
    let projector = thread::Builder::new()
        .name("slim-tui-projector".into())
        .spawn(move || {
            struct NotifyOnDrop(Arc<tokio::sync::Notify>);
            impl Drop for NotifyOnDrop {
                fn drop(&mut self) {
                    self.0.notify_one();
                }
            }
            let _done = NotifyOnDrop(projector_done_tx);
            let run_scope = format!("run-{run_id}");
            for event in core_rx {
                let extra_telemetry = project_context_telemetry(&event);
                if let Some(event) = project_core_event(event, run_id, &projector_content_store) {
                    let mut event = attach_workspace_to_snapshot(event, &cwd_display);
                    if let UiEvent::SessionSnapshot { skill_names, .. } = &mut event {
                        // Reuse the cached discovery names when supplied; fall
                        // back to workspace discovery on background launches.
                        *skill_names = initial_skill_names.clone().unwrap_or_else(|| {
                            workspace_skill_names(&projector_workspace_root, &mut String::new())
                        });
                    }
                    let event = associate_projected_run_with_scope(event, run_id, &run_scope);
                    if !sink.send_projected(event, &projector_cancellation) {
                        break;
                    }
                    if let Some(telemetry) = extra_telemetry {
                        let telemetry =
                            associate_projected_run_with_scope(telemetry, run_id, &run_scope);
                        if !sink.send_projected(telemetry, &projector_cancellation) {
                            break;
                        }
                    }
                }
            }
        })
        .map_err(|error| format!("TUI projector thread: {error}"))?;
    options.cancellation = Some(cancellation.clone());
    let job_wake = options.job_wake;
    let idle_compaction = if options.compact_only {
        options.compaction.clone()
    } else {
        None
    };
    let manual_retry = slim_core::runtime::ManualRetryHandle::default();
    options.manual_retry = Some(manual_retry.clone());
    options.allow_plan_loop = true;
    let durable = resume_path.is_some();
    let (runtime_interaction_route, interaction_responder) = interaction_route();
    let startup_manager = options.mcp.as_ref().map(|handle| handle.manager().clone());
    let startup_cancellation = cancellation.clone();
    let task = tokio::spawn(async move {
        // The first model request waits only for direct-exposure servers
        // that are still connecting, and says so when it stops waiting.
        if let Some(manager) = startup_manager {
            if let Some(notice) =
                crate::mcp::await_direct_startup(&manager, Some(&startup_cancellation)).await
            {
                let _ = notice_sink.send(UiEvent::Notification {
                    message: format!("mcp: {notice}"),
                });
            }
        }
        if let Some(preflight) = resume_preflight {
            run_provider_resume_with_preflight_events_interactive_async(
                request,
                preflight,
                options,
                skill_instructions,
                Some(core_tx),
                runtime_interaction_route,
            )
            .await
        } else if let Some(path) = resume_path {
            let preflight = tokio::task::spawn_blocking(move || {
                slim_core::session::preflight_session(path).map_err(|error| {
                    ProviderError::InvalidResponse {
                        message: format!("durable resume: {error}"),
                    }
                })
            })
            .await
            .map_err(|error| ProviderError::InvalidResponse {
                message: format!("durable TUI worker: {error}"),
            })??;
            run_provider_resume_with_preflight_events_interactive_async(
                request,
                preflight,
                options,
                skill_instructions,
                Some(core_tx),
                runtime_interaction_route,
            )
            .await
        } else {
            execute_provider_turn_async(
                request,
                false,
                options,
                skill_instructions,
                Some(core_tx),
                Some(runtime_interaction_route),
            )
            .await
        }
    });
    Ok(ActiveRun {
        run_id,
        admission,
        cancellation_from_preparation: false,
        ignored_prep_cancel: false,
        task,
        projector,
        projector_done,
        cancellation,
        durable,
        content_store,
        interaction_responder: Some(interaction_responder),
        manual_retry,
        workspace_root: Some(workspace_root),
        idle_compaction,
        job_wake,
    })
}

/// Grace after the first Esc for the run to observe the cancellation token
/// before the worker forces the abort (also the backstop for the L2 path).
const ESC_GRACE_PERIOD: Duration = Duration::from_secs(2);
/// Esc escalation window while a run is active (Claude Code / OpenCode parity):
/// first Esc asks via the cancellation token (graceful, partial work kept), a
/// second Esc inside the grace period forces (`task.abort()`, no grace period)
/// for hung tool calls that ignore the token, with no dead zone before timeout.
const ESC_FORCE_WINDOW: Duration = ESC_GRACE_PERIOD;

fn esc_forces_quit(last_esc_at: Option<Instant>, now: Instant) -> bool {
    last_esc_at.is_some_and(|at| now.duration_since(at) <= ESC_FORCE_WINDOW)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ActiveCancelOutcome {
    IgnoredPrepFollowup,
    GracefulRequested,
    ForceAbort,
    NoActiveRun,
}

fn handle_active_cancel_prompt_preparation(
    active: &mut Option<ActiveRun>,
    admission: PromptAdmission,
    last_esc_at: &mut Option<Instant>,
    now: Instant,
    sink: &EventSink,
) {
    if let Some(run) = active
        .as_mut()
        .filter(|run| run.admission == Some(admission))
    {
        if !run.cancellation_from_preparation {
            run.cancellation_from_preparation = true;
            run.cancellation.cancel();
            last_esc_at.get_or_insert(now);
            let run_id = run.run_id;
            let _ = sink.send_control(UiEvent::CancellationRequested { run_id });
            let _ = sink.send_control(UiEvent::CancellationStarted { run_id });
        }
        run.ignored_prep_cancel = true;
    } else {
        let _ = sink.send(UiEvent::Notification {
            message: "No matching prompt preparation is active".into(),
        });
    }
}

fn handle_active_cancel_run(
    active: &mut Option<ActiveRun>,
    last_esc_at: &mut Option<Instant>,
    now: Instant,
    sink: &EventSink,
) -> ActiveCancelOutcome {
    if active
        .as_mut()
        .is_some_and(|run| std::mem::take(&mut run.ignored_prep_cancel))
    {
        return ActiveCancelOutcome::IgnoredPrepFollowup;
    }
    if esc_forces_quit(*last_esc_at, now) || last_esc_at.is_some() {
        return ActiveCancelOutcome::ForceAbort;
    }
    if let Some(run) = active.as_mut() {
        let run_id = run.run_id;
        run.cancellation.cancel();
        last_esc_at.get_or_insert(now);
        let _ = sink.send_control(UiEvent::CancellationRequested { run_id });
        // The host has accepted the cancellation token and
        // started unwinding the active run. RunCancelled
        // remains the terminal confirmation.
        let _ = sink.send_control(UiEvent::CancellationStarted { run_id });
        // Hint only: try_send so a full lane (backpressure)
        // can never wedge the cancel path itself.
        let _ = sink.try_send(UiEvent::Notification {
            message: "Interrupção solicitada para a execução atual".into(),
        });
        return ActiveCancelOutcome::GracefulRequested;
    }
    ActiveCancelOutcome::NoActiveRun
}

async fn abort_active(
    active: &mut Option<ActiveRun>,
    options: &ProviderRunOptions,
    sink: &EventSink,
) -> Option<PendingRun> {
    abort_active_with_grace(active, options, sink, ESC_GRACE_PERIOD).await
}

async fn abort_active_with_grace(
    active: &mut Option<ActiveRun>,
    options: &ProviderRunOptions,
    sink: &EventSink,
    grace: Duration,
) -> Option<PendingRun> {
    if let Some(mut run) = active.take() {
        let durable = run.durable;
        run.cancellation.cancel();
        let result = match tokio::time::timeout(grace, &mut run.task).await {
            Ok(result) => result,
            Err(_) => {
                run.task.abort();
                let result = (&mut run.task).await;
                run.cancellation.wait_for_native_work().await;
                result
            }
        };
        // An aborted task never reaches the core's own clearing.
        if let Some(handle) = &run.idle_compaction {
            handle.clear_manual();
        }
        // The task is dead: undelivered steers re-enter the prompt queue.
        refund_steers(options, sink);
        Some(PendingRun {
            run_id: run.run_id,
            admission: run.admission,
            result: Some(result),
            projector: Some(run.projector),
            projector_done: run.projector_done,
            delivery: VecDeque::new(),
            cancellation: run.cancellation,
            durable,
            cancel_requested: true,
            content_store: run.content_store,
            workspace_root: run.workspace_root,
        })
    } else {
        None
    }
}

fn run_stop_message(execution: &ProviderExecution) -> String {
    if let Some(message) = &execution.result.stop_message {
        return message.clone();
    }
    if execution.result.stop == "provider_error" {
        return execution.result.text.clone();
    }
    format_run_stop_message(
        &execution.result.stop,
        &execution.tool_results,
        execution.limits,
    )
}

struct ModelSwitchSpec {
    kind: ProviderKind,
    login: LoginProvider,
    store_key: &'static str,
    label: &'static str,
    validate_model: bool,
    unsupported_message: &'static str,
    missing_login_message: &'static str,
    probe_qoder_cli: bool,
    prewarm_http: bool,
}

const ANTIGRAVITY_MODEL_SWITCH: ModelSwitchSpec = ModelSwitchSpec {
    kind: ProviderKind::AntigravityCli,
    login: LoginProvider::AntigravityCli,
    store_key: "antigravity-cli",
    label: "Antigravity CLI",
    validate_model: true,
    unsupported_message: "Unsupported Antigravity CLI model",
    missing_login_message: "Antigravity CLI login is not saved. Use /login.",
    probe_qoder_cli: false,
    prewarm_http: false,
};

const QODER_MODEL_SWITCH: ModelSwitchSpec = ModelSwitchSpec {
    kind: ProviderKind::QoderCli,
    login: LoginProvider::QoderCli,
    store_key: "qoder-cli",
    label: "Qoder CLI",
    validate_model: true,
    unsupported_message: "Unsupported Qoder CLI model",
    missing_login_message: "Qoder CLI login is not saved. Run qodercli login or connect in Settings.",
    probe_qoder_cli: true,
    prewarm_http: false,
};

const ANTHROPIC_MODEL_SWITCH: ModelSwitchSpec = ModelSwitchSpec {
    kind: ProviderKind::Anthropic,
    login: LoginProvider::Anthropic,
    store_key: "anthropic",
    label: "Anthropic",
    validate_model: false,
    unsupported_message: "",
    missing_login_message: "Anthropic login is not saved. Use /login.",
    probe_qoder_cli: false,
    prewarm_http: true,
};

const XAI_MODEL_SWITCH: ModelSwitchSpec = ModelSwitchSpec {
    kind: ProviderKind::Xai,
    login: LoginProvider::Xai,
    store_key: "xai",
    label: "xAI",
    validate_model: false,
    unsupported_message: "",
    missing_login_message: "xAI login is not saved. Use /login.",
    probe_qoder_cli: false,
    prewarm_http: true,
};

fn emit_model_applied(
    sink: &EventSink,
    model: String,
    effort: Option<ReasoningEffort>,
) {
    let _ = sink.send(UiEvent::Notification {
        message: "Modelo aplicado nesta sessão · /model --default para salvar o padrão".into(),
    });
    let _ = sink.send(UiEvent::ModelChanged { model });
    if let Some(eff) = effort {
        let _ = sink.send(UiEvent::EffortChanged { effort: eff });
    }
}

async fn try_switch_oauth_model(
    spec: &ModelSwitchSpec,
    startup: &mut TuiStartup,
    oauth: &OAuthService,
    sink: &EventSink,
    model: &str,
    effort: Option<ReasoningEffort>,
) -> bool {
    let switching_provider = !startup
        .request
        .as_ref()
        .is_some_and(|request| request.kind == spec.kind);
    if !switching_provider {
        return false;
    }
    let Some(oauth_kind) = crate::auth::oauth_provider_for_kind(spec.kind) else {
        return false;
    };
    let credential = match oauth.credential(oauth_kind) {
        Ok(Some(credential)) => credential,
        Ok(None) => return false,
        Err(error) => {
            let _ = sink.send(UiEvent::Notification {
                message: format!("Authentication: {error}"),
            });
            return true;
        }
    };
    let credential = match oauth.fresh_credential(oauth_kind, credential).await {
        Ok(fresh) => {
            if let Some(message) = fresh.persistence_warning {
                let _ = sink.send(UiEvent::Notification { message });
            }
            fresh.credential
        }
        Err(error) => {
            let _ = sink.send(UiEvent::Notification {
                message: format!("Authentication: {error}"),
            });
            return true;
        }
    };
    let request = match oauth_request(
        oauth_kind,
        &credential,
        startup.mode,
        None,
        Some(model),
        startup.timeout,
    ) {
        Ok(request) => request,
        Err(error) => {
            let _ = sink.send(UiEvent::Notification {
                message: error.to_string(),
            });
            return true;
        }
    };
    if let Err(error) = oauth.activate(oauth_kind, &credential) {
        let _ = sink.send(UiEvent::Notification {
            message: format!("Authentication: {error}"),
        });
        return true;
    }
    let connect = slim_core::provider::ProviderTimeouts::production(startup.timeout).connect;
    slim_core::provider::prewarm_connection(&request.endpoint, connect);
    startup.bind_or_clear_endpoint_override(spec.kind);
    startup.request = Some(request);
    startup.oauth_session = Some((oauth_kind, credential));
    startup.model_override = Some(model.to_owned());
    if let Some(eff) = effort {
        startup.effort = eff;
        startup.options.reasoning_effort = Some(eff.id().to_owned());
    }
    startup.options.context_window_tokens = None;
    let _ = sink.send(UiEvent::AuthStateChanged {
        provider: Some(spec.login),
        authenticated: true,
    });
    let _ = sink.send(UiEvent::Notification {
        message: format!("Connected: {}", spec.label),
    });
    emit_model_applied(sink, model.to_owned(), effort);
    true
}

async fn switch_provider_model(
    spec: &ModelSwitchSpec,
    startup: &mut TuiStartup,
    oauth: &OAuthService,
    sink: &EventSink,
    model: String,
    effort: Option<ReasoningEffort>,
) -> Option<String> {
    let resolved_model = if model.trim().is_empty() {
        crate::cli::resolve_provider_model(spec.kind, None)
    } else {
        model.trim().to_owned()
    };
    if spec.validate_model && !crate::provider_compatible_model(spec.kind, &resolved_model) {
        let _ = sink.send(UiEvent::Notification {
            message: spec.unsupported_message.into(),
        });
        return None;
    }
    let switching_provider = !startup
        .request
        .as_ref()
        .is_some_and(|request| request.kind == spec.kind);
    if switching_provider {
        // Precedence on switch matches startup: SLIM_API_KEY (unscoped) /
        // provider env var > auth.json (respecting preferred_method).
        let activated = if let Some(credential) = crate::auth::resolve_env_credential(spec.kind) {
            Ok((
                ProviderRequest {
                    prompt: String::new(),
                    mode: startup.mode,
                    kind: spec.kind,
                    endpoint: crate::cli::default_provider_endpoint(spec.kind).into(),
                    model: resolved_model.clone(),
                    api_key: credential.access,
                    account_id: credential.account_id,
                    oauth: false,
                    timeout: startup.timeout,
                },
                None,
            ))
        } else {
            let oauth_activated = match crate::auth::oauth_provider_for_kind(spec.kind) {
                Some(oauth_kind) => match oauth.credential(oauth_kind) {
                    Ok(Some(credential)) => {
                        let refreshed = oauth.fresh_credential(oauth_kind, credential).await;
                        let result = refreshed
                            .map_err(|error| format!("Authentication: {error}"))
                            .and_then(|fresh| {
                                if let Some(message) = fresh.persistence_warning {
                                    let _ = sink.send(UiEvent::Notification { message });
                                }
                                let credential = fresh.credential;
                                oauth_request(
                                    oauth_kind,
                                    &credential,
                                    startup.mode,
                                    None,
                                    Some(&resolved_model),
                                    startup.timeout,
                                )
                                .and_then(|request| {
                                    oauth
                                        .activate(oauth_kind, &credential)
                                        .map_err(tui_auth_error)
                                        .map(|()| (request, Some((oauth_kind, credential))))
                                })
                                .map_err(|error| error.to_string())
                            });
                        Some(result)
                    }
                    Ok(None) => None,
                    Err(error) => Some(Err(format!("Authentication: {error}"))),
                },
                None => None,
            };
            match oauth_activated {
                Some(result) => result,
                None => match oauth.activate_api_key(spec.store_key) {
                    Ok(Some(api_key)) => Ok((
                        ProviderRequest {
                            prompt: String::new(),
                            mode: startup.mode,
                            kind: spec.kind,
                            endpoint: crate::cli::default_provider_endpoint(spec.kind).into(),
                            model: resolved_model.clone(),
                            api_key,
                            account_id: None,
                            oauth: false,
                            timeout: startup.timeout,
                        },
                        None,
                    )),
                    Ok(None) if spec.probe_qoder_cli => {
                        let logged_in = tokio::task::spawn_blocking(
                            slim_core::provider::probe_qoder_cli_status_cached,
                        )
                        .await
                        .ok()
                        .and_then(Result::ok)
                        .is_some_and(|status| status.logged_in);
                        if logged_in {
                            let credential = crate::auth::qoder_local_credential();
                            Ok((
                                ProviderRequest {
                                    prompt: String::new(),
                                    mode: startup.mode,
                                    kind: spec.kind,
                                    endpoint: crate::cli::default_provider_endpoint(spec.kind)
                                        .into(),
                                    model: resolved_model.clone(),
                                    api_key: credential.access,
                                    account_id: None,
                                    oauth: false,
                                    timeout: startup.timeout,
                                },
                                None,
                            ))
                        } else {
                            Err(spec.missing_login_message.into())
                        }
                    }
                    Ok(None) => Err(spec.missing_login_message.into()),
                    Err(error) => Err(format!("Authentication: {error}")),
                },
            }
        };
        match activated {
            Ok((request, oauth_session)) => {
                if spec.prewarm_http {
                    let connect =
                        slim_core::provider::ProviderTimeouts::production(startup.timeout).connect;
                    slim_core::provider::prewarm_connection(&request.endpoint, connect);
                }
                startup.bind_or_clear_endpoint_override(spec.kind);
                startup.request = Some(request);
                startup.oauth_session = oauth_session;
                let _ = sink.send(UiEvent::AuthStateChanged {
                    provider: Some(spec.login),
                    authenticated: true,
                });
                let _ = sink.send(UiEvent::Notification {
                    message: format!("Connected: {}", spec.label),
                });
            }
            Err(message) => {
                let _ = sink.send(UiEvent::Notification { message });
                return None;
            }
        }
    } else if let Some(req) = startup.request.as_mut() {
        req.model.clone_from(&resolved_model);
    }
    startup.model_override = Some(resolved_model.clone());
    if let Some(eff) = effort {
        startup.effort = eff;
        startup.options.reasoning_effort = Some(eff.id().to_owned());
    }
    startup.options.context_window_tokens = None;
    emit_model_applied(sink, resolved_model.clone(), effort);
    Some(resolved_model)
}

fn execution_terminal_event(run_id: u64, execution: &ProviderExecution) -> UiEvent {
    match execution.result.code {
        ExitCode::Success => UiEvent::RunCompleted { run_id },
        ExitCode::Cancelled => UiEvent::RunCancelled { run_id },
        _ if execution.result.stop == "provider_error" => UiEvent::RunFailed {
            run_id: Some(run_id),
            message: run_stop_message(execution),
        },
        _ => UiEvent::RunStopped {
            run_id,
            message: run_stop_message(execution),
        },
    }
}

fn send_cancel_result(
    run_id: u64,
    admission: Option<PromptAdmission>,
    result: Result<Result<ProviderExecution, ProviderError>, tokio::task::JoinError>,
    sink: &EventSink,
) {
    let event = match result {
        Ok(Ok(execution)) => execution_terminal_event(run_id, &execution),
        Ok(Err(ProviderError::Cancelled)) => UiEvent::RunCancelled { run_id },
        Ok(Err(error)) => UiEvent::RunFailed {
            run_id: Some(run_id),
            message: provider_error_message(error),
        },
        Err(error) if error.is_cancelled() => UiEvent::RunCancelled { run_id },
        Err(_) => UiEvent::RunFailed {
            run_id: Some(run_id),
            message: "TUI runtime task failed".into(),
        },
    };
    // Cancellation authorizes abandoning the buffered presentation tail. Send
    // its truthful terminal on control so a full stream lane cannot hide it;
    // run identity prevents an overtaken start from clearing this tombstone.
    if let Some(admission) = admission {
        let _ = sink.send_control(correlate_prompt_event(event, admission));
    } else {
        sink.send_control(event);
    }
}

fn execution_result_events(
    run_id: u64,
    admission: Option<PromptAdmission>,
    result: Result<Result<ProviderExecution, ProviderError>, tokio::task::JoinError>,
    durable_streamed: bool,
) -> VecDeque<UiEvent> {
    let mut events = VecDeque::new();
    let terminal = match result {
        Ok(Ok(execution)) => {
            if !durable_streamed && execution.events.is_empty() && !execution.result.text.is_empty()
            {
                events.push_back(UiEvent::Notification {
                    message: execution.result.text.clone(),
                });
            }
            execution_terminal_event(run_id, &execution)
        }
        Ok(Err(error)) => UiEvent::RunFailed {
            run_id: Some(run_id),
            message: provider_error_message(error),
        },
        Err(_) => UiEvent::RunFailed {
            run_id: Some(run_id),
            message: "TUI runtime task failed".into(),
        },
    };
    events.push_back(admission.map_or(terminal.clone(), |admission| {
        correlate_prompt_event(terminal, admission)
    }));
    events
}

fn correlate_prompt_event(event: UiEvent, admission: PromptAdmission) -> UiEvent {
    match event {
        UiEvent::RunCompleted { run_id } => UiEvent::PromptRunCompleted { admission, run_id },
        UiEvent::RunStopped { run_id, message } => UiEvent::PromptRunStopped {
            admission,
            run_id,
            message,
        },
        UiEvent::RunCancelled { run_id } => UiEvent::PromptRunCancelled { admission, run_id },
        UiEvent::RunFailed { run_id, message } => UiEvent::PromptRunFailed {
            admission,
            run_id,
            message,
        },
        event => event,
    }
}

fn redact_for_ui(input: &str, secret: &str) -> String {
    if secret.is_empty() {
        input.to_owned()
    } else {
        input.replace(secret, "[REDACTED]")
    }
}

fn tui_provider_error(error: ProviderError) -> TuiError {
    let (code, _, message) = crate::headless::provider_error_details(&error, false);
    TuiError::new(code, message)
}

fn provider_error_message(error: ProviderError) -> String {
    crate::headless::provider_error_details(&error, false).2
}

mod sessions;

mod mcp_login;

mod mcp_manage;

#[cfg(test)]
mod batch_d_tests {
    use super::*;

    fn test_startup(endpoint_override: Option<EndpointOverride>) -> TuiStartup {
        TuiStartup {
            request: None,
            oauth_session: None,
            options: ProviderRunOptions::default(),
            initial_prompt: None,
            image_labels: Vec::new(),
            resume_path: None,
            resume_preflight: None,
            pending_session_title: None,
            persist_sessions: false,
            mode: slim_core::OperatingMode::Auto,
            effort: ReasoningEffort::High,
            endpoint_override,
            model_override: None,
            timeout: Duration::from_secs(45),
            layered_config: None,
            trust_notice: None,
            queue_bridge: None,
            subagent_factory: None,
        }
    }

    #[test]
    fn endpoint_override_does_not_leak_across_provider_switch() {
        let mut startup = test_startup(Some(EndpointOverride {
            provider: Some(ProviderKind::OpenAiCompatible),
            url: "https://custom-a.example/v1".into(),
        }));
        assert_eq!(
            startup.endpoint_override_for(ProviderKind::OpenAiCompatible),
            Some("https://custom-a.example/v1")
        );
        assert_eq!(startup.endpoint_override_for(ProviderKind::Anthropic), None);
        startup.bind_or_clear_endpoint_override(ProviderKind::Anthropic);
        assert!(startup.endpoint_override.is_none());
        assert_eq!(
            startup.endpoint_override_for(ProviderKind::OpenAiCompatible),
            None
        );
    }

    #[test]
    fn oauth_request_uses_explicit_oauth_flag_without_anthropic_sentinel() {
        let cred = OAuthCredential {
            access: "ant-token".into(),
            refresh: "ant-refresh".into(),
            expires: u64::MAX,
            account_id: None,
        };
        let req = oauth_request(
            OAuthProvider::Anthropic,
            &cred,
            slim_core::OperatingMode::Auto,
            None,
            Some("claude-sonnet-4-6"),
            Duration::from_secs(77),
        )
        .expect("anthropic oauth request");
        assert!(req.oauth);
        assert_eq!(req.account_id, None);
        assert_eq!(req.timeout, Duration::from_secs(77));
    }

    #[test]
    fn turn_routing_fingerprint_reacts_to_mode_and_thinking_flags() {
        let req = ProviderRequest {
            prompt: String::new(),
            mode: slim_core::OperatingMode::Auto,
            kind: ProviderKind::Anthropic,
            endpoint: crate::cli::default_provider_endpoint(ProviderKind::Anthropic).into(),
            model: "claude-sonnet-4-6".into(),
            api_key: "key".into(),
            account_id: None,
            oauth: false,
            timeout: Duration::from_secs(30),
        };
        let base_opts = ProviderRunOptions::default();
        let base = turn_routing_fingerprint_for(&base_opts, None, &req);

        let mut codex_fast = base_opts.clone();
        codex_fast.codex_fast = true;
        assert_ne!(base, turn_routing_fingerprint_for(&codex_fast, None, &req));

        let mut anthropic_fast = base_opts.clone();
        anthropic_fast.anthropic_fast = true;
        assert_ne!(
            base,
            turn_routing_fingerprint_for(&anthropic_fast, None, &req)
        );

        let thinking = base_opts
            .clone()
            .with_thinking_display(slim_core::provider::ThinkingDisplay::Omitted);
        assert_ne!(base, turn_routing_fingerprint_for(&thinking, None, &req));

        let adaptive = base_opts.clone().with_adaptive_reasoning(true);
        assert_ne!(base, turn_routing_fingerprint_for(&adaptive, None, &req));
    }

    #[test]
    fn apply_startup_oauth_refresh_updates_matching_session_and_ignores_stale() {
        let mut startup = test_startup(None);
        let initial = OAuthCredential {
            access: "old-token".into(),
            refresh: "refresh-token".into(),
            expires: u64::MAX,
            account_id: Some("acct-1".into()),
        };
        let refreshed = OAuthCredential {
            access: "new-token".into(),
            refresh: "refresh-token".into(),
            expires: u64::MAX,
            account_id: Some("acct-1".into()),
        };
        startup.oauth_session = Some((OAuthProvider::AntigravityCli, initial.clone()));
        startup.request = Some(
            oauth_request(
                OAuthProvider::AntigravityCli,
                &initial,
                slim_core::OperatingMode::Auto,
                None,
                Some("gemini-4-neon"),
                Duration::from_secs(60),
            )
            .expect("request"),
        );

        // Matching provider updates both oauth_session and request while keeping model.
        let (tx, rx) = tokio::sync::oneshot::channel();
        tx.send((
            OAuthProvider::AntigravityCli,
            FreshCredential {
                credential: refreshed,
                persistence_warning: Some("warn".into()),
            },
        ))
        .unwrap();
        let mut rx = Some(rx);
        let warning = apply_startup_oauth_refresh(&mut startup, &mut rx);
        assert_eq!(warning.as_deref(), Some("warn"));
        assert!(rx.is_none());
        assert_eq!(
            startup.oauth_session.as_ref().map(|(_, c)| c.access.as_str()),
            Some("new-token")
        );
        assert_eq!(
            startup.request.as_ref().map(|r| r.model.as_str()),
            Some("gemini-4-neon")
        );

        // Stale refresh for a different provider must not overwrite current session.
        let (tx2, rx2) = tokio::sync::oneshot::channel();
        let stale = OAuthCredential {
            access: "stale-anthropic".into(),
            refresh: "r".into(),
            expires: u64::MAX,
            account_id: None,
        };
        tx2.send((
            OAuthProvider::Anthropic,
            FreshCredential {
                credential: stale,
                persistence_warning: None,
            },
        ))
        .unwrap();
        let mut rx2 = Some(rx2);
        assert!(apply_startup_oauth_refresh(&mut startup, &mut rx2).is_none());
        assert!(rx2.is_none());
        assert_eq!(
            startup
                .oauth_session
                .as_ref()
                .map(|(p, c)| (*p, c.access.as_str())),
            Some((OAuthProvider::AntigravityCli, "new-token"))
        );
    }

    fn test_sink(
        control_cap: usize,
        data_cap: usize,
    ) -> (
        EventSink,
        mpsc::Receiver<UiEvent>,
        mpsc::Receiver<UiEvent>,
    ) {
        let (control_tx, control_rx) = mpsc::sync_channel(control_cap);
        let (data_tx, data_rx) = mpsc::sync_channel(data_cap);
        let sink = EventSink {
            control: Some(control_tx),
            data: Some(data_tx),
            wake: WakeSignal::new().expect("wake"),
            lane_space: WakeSignal::new().expect("lane space"),
        };
        (sink, control_rx, data_rx)
    }

    fn test_pending_run(run_id: u64, admission: Option<PromptAdmission>) -> PendingRun {
        PendingRun {
            run_id,
            admission,
            result: None,
            projector: None,
            projector_done: Arc::new(tokio::sync::Notify::new()),
            delivery: VecDeque::new(),
            cancellation: CancellationToken::new(),
            durable: false,
            cancel_requested: false,
            content_store: SharedContentStore::default(),
            workspace_root: None,
        }
    }

    #[test]
    fn advance_pending_delivery_sends_prompt_run_completed_on_control_on_cancel() {
        let admission = PromptAdmission {
            id: slim_tui::api::PromptId(1),
            generation: slim_tui::api::PromptGeneration(1),
            origin: slim_tui::api::PromptOrigin::Direct,
        };
        let (sink, control_rx, _data_rx) = test_sink(8, 1);
        sink.data()
            .try_send(UiEvent::AssistantDelta {
                text: "fill".into(),
            })
            .expect("fill data lane");

        let mut run = test_pending_run(1, Some(admission));
        run.delivery.push_back(UiEvent::AssistantDelta {
            text: "tail".into(),
        });
        run.delivery.push_back(UiEvent::PromptRunCompleted {
            admission,
            run_id: 1,
        });

        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        cmd_tx.send(UiCommand::CancelRun).unwrap();
        let mut mcp_watch = false;
        let mcp_logins = mcp_login::McpLogins::default();

        let step = advance_pending_delivery(
            &mut run,
            &mut cmd_rx,
            &sink,
            &mut mcp_watch,
            &None,
            &mcp_logins,
            None,
        );
        assert_eq!(step, PendingDeliveryStep::Complete);
        let control_events: Vec<_> = control_rx.try_iter().collect();
        assert!(
            control_events.iter().any(|event| matches!(
                event,
                UiEvent::PromptRunCompleted {
                    admission: got_admission,
                    run_id: 1,
                } if *got_admission == admission
            )),
            "expected PromptRunCompleted on control lane, got {control_events:?}"
        );
    }

    #[test]
    fn clinepass_store_key_uses_canonical_hyphenated_name() {
        let spec = api_key_spec(LoginProvider::ClinePass).expect("clinepass spec");
        assert_eq!(spec.store_key, "cline-pass");
    }

    #[test]
    fn load_prompt_mentions_saturates_budget_without_underflow() {
        let root = std::env::temp_dir().join(format!(
            "slim-mentions-budget-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let payload = "a".repeat(MENTION_FILE_BYTES + 1024);
        let mut prompt_parts = Vec::new();
        for i in 0..5 {
            let name = format!("f{i}.txt");
            std::fs::write(root.join(&name), &payload).unwrap();
            prompt_parts.push(format!("@{name}"));
        }
        let prompt = prompt_parts.join(" ");
        let err = load_prompt_mentions(&root, &prompt).expect_err("5th file exceeds 1 MB budget");
        assert!(err.contains("excedido"), "unexpected error: {err}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn wait_speculative_write_done_does_not_miss_wakeup() {
        for _ in 0..200 {
            let coord = Arc::new(std::sync::Mutex::new(SpeculativeWriteCoord {
                cancelled: false,
                writing: true,
            }));
            let done = Arc::new(tokio::sync::Notify::new());
            let coord_writer = Arc::clone(&coord);
            let done_writer = Arc::clone(&done);
            let writer = std::thread::spawn(move || {
                let _guard = SpeculativeWriteGuard {
                    coord: coord_writer,
                    done: done_writer,
                };
            });
            let start = Instant::now();
            let completed = wait_speculative_write_done(&coord, &done, Duration::from_secs(5)).await;
            writer.join().unwrap();
            assert!(completed, "speculative write waiter timed out");
            assert!(
                start.elapsed() < Duration::from_millis(100),
                "speculative write waiter took {:?}",
                start.elapsed()
            );
        }
    }

    #[test]
    fn dispatch_pending_command_handles_prepare_steer_question_and_login() {
        let admission = PromptAdmission {
            id: slim_tui::api::PromptId(5),
            generation: slim_tui::api::PromptGeneration(1),
            origin: slim_tui::api::PromptOrigin::Direct,
        };
        let (sink, control_rx, _data_rx) = test_sink(16, 16);
        let mut run = test_pending_run(3, Some(admission));
        let mut mcp_watch = false;
        let mcp_logins = mcp_login::McpLogins::default();

        // PreparePrompt -> PromptPreparationFailed
        assert!(!dispatch_pending_command(
            &mut run,
            Some(UiCommand::PreparePrompt {
                prompt: "next".into(),
                admission,
            }),
            &sink,
            &mut mcp_watch,
            &None,
            &mcp_logins,
            None,
        ));
        assert!(control_rx.try_iter().any(|event| matches!(
            event,
            UiEvent::PromptPreparationFailed {
                admission: got,
                ..
            } if got == admission
        )));

        // Steer -> QueuedUserAdded { text, position: 0 }
        assert!(!dispatch_pending_command(
            &mut run,
            Some(UiCommand::Steer("steer me".into())),
            &sink,
            &mut mcp_watch,
            &None,
            &mcp_logins,
            None,
        ));
        assert!(run.delivery.iter().any(|event| matches!(
            event,
            UiEvent::QueuedUserAdded { text, position: 0 } if text == "steer me"
        )));

        // AnswerQuestion -> queued unbound InteractionAcknowledged
        let request_id = InteractionRequestId("q-1".into());
        let answer = slim_core::QuestionAnswer::option(0, "yes").expect("answer");
        assert!(!dispatch_pending_command(
            &mut run,
            Some(UiCommand::AnswerQuestion {
                request_id: request_id.clone(),
                answer,
            }),
            &sink,
            &mut mcp_watch,
            &None,
            &mcp_logins,
            None,
        ));
        assert!(run.delivery.iter().any(|event| matches!(
            event,
            UiEvent::InteractionAcknowledged {
                request_id: got,
                accepted: false,
                ..
            } if *got == request_id
        )));

        // StartLogin and SaveApiKey while pending -> LoginFailed
        assert!(!dispatch_pending_command(
            &mut run,
            Some(UiCommand::StartLogin(LoginProvider::OpenAiCodex)),
            &sink,
            &mut mcp_watch,
            &None,
            &mcp_logins,
            None,
        ));
        assert!(!dispatch_pending_command(
            &mut run,
            Some(UiCommand::SaveApiKey {
                provider: LoginProvider::ClinePass,
                api_key: "sk-test".to_owned().into(),
            }),
            &sink,
            &mut mcp_watch,
            &None,
            &mcp_logins,
            None,
        ));
        let login_failures = control_rx
            .try_iter()
            .filter(|event| matches!(event, UiEvent::LoginFailed { .. }))
            .count();
        assert_eq!(login_failures, 2);
    }

    #[test]
    fn namespace_projected_ids_prefixes_tool_prepared_and_admitted() {
        let prepared = namespace_projected_ids(
            UiEvent::ToolPrepared {
                batch_id: ToolBatchId("b1".into()),
                call_id: ToolCallId("c1".into()),
                name: "read".into(),
            },
            "run-7",
        );
        assert!(matches!(
            prepared,
            UiEvent::ToolPrepared { batch_id, call_id, .. }
                if batch_id.0.as_ref() == "run-7:b1" && call_id.0.as_ref() == "run-7:c1"
        ));

        let admitted = namespace_projected_ids(
            UiEvent::ToolAdmitted {
                batch_id: ToolBatchId("b2".into()),
                call_id: ToolCallId("c2".into()),
                name: "edit".into(),
            },
            "run-7",
        );
        assert!(matches!(
            admitted,
            UiEvent::ToolAdmitted { batch_id, call_id, .. }
                if batch_id.0.as_ref() == "run-7:b2" && call_id.0.as_ref() == "run-7:c2"
        ));
    }

    #[tokio::test]
    async fn start_idle_compaction_checks_compaction_and_clears_activity_on_error() {
        let store_path = std::env::temp_dir().join(format!(
            "slim-oauth-test-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let oauth = OAuthService::new(
            crate::oauth::OAuthEndpoints::default(),
            Arc::new(crate::oauth::SystemBrowser),
            crate::oauth::OAuthStore::at(store_path),
        )
        .expect("oauth service");
        let cred = OAuthCredential {
            access: "token".into(),
            refresh: "refresh".into(),
            expires: u64::MAX,
            account_id: None,
        };

        // Missing compaction handle must not emit "Checking authentication".
        let mut startup = test_startup(None);
        startup.oauth_session = Some((OAuthProvider::Anthropic, cred.clone()));
        startup.request = Some(
            oauth_request(
                OAuthProvider::Anthropic,
                &cred,
                slim_core::OperatingMode::Auto,
                None,
                Some("claude-sonnet-4-6"),
                Duration::from_secs(30),
            )
            .expect("request"),
        );
        let (sink, control_rx, data_rx) = test_sink(16, 16);
        let mut next_run_id = 1u64;
        let mut active = None;
        start_idle_compaction(
            String::new(),
            &mut startup,
            &oauth,
            &sink,
            SharedContentStore::default(),
            &mut next_run_id,
            &mut active,
        )
        .await;
        let events: Vec<_> = control_rx.try_iter().chain(data_rx.try_iter()).collect();
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, UiEvent::ActivityChanged { .. })),
            "must not emit ActivityChanged when compaction is unavailable: {events:?}"
        );
        assert!(events.iter().any(|event| matches!(
            event,
            UiEvent::Notification { message } if message == "compaction is unavailable"
        )));

        // Failing request_manual after emitting "Checking authentication" must clear activity.
        let policy = slim_core::context::CompactionPolicy::default();
        let max_bytes = policy.manual_instructions_max_bytes;
        startup.options.compaction = Some(slim_core::context::CompactionHandle::new(policy));
        let (sink2, control_rx2, data_rx2) = test_sink(16, 16);
        start_idle_compaction(
            "x".repeat(max_bytes + 1),
            &mut startup,
            &oauth,
            &sink2,
            SharedContentStore::default(),
            &mut next_run_id,
            &mut active,
        )
        .await;
        let data_events: Vec<_> = data_rx2.try_iter().collect();
        let _control_events: Vec<_> = control_rx2.try_iter().collect();
        let activities: Vec<_> = data_events
            .iter()
            .filter_map(|event| match event {
                UiEvent::ActivityChanged { label } => Some(label.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(activities, vec!["Checking authentication", ""]);

        oauth.shutdown().await;
    }
}












