use super::governor::PendingCall;
use super::tool_schedule::{
    disjoint_ready_reads_for_mutations_with_context, is_serial_barrier_in_context,
    phase1_snapshot_indices_ready_with_context, phase1_snapshot_indices_with_context,
};
use super::*;

/// An executed batch, as `record_batch_results` consumes it.
pub(super) struct BatchRecord<'a> {
    pub(super) calls: &'a [ProviderToolCall],
    pub(super) results: &'a [ToolResult],
    pub(super) presentations: &'a [ToolPresentation],
    /// Calls whose evidence had been compacted away, consumed as reported.
    pub(super) reacquisitions: &'a mut std::collections::HashSet<String>,
    /// Journal position where the batch's events begin.
    pub(super) event_start: usize,
    /// Mid-run elision is skipped when an active stateful `previous_response_id`
    /// delta chain is preserving the remote prefix.
    pub(super) allow_elision: bool,
}

/// What recording a batch concluded.
pub(super) struct BatchOutcome {
    /// A repeated failed call must stop the run.
    pub(super) repeated_failure: bool,
    /// Earlier tool outputs were elided, so a usage figure recorded before
    /// the batch no longer describes the history.
    pub(super) elided: bool,
}

/// What every phase of one batch reads; borrowed for the whole batch.
struct BatchCtx<'a> {
    mode: crate::OperatingMode,
    cwd: &'a Path,
    batch_id: &'a str,
    calls: &'a [ProviderToolCall],
    /// Prepared once per batch. Shared, not copied, with the pool futures,
    /// which must own their input.
    prepared: &'a [Arc<PreparedToolInvocation>],
    /// Lazily memoized JSON object arguments shared across scheduling,
    /// barrier checks, and MCP dispatch.
    parsed_args: &'a super::tool_arguments::BatchParsedArgs,
}

/// Progress of one batch: a result slot per call, in call order.
struct BatchState {
    results: Vec<Option<ToolResult>>,
    next_seq: u64,
}

impl BatchState {
    fn store(&mut self, indices: &[usize], results: impl IntoIterator<Item = ToolResult>) {
        for (&index, result) in indices.iter().zip(results) {
            self.results[index] = Some(result);
        }
    }
}

/// The two kinds of parallel wave. They share admission and the pool but
/// differ in how a journal failure is handled while outcomes stream in.
#[derive(Clone, Copy)]
enum SegmentKind {
    /// Snapshot reads: a journal failure aborts the wave at once.
    ReadOnly,
    /// Independent file mutations: side effects are already underway, so a
    /// journal failure cancels the run but every outcome is still recorded.
    Mutation,
}

impl SegmentKind {
    fn label(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::Mutation => "mutation",
        }
    }

    fn fails_fast(self) -> bool {
        matches!(self, Self::ReadOnly)
    }
}

/// Handles the pool futures of one segment share.
struct PoolEnv {
    tools: ToolRegistry,
    code_intel: Option<Arc<dyn CodeIntelligence>>,
    cancellation: Option<CancellationToken>,
    mode: crate::OperatingMode,
    cwd: PathBuf,
    mcp: Option<Arc<McpManager>>,
    artifact_store: Option<ArtifactStore>,
    sensitive_values: Arc<[String]>,
    accepts_tool_result_images: bool,
    skill_discovery: Option<DiscoveryResult>,
    known_artifact_ids: Option<Arc<std::collections::HashSet<String>>>,
    subagents: Option<SubagentRegistry>,
    session_history_archive: Option<PathBuf>,
    mcp_progress_tx: Option<tokio::sync::mpsc::Sender<(usize, crate::mcp::McpProgress)>>,
}

/// One call handed to the pool, owning what its future needs.
struct PoolJob {
    /// Position inside the segment.
    slot: usize,
    /// Index inside the batch, reported by the start notice.
    index: usize,
    name: String,
    /// Redacted, as announced by `ToolStarted`.
    arguments: String,
    /// Unredacted raw arguments for external tools (`skill`, `artifact_read`,
    /// `history_recall`, `mcp`, `mcp__*`); empty for native workspace tools.
    raw_arguments: String,
    /// Memoized parsed JSON value for `mcp` gateway calls.
    parsed_args: Option<Arc<Value>>,
    /// Whether this MCP call is allowed under `mode` / `mcp_readonly_allowlist`.
    mcp_allowed: bool,
    prepared: Arc<PreparedToolInvocation>,
    speculative: Option<SpeculativeReadEntry>,
}

struct PoolRun {
    /// One slot per segment position; evidence aliases stay `None`.
    completed: Vec<Option<ToolExecutionOutcome>>,
    /// First journal failure of a `Mutation` wave, reported once every
    /// outcome is recorded. Always `None` for `ReadOnly`, which returns it.
    first_error: Option<ProviderError>,
}

fn is_inline_preparable_meta_tool(name: &str) -> bool {
    matches!(
        name,
        "codemode"
            | "batch_code"
            | "todo"
            | "subagent"
            | "subagent_control"
            | "artifact_read"
            | "history_recall"
    )
}

fn finalize_prepared_invocation(
    mode: crate::OperatingMode,
    mcp: Option<&crate::mcp::McpManager>,
    tuning_closed: bool,
    shell_may_run: bool,
    prepared: &mut PreparedToolInvocation,
) {
    // Parallel read and mutation waves execute `prepared` without
    // the per-call dispatch below, so the refusal travels with it.
    if let Some(refusal) = super::mode::code_mode_direct_refusal_for(mode, &prepared.name, mcp) {
        prepared.reject(&refusal);
    }
    if tuning_closed && prepared.error.is_none() && prepared.is_tuning_patch() {
        prepared.reject(TUNING_CLOSED_ERROR);
    }
    if shell_may_run {
        if let Some(spec) = prepared.spec.as_mut() {
            spec.cacheability = crate::tools::ToolCacheability::None;
            spec.replay_policy = crate::tools::ToolReplayPolicy::Never;
        }
    }
}

fn speculative_fs_epoch_matches(before: u64, now: u64) -> bool {
    before == 0 || now == 0 || before == now
}

/// Announces the start, runs the call and stamps its duration.
async fn run_pool_job(
    env: &PoolEnv,
    kind: SegmentKind,
    job: PoolJob,
    started_tx: tokio::sync::mpsc::Sender<ToolStartedNotice>,
) -> (usize, PoolOutcome) {
    let PoolJob {
        slot,
        index,
        name,
        arguments,
        raw_arguments,
        parsed_args,
        mcp_allowed,
        prepared,
        speculative,
    } = job;
    let started_at = Instant::now();
    let revision_before = env.tools.workspace_revision();
    if env
        .cancellation
        .as_ref()
        .is_some_and(CancellationToken::is_cancelled)
    {
        if let Some(entry) = speculative {
            entry.handle.abort();
        }
        return (
            slot,
            PoolOutcome {
                outcome: ToolExecutionOutcome {
                    result: ToolResult::fail(name, "cancelled before tool started"),
                    receipt: ToolExecutionReceipt::unobserved(
                        revision_before,
                        env.tools.workspace_revision(),
                        elapsed_micros(started_at),
                    ),
                },
                duration_ms: elapsed_millis(started_at),
                extra_artifacts: Vec::new(),
            },
        );
    }
    let _ = started_tx
        .send(ToolStartedNotice { index, arguments })
        .await;
    let mut extra_artifacts = Vec::new();
    let mut outcome = if name == "code_intel" {
        let daemon = crate::project_index::existing_for_workspace(&prepared.canonical_workspace);
        let current_fs_epoch = daemon.as_ref().map_or(0, |d| d.fs_epoch());
        if let Some(entry) = speculative {
            let valid_pre = prepared.error.is_none()
                && entry.revision_before == revision_before
                && speculative_fs_epoch_matches(entry.fs_epoch_before, current_fs_epoch)
                && (entry.fingerprint.is_empty() || entry.fingerprint == prepared.canonical_fingerprint);
            if valid_pre {
                let mut handle = entry.handle;
                let awaited = tokio::select! {
                    res = &mut handle => Some(res),
                    _ = CancellationToken::cancelled_or_pending(env.cancellation.clone()) => {
                        handle.abort();
                        None
                    }
                };
                if let Some(Ok(Some(SpeculativeOutcome::CodeIntel {
                    fingerprint,
                    mut result,
                    presentation,
                }))) = awaited
                {
                    let post_fs_epoch = daemon.as_ref().map_or(0, |d| d.fs_epoch());
                    if fingerprint == prepared.canonical_fingerprint
                        && env.tools.workspace_revision() == revision_before
                        && speculative_fs_epoch_matches(entry.fs_epoch_before, post_fs_epoch)
                        && result.success
                        && !env
                            .cancellation
                            .as_ref()
                            .is_some_and(CancellationToken::is_cancelled)
                    {
                        let admitted = super::native_code_intel::admit_code_intel_output(
                            &mut result,
                            &prepared,
                            presentation,
                        );
                        ToolExecutionOutcome {
                            result,
                            receipt: ToolExecutionReceipt {
                                presentation: admitted,
                                ..ToolExecutionReceipt::unobserved(
                                    revision_before,
                                    env.tools.workspace_revision(),
                                    elapsed_micros(started_at),
                                )
                            },
                        }
                    } else if env
                        .cancellation
                        .as_ref()
                        .is_some_and(CancellationToken::is_cancelled)
                    {
                        ToolExecutionOutcome {
                            result: ToolResult::fail(name.clone(), "cancelled"),
                            receipt: ToolExecutionReceipt::unobserved(
                                revision_before,
                                env.tools.workspace_revision(),
                                elapsed_micros(started_at),
                            ),
                        }
                    } else {
                        code_intel_outcome(env, &prepared, started_at, revision_before).await
                    }
                } else if awaited.is_none()
                    || env
                        .cancellation
                        .as_ref()
                        .is_some_and(CancellationToken::is_cancelled)
                {
                    ToolExecutionOutcome {
                        result: ToolResult::fail(name.clone(), "cancelled"),
                        receipt: ToolExecutionReceipt::unobserved(
                            revision_before,
                            env.tools.workspace_revision(),
                            elapsed_micros(started_at),
                        ),
                    }
                } else {
                    code_intel_outcome(env, &prepared, started_at, revision_before).await
                }
            } else {
                entry.handle.abort();
                code_intel_outcome(env, &prepared, started_at, revision_before).await
            }
        } else {
            code_intel_outcome(env, &prepared, started_at, revision_before).await
        }
    } else if name == "skill" {
        skill_pool_outcome(env, &prepared, raw_arguments, started_at, revision_before).await
    } else if name == "artifact_read" {
        artifact_read_pool_outcome(env, &prepared, raw_arguments, started_at, revision_before).await
    } else if name == "history_recall" {
        history_recall_pool_outcome(env, &prepared, raw_arguments, started_at, revision_before).await
    } else if name == "mcp" || super::native_mcp_direct::is_direct_mcp_call(&name) {
        let (mcp_outcome, blobs) = mcp_pool_outcome(
            env,
            index,
            &name,
            &raw_arguments,
            parsed_args.as_deref(),
            mcp_allowed,
            &prepared,
            started_at,
            revision_before,
        )
        .await;
        extra_artifacts = blobs;
        mcp_outcome
    } else if let Some(entry) = speculative {
        let daemon = crate::project_index::existing_for_workspace(&prepared.canonical_workspace);
        let current_fs_epoch = daemon.as_ref().map_or(0, |d| d.fs_epoch());
        let current_git_epoch = daemon.as_ref().map_or(0, |d| d.git_dirty_epoch());
        if prepared.error.is_none()
            && (entry.fingerprint.is_empty() || entry.fingerprint == prepared.canonical_fingerprint)
            && entry.revision_before == revision_before
            && env.tools.workspace_revision() == entry.revision_before
            && speculative_fs_epoch_matches(entry.fs_epoch_before, current_fs_epoch)
            && (name != "shell"
                || speculative_fs_epoch_matches(entry.git_dirty_epoch_before, current_git_epoch))
        {
            let mut handle = entry.handle;
            let awaited = tokio::select! {
                res = &mut handle => Some(res),
                _ = CancellationToken::cancelled_or_pending(env.cancellation.clone()) => {
                    handle.abort();
                    None
                }
            };
            match awaited {
                Some(Ok(Some(SpeculativeOutcome::Native {
                    fingerprint: fp,
                    outcome: spec_outcome,
                }))) => {
                    let post_fs_epoch = daemon.as_ref().map_or(0, |d| d.fs_epoch());
                    if fp == prepared.canonical_fingerprint
                        && env.tools.workspace_revision() == revision_before
                        && spec_outcome.receipt.revision_before == revision_before
                        && speculative_fs_epoch_matches(entry.fs_epoch_before, post_fs_epoch)
                        && spec_outcome.result.success
                        && !env
                            .cancellation
                            .as_ref()
                            .is_some_and(CancellationToken::is_cancelled)
                    {
                        spec_outcome
                    } else if env
                        .cancellation
                        .as_ref()
                        .is_some_and(CancellationToken::is_cancelled)
                    {
                        ToolExecutionOutcome {
                            result: ToolResult::fail(name.clone(), "cancelled"),
                            receipt: ToolExecutionReceipt::unobserved(
                                revision_before,
                                env.tools.workspace_revision(),
                                elapsed_micros(started_at),
                            ),
                        }
                    } else {
                        native_outcome(env, kind, &name, &prepared, started_at, revision_before).await
                    }
                }
                Some(Ok(Some(SpeculativeOutcome::ReadOnlyShell {
                    fingerprint: fp,
                    outcome: spec_outcome,
                }))) => {
                    let post_fs_epoch = daemon.as_ref().map_or(0, |d| d.fs_epoch());
                    let post_git_epoch = daemon.as_ref().map_or(0, |d| d.git_dirty_epoch());
                    if fp == prepared.canonical_fingerprint
                        && env.tools.workspace_revision() == revision_before
                        && spec_outcome.receipt.revision_before == revision_before
                        && speculative_fs_epoch_matches(entry.fs_epoch_before, post_fs_epoch)
                        && speculative_fs_epoch_matches(
                            entry.git_dirty_epoch_before,
                            post_git_epoch,
                        )
                        && spec_outcome.result.success
                        && !env
                            .cancellation
                            .as_ref()
                            .is_some_and(CancellationToken::is_cancelled)
                    {
                        spec_outcome
                    } else if env
                        .cancellation
                        .as_ref()
                        .is_some_and(CancellationToken::is_cancelled)
                    {
                        ToolExecutionOutcome {
                            result: ToolResult::fail(name.clone(), "cancelled"),
                            receipt: ToolExecutionReceipt::unobserved(
                                revision_before,
                                env.tools.workspace_revision(),
                                elapsed_micros(started_at),
                            ),
                        }
                    } else {
                        native_outcome(env, kind, &name, &prepared, started_at, revision_before).await
                    }
                }
                None => ToolExecutionOutcome {
                    result: ToolResult::fail(name.clone(), "cancelled"),
                    receipt: ToolExecutionReceipt::unobserved(
                        revision_before,
                        env.tools.workspace_revision(),
                        elapsed_micros(started_at),
                    ),
                },
                _ => {
                    if env
                        .cancellation
                        .as_ref()
                        .is_some_and(CancellationToken::is_cancelled)
                    {
                        ToolExecutionOutcome {
                            result: ToolResult::fail(name.clone(), "cancelled"),
                            receipt: ToolExecutionReceipt::unobserved(
                                revision_before,
                                env.tools.workspace_revision(),
                                elapsed_micros(started_at),
                            ),
                        }
                    } else {
                        native_outcome(env, kind, &name, &prepared, started_at, revision_before).await
                    }
                }
            }
        } else {
            entry.handle.abort();
            native_outcome(env, kind, &name, &prepared, started_at, revision_before).await
        }
    } else {
        native_outcome(env, kind, &name, &prepared, started_at, revision_before).await
    };
    if env
        .cancellation
        .as_ref()
        .is_some_and(CancellationToken::is_cancelled)
    {
        outcome.result.success = false;
    }
    (
        slot,
        PoolOutcome {
            outcome,
            duration_ms: elapsed_millis(started_at),
            extra_artifacts,
        },
    )
}

async fn skill_pool_outcome(
    env: &PoolEnv,
    prepared: &PreparedToolInvocation,
    raw_arguments: String,
    started_at: Instant,
    revision_before: u64,
) -> ToolExecutionOutcome {
    let result = if let Some(error) = &prepared.error {
        ToolResult::fail("skill", error.clone())
    } else if env
        .cancellation
        .as_ref()
        .is_some_and(CancellationToken::is_cancelled)
    {
        ToolResult::fail("skill", "cancelled")
    } else {
        let mode = env.mode;
        let cwd = env.cwd.clone();
        let cached = env.skill_discovery.clone();
        let native_work = env
            .cancellation
            .as_ref()
            .map(CancellationToken::track_native_work);
        tokio::task::spawn_blocking(move || {
            let _work = native_work;
            super::native_skill::run_skill_dispatch(mode, &cwd, &raw_arguments, cached)
        })
        .await
        .unwrap_or_else(|error| ToolResult::fail("skill", format!("skill task failed: {error}")))
    };
    ToolExecutionOutcome {
        result,
        receipt: ToolExecutionReceipt::unobserved(
            revision_before,
            env.tools.workspace_revision(),
            elapsed_micros(started_at),
        ),
    }
}

async fn artifact_read_pool_outcome(
    env: &PoolEnv,
    prepared: &PreparedToolInvocation,
    raw_arguments: String,
    started_at: Instant,
    revision_before: u64,
) -> ToolExecutionOutcome {
    let result = if let Some(error) = &prepared.error {
        ToolResult::fail("artifact_read", error.clone())
    } else if env
        .cancellation
        .as_ref()
        .is_some_and(CancellationToken::is_cancelled)
    {
        ToolResult::fail("artifact_read", "cancelled")
    } else {
        let store = env.artifact_store.clone();
        let accepts_images = env.accepts_tool_result_images;
        let known_ids = env.known_artifact_ids.clone().unwrap_or_default();
        let subagents = env.subagents.clone();
        let native_work = env
            .cancellation
            .as_ref()
            .map(CancellationToken::track_native_work);
        match tokio::task::spawn_blocking(move || {
            let _work = native_work;
            super::native_artifact::read_artifact_standalone(
                store.as_ref(),
                accepts_images,
                &known_ids,
                subagents.as_ref(),
                &raw_arguments,
                16 * 1024,
            )
        })
        .await
        {
            Ok(Ok((output, media))) => ToolResult {
                name: "artifact_read".to_owned(),
                success: true,
                output,
                artifact: None,
                media,
            },
            Ok(Err(error)) => ToolResult::fail("artifact_read", error),
            Err(error) => ToolResult::fail("artifact_read", format!("artifact_read task failed: {error}")),
        }
    };
    ToolExecutionOutcome {
        result,
        receipt: ToolExecutionReceipt::unobserved(
            revision_before,
            env.tools.workspace_revision(),
            elapsed_micros(started_at),
        ),
    }
}

async fn history_recall_pool_outcome(
    env: &PoolEnv,
    prepared: &PreparedToolInvocation,
    raw_arguments: String,
    started_at: Instant,
    revision_before: u64,
) -> ToolExecutionOutcome {
    let result = if let Some(error) = &prepared.error {
        ToolResult::fail("history_recall", error.clone())
    } else if env
        .cancellation
        .as_ref()
        .is_some_and(CancellationToken::is_cancelled)
    {
        ToolResult::fail("history_recall", "cancelled")
    } else {
        let archive = env.session_history_archive.clone();
        let native_work = env
            .cancellation
            .as_ref()
            .map(CancellationToken::track_native_work);
        match tokio::task::spawn_blocking(move || {
            let _work = native_work;
            super::native_history::run_history_recall_from_archive(archive.as_deref(), &raw_arguments)
        })
        .await
        {
            Ok(Ok(output)) => ToolResult::ok("history_recall", output),
            Ok(Err(error)) => ToolResult::fail("history_recall", error),
            Err(error) => ToolResult::fail("history_recall", format!("history_recall task failed: {error}")),
        }
    };
    ToolExecutionOutcome {
        result,
        receipt: ToolExecutionReceipt::unobserved(
            revision_before,
            env.tools.workspace_revision(),
            elapsed_micros(started_at),
        ),
    }
}

#[allow(clippy::too_many_arguments)]
async fn mcp_pool_outcome(
    env: &PoolEnv,
    index: usize,
    name: &str,
    raw_arguments: &str,
    parsed_args: Option<&Value>,
    mcp_allowed: bool,
    prepared: &PreparedToolInvocation,
    started_at: Instant,
    revision_before: u64,
) -> (ToolExecutionOutcome, Vec<crate::context::ArtifactHandle>) {
    let (mut result, mut blobs) = if let Some(error) = &prepared.error {
        (ToolResult::fail(name, error.clone()), Vec::new())
    } else if !mcp_allowed {
        (
            ToolResult::fail(name, format!("{name} is only available in Auto mode")),
            Vec::new(),
        )
    } else {
        let cancellation = env
            .cancellation
            .as_ref()
            .map(CancellationToken::mcp_cancellation)
            .unwrap_or_default();
        let render_env = super::native_mcp::render::RenderEnv {
            store: env.artifact_store.as_ref(),
            secrets: &env.sensitive_values,
            accepts_tool_result_images: env.accepts_tool_result_images,
        };
        let progress = env.mcp_progress_tx.as_ref().map(|tx| {
            let (sink, mut updates) = super::native_mcp::progress_channel();
            let tx = tx.clone();
            tokio::spawn(async move {
                while let Some(update) = updates.recv().await {
                    if tx.send((index, update)).await.is_err() {
                        break;
                    }
                }
            });
            sink
        });
        super::native_mcp_direct::run_mcp_route(
            env.mcp.clone(),
            name,
            raw_arguments,
            cancellation,
            progress,
            &render_env,
        )
        .await
    };
    if result.success {
        super::native_mcp::register_mcp_image_paths_async(&env.tools, &result.output).await;
    }
    let is_resource_listing = name == "mcp"
        && parsed_args.is_some_and(|v| {
            v.get("resources").and_then(Value::as_bool) == Some(true)
                || v.get("resource_templates").and_then(Value::as_bool) == Some(true)
        });
    let mcp_may_mutate = prepared.error.is_none()
        && mcp_allowed
        && !is_resource_listing
        && if super::native_mcp_direct::is_direct_mcp_call(name) {
            !env.mcp
                .as_ref()
                .is_some_and(|m| m.is_direct_tool_read_only(name))
        } else if let Some((server, tool)) = parsed_args.and_then(|v| {
            Some((
                v.get("server").and_then(Value::as_str)?,
                v.get("tool").and_then(Value::as_str)?,
            ))
        }) {
            !env.mcp
                .as_ref()
                .is_some_and(|m| m.is_tool_read_only(server, tool))
        } else {
            false
        };
    if mcp_may_mutate {
        env.tools
            .invalidate_after_opaque_shell(&prepared.canonical_workspace);
    }
    let effective_secrets = super::native_mcp::render::merge_mcp_secrets(
        &env.sensitive_values,
        env.mcp.as_deref(),
    );
    blobs.extend(
        super::native_mcp::bound_mcp_output_with_store(
            &effective_secrets,
            env.artifact_store.clone(),
            &mut result,
            !is_resource_listing,
        )
        .await,
    );
    (
        ToolExecutionOutcome {
            result,
            receipt: ToolExecutionReceipt::unobserved(
                revision_before,
                env.tools.workspace_revision(),
                elapsed_micros(started_at),
            ),
        },
        blobs,
    )
}

/// Code-intel runs outside the registry's synchronous executor.
async fn code_intel_outcome(
    env: &PoolEnv,
    prepared: &PreparedToolInvocation,
    started_at: Instant,
    revision_before: u64,
) -> ToolExecutionOutcome {
    let request = prepared_code_intel_request(prepared);
    let (mut result, semantic_presentation) =
        run_code_intel_request(env.code_intel.clone(), request, env.cancellation.clone()).await;
    // Keep the same admission feedback contract as native tools, including
    // batch calls, cache aliases, and the model-facing prompt copy.
    let presentation = super::native_code_intel::admit_code_intel_output(
        &mut result,
        prepared,
        semantic_presentation,
    );
    ToolExecutionOutcome {
        result,
        receipt: ToolExecutionReceipt {
            presentation,
            ..ToolExecutionReceipt::unobserved(
                revision_before,
                env.tools.workspace_revision(),
                elapsed_micros(started_at),
            )
        },
    }
}

/// Executes a prepared native tool directly on the async worker without
/// hopping to `tokio::task::spawn_blocking` (and without allocating an unused
/// progress channel) when served from the evidence cache or from a hot
/// `ProjectIndexDaemon` RAM slab entry (`read` / `list`).
fn try_execute_native_inline(
    tools: &ToolRegistry,
    prepared: &PreparedToolInvocation,
    cancellation: Option<&CancellationToken>,
) -> Option<ToolExecutionOutcome> {
    if cancellation.is_some_and(CancellationToken::is_cancelled) {
        return None;
    }
    let observed_workspace = prepared
        .spec
        .is_some_and(|spec| spec.dependency_scope == crate::tools::ToolDependencyScope::ObservedWorkspace);
    if !observed_workspace {
        if let Some(outcome) = tools.try_lookup_cached_evidence(prepared) {
            return Some(outcome);
        }
    }
    if prepared.error.is_some() || prepared.target_paths.len() != 1 {
        return None;
    }
    let abs = &prepared.target_paths[0];
    let slab_hot = match (prepared.name.as_str(), &prepared.arguments) {
        (
            "read",
            PreparedToolArguments::Read {
                offset,
                max_lines,
                outline: false,
                raw,
                ranges,
                symbols,
            },
        ) if ranges.is_empty() && symbols.is_empty() => {
            crate::project_index::existing_for_path(abs)
                .and_then(|daemon| daemon.peek_file_cached(abs))
                .is_some_and(|cached| {
                    !cached.has_nul
                        && cached.text.len() <= 256 * 1024
                        && (prepared.mode == crate::OperatingMode::Code
                            || *raw
                            || *offset > 1
                            || max_lines.is_some()
                            || cached.text.len() <= 10 * 1024)
                        && crate::provider::image_limits::detect_image_media_type(
                            cached.text.as_bytes(),
                        )
                        .is_none()
                })
        }
        ("list", PreparedToolArguments::List { cursor: None, .. }) => {
            crate::project_index::existing_for_path(abs)
                .and_then(|daemon| daemon.peek_dir_raw_cached(abs))
                .is_some()
        }
        _ => false,
    };
    if !slab_hot {
        return None;
    }
    Some(tools.execute_prepared_with_cancellation_and_progress(prepared, cancellation, |_| {}))
}

/// Runs a native tool on the blocking pool (or inline on the async worker for
/// evidence-cache and hot RAM-slab hits). The cancellation token tracks the
/// work until the blocking task really stops; a task that fails to join
/// becomes a failed result instead of aborting the segment.
async fn native_outcome(
    env: &PoolEnv,
    kind: SegmentKind,
    name: &str,
    prepared: &Arc<PreparedToolInvocation>,
    started_at: Instant,
    revision_before: u64,
) -> ToolExecutionOutcome {
    if let Some(outcome) = try_execute_native_inline(&env.tools, prepared, env.cancellation.as_ref())
    {
        return outcome;
    }
    let native_work = env
        .cancellation
        .as_ref()
        .map(CancellationToken::track_native_work);
    let tools = env.tools.clone();
    let blocking_prepared = Arc::clone(prepared);
    let cancellation = env.cancellation.clone();
    tokio::task::spawn_blocking(move || {
        let _native_work = native_work;
        tools.execute_prepared_with_cancellation_and_progress(
            &blocking_prepared,
            cancellation.as_ref(),
            |_| {},
        )
    })
    .await
    .unwrap_or_else(|error| ToolExecutionOutcome {
        result: ToolResult::fail(
            name.to_owned(),
            format!("{} tool task failed: {error}", kind.label()),
        ),
        receipt: ToolExecutionReceipt::unobserved(
            revision_before,
            env.tools.workspace_revision(),
            elapsed_micros(started_at),
        ),
    })
}

/// The leader's outcome, restated for an alias: no execution cost and the
/// alias's own admission prefix.
fn evidence_alias_outcome(
    leader: &ToolExecutionOutcome,
    leader_prepared: &PreparedToolInvocation,
    alias_prepared: &PreparedToolInvocation,
) -> ToolExecutionOutcome {
    let mut reused = leader.clone();
    reused.receipt.execution_us = 0;
    reused.receipt.finalization_us = 0;
    if let Some(presentation) = reused.receipt.presentation.take() {
        let from = crate::tools::admission_output_prefix(&leader_prepared.admission_notes)
            .unwrap_or_default();
        let to = crate::tools::admission_output_prefix(&alias_prepared.admission_notes)
            .unwrap_or_default();
        reused.receipt.presentation = Some(presentation.replace_prefix(from, to));
    }
    replace_admission_prefix(
        &mut reused.result.output,
        &leader_prepared.admission_notes,
        &alias_prepared.admission_notes,
    );
    reused
}

impl Runtime {
    /// Appends one tool message per executed call, reports reused evidence
    /// and folds each outcome into the loop guard.
    pub(super) async fn record_batch_results(
        &mut self,
        batch: BatchRecord<'_>,
        guard: &mut LoopGuard,
        messages: &mut Vec<ProviderMessage>,
        next_seq: &mut u64,
    ) -> Result<BatchOutcome, ProviderError> {
        let BatchRecord {
            calls,
            results,
            presentations,
            reacquisitions,
            event_start,
            allow_elision,
        } = batch;
        let mut repeated_failure_in_batch = false;
        let mut mutation_succeeded = false;
        let batch_advisory = self.run_guards.observe_batch_health(calls, results);
        let call_count = calls.len();
        for (call_index, ((call, result), presentation)) in
            calls.iter().zip(results.iter()).zip(presentations.iter()).enumerate()
        {
            let is_mutation = matches!(call.name.as_str(), "write" | "patch");
            let codemode_effects = matches!(call.name.as_str(), "codemode" | "batch_code")
                .then(|| self.codemode.effects_for(&call.id))
                .unwrap_or_default();
            let codemode_mutated = codemode_effects.mutated_workspace;
            let mutation_changed = is_mutation
                && self.app.events()[event_start..].iter().any(|event| {
                    matches!(&event.kind, crate::EventKind::CausalProgressObserved {
                        call_id, kind: crate::CausalProgressKind::WorkspaceChanged, ..
                    } if call_id.as_ref() == call.id)
                });
            let ok = result.success || mutation_changed;
            self.scratchpad
                .record_tool_outcome(&call.name, &call.arguments, ok, &result.output);
            let full_output = presentation.text.clone();
            // Cut to fit the request, the model did not receive all of it.
            let shown = full_output == result.output;
            let held = self.run_guards.was_held(&call.id);
            let tool_name = self.redact_sensitive(&call.name);
            let pointer = duplicate_pointer(&tool_name);
            let already_in_context = |text: &str| {
                pointer.len() < text.len()
                    && tool_output_already_in_context(messages, &tool_name, text)
            };
            let duplicate_in_active_context = result.success
                && result.media.is_empty()
                && (already_in_context(&full_output)
                    || (full_output != result.output && already_in_context(&result.output)));
            let full_output_bytes = if full_output == pointer {
                result.output.len() as u64
            } else {
                full_output.len() as u64
            };
            if ok {
                guard.record_success(&call.name);
                mutation_succeeded |= is_mutation || codemode_mutated;
                if codemode_effects.had_non_readonly_effect {
                    guard.record_success("write");
                    repeated_failure_in_batch = false;
                }
                if matches!(
                    call.name.as_str(),
                    "shell" | "write" | "patch" | "ask_question"
                ) {
                    repeated_failure_in_batch = false;
                }
            }
            let mut output = if duplicate_in_active_context {
                pointer
            } else {
                full_output
            };
            if let Some(note) = self.run_guards.settle(&call.id, result.success, shown) {
                output.push('\n');
                output.push_str(&note);
            }
            if duplicate_in_active_context {
                push_runtime_event(
                    &mut self.app,
                    next_seq,
                    crate::EventKind::ToolEvidenceReused {
                        original_bytes: full_output_bytes,
                        emitted_bytes: output.len() as u64,
                        post_compaction: false,
                    },
                )?;
            }
            if reacquisitions.remove(&call.id) && !duplicate_in_active_context {
                push_runtime_event(
                    &mut self.app,
                    next_seq,
                    crate::EventKind::ToolEvidenceReused {
                        original_bytes: 0,
                        emitted_bytes: 0,
                        post_compaction: true,
                    },
                )?;
            }
            if call_index + 1 == call_count {
                if let Some(advisory) = &batch_advisory {
                    if !output.is_empty() && !output.ends_with('\n') {
                        output.push('\n');
                    }
                    output.push_str(advisory);
                }
            }
            self.append_conversation_message(
                messages,
                ProviderMessage::tool(tool_name, self.redact_sensitive(&call.id), output)
                    .with_content_blocks(result.media.clone()),
            )?;
            // A volatile operation may change state even when it fails.
            // Use the existing causal boundary instead of treating its exit
            // status as proof that the workspace stayed unchanged.
            let then_run_id = format!("{}:then_run", call.id);
            let volatile_boundary = if matches!(call.name.as_str(), "codemode" | "batch_code") {
                codemode_effects.had_effect
            } else {
                self.app.events()[event_start..].iter().any(|event| {
                    matches!(&event.kind, crate::EventKind::CausalBoundaryObserved {
                        call_id, kind: crate::CausalBoundaryKind::PotentiallyVolatile, ..
                    } if call_id.as_ref() == call.id || call_id.as_ref() == then_run_id)
                })
            };
            let repeated_failure = if volatile_boundary {
                *guard = LoopGuard::default();
                repeated_failure_in_batch = false;
                false
            } else if ok || held {
                // A hold is the guard's answer, not a failure of the call:
                // the retry it invites must not count as a repetition.
                false
            } else {
                // Reuse the governor's prepared identity and dependency state.
                // Validation shells also use the observed workspace revision.
                let causal_identity =
                    self.app.events()[event_start..]
                        .iter()
                        .find_map(|event| match &event.kind {
                            crate::EventKind::CausalProgressObserved {
                                call_id,
                                call_fingerprint,
                                ..
                            }
                            | crate::EventKind::CausalAnomalyDetected {
                                call_id,
                                call_fingerprint,
                                ..
                            } if call_id.as_ref() == call.id => Some(call_fingerprint.as_ref()),
                            crate::EventKind::CausalBoundaryObserved {
                                call_id,
                                call_fingerprint,
                                ..
                            } if call_id.as_ref() == call.id => Some(call_fingerprint.as_ref()),
                            _ => None,
                        });
                let accepted = match causal_identity {
                    Some(fingerprint) => guard.accept_key(&call.name, fingerprint, &result.output),
                    None => guard.accept(&call.name, &call.arguments, &result.output),
                };
                !accepted
            };
            repeated_failure_in_batch |= repeated_failure;
        }
        let mut elided = false;
        if (mutation_succeeded || !self.prompt_cache_active) && allow_elision {
            let write_penalty = self.cache_write_penalty.max(1);
            let elision =
                elide_superseded_tool_outputs_with_penalty(messages, write_penalty);
            if elision.elided > 0 {
                elided = true;
                push_runtime_event(
                    &mut self.app,
                    next_seq,
                    crate::EventKind::ToolEvidenceElided {
                        count: u64::from(elision.elided),
                        original_bytes: elision.original_bytes,
                        emitted_bytes: elision.emitted_bytes,
                    },
                )?;
            }
        }
        Ok(BatchOutcome {
            repeated_failure: repeated_failure_in_batch,
            elided,
        })
    }

    pub(super) async fn prepare_provider_tool_invocations(
        &self,
        mode: crate::OperatingMode,
        cwd: &Path,
        calls: &[ProviderToolCall],
    ) -> Result<Vec<PreparedToolInvocation>, ProviderError> {
        if calls.is_empty() {
            return Ok(Vec::new());
        }
        let all_inline = calls
            .iter()
            .all(|call| is_inline_preparable_meta_tool(&call.name));
        if all_inline && calls.len() == 1 {
            let mut prepared = self.tools.prepare_invocation(
                mode,
                cwd,
                &calls[0].name,
                &calls[0].arguments,
            );
            finalize_prepared_invocation(
                mode,
                self.mcp.as_deref(),
                self.tuning_closed,
                self.shell_jobs.running(),
                &mut prepared,
            );
            return Ok(vec![prepared]);
        }
        // Identical (name, arguments) pairs prepare identically within a batch
        // and are aliased to one execution: prepare each once, expand by clone.
        // Reuse any invocation already prepared by `StreamSpeculator` during
        // streaming so `spawn_blocking` is skipped when all calls hit.
        let revision_now = self.tools.workspace_revision();
        let mut reused: Vec<Option<Arc<PreparedToolInvocation>>> = Vec::with_capacity(calls.len());
        let mut index_of: std::collections::HashMap<(&str, &str), usize> =
            std::collections::HashMap::with_capacity(calls.len());
        let mut distinct = Vec::with_capacity(calls.len());
        let mut remap: Vec<Option<usize>> = Vec::with_capacity(calls.len());
        for call in calls {
            let spec_hit = self
                .speculative_prepared
                .get(&call.id)
                .filter(|entry| {
                    entry.mode == mode
                        && entry.cwd == cwd
                        && entry.name == call.name
                        && entry.arguments == call.arguments
                        && entry.revision_before == revision_now
                })
                .map(|entry| Arc::clone(&entry.prepared));
            if let Some(hit) = spec_hit {
                reused.push(Some(hit));
                remap.push(None);
                continue;
            }
            reused.push(None);
            if let Some(&found) = index_of.get(&(call.name.as_str(), call.arguments.as_str())) {
                remap.push(Some(found));
            } else {
                index_of.insert(
                    (call.name.as_str(), call.arguments.as_str()),
                    distinct.len(),
                );
                distinct.push((call.name.clone(), call.arguments.clone()));
                remap.push(Some(distinct.len() - 1));
            }
        }
        let prepared = if distinct.is_empty() {
            Vec::new()
        } else if all_inline {
            self.tools.prepare_invocations(mode, cwd, &distinct)
        } else {
            let tools = self.tools.clone();
            let cwd = cwd.to_path_buf();
            tokio::task::spawn_blocking(move || tools.prepare_invocations(mode, cwd, &distinct))
                .await
                .map_err(|error| ProviderError::InvalidResponse {
                    message: format!("tool preparation task failed: {error}"),
                })?
        };
        let shell_may_run = self.shell_jobs.running()
            || prepared.iter().any(|p| {
                p.name == "shell"
                    && !super::speculative::is_allowlisted_readonly_shell_prepared(p)
            })
            || reused.iter().flatten().any(|p| {
                p.name == "shell"
                    && !super::speculative::is_allowlisted_readonly_shell_prepared(p)
            });
        Ok(reused
            .into_iter()
            .zip(remap)
            .map(|(hit, index)| {
                let mut prepared = match hit {
                    Some(arc) => (*arc).clone(),
                    None => prepared[index.expect("non-hit call has distinct index")].clone(),
                };
                finalize_prepared_invocation(
                    mode,
                    self.mcp.as_deref(),
                    self.tuning_closed,
                    shell_may_run,
                    &mut prepared,
                );
                prepared
            })
            .collect())
    }

    pub(super) async fn execute_provider_tool_batch(
        &mut self,
        mode: crate::OperatingMode,
        cwd: &Path,
        batch_id: &str,
        calls: &[ProviderToolCall],
        next_seq: u64,
        governor: &mut CausalGovernor,
    ) -> Result<(Vec<ToolResult>, u64), ProviderError> {
        // Even callers without a host token own their native work until it
        // stops. Dropping a blocking-task future is not a termination barrier.
        let previous = self.cancellation.clone();
        let cancellation = previous.clone().unwrap_or_default();
        self.cancellation = Some(cancellation.clone());
        let started = std::time::Instant::now();
        let mut result = self
            .execute_provider_tool_batch_inner(mode, cwd, batch_id, calls, next_seq, governor)
            .await;
        if result.is_ok() && !calls.is_empty() {
            let wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            if let Err(error) =
                super::events::persist_tool_batch(&self.app.run_journal, batch_id, calls, wall_ms)
            {
                result = Err(error);
            }
        }
        if result.is_err() || cancellation.is_cancelled() {
            cancellation.cancel();
            self.clear_speculative_reads();
            self.drain_pending_lsp_syncs().await;
            cancellation.wait_for_native_work().await;
        } else {
            self.clear_speculative_reads();
            self.drain_pending_lsp_syncs().await;
            // Managed jobs outlive a batch, but remain owned by the run.
            cancellation.wait_for_foreground_work().await;
        }
        self.cancellation = previous;
        result
    }

    pub(super) async fn execute_provider_tool_batch_inner(
        &mut self,
        mode: crate::OperatingMode,
        cwd: &Path,
        batch_id: &str,
        calls: &[ProviderToolCall],
        mut next_seq: u64,
        governor: &mut CausalGovernor,
    ) -> Result<(Vec<ToolResult>, u64), ProviderError> {
        if calls.is_empty() || self.is_cancelled() {
            return Ok((Vec::new(), next_seq));
        }
        if let Some(gate) = self.pause_gate.clone() {
            let cancel = self.cancellation.clone().unwrap_or_default();
            if !gate.wait_if_paused(&cancel).await {
                return Err(ProviderError::Cancelled);
            }
        }
        self.presentation_sources.clear();
        let prepared = self
            .prepare_and_announce(mode, cwd, batch_id, calls, &mut next_seq)
            .await?;
        let parsed_args = super::tool_arguments::BatchParsedArgs::new(calls.len());
        let ctx = BatchCtx {
            mode,
            cwd,
            batch_id,
            calls,
            prepared: &prepared,
            parsed_args: &parsed_args,
        };
        let mut st = BatchState {
            results: vec![None; calls.len()],
            next_seq,
        };
        // Independent snapshot reads (including read-only MCP, skill,
        // artifact_read, and history_recall) run first so unrelated reads do
        // not wait on a mutation; results stay in call order.
        let has_context_calls = ctx.calls.iter().any(|c| {
            c.name == "mcp"
                || super::native_mcp_direct::is_direct_mcp_call(&c.name)
                || c.name == "subagent"
        });
        let phase1 = if has_context_calls {
            phase1_snapshot_indices_with_context(
                &self.tools,
                ctx.prepared,
                ctx.calls,
                ctx.parsed_args,
                self.mcp.as_deref(),
            )
        } else {
            phase1_snapshot_indices(&self.tools, ctx.prepared)
        };
        self.execute_read_only_tool_segment(&ctx, &mut st, governor, &phase1)
            .await?;
        let mut index = 0;
        while index < calls.len() {
            if self.is_cancelled() {
                break;
            }
            if st.results[index].is_some() {
                index += 1;
                continue;
            }
            // Multiple `subagent` calls emitted together in one turn run concurrently (up to 6),
            // even when phase-1 snapshot reads or a `todo` update sit between them in the batch.
            if ctx.calls[index].name == "subagent" {
                let mut cluster = vec![index];
                let mut probe = index + 1;
                while probe < ctx.calls.len() {
                    if st.results[probe].is_some() {
                        probe += 1;
                        continue;
                    }
                    if ctx.calls[probe].name == "subagent" {
                        cluster.push(probe);
                    } else if ctx.calls[probe].name != "todo" {
                        break;
                    }
                    probe += 1;
                }
                if cluster.len() >= 2 {
                    let pending =
                        self.admit_cluster(&ctx, &cluster, governor, &mut st.next_seq)?;
                    let outcomes = self
                        .execute_subagent_cluster(ctx.batch_id, ctx.calls, &cluster, &mut st.next_seq)
                        .await?;
                    self.settle_cluster(
                        pending,
                        outcomes,
                        &mut st.results,
                        governor,
                        &mut st.next_seq,
                    )?;
                    index += 1;
                    continue;
                }
            }
            if ctx.prepared[index].error.is_none()
                && super::native_mcp_direct::is_direct_mcp_call(&ctx.calls[index].name)
                && self
                    .mcp
                    .as_ref()
                    .is_some_and(|manager| manager.is_direct_tool_read_only(&ctx.calls[index].name))
            {
                let mut cluster = vec![index];
                let mut probe = index + 1;
                while probe < ctx.calls.len() {
                    if st.results[probe].is_some() {
                        probe += 1;
                        continue;
                    }
                    let probe_name = &ctx.calls[probe].name;
                    if ctx.prepared[probe].error.is_none()
                        && super::native_mcp_direct::is_direct_mcp_call(probe_name)
                        && self
                            .mcp
                            .as_ref()
                            .is_some_and(|manager| manager.is_direct_tool_read_only(probe_name))
                    {
                        cluster.push(probe);
                        probe += 1;
                    } else {
                        break;
                    }
                }
                if cluster.len() >= 2 {
                    let pending =
                        self.admit_cluster(&ctx, &cluster, governor, &mut st.next_seq)?;
                    let outcomes = self
                        .execute_direct_mcp_cluster(
                            ctx.mode,
                            ctx.batch_id,
                            ctx.calls,
                            &cluster,
                            &mut st.next_seq,
                        )
                        .await?;
                    self.settle_cluster(
                        pending,
                        outcomes,
                        &mut st.results,
                        governor,
                        &mut st.next_seq,
                    )?;
                    index += 1;
                    continue;
                }
            }
            let cluster = independent_mutation_cluster(ctx.prepared, &st.results, index);
            let mutation_wave = if !cluster.is_empty() {
                cluster
            } else if is_file_mutation(&ctx.prepared[index])
                && !is_serial_barrier(&ctx.prepared[index])
            {
                vec![index]
            } else {
                Vec::new()
            };
            if !mutation_wave.is_empty() {
                let disjoint_reads = if has_context_calls {
                    disjoint_ready_reads_for_mutations_with_context(
                        &self.tools,
                        ctx.prepared,
                        ctx.calls,
                        ctx.parsed_args,
                        self.mcp.as_deref(),
                        &st.results,
                        &mutation_wave,
                    )
                } else {
                    disjoint_ready_reads_for_mutations(
                        &self.tools,
                        ctx.prepared,
                        &st.results,
                        &mutation_wave,
                    )
                };
                if mutation_wave.len() >= 2 || !disjoint_reads.is_empty() {
                    self.execute_combined_mutation_and_read_segment(
                        &ctx,
                        &mut st,
                        governor,
                        &mutation_wave,
                        &disjoint_reads,
                    )
                    .await?;
                    self.anticipate_ready_snapshots(&ctx, &mut st, governor)
                        .await?;
                    continue;
                }
            }
            if !self.run_single_call(&ctx, &mut st, governor, index).await? {
                break;
            }
            let finished = &ctx.prepared[index];
            let finished_parsed = (finished.name == "mcp")
                .then(|| {
                    ctx.parsed_args
                        .get(index, &ctx.calls[index].arguments)
                        .map(Arc::as_ref)
                })
                .flatten();
            index += 1;
            if is_file_mutation(finished)
                || is_serial_barrier_in_context(finished, finished_parsed, self.mcp.as_deref())
            {
                self.anticipate_ready_snapshots(&ctx, &mut st, governor)
                    .await?;
            }
        }
        if !self.is_cancelled() {
            let observations = governor.finish_turn();
            self.emit_governor_observations(observations, &mut st.next_seq)?;
        }
        let results = st.results.into_iter().flatten().collect();
        Ok((results, st.next_seq))
    }

    /// Preparation is pure: prepares the whole batch once and announces it.
    async fn prepare_and_announce(
        &mut self,
        mode: crate::OperatingMode,
        cwd: &Path,
        batch_id: &str,
        calls: &[ProviderToolCall],
        next_seq: &mut u64,
    ) -> Result<Vec<Arc<PreparedToolInvocation>>, ProviderError> {
        let mut prepared = self
            .prepare_provider_tool_invocations(mode, cwd, calls)
            .await?;
        let needs_blocking_guards = prepared.iter().any(|item| {
            if item.error.is_some() {
                return false;
            }
            match &item.arguments {
                PreparedToolArguments::Shell { .. } | PreparedToolArguments::Write { .. } => true,
                PreparedToolArguments::Read {
                    outline: false,
                    ranges,
                    symbols,
                    ..
                } if ranges.is_empty() && symbols.is_empty() => item
                    .target_paths
                    .first()
                    .and_then(|abs| {
                        crate::project_index::existing_for_path(abs)
                            .and_then(|d| d.peek_file_cached(abs))
                    })
                    .is_none(),
                _ => false,
            }
        });
        if needs_blocking_guards {
            let mut guards = std::mem::take(&mut self.run_guards);
            let call_ids: Vec<String> = calls.iter().map(|c| c.id.clone()).collect();
            let work = self
                .cancellation
                .as_ref()
                .map(CancellationToken::track_native_work);
            let (returned_guards, returned_prepared) =
                tokio::task::spawn_blocking(move || {
                    let _work = work;
                    guards.begin_batch();
                    for (call_id, p) in call_ids.iter().zip(prepared.iter_mut()) {
                        guards.admit(call_id, p);
                    }
                    (guards, prepared)
                })
                .await
                .map_err(|error| ProviderError::InvalidResponse {
                    message: format!("run guards task failed: {error}"),
                })?;
            self.run_guards = returned_guards;
            prepared = returned_prepared;
        } else {
            self.run_guards.begin_batch();
            for (call, prepared) in calls.iter().zip(prepared.iter_mut()) {
                self.run_guards.admit(&call.id, prepared);
            }
        }
        for call in calls {
            push_runtime_event(
                &mut self.app,
                next_seq,
                crate::EventKind::ToolPrepared {
                    batch_id: batch_id.into(),
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                },
            )?;
        }
        Ok(prepared.into_iter().map(Arc::new).collect())
    }

    /// Runs, as one parallel wave, the snapshot reads whose blocking
    /// mutations have completed. A wave of one gains nothing over the serial
    /// loop, which reaches that call next.
    async fn anticipate_ready_snapshots(
        &mut self,
        ctx: &BatchCtx<'_>,
        st: &mut BatchState,
        governor: &mut CausalGovernor,
    ) -> Result<(), ProviderError> {
        if self.is_cancelled() {
            return Ok(());
        }
        let has_context_calls = ctx.calls.iter().any(|c| {
            c.name == "mcp"
                || super::native_mcp_direct::is_direct_mcp_call(&c.name)
                || c.name == "subagent"
        });
        let ready = if has_context_calls {
            phase1_snapshot_indices_ready_with_context(
                &self.tools,
                ctx.prepared,
                ctx.calls,
                ctx.parsed_args,
                self.mcp.as_deref(),
                0,
                &st.results,
            )
        } else {
            phase1_snapshot_indices_ready(&self.tools, ctx.prepared, 0, &st.results)
        };
        if ready.len() >= 2 {
            self.execute_read_only_tool_segment(ctx, st, governor, &ready)
                .await?;
        }
        Ok(())
    }

    /// Runs one call on its own. `Ok(false)` means the run was cancelled
    /// while the call was executing.
    async fn run_single_call(
        &mut self,
        ctx: &BatchCtx<'_>,
        st: &mut BatchState,
        governor: &mut CausalGovernor,
        index: usize,
    ) -> Result<bool, ProviderError> {
        let call = &ctx.calls[index];
        let prepared = &*ctx.prepared[index];
        let mut pending = None;
        if !(matches!(call.name.as_str(), "codemode" | "batch_code") && prepared.error.is_none()) {
            let (call_pending, observations) =
                governor.observe_before_identified(prepared, ctx.batch_id, &call.id);
            self.emit_governor_observations(observations, &mut st.next_seq)?;
            pending = Some(call_pending);
        }
        push_runtime_event(
            &mut self.app,
            &mut st.next_seq,
            crate::EventKind::ToolAdmitted {
                batch_id: ctx.batch_id.into(),
                call_id: call.id.clone(),
                name: call.name.clone(),
            },
        )?;
        self.shell_ends_batch = st.results[index + 1..].iter().all(Option::is_some);
        let execution = self
            .execute_provider_tool_call(
                ctx.mode,
                ctx.cwd,
                ToolInvocation::provider(ctx.batch_id, call),
                prepared,
                governor,
                st.next_seq,
            )
            .await;
        let (outcome, following_seq) = match execution {
            Ok(completed) => completed,
            Err(ProviderError::Cancelled) if self.is_cancelled() => return Ok(false),
            Err(error) => return Err(error),
        };
        st.next_seq = following_seq;
        if let Some(pending) = pending {
            let observations = governor.observe_after(pending, &outcome.result, &outcome.receipt);
            self.emit_governor_observations(observations, &mut st.next_seq)?;
        }
        if let Some(presentation) = outcome.receipt.presentation.clone() {
            self.presentation_sources
                .insert((ctx.batch_id.to_owned(), call.id.clone()), presentation);
        }
        st.results[index] = Some(outcome.result);
        Ok(true)
    }

    /// Runs snapshot reads in parallel. Identical reusable evidence executes
    /// once; its aliases are answered from the leader. A journal failure
    /// aborts the wave immediately.
    async fn execute_read_only_tool_segment(
        &mut self,
        ctx: &BatchCtx<'_>,
        st: &mut BatchState,
        governor: &mut CausalGovernor,
        indices: &[usize],
    ) -> Result<(), ProviderError> {
        if indices.is_empty() {
            return Ok(());
        }
        let alias_of = evidence_reuse_aliases(indices.iter().map(|&index| &*ctx.prepared[index]));
        let Some(pending_calls) =
            self.admit_segment(ctx, governor, indices, &alias_of, &mut st.next_seq)?
        else {
            return Ok(());
        };
        if !self.pending_lsp_syncs.is_empty()
            && indices.iter().any(|&index| ctx.calls[index].name == "code_intel")
        {
            self.drain_pending_lsp_syncs().await;
        }
        let PoolRun { mut completed, .. } = self
            .drive_pool(
                ctx,
                indices,
                &alias_of,
                SegmentKind::ReadOnly,
                &mut st.next_seq,
            )
            .await?;
        self.emit_evidence_aliases(ctx, indices, &alias_of, &mut completed, &mut st.next_seq)?;
        let completed = completed
            .into_iter()
            .map(|outcome| outcome.expect("every read-only tool future yields one result"))
            .collect::<Vec<_>>();
        for (&index, outcome) in indices.iter().zip(&completed) {
            if let Some(presentation) = outcome.receipt.presentation.clone() {
                self.presentation_sources.insert(
                    (ctx.batch_id.to_owned(), ctx.calls[index].id.clone()),
                    presentation,
                );
            }
        }
        // Every call is observed before any observation is emitted.
        let observations = pending_calls
            .into_iter()
            .zip(&completed)
            .map(|(pending, outcome)| {
                governor.observe_after(pending, &outcome.result, &outcome.receipt)
            })
            .collect::<Vec<_>>();
        for call_observations in observations {
            self.emit_governor_observations(call_observations, &mut st.next_seq)?;
        }
        st.store(indices, completed.into_iter().map(|outcome| outcome.result));
        Ok(())
    }

    /// Runs file mutations on distinct files (plus any disjoint ready snapshot
    /// reads that touch no mutated path) in parallel. A journal failure cancels
    /// the run, but side effects are already underway: every outcome is still
    /// recorded and the first failure is returned last.
    async fn execute_combined_mutation_and_read_segment(
        &mut self,
        ctx: &BatchCtx<'_>,
        st: &mut BatchState,
        governor: &mut CausalGovernor,
        mutation_indices: &[usize],
        disjoint_read_indices: &[usize],
    ) -> Result<(), ProviderError> {
        let mut indices = Vec::with_capacity(mutation_indices.len() + disjoint_read_indices.len());
        indices.extend_from_slice(mutation_indices);
        indices.extend_from_slice(disjoint_read_indices);
        let alias_of = evidence_reuse_aliases(indices.iter().map(|&index| &*ctx.prepared[index]));
        let Some(pending_calls) =
            self.admit_segment(ctx, governor, &indices, &alias_of, &mut st.next_seq)?
        else {
            return Ok(());
        };
        if !self.pending_lsp_syncs.is_empty()
            && indices.iter().any(|&index| ctx.calls[index].name == "code_intel")
        {
            self.drain_pending_lsp_syncs().await;
        }
        let PoolRun {
            mut completed,
            first_error,
        } = self
            .drive_pool(
                ctx,
                &indices,
                &alias_of,
                SegmentKind::Mutation,
                &mut st.next_seq,
            )
            .await?;
        if first_error.is_none() {
            self.emit_evidence_aliases(ctx, &indices, &alias_of, &mut completed, &mut st.next_seq)?;
        }
        let completed = completed
            .into_iter()
            .enumerate()
            .filter_map(|(slot, outcome)| {
                if outcome.is_none() && first_error.is_some() && alias_of[slot] != slot {
                    None
                } else {
                    Some(outcome.expect("every wave call yields one result"))
                }
            })
            .collect::<Vec<_>>();
        let mut code_intel_sync_tasks = Vec::new();
        for (&index, outcome) in indices.iter().zip(&completed) {
            if let Some(presentation) = outcome.receipt.presentation.clone() {
                self.presentation_sources.insert(
                    (ctx.batch_id.to_owned(), ctx.calls[index].id.clone()),
                    presentation,
                );
            }
            if mutation_indices.contains(&index) {
                if let Some(task) = self.prepare_code_intel_sync_task(
                    ctx.cwd,
                    &ctx.calls[index].name,
                    &ctx.prepared[index],
                    outcome,
                ) {
                    code_intel_sync_tasks.push(task);
                }
            }
        }
        for task in code_intel_sync_tasks {
            self.pending_lsp_syncs.spawn(task);
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        for (pending, outcome) in pending_calls.into_iter().zip(&completed) {
            let observations = governor.observe_after(pending, &outcome.result, &outcome.receipt);
            self.emit_governor_observations(observations, &mut st.next_seq)?;
        }
        st.store(&indices, completed.into_iter().map(|outcome| outcome.result));
        Ok(())
    }

    /// Governor preflight and `ToolAdmitted` for every call of a segment, in
    /// call order. `None` when the run was cancelled after the preflight.
    fn admit_segment(
        &mut self,
        ctx: &BatchCtx<'_>,
        governor: &mut CausalGovernor,
        indices: &[usize],
        alias_of: &[usize],
        next_seq: &mut u64,
    ) -> Result<Option<Vec<PendingCall>>, ProviderError> {
        let preflights = indices
            .iter()
            .map(|&index| {
                governor.observe_before_identified(
                    &ctx.prepared[index],
                    ctx.batch_id,
                    &ctx.calls[index].id,
                )
            })
            .collect::<Vec<_>>();
        if self.is_cancelled() {
            return Ok(None);
        }
        let mut pending_calls = Vec::with_capacity(indices.len());
        for ((slot, &index), (pending, observations)) in indices.iter().enumerate().zip(preflights)
        {
            let call = &ctx.calls[index];
            self.emit_governor_observations(observations, next_seq)?;
            pending_calls.push(pending);
            push_runtime_event(
                &mut self.app,
                next_seq,
                crate::EventKind::ToolAdmitted {
                    batch_id: ctx.batch_id.into(),
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                },
            )?;
            // Evidence aliases have no executor future. Keep a lifecycle
            // block for those synthetic results; real leaders announce
            // ToolStarted from their pool future.
            if alias_of[slot] != slot {
                let arguments = self.redact_sensitive(&call.arguments);
                push_runtime_event(
                    &mut self.app,
                    next_seq,
                    crate::EventKind::ToolStarted {
                        batch_id: ctx.batch_id.into(),
                        call_id: call.id.clone(),
                        name: call.name.clone(),
                        arguments,
                    },
                )?;
            }
        }
        Ok(Some(pending_calls))
    }

    /// Executes every non-alias call of a segment concurrently, up to
    /// `BATCH_CONCURRENCY` at a time, and records lifecycle events as
    /// outcomes stream in.
    async fn drive_pool(
        &mut self,
        ctx: &BatchCtx<'_>,
        indices: &[usize],
        alias_of: &[usize],
        kind: SegmentKind,
        next_seq: &mut u64,
    ) -> Result<PoolRun, ProviderError> {
        let mut has_mcp_jobs = false;
        let mut has_skill_jobs = false;
        let mut has_artifact_read_jobs = false;
        let mut has_history_recall_jobs = false;
        for (slot, &index) in indices.iter().enumerate() {
            if alias_of[slot] != slot {
                continue;
            }
            let name = ctx.calls[index].name.as_str();
            if name == "mcp" || super::native_mcp_direct::is_direct_mcp_call(name) {
                has_mcp_jobs = true;
            } else if name == "skill" {
                has_skill_jobs = true;
            } else if name == "artifact_read" {
                has_artifact_read_jobs = true;
            } else if name == "history_recall" {
                has_history_recall_jobs = true;
            }
        }
        let mcp_secrets_gen = if has_mcp_jobs {
            self.sync_mcp_secrets_from(None)
        } else {
            None
        };
        let skill_discovery = if has_skill_jobs {
            self.cached_skill_discovery_async(ctx.cwd).await
        } else {
            None
        };
        let known_artifact_ids = if has_artifact_read_jobs {
            self.sync_known_artifact_ids_state();
            Some(Arc::new(self.known_artifact_ids.clone()))
        } else {
            None
        };
        let (mcp_progress_tx, mut mcp_progress_rx) = if has_mcp_jobs {
            let (tx, rx) = tokio::sync::mpsc::channel::<(usize, crate::mcp::McpProgress)>(32);
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let env = PoolEnv {
            tools: self.tools.clone(),
            code_intel: self.code_intel.clone(),
            cancellation: self.cancellation.clone(),
            mode: ctx.mode,
            cwd: ctx.cwd.to_path_buf(),
            mcp: has_mcp_jobs.then(|| self.mcp.clone()).flatten(),
            artifact_store: (has_mcp_jobs || has_artifact_read_jobs)
                .then(|| self.artifact_store.clone())
                .flatten(),
            sensitive_values: if has_mcp_jobs {
                Arc::from(self.sensitive_values.0.as_slice())
            } else {
                Arc::from(Vec::<String>::new())
            },
            accepts_tool_result_images: self.accepts_tool_result_images,
            skill_discovery,
            known_artifact_ids,
            subagents: has_artifact_read_jobs
                .then(|| self.subagents.clone())
                .flatten(),
            session_history_archive: has_history_recall_jobs
                .then(|| self.session_history_archive.clone())
                .flatten(),
            mcp_progress_tx,
        };
        for (slot, &index) in indices.iter().enumerate() {
            if alias_of[slot] != slot {
                if let Some(dup) = self.speculative_reads.remove(&ctx.calls[index].id) {
                    dup.handle.abort();
                }
            }
        }
        let jobs = indices
            .iter()
            .enumerate()
            .filter(|&(slot, _)| alias_of[slot] == slot)
            .map(|(slot, &index)| {
                let call = &ctx.calls[index];
                let is_mcp = call.name == "mcp"
                    || super::native_mcp_direct::is_direct_mcp_call(&call.name);
                let is_external = is_mcp
                    || matches!(
                        call.name.as_str(),
                        "skill" | "artifact_read" | "history_recall"
                    );
                let parsed_args = (call.name == "mcp")
                    .then(|| ctx.parsed_args.get_cloned(index, &call.arguments))
                    .flatten();
                let mcp_allowed = if is_mcp {
                    let allowed = self.is_mcp_call_allowed(ctx.mode, &call.name, &call.arguments);
                    if allowed && ctx.prepared[index].error.is_none() {
                        self.promote_mcp_direct_tool(&call.name, parsed_args.as_deref());
                    }
                    allowed
                } else {
                    false
                };
                PoolJob {
                    slot,
                    index,
                    name: call.name.clone(),
                    arguments: self.redact_sensitive(&call.arguments),
                    raw_arguments: if is_external {
                        call.arguments.clone()
                    } else {
                        String::new()
                    },
                    parsed_args,
                    mcp_allowed,
                    prepared: Arc::clone(&ctx.prepared[index]),
                    speculative: self.speculative_reads.remove(&call.id),
                }
            })
            .collect::<Vec<_>>();
        struct DeferWaveSyncGuard {
            journal: Option<Arc<std::sync::Mutex<crate::session::ManualRunJournal>>>,
            active: bool,
        }
        impl Drop for DeferWaveSyncGuard {
            fn drop(&mut self) {
                if self.active {
                    if let Some(journal) = &self.journal {
                        if let Ok(mut guard) = lock_journal(journal) {
                            guard.set_defer_wave_sync(false);
                        }
                    }
                    self.active = false;
                }
            }
        }
        let coalesce_mutation_sync = matches!(kind, SegmentKind::Mutation) && jobs.len() >= 2;
        if coalesce_mutation_sync {
            if let Some(journal) = &self.app.run_journal {
                if let Ok(mut guard) = lock_journal(journal) {
                    guard.set_defer_wave_sync(true);
                }
            }
        }
        let mut defer_wave_guard = DeferWaveSyncGuard {
            journal: self.app.run_journal.clone(),
            active: coalesce_mutation_sync,
        };
        let (started_tx, mut started_rx) =
            tokio::sync::mpsc::channel::<ToolStartedNotice>(indices.len().max(1));
        let mut outcomes = futures_util::stream::iter(
            jobs.into_iter()
                .map(|job| run_pool_job(&env, kind, job, started_tx.clone())),
        )
        .buffer_unordered(BATCH_CONCURRENCY);
        let mut completed = std::iter::repeat_with(|| None)
            .take(indices.len())
            .collect::<Vec<Option<ToolExecutionOutcome>>>();
        let mut first_error = None;
        loop {
            let next = tokio::select! {
                Some(notice) = started_rx.recv() => {
                    if let Err(error) = push_tool_started_notice(
                        &mut self.app,
                        next_seq,
                        ctx.batch_id,
                        ctx.calls,
                        notice,
                    ) {
                        if let Some(cancellation) = &self.cancellation {
                            cancellation.cancel();
                        }
                        if kind.fails_fast() {
                            return Err(error);
                        }
                        first_error.get_or_insert(error);
                    }
                    continue;
                }
                Some((call_idx, update)) = async {
                    match mcp_progress_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    let preview = super::native_mcp::progress_preview(&update);
                    let inv = ToolInvocation::provider(ctx.batch_id, &ctx.calls[call_idx]);
                    if let Err(error) = push_tool_progress(
                        &mut self.app,
                        next_seq,
                        &self.sensitive_values.0,
                        inv,
                        &preview,
                    ) {
                        if let Some(cancellation) = &self.cancellation {
                            cancellation.cancel();
                        }
                        if kind.fails_fast() {
                            return Err(error);
                        }
                        first_error.get_or_insert(error);
                    }
                    continue;
                }
                next = outcomes.next() => next,
            };
            if let Err(error) = drain_tool_started_notices(
                &mut self.app,
                next_seq,
                ctx.batch_id,
                ctx.calls,
                &mut started_rx,
            ) {
                if let Some(cancellation) = &self.cancellation {
                    cancellation.cancel();
                }
                if kind.fails_fast() {
                    return Err(error);
                }
                first_error.get_or_insert(error);
            }
            if let Some(rx) = mcp_progress_rx.as_mut() {
                while let Ok((call_idx, update)) = rx.try_recv() {
                    let preview = super::native_mcp::progress_preview(&update);
                    let inv = ToolInvocation::provider(ctx.batch_id, &ctx.calls[call_idx]);
                    if let Err(error) = push_tool_progress(
                        &mut self.app,
                        next_seq,
                        &self.sensitive_values.0,
                        inv,
                        &preview,
                    ) {
                        if let Some(cancellation) = &self.cancellation {
                            cancellation.cancel();
                        }
                        if kind.fails_fast() {
                            return Err(error);
                        }
                        first_error.get_or_insert(error);
                    }
                }
            }
            let Some((slot, mut pool)) = next else {
                break;
            };
            if has_mcp_jobs {
                self.sync_mcp_secrets_from(mcp_secrets_gen);
            }
            for handle in pool.extra_artifacts.drain(..) {
                let carrier = ToolResult {
                    artifact: Some(handle),
                    ..ToolResult::ok("mcp", "")
                };
                if let Err(error) = self.record_existing_artifact(&carrier, next_seq) {
                    if kind.fails_fast() {
                        return Err(error);
                    }
                    first_error.get_or_insert(error);
                }
            }
            self.redact_sensitive_in_place(&mut pool.outcome.result.output);
            if let Err(error) = self.emit_pool_completion(
                ctx.batch_id,
                &ctx.calls[indices[slot]].id,
                &pool,
                next_seq,
                kind.fails_fast(),
            ) {
                if kind.fails_fast() {
                    return Err(error);
                }
                if let Some(token) = &env.cancellation {
                    token.cancel();
                }
                first_error.get_or_insert(error);
            }
            completed[slot] = Some(pool.outcome);
        }
        if coalesce_mutation_sync {
            defer_wave_guard.active = false;
            if let Some(journal) = &self.app.run_journal {
                let flush_res = lock_journal(journal).and_then(|mut guard| {
                    guard.set_defer_wave_sync(false);
                    guard.sync_barrier().map_err(journal_error)
                });
                if let Err(error) = flush_res {
                    first_error.get_or_insert(error);
                }
            }
        }
        if let Err(error) = drain_tool_started_notices(
            &mut self.app,
            next_seq,
            ctx.batch_id,
            ctx.calls,
            &mut started_rx,
        ) {
            if kind.fails_fast() {
                return Err(error);
            }
            first_error.get_or_insert(error);
        }
        Ok(PoolRun {
            completed,
            first_error,
        })
    }

    /// `ToolOutput`, the receipt's structured facts and `ToolFinished` for
    /// one pool outcome. With `fail_fast` the first journal failure stops the
    /// sequence; otherwise all three are attempted and the first failure is
    /// returned.
    fn emit_pool_completion(
        &mut self,
        batch_id: &str,
        call_id: &str,
        pool: &PoolOutcome,
        next_seq: &mut u64,
        fail_fast: bool,
    ) -> Result<(), ProviderError> {
        let outcome = &pool.outcome;
        let output = push_runtime_event(
            &mut self.app,
            next_seq,
            crate::EventKind::ToolOutput {
                batch_id: batch_id.into(),
                call_id: call_id.into(),
                name: outcome.result.name.clone(),
                output: outcome.result.output.clone(),
            },
        );
        if fail_fast && output.is_err() {
            return output;
        }
        let edit_diff = self.redacted_edit_diff(outcome.receipt.edit_diff.as_ref());
        let facts = push_tool_result_facts(
            &mut self.app,
            next_seq,
            batch_id,
            call_id,
            &outcome.result.name,
            outcome.receipt.process.as_ref(),
            edit_diff,
        );
        if fail_fast && facts.is_err() {
            return facts;
        }
        let finished = push_runtime_event(
            &mut self.app,
            next_seq,
            crate::EventKind::ToolFinished {
                batch_id: batch_id.into(),
                call_id: call_id.into(),
                name: outcome.result.name.clone(),
                success: outcome.result.success,
                duration_ms: pool.duration_ms,
            },
        );
        output.and(facts).and(finished)
    }

    /// Answers each evidence alias from its leader's outcome: output, then
    /// finish, with zero duration.
    fn emit_evidence_aliases(
        &mut self,
        ctx: &BatchCtx<'_>,
        indices: &[usize],
        alias_of: &[usize],
        completed: &mut [Option<ToolExecutionOutcome>],
        next_seq: &mut u64,
    ) -> Result<(), ProviderError> {
        for (slot, &index) in indices.iter().enumerate() {
            let leader = alias_of[slot];
            if leader == slot {
                continue;
            }
            let reused = evidence_alias_outcome(
                completed[leader]
                    .as_ref()
                    .expect("evidence leader completed"),
                &ctx.prepared[indices[leader]],
                &ctx.prepared[index],
            );
            let call = &ctx.calls[index];
            push_runtime_event(
                &mut self.app,
                next_seq,
                crate::EventKind::ToolOutput {
                    batch_id: ctx.batch_id.into(),
                    call_id: call.id.clone(),
                    name: reused.result.name.clone(),
                    output: reused.result.output.clone(),
                },
            )?;
            push_runtime_event(
                &mut self.app,
                next_seq,
                crate::EventKind::ToolFinished {
                    batch_id: ctx.batch_id.into(),
                    call_id: call.id.clone(),
                    name: reused.result.name.clone(),
                    success: reused.result.success,
                    duration_ms: 0,
                },
            )?;
            completed[slot] = Some(reused);
        }
        Ok(())
    }

    pub(super) fn emit_governor_observations(
        &mut self,
        observations: Vec<GovernorObservation>,
        next_seq: &mut u64,
    ) -> Result<(), ProviderError> {
        for observation in observations {
            push_runtime_event(&mut self.app, next_seq, observation.into())?;
        }
        Ok(())
    }

    fn admit_cluster(
        &mut self,
        ctx: &BatchCtx<'_>,
        cluster: &[usize],
        governor: &mut CausalGovernor,
        next_seq: &mut u64,
    ) -> Result<Vec<(usize, PendingCall)>, ProviderError> {
        let mut pending = Vec::with_capacity(cluster.len());
        for &ci in cluster {
            let call = &ctx.calls[ci];
            let (call_pending, observations) =
                governor.observe_before_identified(&ctx.prepared[ci], ctx.batch_id, &call.id);
            self.emit_governor_observations(observations, next_seq)?;
            pending.push((ci, call_pending));
            push_runtime_event(
                &mut self.app,
                next_seq,
                crate::EventKind::ToolAdmitted {
                    batch_id: ctx.batch_id.into(),
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                },
            )?;
        }
        Ok(pending)
    }

    fn settle_cluster(
        &mut self,
        mut pending: Vec<(usize, PendingCall)>,
        outcomes: Vec<(usize, ToolResult)>,
        results: &mut [Option<ToolResult>],
        governor: &mut CausalGovernor,
        next_seq: &mut u64,
    ) -> Result<(), ProviderError> {
        let rev = self.tools.workspace_revision();
        for (ci, res) in outcomes {
            if let Some(pos) = pending.iter().position(|(p_idx, _)| *p_idx == ci) {
                let (_, call_pending) = pending.swap_remove(pos);
                let receipt = ToolExecutionReceipt::unobserved(rev, rev, 0);
                let observations = governor.observe_after(call_pending, &res, &receipt);
                self.emit_governor_observations(observations, next_seq)?;
            }
            results[ci] = Some(res);
        }
        Ok(())
    }

    pub(super) async fn execute_provider_tool_call(
        &mut self,
        mode: crate::OperatingMode,
        cwd: &Path,
        invocation: ToolInvocation<'_>,
        prepared: &PreparedToolInvocation,
        governor: &mut CausalGovernor,
        next_seq: u64,
    ) -> Result<(ToolExecutionOutcome, u64), ProviderError> {
        let started_at = Instant::now();
        let revision_before = self.tools.workspace_revision();
        let mcp_enabled = self
            .mcp
            .as_ref()
            .is_some_and(|manager| manager.has_enabled_servers());
        let envelope_refusal = if invocation.name == "ask_question" && !self.can_ask(mode) {
            Some("ask_question is not available in this mode".to_owned())
        } else if invocation.name == "shell_job" && !mode.allows_mutation() {
            Some("shell_job is only available in Auto or Code mode".to_owned())
        } else if invocation.name == "batch_code" && !super::codemode::batch_code_enabled() {
            Some("batch_code is disabled in this session".to_owned())
        } else if invocation.name == "codemode"
            && !mode.allows_mutation()
            && self.frozen_tools_override.is_none()
        {
            Some("codemode is not available in Read-only or Plan mode".to_owned())
        } else {
            None
        };
        if let Some(refusal) = envelope_refusal
            .or_else(|| {
                super::mode::code_mode_direct_refusal_for(
                    mode,
                    invocation.name,
                    self.mcp.as_deref(),
                )
            })
            .or_else(|| super::mode::auto_mode_codemode_refusal(mode, invocation.name, mcp_enabled))
        {
            self.ensure_not_cancelled()?;
            let mut following = next_seq;
            let begun = self.begin_tool(invocation, &mut following)?;
            let mut result = ToolResult::fail(invocation.name, refusal);
            self.finish_tool(invocation, &mut result, begun, &mut following, None)?;
            return Ok((
                ToolExecutionOutcome {
                    result,
                    receipt: ToolExecutionReceipt::unobserved(
                        revision_before,
                        self.tools.workspace_revision(),
                        elapsed_micros(started_at),
                    ),
                },
                following,
            ));
        }
        if invocation.name == "shell_job" || (invocation.name == "shell" && mode.allows_mutation())
        {
            return self
                .execute_managed_shell(mode, invocation, prepared, next_seq)
                .await;
        }
        let (result, following) = if invocation.name == "ask_question" {
            self.execute_ask_question(invocation, next_seq).await?
        } else if invocation.name == "artifact_read" {
            self.execute_artifact_read(invocation, next_seq)?
        } else if invocation.name == "history_recall" {
            self.execute_history_recall(invocation, next_seq)?
        } else if invocation.name == "todo" {
            self.execute_todo(mode, invocation, next_seq)?
        } else if invocation.name == "skill" {
            self.execute_skill(mode, cwd, invocation, next_seq).await?
        } else if invocation.name == "code_intel" {
            if !self.pending_lsp_syncs.is_empty() {
                self.drain_pending_lsp_syncs().await;
            }
            self.execute_code_intel(invocation, prepared, next_seq)
                .await?
        } else if invocation.name == "mcp"
            || super::native_mcp_direct::is_direct_mcp_call(invocation.name)
        {
            self.execute_mcp(mode, invocation, next_seq).await?
        } else if matches!(invocation.name, "codemode" | "batch_code") {
            self.execute_codemode_with_governor(mode, cwd, invocation, next_seq, Some(governor))
                .await?
        } else if invocation.name == "subagent" {
            self.execute_subagent(invocation, next_seq).await?
        } else if invocation.name == "subagent_control" {
            self.execute_subagent_control(invocation, next_seq).await?
        } else {
            let (outcome, following) = self
                .execute_tool_call_async(invocation, prepared, next_seq)
                .await?;
            // Queue async LSP didChange/didSave sync into `pending_lsp_syncs`;
            // drained before `code_intel` or at batch teardown.
            if let Some(task) =
                self.prepare_code_intel_sync_task(cwd, invocation.name, prepared, &outcome)
            {
                self.pending_lsp_syncs.spawn(task);
            }
            return Ok((outcome, following));
        };
        Ok((
            ToolExecutionOutcome {
                result,
                receipt: ToolExecutionReceipt::unobserved(
                    revision_before,
                    self.tools.workspace_revision(),
                    elapsed_micros(started_at),
                ),
            },
            following,
        ))
    }

    pub fn execute_tool(
        &mut self,
        mode: crate::OperatingMode,
        cwd: impl AsRef<Path>,
        name: &str,
        arguments: &str,
        next_seq: u64,
    ) -> Result<(ToolResult, u64), ProviderError> {
        self.tools
            .configure_artifacts(self.artifact_store.clone(), &self.sensitive_values.0);
        let batch_id = format!("slim-batch-direct-{next_seq}");
        let call_id = format!("slim-call-direct-{next_seq}");
        if name == "artifact_read" {
            return self.execute_artifact_read(
                ToolInvocation {
                    batch_id: &batch_id,
                    call_id: &call_id,
                    name,
                    arguments,
                },
                next_seq,
            );
        }
        if name == "history_recall" {
            return self.execute_history_recall(
                ToolInvocation {
                    batch_id: &batch_id,
                    call_id: &call_id,
                    name,
                    arguments,
                },
                next_seq,
            );
        }
        let cwd = cwd.as_ref();
        let prepared = self.tools.prepare_invocation(mode, cwd, name, arguments);
        self.execute_tool_call(
            ToolInvocation {
                batch_id: &batch_id,
                call_id: &call_id,
                name,
                arguments,
            },
            &prepared,
            next_seq,
        )
    }

    pub(super) async fn execute_tool_call_async(
        &mut self,
        invocation: ToolInvocation<'_>,
        prepared: &PreparedToolInvocation,
        next_seq: u64,
    ) -> Result<(ToolExecutionOutcome, u64), ProviderError> {
        self.ensure_not_cancelled()?;
        let mut following_seq = next_seq;
        let started_at = self.begin_tool(invocation, &mut following_seq)?;
        if let Some(spec) = self.speculative_reads.remove(invocation.call_id) {
            let revision_now = self.tools.workspace_revision();
            let daemon =
                crate::project_index::existing_for_workspace(&prepared.canonical_workspace);
            let current_fs_epoch = daemon.as_ref().map_or(0, |d| d.fs_epoch());
            let current_git_epoch = daemon.as_ref().map_or(0, |d| d.git_dirty_epoch());
            if prepared.error.is_none()
                && spec.revision_before == revision_now
                && speculative_fs_epoch_matches(spec.fs_epoch_before, current_fs_epoch)
                && (invocation.name != "shell"
                    || speculative_fs_epoch_matches(spec.git_dirty_epoch_before, current_git_epoch))
                && (spec.fingerprint.is_empty() || spec.fingerprint == prepared.canonical_fingerprint)
            {
                let mut handle = spec.handle;
                let awaited = tokio::select! {
                    res = &mut handle => Some(res),
                    _ = CancellationToken::cancelled_or_pending(self.cancellation.clone()) => {
                        if let Some(cancel) = &self.speculative_cancel {
                            cancel.cancel();
                        }
                        handle.abort();
                        None
                    }
                };
                match awaited {
                    Some(Ok(Some(SpeculativeOutcome::Native {
                        fingerprint: fp,
                        mut outcome,
                    }))) => {
                        let post_fs_epoch = daemon.as_ref().map_or(0, |d| d.fs_epoch());
                        if fp == prepared.canonical_fingerprint
                            && self.tools.workspace_revision() == revision_now
                            && outcome.receipt.revision_before == revision_now
                            && speculative_fs_epoch_matches(spec.fs_epoch_before, post_fs_epoch)
                            && outcome.result.success
                        {
                            if self.is_cancelled() {
                                mark_cancelled_tool_outcome(&mut outcome);
                            }
                            self.finish_tool(
                                invocation,
                                &mut outcome.result,
                                started_at,
                                &mut following_seq,
                                Some(&outcome.receipt),
                            )?;
                            return Ok((outcome, following_seq));
                        }
                    }
                    Some(Ok(Some(SpeculativeOutcome::ReadOnlyShell {
                        fingerprint: fp,
                        mut outcome,
                    }))) => {
                        let post_fs_epoch = daemon.as_ref().map_or(0, |d| d.fs_epoch());
                        let post_git_epoch = daemon.as_ref().map_or(0, |d| d.git_dirty_epoch());
                        if fp == prepared.canonical_fingerprint
                            && self.tools.workspace_revision() == revision_now
                            && outcome.receipt.revision_before == revision_now
                            && speculative_fs_epoch_matches(spec.fs_epoch_before, post_fs_epoch)
                            && speculative_fs_epoch_matches(
                                spec.git_dirty_epoch_before,
                                post_git_epoch,
                            )
                            && outcome.result.success
                        {
                            if self.is_cancelled() {
                                mark_cancelled_tool_outcome(&mut outcome);
                            }
                            self.finish_tool(
                                invocation,
                                &mut outcome.result,
                                started_at,
                                &mut following_seq,
                                Some(&outcome.receipt),
                            )?;
                            return Ok((outcome, following_seq));
                        }
                    }
                    _ => {}
                }
            } else {
                spec.handle.abort();
            }
        }
        if let Some(mut outcome) =
            try_execute_native_inline(&self.tools, prepared, self.cancellation.as_ref())
        {
            if self.is_cancelled() {
                mark_cancelled_tool_outcome(&mut outcome);
            }
            if let Some(fused_shell) = outcome.receipt.fused_shell.as_mut() {
                self.redact_sensitive_in_place(&mut fused_shell.1.output);
            }
            self.finish_tool(
                invocation,
                &mut outcome.result,
                started_at,
                &mut following_seq,
                Some(&outcome.receipt),
            )?;
            return Ok((outcome, following_seq));
        }
        let tools = self.tools.clone();
        let fallback_tools = tools.clone();
        let revision_before = tools.workspace_revision();
        let prepared = prepared.clone();
        let cancellation = self.cancellation.clone();
        let result_name = invocation.name.to_owned();
        let (progress_tx, mut progress_rx) = tokio::sync::mpsc::unbounded_channel();
        let native_work = cancellation
            .as_ref()
            .map(CancellationToken::track_native_work);
        let task = tokio::task::spawn_blocking(move || {
            let _native_work = native_work;
            tools.execute_prepared_with_cancellation_and_progress(
                &prepared,
                cancellation.as_ref(),
                |progress| {
                    let _ = progress_tx.send(progress);
                },
            )
        });
        tokio::pin!(task);
        let mut progress_error = None;
        let mut progress_open = true;
        let mut outcome = loop {
            tokio::select! {
                joined = &mut task => {
                    break joined.unwrap_or_else(|error| ToolExecutionOutcome {
                        result: ToolResult::fail(result_name.clone(), format!("native tool task failed: {error}")),
                        receipt: ToolExecutionReceipt::unobserved(
                            revision_before,
                            fallback_tools.workspace_revision(),
                            elapsed_micros(started_at),
                        ),
                    });
                }
                progress = progress_rx.recv(), if progress_open => {
                    let Some(progress) = progress else {
                        progress_open = false;
                        continue;
                    };
                    if progress_error.is_none() {
                        if let Err(error) = push_tool_progress(
                            &mut self.app,
                            &mut following_seq,
                            &self.sensitive_values.0,
                            invocation,
                            &progress.preview,
                        ) {
                            // Only here, while the task still runs, does a
                            // failed push stop the call.
                            if let Some(cancellation) = &self.cancellation {
                                cancellation.cancel();
                            }
                            progress_error = Some(error);
                        }
                    }
                }
            }
        };
        while let Ok(progress) = progress_rx.try_recv() {
            if progress_error.is_some() {
                break;
            }
            if let Err(error) = push_tool_progress(
                &mut self.app,
                &mut following_seq,
                &self.sensitive_values.0,
                invocation,
                &progress.preview,
            ) {
                progress_error = Some(error);
            }
        }
        if let Some(error) = progress_error {
            return Err(error);
        }
        if self.is_cancelled() {
            mark_cancelled_tool_outcome(&mut outcome);
        }
        if let Some(fused_shell) = outcome.receipt.fused_shell.as_mut() {
            self.redact_sensitive_in_place(&mut fused_shell.1.output);
        }
        self.finish_tool(
            invocation,
            &mut outcome.result,
            started_at,
            &mut following_seq,
            Some(&outcome.receipt),
        )?;
        Ok((outcome, following_seq))
    }

    pub(super) fn execute_tool_call(
        &mut self,
        invocation: ToolInvocation<'_>,
        prepared: &PreparedToolInvocation,
        next_seq: u64,
    ) -> Result<(ToolResult, u64), ProviderError> {
        self.ensure_not_cancelled()?;
        let mut following_seq = next_seq;
        let started_at = self.begin_tool(invocation, &mut following_seq)?;
        let mut progress_error = None;
        // Disjoint field borrows: the progress sink writes `app` while the
        // registry executes, so no handle swap or value clone is needed.
        let mut outcome = self.tools.execute_prepared_with_cancellation_and_progress(
            prepared,
            self.cancellation.as_ref(),
            |progress| {
                if progress_error.is_some() {
                    return;
                }
                if let Err(error) = push_tool_progress(
                    &mut self.app,
                    &mut following_seq,
                    &self.sensitive_values.0,
                    invocation,
                    &progress.preview,
                ) {
                    progress_error = Some(error);
                }
            },
        );
        if let Some(error) = progress_error {
            return Err(error);
        }
        // Tool cancellation is cooperative: the process may already have
        // produced a side effect, but the ledger must still close the
        // ToolStarted phase with output and a terminal ToolFinished event.
        if self.is_cancelled() {
            outcome.result.success = false;
        }
        self.finish_tool(
            invocation,
            &mut outcome.result,
            started_at,
            &mut following_seq,
            Some(&outcome.receipt),
        )?;
        Ok((outcome.result, following_seq))
    }

    /// Opens one tool lifecycle: `ToolStarted` with redacted arguments.
    /// Returns the start instant for `finish_tool`'s duration.
    pub(super) fn begin_tool(
        &mut self,
        invocation: ToolInvocation<'_>,
        seq: &mut u64,
    ) -> Result<Instant, ProviderError> {
        let arguments = self.redact_sensitive(invocation.arguments);
        push_runtime_event(
            &mut self.app,
            seq,
            crate::EventKind::ToolStarted {
                batch_id: invocation.batch_id.into(),
                call_id: invocation.call_id.into(),
                name: invocation.name.into(),
                arguments,
            },
        )?;
        Ok(Instant::now())
    }

    /// Closes one tool lifecycle. Redacts `result.output` in place so the
    /// event, the returned result and any artifact written from it agree,
    /// then emits `ToolOutput`, the receipt's structured facts (native
    /// tools only) and `ToolFinished`.
    pub(super) fn finish_tool(
        &mut self,
        invocation: ToolInvocation<'_>,
        result: &mut ToolResult,
        started_at: Instant,
        seq: &mut u64,
        receipt: Option<&ToolExecutionReceipt>,
    ) -> Result<(), ProviderError> {
        let duration_ms = elapsed_millis(started_at);
        self.redact_sensitive_in_place(&mut result.output);
        self.record_existing_artifact(result, seq)?;
        push_runtime_event(
            &mut self.app,
            seq,
            crate::EventKind::ToolOutput {
                batch_id: invocation.batch_id.into(),
                call_id: invocation.call_id.into(),
                name: invocation.name.into(),
                output: result.output.clone(),
            },
        )?;
        if let Some(receipt) = receipt {
            let edit_diff = self.redacted_edit_diff(receipt.edit_diff.as_ref());
            push_tool_result_facts(
                &mut self.app,
                seq,
                invocation.batch_id,
                invocation.call_id,
                &result.name,
                receipt.process.as_ref(),
                edit_diff,
            )?;
        }
        push_runtime_event(
            &mut self.app,
            seq,
            crate::EventKind::ToolFinished {
                batch_id: invocation.batch_id.into(),
                call_id: invocation.call_id.into(),
                name: invocation.name.into(),
                success: result.success,
                duration_ms,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::super::native_subagent::{SubagentRegistry, SubagentRunArgs, SubagentSpawner};
    use super::super::temp_root::TempRoot;
    use super::*;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    struct ParallelProbeSpawner {
        active: Arc<AtomicUsize>,
        peak: Arc<AtomicUsize>,
    }

    impl SubagentSpawner for ParallelProbeSpawner {
        fn run(
            &self,
            args: SubagentRunArgs,
        ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'static>> {
            let active = Arc::clone(&self.active);
            let peak = Arc::clone(&self.peak);
            Box::pin(async move {
                let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(cur, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(60)).await;
                active.fetch_sub(1, Ordering::SeqCst);
                Ok(format!("done:{}", args.prompt))
            })
        }
    }

    #[tokio::test]
    async fn subagent_calls_separated_by_snapshot_read_still_run_in_parallel() {
        let root = TempRoot::new("subagent-interleaved-read");
        std::fs::write(root.join("note.txt"), "hello\n").unwrap();
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let reg = SubagentRegistry::new();
        reg.set_spawner(
            Arc::new(ParallelProbeSpawner {
                active: Arc::clone(&active),
                peak: Arc::clone(&peak),
            }),
            crate::OperatingMode::Auto,
        );
        let mut rt = Runtime::new();
        rt.set_subagents(reg);

        let calls = vec![
            ProviderToolCall {
                id: "s1".into(),
                name: "subagent".into(),
                arguments: r#"{"role":"A","prompt":"task-a","readonly":true}"#.into(),
            },
            ProviderToolCall {
                id: "r1".into(),
                name: "read".into(),
                arguments: r#"{"path":"note.txt"}"#.into(),
            },
            ProviderToolCall {
                id: "s2".into(),
                name: "subagent".into(),
                arguments: r#"{"role":"B","prompt":"task-b","readonly":true}"#.into(),
            },
            ProviderToolCall {
                id: "t1".into(),
                name: "todo".into(),
                arguments: r#"{"todos":[{"title":"split the work","status":"in_progress"}]}"#.into(),
            },
            ProviderToolCall {
                id: "s3".into(),
                name: "subagent".into(),
                arguments: r#"{"role":"C","prompt":"task-c","readonly":true}"#.into(),
            },
        ];
        let mut governor = CausalGovernor::default();
        let (results, _) = rt
            .execute_provider_tool_batch(
                crate::OperatingMode::Auto,
                &root,
                "batch-1",
                &calls,
                1,
                &mut governor,
            )
            .await
            .unwrap();
        assert_eq!(results.len(), 5);
        // The todo has no capability bridge in this runtime; only its place in the batch matters.
        assert!(
            results.iter().all(|r| r.success || r.name == "todo"),
            "{results:?}"
        );
        assert!(results[0].output.contains("task-a"));
        assert!(results[1].output.contains("hello"));
        assert!(results[2].output.contains("task-b"));
        assert!(results[4].output.contains("task-c"));
        assert!(
            peak.load(Ordering::SeqCst) >= 3,
            "subagents across a phase-1 read and a todo update must overlap"
        );
    }

    #[tokio::test]
    async fn speculative_read_is_reused_when_valid_and_discarded_on_revision_change() {
        let root = TempRoot::new("speculative-read-reuse");
        std::fs::write(root.join("fast.txt"), "from-disk\n").unwrap();

        let mut rt = Runtime::new();
        let prep = rt.tools.prepare_invocation(
            crate::OperatingMode::ReadOnly,
            &root,
            "read",
            r#"{"path":"fast.txt"}"#,
        );
        let fp = prep.canonical_fingerprint.clone();
        let rev = rt.tools.workspace_revision();

        // Inject a pre-resolved speculative outcome with a distinctive marker so we can
        // prove the pool consumed the speculative handle instead of hitting disk again.
        let mut fake_outcome =
            rt.tools
                .execute_prepared_with_cancellation_and_progress(&prep, None, |_| {});
        fake_outcome.result.output = "speculative-hit\n".into();
        let handle = tokio::spawn(async move {
            Some(SpeculativeOutcome::Native {
                fingerprint: fp.clone(),
                outcome: fake_outcome,
            })
        });
        rt.speculative_reads.insert(
            "call-hit".into(),
            SpeculativeReadEntry {
                fingerprint: prep.canonical_fingerprint.clone(),
                revision_before: rev,
                fs_epoch_before: 0,
                git_dirty_epoch_before: 0,
                handle,
            },
        );

        let calls = vec![ProviderToolCall {
            id: "call-hit".into(),
            name: "read".into(),
            arguments: r#"{"path":"fast.txt"}"#.into(),
        }];
        let mut governor = CausalGovernor::default();
        let (results, _) = rt
            .execute_provider_tool_batch(
                crate::OperatingMode::ReadOnly,
                &root,
                "b1",
                &calls,
                1,
                &mut governor,
            )
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].output, "speculative-hit\n");
        assert!(rt.speculative_reads.is_empty());

        // Stale revision must ignore speculative outcome and execute fresh read.
        let fp2 = prep.canonical_fingerprint.clone();
        let mut stale_outcome =
            rt.tools
                .execute_prepared_with_cancellation_and_progress(&prep, None, |_| {});
        stale_outcome.result.output = "stale-hit\n".into();
        stale_outcome.receipt.revision_before = rev.saturating_add(99);
        let stale_handle = tokio::spawn(async move {
            Some(SpeculativeOutcome::Native {
                fingerprint: fp2,
                outcome: stale_outcome,
            })
        });
        rt.speculative_reads.insert(
            "call-miss".into(),
            SpeculativeReadEntry {
                fingerprint: prep.canonical_fingerprint,
                revision_before: rev.saturating_add(99),
                fs_epoch_before: 0,
                git_dirty_epoch_before: 0,
                handle: stale_handle,
            },
        );
        let calls2 = vec![ProviderToolCall {
            id: "call-miss".into(),
            name: "read".into(),
            arguments: r#"{"path":"fast.txt"}"#.into(),
        }];
        let (results2, _) = rt
            .execute_provider_tool_batch(
                crate::OperatingMode::ReadOnly,
                &root,
                "b2",
                &calls2,
                10,
                &mut governor,
            )
            .await
            .unwrap();
        assert_eq!(results2[0].output, "from-disk\n");
    }

    #[tokio::test]
    async fn meta_and_codemode_prepare_runs_inline_and_applies_mode_refusals() {
        let root = TempRoot::new("tool-batch-inline-prepare");
        let rt = Runtime::new();
        let single_codemode = vec![ProviderToolCall {
            id: "cm-1".into(),
            name: "codemode".into(),
            arguments: r#"{"code":"return 1;"}"#.into(),
        }];
        let prepared = rt
            .prepare_provider_tool_invocations(crate::OperatingMode::Code, &root, &single_codemode)
            .await
            .unwrap();
        assert_eq!(prepared.len(), 1);
        assert_eq!(prepared[0].name, "codemode");
        assert!(prepared[0].error.is_none());

        let meta_batch = vec![
            ProviderToolCall {
                id: "t1".into(),
                name: "todo".into(),
                arguments: r#"{"todos":[]}"#.into(),
            },
            ProviderToolCall {
                id: "bc1".into(),
                name: "batch_code".into(),
                arguments: r#"{"code":"return 2;"}"#.into(),
            },
        ];
        let prepared_meta = rt
            .prepare_provider_tool_invocations(crate::OperatingMode::Code, &root, &meta_batch)
            .await
            .unwrap();
        assert_eq!(prepared_meta.len(), 2);
        assert!(prepared_meta[0].error.is_none());
        // `batch_code` is not directly callable in Code mode, so refusal must still apply.
        assert!(prepared_meta[1].error.is_some());
    }

    #[tokio::test]
    async fn speculative_readonly_shell_is_consumed_in_pool_without_double_execution() {
        let root = TempRoot::new("tool-batch-spec-ro-shell");
        let mut rt = Runtime::new();
        let args = r#"{"command":"git status"}"#;
        let prep = rt
            .tools
            .prepare_invocation(crate::OperatingMode::Auto, &root, "shell", args);
        let rev = rt.tools.workspace_revision();
        let fp = prep.canonical_fingerprint.clone();
        let spec_outcome = ToolExecutionOutcome {
            result: ToolResult::ok("shell", "speculative-git-status\n"),
            receipt: ToolExecutionReceipt::unobserved(rev, rev, 12),
        };
        let handle = tokio::spawn(async move {
            Some(SpeculativeOutcome::ReadOnlyShell {
                fingerprint: fp,
                outcome: spec_outcome,
            })
        });
        rt.speculative_reads.insert(
            "call-shell-ro".into(),
            SpeculativeReadEntry {
                fingerprint: prep.canonical_fingerprint.clone(),
                revision_before: rev,
                fs_epoch_before: 0,
                git_dirty_epoch_before: 0,
                handle,
            },
        );

        let env = PoolEnv {
            tools: rt.tools.clone(),
            code_intel: None,
            cancellation: None,
            mode: crate::OperatingMode::Auto,
            cwd: root.to_path_buf(),
            mcp: None,
            artifact_store: None,
            sensitive_values: Arc::from(Vec::<String>::new()),
            accepts_tool_result_images: true,
            skill_discovery: None,
            known_artifact_ids: None,
            subagents: None,
            session_history_archive: None,
            mcp_progress_tx: None,
        };
        let (started_tx, _started_rx) = tokio::sync::mpsc::channel(4);
        let job = PoolJob {
            slot: 0,
            index: 0,
            name: "shell".into(),
            arguments: args.into(),
            raw_arguments: String::new(),
            parsed_args: None,
            mcp_allowed: false,
            prepared: Arc::new(prep),
            speculative: rt.speculative_reads.remove("call-shell-ro"),
        };
        let (slot, pool) = run_pool_job(&env, SegmentKind::ReadOnly, job, started_tx).await;
        assert_eq!(slot, 0);
        assert!(pool.outcome.result.success);
        assert_eq!(pool.outcome.result.output, "speculative-git-status\n");
    }

    #[tokio::test]
    async fn prepare_provider_tool_invocations_reuses_speculative_prepared_entries() {
        let root = TempRoot::new("tool-batch-reuse-prepared");
        std::fs::write(root.join("a.txt"), "hello\n").unwrap();
        let mut rt = Runtime::new();
        let args = r#"{"path":"a.txt"}"#;
        let rev = rt.tools.workspace_revision();
        let mut pre = rt
            .tools
            .prepare_invocation(crate::OperatingMode::ReadOnly, &root, "read", args);
        pre.admission_notes.push("from-speculative-prepared".into());
        rt.speculative_prepared.insert(
            "call-1".into(),
            SpeculativePreparedEntry {
                mode: crate::OperatingMode::ReadOnly,
                cwd: root.to_path_buf(),
                name: "read".into(),
                arguments: args.into(),
                revision_before: rev,
                prepared: Arc::new(pre),
            },
        );
        let calls = vec![ProviderToolCall {
            id: "call-1".into(),
            name: "read".into(),
            arguments: args.into(),
        }];
        let prepared = rt
            .prepare_provider_tool_invocations(crate::OperatingMode::ReadOnly, &root, &calls)
            .await
            .unwrap();
        assert_eq!(prepared.len(), 1);
        assert!(prepared[0]
            .admission_notes
            .iter()
            .any(|n| n == "from-speculative-prepared"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn phase1_runs_readonly_mcp_skill_artifact_and_history_concurrently_with_reads() {
        use crate::mcp::{
            McpConnection, McpError, McpExposure, McpManager, McpServerSpec, McpToolSummary,
            McpTransport,
        };
        use crate::session::{DurableEntry, DurableRepo, DurableSessionHeader, JsonlRepo};

        struct BarrierMcpConn {
            barrier: tokio::sync::Barrier,
            in_flight: AtomicUsize,
            peak: AtomicUsize,
        }

        #[async_trait::async_trait]
        impl McpConnection for BarrierMcpConn {
            async fn request(&self, _method: &str, params: Value) -> Result<Value, McpError> {
                let cur = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                self.peak.fetch_max(cur, Ordering::SeqCst);
                tokio::time::timeout(Duration::from_secs(2), self.barrier.wait())
                    .await
                    .map_err(|_| McpError::Protocol("readonly MCP calls did not overlap in Phase 1".into()))?;
                self.in_flight.fetch_sub(1, Ordering::SeqCst);
                let tag = params["arguments"]["tag"].as_str().unwrap_or("ok");
                Ok(json!({"content": [{"type": "text", "text": format!("mcp:{tag}")}]}))
            }

            async fn notify(&self, _method: &str, _params: Value) {}

            fn is_closed(&self) -> bool {
                false
            }
        }

        let root = TempRoot::new("phase1-mixed-ro");
        std::fs::write(root.join("readme.txt"), "hello-file\n").unwrap();

        let store = ArtifactStore::new(root.join(".artifacts")).unwrap();
        let handle = store.put("note", b"artifact-payload").unwrap();

        let archive_path = root.join("session.jsonl");
        let header = DurableSessionHeader::new(
            "sess-phase1",
            root.to_string_lossy().into_owned(),
            "2026-12-14T00:00:00Z",
            None,
            None,
        );
        let mut repo = JsonlRepo::create(&archive_path, header).unwrap();
        repo.append(DurableRecord::Entry {
            seq: 1,
            entry: DurableEntry::from_provider_message(
                "e1".into(),
                None,
                "op1".into(),
                ProviderMessage::user("remember needle-token"),
            )
            .unwrap(),
        })
        .unwrap();

        let conn = Arc::new(BarrierMcpConn {
            barrier: tokio::sync::Barrier::new(2),
            in_flight: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
        });
        let manager = Arc::new(McpManager::new(
            Default::default(),
            root.to_path_buf(),
            Default::default(),
        ));
        let mut spec = McpServerSpec::new(
            "docs",
            McpTransport::Stdio {
                command: "controlled-test-connection".into(),
                args: Vec::new(),
                env: Default::default(),
            },
        );
        spec.options.exposure = McpExposure::Direct;
        manager.insert_connection(
            spec,
            conn.clone(),
            vec![McpToolSummary {
                name: "fetch".into(),
                description: Some("Read-only fetch".into()),
                schema: json!({"type": "object"}),
                output_schema: None,
                read_only_hint: true,
                destructive_hint: false,
                idempotent_hint: true,
            }],
        );
        let _ = manager.direct_tool_definitions();

        let mut rt = Runtime::new();
        rt.set_mcp_manager(Some(manager));
        rt.artifact_store = Some(store);
        rt.restored_artifact_ids.insert(handle.id.clone());
        rt.set_session_history_archive(Some(archive_path));

        let calls = vec![
            ProviderToolCall {
                id: "c0".into(),
                name: "read".into(),
                arguments: r#"{"path":"readme.txt"}"#.into(),
            },
            ProviderToolCall {
                id: "c1".into(),
                name: "mcp".into(),
                arguments: r#"{"server":"docs","tool":"fetch","arguments":{"tag":"gw"}}"#.into(),
            },
            ProviderToolCall {
                id: "c2".into(),
                name: "skill".into(),
                arguments: r#"{"list":true}"#.into(),
            },
            ProviderToolCall {
                id: "c3".into(),
                name: "artifact_read".into(),
                arguments: json!({"id": handle.id}).to_string(),
            },
            ProviderToolCall {
                id: "c4".into(),
                name: "history_recall".into(),
                arguments: r#"{"query":"needle-token"}"#.into(),
            },
            ProviderToolCall {
                id: "c5".into(),
                name: "mcp__docs__fetch".into(),
                arguments: r#"{"tag":"direct"}"#.into(),
            },
        ];

        let mut governor = CausalGovernor::default();
        let (results, _) = rt
            .execute_provider_tool_batch(
                crate::OperatingMode::Auto,
                &root,
                "b-phase1",
                &calls,
                1,
                &mut governor,
            )
            .await
            .unwrap();
        assert_eq!(results.len(), 6);
        assert!(results.iter().all(|r| r.success), "{results:?}");
        assert_eq!(results[0].output, "hello-file\n");
        assert_eq!(results[1].output, "mcp:gw");
        assert!(results[3].output.contains("artifact-payload"));
        assert!(results[4].output.contains("needle-token"));
        assert_eq!(results[5].output, "mcp:direct");
        assert!(
            conn.peak.load(Ordering::SeqCst) >= 2,
            "gateway and direct read-only MCP calls must overlap in Phase 1"
        );
    }

    #[test]
    fn inline_native_fast_path_serves_evidence_cache_and_hot_ram_slab() {
        let root = TempRoot::new("inline-slab-fast-path");
        std::fs::write(root.join("hot.txt"), "cached-in-ram\n").unwrap();
        let canonical = std::fs::canonicalize(&root).unwrap();
        let daemon = crate::project_index::for_workspace(&canonical).unwrap();
        // Warm RAM slab for hot.txt and root dir.
        let _ = daemon.read_file_cached(&canonical.join("hot.txt")).unwrap();
        let _ = daemon.list_dir_raw_cached(&canonical).unwrap();

        let tools = ToolRegistry::default();
        let read_prep = tools.prepare_invocation(
            crate::OperatingMode::ReadOnly,
            &canonical,
            "read",
            r#"{"path":"hot.txt"}"#,
        );
        let first = try_execute_native_inline(&tools, &read_prep, None)
            .expect("hot RAM slab read executes inline");
        assert!(first.result.success);
        assert_eq!(first.result.output, "cached-in-ram\n");

        // Second call hits evidence cache inline.
        let second = try_execute_native_inline(&tools, &read_prep, None)
            .expect("evidence cache read executes inline");
        assert!(second.result.success);
        assert_eq!(second.result.output, "cached-in-ram\n");

        let list_prep = tools.prepare_invocation(
            crate::OperatingMode::ReadOnly,
            &canonical,
            "list",
            r#"{"path":"."}"#,
        );
        let listed = try_execute_native_inline(&tools, &list_prep, None)
            .expect("hot RAM slab list executes inline");
        assert!(listed.result.success);
        assert!(listed.result.output.contains("hot.txt"));
    }
}
