//! Lifecycle of one internal call: admission when the program asks for it,
//! start when the scheduler admits it (budget, run guards, task, journal,
//! step event) and settlement when it finishes.

use super::*;
use dispatch::{Concurrency, Done, Finished, Job, Running, Target};
use engine::Payload;

/// Bytes of a failed native output kept in the journal.
pub(super) const MAX_JOURNALED_ERROR_BYTES: usize = 1024;
/// Output a step event carries for display; the program gets all of it.
const MAX_STEP_OUTPUT_BYTES: usize = 16 * 1024;
/// Characters of an unawaited failure kept in the result's note.
const MAX_NOTE_ERROR_CHARS: usize = 200;
/// Threshold past which `codemode.call.v1` `started.arguments` is compacted.
const MAX_JOURNALED_ARGUMENT_BYTES: usize = 1024;
/// Maximum entries kept in the per-cell snapshot read cache.
const MAX_CELL_READ_CACHE: usize = 32;

impl Runtime {
    /// Checks a requested call and resolves what it runs. Nothing is sent
    /// and no budget is used until the call starts.
    pub(super) fn admit_call(
        &self,
        scope: &CellScope<'_>,
        ticket: u32,
        name: String,
        mut arguments: Value,
        raw_arguments: Option<String>,
    ) -> Result<Job, String> {
        if !arguments.is_object() {
            return Err("tool arguments must be an object".into());
        }
        if !self.sensitive_values.0.is_empty() {
            let blocked_args = match raw_arguments.as_deref() {
                Some(raw) => super::stream_normalizer::sensitive_tool_arguments(
                    raw,
                    &self.sensitive_values.0,
                ),
                None => value_contains_sensitive(&arguments, &self.sensitive_values.0),
            };
            if blocked_args || self.redact_sensitive(&name) != name {
                return Err("tool call contains registered sensitive material; use a configured credential reference".into());
            }
        }
        let mut allow_non_zero = false;
        let mut structured = false;
        let mut read_only_override = false;
        let (target, slots) = if let Some(native) = name.strip_prefix("slim.") {
            if native == "shell" {
                allow_non_zero = take_optional_bool(&mut arguments, "allow_non_zero")?;
                read_only_override = match take_optional_bool_opt(&mut arguments, "readonly")? {
                    Some(true) => {
                        if !super::speculative::is_allowlisted_explicit_readonly_shell_value(
                            &arguments,
                        ) {
                            return Err(
                                "slim.shell readonly: true requires an allowlisted read-only command"
                                    .into(),
                            );
                        }
                        true
                    }
                    Some(false) => false,
                    None => super::speculative::is_allowlisted_readonly_shell_value(&arguments),
                };
            } else if matches!(native, "read" | "readMany" | "search" | "list") {
                structured = take_optional_bool(&mut arguments, "structured")?;
            }
            let slots = if matches!(
                native,
                "readMany" | "outlineMany" | "grepIndex" | "graph" | "readArtifact" | "stat"
            ) {
                1
            } else {
                super::tool_schedule::tool_call_slots_value(native, &arguments)
            };
            (
                self.native_target(scope, native, arguments, read_only_override, structured)?,
                slots,
            )
        } else if let Some((server, tool)) = name
            .strip_prefix("mcp.")
            .and_then(|name| name.split_once('.'))
            .filter(|(server, tool)| !server.is_empty() && !tool.is_empty())
        {
            if scope.speculative {
                return Err("MCP calls are not available in speculative read-only cells".into());
            }
            let Some(manager) = self.mcp.clone() else {
                return Err("no MCP servers configured".into());
            };
            let read_only = manager.is_tool_read_only(server, tool);
            if !scope.allow_mutation || !scope.mode.allows_mutation() {
                if !read_only {
                    return Err(format!(
                        "MCP call `{name}` may mutate external state and requires a writable cell"
                    ));
                }
                if !scope.mode.allows_mutation() && !self.mcp_readonly_allowlist.contains(server) {
                    return Err(format!(
                        "MCP server `{server}` is not in the readonly allowlist for {:?} mode",
                        scope.mode
                    ));
                }
            }
            let target = Target::Mcp {
                manager,
                server: server.to_owned(),
                tool: tool.to_owned(),
                arguments,
                read_only,
                exclusive: scope.exclusive_mcp_writes && !read_only,
            };
            (target, 1)
        } else if scope.natives.is_empty() {
            return Err("tool name must be mcp.server.tool".into());
        } else {
            return Err("tool name must be slim.<tool> or mcp.server.tool".into());
        };
        Ok(Job {
            ticket,
            name,
            slots,
            allow_non_zero,
            structured,
            raw_arguments,
            target,
        })
    }

    fn native_target(
        &self,
        scope: &CellScope<'_>,
        name: &str,
        mut arguments: Value,
        read_only_override: bool,
        structured: bool,
    ) -> Result<Target, String> {
        if scope.natives.is_empty() {
            return Err("slim.<tool> functions are only available in Code mode".into());
        }
        if matches!(
            name,
            "readMany" | "outlineMany" | "grepIndex" | "graph" | "readArtifact" | "stat"
        ) {
            if scope.native("read").is_none() {
                return Err(format!("slim.{name} requires read access in this cell"));
            }
            return match name {
                "readMany" => prepare_read_many_target(scope, arguments, structured),
                "outlineMany" => prepare_outline_many_target(scope, arguments),
                "grepIndex" => prepare_grep_index_target(scope, arguments),
                "graph" => prepare_graph_target(scope, arguments),
                "stat" => prepare_stat_target(scope, arguments),
                "readArtifact" => Ok(Target::ReadArtifact {
                    args: arguments.clone(),
                    arguments,
                }),
                _ => unreachable!(),
            };
        }
        let speculative_readonly_shell = scope.speculative
            && name == "shell"
            && scope.mode.allows_mutation()
            && read_only_override
            && super::speculative::is_allowlisted_readonly_shell_value(&arguments);
        if !scope.allow_mutation
            && matches!(name, "write" | "patch" | "shell")
            && !speculative_readonly_shell
        {
            return Err(format!(
                "slim.{name} is not available in Read-only or Plan mode"
            ));
        }
        if scope.speculative && matches!(name, "subagent" | "subagent_control") {
            return Err(format!(
                "slim.{name} is not available in speculative read-only cells"
            ));
        }
        if scope.native(name).is_none() {
            return Err(format!(
                "unknown slim tool: {}; available: {}",
                name.chars().take(64).collect::<String>(),
                native_names(scope.natives).join(", ")
            ));
        }
        if name == "glob" {
            return prepare_glob_target(scope, arguments);
        }
        if name == "git" {
            return prepare_git_target(scope, arguments);
        }
        if name == "subagent" {
            if self.subagent_depth > 0 {
                return Err("subagents cannot spawn sub-subagents (max depth = 1)".into());
            }
            let registry = self
                .subagents
                .clone()
                .ok_or_else(|| "subagents are not enabled in this session".to_owned())?;
            let parsed: super::native_subagent::SubagentInput =
                serde_json::from_value(arguments.clone())
                    .map_err(|err| format!("invalid slim.subagent arguments: {err}"))?;
            let background = parsed.background;
            let req = parsed.into_spawn_request_with_anchors(
                self.active_fork_context.as_deref(),
                &self.active_fork_channel_anchors,
            );
            return Ok(Target::Subagent {
                req: Box::new(req),
                background,
                registry,
                steer_inbox: self.steer_inbox.clone(),
                arguments,
            });
        }
        if name == "subagent_control" {
            if self.subagent_depth > 0 {
                return Err("subagents cannot control parent subagents (max depth = 1)".into());
            }
            let registry = self
                .subagents
                .clone()
                .ok_or_else(|| "subagents are not enabled in this session".to_owned())?;
            let input: super::native_subagent::SubagentControlInput =
                serde_json::from_value(arguments.clone())
                    .map_err(|err| format!("invalid slim.subagent_control arguments: {err}"))?;
            return Ok(Target::SubagentControl {
                input,
                registry,
                steer_inbox: self.steer_inbox.clone(),
                arguments,
            });
        }
        refuse_unsupported(name, &arguments)?;
        if name == "shell" {
            cap_shell_timeout(&mut arguments, scope.deadline)?;
        }
        let mut prepared = self.tools.prepare_invocation_value(
            scope.mode,
            scope.cwd,
            &scope.workspace,
            name,
            arguments.clone(),
        );
        if self.tuning_closed && prepared.error.is_none() && prepared.is_tuning_patch() {
            prepared.reject(TUNING_CLOSED_ERROR);
        }
        let concurrency = if read_only_override {
            Concurrency::Shared {
                coalesce_key: None,
                read_paths: Vec::new(),
            }
        } else if super::tool_schedule::tool_call_is_parallel_snapshot_read(&self.tools, name) {
            let read_paths = (name == "read" && prepared.target_paths.len() == 1)
                .then(|| super::tool_schedule::mutation_path_key(&prepared))
                .flatten()
                .into_iter()
                .collect();
            let coalesce_key =
                (prepared.error.is_none() && prepared.reusable_evidence()).then(|| {
                    if structured && name == "read" {
                        format!("{}:structured", prepared.canonical_fingerprint)
                    } else {
                        prepared.canonical_fingerprint.clone()
                    }
                });
            Concurrency::Shared {
                coalesce_key,
                read_paths,
            }
        } else if super::tool_schedule::is_file_mutation(&prepared)
            && !super::tool_schedule::is_serial_barrier(&prepared)
            && prepared.target_paths.len() <= 1
        {
            super::tool_schedule::mutation_path_key(&prepared)
                .map(|path_key| Concurrency::FileMutation { path_key })
                .unwrap_or(Concurrency::Exclusive)
        } else {
            Concurrency::Exclusive
        };
        Ok(Target::Native {
            concurrency,
            prepared: Arc::new(prepared),
            arguments,
            read_only_override,
        })
    }

    /// Starts every queued call the scheduler admits: budget and run guards,
    /// causal governor preflight, task (or intra-cell/session cache hit), then the
    /// unsynced `started` fact and step event.
    pub(super) async fn start_ready_calls(
        &mut self,
        scope: &CellScope<'_>,
        cell: &engine::Cell,
        state: &mut CellState,
        seq: &mut u64,
        governor: &mut CausalGovernor,
    ) -> Result<(), ProviderError> {
        if !state.calls.has_queued() {
            return Ok(());
        }
        let display_root = scope.workspace.as_ref().map_or(scope.cwd, PathBuf::as_path);
        let daemon = scope.daemon.as_ref();
        let local_writes = self.codemode.session_read_cache.sync_local_writes(daemon);
        let daemon_epochs = daemon.map_or((0, 0, 0, None), |d| {
            (
                d.fs_epoch(),
                d.git_dirty_epoch(),
                d.external_fs_epoch(),
                local_writes,
            )
        });
        let ws_base_rev = self.tools.workspace_revision();
        let path_rev = (self.codemode.global_rev, daemon_epochs.2);
        let has_journal = self.app.run_journal.is_some();
        let has_sensitive = !self.sensitive_values.0.is_empty();
        let can_use_unstat_slab = state.in_flight_mcp == 0
            && self
                .codemode
                .last_opaque_mutation_at
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(500));
        let mut started_facts: Vec<(&str, String, Value)> = Vec::new();

        while let Some(mut job) = state.calls.next_startable() {
            if cell.cancellation.is_cancelled() {
                cell.reject(
                    job.ticket,
                    "cell cancelled or deadline exceeded; call not sent",
                );
                continue;
            }
            let is_read_only = job.is_read_only();
            let is_mutating = !is_read_only;
            if is_mutating && state.store_needs_sync {
                self.flush_codemode_store_sync()?;
                state.store_needs_sync = false;
            }
            let over_total = self.codemode.remaining_calls < job.slots;
            let over_mutating = is_mutating
                && self
                    .codemode
                    .remaining_mutating_calls
                    .is_some_and(|remaining| remaining < job.slots);
            if over_total || over_mutating {
                cell.reject(job.ticket, "tool budget exhausted; the call was not sent");
                continue;
            }
            self.codemode.remaining_calls -= job.slots;
            if is_mutating {
                if let Some(remaining) = self.codemode.remaining_mutating_calls.as_mut() {
                    *remaining -= job.slots;
                }
                self.codemode.cell_had_non_readonly_effect = true;
                state.mutation_epoch = state.mutation_epoch.saturating_add(1);
                match &job.target {
                    Target::Native { prepared, .. }
                        if matches!(prepared.name.as_str(), "write" | "patch")
                            && !prepared.target_paths.is_empty() =>
                    {
                        state.invalidate_read_cache_paths(&prepared.target_paths);
                        state
                            .cell_mutated_paths
                            .push((state.mutation_epoch, prepared.target_paths.clone()));
                        self.codemode
                            .session_read_cache
                            .invalidate_paths(&prepared.target_paths);
                    }
                    _ => {
                        state.read_cache.clear();
                        state.global_mutation_epoch = state.global_mutation_epoch.saturating_add(1);
                        self.codemode.session_read_cache.clear();
                        self.codemode.global_rev = self.codemode.global_rev.saturating_add(1);
                        self.codemode.last_opaque_mutation_at = Some(Instant::now());
                        if let Ok(ws) = scope.workspace.as_deref() {
                            self.tools.invalidate_after_opaque_shell(ws);
                        }
                    }
                }
            }
            self.codemode.used_calls += job.slots;
            let id = format!(
                "{}:{}:{}",
                scope.parent.batch_id, scope.parent.call_id, self.codemode.used_calls
            );
            let effect_target = job_effect_target(&job.target, display_root);
            let mut mcp_fingerprint: Option<(String, String)> = None;
            let mut governor_pending = None;
            let mut cache_hit: Option<(Finished, bool)> = None;
            let raw_args_opt = job.raw_arguments.take();
            let (compact_arguments, step_arguments_raw) = match &mut job.target {
                Target::Mcp {
                    server,
                    tool,
                    arguments,
                    read_only,
                    ..
                } => {
                    if !*read_only {
                        state.in_flight_mcp = state.in_flight_mcp.saturating_add(1);
                    }
                    let raw_args = raw_args_opt.unwrap_or_else(|| arguments.to_string());
                    let fingerprint = crate::tools::hash_fields(&[
                        b"slim-codemode-mcp-v1",
                        server.as_bytes(),
                        tool.as_bytes(),
                        raw_args.as_bytes(),
                    ]);
                    mcp_fingerprint = Some((format!("mcp.{server}.{tool}"), fingerprint));
                    prepare_step_and_journal_args(has_journal, &job.name, arguments, Some(raw_args))
                }
                Target::Glob {
                    path,
                    pattern,
                    max_entries,
                    workspace,
                    fingerprint,
                    arguments,
                } => {
                    let rev = (ws_base_rev, daemon_epochs.0);
                    if let Some(cached) = state
                        .read_cache
                        .get(fingerprint)
                        .and_then(|(_, v)| v.clone_for_cache())
                        .or_else(|| {
                            self.codemode
                                .session_read_cache
                                .get(fingerprint, rev, path_rev)
                        })
                    {
                        cache_hit = Some((cached, true));
                    } else if can_use_unstat_slab {
                        if let Some(d) = daemon.map(Arc::as_ref) {
                            if let Some(inline) = dispatch::try_glob_inline_slab(
                                d,
                                workspace,
                                path.as_deref(),
                                pattern.as_deref(),
                                *max_entries,
                                fingerprint,
                            ) {
                                cache_hit = Some((inline, false));
                            }
                        }
                    }
                    prepare_step_and_journal_args(has_journal, &job.name, arguments, raw_args_opt)
                }
                Target::Git {
                    fingerprint,
                    arguments,
                    ..
                } => {
                    let rev = (ws_base_rev, daemon_epochs.1);
                    if let Some(cached) = state
                        .read_cache
                        .get(fingerprint)
                        .and_then(|(_, v)| v.clone_for_cache())
                        .or_else(|| {
                            self.codemode
                                .session_read_cache
                                .get(fingerprint, rev, path_rev)
                        })
                    {
                        cache_hit = Some((cached, true));
                    }
                    prepare_step_and_journal_args(has_journal, &job.name, arguments, raw_args_opt)
                }
                Target::ReadMany {
                    specs,
                    structured,
                    fingerprint,
                    arguments,
                    ..
                } => {
                    let rev = (ws_base_rev, daemon_epochs.0);
                    if let Some(cached) = state
                        .read_cache
                        .get(fingerprint)
                        .and_then(|(_, v)| v.clone_for_cache())
                        .or_else(|| {
                            self.codemode
                                .session_read_cache
                                .get(fingerprint, rev, path_rev)
                        })
                    {
                        cache_hit = Some((cached, true));
                    } else if can_use_unstat_slab {
                        if let Some(d) = daemon.map(Arc::as_ref) {
                            if let Some(inline) = dispatch::try_read_many_inline_slab(
                                &self.tools,
                                d,
                                specs,
                                *structured,
                                fingerprint,
                            ) {
                                cache_hit = Some((inline, false));
                            }
                        }
                    }
                    prepare_step_and_journal_args(has_journal, &job.name, arguments, raw_args_opt)
                }
                Target::OutlineMany {
                    input,
                    max_symbols,
                    workspace,
                    fingerprint,
                    arguments,
                } => {
                    let rev = (ws_base_rev, daemon_epochs.0);
                    if let Some(cached) = state
                        .read_cache
                        .get(fingerprint)
                        .and_then(|(_, v)| v.clone_for_cache())
                        .or_else(|| {
                            self.codemode
                                .session_read_cache
                                .get(fingerprint, rev, path_rev)
                        })
                    {
                        cache_hit = Some((cached, true));
                    } else if can_use_unstat_slab {
                        if let Some(d) = daemon.map(Arc::as_ref) {
                            if let Some(inline) = dispatch::try_outline_many_inline_slab(
                                d,
                                workspace,
                                input,
                                *max_symbols,
                                fingerprint,
                            ) {
                                cache_hit = Some((inline, false));
                            }
                        }
                    }
                    prepare_step_and_journal_args(has_journal, &job.name, arguments, raw_args_opt)
                }
                Target::GrepIndex {
                    queries,
                    case_insensitive,
                    path,
                    max_hits,
                    context_lines,
                    workspace,
                    fingerprint,
                    arguments,
                } => {
                    let rev = (ws_base_rev, daemon_epochs.0);
                    if let Some(cached) = state
                        .read_cache
                        .get(fingerprint)
                        .and_then(|(_, v)| v.clone_for_cache())
                        .or_else(|| {
                            self.codemode
                                .session_read_cache
                                .get(fingerprint, rev, path_rev)
                        })
                    {
                        cache_hit = Some((cached, true));
                    } else if can_use_unstat_slab {
                        if let Some(d) = daemon.map(Arc::as_ref) {
                            if let Some(inline) = dispatch::try_grep_index_inline_slab(
                                d,
                                workspace,
                                queries,
                                *case_insensitive,
                                path.as_deref(),
                                *max_hits,
                                *context_lines,
                                fingerprint,
                            ) {
                                cache_hit = Some((inline, false));
                            }
                        }
                    }
                    prepare_step_and_journal_args(has_journal, &job.name, arguments, raw_args_opt)
                }
                Target::Graph {
                    op,
                    symbol,
                    path,
                    depth,
                    limit,
                    fingerprint,
                    arguments,
                    ..
                } => {
                    let rev = (ws_base_rev, daemon_epochs.0);
                    if let Some(cached) = state
                        .read_cache
                        .get(fingerprint)
                        .and_then(|(_, v)| v.clone_for_cache())
                        .or_else(|| {
                            self.codemode
                                .session_read_cache
                                .get(fingerprint, rev, path_rev)
                        })
                    {
                        cache_hit = Some((cached, true));
                    } else if let Some(d) = daemon.map(Arc::as_ref) {
                        if let Some(inline) = dispatch::try_graph_inline(
                            d,
                            op,
                            symbol.as_deref(),
                            path.as_deref(),
                            *depth,
                            *limit,
                            fingerprint,
                        ) {
                            cache_hit = Some((inline, false));
                        }
                    }
                    prepare_step_and_journal_args(has_journal, &job.name, arguments, raw_args_opt)
                }
                Target::Stat {
                    paths,
                    workspace,
                    fingerprint,
                    arguments,
                } => {
                    let rev = (ws_base_rev, daemon_epochs.0);
                    if let Some(cached) = state
                        .read_cache
                        .get(fingerprint)
                        .and_then(|(_, v)| v.clone_for_cache())
                        .or_else(|| {
                            self.codemode
                                .session_read_cache
                                .get(fingerprint, rev, path_rev)
                        })
                    {
                        cache_hit = Some((cached, true));
                    } else if can_use_unstat_slab {
                        if let Some(d) = daemon.map(Arc::as_ref) {
                            if let Some(inline) =
                                dispatch::try_stat_inline_slab(d, workspace, paths, fingerprint)
                            {
                                cache_hit = Some((inline, false));
                            }
                        }
                    }
                    prepare_step_and_journal_args(has_journal, &job.name, arguments, raw_args_opt)
                }
                Target::ReadArtifact { args, arguments } => {
                    let raw_args = raw_args_opt.unwrap_or_else(|| args.to_string());
                    let raw = self.read_artifact_page_with_cap(&raw_args, 256 * 1024);
                    cache_hit = Some((Finished::ArtifactRaw { raw }, false));
                    prepare_step_and_journal_args(has_journal, &job.name, arguments, Some(raw_args))
                }
                Target::Subagent { arguments, .. } | Target::SubagentControl { arguments, .. } => {
                    prepare_step_and_journal_args(has_journal, &job.name, arguments, raw_args_opt)
                }
                Target::Native {
                    prepared,
                    arguments,
                    concurrency,
                    ..
                } => {
                    if let Some(tx) = state.atomic_tx.as_mut() {
                        if matches!(prepared.name.as_str(), "write" | "patch") {
                            const MAX_ATOMIC_BACKUP_BYTES: u64 = 8 * 1024 * 1024;
                            let to_backup: Vec<PathBuf> = prepared
                                .target_paths
                                .iter()
                                .filter(|p| !tx.backups.iter().any(|(existing, _)| existing == *p))
                                .cloned()
                                .collect();
                            if !to_backup.is_empty() {
                                let loaded = tokio::task::spawn_blocking(move || {
                                    to_backup
                                        .into_iter()
                                        .map(|path| {
                                            let backup = match std::fs::metadata(&path) {
                                                Err(err)
                                                    if err.kind()
                                                        == std::io::ErrorKind::NotFound =>
                                                {
                                                    AtomicBackup::Missing
                                                }
                                                Err(_) => AtomicBackup::TooLarge,
                                                Ok(meta)
                                                    if meta.len() > MAX_ATOMIC_BACKUP_BYTES =>
                                                {
                                                    AtomicBackup::TooLarge
                                                }
                                                Ok(_) => match std::fs::read(&path) {
                                                    Ok(bytes) => AtomicBackup::Content(bytes),
                                                    Err(_) => AtomicBackup::TooLarge,
                                                },
                                            };
                                            (path, backup)
                                        })
                                        .collect::<Vec<_>>()
                                })
                                .await
                                .unwrap_or_default();
                                if loaded
                                    .iter()
                                    .any(|(_, b)| matches!(b, AtomicBackup::TooLarge))
                                {
                                    Arc::make_mut(prepared).reject(
                                        "slim.atomic() cannot back up a pre-existing file larger than 8 MiB or unreadable; mutate it outside slim.atomic()",
                                    );
                                }
                                tx.backups.extend(loaded);
                            }
                        }
                    }
                    self.run_guards.admit_codemode(&id, Arc::make_mut(prepared));
                    if prepared.error.is_some() {
                        if let Concurrency::Shared { coalesce_key, .. } = concurrency {
                            *coalesce_key = None;
                        }
                        {
                            let outcome =
                                self.tools.execute_prepared_with_cancellation_and_progress(
                                    prepared,
                                    None,
                                    |_| {},
                                );
                            cache_hit = Some((Finished::Native(Arc::new(outcome)), true));
                        }
                    } else if is_read_only {
                        if let Concurrency::Shared {
                            coalesce_key: Some(key),
                            ..
                        } = concurrency
                        {
                            let rev = (ws_base_rev, daemon_epochs.0);
                            if let Some(cached) = state
                                .read_cache
                                .get(key)
                                .and_then(|(_, v)| v.clone_for_cache())
                                .or_else(|| {
                                    self.codemode.session_read_cache.get(key, rev, path_rev)
                                })
                                .filter(|cached| {
                                    (!matches!(cached, dispatch::Finished::ReadStructured { .. })
                                        || job.structured)
                                        && (!matches!(cached, dispatch::Finished::ReadText { .. })
                                            || !job.structured)
                                })
                            {
                                cache_hit = Some((cached, true));
                            }
                        }
                        if cache_hit.is_none() && can_use_unstat_slab {
                            if let Some(d) = daemon.map(Arc::as_ref) {
                                if prepared.name == "read" {
                                    let inline = if job.structured {
                                        dispatch::try_read_structured_inline_slab(
                                            &self.tools,
                                            d,
                                            display_root,
                                            prepared,
                                        )
                                    } else {
                                        dispatch::try_read_text_inline_slab(
                                            &self.tools,
                                            d,
                                            prepared,
                                        )
                                    };
                                    if let Some(inline) = inline {
                                        cache_hit = Some((inline, false));
                                    }
                                } else if prepared.name == "list" {
                                    if let Some(inline) =
                                        dispatch::try_list_inline_slab(d, display_root, prepared)
                                    {
                                        cache_hit = Some((inline, false));
                                    }
                                }
                            }
                        }
                    }
                    let (pending, observations) =
                        governor.observe_before_identified(prepared, scope.parent.batch_id, &id);
                    self.emit_governor_observations(observations, seq)?;
                    governor_pending = Some(pending);
                    prepare_step_and_journal_args(has_journal, &job.name, arguments, raw_args_opt)
                }
            };
            let step_arguments = if has_sensitive {
                self.redact_sensitive(&step_arguments_raw)
            } else {
                step_arguments_raw
            };
            let step = crate::EventKind::ToolStepStarted {
                batch_id: scope.parent.batch_id.into(),
                call_id: scope.parent.call_id.into(),
                step_id: id.clone(),
                name: job.name.clone(),
                arguments: step_arguments,
            };
            let job_name_for_journal = has_journal.then(|| job.name.clone());
            if let Some((finished, from_cache)) = cache_hit {
                let prepared = match &job.target {
                    Target::Native { prepared, .. } => Some(Arc::clone(prepared)),
                    _ => None,
                };
                state.calls.push_cached(
                    id.clone(),
                    job,
                    is_read_only,
                    from_cache,
                    effect_target,
                    prepared,
                    state.mutation_epoch,
                    state.global_mutation_epoch,
                    daemon_epochs,
                    governor_pending,
                    finished,
                );
            } else {
                state.calls.spawn(
                    id.clone(),
                    job,
                    is_read_only,
                    effect_target,
                    state.mutation_epoch,
                    state.global_mutation_epoch,
                    daemon_epochs,
                    governor_pending,
                );
            }
            if let (Some(jname), Some(compact)) = (job_name_for_journal, compact_arguments) {
                let started = json!({
                    "parent_call_id": scope.parent.call_id,
                    "name": jname,
                    "status": "started",
                    "arguments": compact,
                });
                started_facts.push((CALL_NAMESPACE, id.clone(), started));
            }
            push_runtime_event(&mut self.app, seq, step)?;
            if let Some((tool_name, fingerprint)) = mcp_fingerprint {
                let observations = governor.observe_external_call(
                    scope.parent.batch_id,
                    &id,
                    &tool_name,
                    fingerprint,
                );
                self.emit_governor_observations(observations, seq)?;
            }
        }
        if !started_facts.is_empty() {
            self.persist_codemode_facts_unsynced_batch(started_facts)?;
        }
        Ok(())
    }

    /// Settles a finished call: redaction, the bridge limit, run guards,
    /// causal governor, language-server sync, the program's promise, then
    /// the artifact, the terminal fact and step event.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn finish_call(
        &mut self,
        scope: &CellScope<'_>,
        cell: &engine::Cell,
        state: &mut CellState,
        seq: &mut u64,
        governor: &mut CausalGovernor,
        done: Done,
        batch_out: Option<&mut Vec<(u32, Result<Payload, String>)>>,
        facts_out: Option<&mut Vec<(&'static str, String, Value)>>,
    ) -> Result<(), ProviderError> {
        let Done {
            mut running,
            finished,
        } = done;
        let has_journal = self.app.run_journal.is_some();
        let mut fact = has_journal.then(|| {
            json!({
                "parent_call_id": scope.parent.call_id, "name": running.name,
                "duration_ms": elapsed_millis(running.started),
            })
        });
        let mut artifact = None;
        let mut diff = None;
        let (status, response, step_preview) = match finished {
            Ok(Finished::Mcp(outcome)) => {
                let (status, response, result_bytes, step_preview) = self.mcp_response(
                    outcome,
                    &running,
                    cell,
                    state,
                    scope.workspace.as_deref().ok(),
                );
                if let Some(fact) = fact.as_mut() {
                    match &response {
                        Ok(_) => {
                            fact["result"] = json!({
                                "result_bytes": result_bytes,
                                "is_error": status == "failed",
                            });
                            if status == "failed" {
                                fact["error"] =
                                    json!(prefix(&step_preview, MAX_JOURNALED_ERROR_BYTES));
                                fact["error_bytes"] = json!(result_bytes);
                            }
                        }
                        Err(error) => {
                            fact["error"] = json!(prefix(error, MAX_JOURNALED_ERROR_BYTES));
                            fact["error_bytes"] = json!(error.len());
                        }
                    }
                }
                (status, response, step_preview)
            }
            Ok(Finished::Glob {
                fingerprint,
                result,
            }) => {
                let (status, response, output_bytes, step_preview) = self.glob_response(
                    scope,
                    &running,
                    state,
                    &fingerprint,
                    result,
                    governor,
                    seq,
                )?;
                if let Some(fact) = fact.as_mut() {
                    match &response {
                        Ok(_) => {
                            fact["result"] = json!({ "output_bytes": output_bytes });
                        }
                        Err(error) => {
                            fact["error"] = json!(prefix(error, MAX_JOURNALED_ERROR_BYTES));
                            fact["error_bytes"] = json!(error.len());
                        }
                    }
                }
                (status, response, step_preview)
            }
            Ok(Finished::Git {
                fingerprint,
                result,
            }) => {
                let (status, response, output_bytes, step_preview) =
                    self.git_response(&running, state, &fingerprint, result);
                if let Some(fact) = fact.as_mut() {
                    match &response {
                        Ok(_) => {
                            fact["result"] = json!({ "output_bytes": output_bytes });
                        }
                        Err(error) => {
                            fact["error"] = json!(prefix(error, MAX_JOURNALED_ERROR_BYTES));
                            fact["error_bytes"] = json!(error.len());
                        }
                    }
                }
                (status, response, step_preview)
            }
            Ok(Finished::Graph {
                fingerprint,
                result,
                cacheable,
            }) => {
                let (status, response, output_bytes, step_preview) =
                    self.graph_response(&running, state, &fingerprint, result, cacheable);
                if let Some(fact) = fact.as_mut() {
                    match &response {
                        Ok(_) => {
                            fact["result"] = json!({ "output_bytes": output_bytes });
                        }
                        Err(error) => {
                            fact["error"] = json!(prefix(error, MAX_JOURNALED_ERROR_BYTES));
                            fact["error_bytes"] = json!(error.len());
                        }
                    }
                }
                (status, response, step_preview)
            }
            Ok(Finished::Stat {
                fingerprint,
                entries,
                deps,
                cacheable,
            }) => {
                let (status, response, output_bytes, step_preview) =
                    self.stat_response(&running, state, &fingerprint, entries, deps, cacheable);
                if let Some(fact) = fact.as_mut() {
                    match &response {
                        Ok(_) => {
                            fact["result"] = json!({ "output_bytes": output_bytes });
                        }
                        Err(error) => {
                            fact["error"] = json!(prefix(error, MAX_JOURNALED_ERROR_BYTES));
                            fact["error_bytes"] = json!(error.len());
                        }
                    }
                }
                (status, response, step_preview)
            }
            Ok(Finished::ArtifactRaw { raw }) => {
                let (status, response, output_bytes, step_preview) =
                    self.artifact_raw_response(&running, raw);
                if let Some(fact) = fact.as_mut() {
                    match &response {
                        Ok(_) => {
                            fact["result"] = json!({ "output_bytes": output_bytes });
                        }
                        Err(error) => {
                            fact["error"] = json!(prefix(error, MAX_JOURNALED_ERROR_BYTES));
                            fact["error_bytes"] = json!(error.len());
                        }
                    }
                }
                (status, response, step_preview)
            }
            Ok(Finished::ListInline {
                fingerprint,
                entries,
                total,
                path,
                dep,
                output_bytes,
            }) => {
                let (status, response, reported_bytes, step_preview) = self.list_inline_response(
                    scope,
                    &mut running,
                    state,
                    &fingerprint,
                    entries,
                    total,
                    path,
                    dep,
                    output_bytes,
                    governor,
                    seq,
                )?;
                if let Some(fact) = fact.as_mut() {
                    match &response {
                        Ok(_) => {
                            fact["result"] = json!({ "output_bytes": reported_bytes });
                        }
                        Err(error) => {
                            fact["error"] = json!(prefix(error, MAX_JOURNALED_ERROR_BYTES));
                            fact["error_bytes"] = json!(error.len());
                        }
                    }
                }
                (status, response, step_preview)
            }
            Ok(Finished::ReadStructured {
                fingerprint,
                slice,
                path,
                dep,
                output_bytes,
            }) => {
                let (status, response, reported_bytes, step_preview) = self
                    .read_structured_response(
                        scope,
                        &mut running,
                        state,
                        &fingerprint,
                        slice,
                        path,
                        dep,
                        output_bytes,
                        governor,
                        seq,
                    )?;
                if let Some(fact) = fact.as_mut() {
                    match &response {
                        Ok(_) => {
                            fact["result"] = json!({ "output_bytes": reported_bytes });
                        }
                        Err(error) => {
                            fact["error"] = json!(prefix(error, MAX_JOURNALED_ERROR_BYTES));
                            fact["error_bytes"] = json!(error.len());
                        }
                    }
                }
                (status, response, step_preview)
            }
            Ok(Finished::ReadText {
                fingerprint,
                text,
                start,
                end,
                suffix,
                path,
                dep,
                output_bytes,
            }) => {
                let (status, response, reported_bytes, step_preview) = self.read_text_response(
                    scope,
                    &mut running,
                    state,
                    &fingerprint,
                    text,
                    start,
                    end,
                    suffix,
                    path,
                    dep,
                    output_bytes,
                    governor,
                    seq,
                )?;
                if let Some(fact) = fact.as_mut() {
                    match &response {
                        Ok(_) => {
                            fact["result"] = json!({ "output_bytes": reported_bytes });
                        }
                        Err(error) => {
                            fact["error"] = json!(prefix(error, MAX_JOURNALED_ERROR_BYTES));
                            fact["error_bytes"] = json!(error.len());
                        }
                    }
                }
                (status, response, step_preview)
            }
            Ok(Finished::ReadMany {
                fingerprint,
                entries,
                deps,
                total_bytes,
                cacheable,
            }) => {
                let (status, response, reported_bytes, step_preview) = match entries {
                    Ok(entries) => {
                        if !running.from_cache && cacheable {
                            let cached = Finished::ReadMany {
                                fingerprint: fingerprint.clone(),
                                entries: Ok(Arc::clone(&entries)),
                                deps,
                                total_bytes,
                                cacheable: true,
                            };
                            self.cache_read_result(state, &running, &fingerprint, &cached);
                        }
                        let payload_entries = if self.sensitive_values.0.is_empty() {
                            entries
                        } else {
                            let redacted: Vec<(String, engine::ReadManyItem)> = entries
                                .iter()
                                .map(|(k, item)| {
                                    let rk = self.redact_sensitive(k);
                                    let ritem = match item {
                                        engine::ReadManyItem::Text(s) => {
                                            engine::ReadManyItem::Text(self.redact_sensitive(s))
                                        }
                                        engine::ReadManyItem::SlabSlice {
                                            text,
                                            start,
                                            end,
                                            suffix,
                                        } => {
                                            let slice = text.get(*start..*end).unwrap_or("");
                                            let mut s = self.redact_sensitive(slice);
                                            if let Some(suf) = suffix {
                                                s.push_str(suf);
                                            }
                                            engine::ReadManyItem::Text(s)
                                        }
                                        engine::ReadManyItem::Structured(sl) => {
                                            let content = self.redact_sensitive(
                                                sl.text.get(sl.start..sl.end).unwrap_or(""),
                                            );
                                            let len = content.len();
                                            engine::ReadManyItem::Structured(
                                                engine::StructuredReadSlice {
                                                    path: self.redact_sensitive(&sl.path),
                                                    text: Arc::from(content),
                                                    start: 0,
                                                    end: len,
                                                    first_line: sl.first_line,
                                                    total_lines: sl.total_lines,
                                                    next_offset: sl.next_offset,
                                                    complete: sl.complete,
                                                },
                                            )
                                        }
                                    };
                                    (rk, ritem)
                                })
                                .collect();
                            Arc::new(redacted)
                        };
                        if total_bytes > MAX_JSON_BYTES {
                            let msg = format!(
                                "{} output exceeds the 1 MiB bridge limit; narrow the request",
                                running.name
                            );
                            let preview = prefix(&msg, MAX_STEP_OUTPUT_BYTES).to_owned();
                            ("failed", Err(msg.clone()), msg.len(), preview)
                        } else {
                            let preview = format!(
                                "<{} file(s), ~{} bytes>",
                                payload_entries.len(),
                                total_bytes
                            );
                            (
                                "completed",
                                Ok(Payload::ReadMany(payload_entries)),
                                total_bytes,
                                preview,
                            )
                        }
                    }
                    Err(error) => {
                        let error = if self.sensitive_values.0.is_empty() {
                            error
                        } else {
                            self.redact_sensitive(&error)
                        };
                        let bytes = error.len();
                        let preview = prefix(&error, MAX_STEP_OUTPUT_BYTES).to_owned();
                        ("failed", Err(error), bytes, preview)
                    }
                };
                if let Some(fact) = fact.as_mut() {
                    match &response {
                        Ok(_) => {
                            fact["result"] = json!({ "output_bytes": reported_bytes });
                        }
                        Err(error) => {
                            fact["error"] = json!(prefix(error, MAX_JOURNALED_ERROR_BYTES));
                            fact["error_bytes"] = json!(error.len());
                        }
                    }
                }
                (status, response, step_preview)
            }
            Ok(Finished::JsonValue {
                fingerprint,
                value,
                deps,
                cacheable,
            }) => {
                let (status, response, output_bytes, step_preview) = match value {
                    Ok(v) => {
                        if !running.from_cache && cacheable {
                            let cached = Finished::JsonValue {
                                fingerprint: fingerprint.clone(),
                                value: Ok(Arc::clone(&v)),
                                deps,
                                cacheable: true,
                            };
                            self.cache_read_result(state, &running, &fingerprint, &cached);
                        }
                        let payload_val = if self.sensitive_values.0.is_empty() {
                            v
                        } else {
                            let mut redacted = (*v).clone();
                            redact_value(&mut redacted, &self.sensitive_values.0);
                            Arc::new(redacted)
                        };
                        match json_serialized_len_bounded(&payload_val, MAX_JSON_BYTES) {
                            None => {
                                let msg = format!(
                                    "{} output exceeds the 1 MiB bridge limit; narrow the request",
                                    running.name
                                );
                                let preview = prefix(&msg, MAX_STEP_OUTPUT_BYTES).to_owned();
                                ("failed", Err(msg.clone()), msg.len(), preview)
                            }
                            Some(raw_len) => {
                                let preview = format!("<{} bytes JSON>", raw_len);
                                (
                                    "completed",
                                    Ok(Payload::JsonValue(payload_val)),
                                    raw_len,
                                    preview,
                                )
                            }
                        }
                    }
                    Err(error) => {
                        let error = if self.sensitive_values.0.is_empty() {
                            error
                        } else {
                            self.redact_sensitive(&error)
                        };
                        let bytes = error.len();
                        let preview = prefix(&error, MAX_STEP_OUTPUT_BYTES).to_owned();
                        ("failed", Err(error), bytes, preview)
                    }
                };
                if let Some(fact) = fact.as_mut() {
                    match &response {
                        Ok(_) => {
                            fact["result"] = json!({ "output_bytes": output_bytes });
                        }
                        Err(error) => {
                            fact["error"] = json!(prefix(error, MAX_JOURNALED_ERROR_BYTES));
                            fact["error_bytes"] = json!(error.len());
                        }
                    }
                }
                (status, response, step_preview)
            }
            Ok(Finished::GrepIndex {
                fingerprint,
                result,
                cacheable,
            }) => {
                let (status, response, output_bytes, step_preview) = match result {
                    Ok(payload) => {
                        if !running.from_cache && cacheable {
                            let cached = Finished::GrepIndex {
                                fingerprint: fingerprint.clone(),
                                result: Ok(Arc::clone(&payload)),
                                cacheable: true,
                            };
                            self.cache_read_result(state, &running, &fingerprint, &cached);
                        }
                        let payload = if self.sensitive_values.0.is_empty() {
                            payload
                        } else {
                            let mut redacted = (*payload).clone();
                            for hit in &mut redacted.matches {
                                hit.query = self.redact_sensitive(&hit.query);
                                hit.path = self.redact_sensitive(&hit.path);
                                hit.text = self.redact_sensitive(&hit.text);
                                if let Some(ctx_lines) = hit.context.as_mut() {
                                    for (_, text) in ctx_lines.iter_mut() {
                                        *text = self.redact_sensitive(text);
                                    }
                                }
                            }
                            Arc::new(redacted)
                        };
                        let approx_bytes: usize = payload
                            .matches
                            .iter()
                            .map(|h| {
                                let ctx_bytes: usize = h
                                    .context
                                    .as_ref()
                                    .map_or(0, |c| c.iter().map(|(_, t)| t.len() + 24).sum());
                                h.query.len() + h.path.len() + h.text.len() + ctx_bytes + 48
                            })
                            .sum::<usize>()
                            + 32;
                        if approx_bytes > MAX_JSON_BYTES {
                            let msg = format!(
                                "{} output exceeds the 1 MiB bridge limit; narrow the request",
                                running.name
                            );
                            let preview = prefix(&msg, MAX_STEP_OUTPUT_BYTES).to_owned();
                            ("failed", Err(msg.clone()), msg.len(), preview)
                        } else {
                            let preview = format!(
                                "<{} matches, ~{} bytes>",
                                payload.matches.len(),
                                approx_bytes
                            );
                            (
                                "completed",
                                Ok(Payload::GrepIndex(payload)),
                                approx_bytes,
                                preview,
                            )
                        }
                    }
                    Err(error) => {
                        let error = if self.sensitive_values.0.is_empty() {
                            error
                        } else {
                            self.redact_sensitive(&error)
                        };
                        let bytes = error.len();
                        let preview = prefix(&error, MAX_STEP_OUTPUT_BYTES).to_owned();
                        ("failed", Err(error), bytes, preview)
                    }
                };
                if let Some(fact) = fact.as_mut() {
                    match &response {
                        Ok(_) => {
                            fact["result"] = json!({ "output_bytes": output_bytes });
                        }
                        Err(error) => {
                            fact["error"] = json!(prefix(error, MAX_JOURNALED_ERROR_BYTES));
                            fact["error_bytes"] = json!(error.len());
                        }
                    }
                }
                (status, response, step_preview)
            }
            Ok(Finished::OutlineMany {
                fingerprint,
                entries,
                deps,
                cacheable,
            }) => {
                let (status, response, output_bytes, step_preview) = match entries {
                    Ok(entries) => {
                        if !running.from_cache && cacheable {
                            let cached = Finished::OutlineMany {
                                fingerprint: fingerprint.clone(),
                                entries: Ok(Arc::clone(&entries)),
                                deps,
                                cacheable: true,
                            };
                            self.cache_read_result(state, &running, &fingerprint, &cached);
                        }
                        let approx_bytes: usize = entries
                            .iter()
                            .map(|(rel, syms, max_s)| {
                                rel.len()
                                    + 8
                                    + syms
                                        .iter()
                                        .take(*max_s)
                                        .map(|s| {
                                            s.kind.len() + s.name.len() + s.signature.len() + 48
                                        })
                                        .sum::<usize>()
                            })
                            .sum::<usize>()
                            + 16;
                        if approx_bytes > MAX_JSON_BYTES {
                            let msg = format!(
                                "{} output exceeds the 1 MiB bridge limit; narrow the request",
                                running.name
                            );
                            let preview = prefix(&msg, MAX_STEP_OUTPUT_BYTES).to_owned();
                            ("failed", Err(msg.clone()), msg.len(), preview)
                        } else if self.sensitive_values.0.is_empty() {
                            let preview =
                                format!("<{} outlined, ~{} bytes>", entries.len(), approx_bytes);
                            (
                                "completed",
                                Ok(Payload::OutlineMany(entries)),
                                approx_bytes,
                                preview,
                            )
                        } else {
                            let mut out = serde_json::Map::with_capacity(entries.len());
                            for (rel, syms, max_s) in entries.iter() {
                                let arr: Vec<Value> = syms
                                    .iter()
                                    .take(*max_s)
                                    .map(|s| {
                                        json!({
                                            "kind": s.kind,
                                            "name": s.name,
                                            "start_line": s.start_line,
                                            "end_line": s.end_line,
                                            "signature": s.signature,
                                        })
                                    })
                                    .collect();
                                out.insert(rel.clone(), Value::Array(arr));
                            }
                            let mut val = Value::Object(out);
                            redact_value(&mut val, &self.sensitive_values.0);
                            let preview =
                                format!("<{} outlined, ~{} bytes>", entries.len(), approx_bytes);
                            (
                                "completed",
                                Ok(Payload::JsonValue(Arc::new(val))),
                                approx_bytes,
                                preview,
                            )
                        }
                    }
                    Err(error) => {
                        let error = if self.sensitive_values.0.is_empty() {
                            error
                        } else {
                            self.redact_sensitive(&error)
                        };
                        let bytes = error.len();
                        let preview = prefix(&error, MAX_STEP_OUTPUT_BYTES).to_owned();
                        ("failed", Err(error), bytes, preview)
                    }
                };
                if let Some(fact) = fact.as_mut() {
                    match &response {
                        Ok(_) => {
                            fact["result"] = json!({ "output_bytes": output_bytes });
                        }
                        Err(error) => {
                            fact["error"] = json!(prefix(error, MAX_JOURNALED_ERROR_BYTES));
                            fact["error_bytes"] = json!(error.len());
                        }
                    }
                }
                (status, response, step_preview)
            }
            Ok(Finished::Subagent(result)) => {
                let (status, response, output_bytes, step_preview) =
                    self.subagent_response(&running, state, result);
                if let Some(fact) = fact.as_mut() {
                    match &response {
                        Ok(_) => {
                            fact["result"] = json!({ "output_bytes": output_bytes });
                        }
                        Err(error) => {
                            fact["error"] = json!(prefix(error, MAX_JOURNALED_ERROR_BYTES));
                            fact["error_bytes"] = json!(error.len());
                        }
                    }
                }
                (status, response, step_preview)
            }
            Ok(Finished::Native(outcome)) => {
                let (status, response, output_bytes, step_preview, result, edit_diff) = self
                    .native_response(scope, &mut running, state, outcome, governor, seq)
                    .await?;
                diff = edit_diff;
                if let Some(fact) = fact.as_mut() {
                    match &response {
                        Ok(_) => {
                            fact["result"] = json!({"output_bytes": output_bytes});
                        }
                        Err(error) => {
                            fact["error"] = json!(prefix(error, MAX_JOURNALED_ERROR_BYTES));
                            fact["error_bytes"] = json!(error.len());
                        }
                    }
                }
                artifact = Some(result);
                (status, response, step_preview)
            }
            Err(error) => {
                let error = format!("{} task failed: {error}", running.name);
                if let Some(fact) = fact.as_mut() {
                    fact["error"] = json!(prefix(&error, MAX_JOURNALED_ERROR_BYTES));
                    fact["error_bytes"] = json!(error.len());
                }
                let preview = prefix(&error, MAX_STEP_OUTPUT_BYTES).to_owned();
                ("failed", Err(error), preview)
            }
        };
        if let Some(fact) = fact.as_mut() {
            fact["status"] = json!(status);
        }
        if state.returned && (status != "completed" || response.is_err()) {
            let error = response.as_ref().err().map_or(status, String::as_str);
            state.unawaited_failures.push(format!(
                "{} ({})",
                running.name,
                error.chars().take(MAX_NOTE_ERROR_CHARS).collect::<String>()
            ));
        }
        let step = crate::EventKind::ToolStepFinished {
            batch_id: scope.parent.batch_id.into(),
            call_id: scope.parent.call_id.into(),
            step_id: running.id.clone(),
            name: running.name.clone(),
            success: status == "completed" && response.is_ok(),
            duration_ms: elapsed_millis(running.started),
            output: step_preview,
            diff,
        };
        if let Some(batch) = batch_out {
            batch.push((running.ticket, response));
        } else {
            cell.settle(running.ticket, response);
        }
        if let Some(result) = &artifact {
            self.record_existing_artifact(result, seq)?;
        }
        if let Some(fact) = fact {
            if let Some(buf) = facts_out {
                buf.push((CALL_NAMESPACE, running.id, fact));
            } else {
                self.persist_codemode_fact_unsynced(CALL_NAMESPACE, &running.id, fact)?;
            }
        }
        push_runtime_event(&mut self.app, seq, step)
    }

    fn cache_read_result(
        &mut self,
        state: &mut CellState,
        running: &Running,
        key: &str,
        value: &Finished,
    ) {
        if !running.is_read_only
            || state.in_flight_mcp != 0
            || running.global_mutation_epoch != state.global_mutation_epoch
        {
            return;
        }
        let deps: Vec<PathBuf> = match value {
            Finished::Native(outcome) => outcome
                .receipt
                .dependencies
                .iter()
                .map(|dep| dep.path.clone())
                .collect(),
            Finished::JsonValue { deps, .. }
            | Finished::ReadMany { deps, .. }
            | Finished::OutlineMany { deps, .. }
            | Finished::Stat { deps, .. } => deps.clone(),
            Finished::ReadStructured { path, .. }
            | Finished::ReadText { path, .. }
            | Finished::ListInline { path, .. } => {
                vec![path.clone()]
            }
            _ => Vec::new(),
        };
        let path_scoped = !deps.is_empty();
        if running.mutation_epoch != state.mutation_epoch {
            if !path_scoped {
                return;
            }
            let overlapped = state
                .cell_mutated_paths
                .iter()
                .filter(|(epoch, _)| *epoch > running.mutation_epoch)
                .any(|(_, mutated)| deps.iter().any(|d| mutated.contains(d)));
            if overlapped {
                return;
            }
        }
        if state.read_cache.len() < MAX_CELL_READ_CACHE && !state.read_cache.contains_key(key) {
            if let Some(cloned) = value.clone_for_cache() {
                state
                    .read_cache
                    .insert(key.to_owned(), (deps.clone(), cloned));
            }
        }
        if path_scoped
            && !self
                .codemode
                .session_read_cache
                .unwritten_since(running.daemon_epoch.3, &deps)
        {
            return;
        }
        if let Some(cloned) = value.clone_for_cache() {
            let rev = if path_scoped {
                (self.codemode.global_rev, running.daemon_epoch.2)
            } else {
                let daemon_epoch = if matches!(value, Finished::Git { .. }) {
                    running.daemon_epoch.1
                } else {
                    running.daemon_epoch.0
                };
                (self.tools.workspace_revision(), daemon_epoch)
            };
            self.codemode
                .session_read_cache
                .insert(key.to_owned(), rev, path_scoped, deps, cloned);
        }
    }

    fn mcp_response(
        &mut self,
        outcome: McpRequestOutcome<Value>,
        running: &Running,
        cell: &engine::Cell,
        state: &mut CellState,
        canonical_workspace: Option<&Path>,
    ) -> (&'static str, Result<Payload, String>, usize, String) {
        if !running.is_read_only {
            // An MCP call may have mutated external/workspace state while running
            // alongside reads; invalidate any cached reads and advance the epoch.
            state.in_flight_mcp = state.in_flight_mcp.saturating_sub(1);
            state.read_cache.clear();
            self.codemode.session_read_cache.clear();
            self.codemode.global_rev = self.codemode.global_rev.saturating_add(1);
            self.codemode.last_opaque_mutation_at = Some(Instant::now());
            state.mutation_epoch = state.mutation_epoch.saturating_add(1);
            state.global_mutation_epoch = state.global_mutation_epoch.saturating_add(1);
            if let Some(ws) = canonical_workspace {
                self.tools.invalidate_after_opaque_shell(ws);
            }
        }
        self.refresh_mcp_secrets();
        match outcome {
            McpRequestOutcome::Completed(Ok(mut value)) => {
                if !self.sensitive_values.0.is_empty() {
                    redact_value(&mut value, &self.sensitive_values.0);
                }
                let is_error = value.get("isError").and_then(Value::as_bool) == Some(true);
                match json_serialized_len_bounded(&value, MAX_JSON_BYTES) {
                    None => {
                        let msg = "MCP call completed, but its result exceeds the 1 MiB bridge limit; do not repeat it blindly".to_owned();
                        let preview = prefix(&msg, MAX_STEP_OUTPUT_BYTES).to_owned();
                        ("completed", Err(msg), MAX_JSON_BYTES + 1, preview)
                    }
                    Some(bytes) => {
                        let preview = if bytes <= MAX_STEP_OUTPUT_BYTES {
                            value.to_string()
                        } else {
                            format!("<{bytes} bytes JSON>")
                        };
                        let status = if is_error { "failed" } else { "completed" };
                        if !is_error {
                            record_applied_effect(state, running);
                        }
                        (
                            status,
                            Ok(Payload::McpValue(Arc::new(value))),
                            bytes,
                            preview,
                        )
                    }
                }
            }
            McpRequestOutcome::Completed(Err(error)) => {
                let msg = error.to_string();
                let preview = prefix(&msg, MAX_STEP_OUTPUT_BYTES).to_owned();
                ("failed", Err(msg), 0, preview)
            }
            McpRequestOutcome::InterruptedBeforeSend {
                interruption,
                cleanup,
            } => {
                let msg = format!("MCP call not sent: {interruption:?}; cleanup: {cleanup:?}");
                let preview = prefix(&msg, MAX_STEP_OUTPUT_BYTES).to_owned();
                ("not_sent", Err(msg), 0, preview)
            }
            McpRequestOutcome::OutcomeUncertain {
                interruption,
                cleanup,
            } => {
                let error = format!(
                    "MCP outcome uncertain: {interruption:?}; cleanup: {cleanup:?}; do not replay"
                );
                state.uncertain.push(error.clone());
                cell.cancellation.cancel();
                let preview = prefix(&error, MAX_STEP_OUTPUT_BYTES).to_owned();
                ("uncertain", Err(error), 0, preview)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn glob_response(
        &mut self,
        scope: &CellScope<'_>,
        running: &Running,
        state: &mut CellState,
        fingerprint: &str,
        result: Result<Arc<crate::workspace_files::GlobListing>, String>,
        governor: &mut CausalGovernor,
        seq: &mut u64,
    ) -> Result<(&'static str, Result<Payload, String>, usize, String), ProviderError> {
        let (status, response, output_bytes, step_preview, tool_result) = match result {
            Ok(listing) => {
                if !running.from_cache {
                    let cached = Finished::Glob {
                        fingerprint: fingerprint.to_owned(),
                        result: Ok(Arc::clone(&listing)),
                    };
                    self.cache_read_result(state, running, fingerprint, &cached);
                }
                if self.sensitive_values.0.is_empty() {
                    let output_bytes: usize =
                        listing.files.iter().map(|f| f.len() + 3).sum::<usize>() + 48;
                    if output_bytes <= MAX_JSON_BYTES {
                        let preview =
                            format!("<{} files, ~{} bytes>", listing.files.len(), output_bytes);
                        let mut parts: Vec<&[u8]> = Vec::with_capacity(listing.files.len() + 2);
                        parts.push(b"slim-glob-evidence-v1");
                        for f in &listing.files {
                            parts.push(f.as_bytes());
                        }
                        let gov_evidence = format!(
                            "files={} truncated={} hash={}",
                            listing.files.len(),
                            listing.truncated,
                            crate::tools::hash_fields(&parts)
                        );
                        (
                            "completed",
                            Ok(Payload::Glob(listing)),
                            output_bytes,
                            preview,
                            ToolResult::ok("glob", gov_evidence),
                        )
                    } else {
                        let msg = "slim.glob output exceeds the 1 MiB bridge limit; narrow the pattern or path".to_owned();
                        let preview = prefix(&msg, MAX_STEP_OUTPUT_BYTES).to_owned();
                        (
                            "failed",
                            Err(msg.clone()),
                            msg.len(),
                            preview,
                            ToolResult::fail("glob", msg),
                        )
                    }
                } else {
                    let mut value = json!({
                        "files": listing.files,
                        "truncated": listing.truncated,
                        "timed_out": listing.timed_out,
                    });
                    redact_value(&mut value, &self.sensitive_values.0);
                    if let Some(output_bytes) = json_serialized_len_bounded(&value, MAX_JSON_BYTES)
                    {
                        let preview = if output_bytes <= MAX_STEP_OUTPUT_BYTES {
                            value.to_string()
                        } else {
                            format!(
                                "<{} files, {} bytes JSON>",
                                listing.files.len(),
                                output_bytes
                            )
                        };
                        let gov_evidence = if output_bytes <= MAX_STEP_OUTPUT_BYTES {
                            preview.clone()
                        } else {
                            let mut parts: Vec<&[u8]> = Vec::with_capacity(listing.files.len() + 2);
                            parts.push(b"slim-glob-evidence-v1");
                            for f in &listing.files {
                                parts.push(f.as_bytes());
                            }
                            format!(
                                "files={} truncated={} hash={}",
                                listing.files.len(),
                                listing.truncated,
                                crate::tools::hash_fields(&parts)
                            )
                        };
                        let tool_result = ToolResult::ok("glob", gov_evidence);
                        (
                            "completed",
                            Ok(Payload::JsonValue(Arc::new(value))),
                            output_bytes,
                            preview,
                            tool_result,
                        )
                    } else {
                        let msg = "slim.glob output exceeds the 1 MiB bridge limit; narrow the pattern or path".to_owned();
                        let preview = prefix(&msg, MAX_STEP_OUTPUT_BYTES).to_owned();
                        (
                            "failed",
                            Err(msg.clone()),
                            msg.len(),
                            preview,
                            ToolResult::fail("glob", msg),
                        )
                    }
                }
            }
            Err(error) => {
                let error = self.redact_sensitive(&error);
                let output_bytes = error.len();
                let preview = prefix(&error, MAX_STEP_OUTPUT_BYTES).to_owned();
                let tool_result = ToolResult::fail("glob", error.clone());
                ("failed", Err(error), output_bytes, preview, tool_result)
            }
        };
        if let Some(log) = self.codemode.speculative_governor_log.as_mut() {
            log.push(super::SpeculativeGovernorEvent::Glob {
                step_id: running.id.clone(),
                fingerprint: fingerprint.to_owned(),
                result: Box::new(tool_result.clone()),
            });
        }
        let observations = governor.observe_codemode_glob(
            scope.parent.batch_id,
            &running.id,
            fingerprint,
            &tool_result,
        );
        self.emit_governor_observations(observations, seq)?;
        Ok((status, response, output_bytes, step_preview))
    }

    fn git_response(
        &mut self,
        running: &Running,
        state: &mut CellState,
        fingerprint: &str,
        result: Result<Arc<engine::GitPayload>, String>,
    ) -> (&'static str, Result<Payload, String>, usize, String) {
        match result {
            Ok(payload) => {
                if !running.from_cache {
                    let cached = Finished::Git {
                        fingerprint: fingerprint.to_owned(),
                        result: Ok(Arc::clone(&payload)),
                    };
                    self.cache_read_result(state, running, fingerprint, &cached);
                }
                let payload = if self.sensitive_values.0.is_empty() {
                    payload
                } else {
                    let mut redacted = (*payload).clone();
                    match &mut redacted {
                        engine::GitPayload::Status {
                            branch, entries, ..
                        } => {
                            *branch = self.redact_sensitive(branch);
                            for e in entries {
                                e.status = self.redact_sensitive(&e.status);
                                e.path = self.redact_sensitive(&e.path);
                            }
                        }
                        engine::GitPayload::Diff { diff, .. } => {
                            *diff = self.redact_sensitive(diff);
                        }
                        engine::GitPayload::Log { commits } => {
                            for c in commits {
                                c.hash = self.redact_sensitive(&c.hash);
                                c.short_hash = self.redact_sensitive(&c.short_hash);
                                c.author = self.redact_sensitive(&c.author);
                                c.date = self.redact_sensitive(&c.date);
                                c.subject = self.redact_sensitive(&c.subject);
                            }
                        }
                        engine::GitPayload::Branch { current, branches } => {
                            *current = self.redact_sensitive(current);
                            for b in branches {
                                *b = self.redact_sensitive(b);
                            }
                        }
                        engine::GitPayload::Show { rev, output, .. } => {
                            *rev = self.redact_sensitive(rev);
                            *output = self.redact_sensitive(output);
                        }
                    }
                    Arc::new(redacted)
                };
                let approx_bytes = match payload.as_ref() {
                    engine::GitPayload::Status {
                        branch, entries, ..
                    } => {
                        branch.len()
                            + 48
                            + entries
                                .iter()
                                .map(|e| e.status.len() + e.path.len() + 32)
                                .sum::<usize>()
                    }
                    engine::GitPayload::Diff { diff, .. } => diff.len() + 48,
                    engine::GitPayload::Log { commits } => {
                        24 + commits
                            .iter()
                            .map(|c| {
                                c.hash.len()
                                    + c.short_hash.len()
                                    + c.author.len()
                                    + c.date.len()
                                    + c.subject.len()
                                    + 80
                            })
                            .sum::<usize>()
                    }
                    engine::GitPayload::Branch { current, branches } => {
                        current.len() + 40 + branches.iter().map(|b| b.len() + 4).sum::<usize>()
                    }
                    engine::GitPayload::Show { rev, output, .. } => rev.len() + output.len() + 48,
                };
                if approx_bytes <= MAX_JSON_BYTES {
                    let preview = format!("<git ~{approx_bytes} bytes>");
                    (
                        "completed",
                        Ok(Payload::Git(payload)),
                        approx_bytes,
                        preview,
                    )
                } else {
                    let msg =
                        "slim.git output exceeds the 1 MiB bridge limit; narrow the path or limit"
                            .to_owned();
                    let preview = prefix(&msg, MAX_STEP_OUTPUT_BYTES).to_owned();
                    ("failed", Err(msg.clone()), msg.len(), preview)
                }
            }
            Err(error) => {
                let error = self.redact_sensitive(&error);
                let output_bytes = error.len();
                let preview = prefix(&error, MAX_STEP_OUTPUT_BYTES).to_owned();
                ("failed", Err(error), output_bytes, preview)
            }
        }
    }

    fn graph_response(
        &mut self,
        running: &Running,
        state: &mut CellState,
        fingerprint: &str,
        result: Result<Arc<engine::GraphPayload>, String>,
        cacheable: bool,
    ) -> (&'static str, Result<Payload, String>, usize, String) {
        match result {
            Ok(payload) => {
                if !running.from_cache && cacheable {
                    let cached = Finished::Graph {
                        fingerprint: fingerprint.to_owned(),
                        result: Ok(Arc::clone(&payload)),
                        cacheable: true,
                    };
                    self.cache_read_result(state, running, fingerprint, &cached);
                }
                let payload = if self.sensitive_values.0.is_empty() {
                    payload
                } else {
                    let mut redacted = (*payload).clone();
                    let redact_edges =
                        |rt: &Self, edges: &mut [crate::project_index::GraphEdgeHit]| {
                        for e in edges {
                            e.rel_path = rt.redact_sensitive(&e.rel_path);
                            e.symbol = rt.redact_sensitive(&e.symbol);
                            e.kind = rt.redact_sensitive(&e.kind);
                        }
                    };
                    match &mut redacted {
                        engine::GraphPayload::Definitions(edges)
                        | engine::GraphPayload::Callers(edges)
                        | engine::GraphPayload::Callees(edges) => redact_edges(self, edges),
                        engine::GraphPayload::Imports {
                            path,
                            imports,
                            importers,
                        } => {
                            *path = self.redact_sensitive(path);
                            for s in imports {
                                *s = self.redact_sensitive(s);
                            }
                            for s in importers {
                                *s = self.redact_sensitive(s);
                            }
                        }
                        engine::GraphPayload::Tests { path, tests } => {
                            *path = self.redact_sensitive(path);
                            for s in tests {
                                *s = self.redact_sensitive(s);
                            }
                        }
                        engine::GraphPayload::Impact(report) => {
                            report.target = self.redact_sensitive(&report.target);
                            redact_edges(self, &mut report.definitions);
                            redact_edges(self, &mut report.callers);
                            for s in &mut report.importers {
                                *s = self.redact_sensitive(s);
                            }
                            for s in &mut report.tests_covering {
                                *s = self.redact_sensitive(s);
                            }
                        }
                        engine::GraphPayload::Symbols { path, symbols } => {
                            *path = self.redact_sensitive(path);
                            for s in symbols {
                                s.kind = self.redact_sensitive(&s.kind);
                                s.name = self.redact_sensitive(&s.name);
                                s.qualified = self.redact_sensitive(&s.qualified);
                            }
                        }
                    }
                    Arc::new(redacted)
                };
                let edge_bytes = |edges: &[crate::project_index::GraphEdgeHit]| -> usize {
                    edges
                        .iter()
                        .map(|e| e.rel_path.len() + e.symbol.len() + e.kind.len() + 80)
                        .sum()
                };
                let approx_bytes = match payload.as_ref() {
                    engine::GraphPayload::Definitions(e)
                    | engine::GraphPayload::Callers(e)
                    | engine::GraphPayload::Callees(e) => 32 + edge_bytes(e),
                    engine::GraphPayload::Imports {
                        path,
                        imports,
                        importers,
                    } => {
                        path.len()
                            + 48
                            + imports.iter().map(|s| s.len() + 4).sum::<usize>()
                            + importers.iter().map(|s| s.len() + 4).sum::<usize>()
                    }
                    engine::GraphPayload::Tests { path, tests } => {
                        path.len() + 32 + tests.iter().map(|s| s.len() + 4).sum::<usize>()
                    }
                    engine::GraphPayload::Impact(r) => {
                        r.target.len()
                            + 80
                            + edge_bytes(&r.definitions)
                            + edge_bytes(&r.callers)
                            + r.importers.iter().map(|s| s.len() + 4).sum::<usize>()
                            + r.tests_covering.iter().map(|s| s.len() + 4).sum::<usize>()
                    }
                    engine::GraphPayload::Symbols { path, symbols } => {
                        path.len()
                            + 32
                            + symbols
                                .iter()
                                .map(|s| s.kind.len() + s.name.len() + s.qualified.len() + 80)
                                .sum::<usize>()
                    }
                };
                if approx_bytes <= MAX_JSON_BYTES {
                    let preview = format!("<graph ~{approx_bytes} bytes>");
                    (
                        "completed",
                        Ok(Payload::Graph(payload)),
                        approx_bytes,
                        preview,
                    )
                } else {
                    let msg = format!(
                        "{} output exceeds the 1 MiB bridge limit; narrow the request",
                        running.name
                    );
                    let preview = prefix(&msg, MAX_STEP_OUTPUT_BYTES).to_owned();
                    ("failed", Err(msg.clone()), msg.len(), preview)
                }
            }
            Err(error) => {
                let error = self.redact_sensitive(&error);
                let output_bytes = error.len();
                let preview = prefix(&error, MAX_STEP_OUTPUT_BYTES).to_owned();
                ("failed", Err(error), output_bytes, preview)
            }
        }
    }

    fn stat_response(
        &mut self,
        running: &Running,
        state: &mut CellState,
        fingerprint: &str,
        entries: Result<Arc<Vec<(String, crate::project_index::CachedFileStat)>>, String>,
        deps: Vec<PathBuf>,
        cacheable: bool,
    ) -> (&'static str, Result<Payload, String>, usize, String) {
        match entries {
            Ok(entries) => {
                if !running.from_cache && cacheable {
                    let cached = Finished::Stat {
                        fingerprint: fingerprint.to_owned(),
                        entries: Ok(Arc::clone(&entries)),
                        deps,
                        cacheable: true,
                    };
                    self.cache_read_result(state, running, fingerprint, &cached);
                }
                let entries = if self.sensitive_values.0.is_empty() {
                    entries
                } else {
                    Arc::new(
                        entries
                            .iter()
                            .map(|(p, st)| (self.redact_sensitive(p), st.clone()))
                            .collect(),
                    )
                };
                let approx_bytes: usize =
                    entries.iter().map(|(p, _)| p.len() + 96).sum::<usize>() + 16;
                if approx_bytes <= MAX_JSON_BYTES {
                    let preview = format!("<{} stat(s)>", entries.len());
                    (
                        "completed",
                        Ok(Payload::Stat(entries)),
                        approx_bytes,
                        preview,
                    )
                } else {
                    let msg =
                        "slim.stat output exceeds the 1 MiB bridge limit; narrow paths".to_owned();
                    let preview = prefix(&msg, MAX_STEP_OUTPUT_BYTES).to_owned();
                    ("failed", Err(msg.clone()), msg.len(), preview)
                }
            }
            Err(error) => {
                let error = self.redact_sensitive(&error);
                let output_bytes = error.len();
                let preview = prefix(&error, MAX_STEP_OUTPUT_BYTES).to_owned();
                ("failed", Err(error), output_bytes, preview)
            }
        }
    }

    fn artifact_raw_response(
        &self,
        running: &Running,
        raw: Result<String, String>,
    ) -> (&'static str, Result<Payload, String>, usize, String) {
        match raw {
            Ok(text) => {
                let text = if self.sensitive_values.0.is_empty() {
                    text
                } else {
                    self.redact_sensitive(&text)
                };
                let bytes = text.len();
                if bytes > MAX_JSON_BYTES {
                    let msg = format!(
                        "{} output exceeds the 1 MiB bridge limit; lower max_bytes",
                        running.name
                    );
                    let preview = prefix(&msg, MAX_STEP_OUTPUT_BYTES).to_owned();
                    ("failed", Err(msg.clone()), msg.len(), preview)
                } else {
                    let preview = format!("<artifact {bytes} bytes>");
                    ("completed", Ok(Payload::JsonRaw(text)), bytes, preview)
                }
            }
            Err(error) => {
                let error = self.redact_sensitive(&error);
                let bytes = error.len();
                let preview = prefix(&error, MAX_STEP_OUTPUT_BYTES).to_owned();
                ("failed", Err(error), bytes, preview)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn list_inline_response(
        &mut self,
        scope: &CellScope<'_>,
        running: &mut Running,
        state: &mut CellState,
        fingerprint: &str,
        entries: Arc<Vec<String>>,
        total: usize,
        path: PathBuf,
        dep: crate::tools::DependencyObservation,
        output_bytes: usize,
        governor: &mut CausalGovernor,
        seq: &mut u64,
    ) -> Result<(&'static str, Result<Payload, String>, usize, String), ProviderError> {
        self.run_guards.was_held(&running.id);
        if let Some(note) = self.run_guards.settle(&running.id, true, false) {
            state.guard_notes.push(note);
        }
        let display_root = scope.workspace.as_ref().map_or(scope.cwd, PathBuf::as_path);
        self.scratchpad.record_codemode_step(
            "list",
            std::slice::from_ref(&path),
            display_root,
            None,
        );
        if !running.from_cache {
            let cached = Finished::ListInline {
                fingerprint: fingerprint.to_owned(),
                entries: Arc::clone(&entries),
                total,
                path: path.clone(),
                dep: dep.clone(),
                output_bytes,
            };
            self.cache_read_result(state, running, fingerprint, &cached);
        }
        let labels: Vec<String> = if self.sensitive_values.0.is_empty() {
            (*entries).clone()
        } else {
            entries.iter().map(|s| self.redact_sensitive(s)).collect()
        };
        let (payload, reported_bytes, preview) = if running.structured {
            let preview = format!("<{} entries>", labels.len());
            (
                Payload::ListStructured(Arc::new(engine::StructuredListPayload {
                    entries: labels,
                    total,
                    next_cursor: None,
                })),
                output_bytes,
                preview,
            )
        } else {
            let joined = labels.join("\n");
            let bytes = joined.len();
            let preview = prefix(&joined, MAX_STEP_OUTPUT_BYTES).to_owned();
            (Payload::Text(joined), bytes, preview)
        };
        if let Some(pending) = running.governor_pending.take() {
            let ws_rev = self.tools.workspace_revision();
            let result = ToolResult::ok("list", preview.clone());
            let mut receipt = ToolExecutionReceipt::unobserved(ws_rev, ws_rev, 0);
            receipt.dependencies.push(dep);
            if let (Some(log), Some(prepared)) = (
                self.codemode.speculative_governor_log.as_mut(),
                running.prepared.as_ref(),
            ) {
                log.push(super::SpeculativeGovernorEvent::Native {
                    step_id: running.id.clone(),
                    prepared: Arc::clone(prepared),
                    outcome: Arc::new(ToolExecutionOutcome {
                        result: result.clone(),
                        receipt: receipt.clone(),
                    }),
                });
            }
            let observations = governor.observe_after(pending, &result, &receipt);
            self.emit_governor_observations(observations, seq)?;
        }
        Ok(("completed", Ok(payload), reported_bytes, preview))
    }

    #[allow(clippy::too_many_arguments)]
    fn read_structured_response(
        &mut self,
        scope: &CellScope<'_>,
        running: &mut Running,
        state: &mut CellState,
        fingerprint: &str,
        slice: Arc<engine::StructuredReadSlice>,
        path: PathBuf,
        dep: crate::tools::DependencyObservation,
        output_bytes: usize,
        governor: &mut CausalGovernor,
        seq: &mut u64,
    ) -> Result<(&'static str, Result<Payload, String>, usize, String), ProviderError> {
        self.run_guards.was_held(&running.id);
        if let Some(note) = self.run_guards.settle(&running.id, true, false) {
            state.guard_notes.push(note);
        }
        let display_root = scope.workspace.as_ref().map_or(scope.cwd, PathBuf::as_path);
        self.scratchpad.record_codemode_step(
            "read",
            std::slice::from_ref(&path),
            display_root,
            None,
        );
        if !running.from_cache {
            let cached = Finished::ReadStructured {
                fingerprint: fingerprint.to_owned(),
                slice: Arc::clone(&slice),
                path: path.clone(),
                dep: dep.clone(),
                output_bytes,
            };
            self.cache_read_result(state, running, fingerprint, &cached);
        }
        let payload_slice = if self.sensitive_values.0.is_empty() {
            slice
        } else {
            let redacted =
                self.redact_sensitive(slice.text.get(slice.start..slice.end).unwrap_or(""));
            let len = redacted.len();
            Arc::new(engine::StructuredReadSlice {
                path: self.redact_sensitive(&slice.path),
                text: Arc::from(redacted),
                start: 0,
                end: len,
                first_line: slice.first_line,
                total_lines: slice.total_lines,
                next_offset: slice.next_offset,
                complete: slice.complete,
            })
        };
        let preview = format!(
            "<{} lines, {} bytes>",
            payload_slice.total_lines, output_bytes
        );
        if let Some(pending) = running.governor_pending.take() {
            let ws_rev = self.tools.workspace_revision();
            let result = ToolResult::ok("read", preview.clone());
            let mut receipt = ToolExecutionReceipt::unobserved(ws_rev, ws_rev, 0);
            receipt.dependencies.push(dep);
            if let (Some(log), Some(prepared)) = (
                self.codemode.speculative_governor_log.as_mut(),
                running.prepared.as_ref(),
            ) {
                log.push(super::SpeculativeGovernorEvent::Native {
                    step_id: running.id.clone(),
                    prepared: Arc::clone(prepared),
                    outcome: Arc::new(ToolExecutionOutcome {
                        result: result.clone(),
                        receipt: receipt.clone(),
                    }),
                });
            }
            let observations = governor.observe_after(pending, &result, &receipt);
            self.emit_governor_observations(observations, seq)?;
        }
        Ok((
            "completed",
            Ok(Payload::ReadStructured(payload_slice)),
            output_bytes,
            preview,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn read_text_response(
        &mut self,
        scope: &CellScope<'_>,
        running: &mut Running,
        state: &mut CellState,
        fingerprint: &str,
        text: Arc<str>,
        start: usize,
        end: usize,
        suffix: Option<String>,
        path: PathBuf,
        dep: crate::tools::DependencyObservation,
        output_bytes: usize,
        governor: &mut CausalGovernor,
        seq: &mut u64,
    ) -> Result<(&'static str, Result<Payload, String>, usize, String), ProviderError> {
        self.run_guards.was_held(&running.id);
        if let Some(note) = self.run_guards.settle(&running.id, true, false) {
            state.guard_notes.push(note);
        }
        let display_root = scope.workspace.as_ref().map_or(scope.cwd, PathBuf::as_path);
        self.scratchpad.record_codemode_step(
            "read",
            std::slice::from_ref(&path),
            display_root,
            None,
        );
        if !running.from_cache {
            let cached = Finished::ReadText {
                fingerprint: fingerprint.to_owned(),
                text: Arc::clone(&text),
                start,
                end,
                suffix: suffix.clone(),
                path: path.clone(),
                dep: dep.clone(),
                output_bytes,
            };
            self.cache_read_result(state, running, fingerprint, &cached);
        }
        let slice = text.get(start..end).unwrap_or("");
        let (reported, payload) = if self.sensitive_values.0.is_empty() {
            let reported = slice.len() + suffix.as_deref().map_or(0, str::len);
            (
                reported,
                Payload::TextSlice {
                    text,
                    start,
                    end,
                    suffix,
                },
            )
        } else {
            let mut combined = if let Some(suf) = suffix.as_deref() {
                let mut s = String::with_capacity(slice.len() + suf.len());
                s.push_str(slice);
                s.push_str(suf);
                s
            } else {
                slice.to_owned()
            };
            combined = self.redact_sensitive(&combined);
            let reported = combined.len();
            (reported, Payload::Text(combined))
        };
        let preview = format!("<{reported} bytes>");
        if let Some(pending) = running.governor_pending.take() {
            let ws_rev = self.tools.workspace_revision();
            let result = ToolResult::ok("read", preview.clone());
            let mut receipt = ToolExecutionReceipt::unobserved(ws_rev, ws_rev, 0);
            receipt.dependencies.push(dep);
            if let (Some(log), Some(prepared)) = (
                self.codemode.speculative_governor_log.as_mut(),
                running.prepared.as_ref(),
            ) {
                log.push(super::SpeculativeGovernorEvent::Native {
                    step_id: running.id.clone(),
                    prepared: Arc::clone(prepared),
                    outcome: Arc::new(ToolExecutionOutcome {
                        result: result.clone(),
                        receipt: receipt.clone(),
                    }),
                });
            }
            let observations = governor.observe_after(pending, &result, &receipt);
            self.emit_governor_observations(observations, seq)?;
        }
        Ok(("completed", Ok(payload), reported, preview))
    }

    fn subagent_response(
        &mut self,
        running: &Running,
        state: &mut CellState,
        result: Result<String, String>,
    ) -> (&'static str, Result<Payload, String>, usize, String) {
        match result {
            Ok(text) => {
                let text = self.redact_sensitive(&text);
                let bytes = text.len();
                if bytes > MAX_JSON_BYTES {
                    let msg = format!(
                        "{} output exceeds the 1 MiB bridge limit; lower max_result_chars",
                        running.name
                    );
                    let preview = prefix(&msg, MAX_STEP_OUTPUT_BYTES).to_owned();
                    ("failed", Err(msg.clone()), msg.len(), preview)
                } else {
                    record_applied_effect(state, running);
                    let preview = prefix(&text, MAX_STEP_OUTPUT_BYTES).to_owned();
                    ("completed", Ok(Payload::Text(text)), bytes, preview)
                }
            }
            Err(error) => {
                let error = self.redact_sensitive(&error);
                let bytes = error.len();
                let preview = prefix(&error, MAX_STEP_OUTPUT_BYTES).to_owned();
                ("failed", Err(error), bytes, preview)
            }
        }
    }

    /// The program's view of a native outcome, the result whose artifact
    /// the caller records and the redacted edit diff for display.
    async fn native_response(
        &mut self,
        scope: &CellScope<'_>,
        running: &mut Running,
        state: &mut CellState,
        outcome: Arc<ToolExecutionOutcome>,
        governor: &mut CausalGovernor,
        seq: &mut u64,
    ) -> Result<
        (
            &'static str,
            Result<Payload, String>,
            usize,
            String,
            ToolResult,
            Option<crate::ToolEditDiff>,
        ),
        ProviderError,
    > {
        let outcome_arc = if self.sensitive_values.0.is_empty() {
            outcome
        } else {
            let mut owned = Arc::unwrap_or_clone(outcome);
            owned.result.output = self.redact_sensitive(&owned.result.output);
            Arc::new(owned)
        };
        let outcome = outcome_arc.as_ref();
        let allow_non_zero_exit = running.allow_non_zero
            && !outcome.result.success
            && outcome.receipt.process.as_ref().is_some_and(|process| {
                    process.exit_code.is_some() && !process.timed_out && !process.cancelled
                })
            && !outcome.receipt.effects_uncertain;
        let succeeded = outcome.result.success || allow_non_zero_exit;
        // The program, not the model, receives the output: nothing counts
        // as already read, and a hold is not remembered as a provider call.
        // Intentional `allow_non_zero: true` shell exits count as accepted so
        // `RunGuards` does not hold a deliberate follow-up call.
        self.run_guards.was_held(&running.id);
        if let Some(note) = self.run_guards.settle(&running.id, succeeded, false) {
            state.guard_notes.push(note);
        }
        let artifact_ref = Self::artifact_reference(&outcome.result, scope.cwd);
        let display_root = scope.workspace.as_ref().map_or(scope.cwd, PathBuf::as_path);
        if let Some(prepared) = &running.prepared {
            if matches!(prepared.name.as_str(), "write" | "patch")
                && (outcome.result.success
                    || outcome
                        .receipt
                        .mutations
                        .iter()
                        .any(|mutation| mutation.changed()))
            {
                self.codemode.cell_mutated_workspace = true;
                self.codemode.cell_validation_green = false;
            }
            if outcome.result.success {
                let shell_cmd = match &prepared.arguments {
                    PreparedToolArguments::Shell { command, .. } => Some(command.as_str()),
                    _ => None,
                };
                self.scratchpad.record_codemode_step(
                    &prepared.name,
                    &prepared.target_paths,
                    display_root,
                    shell_cmd,
                );
            }
        }
        if let Some(pending) = running.governor_pending.take() {
            if let (Some(log), Some(prepared)) = (
                self.codemode.speculative_governor_log.as_mut(),
                running.prepared.as_ref(),
            ) {
                log.push(super::SpeculativeGovernorEvent::Native {
                    step_id: running.id.clone(),
                    prepared: Arc::clone(prepared),
                    outcome: Arc::clone(&outcome_arc),
                });
            }
            let observations = governor.observe_after(pending, &outcome.result, &outcome.receipt);
            if observations.iter().any(|obs| {
                matches!(
                    obs,
                    GovernorObservation::Progress {
                        kind: crate::CausalProgressKind::ValidationGreen,
                        ..
                    }
                )
            }) {
                self.codemode.cell_validation_green = true;
            }
            self.emit_governor_observations(observations, seq)?;
        }
        if outcome.result.success && !running.from_cache {
            if let Some(cache_key) = running.cache_key.clone() {
                let cached = Finished::Native(Arc::clone(&outcome_arc));
                self.cache_read_result(state, running, &cache_key, &cached);
            }
        }
        let status = if succeeded {
            record_applied_effect(state, running);
            "completed"
        } else {
            "failed"
        };
        let path_hint = running
            .prepared
            .as_ref()
            .and_then(|p| p.target_paths.first());
        let diff = outcome
            .result
            .success
            .then(|| self.redacted_edit_diff(outcome.receipt.edit_diff.as_ref()))
            .flatten();
        let structured_payload = if running.structured && outcome.result.success {
            self.structured_native_payload(&outcome.receipt.presentation, path_hint, display_root)
        } else {
            None
        };
        // Avoid cloning `outcome.result.output` when `outcome_arc` is unshared
        // (e.g. mutations, shell, uncached reads). `record_existing_artifact`
        // only inspects `result.artifact`, not `result.output`.
        let (mut output, result) = match Arc::try_unwrap(outcome_arc) {
            Ok(mut owned) => {
                let moved_output = std::mem::take(&mut owned.result.output);
                (moved_output, owned.result)
            }
            Err(shared) => {
                let cloned_output = shared.result.output.clone();
                let res = ToolResult {
                    name: shared.result.name.clone(),
                    success: shared.result.success,
                    output: String::new(),
                    artifact: shared.result.artifact.clone(),
                    media: Vec::new(),
                };
                (cloned_output, res)
            }
        };
        if let Some(reference) = &artifact_ref {
            output.push('\n');
            output.push_str(reference);
        }
        let output_bytes = output.len();
        let (response, reported_bytes, step_preview) = if let Some((payload, payload_bytes)) =
            structured_payload
        {
                if payload_bytes > MAX_JSON_BYTES {
                    let message = format!(
                        "{} finished ({status}), but its structured output exceeds the 1 MiB bridge limit; narrow the call",
                        running.name
                    );
                    let preview = prefix(&message, MAX_STEP_OUTPUT_BYTES).to_owned();
                    let bytes = message.len();
                    (Err(message), bytes, preview)
                } else {
                    let preview = prefix(&output, MAX_STEP_OUTPUT_BYTES).to_owned();
                    (Ok(payload), output_bytes, preview)
                }
            } else if output_bytes > MAX_JSON_BYTES {
                let mut message = format!(
                    "{} finished ({status}), but its output exceeds the 1 MiB bridge limit; narrow the call",
                    running.name
                );
                if let Some(reference) = artifact_ref {
                    message.push_str(" or inspect via artifact_read:\n");
                    message.push_str(&reference);
                }
                let preview = prefix(&message, MAX_STEP_OUTPUT_BYTES).to_owned();
                let bytes = message.len();
                (Err(message), bytes, preview)
            } else if succeeded {
                let preview = prefix(&output, MAX_STEP_OUTPUT_BYTES).to_owned();
                (Ok(Payload::Text(output)), output_bytes, preview)
            } else {
                let preview = prefix(&output, MAX_STEP_OUTPUT_BYTES).to_owned();
                (Err(output), output_bytes, preview)
            };
        Ok((status, response, reported_bytes, step_preview, result, diff))
    }

    fn structured_native_payload(
        &self,
        presentation: &Option<crate::tools::ToolPresentationSource>,
        path_hint: Option<&PathBuf>,
        cwd: &Path,
    ) -> Option<(Payload, usize)> {
        let has_sensitive = !self.sensitive_values.0.is_empty();
        match presentation.as_ref()? {
            crate::tools::ToolPresentationSource::Read {
                full,
                first,
                records,
                next_offset,
                ..
            } => {
                let raw_path = path_hint
                    .map(|p| {
                        crate::tools::display_path(cwd, p)
                            .to_string_lossy()
                            .replace('\\', "/")
                    })
                    .unwrap_or_default();
                let (path, content) = if has_sensitive {
                    (
                        self.redact_sensitive(&raw_path),
                        Arc::<str>::from(self.redact_sensitive(full)),
                    )
                } else {
                    (raw_path, Arc::<str>::from(full.as_str()))
                };
                let len = content.len();
                let est = len + path.len() + 128;
                Some((
                    Payload::ReadStructured(Arc::new(engine::StructuredReadSlice {
                        path,
                        text: content,
                        start: 0,
                        end: len,
                        first_line: *first,
                        total_lines: records.len(),
                        next_offset: *next_offset,
                        complete: next_offset.is_none(),
                    })),
                    est,
                ))
            }
            crate::tools::ToolPresentationSource::Search {
                page, display_root, ..
            } => {
                let mut est = 64usize;
                let hits: Vec<engine::StructuredSearchHit> = page
                    .hits
                    .iter()
                    .map(|matched| {
                        let raw_path = crate::tools::display_path(display_root, &matched.hit.path)
                            .to_string_lossy()
                            .replace('\\', "/");
                        let path = if has_sensitive {
                            self.redact_sensitive(&raw_path)
                        } else {
                            raw_path
                        };
                        let text = if has_sensitive {
                            self.redact_sensitive(&matched.hit.text)
                        } else {
                            matched.hit.text.clone()
                        };
                        let context: Vec<(usize, String)> = matched
                            .context
                            .iter()
                            .map(|arc| {
                                let t = if has_sensitive {
                                    self.redact_sensitive(&arc.1)
                                } else {
                                    arc.1.clone()
                                };
                                est = est.saturating_add(t.len() + 24);
                                (arc.0, t)
                            })
                            .collect();
                        est = est.saturating_add(path.len() + text.len() + 48);
                        engine::StructuredSearchHit {
                            path,
                            line: matched.hit.line,
                            text,
                            context,
                        }
                    })
                    .collect();
                let next_cursor = page.next_cursor.as_ref().map(|c| {
                    if has_sensitive {
                        self.redact_sensitive(c)
                    } else {
                        c.clone()
                    }
                });
                Some((
                    Payload::SearchStructured(Arc::new(engine::StructuredSearchPayload {
                        hits,
                        total: page.total,
                        next_cursor,
                        capped: page.capped,
                    })),
                    est,
                ))
            }
            crate::tools::ToolPresentationSource::List {
                page, display_root, ..
            } => {
                let mut est = 48usize;
                let entries: Vec<String> = (0..page.entries.len())
                    .map(|index| {
                        let label = page.label(index, display_root);
                        let label = if has_sensitive {
                            self.redact_sensitive(&label)
                        } else {
                            label
                        };
                        est = est.saturating_add(label.len() + 4);
                        label
                    })
                    .collect();
                let next_cursor = page.next_cursor.as_ref().map(|c| {
                    if has_sensitive {
                        self.redact_sensitive(c)
                    } else {
                        c.clone()
                    }
                });
                Some((
                    Payload::ListStructured(Arc::new(engine::StructuredListPayload {
                        entries,
                        total: page.total,
                        next_cursor,
                    })),
                    est,
                ))
            }
        }
    }
}

fn record_applied_effect(state: &mut CellState, running: &Running) {
    if !running.is_read_only {
        state.applied_effects.push(json!({
            "call": running.name,
            "target": running.effect_target,
            "status": "completed",
        }));
    }
}

fn job_effect_target(target: &Target, cwd: &Path) -> Option<String> {
    match target {
        Target::Native { prepared, .. } => prepared
            .target_paths
            .first()
            .map(|p| {
                crate::tools::display_path(cwd, p)
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .or_else(|| {
                if prepared.name == "shell" {
                    if let PreparedToolArguments::Shell { command, .. } = &prepared.arguments {
                        return Some(prefix(command.trim(), 120).to_owned());
                    }
                }
                None
            }),
        Target::Mcp { server, tool, .. } => Some(format!("mcp.{server}.{tool}")),
        Target::Subagent { req, .. } => Some(req.role.clone()),
        Target::SubagentControl { input, .. } => {
            input.id.clone().or_else(|| Some(input.action.clone()))
        }
        Target::Glob { path, .. } | Target::Git { path, .. } => path.clone(),
        Target::ReadMany { specs, .. } => Some(format!("{} file(s)", specs.len())),
        Target::OutlineMany { input, .. } => match input {
            dispatch::OutlineManyInput::Paths(paths) => Some(format!("{} file(s)", paths.len())),
            dispatch::OutlineManyInput::Glob { pattern, .. } => Some(pattern.clone()),
        },
        Target::GrepIndex { queries, .. } => Some(format!("{} query(ies)", queries.len())),
        Target::Graph { op, .. } => Some(op.clone()),
        Target::Stat { paths, .. } => Some(format!("{} path(s)", paths.len())),
        Target::ReadArtifact { .. } => Some("artifact".into()),
    }
}

fn value_contains_sensitive(value: &Value, sensitive: &[String]) -> bool {
    match value {
        Value::String(s) => super::stream_normalizer::sensitive_tool_arguments(s, sensitive),
        Value::Array(items) => items.iter().any(|v| value_contains_sensitive(v, sensitive)),
        Value::Object(map) => map.iter().any(|(k, v)| {
                super::stream_normalizer::sensitive_tool_arguments(k, sensitive)
                    || value_contains_sensitive(v, sensitive)
            }),
        _ => false,
    }
}

fn take_optional_bool(arguments: &mut Value, key: &str) -> Result<bool, String> {
    Ok(take_optional_bool_opt(arguments, key)?.unwrap_or(false))
}

fn take_optional_bool_opt(arguments: &mut Value, key: &str) -> Result<Option<bool>, String> {
    let Some(object) = arguments.as_object_mut() else {
        return Ok(None);
    };
    match object.remove(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(flag)) => Ok(Some(flag)),
        Some(_) => Err(format!("`{key}` must be a boolean")),
    }
}

fn prepare_git_target(scope: &CellScope<'_>, arguments: Value) -> Result<Target, String> {
    let Some(object) = arguments.as_object() else {
        return Err("tool arguments must be an object".into());
    };
    for key in object.keys() {
        if !matches!(key.as_str(), "op" | "path" | "staged" | "limit" | "rev") {
            return Err(format!(
                "git has unknown argument `{key}`; valid fields: op, path, staged, limit, rev"
            ));
        }
    }
    let Some(op) = object.get("op").and_then(Value::as_str) else {
        return Err("git `op` must be one of status, diff, log, branch, show".into());
    };
    if !matches!(op, "status" | "diff" | "log" | "branch" | "show") {
        return Err(format!(
            "unsupported git op `{op}`; expected one of status, diff, log, branch, show"
        ));
    }
    let path = match object.get("path") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => {
            if text.trim().is_empty()
                || text.starts_with('-')
                || text.starts_with('/')
                || text.split(['/', '\\']).any(|seg| seg == "..")
            {
                return Err("git `path` must be a non-empty relative path inside workspace".into());
            }
            Some(text.clone())
        }
        Some(_) => return Err("git `path` must be a string".into()),
    };
    let staged = match object.get("staged") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err("git `staged` must be a boolean".into()),
    };
    let limit = match object.get("limit") {
        None | Some(Value::Null) => 20usize,
        Some(value) => {
            let Some(n) = value.as_u64().and_then(|v| usize::try_from(v).ok()) else {
                return Err("git `limit` must be an integer between 1 and 50".into());
            };
            if !(1..=50).contains(&n) {
                return Err("git `limit` must be an integer between 1 and 50".into());
            }
            n
        }
    };
    let rev = match object.get("rev") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => {
            if text.trim().is_empty()
                || text.len() > 256
                || text.starts_with('-')
                || text.chars().any(char::is_whitespace)
            {
                return Err("git `rev` must be a valid revision identifier".into());
            }
            Some(text.clone())
        }
        Some(_) => return Err("git `rev` must be a string".into()),
    };
    let workspace = scope.workspace.clone()?;
    let fingerprint = crate::tools::hash_fields(&[
        b"slim-git-v1",
        op.as_bytes(),
        path.as_deref().unwrap_or("").as_bytes(),
        &[u8::from(staged)],
        &limit.to_le_bytes(),
        rev.as_deref().unwrap_or("").as_bytes(),
    ]);
    Ok(Target::Git {
        op: op.to_owned(),
        path,
        staged,
        limit,
        rev,
        workspace,
        fingerprint,
        arguments,
    })
}

fn prepare_glob_target(scope: &CellScope<'_>, arguments: Value) -> Result<Target, String> {
    let Some(object) = arguments.as_object() else {
        return Err("tool arguments must be an object".into());
    };
    for key in object.keys() {
        if !matches!(key.as_str(), "pattern" | "path" | "max_entries") {
            return Err(format!(
                "glob has unknown argument `{key}`; valid fields: pattern, path, max_entries"
            ));
        }
    }
    let pattern = match object.get("pattern") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => return Err("glob `pattern` must be a string".into()),
    };
    let path = match object.get("path") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => return Err("glob `path` must be a string".into()),
    };
    let max_entries = match object.get("max_entries") {
        None | Some(Value::Null) => crate::tools::DEFAULT_MAX_ENTRIES,
        Some(value) => {
            let Some(n) = value.as_u64() else {
                return Err("glob `max_entries` must be an integer between 1 and 1000".into());
            };
            let Ok(n) = usize::try_from(n) else {
                return Err("glob `max_entries` must be an integer between 1 and 1000".into());
            };
            if !(1..=1000).contains(&n) {
                return Err("glob `max_entries` must be an integer between 1 and 1000".into());
            }
            n
        }
    };
    let workspace = scope.workspace.clone()?;
    if matches!(path.as_deref(), Some("")) {
        return Err("path must not be empty".into());
    }
    if let Some(pat) = &pattern {
        if pat.trim().is_empty() || pat.len() > 512 {
            return Err("glob pattern must contain 1-512 bytes".into());
        }
        if pat.starts_with('!') {
            return Err("glob pattern must be an include pattern, not negated with `!`".into());
        }
        if pat.starts_with('/') || pat.split(['/', '\\']).any(|segment| segment == "..") {
            return Err("glob pattern must stay relative inside the workspace".into());
        }
    }
    let normalized_path = path
        .as_deref()
        .map(|p| p.trim_start_matches("./").trim_end_matches('/'))
        .filter(|p| !p.is_empty())
        .unwrap_or(".");
    let fingerprint = crate::tools::hash_fields(&[
        b"slim-glob-v1",
        normalized_path.as_bytes(),
        pattern.as_deref().unwrap_or("*").as_bytes(),
        &max_entries.to_le_bytes(),
    ]);
    Ok(Target::Glob {
        path,
        pattern,
        max_entries,
        workspace,
        fingerprint,
        arguments,
    })
}

/// Checks `json_serialized_len_bounded` BEFORE calling `arguments.to_string()`
/// so large `write`/`patch` arguments never allocate a throwaway full JSON string
/// only to discard it during compaction.
fn prepare_step_and_journal_args(
    has_journal: bool,
    name: &str,
    arguments: &Value,
    raw_args_opt: Option<String>,
) -> (Option<Value>, String) {
    if let Some(raw) = raw_args_opt {
        if raw.len() <= MAX_JOURNALED_ARGUMENT_BYTES {
            let compact = has_journal.then(|| arguments.clone());
            return (compact, raw);
        }
        let compact = compact_journal_arguments(name, arguments, Some(&raw));
        let step_str = compact.to_string();
        return (Some(compact), step_str);
    }
    if json_serialized_len_bounded(arguments, MAX_JOURNALED_ARGUMENT_BYTES).is_some() {
        let raw = arguments.to_string();
        let compact = has_journal.then(|| arguments.clone());
        return (compact, raw);
    }
    let compact = compact_journal_arguments(name, arguments, None);
    let step_str = compact.to_string();
    (Some(compact), step_str)
}

fn compact_journal_arguments(name: &str, arguments: &Value, serialized: Option<&str>) -> Value {
    if let Some(s) = serialized {
        if s.len() <= MAX_JOURNALED_ARGUMENT_BYTES {
            return arguments.clone();
        }
    }
    let Some(map) = arguments.as_object() else {
        let len = serialized
            .map(str::len)
            .unwrap_or_else(|| arguments.to_string().len());
        return json!({ "bytes": len });
    };
    let mut compact = serde_json::Map::new();
    for key in ["path", "command", "query", "pattern", "glob", "action"] {
        if let Some(val) = map.get(key) {
            if let Some(text) = val.as_str() {
                compact.insert(key.to_owned(), Value::String(prefix(text, 256).to_owned()));
            } else {
                compact.insert(key.to_owned(), val.clone());
            }
        }
    }
    if name == "slim.patch" {
        let owned;
        let s = match serialized {
            Some(s) => s,
            None => {
                owned = arguments.to_string();
                owned.as_str()
            }
        };
        if let Some((added, removed)) = crate::tools::edit_line_stats("patch", s) {
            compact.insert("added_lines".into(), json!(added));
            compact.insert("removed_lines".into(), json!(removed));
        }
    }
    for key in ["content", "expected", "replacement", "edits"] {
        if let Some(val) = map.get(key) {
            let bytes = val.as_str().map_or_else(|| val.to_string().len(), str::len);
            compact.insert(key.to_owned(), json!(format!("<{bytes} bytes>")));
        }
    }
    compact.insert("elided".into(), Value::Bool(true));
    Value::Object(compact)
}

/// Refuses the arguments a program cannot use (see `build_native_definitions`).
fn refuse_unsupported(name: &str, arguments: &Value) -> Result<(), String> {
    let (scope, unsupported): (&Value, &[&str]) = match name {
        "shell" => (arguments, &UNSUPPORTED_SHELL_ARGUMENTS),
        "write" | "patch" => (&arguments["then_run"], &UNSUPPORTED_THEN_RUN_ARGUMENTS),
        _ => return Ok(()),
    };
    match unsupported.iter().find(|argument| scope.get(**argument).is_some()) {
        Some(argument) if name == "shell" => Err(format!(
            "shell `{argument}` is not available in codemode: the command runs in the foreground until it exits or times out"
        )),
        Some(argument) => Err(format!(
            "{name} `then_run.{argument}` is not available in codemode: return the answer from the program"
        )),
        None => Ok(()),
    }
}

/// Caps a shell call's `timeout_ms` to the time the cell has left. A
/// malformed value is left for the tool's own validation.
pub(super) fn cap_shell_timeout(arguments: &mut Value, deadline: Instant) -> Result<(), String> {
    let left = u64::try_from(
        deadline
            .saturating_duration_since(Instant::now())
            .as_millis(),
    )
    .unwrap_or(u64::MAX);
    if left == 0 {
        return Err("cell deadline exceeded; shell not started".into());
    }
    let requested = match arguments.get("timeout_ms") {
        None => crate::tools::DEFAULT_SHELL_TIMEOUT_MS,
        Some(value) => match value.as_u64() {
            Some(requested) => requested,
            None => return Ok(()),
        },
    };
    if requested > left {
        arguments["timeout_ms"] = json!(left);
    }
    Ok(())
}

/// At most `limit` bytes of `text`, on a character boundary.
pub(super) fn prefix(text: &str, limit: usize) -> &str {
    let mut end = limit.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Exact zero-allocation serialized JSON byte length, short-circuiting above `limit`.
pub(super) fn json_serialized_len_bounded(value: &Value, limit: usize) -> Option<usize> {
    fn str_len(s: &str, rem: usize) -> Option<usize> {
        let mut n = 2usize; // surrounding quotes
        for b in s.bytes() {
            n += match b {
                b'"' | b'\\' | b'\x08' | b'\x0c' | b'\n' | b'\r' | b'\t' => 2,
                0x00..=0x1f => 6,
                _ => 1,
            };
            if n > rem {
                return None;
            }
        }
        Some(n)
    }
    fn walk(value: &Value, rem: usize) -> Option<usize> {
        let n = match value {
            Value::Null => 4,
            Value::Bool(true) => 4,
            Value::Bool(false) => 5,
            Value::Number(num) => num.to_string().len(),
            Value::String(s) => return str_len(s, rem),
            Value::Array(items) => {
                let mut total = 2usize;
                if total > rem {
                    return None;
                }
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        total += 1;
                        if total > rem {
                            return None;
                        }
                    }
                    total += walk(item, rem - total)?;
                }
                return Some(total);
            }
            Value::Object(map) => {
                let mut total = 2usize;
                if total > rem {
                    return None;
                }
                for (i, (k, v)) in map.iter().enumerate() {
                    if i > 0 {
                        total += 1;
                        if total > rem {
                            return None;
                        }
                    }
                    total += str_len(k, rem - total)?;
                    total += 1; // ':'
                    if total > rem {
                        return None;
                    }
                    total += walk(v, rem - total)?;
                }
                return Some(total);
            }
        };
        (n <= rem).then_some(n)
    }
    walk(value, limit)
}

fn canonical_json_hash(tag: &[u8], extra: &[u8], value: &Value) -> String {
    let encoded = serde_json::to_vec(value).unwrap_or_default();
    crate::tools::hash_fields(&[tag, extra, &encoded])
}

fn prepare_read_many_target(
    scope: &CellScope<'_>,
    arguments: Value,
    top_structured: bool,
) -> Result<Target, String> {
    let workspace = scope.workspace.clone()?;
    let Some(obj) = arguments.as_object() else {
        return Err("readMany arguments must be an object".into());
    };
    let Some(paths_arr) = obj.get("paths").and_then(Value::as_array) else {
        return Err("readMany requires a `paths` array".into());
    };
    if paths_arr.len() > 64 {
        return Err("readMany accepts at most 64 files per call".into());
    }
    let opts = obj.get("opts").and_then(Value::as_object);
    let default_offset = opts
        .and_then(|o| o.get("offset"))
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(1);
    let default_max_lines = opts
        .and_then(|o| o.get("max_lines"))
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok());
    let default_outline = opts
        .and_then(|o| o.get("outline"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let default_raw = opts
        .and_then(|o| o.get("raw"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let structured = top_structured
        || opts
            .and_then(|o| o.get("structured"))
            .and_then(Value::as_bool)
            .unwrap_or(false);

    let mut specs: Vec<dispatch::ReadManySpec> = Vec::with_capacity(paths_arr.len());
    for entry in paths_arr {
        let next_spec = if let Some(p) = entry.as_str() {
            dispatch::ReadManySpec {
                raw_path: p.to_owned(),
                resolved_path: None,
                offset: default_offset,
                max_lines: default_max_lines,
                outline: default_outline,
                symbols: Vec::new(),
                ranges: Vec::new(),
                raw: default_raw,
            }
        } else if let Some(item) = entry.as_object() {
            let Some(raw_path) = item.get("path").and_then(Value::as_str) else {
                return Err("each readMany object item requires `path`".into());
            };
            let offset = item
                .get("offset")
                .and_then(Value::as_u64)
                .and_then(|v| usize::try_from(v).ok())
                .unwrap_or(default_offset);
            let max_lines = item
                .get("max_lines")
                .and_then(Value::as_u64)
                .and_then(|v| usize::try_from(v).ok())
                .or(default_max_lines);
            let outline = item
                .get("outline")
                .and_then(Value::as_bool)
                .unwrap_or(default_outline);
            let raw = item
                .get("raw")
                .and_then(Value::as_bool)
                .unwrap_or(default_raw);
            let symbols = item
                .get("symbols")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let ranges = item
                .get("ranges")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|pair| {
                            let a = pair.as_array()?;
                            let s = usize::try_from(a.first()?.as_u64()?).ok()?;
                            let e = usize::try_from(a.get(1)?.as_u64()?).ok()?;
                            Some((s, e))
                        })
                        .collect()
                })
                .unwrap_or_default();
            dispatch::ReadManySpec {
                raw_path: raw_path.to_owned(),
                resolved_path: None,
                offset,
                max_lines,
                outline,
                symbols,
                ranges,
                raw,
            }
        } else {
            return Err("readMany `paths` entries must be strings or objects".into());
        };
        // Merge duplicate-path specs (especially `ranges` / `symbols` / offset
        // windows) so `slim.readMany` never overwrites earlier slices of the
        // same file when building the returned JS object map.
        if let Some(existing) = specs.iter_mut().find(|s| s.raw_path == next_spec.raw_path) {
            let mut merged_ranges = false;
            if !existing.ranges.is_empty() || !next_spec.ranges.is_empty() {
                if existing.ranges.is_empty() && existing.max_lines.is_some() {
                    let start = existing.offset.max(1);
                    let end = start
                        .saturating_add(existing.max_lines.unwrap())
                        .saturating_sub(1);
                    existing.ranges.push((start, end));
                    existing.offset = 1;
                    existing.max_lines = None;
                }
                if !next_spec.ranges.is_empty() {
                    for r in next_spec.ranges {
                        if !existing.ranges.contains(&r) {
                            existing.ranges.push(r);
                        }
                    }
                } else if let Some(ml) = next_spec.max_lines {
                    let start = next_spec.offset.max(1);
                    let end = start.saturating_add(ml).saturating_sub(1);
                    if !existing.ranges.contains(&(start, end)) {
                        existing.ranges.push((start, end));
                    }
                }
                merged_ranges = true;
            } else if !existing.outline
                && !next_spec.outline
                && existing.symbols.is_empty()
                && next_spec.symbols.is_empty()
                && (existing.offset != next_spec.offset
                    || existing.max_lines != next_spec.max_lines)
            {
                if let (Some(ml1), Some(ml2)) = (existing.max_lines, next_spec.max_lines) {
                    let s1 = existing.offset.max(1);
                    let e1 = s1.saturating_add(ml1).saturating_sub(1);
                    let s2 = next_spec.offset.max(1);
                    let e2 = s2.saturating_add(ml2).saturating_sub(1);
                    existing.ranges.push((s1, e1));
                    if (s2, e2) != (s1, e1) {
                        existing.ranges.push((s2, e2));
                    }
                    existing.offset = 1;
                    existing.max_lines = None;
                    merged_ranges = true;
                }
            }
            if !next_spec.symbols.is_empty() {
                for sym in next_spec.symbols {
                    if !existing.symbols.contains(&sym) {
                        existing.symbols.push(sym);
                    }
                }
            } else if !merged_ranges {
                // Full-file entry subsumes narrower slice; keep existing if already full.
                if existing.max_lines.is_some()
                    && next_spec.max_lines.is_none()
                    && next_spec.offset <= 1
                {
                    existing.offset = 1;
                    existing.max_lines = None;
                }
            }
            existing.raw = existing.raw || next_spec.raw;
            existing.outline = existing.outline && next_spec.outline;
        } else {
            specs.push(next_spec);
        }
    }

    let mut read_paths = Vec::with_capacity(specs.len());
    let mut all_resolved = !specs.is_empty();
    let daemon_ref = scope.daemon.as_deref();
    for spec in &mut specs {
        if let Ok(resolved) = crate::tools::resolve_workspace_path_from_root_with_daemon(
            &workspace,
            &spec.raw_path,
            daemon_ref,
        ) {
            read_paths.push(super::tool_schedule::schedule_key_for_path(&resolved));
            spec.resolved_path = Some(resolved);
        } else {
            all_resolved = false;
        }
    }
    if !all_resolved {
        read_paths.clear();
    }
    let fingerprint =
        canonical_json_hash(b"slim-read-many-v1", &[u8::from(structured)], &arguments);

    Ok(Target::ReadMany {
        specs,
        structured,
        workspace,
        read_paths,
        fingerprint,
        arguments,
    })
}

fn prepare_outline_many_target(scope: &CellScope<'_>, arguments: Value) -> Result<Target, String> {
    let workspace = scope.workspace.clone()?;
    let Some(obj) = arguments.as_object() else {
        return Err("outlineMany arguments must be an object".into());
    };
    let max_files = obj
        .get("limit")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(40)
        .clamp(1, 64);
    let max_symbols = obj
        .get("max_symbols")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(64)
        .clamp(1, 200);

    let input = if let Some(arr) = obj.get("paths").and_then(Value::as_array) {
        let mut raw_paths = Vec::with_capacity(arr.len().min(max_files));
        for raw in arr.iter().take(max_files) {
            let Some(p) = raw.as_str() else {
                return Err("outlineMany `paths` entries must be strings".into());
            };
            raw_paths.push(p.to_owned());
        }
        dispatch::OutlineManyInput::Paths(raw_paths)
    } else if let Some(glob_pat) = obj.get("glob").and_then(Value::as_str) {
        dispatch::OutlineManyInput::Glob {
            subpath: obj.get("path").and_then(Value::as_str).map(str::to_owned),
            pattern: glob_pat.to_owned(),
            max_files,
        }
    } else {
        return Err("outlineMany requires `paths` or `glob`".into());
    };
    let fingerprint = canonical_json_hash(b"slim-outline-many-v1", &[], &arguments);

    Ok(Target::OutlineMany {
        input,
        max_symbols,
        workspace,
        fingerprint,
        arguments,
    })
}

fn prepare_grep_index_target(scope: &CellScope<'_>, arguments: Value) -> Result<Target, String> {
    let workspace = scope.workspace.clone()?;
    let Some(obj) = arguments.as_object() else {
        return Err("grepIndex arguments must be an object".into());
    };
    let mut queries = Vec::new();
    if let Some(arr) = obj.get("queries").and_then(Value::as_array) {
        for item in arr.iter().take(16) {
            if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                queries.push(s.to_owned());
            }
        }
    } else if let Some(q) = obj.get("query").and_then(Value::as_str) {
        let trimmed = q.trim();
        if !trimmed.is_empty() {
            queries.push(trimmed.to_owned());
        }
    }
    if queries.is_empty() {
        return Err("grepIndex requires `queries` (array of non-empty strings)".into());
    }
    let case_insensitive = obj
        .get("case_insensitive")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let path = obj.get("path").and_then(Value::as_str).map(str::to_owned);
    let max_hits = obj
        .get("max_hits")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(100)
        .clamp(1, 500);
    let context_lines = obj
        .get("context_lines")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(0)
        .min(10);
    let fingerprint = canonical_json_hash(b"slim-grep-index-v2", &[], &arguments);

    Ok(Target::GrepIndex {
        queries,
        case_insensitive,
        path,
        max_hits,
        context_lines,
        workspace,
        fingerprint,
        arguments,
    })
}

fn prepare_stat_target(scope: &CellScope<'_>, arguments: Value) -> Result<Target, String> {
    let workspace = scope.workspace.clone()?;
    let Some(obj) = arguments.as_object() else {
        return Err("stat arguments must be an object".into());
    };
    let Some(arr) = obj.get("paths").and_then(Value::as_array) else {
        return Err("stat requires a `paths` array of strings".into());
    };
    if arr.is_empty() || arr.len() > 128 {
        return Err("stat accepts 1-128 paths per call".into());
    }
    let mut paths = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(p) = item.as_str() else {
            return Err("stat `paths` entries must be strings".into());
        };
        paths.push(p.to_owned());
    }
    let fingerprint = canonical_json_hash(b"slim-stat-v1", &[], &arguments);
    Ok(Target::Stat {
        paths,
        workspace,
        fingerprint,
        arguments,
    })
}

fn prepare_graph_target(scope: &CellScope<'_>, arguments: Value) -> Result<Target, String> {
    let workspace = scope.workspace.clone()?;
    let Some(obj) = arguments.as_object() else {
        return Err("graph arguments must be an object".into());
    };
    let Some(op) = obj.get("op").and_then(Value::as_str) else {
        return Err(
            "graph requires `op` (definitions, callers, callees, imports, tests, impact, symbols)"
                .into(),
        );
    };
    if !matches!(
        op,
        "definitions" | "callers" | "callees" | "imports" | "tests" | "impact" | "symbols"
    ) {
        return Err(format!("unsupported graph op `{op}`"));
    }
    let symbol = obj.get("symbol").and_then(Value::as_str).map(str::to_owned);
    let path = obj.get("path").and_then(Value::as_str).map(str::to_owned);
    let depth = obj
        .get("depth")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(2)
        .clamp(1, 2);
    let limit = obj
        .get("limit")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(20)
        .clamp(1, 100);
    let fingerprint = canonical_json_hash(b"slim-graph-v1", &[], &arguments);

    Ok(Target::Graph {
        op: op.to_owned(),
        symbol,
        path,
        depth,
        limit,
        workspace,
        fingerprint,
        arguments,
    })
}
