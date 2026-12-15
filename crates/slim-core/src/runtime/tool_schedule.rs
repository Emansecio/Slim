use super::*;
use std::borrow::Borrow;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ToolCallBucket {
    Read,
    Mutating,
}

pub(super) fn tool_call_bucket(name: &str) -> ToolCallBucket {
    match name {
        "read"
        | "list"
        | "search"
        | "code_intel"
        | "history_recall"
        | "glob"
        | "git"
        | "readMany"
        | "outlineMany"
        | "grepIndex"
        | "graph" => ToolCallBucket::Read,
        _ => ToolCallBucket::Mutating,
    }
}

pub(super) fn tool_call_slots(call: &ProviderToolCall) -> usize {
    if matches!(call.name.as_str(), "write" | "patch")
        && serde_json::from_str::<Value>(&call.arguments)
            .ok()
            .is_some_and(|arguments| arguments.get("then_run").is_some_and(Value::is_object))
    {
        2
    } else {
        1
    }
}

pub(super) fn tool_call_slots_value(name: &str, arguments: &Value) -> usize {
    if matches!(name, "write" | "patch")
        && arguments.get("then_run").is_some_and(Value::is_object)
    {
        2
    } else {
        1
    }
}

pub(super) fn mark_cancelled_tool_outcome(outcome: &mut ToolExecutionOutcome) {
    outcome.result.success = false;
    if let Some(fused_shell) = outcome.receipt.fused_shell.as_mut() {
        fused_shell.1.success = false;
    }
}

pub fn tool_call_is_read_only(name: &str) -> bool {
    matches!(tool_call_bucket(name), ToolCallBucket::Read)
}

pub(super) fn tool_call_is_parallel_snapshot_read(tools: &ToolRegistry, name: &str) -> bool {
    matches!(
        name,
        "code_intel" | "skill" | "artifact_read" | "history_recall"
    ) || tools
        .operational_spec(name)
        .is_some_and(|spec| spec.effect_class == ToolEffectClass::SnapshotRead)
}

pub(super) fn tool_call_is_parallel_snapshot_read_prepared(
    tools: &ToolRegistry,
    prepared: &PreparedToolInvocation,
) -> bool {
    tool_call_is_parallel_snapshot_read(tools, &prepared.name)
        || super::speculative::is_allowlisted_readonly_shell_prepared(prepared)
}

/// Whether an `mcp` gateway call or direct `mcp__<server>__<tool>` call is
/// provably read-only (discovery/schema/search/resources or a tool whose
/// server catalog explicitly advertises `readOnlyHint: true`). Fail-closed
/// (`false`) when unknown or malformed.
pub(super) fn is_readonly_mcp_call(
    name: &str,
    parsed_args: Option<&Value>,
    mcp: Option<&McpManager>,
) -> bool {
    if super::native_mcp_direct::is_direct_mcp_call(name) {
        return mcp.is_some_and(|manager| manager.is_direct_tool_read_only(name));
    }
    if name != "mcp" {
        return false;
    }
    let Some(obj) = parsed_args.and_then(Value::as_object) else {
        return false;
    };
    let list = obj.get("list").and_then(Value::as_bool) == Some(true);
    let describe = obj.get("describe").and_then(Value::as_bool) == Some(true);
    let has_query = obj
        .get("query")
        .and_then(Value::as_str)
        .is_some_and(|q| !q.trim().is_empty());
    let resources = obj.get("resources").and_then(Value::as_bool) == Some(true);
    let resource_templates = obj.get("resource_templates").and_then(Value::as_bool) == Some(true);
    let has_uri = obj
        .get("uri")
        .and_then(Value::as_str)
        .is_some_and(|u| !u.trim().is_empty());
    if list || describe || has_query || resources || resource_templates || has_uri {
        return true;
    }
    if let (Some(server), Some(tool)) = (
        obj.get("server").and_then(Value::as_str),
        obj.get("tool").and_then(Value::as_str),
    ) {
        return mcp.is_some_and(|manager| manager.is_tool_read_only(server, tool));
    }
    false
}

pub(super) fn tool_call_is_parallel_snapshot_read_in_context(
    tools: &ToolRegistry,
    prepared: &PreparedToolInvocation,
    parsed_args: Option<&Value>,
    mcp: Option<&McpManager>,
) -> bool {
    tool_call_is_parallel_snapshot_read_prepared(tools, prepared)
        || (prepared.error.is_none() && is_readonly_mcp_call(&prepared.name, parsed_args, mcp))
}

pub(super) fn is_serial_barrier(prepared: &PreparedToolInvocation) -> bool {
    // Direct MCP tools (`mcp__<server>__<tool>`) order like the `mcp` gateway
    // when no read-only context is supplied (fail-closed).
    if super::native_mcp_direct::is_direct_mcp_call(&prepared.name) {
        return true;
    }
    if prepared.name == "shell"
        && super::speculative::is_allowlisted_readonly_shell_prepared(prepared)
    {
        return false;
    }
    matches!(
        prepared.name.as_str(),
        "shell" | "shell_job" | "subagent_control" | "subagent" | "mcp" | "codemode" | "batch_code"
    ) || matches!(
        &prepared.arguments,
        PreparedToolArguments::Write {
            then_run: Some(_),
            ..
        } | PreparedToolArguments::Patch {
            then_run: Some(_),
            ..
        }
    )
}

pub(super) fn is_serial_barrier_in_context(
    prepared: &PreparedToolInvocation,
    parsed_args: Option<&Value>,
    mcp: Option<&McpManager>,
) -> bool {
    if prepared.name == "mcp" || super::native_mcp_direct::is_direct_mcp_call(&prepared.name) {
        return !is_readonly_mcp_call(&prepared.name, parsed_args, mcp);
    }
    if prepared.name == "subagent" {
        if let Some(args) = parsed_args {
            let readonly = args
                .get("readonly")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let background = args
                .get("background")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            return !(readonly || background);
        }
    }
    is_serial_barrier(prepared)
}

pub(super) fn is_file_mutation(prepared: &PreparedToolInvocation) -> bool {
    matches!(prepared.name.as_str(), "write" | "patch") && !prepared.target_paths.is_empty()
}

/// Scheduling identity of a path text. Windows file names are case-insensitive,
/// so two spellings of a not-yet-existing file (`New.txt`, `new.txt`) must not
/// be scheduled as independent files. Scheduling only: never use it as a path.
pub(crate) fn schedule_key(identity: &str) -> String {
    #[cfg(any(windows, target_os = "macos"))]
    {
        identity.to_ascii_lowercase()
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        identity.to_owned()
    }
}

/// `schedule_key` of a path, kept as a path so `starts_with` stays per component.
fn schedule_path(path: &Path) -> Cow<'_, Path> {
    #[cfg(any(windows, target_os = "macos"))]
    {
        Cow::Owned(PathBuf::from(schedule_key(&crate::tools::path_identity(
            path,
        ))))
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        Cow::Borrowed(path)
    }
}

pub(super) fn mutation_path_key(prepared: &PreparedToolInvocation) -> Option<String> {
    prepared
        .target_paths
        .first()
        .map(|path| schedule_key(&crate::tools::path_identity(path)))
}

pub(super) fn schedule_key_for_path(path: &Path) -> String {
    schedule_key(&crate::tools::path_identity(path))
}

pub(super) fn mutation_path_keys(prepared: &PreparedToolInvocation) -> Vec<String> {
    prepared
        .target_paths
        .iter()
        .map(|path| schedule_key(&crate::tools::path_identity(path)))
        .collect()
}

pub(super) fn snapshot_depends_on_prior_mutation(
    prior: &PreparedToolInvocation,
    snapshot: &PreparedToolInvocation,
) -> bool {
    if !is_file_mutation(prior) || prior.target_paths.is_empty() {
        return false;
    }
    match snapshot.name.as_str() {
        "shell" => true,
        // Scope `search` dependency to overlapping subtrees so patching an
        // unrelated directory does not serialize `search`.
        "search" => {
            snapshot.target_paths.is_empty()
                || snapshot.target_paths.iter().any(|root| {
                    let search_root = schedule_path(root);
                    prior.target_paths.iter().any(|path| {
                        let mutated = schedule_path(path);
                        search_root.starts_with(&mutated) || mutated.starts_with(&search_root)
                    })
                })
        }
        // Semantic results span the whole workspace: a patch to b.rs changes
        // the references of a symbol in a.rs. Path equality cannot prove
        // independence, so any prior file mutation blocks anticipation.
        "code_intel" => true,
        // Session artifacts and durable history archive are immutable to
        // workspace file writes/patches in the current batch.
        "artifact_read" | "history_recall" => false,
        "skill" => prior.target_paths.iter().any(|path| {
            path.components().any(|component| {
                let text = component.as_os_str().to_string_lossy();
                text.eq_ignore_ascii_case("SKILL.md") || text.eq_ignore_ascii_case("skills")
            })
        }),
        "list" => snapshot
            .target_paths
            .first()
            .map(|dir| schedule_path(dir))
            .is_some_and(|dir| {
                prior.target_paths.iter().any(|path| {
                    let mutated = schedule_path(path);
                    mutated == dir || mutated.starts_with(&dir)
                })
            }),
        _ => {
            snapshot.target_paths.is_empty()
                || snapshot.target_paths.iter().any(|snap_path| {
                    let snap = schedule_path(snap_path);
                    prior
                        .target_paths
                        .iter()
                        .any(|mut_path| schedule_path(mut_path) == snap)
                })
        }
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn phase1_snapshot_indices<P: Borrow<PreparedToolInvocation>>(
    tools: &ToolRegistry,
    prepared: &[P],
) -> Vec<usize> {
    phase1_snapshot_indices_ready(tools, prepared, 0, &vec![None; prepared.len()])
}

/// Selects snapshot reads that are ready at the current scheduler state.
///
/// A call is completed once its slot in `results` is filled. A file mutation
/// is a dependency barrier only while it is still pending: once completed
/// (successfully or otherwise), a read whose dependency was that mutation may
/// join the next parallel wave. Serial barriers remain fail-closed: a pending
/// mutating shell/MCP/codemode call blocks every later snapshot until it has
/// completed.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn phase1_snapshot_indices_ready<P: Borrow<PreparedToolInvocation>>(
    tools: &ToolRegistry,
    prepared: &[P],
    from: usize,
    results: &[Option<ToolResult>],
) -> Vec<usize> {
    phase1_snapshot_indices_ready_inner(tools, prepared, None, None, None, from, results)
}

pub(super) fn phase1_snapshot_indices_with_context<P: Borrow<PreparedToolInvocation>>(
    tools: &ToolRegistry,
    prepared: &[P],
    calls: &[ProviderToolCall],
    parsed_args: &super::tool_arguments::BatchParsedArgs,
    mcp: Option<&McpManager>,
) -> Vec<usize> {
    phase1_snapshot_indices_ready_inner(
        tools,
        prepared,
        Some(calls),
        Some(parsed_args),
        mcp,
        0,
        &vec![None; prepared.len()],
    )
}

pub(super) fn phase1_snapshot_indices_ready_with_context<P: Borrow<PreparedToolInvocation>>(
    tools: &ToolRegistry,
    prepared: &[P],
    calls: &[ProviderToolCall],
    parsed_args: &super::tool_arguments::BatchParsedArgs,
    mcp: Option<&McpManager>,
    from: usize,
    results: &[Option<ToolResult>],
) -> Vec<usize> {
    phase1_snapshot_indices_ready_inner(
        tools,
        prepared,
        Some(calls),
        Some(parsed_args),
        mcp,
        from,
        results,
    )
}

fn parsed_args_for_call<'a>(
    index: usize,
    name: &str,
    calls: Option<&[ProviderToolCall]>,
    parsed_args: Option<&'a super::tool_arguments::BatchParsedArgs>,
) -> Option<&'a Value> {
    if name != "mcp" && name != "subagent" {
        return None;
    }
    let call = calls?.get(index)?;
    parsed_args?.get(index, &call.arguments).map(Arc::as_ref)
}

fn phase1_snapshot_indices_ready_inner<P: Borrow<PreparedToolInvocation>>(
    tools: &ToolRegistry,
    prepared: &[P],
    calls: Option<&[ProviderToolCall]>,
    parsed_args: Option<&super::tool_arguments::BatchParsedArgs>,
    mcp: Option<&McpManager>,
    from: usize,
    results: &[Option<ToolResult>],
) -> Vec<usize> {
    let mut indices = Vec::new();
    let mut barrier = false;
    // Pending file mutations before the current call, over the whole batch
    // (also before `from`): the only calls a snapshot can depend on.
    let mut pending_mutations: Vec<&PreparedToolInvocation> = Vec::new();
    for (index, call) in prepared.iter().enumerate() {
        let call: &PreparedToolInvocation = call.borrow();
        let is_completed = results.get(index).is_some_and(Option::is_some);
        if index >= from {
            let parsed = parsed_args_for_call(index, &call.name, calls, parsed_args);
            if is_serial_barrier_in_context(call, parsed, mcp) && !is_completed {
                barrier = true;
            }
            if !is_completed
                && !barrier
                && tool_call_is_parallel_snapshot_read_in_context(tools, call, parsed, mcp)
                && !pending_mutations
                    .iter()
                    .any(|prior| snapshot_depends_on_prior_mutation(prior, call))
            {
                indices.push(index);
            }
        }
        if !is_completed && is_file_mutation(call) {
            pending_mutations.push(call);
        }
    }
    indices
}

/// Indices, starting at `start`, of the file mutations that can run as one
/// parallel wave: consecutive not-yet-completed mutations, none of them a
/// serial barrier, each on a distinct target file. Completed calls in between
/// are skipped. The cluster stops at the first call that does not qualify
/// or repeats a file. Empty when `start` itself does not qualify; a cluster
/// of one is not worth a wave and runs as a single call.
pub(super) fn independent_mutation_cluster<P: Borrow<PreparedToolInvocation>>(
    prepared: &[P],
    results: &[Option<ToolResult>],
    start: usize,
) -> Vec<usize> {
    let file_keys = |index: usize| {
        let call: &PreparedToolInvocation = prepared[index].borrow();
        (is_file_mutation(call) && !is_serial_barrier(call))
            .then(|| mutation_path_keys(call))
            .filter(|keys| !keys.is_empty())
    };
    let Some(first) = file_keys(start) else {
        return Vec::new();
    };
    let mut seen: std::collections::HashSet<String> = first.into_iter().collect();
    let mut cluster = vec![start];
    for index in start + 1..prepared.len() {
        if results[index].is_some() {
            continue;
        }
        let Some(keys) = file_keys(index) else {
            break;
        };
        if keys.iter().any(|key| seen.contains(key)) {
            break;
        }
        seen.extend(keys);
        cluster.push(index);
    }
    cluster
}

/// Snapshot reads that are ready to overlap with `mutation_indices` in the same
/// parallel wave because they are behind no serial barrier and touch no target
/// path of any pending mutation or any mutation in `mutation_indices`.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn disjoint_ready_reads_for_mutations<P: Borrow<PreparedToolInvocation>>(
    tools: &ToolRegistry,
    prepared: &[P],
    results: &[Option<ToolResult>],
    mutation_indices: &[usize],
) -> Vec<usize> {
    disjoint_ready_reads_for_mutations_inner(
        tools,
        prepared,
        None,
        None,
        None,
        results,
        mutation_indices,
    )
}

pub(super) fn disjoint_ready_reads_for_mutations_with_context<P: Borrow<PreparedToolInvocation>>(
    tools: &ToolRegistry,
    prepared: &[P],
    calls: &[ProviderToolCall],
    parsed_args: &super::tool_arguments::BatchParsedArgs,
    mcp: Option<&McpManager>,
    results: &[Option<ToolResult>],
    mutation_indices: &[usize],
) -> Vec<usize> {
    disjoint_ready_reads_for_mutations_inner(
        tools,
        prepared,
        Some(calls),
        Some(parsed_args),
        mcp,
        results,
        mutation_indices,
    )
}

fn disjoint_ready_reads_for_mutations_inner<P: Borrow<PreparedToolInvocation>>(
    tools: &ToolRegistry,
    prepared: &[P],
    calls: Option<&[ProviderToolCall]>,
    parsed_args: Option<&super::tool_arguments::BatchParsedArgs>,
    mcp: Option<&McpManager>,
    results: &[Option<ToolResult>],
    mutation_indices: &[usize],
) -> Vec<usize> {
    if mutation_indices.is_empty() {
        return Vec::new();
    }
    let mut indices = Vec::new();
    let mut barrier = false;
    let mut pending_mutations: Vec<&PreparedToolInvocation> = Vec::new();
    for (index, call) in prepared.iter().enumerate() {
        let call: &PreparedToolInvocation = call.borrow();
        let is_completed = results.get(index).is_some_and(Option::is_some);
        if is_completed {
            continue;
        }
        if mutation_indices.contains(&index) {
            pending_mutations.push(call);
            continue;
        }
        let parsed = parsed_args_for_call(index, &call.name, calls, parsed_args);
        if is_serial_barrier_in_context(call, parsed, mcp) {
            barrier = true;
        }
        if !barrier
            && tool_call_is_parallel_snapshot_read_in_context(tools, call, parsed, mcp)
            && !pending_mutations
                .iter()
                .any(|prior| snapshot_depends_on_prior_mutation(prior, call))
            && !mutation_indices
                .iter()
                .any(|&mi| snapshot_depends_on_prior_mutation(prepared[mi].borrow(), call))
        {
            indices.push(index);
            continue;
        }
        if is_file_mutation(call) {
            pending_mutations.push(call);
        }
    }
    indices
}

/// Maps each call to the first earlier call with identical reusable
/// evidence (itself when it leads or is not reusable).
pub(super) fn evidence_reuse_aliases<'a>(
    prepared_calls: impl IntoIterator<Item = &'a PreparedToolInvocation>,
) -> Vec<usize> {
    let mut alias_of = Vec::new();
    let mut leaders = std::collections::HashMap::<&str, usize>::new();
    for (index, prepared) in prepared_calls.into_iter().enumerate() {
        alias_of.push(index);
        if !prepared.reusable_evidence() {
            continue;
        }
        match leaders.entry(&prepared.canonical_fingerprint) {
            std::collections::hash_map::Entry::Occupied(leader) => alias_of[index] = *leader.get(),
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(index);
            }
        }
    }
    alias_of
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ToolBudgetCut {
    pub(super) suppressed: usize,
    pub(super) hit_run_total: bool,
    /// Both per-turn buckets are zero: no emitted call can ever execute, so
    /// retrying next turn would only spend provider requests for nothing.
    pub(super) buckets_disabled: bool,
}

/// Keeps the executable prefix in `calls` and returns the suppressed tail.
pub(super) fn split_calls_for_budget(
    calls: &mut Vec<ProviderToolCall>,
    config: AgentLoopConfig,
    already_reserved: usize,
) -> (ToolBudgetCut, Vec<ProviderToolCall>) {
    let mut read_used = 0usize;
    let mut mutating_used = 0usize;
    let mut total_used = 0usize;
    let mut hit_run_total = false;
    let remaining_total = config.max_total_tool_calls.saturating_sub(already_reserved);
    let accepted = calls
        .iter()
        .take_while(|call| {
            let slots = tool_call_slots(call);
            if total_used.saturating_add(slots) > remaining_total {
                hit_run_total = true;
                return false;
            }
            let (used, limit) = match tool_call_bucket(&call.name) {
                ToolCallBucket::Read => (&mut read_used, config.max_read_tool_calls),
                ToolCallBucket::Mutating => (&mut mutating_used, config.max_mutating_tool_calls),
            };
            if used.saturating_add(slots) > limit {
                return false;
            }
            *used = used.saturating_add(slots);
            total_used = total_used.saturating_add(slots);
            true
        })
        .count();
    let suppressed = calls.split_off(accepted);
    (
        ToolBudgetCut {
            suppressed: suppressed.len(),
            hit_run_total,
            buckets_disabled: config.max_read_tool_calls == 0
                && config.max_mutating_tool_calls == 0,
        },
        suppressed,
    )
}

/// Names the calls a per-turn cap dropped so the model can reissue exactly
/// those; arguments are shortened, and the message is redacted on append.
pub(super) fn suppressed_calls_steer(suppressed: &[ProviderToolCall]) -> String {
    const MAX_ARGUMENT_CHARS: usize = 160;
    let mut steer = format!(
        "{} tool call(s) this turn were not executed (per-turn cap):",
        suppressed.len()
    );
    for call in suppressed {
        let mut arguments: String = call.arguments.chars().take(MAX_ARGUMENT_CHARS).collect();
        if arguments.len() < call.arguments.len() {
            arguments.push_str("...");
        }
        let _ = write!(steer, "\n- {} {arguments}", call.name);
    }
    steer.push_str("\nRetry only these calls next turn if they are still needed; do not repeat calls that already returned results.");
    steer
}

pub(super) fn should_stop_after_tool_budget_cut(
    cut: ToolBudgetCut,
    turn: usize,
    max_turns: usize,
) -> bool {
    cut.suppressed > 0 && (cut.hit_run_total || cut.buckets_disabled || turn + 1 >= max_turns)
}

/// Closing-turn prompts, sent with `tools=[]`; a failure never replaces the original `stop`.
pub(super) const BUDGET_FINALIZE_PROMPT: &str = "Budget exhausted. Respond now as the final answer with what is already known: outcome, changed files/behavior, validation result, remaining risks. Do not call tools.";

pub(super) const NO_PROGRESS_FINALIZE_PROMPT: &str = "Execution stopped because repeated tool work produced no new evidence or workspace progress. Give a brief final answer: what is known, what remains incomplete, and what new information or changed state would allow progress. Do not call tools or claim completion without evidence.";

pub(super) const TUNING_FINALIZE_PROMPT: &str = "Execution stopped because consecutive turns only retuned numbers or colours. Give a brief final answer: the result against the task's own criterion, changed files, validation result and remaining risks. Do not call tools.";

/// The tool error of a tuning-only patch in the time budget's finalize phase.
pub(super) const TUNING_CLOSED_ERROR: &str = "patch refused: the time budget is in its finalize phase and this edit only retunes numbers or colours. Keep the current values; make a structural fix only if the task's check fails, then validate and answer.";

pub(super) const BATCH_CONCURRENCY: usize = 8;

#[cfg(test)]
mod tests {
    use super::disjoint_ready_reads_for_mutations;
    use crate::provider::ProviderToolCall;
    use crate::tools::ToolRegistry;
    use crate::OperatingMode;
    use serde_json::json;

    #[test]
    fn disjoint_ready_reads_overlap_unrelated_mutations_and_block_conflicts() {
        let root = std::env::temp_dir().join(format!(
            "slim-schedule-dag-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        for name in ["a.rs", "b.rs", "c.rs", "d.rs"] {
            std::fs::write(root.join(name), "fn x() {}\n").unwrap();
        }
        let registry = ToolRegistry::default();
        let calls = vec![
            (
                "patch".into(),
                json!({
                    "path": "a.rs",
                    "edits": [{"expected": "fn x()", "replacement": "fn y()"}],
                    "files": [{"path": "c.rs", "edits": [{"expected": "fn x()", "replacement": "fn z()"}]}]
                })
                .to_string(),
            ),
            ("read".into(), json!({"path": "b.rs"}).to_string()),
            ("read".into(), json!({"path": "a.rs"}).to_string()),
            ("read".into(), json!({"path": "c.rs"}).to_string()),
            ("search".into(), json!({"query": "fn x"}).to_string()),
            ("shell".into(), json!({"command": "echo hi"}).to_string()),
            ("read".into(), json!({"path": "d.rs"}).to_string()),
        ];
        let prepared = registry.prepare_invocations(OperatingMode::Auto, root.clone(), &calls);
        let results = vec![None; prepared.len()];
        let ready = disjoint_ready_reads_for_mutations(&registry, &prepared, &results, &[0]);
        // Only b.rs (index 1) is safe: a.rs (2) & c.rs (3) are in patch targets,
        // search (4) scans workspace, and d.rs (6) sits after serial barrier shell (5).
        assert_eq!(ready, vec![1]);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn search_dependency_is_scoped_to_overlapping_subtrees() {
        let root = std::env::temp_dir().join(format!(
            "slim-schedule-search-scope-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("crates/a")).unwrap();
        std::fs::create_dir_all(root.join("crates/b")).unwrap();
        std::fs::write(root.join("crates/a/lib.rs"), "fn a() {}\n").unwrap();
        std::fs::write(root.join("crates/b/lib.rs"), "fn b() {}\n").unwrap();

        let registry = ToolRegistry::default();
        let calls = vec![
            (
                "patch".into(),
                json!({
                    "path": "crates/a/lib.rs",
                    "edits": [{"expected": "fn a()", "replacement": "fn a2()"}]
                })
                .to_string(),
            ),
            (
                "search".into(),
                json!({"path": "crates/b", "query": "fn b"}).to_string(),
            ),
            (
                "search".into(),
                json!({"path": "crates/a", "query": "fn a"}).to_string(),
            ),
            (
                "search".into(),
                json!({"path": ".", "query": "fn"}).to_string(),
            ),
        ];
        let prepared = registry.prepare_invocations(OperatingMode::Auto, root.clone(), &calls);
        let results = vec![None; prepared.len()];
        let ready = disjoint_ready_reads_for_mutations(&registry, &prepared, &results, &[0]);
        // Only crates/b (index 1) is disjoint from crates/a/lib.rs; crates/a (2) and "." (3) overlap.
        assert_eq!(ready, vec![1]);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn phase1_admits_readonly_mcp_skill_artifact_and_history_while_blocking_mutating_mcp() {
        use crate::mcp::{
            McpConnection, McpError, McpExposure, McpManager, McpServerSpec, McpToolSummary,
            McpTransport,
        };
        use crate::provider::ProviderToolCall;
        use serde_json::Value;
        use std::sync::Arc;

        struct DummyConn;
        #[async_trait::async_trait]
        impl McpConnection for DummyConn {
            async fn request(&self, _method: &str, _params: Value) -> Result<Value, McpError> {
                Ok(json!({}))
            }
            async fn notify(&self, _method: &str, _params: Value) {}
            fn is_closed(&self) -> bool {
                false
            }
        }

        let manager = McpManager::new(
            Default::default(),
            std::env::temp_dir(),
            Default::default(),
        );
        let mut spec = McpServerSpec::new(
            "docs",
            McpTransport::Stdio {
                command: "dummy".into(),
                args: Vec::new(),
                env: Default::default(),
            },
        );
        spec.options.exposure = McpExposure::Direct;
        manager.insert_connection(
            spec,
            Arc::new(DummyConn),
            vec![
                McpToolSummary {
                    name: "get".into(),
                    description: None,
                    schema: json!({"type": "object"}),
                    output_schema: None,
                    read_only_hint: true,
                    destructive_hint: false,
                    idempotent_hint: true,
                },
                McpToolSummary {
                    name: "put".into(),
                    description: None,
                    schema: json!({"type": "object"}),
                    output_schema: None,
                    read_only_hint: false,
                    destructive_hint: false,
                    idempotent_hint: false,
                },
            ],
        );

        let root = std::env::temp_dir().join(format!(
            "slim-schedule-phase1-ro-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.txt"), "hello\n").unwrap();

        let provider_calls = vec![
            ProviderToolCall {
                id: "c0".into(),
                name: "read".into(),
                arguments: json!({"path": "a.txt"}).to_string(),
            },
            ProviderToolCall {
                id: "c1".into(),
                name: "mcp".into(),
                arguments: json!({"list": true}).to_string(),
            },
            ProviderToolCall {
                id: "c2".into(),
                name: "mcp".into(),
                arguments: json!({"server": "docs", "tool": "get", "arguments": {}}).to_string(),
            },
            ProviderToolCall {
                id: "c3".into(),
                name: "mcp__docs__get".into(),
                arguments: "{}".into(),
            },
            ProviderToolCall {
                id: "c4".into(),
                name: "skill".into(),
                arguments: json!({"list": true}).to_string(),
            },
            ProviderToolCall {
                id: "c5".into(),
                name: "artifact_read".into(),
                arguments: json!({"id": "art-1"}).to_string(),
            },
            ProviderToolCall {
                id: "c6".into(),
                name: "history_recall".into(),
                arguments: json!({"query": "x"}).to_string(),
            },
            // Mutating direct MCP call acts as a strict serial barrier.
            ProviderToolCall {
                id: "c7".into(),
                name: "mcp__docs__put".into(),
                arguments: "{}".into(),
            },
            // Read after mutating MCP barrier must NOT enter Phase 1.
            ProviderToolCall {
                id: "c8".into(),
                name: "read".into(),
                arguments: json!({"path": "a.txt"}).to_string(),
            },
        ];
        let pairs: Vec<(String, String)> = provider_calls
            .iter()
            .map(|c| (c.name.clone(), c.arguments.clone()))
            .collect();
        let registry = ToolRegistry::default();
        let prepared = registry.prepare_invocations(OperatingMode::Auto, root.clone(), &pairs);
        let parsed = super::super::tool_arguments::BatchParsedArgs::new(provider_calls.len());

        let phase1 = super::phase1_snapshot_indices_with_context(
            &registry,
            &prepared,
            &provider_calls,
            &parsed,
            Some(&manager),
        );
        assert_eq!(phase1, vec![0, 1, 2, 3, 4, 5, 6]);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn shell_job_subagent_control_and_writable_subagent_block_subsequent_phase1_reads() {
        let root = crate::runtime::temp_root::TempRoot::new("sched-barriers");
        std::fs::write(root.join("out.txt"), "x\n").unwrap();
        let registry = ToolRegistry::default();

        for (barrier_name, barrier_args) in [
            ("shell_job", json!({"action": "wait", "job_id": "shell-1"})),
            ("subagent_control", json!({"action": "wait", "id": "sub-1"})),
            ("subagent", json!({"role": "coder", "prompt": "edit out.txt"})),
        ] {
            let calls = vec![
                ProviderToolCall {
                    id: "b1".into(),
                    name: barrier_name.into(),
                    arguments: barrier_args.to_string(),
                },
                ProviderToolCall {
                    id: "r1".into(),
                    name: "read".into(),
                    arguments: json!({"path": "out.txt"}).to_string(),
                },
            ];
            let pairs: Vec<(String, String)> =
                calls.iter().map(|c| (c.name.clone(), c.arguments.clone())).collect();
            let prepared = registry.prepare_invocations(OperatingMode::Auto, root.to_path_buf(), &pairs);
            let parsed = super::super::tool_arguments::BatchParsedArgs::new(calls.len());
            let phase1 = super::phase1_snapshot_indices_with_context(
                &registry, &prepared, &calls, &parsed, None,
            );
            assert!(
                phase1.is_empty(),
                "{barrier_name} must prevent following read from hoisting into Phase 1: {phase1:?}"
            );
        }
    }
}

pub(super) struct PoolOutcome {
    pub(super) outcome: ToolExecutionOutcome,
    pub(super) duration_ms: u64,
    pub(super) extra_artifacts: Vec<crate::context::ArtifactHandle>,
}

/// Notification sent by a pool future immediately before it dispatches tool
/// work. The outer runtime owns the event journal and assigns the monotonic
/// sequence when it receives this notice.
pub(super) struct ToolStartedNotice {
    pub(super) index: usize,
    pub(super) arguments: String,
}

#[derive(Clone, Copy)]
pub(super) struct ToolInvocation<'a> {
    pub(super) batch_id: &'a str,
    pub(super) call_id: &'a str,
    pub(super) name: &'a str,
    pub(super) arguments: &'a str,
}

impl<'a> ToolInvocation<'a> {
    pub(super) fn provider(batch_id: &'a str, call: &'a ProviderToolCall) -> Self {
        Self {
            batch_id,
            call_id: &call.id,
            name: &call.name,
            arguments: &call.arguments,
        }
    }
}
