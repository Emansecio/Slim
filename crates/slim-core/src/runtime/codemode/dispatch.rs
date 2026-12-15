//! Concurrent dispatch of a cell's tool calls. Snapshot reads, glob,
//! code_intel and MCP calls run in parallel, up to the scheduler's limit
//! ([`MAX_PARALLEL_CALLS`] in Code mode; Auto runs read-only MCP calls up to
//! its own limit and every other MCP call alone); native
//! file mutations on distinct paths run in parallel waves once prior reads
//! finish; `shell`, `then_run` mutations, and same-path mutations wait their
//! turn and run alone. Calls start in request order.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use futures_util::future::BoxFuture;
use tokio::task::{JoinError, JoinSet};

use super::*;
use crate::workspace_files::{glob_workspace_files_with_daemon, GlobListing};

pub(super) const MAX_PARALLEL_CALLS: usize = 12;

#[derive(Clone, Debug)]
pub(super) struct ReadManySpec {
    pub raw_path: String,
    pub resolved_path: Option<PathBuf>,
    pub offset: usize,
    pub max_lines: Option<usize>,
    pub outline: bool,
    pub symbols: Vec<String>,
    pub ranges: Vec<(usize, usize)>,
    pub raw: bool,
}

#[derive(Clone, Debug)]
pub(super) enum OutlineManyInput {
    Paths(Vec<String>),
    Glob {
        subpath: Option<String>,
        pattern: String,
        max_files: usize,
    },
}

#[derive(Clone, Debug)]
pub(super) enum Concurrency {
    Shared {
        coalesce_key: Option<String>,
        read_paths: Vec<String>,
    },
    FileMutation { path_key: String },
    Exclusive,
}

/// A call the program asked for, not yet started.
pub(super) struct Job {
    pub ticket: u32,
    /// As the program named it: `mcp.server.tool` or `slim.<tool>`.
    pub name: String,
    /// Tool-budget slots the call uses, as `tool_call_slots` counts them.
    pub slots: usize,
    pub allow_non_zero: bool,
    pub structured: bool,
    pub raw_arguments: Option<String>,
    pub target: Target,
}

pub(super) enum Target {
    Mcp {
        manager: Arc<McpManager>,
        server: String,
        tool: String,
        arguments: Value,
        read_only: bool,
        /// Runs alone (Auto) instead of alongside other calls.
        exclusive: bool,
    },
    /// Prepared at request time; run guards admit it when it starts.
    Native {
        prepared: Arc<PreparedToolInvocation>,
        /// As the program sent them, for the journal.
        arguments: Value,
        concurrency: Concurrency,
        read_only_override: bool,
    },
    ReadArtifact {
        args: Value,
        arguments: Value,
    },
    Glob {
        path: Option<String>,
        pattern: Option<String>,
        max_entries: usize,
        workspace: PathBuf,
        fingerprint: String,
        arguments: Value,
    },
    Git {
        op: String,
        path: Option<String>,
        staged: bool,
        limit: usize,
        rev: Option<String>,
        workspace: PathBuf,
        fingerprint: String,
        arguments: Value,
    },
    ReadMany {
        specs: Vec<ReadManySpec>,
        structured: bool,
        workspace: PathBuf,
        read_paths: Vec<String>,
        fingerprint: String,
        arguments: Value,
    },
    OutlineMany {
        input: OutlineManyInput,
        max_symbols: usize,
        workspace: PathBuf,
        fingerprint: String,
        arguments: Value,
    },
    GrepIndex {
        queries: Vec<String>,
        case_insensitive: bool,
        path: Option<String>,
        max_hits: usize,
        context_lines: usize,
        workspace: PathBuf,
        fingerprint: String,
        arguments: Value,
    },
    Graph {
        op: String,
        symbol: Option<String>,
        path: Option<String>,
        depth: usize,
        limit: usize,
        workspace: PathBuf,
        fingerprint: String,
        arguments: Value,
    },
    Stat {
        paths: Vec<String>,
        workspace: PathBuf,
        fingerprint: String,
        arguments: Value,
    },
    Subagent {
        req: Box<SubagentSpawnRequest>,
        background: bool,
        registry: SubagentRegistry,
        steer_inbox: Option<SteerInbox>,
        arguments: Value,
    },
    SubagentControl {
        input: native_subagent::SubagentControlInput,
        registry: SubagentRegistry,
        steer_inbox: Option<SteerInbox>,
        arguments: Value,
    },
}

impl Job {
    fn concurrency(&self) -> Concurrency {
        match &self.target {
            Target::Mcp {
                exclusive: true, ..
            } => Concurrency::Exclusive,
            Target::Mcp { .. } => Concurrency::Shared {
                coalesce_key: None,
                read_paths: Vec::new(),
            },
            Target::Native { concurrency, .. } => concurrency.clone(),
            Target::Glob { fingerprint, .. }
            | Target::Git { fingerprint, .. }
            | Target::OutlineMany { fingerprint, .. }
            | Target::GrepIndex { fingerprint, .. }
            | Target::Graph { fingerprint, .. }
            | Target::Stat { fingerprint, .. } => Concurrency::Shared {
                coalesce_key: Some(fingerprint.clone()),
                read_paths: Vec::new(),
            },
            Target::ReadMany {
                read_paths,
                fingerprint,
                ..
            } => Concurrency::Shared {
                coalesce_key: Some(fingerprint.clone()),
                read_paths: read_paths.clone(),
            },
            Target::Subagent { .. }
            | Target::SubagentControl { .. }
            | Target::ReadArtifact { .. } => Concurrency::Shared {
                coalesce_key: None,
                read_paths: Vec::new(),
            },
        }
    }

    pub(super) fn is_read_only(&self) -> bool {
        match &self.target {
            Target::Glob { .. }
            | Target::Git { .. }
            | Target::ReadMany { .. }
            | Target::OutlineMany { .. }
            | Target::GrepIndex { .. }
            | Target::Graph { .. }
            | Target::Stat { .. }
            | Target::ReadArtifact { .. } => true,
            Target::Native {
                prepared,
                read_only_override,
                ..
            } => *read_only_override || tool_call_is_read_only(&prepared.name),
            Target::Mcp { read_only, .. } => *read_only,
            Target::Subagent { req, .. } => req.readonly,
            Target::SubagentControl { input, .. } => {
                matches!(input.action.as_str(), "status" | "wait")
            }
        }
    }
}

/// A started call, as the host settles it.
pub(super) struct Running {
    pub ticket: u32,
    /// Journal key of the call.
    pub id: String,
    pub name: String,
    pub prepared: Option<Arc<PreparedToolInvocation>>,
    pub started: Instant,
    pub allow_non_zero: bool,
    pub structured: bool,
    pub is_read_only: bool,
    pub from_cache: bool,
    pub effect_target: Option<String>,
    pub mutation_epoch: u64,
    pub global_mutation_epoch: u64,
    pub daemon_epoch: (u64, u64, u64, super::LocalWriteCursor),
    pub governor_pending: Option<super::governor::PendingCall>,
    pub cache_key: Option<String>,
    concurrency: Concurrency,
}

pub(super) enum Finished {
    Mcp(McpRequestOutcome<Value>),
    Native(Arc<ToolExecutionOutcome>),
    Glob {
        fingerprint: String,
        result: Result<Arc<GlobListing>, String>,
    },
    Git {
        fingerprint: String,
        result: Result<Arc<engine::GitPayload>, String>,
    },
    Graph {
        fingerprint: String,
        result: Result<Arc<engine::GraphPayload>, String>,
        cacheable: bool,
    },
    Stat {
        fingerprint: String,
        entries: Result<Arc<Vec<(String, crate::project_index::CachedFileStat)>>, String>,
        deps: Vec<PathBuf>,
        cacheable: bool,
    },
    ArtifactRaw {
        raw: Result<String, String>,
    },
    ListInline {
        fingerprint: String,
        entries: Arc<Vec<String>>,
        total: usize,
        path: PathBuf,
        dep: crate::tools::DependencyObservation,
        output_bytes: usize,
    },
    #[allow(dead_code)]
    JsonValue {
        fingerprint: String,
        value: Result<Arc<Value>, String>,
        deps: Vec<PathBuf>,
        cacheable: bool,
    },
    ReadStructured {
        fingerprint: String,
        slice: Arc<engine::StructuredReadSlice>,
        path: PathBuf,
        dep: crate::tools::DependencyObservation,
        output_bytes: usize,
    },
    ReadText {
        fingerprint: String,
        text: Arc<str>,
        start: usize,
        end: usize,
        suffix: Option<String>,
        path: PathBuf,
        dep: crate::tools::DependencyObservation,
        output_bytes: usize,
    },
    ReadMany {
        fingerprint: String,
        entries: Result<Arc<Vec<(String, engine::ReadManyItem)>>, String>,
        deps: Vec<PathBuf>,
        total_bytes: usize,
        cacheable: bool,
    },
    GrepIndex {
        fingerprint: String,
        result: Result<Arc<engine::GrepIndexPayload>, String>,
        cacheable: bool,
    },
    OutlineMany {
        fingerprint: String,
        entries: Result<Arc<Vec<(String, Arc<[crate::tools::outline::OutlineSymbol]>, usize)>>, String>,
        deps: Vec<PathBuf>,
        cacheable: bool,
    },
    Subagent(Result<String, String>),
}

impl Finished {
    pub(super) fn clone_for_cache(&self) -> Option<Self> {
        match self {
            Self::Native(outcome) => Some(Self::Native(Arc::clone(outcome))),
            Self::Glob {
                fingerprint,
                result,
            } => Some(Self::Glob {
                fingerprint: fingerprint.clone(),
                result: result.clone(),
            }),
            Self::Git {
                fingerprint,
                result,
            } => Some(Self::Git {
                fingerprint: fingerprint.clone(),
                result: result.clone(),
            }),
            Self::Graph {
                fingerprint,
                result,
                cacheable,
            } if *cacheable => Some(Self::Graph {
                fingerprint: fingerprint.clone(),
                result: result.clone(),
                cacheable: true,
            }),
            Self::Stat {
                fingerprint,
                entries,
                deps,
                cacheable,
            } if *cacheable => Some(Self::Stat {
                fingerprint: fingerprint.clone(),
                entries: entries.clone(),
                deps: deps.clone(),
                cacheable: true,
            }),
            Self::ListInline {
                fingerprint,
                entries,
                total,
                path,
                dep,
                output_bytes,
            } => Some(Self::ListInline {
                fingerprint: fingerprint.clone(),
                entries: Arc::clone(entries),
                total: *total,
                path: path.clone(),
                dep: dep.clone(),
                output_bytes: *output_bytes,
            }),
            Self::JsonValue {
                fingerprint,
                value,
                deps,
                cacheable,
            } if *cacheable => Some(Self::JsonValue {
                fingerprint: fingerprint.clone(),
                value: value.clone(),
                deps: deps.clone(),
                cacheable: true,
            }),
            Self::ReadStructured {
                fingerprint,
                slice,
                path,
                dep,
                output_bytes,
            } => Some(Self::ReadStructured {
                fingerprint: fingerprint.clone(),
                slice: Arc::clone(slice),
                path: path.clone(),
                dep: dep.clone(),
                output_bytes: *output_bytes,
            }),
            Self::ReadText {
                fingerprint,
                text,
                start,
                end,
                suffix,
                path,
                dep,
                output_bytes,
            } => Some(Self::ReadText {
                fingerprint: fingerprint.clone(),
                text: Arc::clone(text),
                start: *start,
                end: *end,
                suffix: suffix.clone(),
                path: path.clone(),
                dep: dep.clone(),
                output_bytes: *output_bytes,
            }),
            Self::ReadMany {
                fingerprint,
                entries,
                deps,
                total_bytes,
                cacheable,
            } if *cacheable => Some(Self::ReadMany {
                fingerprint: fingerprint.clone(),
                entries: entries.clone(),
                deps: deps.clone(),
                total_bytes: *total_bytes,
                cacheable: true,
            }),
            Self::GrepIndex {
                fingerprint,
                result,
                cacheable,
            } if *cacheable => Some(Self::GrepIndex {
                fingerprint: fingerprint.clone(),
                result: result.clone(),
                cacheable: true,
            }),
            Self::OutlineMany {
                fingerprint,
                entries,
                deps,
                cacheable,
            } if *cacheable => Some(Self::OutlineMany {
                fingerprint: fingerprint.clone(),
                entries: entries.clone(),
                deps: deps.clone(),
                cacheable: true,
            }),
            Self::JsonValue { .. }
            | Self::Graph { .. }
            | Self::Stat { .. }
            | Self::ArtifactRaw { .. }
            | Self::ReadMany { .. }
            | Self::GrepIndex { .. }
            | Self::OutlineMany { .. }
            | Self::Mcp(_)
            | Self::Subagent(_) => None,
        }
    }
}

pub(super) struct Done {
    pub running: Running,
    pub finished: Result<Finished, JoinError>,
}

/// Handles the call tasks share.
pub(super) struct CallEnv {
    pub tools: ToolRegistry,
    pub code_intel: Option<Arc<dyn CodeIntelligence>>,
    pub daemon: Option<Arc<crate::project_index::ProjectIndexDaemon>>,
    /// The cell's token: cancels native work and, through its MCP handle,
    /// MCP calls.
    pub cell: CancellationToken,
    /// Owns the native work until the blocking task really stops.
    pub run: CancellationToken,
    /// Live progress channel (`(call_id, tool_name, preview)`) for long-running
    /// native calls (such as `slim.shell`) inside Code Mode.
    pub progress_tx: tokio::sync::mpsc::UnboundedSender<(String, String, String)>,
}

pub(super) struct Scheduler {
    env: CallEnv,
    queue: VecDeque<Job>,
    tasks: JoinSet<Finished>,
    running: HashMap<tokio::task::Id, Running>,
    shared_unbounded_running: usize,
    shared_read_paths: HashMap<String, usize>,
    exclusive_running: bool,
    mutating_paths: HashSet<String>,
    in_flight_coalesced: HashMap<String, Vec<Running>>,
    ready_coalesced: VecDeque<Done>,
    /// Calls in flight at once.
    limit: usize,
}

impl Scheduler {
    pub fn new(env: CallEnv, limit: usize) -> Self {
        Self {
            env,
            queue: VecDeque::new(),
            tasks: JoinSet::new(),
            running: HashMap::new(),
            shared_unbounded_running: 0,
            shared_read_paths: HashMap::new(),
            exclusive_running: false,
            mutating_paths: HashSet::new(),
            in_flight_coalesced: HashMap::new(),
            ready_coalesced: VecDeque::new(),
            limit: limit.max(1),
        }
    }

    pub fn push(&mut self, job: Job) {
        self.queue.push_back(job);
    }

    pub fn has_queued(&self) -> bool {
        !self.queue.is_empty()
    }

    /// The next queued call that may start now, without head-of-line blocking
    /// for disjoint paths.
    pub fn next_startable(&mut self) -> Option<Job> {
        if self.queue.is_empty() || self.exclusive_running {
            return None;
        }
        let active = self.running.len();
        let mut skipped_mutations = HashSet::<String>::new();
        let mut skipped_shared_paths = HashSet::<String>::new();
        let mut skipped_unbounded_read = false;

        for idx in 0..self.queue.len() {
            match self.queue[idx].concurrency() {
                Concurrency::Exclusive => {
                    if idx == 0
                        && active == 0
                        && self.ready_coalesced.is_empty()
                        && self.in_flight_coalesced.values().all(Vec::is_empty)
                    {
                        return self.queue.pop_front();
                    }
                    return None;
                }
                Concurrency::Shared {
                    coalesce_key,
                    read_paths,
                } => {
                    let can_coalesce = coalesce_key
                        .as_deref()
                        .is_some_and(|key| self.in_flight_coalesced.contains_key(key));
                    if !read_paths.is_empty() {
                        let blocked = read_paths.iter().any(|path| {
                            self.mutating_paths.contains(path) || skipped_mutations.contains(path)
                        });
                        if !blocked && (active < self.limit || can_coalesce) {
                            return self.queue.remove(idx);
                        }
                        skipped_shared_paths.extend(read_paths);
                    } else {
                        let blocked = !self.mutating_paths.is_empty() || !skipped_mutations.is_empty();
                        if !blocked && (active < self.limit || can_coalesce) {
                            return self.queue.remove(idx);
                        }
                        skipped_unbounded_read = true;
                    }
                }
                Concurrency::FileMutation { path_key } => {
                    let runnable = !skipped_unbounded_read
                        && active < self.limit
                        && self.shared_unbounded_running == 0
                        && self.ready_coalesced.is_empty()
                        && !self.mutating_paths.contains(&path_key)
                        && !self.shared_read_paths.contains_key(&path_key)
                        && !skipped_mutations.contains(&path_key)
                        && !skipped_shared_paths.contains(&path_key);
                    if runnable {
                        return self.queue.remove(idx);
                    }
                    skipped_mutations.insert(path_key);
                }
            }
        }
        None
    }

    /// Starts `job` on its own task (or coalesces onto an identical in-flight
    /// snapshot read); `id` keys its journal facts.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn(
        &mut self,
        id: String,
        job: Job,
        is_read_only: bool,
        effect_target: Option<String>,
        mutation_epoch: u64,
        global_mutation_epoch: u64,
        daemon_epoch: (u64, u64, u64, super::LocalWriteCursor),
        governor_pending: Option<super::governor::PendingCall>,
    ) {
        let concurrency = job.concurrency();
        let cache_key = match &concurrency {
            Concurrency::Shared { coalesce_key, .. } => coalesce_key.clone(),
            _ => None,
        };
        if let Concurrency::Shared {
            coalesce_key: Some(key),
            ..
        } = &concurrency
        {
            if let Some(followers) = self.in_flight_coalesced.get_mut(key) {
                let prepared = match &job.target {
                    Target::Native { prepared, .. } => Some(Arc::clone(prepared)),
                    _ => None,
                };
                followers.push(Running {
                    ticket: job.ticket,
                    id,
                    name: job.name,
                    prepared,
                    started: Instant::now(),
                    allow_non_zero: job.allow_non_zero,
                    structured: job.structured,
                    is_read_only,
                    from_cache: true,
                    effect_target,
                    mutation_epoch,
                    global_mutation_epoch,
                    daemon_epoch,
                    governor_pending,
                    cache_key,
                    concurrency,
                });
                return;
            }
        }
        let (prepared, call): (_, BoxFuture<'static, Finished>) = match job.target {
            Target::Mcp {
                manager,
                server,
                tool,
                arguments,
                ..
            } => {
                let cancellation = self.env.cell.mcp_cancellation();
                let call = Box::pin(async move {
                    Finished::Mcp(
                        manager
                            .call_cancellable(&server, &tool, arguments, cancellation)
                            .await,
                    )
                });
                (None, call)
            }
            Target::Native { prepared, .. } => {
                let call = Box::pin(run_native(
                    self.env.tools.clone(),
                    self.env.code_intel.clone(),
                    self.env.cell.clone(),
                    self.env.run.clone(),
                    Arc::clone(&prepared),
                    id.clone(),
                    self.env.progress_tx.clone(),
                ));
                (Some(prepared), call)
            }
            Target::Glob {
                path,
                pattern,
                max_entries,
                workspace,
                fingerprint,
                ..
            } => {
                let cell = self.env.cell.clone();
                let daemon = self.env.daemon.clone();
                let work = self.env.run.track_native_work();
                let call = Box::pin(async move {
                    let result = tokio::task::spawn_blocking(move || {
                        let _work = work;
                        glob_workspace_files_with_daemon(
                            &workspace,
                            path.as_deref(),
                            pattern.as_deref(),
                            max_entries,
                            Some(&cell),
                            daemon.as_deref(),
                        )
                    })
                    .await
                    .unwrap_or_else(|error| Err(format!("glob task failed: {error}")));
                    Finished::Glob {
                        fingerprint,
                        result: result.map(Arc::new),
                    }
                });
                (None, call)
            }
            Target::Git {
                op,
                path,
                staged,
                limit,
                rev,
                workspace,
                fingerprint,
                ..
            } => {
                let cell = self.env.cell.clone();
                let work = self.env.run.track_native_work();
                let call = Box::pin(async move {
                    let _work = work;
                    let result = tokio::select! {
                        biased;
                        () = cell.cancelled() => Err("git cancelled".to_owned()),
                        res = run_git_structured(
                            &workspace,
                            &op,
                            path.as_deref(),
                            staged,
                            limit,
                            rev.as_deref(),
                        ) => res,
                    };
                    Finished::Git {
                        fingerprint,
                        result: result.map(Arc::new),
                    }
                });
                (None, call)
            }
            Target::ReadMany {
                specs,
                structured,
                workspace,
                fingerprint,
                ..
            } => {
                let tools = self.env.tools.clone();
                let daemon = self.env.daemon.clone();
                let cell = self.env.cell.clone();
                let work = self.env.run.track_native_work();
                let call = Box::pin(async move {
                    let (entries, deps, total_bytes) = tokio::task::spawn_blocking(move || {
                        let _work = work;
                        run_read_many_batch(
                            &tools,
                            daemon.as_deref(),
                            &workspace,
                            &specs,
                            structured,
                            Some(&cell),
                        )
                    })
                    .await
                    .unwrap_or_else(|e| {
                        (Err(format!("readMany task failed: {e}")), Vec::new(), 0)
                    });
                    Finished::ReadMany {
                        fingerprint,
                        cacheable: entries.is_ok(),
                        entries: entries.map(Arc::new),
                        deps,
                        total_bytes,
                    }
                });
                (None, call)
            }
            Target::ReadArtifact { .. } => {
                unreachable!("ReadArtifact is resolved inline via push_cached before spawn")
            }
            Target::OutlineMany {
                input,
                max_symbols,
                workspace,
                fingerprint,
                ..
            } => {
                let daemon = self.env.daemon.clone();
                let cell = self.env.cell.clone();
                let work = self.env.run.track_native_work();
                let call = Box::pin(async move {
                    let (entries, deps) = tokio::task::spawn_blocking(move || {
                        let _work = work;
                        run_outline_many_batch(
                            daemon.as_deref(),
                            &workspace,
                            &input,
                            max_symbols,
                            Some(&cell),
                        )
                    })
                    .await
                    .unwrap_or_else(|e| (Err(format!("outlineMany task failed: {e}")), Vec::new()));
                    Finished::OutlineMany {
                        fingerprint,
                        cacheable: entries.is_ok(),
                        entries: entries.map(Arc::new),
                        deps,
                    }
                });
                (None, call)
            }
            Target::GrepIndex {
                queries,
                case_insensitive,
                path,
                max_hits,
                context_lines,
                workspace,
                fingerprint,
                ..
            } => {
                let daemon = self.env.daemon.clone();
                let cell = self.env.cell.clone();
                let work = self.env.run.track_native_work();
                let call = Box::pin(async move {
                    let payload = tokio::task::spawn_blocking(move || {
                        let _work = work;
                        run_grep_index_batch(
                            daemon.as_deref(),
                            &workspace,
                            &queries,
                            case_insensitive,
                            path.as_deref(),
                            max_hits,
                            context_lines,
                            Some(&cell),
                        )
                    })
                    .await
                    .unwrap_or_else(|e| Err(format!("grepIndex task failed: {e}")));
                    Finished::GrepIndex {
                        fingerprint,
                        cacheable: payload.is_ok(),
                        result: payload.map(Arc::new),
                    }
                });
                (None, call)
            }
            Target::Graph {
                op,
                symbol,
                path,
                depth,
                limit,
                workspace,
                fingerprint,
                ..
            } => {
                let daemon = self.env.daemon.clone();
                let work = self.env.run.track_native_work();
                let call = Box::pin(async move {
                    let (payload, ready) = tokio::task::spawn_blocking(move || {
                        let _work = work;
                        run_graph_query(
                            daemon.as_deref(),
                            &workspace,
                            &op,
                            symbol.as_deref(),
                            path.as_deref(),
                            depth,
                            limit,
                        )
                    })
                    .await
                    .unwrap_or_else(|e| (Err(format!("graph task failed: {e}")), false));
                    Finished::Graph {
                        fingerprint,
                        cacheable: ready && payload.is_ok(),
                        result: payload.map(Arc::new),
                    }
                });
                (None, call)
            }
            Target::Stat {
                paths,
                workspace,
                fingerprint,
                ..
            } => {
                let daemon = self.env.daemon.clone();
                let work = self.env.run.track_native_work();
                let call = Box::pin(async move {
                    let (entries, deps) = tokio::task::spawn_blocking(move || {
                        let _work = work;
                        run_stat_batch(daemon.as_deref(), &workspace, &paths)
                    })
                    .await
                    .unwrap_or_else(|e| (Err(format!("stat task failed: {e}")), Vec::new()));
                    Finished::Stat {
                        fingerprint,
                        cacheable: entries.is_ok(),
                        entries: entries.map(Arc::new),
                        deps,
                    }
                });
                (None, call)
            }
            Target::Subagent {
                req,
                background,
                registry,
                steer_inbox,
                ..
            } => {
                let run_cancel = self.env.run.clone();
                let cell_cancel = self.env.cell.clone();
                let call = Box::pin(async move {
                    Finished::Subagent(
                        native_subagent::execute_subagent_request(
                            &registry,
                            *req,
                            background,
                            Some(&run_cancel),
                            Some(&cell_cancel),
                            steer_inbox.as_ref(),
                        )
                        .await,
                    )
                });
                (None, call)
            }
            Target::SubagentControl {
                input,
                registry,
                steer_inbox,
                ..
            } => {
                let run_cancel = self.env.run.clone();
                let cell_cancel = self.env.cell.clone();
                let call = Box::pin(async move {
                    Finished::Subagent(
                        native_subagent::execute_subagent_control_action(
                            &registry,
                            input,
                            Some(run_cancel),
                            Some(&cell_cancel),
                            steer_inbox.as_ref(),
                        )
                        .await,
                    )
                });
                (None, call)
            }
        };
        let task = self.tasks.spawn(call);
        match &concurrency {
            Concurrency::Shared {
                coalesce_key,
                read_paths,
            } => {
                if !read_paths.is_empty() {
                    for path in read_paths {
                        *self.shared_read_paths.entry(path.clone()).or_insert(0) += 1;
                    }
                } else {
                    self.shared_unbounded_running += 1;
                }
                if let Some(key) = coalesce_key {
                    self.in_flight_coalesced.insert(key.clone(), Vec::new());
                }
            }
            Concurrency::FileMutation { path_key } => {
                self.mutating_paths.insert(path_key.clone());
            }
            Concurrency::Exclusive => {
                self.exclusive_running = true;
            }
        }
        self.running.insert(
            task.id(),
            Running {
                ticket: job.ticket,
                id,
                name: job.name,
                prepared,
                started: Instant::now(),
                allow_non_zero: job.allow_non_zero,
                structured: job.structured,
                is_read_only,
                from_cache: false,
                effect_target,
                mutation_epoch,
                global_mutation_epoch,
                daemon_epoch,
                governor_pending,
                cache_key,
                concurrency,
            },
        );
    }

    /// Registers an intra-cell / inline-slab / session-cache hit so it settles
    /// on the next poll without touching the blocking pool.
    #[allow(clippy::too_many_arguments)]
    pub fn push_cached(
        &mut self,
        id: String,
        job: Job,
        is_read_only: bool,
        from_cache: bool,
        effect_target: Option<String>,
        prepared: Option<Arc<PreparedToolInvocation>>,
        mutation_epoch: u64,
        global_mutation_epoch: u64,
        daemon_epoch: (u64, u64, u64, super::LocalWriteCursor),
        governor_pending: Option<super::governor::PendingCall>,
        finished: Finished,
    ) {
        let concurrency = job.concurrency();
        let cache_key = match &concurrency {
            Concurrency::Shared { coalesce_key, .. } => coalesce_key.clone(),
            _ => None,
        };
        self.ready_coalesced.push_back(Done {
            running: Running {
                ticket: job.ticket,
                id,
                name: job.name,
                prepared,
                started: Instant::now(),
                allow_non_zero: job.allow_non_zero,
                structured: job.structured,
                is_read_only,
                from_cache,
                effect_target,
                mutation_epoch,
                global_mutation_epoch,
                daemon_epoch,
                governor_pending,
                cache_key,
                concurrency,
            },
            finished: Ok(finished),
        });
    }

    /// Pops an already-ready cached/inline/coalesced completion without awaiting.
    pub fn try_next_ready(&mut self) -> Option<Done> {
        self.ready_coalesced.pop_front()
    }

    /// Pops an already-ready cached/inline/coalesced completion or any
    /// already-completed async task without blocking, enabling batched wakeups.
    pub fn try_next_ready_or_finished(&mut self) -> Option<Done> {
        if let Some(done) = self.ready_coalesced.pop_front() {
            return Some(done);
        }
        let joined = self.tasks.try_join_next_with_id()?;
        Some(self.complete_task(joined))
    }

    fn complete_task(
        &mut self,
        joined: Result<(tokio::task::Id, Finished), JoinError>,
    ) -> Done {
        let (id, finished) = match joined {
            Ok((id, finished)) => (id, Ok(finished)),
            Err(error) => (error.id(), Err(error)),
        };
        let running = self
            .running
            .remove(&id)
            .expect("every call task is registered when spawned");
        match &running.concurrency {
            Concurrency::Shared {
                coalesce_key,
                read_paths,
            } => {
                if !read_paths.is_empty() {
                    for path in read_paths {
                        if let Some(count) = self.shared_read_paths.get_mut(path) {
                            *count = count.saturating_sub(1);
                            if *count == 0 {
                                self.shared_read_paths.remove(path);
                            }
                        }
                    }
                } else {
                    self.shared_unbounded_running =
                        self.shared_unbounded_running.saturating_sub(1);
                }
                if let Some(key) = coalesce_key {
                    if let Some(followers) = self.in_flight_coalesced.remove(key) {
                        for follower in followers {
                            let cloned = clone_coalesced_finished(&follower, &finished);
                            self.ready_coalesced.push_back(Done {
                                running: follower,
                                finished: Ok(cloned),
                            });
                        }
                    }
                }
            }
            Concurrency::FileMutation { path_key } => {
                self.mutating_paths.remove(path_key);
            }
            Concurrency::Exclusive => {
                self.exclusive_running = false;
            }
        }
        Done { running, finished }
    }

    /// The next call to finish; `None` when nothing runs.
    pub async fn next_finished(&mut self) -> Option<Done> {
        if let Some(done) = self.ready_coalesced.pop_front() {
            return Some(done);
        }
        let joined = self.tasks.join_next_with_id().await?;
        Some(self.complete_task(joined))
    }

    /// Drains and returns the calls that never started so callers can reject
    /// their JS promises instead of deadlocking `loop_.drain()`.
    pub fn discard_queued(&mut self) -> Vec<Job> {
        self.queue.drain(..).collect()
    }
}

fn clone_coalesced_finished(
    follower: &Running,
    leader: &Result<Finished, JoinError>,
) -> Finished {
    match leader {
        Ok(finished) => {
            if let Some(cloned) = finished.clone_for_cache() {
                return cloned;
            }
            match finished {
                Finished::JsonValue {
                    fingerprint,
                    value,
                    deps,
                    cacheable,
                } => Finished::JsonValue {
                    fingerprint: fingerprint.clone(),
                    value: value.clone(),
                    deps: deps.clone(),
                    cacheable: *cacheable,
                },
                Finished::Subagent(res) => Finished::Subagent(res.clone()),
                Finished::Mcp(McpRequestOutcome::Completed(Err(err))) => Finished::JsonValue {
                    fingerprint: String::new(),
                    value: Err(err.to_string()),
                    deps: Vec::new(),
                    cacheable: false,
                },
                _ => Finished::JsonValue {
                    fingerprint: String::new(),
                    value: Err("coalesced call failed".to_owned()),
                    deps: Vec::new(),
                    cacheable: false,
                },
            }
        }
        Err(error) => Finished::Native(Arc::new(ToolExecutionOutcome {
            result: ToolResult::fail(
                follower.name.clone(),
                format!("{} task failed: {error}", follower.name),
            ),
            receipt: ToolExecutionReceipt::unobserved(0, 0, 0),
        })),
    }
}

async fn run_git_checked_json(workspace: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.arg("-C").arg(workspace).args(args).kill_on_drop(true);
    let output = tokio::time::timeout(std::time::Duration::from_secs(10), cmd.output())
        .await
        .map_err(|_| format!("git {:?} timed out after 10s", args))?
        .map_err(|err| format!("failed to run git: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        return Err(if detail.is_empty() {
            format!("git {:?} exited with {:?}", args, output.status.code())
        } else {
            detail
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

async fn run_git_structured(
    workspace: &Path,
    op: &str,
    path: Option<&str>,
    staged: bool,
    limit: usize,
    rev: Option<&str>,
) -> Result<engine::GitPayload, String> {
    match op {
        "status" => {
            let mut args = vec!["status", "--porcelain=v1", "-b"];
            if let Some(p) = path {
                args.push("--");
                args.push(p);
            }
            let raw = run_git_checked_json(workspace, &args).await?;
            let mut branch = String::new();
            let mut entries = Vec::new();
            for line in raw.lines() {
                if let Some(rest) = line.strip_prefix("## ") {
                    branch = rest.to_owned();
                } else if line.len() >= 3 {
                    entries.push(engine::GitStatusEntry {
                        status: line[..2].trim().to_owned(),
                        path: line[3..].trim().to_owned(),
                    });
                }
            }
            let clean = entries.is_empty();
            Ok(engine::GitPayload::Status {
                branch,
                clean,
                entries,
            })
        }
        "diff" => {
            let mut args = vec!["diff"];
            if staged {
                args.push("--staged");
            }
            if let Some(p) = path {
                args.push("--");
                args.push(p);
            }
            let raw = run_git_checked_json(workspace, &args).await?;
            let max_bytes = 128 * 1024;
            let truncated = raw.len() > max_bytes;
            let diff = if truncated {
                let mut end = max_bytes;
                while end > 0 && !raw.is_char_boundary(end) {
                    end -= 1;
                }
                raw[..end].to_owned()
            } else {
                raw
            };
            Ok(engine::GitPayload::Diff {
                diff,
                staged,
                truncated,
            })
        }
        "log" => {
            let count = limit.clamp(1, 50).to_string();
            let mut args = vec![
                "log",
                "-n",
                &count,
                "--format=%H%x1f%h%x1f%an%x1f%aI%x1f%s",
            ];
            if let Some(p) = path {
                args.push("--");
                args.push(p);
            }
            let raw = run_git_checked_json(workspace, &args).await?;
            let commits: Vec<engine::GitCommitEntry> = raw
                .lines()
                .filter_map(|line| {
                    let mut cols = line.split('\x1f');
                    Some(engine::GitCommitEntry {
                        hash: cols.next()?.to_owned(),
                        short_hash: cols.next()?.to_owned(),
                        author: cols.next()?.to_owned(),
                        date: cols.next()?.to_owned(),
                        subject: cols.next()?.to_owned(),
                    })
                })
                .collect();
            Ok(engine::GitPayload::Log { commits })
        }
        "branch" => {
            let raw = run_git_checked_json(
                workspace,
                &["branch", "--format=%(HEAD)%09%(refname:short)"],
            )
            .await?;
            let mut current = String::new();
            let mut branches = Vec::new();
            for line in raw.lines() {
                if let Some((head, name)) = line.split_once('\t') {
                    let branch_name = name.trim();
                    if !branch_name.is_empty() {
                        if head.trim() == "*" {
                            current = branch_name.to_owned();
                        }
                        branches.push(branch_name.to_owned());
                    }
                }
            }
            Ok(engine::GitPayload::Branch { current, branches })
        }
        "show" => {
            let target = rev.unwrap_or("HEAD");
            let mut args = vec!["show", "--stat", target];
            if let Some(p) = path {
                args.push("--");
                args.push(p);
            }
            let raw = run_git_checked_json(workspace, &args).await?;
            let max_bytes = 128 * 1024;
            let truncated = raw.len() > max_bytes;
            let output = if truncated {
                let mut end = max_bytes;
                while end > 0 && !raw.is_char_boundary(end) {
                    end -= 1;
                }
                raw[..end].to_owned()
            } else {
                raw
            };
            Ok(engine::GitPayload::Show {
                rev: target.to_owned(),
                output,
                truncated,
            })
        }
        other => Err(format!("unsupported git op `{other}`")),
    }
}

/// Runs a native tool: code_intel on its async backend, the rest on the
/// blocking pool with the cell's token.
async fn run_native(
    tools: ToolRegistry,
    code_intel: Option<Arc<dyn CodeIntelligence>>,
    cell: CancellationToken,
    run: CancellationToken,
    prepared: Arc<PreparedToolInvocation>,
    call_id: String,
    progress_tx: tokio::sync::mpsc::UnboundedSender<(String, String, String)>,
) -> Finished {
    let started = Instant::now();
    let revision_before = tools.workspace_revision();
    let mut outcome = if prepared.name == "code_intel" {
        let (mut result, presentation) = run_code_intel_request(
            code_intel,
            prepared_code_intel_request(&prepared),
            Some(cell.clone()),
        )
        .await;
        super::super::native_code_intel::admit_code_intel_output(
            &mut result,
            &prepared,
            presentation,
        );
        ToolExecutionOutcome {
            result,
            receipt: ToolExecutionReceipt::unobserved(
                revision_before,
                tools.workspace_revision(),
                elapsed_micros(started),
            ),
        }
    } else {
        let work = run.track_native_work();
        let blocking_tools = tools.clone();
        let blocking_cell = cell.clone();
        let forward_progress = prepared.name == "shell";
        let tool_name = prepared.name.clone();
        tokio::task::spawn_blocking(move || {
            let _work = work;
            blocking_tools.execute_prepared_with_cancellation_and_progress(
                &prepared,
                Some(&blocking_cell),
                |progress| {
                    if forward_progress {
                        let _ = progress_tx.send((
                            call_id.clone(),
                            tool_name.clone(),
                            progress.preview,
                        ));
                    }
                },
            )
        })
        .await
        .unwrap_or_else(|error| ToolExecutionOutcome {
            result: ToolResult::fail("codemode", format!("native tool task failed: {error}")),
            receipt: ToolExecutionReceipt::unobserved(
                revision_before,
                tools.workspace_revision(),
                elapsed_micros(started),
            ),
        })
    };
    if cell.is_cancelled() {
        outcome.result.success = false;
    }
    Finished::Native(Arc::new(outcome))
}

pub(super) fn contains_ascii_ci(haystack: &[u8], needle_lower: &[u8]) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if haystack.len() < needle_lower.len() {
        return false;
    }
    let first = needle_lower[0];
    let first_upper = first.to_ascii_uppercase();
    let rest = &needle_lower[1..];
    let mut pos = 0;
    let limit = haystack.len() - needle_lower.len();
    while pos <= limit {
        let slice = &haystack[pos..=limit];
        let found = if first == first_upper {
            memchr::memchr(first, slice)
        } else {
            memchr::memchr2(first, first_upper, slice)
        };
        let Some(offset) = found else {
            return false;
        };
        let start = pos + offset;
        if haystack[start + 1..start + needle_lower.len()].eq_ignore_ascii_case(rest) {
            return true;
        }
        pos = start + 1;
    }
    false
}

fn read_one_spec(
    tools: &ToolRegistry,
    workspace: &Path,
    spec: &ReadManySpec,
    default_structured: bool,
    cell: Option<&CancellationToken>,
) -> Result<(String, engine::ReadManyItem, Vec<PathBuf>, usize), String> {
    if cell.is_some_and(CancellationToken::is_cancelled) {
        return Err("readMany cancelled".into());
    }
    let mut args = serde_json::json!({ "path": spec.raw_path });
    if spec.offset > 1 {
        args["offset"] = Value::from(spec.offset);
    }
    if let Some(max_lines) = spec.max_lines {
        args["max_lines"] = Value::from(max_lines);
    }
    if spec.outline {
        args["outline"] = Value::Bool(true);
    }
    if !spec.symbols.is_empty() {
        args["symbols"] = Value::from(spec.symbols.clone());
    }
    if !spec.ranges.is_empty() {
        let ranges: Vec<Value> = spec
            .ranges
            .iter()
            .map(|(a, b)| Value::Array(vec![Value::from(*a), Value::from(*b)]))
            .collect();
        args["ranges"] = Value::Array(ranges);
    }
    if spec.raw {
        args["raw"] = Value::Bool(true);
    }
    let prepared = tools.prepare_invocation_value(
        crate::OperatingMode::Code,
        workspace,
        &Ok(workspace.to_path_buf()),
        "read",
        args,
    );
    if let Some(err) = &prepared.error {
        return Err(format!("{} failed: {err}", spec.raw_path));
    }
    let outcome = tools.execute_prepared_with_cancellation_and_progress(&prepared, cell, |_| {});
    if !outcome.result.success {
        return Err(format!("{}: {}", spec.raw_path, outcome.result.output));
    }
    let (item, est_bytes) = if default_structured {
        if let Some(crate::tools::ToolPresentationSource::Read {
            full,
            first,
            records,
            next_offset,
            ..
        }) = outcome.receipt.presentation.as_ref()
        {
            let text: Arc<str> = Arc::from(full.as_str());
            let len = text.len();
            let est = len + spec.raw_path.len() + 96;
            (
                engine::ReadManyItem::Structured(engine::StructuredReadSlice {
                    path: spec.raw_path.clone(),
                    text,
                    start: 0,
                    end: len,
                    first_line: *first,
                    total_lines: records.len(),
                    next_offset: *next_offset,
                    complete: next_offset.is_none(),
                }),
                est,
            )
        } else {
            let est = outcome.result.output.len() + spec.raw_path.len() + 8;
            (engine::ReadManyItem::Text(outcome.result.output), est)
        }
    } else {
        let est = outcome.result.output.len() + spec.raw_path.len() + 8;
        (engine::ReadManyItem::Text(outcome.result.output), est)
    };
    Ok((spec.raw_path.clone(), item, prepared.target_paths, est_bytes))
}

/// Builds a slab read item and returns `complete_read = true` when the caller
/// should record the file's SHA-256 digest (so `readMany` can batch all digests
/// under a single mutex lock with zero syscalls).
fn build_slab_read_item(
    abs: &Path,
    cached: &crate::project_index::CachedFile,
    spec: &ReadManySpec,
    default_structured: bool,
) -> Option<(String, engine::ReadManyItem, Vec<PathBuf>, usize, bool)> {
    const MAX_SLAB_READ_FILE_BYTES: u64 = 10 * 1024 * 1024;
    if cached.text.len() as u64 > MAX_SLAB_READ_FILE_BYTES || cached.has_nul {
        return None;
    }
    let total_lines = cached.line_count();
    let first = spec.offset.max(1);
    let max_lines = spec.max_lines.unwrap_or_else(|| {
        if first <= 1 {
            crate::tools::MAX_READ_LINES_CAP
        } else {
            crate::tools::DEFAULT_MAX_READ_LINES
        }
    });
    if first > total_lines {
        if !default_structured {
            return None;
        }
        let est = spec.raw_path.len() + 96;
        return Some((
            spec.raw_path.clone(),
            engine::ReadManyItem::Structured(engine::StructuredReadSlice {
                path: spec.raw_path.clone(),
                text: Arc::from(""),
                start: 0,
                end: 0,
                first_line: first,
                total_lines: 0,
                next_offset: None,
                complete: true,
            }),
            vec![abs.to_path_buf()],
            est,
            first == 1,
        ));
    }
    let end = first
        .saturating_add(max_lines)
        .saturating_sub(1)
        .min(total_lines);
    let range = cached.line_byte_range(first, end);
    let slice_len = range.len();
    if slice_len > 1024 * 1024 {
        return None;
    }
    let next_offset = (end < total_lines).then_some(end + 1);
    let complete_read = first == 1 && next_offset.is_none();
    let returned_lines = end.saturating_sub(first) + 1;
    let (item, est) = if default_structured {
        (
            engine::ReadManyItem::Structured(engine::StructuredReadSlice {
                path: spec.raw_path.clone(),
                text: Arc::clone(&cached.text),
                start: range.start,
                end: range.end,
                first_line: first,
                total_lines: returned_lines,
                next_offset,
                complete: next_offset.is_none(),
            }),
            slice_len + spec.raw_path.len() + 96,
        )
    } else if let Some(next) = next_offset {
        let suffix = format!(
            "\n[showing lines {first}-{end}; more content available; pass \"offset\": {next} for the next page]"
        );
        let est = slice_len + suffix.len() + spec.raw_path.len() + 8;
        (
            engine::ReadManyItem::SlabSlice {
                text: Arc::clone(&cached.text),
                start: range.start,
                end: range.end,
                suffix: Some(suffix),
            },
            est,
        )
    } else {
        (
            engine::ReadManyItem::SlabSlice {
                text: Arc::clone(&cached.text),
                start: range.start,
                end: range.end,
                suffix: None,
            },
            slice_len + spec.raw_path.len() + 8,
        )
    };
    Some((
        spec.raw_path.clone(),
        item,
        vec![abs.to_path_buf()],
        est,
        complete_read,
    ))
}

fn try_read_one_spec_from_slab(
    daemon: &crate::project_index::ProjectIndexDaemon,
    workspace: &Path,
    spec: &ReadManySpec,
    default_structured: bool,
) -> Option<(
    String,
    engine::ReadManyItem,
    Vec<PathBuf>,
    usize,
    Option<(PathBuf, crate::project_index::CachedFileVersion, [u8; 32])>,
)> {
    if spec.outline || !spec.symbols.is_empty() || !spec.ranges.is_empty() {
        return None;
    }
    let abs = match spec.resolved_path.as_ref() {
        Some(p) => p.clone(),
        None => crate::tools::resolve_workspace_path_from_root_with_daemon(
            workspace,
            &spec.raw_path,
            Some(daemon),
        )
        .ok()?,
    };
    let cached = daemon.read_file_cached(&abs).ok()??;
    let (key, item, deps, est, complete) =
        build_slab_read_item(&abs, &cached, spec, default_structured)?;
    let digest = complete.then(|| (abs, cached.version.clone(), cached.sha256));
    Some((key, item, deps, est, digest))
}

/// Non-blocking inline RAM-slab fast path for `slim.readMany`: if every file
/// is already cached in `ProjectIndexDaemon`, returns immediately with zero
/// `spawn_blocking` hop, zero syscalls (`remember_complete_digests_from_cached`),
/// and zero `serde_json::Value` allocation.
pub(super) fn try_read_many_inline_slab(
    tools: &ToolRegistry,
    daemon: &crate::project_index::ProjectIndexDaemon,
    specs: &[ReadManySpec],
    default_structured: bool,
    fingerprint: &str,
) -> Option<Finished> {
    let mut abs_paths = Vec::with_capacity(specs.len());
    for spec in specs {
        if spec.outline || !spec.symbols.is_empty() || !spec.ranges.is_empty() {
            return None;
        }
        abs_paths.push(spec.resolved_path.as_ref()?.clone());
    }
    let cached_files = daemon.peek_files_cached(&abs_paths)?;
    let mut entries = Vec::with_capacity(specs.len());
    let mut deps = Vec::with_capacity(specs.len());
    let mut digest_batch: Vec<(&Path, &crate::project_index::CachedFileVersion, [u8; 32])> =
        Vec::with_capacity(specs.len());
    let mut total_bytes = 2usize;
    for ((spec, abs), cached) in specs.iter().zip(abs_paths.iter()).zip(cached_files.iter()) {
        let (key, item, target_paths, est, complete) =
            build_slab_read_item(abs, cached, spec, default_structured)?;
        if complete {
            digest_batch.push((abs.as_path(), &cached.version, cached.sha256));
        }
        total_bytes = total_bytes.saturating_add(est);
        for p in target_paths {
            if !deps.contains(&p) {
                deps.push(p);
            }
        }
        entries.push((key, item));
    }
    if !digest_batch.is_empty() {
        tools.remember_complete_digests_from_cached(&digest_batch);
    }
    Some(Finished::ReadMany {
        fingerprint: fingerprint.to_owned(),
        entries: Ok(Arc::new(entries)),
        deps,
        total_bytes,
        cacheable: true,
    })
}

/// Non-blocking inline RAM-slab fast path for `slim.read({ structured: true })`.
pub(super) fn try_read_structured_inline_slab(
    tools: &ToolRegistry,
    daemon: &crate::project_index::ProjectIndexDaemon,
    display_root: &Path,
    prepared: &PreparedToolInvocation,
) -> Option<Finished> {
    if prepared.name != "read" || prepared.error.is_some() || prepared.target_paths.len() != 1 {
        return None;
    }
    let PreparedToolArguments::Read {
        offset,
        max_lines,
        outline: false,
        ranges,
        symbols,
        ..
    } = &prepared.arguments
    else {
        return None;
    };
    if !ranges.is_empty() || !symbols.is_empty() {
        return None;
    }
    let abs = &prepared.target_paths[0];
    let cached = daemon.peek_file_cached(abs)?;
    const MAX_SLAB_READ_FILE_BYTES: u64 = 10 * 1024 * 1024;
    if cached.text.len() as u64 > MAX_SLAB_READ_FILE_BYTES || cached.has_nul {
        return None;
    }
    let total_lines = cached.line_count();
    let first = (*offset).max(1);
    let limit = max_lines.unwrap_or_else(|| {
        if first <= 1 {
            crate::tools::MAX_READ_LINES_CAP
        } else {
            crate::tools::DEFAULT_MAX_READ_LINES
        }
    });
    let rel_path = crate::tools::display_path(display_root, abs)
        .to_string_lossy()
        .replace('\\', "/");
    let dep = crate::tools::DependencyObservation {
        path: abs.clone(),
        stamp: crate::tools::FastStamp::from_cached_version(&cached.version),
    };
    if first > total_lines {
        if first != 1 {
            return None;
        }
        tools.remember_complete_digest_from_cached(abs, &cached.version, cached.sha256);
        return Some(Finished::ReadStructured {
            fingerprint: format!("{}:structured", prepared.canonical_fingerprint),
            slice: Arc::new(engine::StructuredReadSlice {
                path: rel_path,
                text: Arc::from(""),
                start: 0,
                end: 0,
                first_line: first,
                total_lines: 0,
                next_offset: None,
                complete: true,
            }),
            path: abs.clone(),
            dep,
            output_bytes: 0,
        });
    }
    let end = first
        .saturating_add(limit)
        .saturating_sub(1)
        .min(total_lines);
    let range = cached.line_byte_range(first, end);
    let output_bytes = range.len();
    if output_bytes > engine::MAX_JSON_BYTES {
        return None;
    }
    let next_offset = (end < total_lines).then_some(end + 1);
    if first == 1 && next_offset.is_none() {
        tools.remember_complete_digest_from_cached(abs, &cached.version, cached.sha256);
    }
    let returned_lines = end.saturating_sub(first) + 1;
    Some(Finished::ReadStructured {
        fingerprint: format!("{}:structured", prepared.canonical_fingerprint),
        slice: Arc::new(engine::StructuredReadSlice {
            path: rel_path,
            text: Arc::clone(&cached.text),
            start: range.start,
            end: range.end,
            first_line: first,
            total_lines: returned_lines,
            next_offset,
            complete: next_offset.is_none(),
        }),
        path: abs.clone(),
        dep,
        output_bytes,
    })
}

/// Non-blocking inline RAM-slab fast path for default text `slim.read(...)`.
pub(super) fn try_read_text_inline_slab(
    tools: &ToolRegistry,
    daemon: &crate::project_index::ProjectIndexDaemon,
    prepared: &PreparedToolInvocation,
) -> Option<Finished> {
    if prepared.name != "read" || prepared.error.is_some() || prepared.target_paths.len() != 1 {
        return None;
    }
    let PreparedToolArguments::Read {
        offset,
        max_lines,
        outline: false,
        ranges,
        symbols,
        ..
    } = &prepared.arguments
    else {
        return None;
    };
    if !ranges.is_empty() || !symbols.is_empty() {
        return None;
    }
    let abs = &prepared.target_paths[0];
    let cached = daemon.peek_file_cached(abs)?;
    const MAX_SLAB_READ_FILE_BYTES: u64 = 10 * 1024 * 1024;
    if cached.text.len() as u64 > MAX_SLAB_READ_FILE_BYTES || cached.has_nul {
        return None;
    }
    let total_lines = cached.line_count();
    let first = (*offset).max(1);
    if first > total_lines {
        return None;
    }
    let limit = max_lines.unwrap_or_else(|| {
        if first <= 1 {
            crate::tools::MAX_READ_LINES_CAP
        } else {
            crate::tools::DEFAULT_MAX_READ_LINES
        }
    });
    let end = first
        .saturating_add(limit)
        .saturating_sub(1)
        .min(total_lines);
    let range = cached.line_byte_range(first, end);
    let next_offset = (end < total_lines).then_some(end + 1);
    let suffix = next_offset.map(|next| {
        format!(
            "\n[showing lines {first}-{end}; more content available; pass \"offset\": {next} for the next page]"
        )
    });
    let output_bytes = range.len() + suffix.as_ref().map_or(0, String::len);
    if output_bytes > engine::MAX_JSON_BYTES {
        return None;
    }
    if first == 1 && next_offset.is_none() {
        tools.remember_complete_digest_from_cached(abs, &cached.version, cached.sha256);
    }
    let dep = crate::tools::DependencyObservation {
        path: abs.clone(),
        stamp: crate::tools::FastStamp::from_cached_version(&cached.version),
    };
    Some(Finished::ReadText {
        fingerprint: prepared.canonical_fingerprint.clone(),
        text: Arc::clone(&cached.text),
        start: range.start,
        end: range.end,
        suffix,
        path: abs.clone(),
        dep,
        output_bytes,
    })
}

/// Inline FSEvents-invalidated raw-directory fast path for single-page `slim.list`.
/// Preserves exact `tools/list.rs` raw `read_dir` semantics (hidden, ignored,
/// symlinks, lexicographical path order). Falls back to `ListService` for
/// cursor/multi-page listings or out-of-range offsets.
pub(super) fn try_list_inline_slab(
    daemon: &crate::project_index::ProjectIndexDaemon,
    display_root: &Path,
    prepared: &PreparedToolInvocation,
) -> Option<Finished> {
    if prepared.name != "list" || prepared.error.is_some() || prepared.target_paths.len() != 1 {
        return None;
    }
    let PreparedToolArguments::List {
        offset,
        max_entries,
        cursor,
    } = &prepared.arguments
    else {
        return None;
    };
    if cursor.is_some() {
        return None;
    }
    let abs = &prepared.target_paths[0];
    let listing = daemon.peek_dir_raw_cached(abs)?;
    let total = listing.entries.len();
    let start = offset.saturating_sub(1);
    if start > total || total.saturating_sub(start) > *max_entries {
        return None;
    }
    if total == 0 && *offset > 1 {
        return None;
    }
    let mut labels = Vec::with_capacity(total.saturating_sub(start));
    let mut output_bytes = 0usize;
    for entry in &listing.entries[start..] {
        let mut label = crate::tools::display_path(display_root, &entry.path)
            .display()
            .to_string();
        if entry.is_dir {
            label.push('/');
        }
        output_bytes = output_bytes.saturating_add(label.len() + 1);
        labels.push(label);
    }
    if output_bytes > engine::MAX_JSON_BYTES {
        return None;
    }
    let digest = format!("slab-dir:{total}:{}", listing.modified_nanos.unwrap_or(0));
    let mut stamp = crate::tools::FastStamp::observed_directory(total, digest);
    stamp.modified_nanos = listing.modified_nanos;
    let dep = crate::tools::DependencyObservation {
        path: abs.clone(),
        stamp,
    };
    Some(Finished::ListInline {
        fingerprint: prepared.canonical_fingerprint.clone(),
        entries: Arc::new(labels),
        total,
        path: abs.clone(),
        dep,
        output_bytes,
    })
}

/// Non-blocking inline RAM-slab fast path for `slim.stat(paths)`.
pub(super) fn try_stat_inline_slab(
    daemon: &crate::project_index::ProjectIndexDaemon,
    workspace: &Path,
    paths: &[String],
    fingerprint: &str,
) -> Option<Finished> {
    if !daemon.watcher_active() {
        return None;
    }
    let mut entries = Vec::with_capacity(paths.len());
    let mut deps = Vec::with_capacity(paths.len());
    for raw in paths {
        let abs = match crate::tools::resolve_workspace_path_from_root_with_daemon(
            workspace,
            raw,
            Some(daemon),
        ) {
            Ok(p) => p,
            Err(err) => {
                return Some(Finished::Stat {
                    fingerprint: fingerprint.to_owned(),
                    entries: Err(err),
                    deps: Vec::new(),
                    cacheable: false,
                });
            }
        };
        let st = daemon.peek_stat_cached(workspace, &abs)?;
        if !deps.contains(&abs) {
            deps.push(abs);
        }
        entries.push((raw.clone(), st));
    }
    Some(Finished::Stat {
        fingerprint: fingerprint.to_owned(),
        entries: Ok(Arc::new(entries)),
        deps,
        cacheable: true,
    })
}

fn run_stat_batch(
    daemon: Option<&crate::project_index::ProjectIndexDaemon>,
    workspace: &Path,
    paths: &[String],
) -> (
    Result<Vec<(String, crate::project_index::CachedFileStat)>, String>,
    Vec<PathBuf>,
) {
    let owned_daemon = if daemon.is_none() {
        crate::project_index::existing_for_workspace(workspace)
    } else {
        None
    };
    let daemon = daemon.or(owned_daemon.as_deref());
    let mut entries = Vec::with_capacity(paths.len());
    let mut deps = Vec::with_capacity(paths.len());
    for raw in paths {
        let abs = match crate::tools::resolve_workspace_path_from_root_with_daemon(
            workspace, raw, daemon,
        ) {
            Ok(p) => p,
            Err(err) => return (Err(err), Vec::new()),
        };
        let st = if let Some(d) = daemon {
            d.stat_file_cached(workspace, &abs)
        } else {
            stat_file_fallback(&abs)
        };
        if !deps.contains(&abs) {
            deps.push(abs);
        }
        entries.push((raw.clone(), st));
    }
    (Ok(entries), deps)
}

fn stat_file_fallback(abs: &Path) -> crate::project_index::CachedFileStat {
    match std::fs::metadata(abs) {
        Ok(meta) => {
            let is_file = meta.is_file();
            let is_dir = meta.is_dir();
            let bytes = is_file.then_some(meta.len());
            let modified_ms = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .and_then(|d| u64::try_from(d.as_millis()).ok());
            crate::project_index::CachedFileStat {
                exists: true,
                is_file,
                is_dir,
                bytes,
                lines: None,
                modified_ms,
                from_cache: false,
            }
        }
        Err(_) => crate::project_index::CachedFileStat {
            exists: false,
            is_file: false,
            is_dir: false,
            bytes: None,
            lines: None,
            modified_ms: None,
            from_cache: false,
        },
    }
}

fn build_shared_ac(queries: &[PreparedGrepQuery]) -> Option<aho_corasick::AhoCorasick> {
    if queries.is_empty() {
        return None;
    }
    let all_exact_or_ascii_ci = queries
        .iter()
        .all(|q| matches!(q, PreparedGrepQuery::Exact(_) | PreparedGrepQuery::AsciiCi { .. }));
    if !all_exact_or_ascii_ci {
        return None;
    }
    let any_ci = queries
        .iter()
        .any(|q| matches!(q, PreparedGrepQuery::AsciiCi { .. }));
    let all_same_ci = queries
        .iter()
        .all(|q| matches!(q, PreparedGrepQuery::AsciiCi { .. }) == any_ci);
    if !all_same_ci {
        return None;
    }
    let patterns: Vec<&str> = queries.iter().map(PreparedGrepQuery::raw).collect();
    aho_corasick::AhoCorasickBuilder::new()
        .ascii_case_insensitive(any_ci)
        .build(&patterns)
        .ok()
}

fn line_slice_from_starts<'a>(text: &'a str, line_starts: &[u32], line_idx: usize) -> &'a str {
    let start = line_starts[line_idx] as usize;
    let mut end = if line_idx + 1 < line_starts.len() {
        (line_starts[line_idx + 1] as usize).saturating_sub(1)
    } else {
        text.len()
    };
    if end > start && text.as_bytes().get(end.saturating_sub(1)) == Some(&b'\r') {
        end -= 1;
    }
    text.get(start..end).unwrap_or("")
}

fn build_context_from_starts(
    text: &str,
    line_starts: &[u32],
    line_idx: usize,
    context_lines: usize,
) -> Option<Vec<(usize, String)>> {
    if context_lines == 0 {
        return None;
    }
    let total = line_starts.len();
    let start = line_idx.saturating_sub(context_lines);
    let end = (line_idx + context_lines).min(total.saturating_sub(1));
    let mut out = Vec::with_capacity(end.saturating_sub(start));
    for j in start..=end {
        if j != line_idx {
            out.push((j + 1, line_slice_from_starts(text, line_starts, j).to_owned()));
        }
    }
    Some(out)
}

fn scan_with_line_starts(
    text: &str,
    line_starts: &[u32],
    rel: &str,
    all_queries: &[PreparedGrepQuery],
    query_mask: u64,
    ac: Option<&aho_corasick::AhoCorasick>,
    max_hits: usize,
    context_lines: usize,
    matches: &mut Vec<engine::GrepHit>,
    truncated: &mut bool,
) {
    if query_mask == 0 || matches.len() >= max_hits || line_starts.is_empty() {
        return;
    }
    let bytes = text.as_bytes();
    if let Some(ac) = ac {
        let mut pos = 0usize;
        while pos < bytes.len() {
            let Some(m) = ac.find(&bytes[pos..]) else {
                break;
            };
            let abs_pos = pos + m.start();
            let line_idx = line_starts
                .partition_point(|&s| (s as usize) <= abs_pos)
                .saturating_sub(1);
            let line_str = line_slice_from_starts(text, line_starts, line_idx);
            let mut ctx_cache: Option<Option<Vec<(usize, String)>>> = None;
            for (q_idx, pq) in all_queries.iter().enumerate() {
                if (query_mask & (1u64 << q_idx)) == 0 {
                    continue;
                }
                if pq.matches(line_str) {
                    let context = if context_lines > 0 {
                        ctx_cache
                            .get_or_insert_with(|| {
                                build_context_from_starts(text, line_starts, line_idx, context_lines)
                            })
                            .clone()
                    } else {
                        None
                    };
                    matches.push(engine::GrepHit {
                        query: pq.raw().to_owned(),
                        path: rel.to_owned(),
                        line: line_idx + 1,
                        text: line_str.trim().to_owned(),
                        context,
                    });
                    if matches.len() >= max_hits {
                        *truncated = true;
                        return;
                    }
                }
            }
            pos = if line_idx + 1 < line_starts.len() {
                line_starts[line_idx + 1] as usize
            } else {
                bytes.len()
            };
        }
        return;
    }
    for line_idx in 0..line_starts.len() {
        let line_str = line_slice_from_starts(text, line_starts, line_idx);
        let mut ctx_cache: Option<Option<Vec<(usize, String)>>> = None;
        for (q_idx, pq) in all_queries.iter().enumerate() {
            if (query_mask & (1u64 << q_idx)) == 0 {
                continue;
            }
            if pq.matches(line_str) {
                let context = if context_lines > 0 {
                    ctx_cache
                        .get_or_insert_with(|| {
                            build_context_from_starts(text, line_starts, line_idx, context_lines)
                        })
                        .clone()
                } else {
                    None
                };
                matches.push(engine::GrepHit {
                    query: pq.raw().to_owned(),
                    path: rel.to_owned(),
                    line: line_idx + 1,
                    text: line_str.trim().to_owned(),
                    context,
                });
                if matches.len() >= max_hits {
                    *truncated = true;
                    return;
                }
            }
        }
    }
}

fn compute_line_starts(text: &str) -> Vec<u32> {
    if text.is_empty() {
        return Vec::new();
    }
    let bytes = text.as_bytes();
    let mut starts = vec![0u32];
    for pos in memchr::memchr_iter(b'\n', bytes) {
        if pos + 1 < bytes.len() {
            if let Ok(next) = u32::try_from(pos + 1) {
                starts.push(next);
            }
        }
    }
    starts
}

/// Non-blocking inline RAM fast path for `slim.grepIndex`: uses single-lock
/// `search_candidates_multi` (applying `scope_prefix` BEFORE the 64-file inline
/// cap), compiles `AhoCorasick` ONCE per call, and scans whole `&cached.text`
/// buffers with `cached.line_starts` binary search.
#[allow(clippy::too_many_arguments)]
pub(super) fn try_grep_index_inline_slab(
    daemon: &crate::project_index::ProjectIndexDaemon,
    _workspace: &Path,
    queries: &[String],
    case_insensitive: bool,
    path: Option<&str>,
    max_hits: usize,
    context_lines: usize,
    fingerprint: &str,
) -> Option<Finished> {
    if !daemon.watcher_active() {
        return None;
    }
    let scope_prefix = path
        .map(|p| p.trim_start_matches("./").trim_end_matches('/').to_owned())
        .filter(|p| !p.is_empty() && p != ".");
    let prepared_queries: Vec<PreparedGrepQuery> = queries
        .iter()
        .take(16)
        .map(|q| {
            if !case_insensitive {
                PreparedGrepQuery::Exact(q.clone())
            } else if q.is_ascii() {
                PreparedGrepQuery::AsciiCi {
                    query: q.clone(),
                    lower: q.to_ascii_lowercase().into_bytes(),
                }
            } else {
                PreparedGrepQuery::UnicodeCi {
                    query: q.clone(),
                    lower: q.to_lowercase(),
                }
            }
        })
        .collect();
    if prepared_queries
        .iter()
        .any(|pq| matches!(pq, PreparedGrepQuery::UnicodeCi { .. }))
    {
        // Trigrams only normalize ASCII case, so non-ASCII UnicodeCi queries must
        // bypass trigram pruning to avoid silent false negatives (`PI-10`).
        return None;
    }
    let raw_queries: Vec<&str> = prepared_queries.iter().map(PreparedGrepQuery::raw).collect();
    let candidates = daemon.search_candidates_multi(&raw_queries, scope_prefix.as_deref())?;
    const MAX_INLINE_GREP_CANDIDATES: usize = 16;
    const MAX_INLINE_GREP_BYTES: usize = 256 * 1024;
    if candidates.len() > MAX_INLINE_GREP_CANDIDATES {
        return None;
    }
    let abs_only: Vec<PathBuf> = candidates.iter().map(|c| c.abs_path.clone()).collect();
    let cached_files = daemon.peek_files_cached(&abs_only)?;
    let total_cached_bytes: usize = cached_files.iter().map(|f| f.text.len()).sum();
    if total_cached_bytes > MAX_INLINE_GREP_BYTES {
        return None;
    }
    let shared_ac = build_shared_ac(&prepared_queries);
    let mut matches = Vec::new();
    let mut truncated = false;
    for (cand, cached) in candidates.iter().zip(cached_files.iter()) {
        scan_with_line_starts(
            &cached.text,
            &cached.line_starts,
            &cand.rel_path,
            &prepared_queries,
            cand.query_mask,
            shared_ac.as_ref(),
            max_hits,
            context_lines,
            &mut matches,
            &mut truncated,
        );
        if truncated {
            break;
        }
    }
    Some(Finished::GrepIndex {
        fingerprint: fingerprint.to_owned(),
        cacheable: true,
        result: Ok(Arc::new(engine::GrepIndexPayload { matches, truncated })),
    })
}

/// Non-blocking inline RAM fast path for `slim.glob` when the file tree is
/// clean and FSEvents watcher is active.
pub(super) fn try_glob_inline_slab(
    daemon: &crate::project_index::ProjectIndexDaemon,
    workspace: &Path,
    path: Option<&str>,
    pattern: Option<&str>,
    max_entries: usize,
    fingerprint: &str,
) -> Option<Finished> {
    if !daemon.is_tree_clean() {
        return None;
    }
    let result = glob_workspace_files_with_daemon(
        workspace,
        path,
        pattern,
        max_entries,
        None,
        Some(daemon),
    );
    Some(Finished::Glob {
        fingerprint: fingerprint.to_owned(),
        result: result.map(Arc::new),
    })
}

/// Non-blocking inline fast path for `slim.outlineMany` when all target files
/// (explicit paths or clean in-RAM glob) are already in the RAM slab.
pub(super) fn try_outline_many_inline_slab(
    daemon: &crate::project_index::ProjectIndexDaemon,
    workspace: &Path,
    input: &OutlineManyInput,
    max_symbols: usize,
    fingerprint: &str,
) -> Option<Finished> {
    let (paths, track_deps): (Vec<(String, PathBuf)>, bool) = match input {
        OutlineManyInput::Paths(raw_paths) => {
            let mut list = Vec::with_capacity(raw_paths.len());
            for raw in raw_paths {
                let abs = crate::tools::resolve_workspace_path_from_root_with_daemon(
                    workspace,
                    raw,
                    Some(daemon),
                )
                .ok()?;
                let rel = crate::tools::display_path(workspace, &abs)
                    .to_string_lossy()
                    .replace('\\', "/");
                list.push((rel, abs));
            }
            (list, true)
        }
        OutlineManyInput::Glob {
            subpath,
            pattern,
            max_files,
        } => {
            if !daemon.is_tree_clean() {
                return None;
            }
            let listing = glob_workspace_files_with_daemon(
                workspace,
                subpath.as_deref(),
                Some(pattern.as_str()),
                *max_files,
                None,
                Some(daemon),
            )
            .ok()?;
            let mut list = Vec::with_capacity(listing.files.len());
            for rel in listing.files.into_iter().take(*max_files) {
                let abs = workspace.join(&rel);
                list.push((rel, abs));
            }
            (list, false)
        }
    };
    let abs_only: Vec<PathBuf> = paths.iter().map(|(_, p)| p.clone()).collect();
    let cached_files = daemon.peek_files_cached(&abs_only)?;
    let entries: Vec<(String, Arc<[crate::tools::outline::OutlineSymbol]>, usize)> = paths
        .into_iter()
        .zip(cached_files.iter())
        .map(|((rel, _), cached)| (rel, cached.outline(), max_symbols))
        .collect();
    Some(Finished::OutlineMany {
        fingerprint: fingerprint.to_owned(),
        entries: Ok(Arc::new(entries)),
        deps: if track_deps { abs_only } else { Vec::new() },
        cacheable: true,
    })
}

/// Non-blocking inline fast path for `slim.graph` when the in-RAM graph is ready.
pub(super) fn try_graph_inline(
    daemon: &crate::project_index::ProjectIndexDaemon,
    op: &str,
    symbol: Option<&str>,
    path: Option<&str>,
    depth: usize,
    limit: usize,
    fingerprint: &str,
) -> Option<Finished> {
    if !daemon.stats().graph_ready {
        return None;
    }
    let res = run_graph_query_with_daemon(daemon, op, symbol, path, depth, limit);
    Some(Finished::Graph {
        fingerprint: fingerprint.to_owned(),
        cacheable: res.is_ok(),
        result: res.map(Arc::new),
    })
}

fn run_read_many_batch(
    tools: &ToolRegistry,
    daemon: Option<&crate::project_index::ProjectIndexDaemon>,
    workspace: &Path,
    specs: &[ReadManySpec],
    default_structured: bool,
    cell: Option<&CancellationToken>,
) -> (Result<Vec<(String, engine::ReadManyItem)>, String>, Vec<PathBuf>, usize) {
    let mut entries = Vec::with_capacity(specs.len());
    let mut deps = Vec::with_capacity(specs.len());
    let mut total_bytes = 2usize;
    let owned_daemon = if daemon.is_none() {
        crate::project_index::existing_for_workspace(workspace)
    } else {
        None
    };
    let daemon = daemon.or(owned_daemon.as_deref());
    let mut misses: Vec<(usize, &ReadManySpec)> = Vec::new();
    let mut ordered: Vec<Option<(String, engine::ReadManyItem, Vec<PathBuf>, usize)>> =
        (0..specs.len()).map(|_| None).collect();
    let mut pending_digests: Vec<(PathBuf, crate::project_index::CachedFileVersion, [u8; 32])> =
        Vec::new();

    if let Some(d) = daemon {
        for (idx, spec) in specs.iter().enumerate() {
            if cell.is_some_and(CancellationToken::is_cancelled) {
                return (Err("readMany cancelled".into()), deps, 0);
            }
            if let Some((key, item, tpaths, est, digest)) =
                try_read_one_spec_from_slab(d, workspace, spec, default_structured)
            {
                if let Some(dig) = digest {
                    pending_digests.push(dig);
                }
                ordered[idx] = Some((key, item, tpaths, est));
            } else {
                misses.push((idx, spec));
            }
        }
        if !pending_digests.is_empty() {
            let refs: Vec<(&Path, &crate::project_index::CachedFileVersion, [u8; 32])> =
                pending_digests
                    .iter()
                    .map(|(p, v, sha)| (p.as_path(), v, *sha))
                    .collect();
            tools.remember_complete_digests_from_cached(&refs);
        }
    } else {
        misses.extend(specs.iter().enumerate());
    }

    for (idx, spec) in misses {
        match read_one_spec(tools, workspace, spec, default_structured, cell) {
            Ok(row) => ordered[idx] = Some(row),
            Err(err) => return (Err(err), deps, 0),
        }
    }

    for row in ordered.into_iter().flatten() {
        let (key, item, target_paths, est) = row;
        total_bytes = total_bytes.saturating_add(est);
        for p in target_paths {
            if !deps.contains(&p) {
                deps.push(p);
            }
        }
        entries.push((key, item));
    }
    (Ok(entries), deps, total_bytes)
}

fn outline_one_path_typed(
    daemon: Option<&crate::project_index::ProjectIndexDaemon>,
    workspace: &Path,
    abs: &Path,
    max_symbols: usize,
) -> Option<(String, Arc<[crate::tools::outline::OutlineSymbol]>, usize)> {
    let rel = crate::tools::display_path(workspace, abs)
        .to_string_lossy()
        .replace('\\', "/");
    let syms: Arc<[crate::tools::outline::OutlineSymbol]> = if let Some(cached) =
        daemon.and_then(|d| d.read_file_cached(abs).ok().flatten())
    {
        cached.outline()
    } else if let Ok(text) = std::fs::read_to_string(abs) {
        Arc::from(crate::tools::outline::extract_outline(abs, &text))
    } else {
        return None;
    };
    Some((rel, syms, max_symbols))
}

fn run_outline_many_batch(
    daemon: Option<&crate::project_index::ProjectIndexDaemon>,
    workspace: &Path,
    input: &OutlineManyInput,
    max_symbols: usize,
    cell: Option<&CancellationToken>,
) -> (
    Result<Vec<(String, Arc<[crate::tools::outline::OutlineSymbol]>, usize)>, String>,
    Vec<PathBuf>,
) {
    let owned_daemon = if daemon.is_none() {
        crate::project_index::for_workspace(workspace).ok()
    } else {
        None
    };
    let daemon = daemon.or(owned_daemon.as_deref());
    let (paths, track_deps) = match input {
        OutlineManyInput::Paths(raw_paths) => {
            let mut resolved_list = Vec::with_capacity(raw_paths.len());
            for raw in raw_paths {
                match crate::tools::resolve_workspace_path_from_root_with_daemon(
                    workspace, raw, daemon,
                ) {
                    Ok(p) => resolved_list.push(p),
                    Err(e) => return (Err(e), Vec::new()),
                }
            }
            (resolved_list, true)
        }
        OutlineManyInput::Glob {
            subpath,
            pattern,
            max_files,
        } => {
            let listing = match glob_workspace_files_with_daemon(
                workspace,
                subpath.as_deref(),
                Some(pattern.as_str()),
                *max_files,
                cell,
                daemon,
            ) {
                Ok(l) => l,
                Err(e) => return (Err(e), Vec::new()),
            };
            let mut resolved_list = Vec::with_capacity(listing.files.len());
            for rel in listing.files.into_iter().take(*max_files) {
                if let Ok(resolved) =
                    crate::tools::resolve_workspace_path_from_root_with_daemon(workspace, &rel, daemon)
                {
                    resolved_list.push(resolved);
                }
            }
            (resolved_list, false)
        }
    };
    let deps = if track_deps { paths.clone() } else { Vec::new() };
    let mut out = Vec::with_capacity(paths.len());
    for abs in &paths {
        if cell.is_some_and(CancellationToken::is_cancelled) {
            return (Err("outlineMany cancelled".into()), deps);
        }
        if let Some(row) = outline_one_path_typed(daemon, workspace, abs, max_symbols) {
            out.push(row);
        }
    }
    (Ok(out), deps)
}

const MAX_GREP_FILE_BYTES: u64 = 10 * 1024 * 1024;

enum SearchableText {
    Cached(Arc<crate::project_index::CachedFile>),
    Disk(Arc<str>, Vec<u32>),
}

impl SearchableText {
    fn text(&self) -> &str {
        match self {
            Self::Cached(c) => &c.text,
            Self::Disk(s, _) => s,
        }
    }

    fn line_starts(&self) -> &[u32] {
        match self {
            Self::Cached(c) => &c.line_starts,
            Self::Disk(_, starts) => starts,
        }
    }
}

fn load_searchable_text(
    abs: &Path,
    daemon: Option<&crate::project_index::ProjectIndexDaemon>,
    disk_cache: &mut HashMap<PathBuf, Option<(Arc<str>, Vec<u32>)>>,
) -> Option<SearchableText> {
    if let Some(cached) = daemon.and_then(|d| d.read_file_cached(abs).ok().flatten()) {
        if cached.text.len() as u64 <= MAX_GREP_FILE_BYTES {
            return Some(SearchableText::Cached(cached));
        }
        return None;
    }
    if let Some(entry) = disk_cache.get(abs) {
        return entry
            .as_ref()
            .map(|(s, starts)| SearchableText::Disk(Arc::clone(s), starts.clone()));
    }
    let loaded = std::fs::metadata(abs)
        .ok()
        .filter(|m| m.is_file() && m.len() <= MAX_GREP_FILE_BYTES)
        .and_then(|_| std::fs::read_to_string(abs).ok())
        .map(|s| {
            let starts = compute_line_starts(&s);
            (Arc::<str>::from(s), starts)
        });
    let out = loaded
        .as_ref()
        .map(|(s, starts)| SearchableText::Disk(Arc::clone(s), starts.clone()));
    disk_cache.insert(abs.to_path_buf(), loaded);
    out
}

enum PreparedGrepQuery {
    Exact(String),
    AsciiCi { query: String, lower: Vec<u8> },
    UnicodeCi { query: String, lower: String },
}

impl PreparedGrepQuery {
    fn raw(&self) -> &str {
        match self {
            Self::Exact(q) | Self::AsciiCi { query: q, .. } | Self::UnicodeCi { query: q, .. } => {
                q.as_str()
            }
        }
    }

    fn matches(&self, line: &str) -> bool {
        match self {
            Self::Exact(q) => line.contains(q.as_str()),
            Self::AsciiCi { lower, .. } => contains_ascii_ci(line.as_bytes(), lower),
            Self::UnicodeCi { lower, .. } => line.to_lowercase().contains(lower.as_str()),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_grep_index_batch(
    daemon: Option<&crate::project_index::ProjectIndexDaemon>,
    workspace: &Path,
    queries: &[String],
    case_insensitive: bool,
    path: Option<&str>,
    max_hits: usize,
    context_lines: usize,
    cell: Option<&CancellationToken>,
) -> Result<engine::GrepIndexPayload, String> {
    let owned_daemon = if daemon.is_none() {
        crate::project_index::for_workspace(workspace).ok()
    } else {
        None
    };
    let daemon = daemon.or(owned_daemon.as_deref());
    let mut matches = Vec::new();
    let mut truncated = false;
    let scope_prefix = path
        .map(|p| p.trim_start_matches("./").trim_end_matches('/').to_owned())
        .filter(|p| !p.is_empty() && p != ".");
    let scope_slash = scope_prefix.as_ref().map(|p| format!("{p}/"));
    let in_scope = |rel: &str| {
        scope_prefix.as_ref().is_none_or(|prefix| {
            rel == *prefix || scope_slash.as_ref().is_some_and(|s| rel.starts_with(s.as_str()))
        })
    };

    let prepared_queries: Vec<PreparedGrepQuery> = queries
        .iter()
        .take(16)
        .map(|q| {
            if !case_insensitive {
                PreparedGrepQuery::Exact(q.clone())
            } else if q.is_ascii() {
                PreparedGrepQuery::AsciiCi {
                    query: q.clone(),
                    lower: q.to_ascii_lowercase().into_bytes(),
                }
            } else {
                PreparedGrepQuery::UnicodeCi {
                    query: q.clone(),
                    lower: q.to_lowercase(),
                }
            }
        })
        .collect();
    let shared_ac = build_shared_ac(&prepared_queries);
    let mut disk_cache: HashMap<PathBuf, Option<(Arc<str>, Vec<u32>)>> = HashMap::new();
    let mut fallback_mask = 0u64;

    let has_unicode_ci = prepared_queries
        .iter()
        .any(|pq| matches!(pq, PreparedGrepQuery::UnicodeCi { .. }));
    let raw_queries: Vec<&str> = prepared_queries.iter().map(PreparedGrepQuery::raw).collect();
    if let Some(candidates) = (!has_unicode_ci)
        .then(|| daemon.and_then(|d| d.search_candidates_multi(&raw_queries, scope_prefix.as_deref())))
        .flatten()
    {
        for cand in candidates {
            if cell.is_some_and(CancellationToken::is_cancelled) {
                return Err("grepIndex cancelled".into());
            }
            let Some(loaded) = load_searchable_text(&cand.abs_path, daemon, &mut disk_cache) else {
                continue;
            };
            scan_with_line_starts(
                loaded.text(),
                loaded.line_starts(),
                &cand.rel_path,
                &prepared_queries,
                cand.query_mask,
                shared_ac.as_ref(),
                max_hits,
                context_lines,
                &mut matches,
                &mut truncated,
            );
            if truncated {
                break;
            }
        }
    } else {
        // Some query had <3 trigram chars or trigram index isn't ready yet:
        // collect candidates for eligible queries and mark the rest for fallback scan.
        let mut candidate_masks: std::collections::BTreeMap<PathBuf, u64> =
            std::collections::BTreeMap::new();
        for (q_idx, pq) in prepared_queries.iter().enumerate() {
            if cell.is_some_and(CancellationToken::is_cancelled) {
                return Err("grepIndex cancelled".into());
            }
            if matches!(pq, PreparedGrepQuery::UnicodeCi { .. }) {
                fallback_mask |= 1u64 << q_idx;
                continue;
            }
            let Some(paths) = daemon.and_then(|d| d.search_candidates(pq.raw())) else {
                fallback_mask |= 1u64 << q_idx;
                continue;
            };
            let bit = 1u64 << q_idx;
            for abs in paths {
                *candidate_masks.entry(abs).or_insert(0) |= bit;
            }
        }
        for (abs, mask) in candidate_masks {
            if cell.is_some_and(CancellationToken::is_cancelled) {
                return Err("grepIndex cancelled".into());
            }
            let rel = crate::tools::display_path(workspace, &abs)
                .to_string_lossy()
                .replace('\\', "/");
            if !in_scope(&rel) {
                continue;
            }
            let Some(loaded) = load_searchable_text(&abs, daemon, &mut disk_cache) else {
                continue;
            };
            scan_with_line_starts(
                loaded.text(),
                loaded.line_starts(),
                &rel,
                &prepared_queries,
                mask,
                shared_ac.as_ref(),
                max_hits,
                context_lines,
                &mut matches,
                &mut truncated,
            );
            if truncated {
                break;
            }
        }
    }

    if !truncated && fallback_mask != 0 {
        let listing = glob_workspace_files_with_daemon(workspace, path, None, 1000, cell, daemon)?;
        let scoped: Vec<(String, PathBuf)> = listing
            .files
            .into_iter()
            .filter(|rel| in_scope(rel))
            .filter_map(|rel| {
                crate::tools::resolve_workspace_path_from_root_with_daemon(workspace, &rel, daemon)
                    .ok()
                    .map(|abs| (rel, abs))
            })
            .collect();
        for (rel, abs) in scoped {
            if cell.is_some_and(CancellationToken::is_cancelled) {
                return Err("grepIndex cancelled".into());
            }
            let Some(loaded) = load_searchable_text(&abs, daemon, &mut disk_cache) else {
                continue;
            };
            scan_with_line_starts(
                loaded.text(),
                loaded.line_starts(),
                &rel,
                &prepared_queries,
                fallback_mask,
                shared_ac.as_ref(),
                max_hits,
                context_lines,
                &mut matches,
                &mut truncated,
            );
            if truncated {
                break;
            }
        }
    }

    Ok(engine::GrepIndexPayload { matches, truncated })
}

fn run_graph_query_with_daemon(
    daemon: &crate::project_index::ProjectIndexDaemon,
    op: &str,
    symbol: Option<&str>,
    path: Option<&str>,
    depth: usize,
    limit: usize,
) -> Result<engine::GraphPayload, String> {
    match op {
        "definitions" => match symbol {
            Some(sym) => Ok(engine::GraphPayload::Definitions(
                daemon.graph_definitions(sym, limit),
            )),
            None => Err("graph definitions requires `symbol`".to_owned()),
        },
        "callers" => match symbol {
            Some(sym) => Ok(engine::GraphPayload::Callers(
                daemon.graph_callers(sym, limit),
            )),
            None => Err("graph callers requires `symbol`".to_owned()),
        },
        "callees" => match (path, symbol) {
            (Some(p), Some(sym)) => Ok(engine::GraphPayload::Callees(
                daemon.graph_callees(p, sym, limit),
            )),
            _ => Err("graph callees requires `path` and `symbol`".to_owned()),
        },
        "imports" => match path {
            Some(p) => {
                let (imports, importers) = daemon.graph_imports(p);
                Ok(engine::GraphPayload::Imports {
                    path: p.to_owned(),
                    imports,
                    importers,
                })
            }
            None => Err("graph imports requires `path`".to_owned()),
        },
        "tests" => match path {
            Some(p) => Ok(engine::GraphPayload::Tests {
                path: p.to_owned(),
                tests: daemon.graph_tests_covering(p, limit),
            }),
            None => Err("graph tests requires `path`".to_owned()),
        },
        "impact" => match symbol.or(path) {
            Some(target) => Ok(engine::GraphPayload::Impact(
                daemon.graph_impact(target, depth, limit),
            )),
            None => Err("graph impact requires `symbol` or `path`".to_owned()),
        },
        "symbols" => match path {
            Some(p) => Ok(engine::GraphPayload::Symbols {
                path: p.to_owned(),
                symbols: daemon.graph_file_symbols(p),
            }),
            None => Err("graph symbols requires `path`".to_owned()),
        },
        other => Err(format!("unsupported graph op `{other}`")),
    }
}

fn run_graph_query(
    daemon: Option<&crate::project_index::ProjectIndexDaemon>,
    workspace: &Path,
    op: &str,
    symbol: Option<&str>,
    path: Option<&str>,
    depth: usize,
    limit: usize,
) -> (Result<engine::GraphPayload, String>, bool) {
    let owned_daemon;
    let daemon = match daemon {
        Some(d) => d,
        None => match crate::project_index::for_workspace(workspace) {
            Ok(d) => {
                owned_daemon = d;
                &owned_daemon
            }
            Err(e) => return (Err(format!("failed to access workspace index: {e}")), false),
        },
    };
    let ready = daemon.stats().graph_ready;
    let res = run_graph_query_with_daemon(daemon, op, symbol, path, depth, limit);
    (res, ready)
}
