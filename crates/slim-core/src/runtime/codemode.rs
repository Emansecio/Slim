//! CodeMode owns orchestration; MCP retains transport and effect semantics.
//!
//! In Auto mode `codemode` composes MCP calls. In Code mode it is the only
//! way to act: the program also reaches the native tools as typed functions
//! on `slim`, and only its `return` value goes back to the model.
mod calls;
mod discovery;
#[cfg(test)]
mod discovery_tests;
mod dispatch;
mod engine;
#[cfg(test)]
mod engine_tests;
#[cfg(test)]
mod tests;
mod typescript;
#[cfg(test)]
mod typescript_tests;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::OnceLock;
use std::time::Duration;

use super::*;
use crate::session::{DurableFact, DurableRecord, DurableRepo};
use dispatch::{Done, Scheduler};
use engine::{Command, Payload, Request, MAX_CODE_BYTES, MAX_JSON_BYTES};

const STATE_NAMESPACE: &str = "codemode.state.v1";
const CALL_NAMESPACE: &str = "codemode.call.v1";
const MAX_STATE_BYTES: usize = 512 * 1024;
/// Wall deadline of an Auto cell.
const CELL_TIMEOUT: Duration = Duration::from_secs(120);
/// Wall deadline of a Code cell: the longest shell call it may run.
const CODE_CELL_TIMEOUT: Duration = Duration::from_millis(crate::tools::MAX_SHELL_TIMEOUT_MS);
/// JavaScript execution time of a cell, waits for the host excluded.
const JS_CPU_LIMIT: Duration = Duration::from_secs(120);
const MAX_HOST_REQUESTS: usize = 1024;
/// Shell arguments a program cannot use: the cell's shell runs in the
/// foreground and its output is the call's result.
const UNSUPPORTED_SHELL_ARGUMENTS: [&str; 3] = ["background", "yield_ms", "stdin"];
/// `then_run` arguments a program cannot use: the program returns its own
/// answer.
const UNSUPPORTED_THEN_RUN_ARGUMENTS: [&str; 1] = ["final"];

const AUTO_DESCRIPTION: &str = "Compose MCP calls in isolated JS: await tools.call('mcp.server.tool', args) (throws on isError). Discover via searchTools(q,{limit?,server?}), describeTool(name), listServers(). Read-only calls run parallel (<=4 via Promise.all); writes serialize. store(k,v)/load(k) persist 512KiB JSON (null deletes). Return only a compact summary; completed effects survive errors—never blindly replay.";

const CODE_DESCRIPTION_BASE: &str = "Async JS tool; only returned value+console comes back (filter in JS). `slim.*` rejects on error; `structured:true`->objects; `slim.atomic(fn)` rolls back on throw.";

pub(crate) fn prewarm_worker_cell() {
    engine::prewarm_worker_cell();
}

pub(crate) fn prewarm_worker_cell_with_flags(code_intel_enabled: bool, subagents_enabled: bool) {
    let natives = native_names_for(code_intel_enabled, subagents_enabled, true);
    engine::prewarm_worker_cell_with_natives(natives);
}

pub(crate) fn is_strictly_readonly_program(code: &str) -> bool {
    engine::is_strictly_readonly_program(code)
}

/// Optional read-only context passed from the live runtime into Stage 2
/// speculative CodeMode cells so `slim.readArtifact` and `load()` can run
/// speculatively when clean (`store <= 64 KiB`).
#[derive(Clone, Default)]
pub(crate) struct SpeculativeCodeModeContext {
    pub(crate) artifact_store: Option<crate::context::ArtifactStore>,
    pub(crate) known_artifact_ids: HashSet<String>,
    pub(crate) store_snapshot: Option<(BTreeMap<String, Value>, usize, u64)>,
}

/// Read-only call recorded during a speculative CodeMode run so `CausalGovernor`
/// observes identical evidence/progress when the speculative outcome hits.
pub(super) enum SpeculativeGovernorEvent {
    Glob {
        step_id: String,
        fingerprint: String,
        result: Box<ToolResult>,
    },
    Native {
        step_id: String,
        prepared: Arc<PreparedToolInvocation>,
        outcome: Arc<ToolExecutionOutcome>,
    },
}

/// Captured outcome of a Stage 2 read-only speculative CodeMode cell.
pub(crate) struct SpeculativeCodeModeOutcome {
    pub(crate) output: Result<String, String>,
    pub(crate) used_calls: usize,
    pub(crate) steps: Vec<crate::EventKind>,
    pub(crate) store_rev_before: Option<u64>,
    cache: SessionReadCache,
    governor_events: Vec<SpeculativeGovernorEvent>,
}

/// Runs a strictly read-only CodeMode program speculatively during SSE tail
/// without touching the parent session's journal or `AppHandle`.
#[allow(clippy::too_many_arguments)]
#[allow(dead_code)]
pub(crate) async fn run_readonly_speculative_cell(
    mode: crate::OperatingMode,
    cwd: PathBuf,
    call_name: String,
    arguments: String,
    max_read_calls: usize,
    tools: ToolRegistry,
    code_intel: Option<Arc<dyn CodeIntelligence>>,
    subagents_enabled: bool,
    spec_cancel: CancellationToken,
    sensitive_values: Vec<String>,
) -> Option<SpeculativeCodeModeOutcome> {
    run_readonly_speculative_cell_with_context(
        mode,
        cwd,
        call_name,
        arguments,
        max_read_calls,
        tools,
        code_intel,
        subagents_enabled,
        spec_cancel,
        sensitive_values,
        SpeculativeCodeModeContext::default(),
    )
    .await
}

/// Runs a strictly read-only CodeMode program speculatively with optional
/// `artifact_store` and small `store` snapshot (`<= 64 KiB`).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_readonly_speculative_cell_with_context(
    mode: crate::OperatingMode,
    cwd: PathBuf,
    call_name: String,
    arguments: String,
    max_read_calls: usize,
    tools: ToolRegistry,
    code_intel: Option<Arc<dyn CodeIntelligence>>,
    subagents_enabled: bool,
    spec_cancel: CancellationToken,
    sensitive_values: Vec<String>,
    ctx: SpeculativeCodeModeContext,
) -> Option<SpeculativeCodeModeOutcome> {
    if spec_cancel.is_cancelled() {
        return None;
    }
    let mut rt = Runtime::new_with_tools(tools);
    rt.code_intel = code_intel;
    rt.artifact_store = ctx.artifact_store;
    rt.restored_artifact_ids = ctx.known_artifact_ids;
    rt.cancellation = Some(spec_cancel.clone());
    for secret in sensitive_values {
        rt.register_sensitive_value(secret);
    }
    let store_rev_before = if let Some((values, bytes, rev)) = ctx.store_snapshot {
        rt.codemode.values = values;
        rt.codemode.values_bytes_estimate = bytes;
        rt.codemode.store_rev = rev;
        rt.codemode.speculative_has_store_snapshot = true;
        Some(rev)
    } else {
        rt.codemode.speculative_has_store_snapshot = false;
        None
    };
    rt.codemode.remaining_calls = max_read_calls.max(16);
    rt.codemode.remaining_mutating_calls = Some(0);
    rt.codemode.restored = true;
    rt.codemode.speculative_governor_log = Some(Vec::new());
    let mut seq = 1u64;
    let invocation = ToolInvocation {
        batch_id: "__spec__",
        call_id: "__spec__",
        name: &call_name,
        arguments: &arguments,
    };
    let profile = if mode == crate::OperatingMode::Code {
        CellProfile::SpeculativeCode { subagents_enabled }
    } else if call_name == "batch_code" {
        CellProfile::HybridBatch {
            allow_mutation: false,
            speculative: true,
        }
    } else {
        CellProfile::McpSerial { speculative: true }
    };
    let output = rt
        .run_codemode_with_governor(
            mode,
            profile,
            &cwd,
            invocation,
            &mut seq,
            CELL_TIMEOUT,
            None,
        )
        .await
        .ok()?;
    if spec_cancel.is_cancelled() || rt.codemode.speculative_aborted_on_missing_store {
        return None;
    }
    let steps = rt
        .app
        .events()
        .iter()
        .filter_map(|ev| match &ev.kind {
            crate::EventKind::ToolStepStarted { .. }
            | crate::EventKind::ToolStepFinished { .. } => Some(ev.kind.clone()),
            _ => None,
        })
        .collect();
    let governor_events = rt
        .codemode
        .speculative_governor_log
        .take()
        .unwrap_or_default();
    Some(SpeculativeCodeModeOutcome {
        output,
        used_calls: rt.codemode.used_calls,
        steps,
        store_rev_before,
        cache: std::mem::take(&mut rt.codemode.session_read_cache),
        governor_events,
    })
}

pub(super) fn batch_code_enabled() -> bool {
    !std::env::var_os("SLIM_HYBRID_BATCH_CODE")
        .is_some_and(|v| v == "0" || v.eq_ignore_ascii_case("false"))
}

/// Read-only MCP calls in flight at once in Auto; other MCP calls run alone.
const MCP_SERIAL_READ_PARALLEL: usize = 4;
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CellProfile {
    McpSerial { speculative: bool },
    FullCode,
    /// Stage 2 speculative read-only CodeMode cell: enforces `allow_mutation = false`
    /// in Rust while reusing the exact same JS `WarmCell` native list as `FullCode`
    /// so speculative and normal turns share the warm QuickJS Context with 0 rebuilds.
    SpeculativeCode { subagents_enabled: bool },
    HybridBatch {
        allow_mutation: bool,
        speculative: bool,
    },
}

const CODE_DESCRIPTION_CODE_INTEL: &str = " `slim.code_intel`: definition/references/hover need path+line+column; symbol needs path|query.";

const CODE_DESCRIPTION_CONCURRENCY_LOCAL: &str = " `Promise.all` runs <=12 reads/glob/git/readonly-shell + disjoint writes/patches. `finish(ans)` ends turn; `store`/`load` 512KiB.";

const CODE_DESCRIPTION_CONCURRENCY_CODE_INTEL: &str = " `Promise.all` runs <=12 reads/glob/git/code_intel/readonly-shell + disjoint writes/patches. `finish(ans)` ends turn; `store`/`load` 512KiB.";

const CODE_DESCRIPTION_MCP: &str = " MCP (readonly parallel):";

const CODE_DESCRIPTION_SUBAGENTS: &str = " Subagents: `slim.subagent`/`subagent_control`.";

const CODE_HELPERS_BASE: &str = "declare function finish(a:string):void; // globals: store(k,v),load(k),lines(s),grepText(s,p,o?),diffText(a,b,o?),parseJsonSafe(s,f?),chunk(a,n),unique(a,k?)";

const CODE_HELPERS_MCP: &str = "declare function describeTool(n:string):any; // sync discovery: searchTools(q,{limit?,server?}?),describeTool(n),listServers() — then call await tools.call('mcp.s.t',a?) in same cell";

/// Memoized `codemode` tool definitions built lazily per slot: `[0]` = Auto,
/// `[1..9]` = Code indexed by `(code_intel << 2) | (mcp << 1) | subagents`.
static CODEMODE_DEFINITIONS: [OnceLock<Value>; 9] = [
    OnceLock::new(),
    OnceLock::new(),
    OnceLock::new(),
    OnceLock::new(),
    OnceLock::new(),
    OnceLock::new(),
    OnceLock::new(),
    OnceLock::new(),
    OnceLock::new(),
];

/// `slim` definitions indexed by `(code_intel << 1) | subagents`, built lazily per slot.
static NATIVE_DEFINITIONS: [OnceLock<Vec<Value>>; 4] = [
    OnceLock::new(),
    OnceLock::new(),
    OnceLock::new(),
    OnceLock::new(),
];

/// Read-only `slim` definitions for `batch_code` under `Plan`/`ReadOnly` indexed by `code_intel`.
static NATIVE_READONLY_DEFINITIONS: [OnceLock<Vec<Value>>; 2] = [OnceLock::new(), OnceLock::new()];

const NATIVES_RW_BASE: &[&str] = &[
    "read", "list", "search", "write", "patch", "shell", "glob", "git",
];
const NATIVES_RW_SUB: &[&str] = &[
    "read",
    "list",
    "search",
    "write",
    "patch",
    "shell",
    "glob",
    "git",
    "subagent",
    "subagent_control",
];
const NATIVES_RW_CI: &[&str] = &[
    "read",
    "list",
    "search",
    "write",
    "patch",
    "shell",
    "code_intel",
    "glob",
    "git",
];
const NATIVES_RW_CI_SUB: &[&str] = &[
    "read",
    "list",
    "search",
    "write",
    "patch",
    "shell",
    "code_intel",
    "glob",
    "git",
    "subagent",
    "subagent_control",
];
const NATIVES_RO_BASE: &[&str] = &["read", "list", "search", "glob", "git"];

fn native_names_for(
    code_intel_enabled: bool,
    subagents_enabled: bool,
    allow_mutation: bool,
) -> &'static [&'static str] {
    if !allow_mutation {
        return NATIVES_RO_BASE;
    }
    match (code_intel_enabled, subagents_enabled) {
        (false, false) => NATIVES_RW_BASE,
        (false, true) => NATIVES_RW_SUB,
        (true, false) => NATIVES_RW_CI,
        (true, true) => NATIVES_RW_CI_SUB,
    }
}

/// Per-call effect summary kept across a batch so multiple `codemode` calls in
/// one turn never overwrite each other's mutation/effect flags.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct CellEffectSummary {
    pub mutated_workspace: bool,
    pub had_non_readonly_effect: bool,
    pub had_effect: bool,
    pub had_validation_green: bool,
}

const MAX_SESSION_READ_CACHE: usize = 256;

struct CachedSessionRead {
    rev: (u64, u64),
    path_scoped: bool,
    last_used: u64,
    deps: Vec<PathBuf>,
    finished: dispatch::Finished,
}

/// `(daemon identity, generation)` cursor into a daemon's local-write log.
pub(super) type LocalWriteCursor = Option<(usize, u64)>;

#[derive(Default)]
struct SessionReadCache {
    entries: HashMap<String, CachedSessionRead>,
    clock: u64,
    /// Daemon whose local-write log the path-scoped entries follow, and the
    /// generation already applied.
    local_writes: Option<(Arc<crate::project_index::ProjectIndexDaemon>, u64)>,
}

impl SessionReadCache {
    /// Drops the entries whose dependencies were written through the tool
    /// layer since the last sync (native tools outside the cell, rollbacks,
    /// other runtimes sharing the daemon). Clears everything when the log can
    /// no longer tell or the daemon changed. Returns the cursor reads started
    /// now must be checked against before they are cached.
    fn sync_local_writes(
        &mut self,
        daemon: Option<&Arc<crate::project_index::ProjectIndexDaemon>>,
    ) -> LocalWriteCursor {
        let Some(daemon) = daemon else {
            if self.local_writes.take().is_some() {
                self.entries.clear();
            }
            return None;
        };
        let known = self
            .local_writes
            .as_ref()
            .filter(|(current, _)| Arc::ptr_eq(current, daemon))
            .map(|(_, generation)| *generation);
        let next = match known {
            Some(generation) => {
                let (paths, next) = daemon.local_writes_since(generation);
                match paths {
                    Some(paths) if paths.is_empty() => {}
                    Some(paths) => self.invalidate_paths(&paths),
                    None => self.entries.clear(),
                }
                next
            }
            None => {
                self.entries.clear();
                daemon.local_write_generation()
            }
        };
        self.local_writes = Some((Arc::clone(daemon), next));
        Some((Arc::as_ptr(daemon) as usize, next))
    }

    /// Whether a read started at `start` may enter the cache: no write logged
    /// since then touched `deps` (and the log still covers that span).
    fn unwritten_since(&self, start: LocalWriteCursor, deps: &[PathBuf]) -> bool {
        match (start, &self.local_writes) {
            (None, None) => true,
            (Some((id, generation)), Some((daemon, _)))
                if Arc::as_ptr(daemon) as usize == id =>
            {
                matches!(
                    daemon.local_writes_since(generation).0,
                    Some(paths) if !paths.iter().any(|p| deps.contains(p))
                )
            }
            _ => false,
        }
    }
    fn get(
        &mut self,
        key: &str,
        global_rev: (u64, u64),
        path_rev: (u64, u64),
    ) -> Option<dispatch::Finished> {
        let matches = self.entries.get(key).is_some_and(|e| {
            let expected = if e.path_scoped { path_rev } else { global_rev };
            e.rev == expected
        });
        if !matches {
            return None;
        }
        self.clock = self.clock.saturating_add(1);
        let clock = self.clock;
        let entry = self.entries.get_mut(key)?;
        entry.last_used = clock;
        entry.finished.clone_for_cache()
    }

    fn insert(
        &mut self,
        key: String,
        rev: (u64, u64),
        path_scoped: bool,
        deps: Vec<PathBuf>,
        finished: dispatch::Finished,
    ) {
        if !self.entries.contains_key(&key) {
            while self.entries.len() >= MAX_SESSION_READ_CACHE {
                let Some(oldest) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, e)| e.last_used)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                self.entries.remove(&oldest);
            }
        }
        self.clock = self.clock.saturating_add(1);
        self.entries.insert(
            key,
            CachedSessionRead {
                rev,
                path_scoped,
                last_used: self.clock,
                deps,
                finished,
            },
        );
    }

    fn merge_from(&mut self, other: Self, global_rev: u64, workspace_rev: u64) {
        for (key, mut entry) in other.entries {
            entry.rev.0 = if entry.path_scoped {
                global_rev
            } else {
                workspace_rev
            };
            self.insert(key, entry.rev, entry.path_scoped, entry.deps, entry.finished);
        }
    }

    fn invalidate_paths(&mut self, paths: &[PathBuf]) {
        if paths.is_empty() {
            self.entries.clear();
            return;
        }
        self.entries.retain(|_, entry| {
            entry.path_scoped && !entry.deps.iter().any(|d| paths.contains(d))
        });
    }

    fn clear(&mut self) {
        self.entries.clear();
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[derive(Default)]
pub(super) struct CodeMode {
    values: BTreeMap<String, Value>,
    values_key_bytes: HashMap<String, usize>,
    values_bytes_estimate: usize,
    store_rev: u64,
    restored: bool,
    pub remaining_calls: usize,
    pub remaining_mutating_calls: Option<usize>,
    pub used_calls: usize,
    pub(super) store_mutated: bool,
    pub(super) store_needs_sync: bool,
    pub(super) last_cell_had_effect: bool,
    pub(super) pending_final_answer: Option<String>,
    pub(super) cell_mutated_workspace: bool,
    pub(super) cell_had_non_readonly_effect: bool,
    pub(super) cell_validation_green: bool,
    pub(super) cell_effects: HashMap<String, CellEffectSummary>,
    session_read_cache: SessionReadCache,
    /// Bumped only on non-path-scoped mutations (shell, non-readonly MCP, rollback).
    pub(super) global_rev: u64,
    /// Timestamp of the last opaque external mutation (`shell`, non-readonly MCP,
    /// rollback) so un-stat'd RAM-slab peeks are bypassed until FSEvents catches up.
    pub(super) last_opaque_mutation_at: Option<Instant>,
    pub(super) last_applied_effects: Vec<Value>,
    pub(super) speculative_governor_log: Option<Vec<SpeculativeGovernorEvent>>,
    pub(super) speculative_has_store_snapshot: bool,
    pub(super) speculative_aborted_on_missing_store: bool,
}

impl CodeMode {
    pub(super) fn effects_for(&self, call_id: &str) -> CellEffectSummary {
        self.cell_effects
            .get(call_id)
            .copied()
            .unwrap_or(CellEffectSummary {
                mutated_workspace: self.cell_mutated_workspace,
                had_non_readonly_effect: self.cell_had_non_readonly_effect,
                had_effect: self.last_cell_had_effect,
                had_validation_green: self.cell_validation_green,
            })
    }

    pub(super) fn small_store_snapshot(&self) -> Option<(BTreeMap<String, Value>, usize, u64)> {
        const MAX_SPECULATIVE_STORE_BYTES: usize = 64 * 1024;
        if self.restored && self.values_bytes_estimate <= MAX_SPECULATIVE_STORE_BYTES {
            Some((
                self.values.clone(),
                self.values_bytes_estimate,
                self.store_rev,
            ))
        } else {
            None
        }
    }
}

pub(super) fn definition(mode: crate::OperatingMode, code_intel_enabled: bool) -> Value {
    definition_for(mode, code_intel_enabled, true)
}

pub(super) fn definition_for(
    mode: crate::OperatingMode,
    code_intel_enabled: bool,
    mcp_enabled: bool,
) -> Value {
    definition_for_with_subagents(mode, code_intel_enabled, mcp_enabled, false)
}

pub(super) fn definition_for_with_subagents(
    mode: crate::OperatingMode,
    code_intel_enabled: bool,
    mcp_enabled: bool,
    subagents_enabled: bool,
) -> Value {
    let idx = if mode == crate::OperatingMode::Code {
        1 + ((usize::from(code_intel_enabled) << 2)
            | (usize::from(mcp_enabled) << 1)
            | usize::from(subagents_enabled))
    } else {
        0
    };
    CODEMODE_DEFINITIONS[idx]
        .get_or_init(|| {
            if idx == 0 {
                build_codemode_definition(crate::OperatingMode::Auto, false, false, false)
            } else {
                build_codemode_definition(
                    crate::OperatingMode::Code,
                    code_intel_enabled,
                    mcp_enabled,
                    subagents_enabled,
                )
            }
        })
        .clone()
}

fn build_codemode_definition(
    mode: crate::OperatingMode,
    code_intel_enabled: bool,
    mcp_enabled: bool,
    subagents_enabled: bool,
) -> Value {
    let description = if mode == crate::OperatingMode::Code {
        let mut prose = String::from(CODE_DESCRIPTION_BASE);
        if code_intel_enabled {
            prose.push_str(CODE_DESCRIPTION_CODE_INTEL);
            prose.push_str(CODE_DESCRIPTION_CONCURRENCY_CODE_INTEL);
        } else {
            prose.push_str(CODE_DESCRIPTION_CONCURRENCY_LOCAL);
        }
        if mcp_enabled {
            prose.push_str(CODE_DESCRIPTION_MCP);
        }
        if subagents_enabled {
            prose.push_str(CODE_DESCRIPTION_SUBAGENTS);
        }
        let decls = typescript::declarations_compact(
            "slim",
            native_definitions_for(code_intel_enabled, subagents_enabled),
        );
        let helpers_block = concat!(
            "shorthand: read(p,o?)|list(p,o?)|glob(pat,o?)|search(q,o?)|shell(cmd,o?)|git(op,o?); ",
            "readMany(paths:(string|object)[],o?):Record<string,string|ReadObj>;",
            "outlineMany(req:string[]|{glob:string;path?;limit?},o?):Record<string,{kind,name,start_line,end_line,signature}[]>;",
            "grepIndex(q:string|string[]|{queries:string[];case_insensitive?;path?;max_hits?;context_lines?},o?):{matches:{query,path,line,text,context?:{line,text}[]}[];truncated:boolean};",
            "graph({op:\"definitions\"|\"callers\"|\"callees\"|\"imports\"|\"tests\"|\"impact\"|\"symbols\";symbol?;path?;depth?;limit?}):object;",
            "stat(paths:string[]):Record<string,{exists,is_file,is_dir,bytes,lines,modified_ms}>;",
            "readArtifact({id:string;offset?;max_bytes?;pattern?}):{id,offset,next_offset,eof,content}|string;",
            "patchMany(specs:object[],o?:{atomic?:boolean}):string[];atomic(fn);"
        );
        if mcp_enabled {
            format!(
                "{prose}\n```ts\n{decls}\n// +slim: {helpers_block}\n{CODE_HELPERS_MCP}\n{CODE_HELPERS_BASE}\n```"
            )
        } else {
            format!(
                "{prose}\n```ts\n{decls}\n// +slim: {helpers_block}\n{CODE_HELPERS_BASE}\n```"
            )
        }
    } else {
        AUTO_DESCRIPTION.to_owned()
    };
    json!({
        "name": "codemode",
        "description": description,
        "input_schema": {
            "type": "object",
            "properties": {"code": {"type": "string", "minLength": 1, "maxLength": MAX_CODE_BYTES}},
            "required": ["code"],
            "additionalProperties": false
        }
    })
}

/// Compact Auto/Plan hybrid batching tool: lets the model combine multiple
/// native workspace reads/graph queries/disjoint edits in 1 turn with compact
/// helper signatures & return shapes without repeating full native schemas.
pub(super) fn batch_code_definition(code_intel_enabled: bool) -> Value {
    let ci = if code_intel_enabled {
        ", code_intel(a)"
    } else {
        ""
    };
    let description = format!(
        "Parallel async JS batch for multi-file inspection/disjoint edits in 1 turn. slim.*: read(p,o?), readMany(paths,o?)->Record<path,string|ReadObj>, outlineMany(paths|{{glob,path?,limit?}},o?)->Record<path,Sym[]>, grepIndex(q|q[],{{path?,case_insensitive?,max_hits?,context_lines?}})->{{matches:[{{query,path,line,text,context?}}],truncated}}, graph({{op,symbol?,path?,depth?,limit?}}), stat(paths)->Record<path,{{exists,is_file,is_dir,bytes,lines,modified_ms}}>, list(p,o?), search(q,o?), glob(pat,o?)->{{files,truncated}}, git(op,o?){ci}; writable: write, patch, patchMany(specs,{{atomic?}})->string[], atomic(fn), shell(cmd,o?). Globals: lines,grepText,diffText,parseJsonSafe,chunk,unique,store,load. Filter in JS; return compact summary."
    );
    json!({
        "name": "batch_code",
        "description": description,
        "input_schema": {
            "type": "object",
            "properties": {"code": {"type": "string", "minLength": 1, "maxLength": MAX_CODE_BYTES}},
            "required": ["code"],
            "additionalProperties": false
        }
    })
}

/// The native tools a Code-mode program reaches as `slim.<name>`.
pub(super) fn native_definitions_for(
    code_intel_enabled: bool,
    subagents_enabled: bool,
) -> &'static [Value] {
    let idx = (usize::from(code_intel_enabled) << 1) | usize::from(subagents_enabled);
    NATIVE_DEFINITIONS[idx].get_or_init(|| {
        build_native_definitions(code_intel_enabled, subagents_enabled, true)
    })
}

fn native_readonly_definitions_for(code_intel_enabled: bool) -> &'static [Value] {
    NATIVE_READONLY_DEFINITIONS[usize::from(code_intel_enabled)]
        .get_or_init(|| build_native_definitions(code_intel_enabled, false, false))
}

#[cfg(test)]
fn native_definitions(code_intel_enabled: bool) -> &'static [Value] {
    native_definitions_for(code_intel_enabled, false)
}

/// As Auto advertises them, without what a program cannot use.
fn build_native_definitions(
    code_intel_enabled: bool,
    subagents_enabled: bool,
    allow_mutation: bool,
) -> Vec<Value> {
    let mode = if allow_mutation {
        crate::OperatingMode::Code
    } else {
        crate::OperatingMode::ReadOnly
    };
    let mut definitions = ToolRegistry::default()
        .definitions_for_mode_shared(mode)
        .as_ref()
        .to_vec();
    crate::tools::compact_provider_definitions(&mut definitions);
    definitions.retain(|definition| code_intel_enabled || definition["name"] != "code_intel");
    for definition in &mut definitions {
        let name = definition["name"].as_str().unwrap_or_default().to_owned();
        match name.as_str() {
            "read" => {
                if let Some(properties) =
                    definition["input_schema"]["properties"].as_object_mut()
                {
                    properties.insert("structured".into(), json!({"type": "boolean"}));
                }
                definition["return_type"] = json!(
                    "string | { path: string; content: string; lines: string[]; first_line: number; total_lines: number; next_offset: number | null; complete: boolean }"
                );
            }
            "shell" => {
                if let Some(properties) =
                    definition["input_schema"]["properties"].as_object_mut()
                {
                    for argument in UNSUPPORTED_SHELL_ARGUMENTS {
                        properties.remove(argument);
                    }
                    properties.insert("allow_non_zero".into(), json!({"type": "boolean"}));
                    properties.insert("readonly".into(), json!({"type": "boolean"}));
                }
                definition["description"] = Value::String(
                    "Run in workspace; rejects on non-zero exit unless allow_non_zero: true. Pass readonly: true for read-only commands to run in parallel."
                        .into(),
                );
            }
            "write" | "patch" => {
                // In Code mode, programs chain `await slim.shell(...)` directly;
                // omit `then_run` (and dead `rollback_on_check_fail`) from
                // advertised TS signatures while keeping runtime `then_run.final` refusal.
                if let Some(properties) =
                    definition["input_schema"]["properties"].as_object_mut()
                {
                    properties.remove("then_run");
                    if name == "patch" {
                        properties.remove("rollback_on_check_fail");
                    }
                }
                if let Some(desc) = definition["description"].as_str() {
                    let cleaned = desc
                        .replace(
                            " Attach any check/test as then_run on the last edit instead of a separate shell call; it runs after success and reports both results (a failed check keeps the edit).",
                            "",
                        );
                    definition["description"] = Value::String(cleaned);
                }
            }
            "search" => {
                if let Some(properties) =
                    definition["input_schema"]["properties"].as_object_mut()
                {
                    properties.insert("structured".into(), json!({"type": "boolean"}));
                }
                definition["return_type"] = json!(
                    "string | { hits: { path: string; line: number; text: string; context: { line: number; text: string }[] }[]; total: number; next_cursor: string | null; capped: boolean }"
                );
            }
            "list" => {
                if let Some(properties) =
                    definition["input_schema"]["properties"].as_object_mut()
                {
                    properties.insert("structured".into(), json!({"type": "boolean"}));
                }
                definition["return_type"] = json!(
                    "string | { entries: string[]; total: number; next_cursor: string | null }"
                );
            }
            _ => {}
        }
    }
    definitions.push(json!({
        "name": "glob",
        "description": "Find workspace files matching a glob pattern.",
        "input_schema": {
            "type": "object",
            "properties": {
                "pattern": {"type": "string"},
                "path": {"type": "string"},
                "max_entries": {"type": "integer", "minimum": 1, "maximum": 1000}
            },
            "additionalProperties": false
        },
        "return_type": "{ files: string[]; truncated: boolean; timed_out: boolean }"
    }));
    definitions.push(json!({
        "name": "git",
        "description": "Read-only structured git status, diff, log, branch, or show.",
        "input_schema": {
            "type": "object",
            "properties": {
                "op": {"type": "string", "enum": ["status", "diff", "log", "branch", "show"]},
                "path": {"type": "string"},
                "staged": {"type": "boolean"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 50},
                "rev": {"type": "string"}
            },
            "required": ["op"],
            "additionalProperties": false
        },
        "return_type": "Record<string, unknown>"
    }));
    if subagents_enabled {
        definitions.push(super::native_subagent::subagent_definition());
        definitions.push(super::native_subagent::subagent_control_definition());
    }
    definitions
}

/// What every host step of one cell reads.
struct CellScope<'a> {
    parent: ToolInvocation<'a>,
    mode: crate::OperatingMode,
    allow_mutation: bool,
    speculative: bool,
    cwd: &'a Path,
    workspace: Result<PathBuf, String>,
    /// Workspace index daemon resolved once per cell to avoid repeated global lookups.
    daemon: Option<Arc<crate::project_index::ProjectIndexDaemon>>,
    /// Native definitions reachable as `slim.<name>`; empty outside Code / HybridBatch.
    natives: &'static [Value],
    /// Auto (`McpSerial`): MCP calls not marked read-only run alone, in order.
    exclusive_mcp_writes: bool,
    deadline: Instant,
}

impl CellScope<'_> {
    fn native(&self, name: &str) -> Option<&Value> {
        self.natives
            .iter()
            .find(|definition| definition["name"] == name)
    }
}

fn native_names(natives: &[Value]) -> Vec<String> {
    natives
        .iter()
        .filter_map(|definition| definition["name"].as_str().map(str::to_owned))
        .collect()
}

pub(super) enum AtomicBackup {
    Missing,
    Content(Vec<u8>),
    /// Pre-existing file exceeded `MAX_ATOMIC_BACKUP_BYTES` or could not be read:
    /// never deleted on rollback.
    TooLarge,
}

#[derive(Default)]
pub(super) struct AtomicTx {
    pub effect_start: usize,
    pub backups: Vec<(PathBuf, AtomicBackup)>,
}

/// Host-side progress of one cell.
struct CellState {
    calls: Scheduler,
    requests: usize,
    /// Why the host stopped the cell, when it did.
    stop: Option<String>,
    /// MCP outcomes that may have taken effect without a result.
    uncertain: Vec<String>,
    /// The program returned; calls still running were not awaited.
    returned: bool,
    /// Failures of calls that settled after the program returned.
    unawaited_failures: Vec<String>,
    /// Advisories from `RunGuards` (e.g. rewrite warning) surfaced at cell end.
    guard_notes: Vec<String>,
    /// Intra-cell cache for snapshot reads: `(deps, finished)`. Path-scoped
    /// mutations invalidate only overlapping entries; opaque mutations clear all.
    read_cache: HashMap<String, (Vec<PathBuf>, dispatch::Finished)>,
    /// Incremented whenever a non-readonly call starts or an MCP call settles.
    mutation_epoch: u64,
    /// Incremented on opaque (non-path-scoped) mutations inside the cell.
    global_mutation_epoch: u64,
    /// Path-scoped mutations recorded during this cell as `(mutation_epoch, paths)`.
    cell_mutated_paths: Vec<(u64, Vec<PathBuf>)>,
    /// Number of MCP calls currently in flight; while > 0, reads must not
    /// populate `read_cache` because an overlapping MCP call may mutate disk.
    in_flight_mcp: usize,
    /// Non-readonly side effects applied by this cell in order.
    applied_effects: Vec<Value>,
    /// Active `slim.atomic(...)` transaction backups.
    atomic_tx: Option<AtomicTx>,
    /// True when one or more `store(k, v)` facts were appended unsynced and
    /// require a single ordering barrier sync before mutating or exiting.
    store_needs_sync: bool,
}

impl Runtime {
    async fn rollback_atomic(
        &mut self,
        backups: Vec<(PathBuf, AtomicBackup)>,
        cwd: &Path,
    ) -> (Vec<String>, Vec<String>) {
        if !self.pending_lsp_syncs.is_empty() {
            self.drain_pending_lsp_syncs().await;
        }
        let reversed: Vec<(PathBuf, AtomicBackup)> = backups.into_iter().rev().collect();
        let cwd_buf = cwd.to_path_buf();
        let (reversed, rolled_back, restored_paths, notif_slots, errors) =
            tokio::task::spawn_blocking(move || {
                let mut rolled_back = Vec::new();
                let mut restored_paths = Vec::with_capacity(reversed.len());
                let mut notif_slots: Vec<(usize, bool)> = Vec::with_capacity(reversed.len());
                let mut errors = Vec::new();
                for (idx, (path, original)) in reversed.iter().enumerate() {
                    let label = path
                        .strip_prefix(&cwd_buf)
                        .unwrap_or(path)
                        .to_string_lossy()
                        .replace('\\', "/");
                    let (ok, has_bytes) = match original {
                        AtomicBackup::Content(bytes) => {
                            let parent_res = path.parent().map(std::fs::create_dir_all).transpose();
                            match parent_res.and_then(|_| std::fs::write(path, bytes)) {
                                Ok(()) => (true, true),
                                Err(err) => {
                                    errors.push(format!("{label}: {err}"));
                                    (false, false)
                                }
                            }
                        }
                        AtomicBackup::Missing => match std::fs::remove_file(path) {
                            Ok(()) => (true, false),
                            Err(err) if err.kind() == std::io::ErrorKind::NotFound => (true, false),
                            Err(err) => {
                                errors.push(format!("{label}: {err}"));
                                (false, false)
                            }
                        },
                        AtomicBackup::TooLarge => continue,
                    };
                    if ok {
                        if !rolled_back.iter().any(|existing| existing == &label) {
                            rolled_back.push(label);
                        }
                        if !restored_paths.contains(path) {
                            restored_paths.push(path.clone());
                            notif_slots.push((idx, has_bytes));
                        }
                    }
                }
                (reversed, rolled_back, restored_paths, notif_slots, errors)
            })
            .await
            .unwrap_or_else(|err| {
                (
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    vec![format!("rollback task failed: {err}")],
                )
            });
        let notifications: Vec<(PathBuf, Option<&[u8]>)> = notif_slots
            .iter()
            .filter_map(|&(idx, has_bytes)| {
                let (path, original) = reversed.get(idx)?;
                let bytes = match original {
                    AtomicBackup::Content(bytes) if has_bytes => Some(bytes.as_slice()),
                    _ => None,
                };
                Some((path.clone(), bytes))
            })
            .collect();
        self.tools.notify_external_paths_changed(cwd, &notifications);
        self.edited.remove_paths(&restored_paths);
        if let Some(code_intel) = self.code_intel.clone() {
            let sync = async {
                for path in &restored_paths {
                    code_intel.notify_file_changed(cwd, path, None).await;
                }
            };
            if let Some(cancel) = &self.cancellation {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {},
                    _ = sync => {},
                }
            } else {
                sync.await;
            }
        }
        (rolled_back, errors)
    }

    async fn finish_atomic_rollback(
        &mut self,
        state: &mut CellState,
        tx: AtomicTx,
        cwd: &Path,
    ) -> (Vec<String>, Vec<String>) {
        let (rolled_back, errors) = self.rollback_atomic(tx.backups, cwd).await;
        let rolled_back_set: std::collections::HashSet<&str> =
            rolled_back.iter().map(String::as_str).collect();
        let had_errors = !errors.is_empty();
        let mut idx = 0usize;
        state.applied_effects.retain(|effect| {
            let keep = if idx < tx.effect_start {
                true
            } else if matches!(
                effect.get("call").and_then(Value::as_str),
                Some("slim.write" | "slim.patch")
            ) {
                had_errors
                    && effect
                        .get("target")
                        .and_then(Value::as_str)
                        .is_none_or(|t| !rolled_back_set.contains(t))
            } else {
                true
            };
            idx += 1;
            keep
        });
        if had_errors {
            state.guard_notes.push(format!(
                "slim.atomic() rollback failed for some paths: {}",
                errors.join("; ")
            ));
        }
        self.codemode.cell_mutated_workspace = had_errors
            || state.applied_effects.iter().any(|e| {
                matches!(
                    e.get("call").and_then(Value::as_str),
                    Some("slim.write" | "slim.patch")
                )
            });
        self.codemode.cell_validation_green = false;
        state.read_cache.clear();
        self.codemode.session_read_cache.clear();
        self.codemode.global_rev = self.codemode.global_rev.saturating_add(1);
        self.codemode.last_opaque_mutation_at = Some(Instant::now());
        state.mutation_epoch = state.mutation_epoch.saturating_add(1);
        state.global_mutation_epoch = state.global_mutation_epoch.saturating_add(1);
        (rolled_back, errors)
    }
}

impl CellState {
    fn invalidate_read_cache_paths(&mut self, paths: &[PathBuf]) {
        if paths.is_empty() {
            self.read_cache.clear();
            return;
        }
        self.read_cache
            .retain(|_, (deps, _)| !deps.is_empty() && !deps.iter().any(|d| paths.contains(d)));
    }

    /// Notes attached to the cell result (guard advisories + unawaited failures).
    fn cell_notes(&self) -> Option<String> {
        let mut notes = self.guard_notes.clone();
        if !self.unawaited_failures.is_empty() {
            notes.push(format!(
                "calls not awaited by the program failed: {}",
                self.unawaited_failures.join("; ")
            ));
        }
        (!notes.is_empty()).then(|| notes.join("\n"))
    }
}

/// Counts one host request; past the limit the cell stops.
fn count_request(cell: &engine::Cell, state: &mut CellState) -> bool {
    state.requests += 1;
    let over_limit = state.requests > MAX_HOST_REQUESTS;
    if over_limit {
        state
            .stop
            .get_or_insert_with(|| "cell host-request limit exceeded".into());
        cell.interrupt();
    }
    over_limit
}

/// How the host loop ended.
enum CellEnd {
    /// The program ran to its end, with every call it started settled.
    Finished(engine::Output),
    /// The run, the deadline or the host stopped it.
    Stopped(String, engine::Output),
}

/// Matches `speculative_fs_epoch_matches`: epoch `0` means the watcher had not
/// started yet (e.g. Turn 1 cold start), so `0 -> >=1` must NOT discard a valid
/// speculative hit.
pub(super) fn speculative_epoch_matches(before: u64, now: u64) -> bool {
    before == 0 || now == 0 || before == now
}

impl Runtime {
    pub(super) async fn execute_codemode_with_governor(
        &mut self,
        mode: crate::OperatingMode,
        cwd: &Path,
        invocation: ToolInvocation<'_>,
        next_seq: u64,
        mut governor: Option<&mut CausalGovernor>,
    ) -> Result<(ToolResult, u64), ProviderError> {
        self.ensure_not_cancelled()?;
        let mut seq = next_seq;
        let started = self.begin_tool(invocation, &mut seq)?;
        let used_before = self.codemode.used_calls;
        let prior_final_answer = self.codemode.pending_final_answer.take();
        self.codemode.store_mutated = false;
        self.codemode.store_needs_sync = false;
        self.codemode.cell_mutated_workspace = false;
        self.codemode.cell_had_non_readonly_effect = false;
        self.codemode.cell_validation_green = false;
        self.codemode.last_applied_effects.clear();
        let is_batch_code = invocation.name == "batch_code";
        let wall = if mode == crate::OperatingMode::Code || is_batch_code {
            CODE_CELL_TIMEOUT
        } else {
            CELL_TIMEOUT
        };
        let profile = self.codemode_profile(mode, is_batch_code);
        let mut speculative_outcome: Option<Result<String, String>> = None;
        if let Some(spec) = self.speculative_reads.remove(invocation.call_id) {
            let expected_fp = crate::tools::hash_fields(&[
                b"slim-spec-codemode-v1",
                invocation.name.as_bytes(),
                invocation.arguments.as_bytes(),
            ]);
            let rev_now = self.tools.workspace_revision();
            let (fs_now, git_now) = crate::tools::canonical_workspace(cwd)
                .ok()
                .and_then(|root| crate::project_index::existing_for_workspace(&root))
                .map_or((0, 0), |d| (d.fs_epoch(), d.git_dirty_epoch()));
            if spec.fingerprint == expected_fp
                && spec.revision_before == rev_now
                && speculative_epoch_matches(spec.fs_epoch_before, fs_now)
                && speculative_epoch_matches(spec.git_dirty_epoch_before, git_now)
                && profile.is_some()
            {
                let mut handle = spec.handle;
                let awaited = if let Some(cancel) = self.cancellation.clone() {
                    tokio::select! {
                        biased;
                        () = cancel.cancelled() => {
                            handle.abort();
                            None
                        }
                        res = &mut handle => res.ok().flatten(),
                    }
                } else {
                    handle.await.ok().flatten()
                };
                if let Some(super::speculative::SpeculativeOutcome::CodeMode(cm)) = awaited {
                    let rev_after = self.tools.workspace_revision();
                    let (fs_after, git_after) = crate::tools::canonical_workspace(cwd)
                        .ok()
                        .and_then(|root| crate::project_index::existing_for_workspace(&root))
                        .map_or((0, 0), |d| (d.fs_epoch(), d.git_dirty_epoch()));
                    let store_ok = cm
                        .store_rev_before
                        .is_none_or(|rev| rev == self.codemode.store_rev);
                    if cm.output.is_ok()
                        && store_ok
                        && rev_after == rev_now
                        && speculative_epoch_matches(fs_now, fs_after)
                        && speculative_epoch_matches(spec.fs_epoch_before, fs_after)
                        && speculative_epoch_matches(git_now, git_after)
                        && speculative_epoch_matches(spec.git_dirty_epoch_before, git_after)
                        && self.codemode.remaining_calls >= cm.used_calls
                    {
                        self.codemode.remaining_calls -= cm.used_calls;
                        self.codemode.used_calls += cm.used_calls;
                        self.codemode
                            .session_read_cache
                            .merge_from(cm.cache, self.codemode.global_rev, rev_after);
                        let spec_prefix = "__spec__:__spec__:";
                        let real_prefix =
                            format!("{}:{}:", invocation.batch_id, invocation.call_id);
                        let has_journal = self.app.run_journal.is_some();
                        let mut batched_facts = if has_journal {
                            Vec::with_capacity(cm.steps.len())
                        } else {
                            Vec::new()
                        };
                        for step in cm.steps {
                            let remapped = match step {
                                crate::EventKind::ToolStepStarted {
                                    step_id,
                                    name,
                                    arguments,
                                    ..
                                } => {
                                    let new_id = step_id.replacen(spec_prefix, &real_prefix, 1);
                                    if has_journal {
                                        batched_facts.push((
                                            CALL_NAMESPACE,
                                            new_id.clone(),
                                            json!({
                                                "parent_call_id": invocation.call_id,
                                                "name": name,
                                                "status": "started",
                                                "arguments": arguments,
                                            }),
                                        ));
                                    }
                                    crate::EventKind::ToolStepStarted {
                                        batch_id: invocation.batch_id.into(),
                                        call_id: invocation.call_id.into(),
                                        step_id: new_id,
                                        name,
                                        arguments,
                                    }
                                }
                                crate::EventKind::ToolStepFinished {
                                    step_id,
                                    name,
                                    success,
                                    duration_ms,
                                    output,
                                    diff,
                                    ..
                                } => {
                                    let new_id = step_id.replacen(spec_prefix, &real_prefix, 1);
                                    if has_journal {
                                        batched_facts.push((
                                            CALL_NAMESPACE,
                                            new_id.clone(),
                                            json!({
                                                "parent_call_id": invocation.call_id,
                                                "name": name,
                                                "status": if success { "completed" } else { "failed" },
                                                "duration_ms": duration_ms,
                                            }),
                                        ));
                                    }
                                    crate::EventKind::ToolStepFinished {
                                        batch_id: invocation.batch_id.into(),
                                        call_id: invocation.call_id.into(),
                                        step_id: new_id,
                                        name,
                                        success,
                                        duration_ms,
                                        output,
                                        diff,
                                    }
                                }
                                other => other,
                            };
                            push_runtime_event(&mut self.app, &mut seq, remapped)?;
                        }
                        if !batched_facts.is_empty() {
                            let _ = self.persist_codemode_facts_unsynced_batch(batched_facts);
                        }
                        if let Some(gov) = governor.as_deref_mut() {
                            for event in cm.governor_events {
                                match event {
                                    SpeculativeGovernorEvent::Glob {
                                        step_id,
                                        fingerprint,
                                        result,
                                    } => {
                                        let new_id =
                                            step_id.replacen(spec_prefix, &real_prefix, 1);
                                        let observations = gov.observe_codemode_glob(
                                            invocation.batch_id,
                                            &new_id,
                                            &fingerprint,
                                            &result,
                                        );
                                        self.emit_governor_observations(observations, &mut seq)?;
                                    }
                                    SpeculativeGovernorEvent::Native {
                                        step_id,
                                        prepared,
                                        outcome,
                                    } => {
                                        let new_id =
                                            step_id.replacen(spec_prefix, &real_prefix, 1);
                                        let (pending, mut observations) = gov
                                            .observe_before_identified(
                                                &prepared,
                                                invocation.batch_id,
                                                &new_id,
                                            );
                                        observations.extend(gov.observe_after(
                                            pending,
                                            &outcome.result,
                                            &outcome.receipt,
                                        ));
                                        self.emit_governor_observations(observations, &mut seq)?;
                                    }
                                }
                            }
                        }
                        speculative_outcome = Some(cm.output);
                    }
                }
            } else {
                spec.handle.abort();
            }
        }
        let outcome = if let Some(hit) = speculative_outcome {
            hit
        } else if let Some(profile) = profile {
            self.run_codemode_with_governor(mode, profile, cwd, invocation, &mut seq, wall, governor)
                .await?
        } else if is_batch_code {
            Err("batch_code is disabled in this session".into())
        } else {
            Err("codemode is only available in Auto and Code modes".into())
        };
        if outcome.is_err() {
            self.codemode.pending_final_answer = None;
        } else if self.codemode.pending_final_answer.is_none() {
            self.codemode.pending_final_answer = prior_final_answer;
        }
        self.codemode.last_cell_had_effect =
            self.codemode.cell_had_non_readonly_effect || self.codemode.store_mutated;
        self.codemode.cell_effects.insert(
            invocation.call_id.to_owned(),
            CellEffectSummary {
                mutated_workspace: self.codemode.cell_mutated_workspace,
                had_non_readonly_effect: self.codemode.cell_had_non_readonly_effect,
                had_effect: self.codemode.last_cell_had_effect,
                had_validation_green: self.codemode.cell_validation_green,
            },
        );
        let mut result = match outcome {
            Ok(output) => ToolResult::ok(invocation.name, output),
            Err(error) => {
                let auto_hint = if mode == crate::OperatingMode::Auto
                    && !is_batch_code
                    && (error.contains("'slim'")
                        || error.contains("slim is not defined")
                        || error.contains("'finish'")
                        || error.contains("finish is not defined"))
                {
                    "\nHint: in Auto mode, slim.<tool>() and finish() are not available; call native workspace tools (read, list, search, write, patch, shell) directly and use codemode only for MCP calls via tools.call(...)."
                } else {
                    ""
                };
                let effects_note = if self.codemode.last_applied_effects.is_empty() {
                    String::new()
                } else {
                    format!(
                        "\napplied_effects: {}",
                        serde_json::to_string(&self.codemode.last_applied_effects)
                            .unwrap_or_else(|_| "[]".into())
                    )
                };
                let calls_in_cell = self.codemode.used_calls - used_before;
                let msg = if calls_in_cell == 0 && !self.codemode.store_mutated {
                    format!(
                        "{} failed after 0 tool call(s).\n{error}{auto_hint}",
                        invocation.name
                    )
                } else {
                    format!(
                        "{} failed after {calls_in_cell} tool call(s); stored values and prior tool effects remain, do not replay the cell automatically.\n{error}{effects_note}{auto_hint}",
                        invocation.name,
                    )
                };
                ToolResult::fail(invocation.name, msg)
            }
        };
        // Coalesce `store_needs_sync` with `finish_tool`'s `ToolOutput` journal
        // barrier; if `finish_tool` itself returns Err, flush explicitly first.
        let finish_res = self.finish_tool(invocation, &mut result, started, &mut seq, None);
        if finish_res.is_ok() {
            self.codemode.store_needs_sync = false;
        } else if self.codemode.store_needs_sync {
            let _ = self.flush_codemode_store_sync();
            self.codemode.store_needs_sync = false;
        }
        finish_res?;
        Ok((result, seq))
    }

    fn codemode_profile(
        &self,
        mode: crate::OperatingMode,
        is_batch_code: bool,
    ) -> Option<CellProfile> {
        if is_batch_code {
            if !batch_code_enabled() {
                None
            } else if mode == crate::OperatingMode::Code {
                Some(CellProfile::FullCode)
            } else {
                Some(CellProfile::HybridBatch {
                    allow_mutation: mode.allows_mutation(),
                    speculative: false,
                })
            }
        } else if mode.allows_mutation() {
            Some(if mode == crate::OperatingMode::Code {
                CellProfile::FullCode
            } else {
                CellProfile::McpSerial { speculative: false }
            })
        } else if self.frozen_tools_override.is_some() {
            // Forked readonly subagent preserving parent's Code-mode tool envelope:
            // permit strictly read-only codemode cells without losing KV-cache alignment.
            Some(CellProfile::HybridBatch {
                allow_mutation: false,
                speculative: false,
            })
        } else {
            None
        }
    }

    /// Runs one cell within the `wall` deadline and the JavaScript CPU limit.
    #[cfg(test)]
    async fn run_codemode(
        &mut self,
        mode: crate::OperatingMode,
        cwd: &Path,
        invocation: ToolInvocation<'_>,
        seq: &mut u64,
        wall: Duration,
    ) -> Result<Result<String, String>, ProviderError> {
        let profile = self
            .codemode_profile(mode, invocation.name == "batch_code")
            .unwrap_or(CellProfile::McpSerial { speculative: false });
        let res = self
            .run_codemode_with_governor(mode, profile, cwd, invocation, seq, wall, None)
            .await;
        if self.codemode.store_needs_sync {
            self.codemode.store_needs_sync = false;
            self.flush_codemode_store_sync()?;
        }
        res
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_codemode_with_governor(
        &mut self,
        mode: crate::OperatingMode,
        profile: CellProfile,
        cwd: &Path,
        invocation: ToolInvocation<'_>,
        seq: &mut u64,
        wall: Duration,
        governor: Option<&mut CausalGovernor>,
    ) -> Result<Result<String, String>, ProviderError> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Arguments {
            code: String,
        }
        let args: Arguments = match serde_json::from_str(invocation.arguments) {
            Ok(args) => args,
            Err(error) => return Ok(Err(format!("invalid {} arguments: {error}", invocation.name))),
        };
        if args.code.trim().is_empty() || args.code.len() > MAX_CODE_BYTES {
            return Ok(Err("code must contain 1-65536 bytes".into()));
        }
        if crate::tools::skip_js_leading_comments(&args.code)
            .trim()
            .is_empty()
        {
            return Ok(Err(
                "code contains only comments and no executable statements; provide valid JavaScript statements".into(),
            ));
        }
        self.restore_codemode()?;
        let mut fallback_governor;
        let governor = match governor {
            Some(governor) => governor,
            None => {
                fallback_governor = CausalGovernor::default();
                &mut fallback_governor
            }
        };
        let code_intel_supported = self
            .code_intel
            .as_ref()
            .is_some_and(|backend| backend.supports_workspace(cwd));
        let (natives, native_slice, allow_mutation, speculative, parallel_limit): (
            &'static [Value],
            &'static [&'static str],
            bool,
            bool,
            usize,
        ) = match profile {
            CellProfile::FullCode => {
                let subagents_enabled = self.subagent_depth == 0 && self.subagents.is_some();
                (
                    native_definitions_for(code_intel_supported, subagents_enabled),
                    native_names_for(code_intel_supported, subagents_enabled, true),
                    true,
                    false,
                    dispatch::MAX_PARALLEL_CALLS,
                )
            }
            CellProfile::SpeculativeCode { subagents_enabled } => (
                native_definitions_for(code_intel_supported, subagents_enabled),
                native_names_for(code_intel_supported, subagents_enabled, true),
                false,
                true,
                dispatch::MAX_PARALLEL_CALLS,
            ),
            CellProfile::HybridBatch {
                allow_mutation,
                speculative,
            } => {
                let defs = if allow_mutation {
                    native_definitions_for(code_intel_supported, false)
                } else {
                    native_readonly_definitions_for(code_intel_supported)
                };
                (
                    defs,
                    native_names_for(code_intel_supported, false, allow_mutation),
                    allow_mutation,
                    speculative,
                    dispatch::MAX_PARALLEL_CALLS,
                )
            }
            CellProfile::McpSerial { speculative } => (
                &[],
                &[],
                mode.allows_mutation() && !speculative,
                speculative,
                MCP_SERIAL_READ_PARALLEL,
            ),
        };
        let run = self.cancellation.clone().unwrap_or_default();
        let limits = engine::Limits {
            wall,
            cpu: JS_CPU_LIMIT,
        };
        let can_cache_store = !speculative && self.sensitive_values.0.is_empty();
        let mut cell = engine::spawn_with_store_hints(
            args.code,
            run.clone(),
            limits,
            native_slice,
            self.codemode.values.is_empty(),
            self.codemode.values_bytes_estimate.max(2),
            can_cache_store,
        );
        let workspace = crate::tools::canonical_workspace(cwd);
        let display_root = workspace.as_ref().map_or(cwd, PathBuf::as_path);
        let daemon = if let Some(parent_root) = self
            .index_workspace_root
            .as_deref()
            .filter(|parent_root| *parent_root == display_root)
        {
            crate::project_index::existing_for_workspace(parent_root)
        } else {
            crate::project_index::existing_for_workspace(display_root)
                .or_else(|| crate::project_index::for_workspace(display_root).ok())
        };
        let scope = CellScope {
            parent: invocation,
            mode,
            allow_mutation,
            speculative,
            cwd,
            workspace,
            daemon,
            natives,
            exclusive_mcp_writes: matches!(profile, CellProfile::McpSerial { .. }),
            deadline: cell.deadline,
        };
        let (progress_tx, mut progress_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut state = CellState {
            calls: Scheduler::new(
                dispatch::CallEnv {
                    tools: self.tools.clone(),
                    code_intel: self.code_intel.clone(),
                    daemon: scope.daemon.clone(),
                    cell: cell.cancellation.clone(),
                    run: run.clone(),
                    progress_tx,
                },
                parallel_limit,
            ),
            requests: 0,
            stop: None,
            uncertain: Vec::new(),
            returned: false,
            unawaited_failures: Vec::new(),
            guard_notes: Vec::new(),
            read_cache: HashMap::new(),
            mutation_epoch: 0,
            global_mutation_epoch: 0,
            cell_mutated_paths: Vec::new(),
            in_flight_mcp: 0,
            applied_effects: Vec::new(),
            atomic_tx: None,
            store_needs_sync: false,
        };
        let ended = self
            .drive_cell(
                &scope,
                &run,
                &mut cell,
                &mut state,
                &mut progress_rx,
                seq,
                governor,
            )
            .await;
        // A stopped cell starts nothing more; calls already sent finish and
        // are journaled. A journal failure keeps the first error and still
        // collects the others; dropping the cell then stops the interpreter.
        for job in state.calls.discard_queued() {
            cell.reject(job.ticket, "cell stopped; queued call not sent");
        }
        let mut journal_error = None;
        let mut drain_completions = Vec::new();
        let mut drain_facts = Vec::new();
        while let Some(done) = state.calls.next_finished().await {
            if let Err(error) = self
                .finish_call(
                    &scope,
                    &cell,
                    &mut state,
                    seq,
                    governor,
                    done,
                    Some(&mut drain_completions),
                    Some(&mut drain_facts),
                )
                .await
            {
                journal_error.get_or_insert(error);
            }
        }
        if !drain_facts.is_empty() {
            if let Err(error) = self.persist_codemode_facts_unsynced_batch(drain_facts) {
                journal_error.get_or_insert(error);
            }
        }
        if !drain_completions.is_empty() {
            cell.settle_batch(drain_completions);
        }
        let ended = match ended {
            Ok(ended) => ended,
            Err(error) => {
                if state.store_needs_sync {
                    let _ = self.flush_codemode_store_sync();
                    state.store_needs_sync = false;
                }
                if let Some(tx) = state.atomic_tx.take() {
                    self.finish_atomic_rollback(&mut state, tx, scope.cwd).await;
                }
                self.codemode.last_applied_effects = std::mem::take(&mut state.applied_effects);
                return Err(error);
            }
        };
        if let Some(error) = journal_error {
            if state.store_needs_sync {
                let _ = self.flush_codemode_store_sync();
                state.store_needs_sync = false;
            }
            if let Some(tx) = state.atomic_tx.take() {
                self.finish_atomic_rollback(&mut state, tx, scope.cwd).await;
            }
            self.codemode.last_applied_effects = std::mem::take(&mut state.applied_effects);
            return Err(error);
        }
        // Defer `store_needs_sync` to `execute_codemode_with_governor`'s
        // `finish_tool` (`ToolOutput` barrier) to avoid two back-to-back syncs.
        if state.store_needs_sync {
            self.codemode.store_needs_sync = true;
        }
        let cell_succeeded = matches!(ended, CellEnd::Finished(ref out) if out.result.is_ok() && !out.has_unhandled_rejections())
            && state.unawaited_failures.is_empty();
        if !cell_succeeded {
            if let Some(tx) = state.atomic_tx.take() {
                self.finish_atomic_rollback(&mut state, tx, scope.cwd).await;
            }
        }
        self.codemode.last_applied_effects = std::mem::take(&mut state.applied_effects);
        if self.codemode.store_mutated {
            governor.note_internal_state_change();
        }
        let note = state.cell_notes();
        let unawaited_failed = !state.unawaited_failures.is_empty();
        Ok(match ended {
            CellEnd::Finished(output) => {
                if output.result.is_err() || output.has_unhandled_rejections() || unawaited_failed {
                    self.codemode.pending_final_answer = None;
                }
                output.finish(note.as_deref())
            }
            CellEnd::Stopped(mut reason, mut output) => {
                self.codemode.pending_final_answer = None;
                for uncertain in &state.uncertain {
                    reason.push_str("; ");
                    reason.push_str(uncertain);
                }
                output.result = Err(reason);
                output.finish(note.as_deref())
            }
        })
    }

    /// The host loop: answers requests, starts the calls the scheduler
    /// admits and settles the ones that finish, until the program ends or
    /// the cell is stopped.
    #[allow(clippy::too_many_arguments)]
    async fn drive_cell(
        &mut self,
        scope: &CellScope<'_>,
        run: &CancellationToken,
        cell: &mut engine::Cell,
        state: &mut CellState,
        progress_rx: &mut tokio::sync::mpsc::UnboundedReceiver<(String, String, String)>,
        seq: &mut u64,
        governor: &mut CausalGovernor,
    ) -> Result<CellEnd, ProviderError> {
        enum Event {
            Stopped,
            Worker(Result<engine::Output, tokio::task::JoinError>),
            Request(Option<Request>),
            Finished(Done),
            Progress {
                call_id: String,
                name: String,
                preview: String,
            },
        }
        let cell_cancel_tok = cell.cancellation.clone();
        let deadline_sleep = tokio::time::sleep_until(tokio::time::Instant::from_std(cell.deadline));
        let cell_cancelled = cell_cancel_tok.cancelled();
        let run_cancelled = run.cancelled();
        tokio::pin!(deadline_sleep, cell_cancelled, run_cancelled);
        let mut completion_batch: Vec<(u32, Result<Payload, String>)> = Vec::new();
        loop {
            // On an error the calls already sent are left to finish: the
            // caller drains them before the cell is dropped and stopped.
            self.start_ready_calls(scope, cell, state, seq, governor)
                .await?;
            // Immediately settle any inline RAM-slab / cached completions in one
            // `WorkerWake::CompletionBatch` without paying a `tokio::select!` hop.
            let mut ready_facts = Vec::new();
            while !cell.cancellation.is_cancelled() {
                let Some(done) = state.calls.try_next_ready() else {
                    break;
                };
                self.finish_call(
                    scope,
                    cell,
                    state,
                    seq,
                    governor,
                    done,
                    Some(&mut completion_batch),
                    Some(&mut ready_facts),
                )
                .await?;
            }
            if !ready_facts.is_empty() {
                self.persist_codemode_facts_unsynced_batch(ready_facts)?;
            }
            if !completion_batch.is_empty() {
                cell.settle_batch(std::mem::take(&mut completion_batch));
            }
            let event = tokio::select! {
                biased;
                () = &mut cell_cancelled => {
                    cell.interrupt();
                    Event::Stopped
                }
                () = &mut run_cancelled => {
                    cell.interrupt();
                    Event::Stopped
                }
                () = &mut deadline_sleep => {
                    cell.interrupt();
                    Event::Stopped
                }
                result = &mut cell.worker => Event::Worker(result),
                request = cell.requests.recv() => Event::Request(request),
                Some(done) = state.calls.next_finished() => Event::Finished(done),
                Some((call_id, name, preview)) = progress_rx.recv() => Event::Progress { call_id, name, preview },
            };
            let step = match event {
                Event::Stopped => {
                    // Apply any buffered `StoreAsync` sent before interruption.
                    while let Ok(req) = cell.requests.try_recv() {
                        if let Request::StoreAsync(stores) = req {
                            self.apply_store_async_batch(scope, cell, state, stores)?;
                        }
                    }
                    let reason = state.stop.take().unwrap_or_else(|| {
                        if run.is_cancelled() {
                            "cell cancelled".into()
                        } else if Instant::now() >= cell.deadline {
                            "cell deadline exceeded".into()
                        } else {
                            "cell stopped after an uncertain tool outcome".into()
                        }
                    });
                    return Ok(CellEnd::Stopped(reason, join_worker(cell).await));
                }
                Event::Worker(result) => {
                    // Drain any trailing `StoreAsync` buffered right before the
                    // worker sent its final `Output` on the oneshot channel.
                    while let Ok(req) = cell.requests.try_recv() {
                        match req {
                            Request::StoreAsync(stores) => {
                                self.apply_store_async_batch(scope, cell, state, stores)?;
                            }
                            Request::Returned => state.returned = true,
                            _ => {}
                        }
                    }
                    if let Some(reason) = state.stop.take() {
                        return Ok(CellEnd::Stopped(reason, joined(result)));
                    }
                    return Ok(CellEnd::Finished(joined(result)));
                }
                Event::Request(None) => {
                    return Ok(CellEnd::Finished(joined((&mut cell.worker).await)))
                }
                Event::Request(Some(request)) => {
                    self.answer_request(scope, cell, state, seq, governor, request)
                        .await?;
                    // Batch-drain any additional queued requests (e.g. `Promise.all` bursts)
                    // before calling `start_ready_calls` so the whole wave enqueues in one pass.
                    while !cell.cancellation.is_cancelled() {
                        match cell.requests.try_recv() {
                            Ok(more) => {
                                self.answer_request(scope, cell, state, seq, governor, more)
                                    .await?;
                            }
                            Err(_) => break,
                        }
                    }
                    Ok(())
                }
                Event::Finished(done) => {
                    let mut finished_facts = Vec::new();
                    self.finish_call(
                        scope,
                        cell,
                        state,
                        seq,
                        governor,
                        done,
                        Some(&mut completion_batch),
                        Some(&mut finished_facts),
                    )
                    .await?;
                    // Drain any already-ready cached/inline/coalesced or
                    // simultaneously-completed async tasks into one batch wakeup.
                    while !cell.cancellation.is_cancelled() {
                        let Some(more) = state.calls.try_next_ready_or_finished() else {
                            break;
                        };
                        self.finish_call(
                            scope,
                            cell,
                            state,
                            seq,
                            governor,
                            more,
                            Some(&mut completion_batch),
                            Some(&mut finished_facts),
                        )
                        .await?;
                    }
                    if !finished_facts.is_empty() {
                        self.persist_codemode_facts_unsynced_batch(finished_facts)?;
                    }
                    if !completion_batch.is_empty() {
                        cell.settle_batch(std::mem::take(&mut completion_batch));
                    }
                    Ok(())
                }
                Event::Progress {
                    call_id,
                    name,
                    preview,
                } => {
                    let _ = push_tool_progress(
                        &mut self.app,
                        seq,
                        &self.sensitive_values.0,
                        ToolInvocation {
                            batch_id: scope.parent.batch_id,
                            call_id: &call_id,
                            name: &name,
                            arguments: "",
                        },
                        &preview,
                    );
                    Ok(())
                }
            };
            step?;
        }
    }

    fn apply_store_async_batch(
        &mut self,
        scope: &CellScope<'_>,
        cell: &engine::Cell,
        state: &mut CellState,
        stores: Vec<(String, Value)>,
    ) -> Result<(), ProviderError> {
        if scope.speculative || stores.is_empty() {
            return Ok(());
        }
        let has_journal = self.app.run_journal.is_some();
        let mut facts = if has_journal {
            Vec::with_capacity(stores.len())
        } else {
            Vec::new()
        };
        for (raw_key, mut value) in stores {
            if count_request(cell, state) {
                break;
            }
            redact_value(&mut value, &self.sensitive_values.0);
            let key = self.redact_sensitive(&raw_key);
            if apply_store_incremental(
                &mut self.codemode.values,
                &mut self.codemode.values_key_bytes,
                &mut self.codemode.values_bytes_estimate,
                &key,
                &value,
            )
            .is_ok()
            {
                self.codemode.store_rev = self.codemode.store_rev.saturating_add(1);
                if has_journal {
                    facts.push((STATE_NAMESPACE, key, value));
                }
                state.store_needs_sync = true;
                self.codemode.store_mutated = true;
            }
        }
        if !facts.is_empty() {
            self.persist_codemode_facts_unsynced_batch(facts)?;
        }
        Ok(())
    }

    async fn answer_request(
        &mut self,
        scope: &CellScope<'_>,
        cell: &engine::Cell,
        state: &mut CellState,
        seq: &mut u64,
        governor: &mut CausalGovernor,
        request: Request,
    ) -> Result<(), ProviderError> {
        const OVER_LIMIT: &str = "cell host-request limit exceeded";
        match request {
            Request::Returned => state.returned = true,
            Request::Call(call) => {
                if count_request(cell, state) {
                    cell.reject(call.ticket, OVER_LIMIT);
                    return Ok(());
                }
                match self.admit_call(
                    scope,
                    call.ticket,
                    call.name,
                    call.arguments,
                    call.raw_arguments,
                ) {
                    Ok(job) => state.calls.push(job),
                    Err(error) => cell.reject(call.ticket, error),
                }
            }
            Request::CallBatch(calls) => {
                let mut rejections = Vec::new();
                for call in calls {
                    if count_request(cell, state) {
                        rejections.push((call.ticket, Err(OVER_LIMIT.to_owned())));
                        continue;
                    }
                    match self.admit_call(
                        scope,
                        call.ticket,
                        call.name,
                        call.arguments,
                        call.raw_arguments,
                    ) {
                        Ok(job) => state.calls.push(job),
                        Err(error) => rejections.push((call.ticket, Err(error))),
                    }
                }
                if !rejections.is_empty() {
                    cell.settle_batch(rejections);
                }
            }
            Request::StoreAsync(stores) => {
                self.apply_store_async_batch(scope, cell, state, stores)?;
            }
            Request::Helper { command } => {
                let response = if count_request(cell, state) {
                    Err(OVER_LIMIT.into())
                } else {
                    self.answer_helper(scope, cell, state, seq, governor, command)
                        .await?
                };
                cell.reply_helper(response);
            }
        }
        Ok(())
    }

    async fn drain_atomic_calls(
        &mut self,
        scope: &CellScope<'_>,
        cell: &engine::Cell,
        state: &mut CellState,
        seq: &mut u64,
        governor: &mut CausalGovernor,
        start_queued: bool,
    ) -> Result<(), ProviderError> {
        if !start_queued {
            for job in state.calls.discard_queued() {
                cell.reject(job.ticket, "atomic transaction rolled back; call not sent");
            }
        }
        let mut atomic_facts = Vec::new();
        loop {
            if start_queued {
                self.start_ready_calls(scope, cell, state, seq, governor)
                    .await?;
            }
            let Some(done) = state.calls.next_finished().await else {
                break;
            };
            self.finish_call(
                scope,
                cell,
                state,
                seq,
                governor,
                done,
                None,
                Some(&mut atomic_facts),
            )
            .await?;
        }
        if !atomic_facts.is_empty() {
            self.persist_codemode_facts_unsynced_batch(atomic_facts)?;
        }
        Ok(())
    }

    async fn answer_helper(
        &mut self,
        scope: &CellScope<'_>,
        cell: &engine::Cell,
        state: &mut CellState,
        seq: &mut u64,
        governor: &mut CausalGovernor,
        command: Command,
    ) -> Result<Result<Value, String>, ProviderError> {
        Ok(match command {
            Command::Store { key, mut value } => {
                if scope.speculative {
                    return Ok(Err(
                        "store() is not available in speculative read-only cells".into(),
                    ));
                }
                redact_value(&mut value, &self.sensitive_values.0);
                let key = self.redact_sensitive(&key);
                match apply_store_incremental(
                    &mut self.codemode.values,
                    &mut self.codemode.values_key_bytes,
                    &mut self.codemode.values_bytes_estimate,
                    &key,
                    &value,
                ) {
                    Ok(()) => {
                        self.codemode.store_rev = self.codemode.store_rev.saturating_add(1);
                        self.persist_codemode_fact_unsynced(STATE_NAMESPACE, &key, value)?;
                        state.store_needs_sync = true;
                        self.codemode.store_mutated = true;
                        Ok(Value::Null)
                    }
                    Err(error) => Err(error),
                }
            }
            Command::Load { key } => {
                if scope.speculative && !self.codemode.speculative_has_store_snapshot {
                    self.codemode.speculative_aborted_on_missing_store = true;
                    return Ok(Err(
                        "load() requires full store snapshot outside speculative cell".into(),
                    ));
                }
                Ok(self
                    .codemode
                    .values
                    .get(&self.redact_sensitive(&key))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            Command::Finish { answer } => {
                if scope.speculative {
                    return Ok(Err(
                        "finish() is not available in speculative read-only cells".into(),
                    ));
                }
                if scope.mode != crate::OperatingMode::Code {
                    return Ok(Err("finish() is only available in Code mode".into()));
                }
                if answer.trim().is_empty() || answer.len() > MAX_JSON_BYTES {
                    return Ok(Err(
                        "finish() answer must contain 1-1048576 non-whitespace bytes".into(),
                    ));
                }
                let answer = self.redact_sensitive(&answer);
                self.codemode.pending_final_answer = Some(answer);
                Ok(Value::Null)
            }
            Command::ReadArtifact { args } => {
                if scope.natives.is_empty() {
                    return Ok(Err(
                        "slim.readArtifact() is only available in workspace cells".into(),
                    ));
                }
                let raw_args = args.to_string();
                match self.read_artifact_page_with_cap(&raw_args, 256 * 1024) {
                    Ok(json_text) => {
                        let mut val: Value = serde_json::from_str(&json_text)
                            .unwrap_or_else(|_| Value::String(json_text));
                        redact_value(&mut val, &self.sensitive_values.0);
                        Ok(val)
                    }
                    Err(error) => Err(self.redact_sensitive(&error)),
                }
            }
            Command::BeginAtomic => {
                if !scope.allow_mutation || scope.natives.is_empty() {
                    return Ok(Err("slim.atomic() requires a writable workspace cell".into()));
                }
                if state.atomic_tx.is_some() {
                    return Ok(Err("nested slim.atomic() transactions are not supported".into()));
                }
                state.atomic_tx = Some(AtomicTx {
                    effect_start: state.applied_effects.len(),
                    backups: Vec::new(),
                });
                Ok(Value::Null)
            }
            Command::CommitAtomic => {
                self.drain_atomic_calls(scope, cell, state, seq, governor, true)
                    .await?;
                state.atomic_tx = None;
                Ok(Value::Null)
            }
            Command::RollbackAtomic => {
                self.drain_atomic_calls(scope, cell, state, seq, governor, false)
                    .await?;
                if let Some(tx) = state.atomic_tx.take() {
                    let (rolled_back, errors) = self
                        .finish_atomic_rollback(state, tx, scope.cwd)
                        .await;
                    if errors.is_empty() {
                        Ok(json!({ "rolled_back": rolled_back }))
                    } else {
                        Ok(json!({ "rolled_back": rolled_back, "errors": errors }))
                    }
                } else {
                    Ok(json!({ "rolled_back": [] }))
                }
            }
            command => self.codemode_discovery(command, scope, cell).await,
        })
    }

    fn restore_codemode(&mut self) -> Result<(), ProviderError> {
        if self.codemode.restored {
            return Ok(());
        }
        if let Some(journal) = &self.app.run_journal {
            let mut values = self.codemode.values.clone();
            {
                let journal = lock_journal(journal)?;
                for record in journal.repo().records() {
                    if let DurableRecord::Fact { fact, .. } = record {
                        if fact.namespace == STATE_NAMESPACE {
                            let key = self.redact_sensitive(&fact.key);
                            if key.is_empty() || key.len() > 128 {
                                return Err(journal_error("store key must contain 1-128 bytes"));
                            }
                            if fact.value.is_null() {
                                values.remove(&key);
                            } else {
                                let mut value = fact.value.clone();
                                redact_value(&mut value, &self.sensitive_values.0);
                                values.insert(key, value);
                            }
                        }
                    }
                }
            }
            let mut key_bytes = HashMap::with_capacity(values.len());
            let mut restored_len = 2usize;
            for (k, v) in &values {
                let entry_len = store_entry_bytes(k, v)
                    .ok_or_else(|| {
                        journal_error(
                            "stored session values exceed 512 KiB; remove values with store(key,null)",
                        )
                    })?;
                restored_len = restored_len.saturating_add(entry_len);
                key_bytes.insert(k.clone(), entry_len);
            }
            if restored_len > MAX_STATE_BYTES + 64 {
                let exact = serde_json::to_vec(&values)
                    .map_err(journal_error)?
                    .len();
                if exact > MAX_STATE_BYTES {
                    return Err(journal_error(
                        "stored session values exceed 512 KiB; remove values with store(key,null)",
                    ));
                }
                restored_len = exact;
            }
            self.codemode.values = values;
            self.codemode.values_key_bytes = key_bytes;
            self.codemode.values_bytes_estimate = restored_len;
            self.codemode.restored = true;
        } else {
            self.codemode.restored = true;
        }
        Ok(())
    }

    #[allow(dead_code)]
    fn persist_codemode_fact(
        &self,
        namespace: &str,
        key: &str,
        value: Value,
    ) -> Result<(), ProviderError> {
        self.persist_codemode_fact_with_sync(namespace, key, value, true)
    }

    fn persist_codemode_fact_unsynced(
        &self,
        namespace: &str,
        key: &str,
        value: Value,
    ) -> Result<(), ProviderError> {
        self.persist_codemode_fact_with_sync(namespace, key, value, false)
    }

    pub(super) fn persist_codemode_facts_unsynced_batch(
        &self,
        entries: Vec<(&str, String, Value)>,
    ) -> Result<(), ProviderError> {
        if entries.is_empty() {
            return Ok(());
        }
        let Some(journal) = &self.app.run_journal else {
            return Ok(());
        };
        let has_sensitive = !self.sensitive_values.0.is_empty();
        let mut facts = Vec::with_capacity(entries.len());
        for (namespace, key, mut value) in entries {
            if has_sensitive {
                redact_value(&mut value, &self.sensitive_values.0);
            }
            let key = if has_sensitive {
                self.redact_sensitive(&key)
            } else {
                key
            };
            facts.push(DurableFact {
                namespace: namespace.into(),
                key,
                value,
            });
        }
        lock_journal(journal)?
            .record_facts_unsynced_batch(facts)
            .map_err(journal_error)
    }

    pub(super) fn flush_codemode_store_sync(&self) -> Result<(), ProviderError> {
        if let Some(journal) = &self.app.run_journal {
            super::events::journal_io(|| {
                lock_journal(journal)?
                    .sync_barrier()
                    .map_err(journal_error)
            })?;
        }
        Ok(())
    }

    fn persist_codemode_fact_with_sync(
        &self,
        namespace: &str,
        key: &str,
        mut value: Value,
        synced: bool,
    ) -> Result<(), ProviderError> {
        if let Some(journal) = &self.app.run_journal {
            redact_value(&mut value, &self.sensitive_values.0);
            let fact = DurableFact {
                namespace: namespace.into(),
                key: self.redact_sensitive(key),
                value,
            };
            let write_fact = || {
                let mut journal = lock_journal(journal)?;
                let result = if synced {
                    journal.record_fact(fact)
                } else {
                    journal.record_fact_unsynced(fact)
                };
                result.map_err(journal_error)
            };
            if synced {
                super::events::journal_io(write_fact)?;
            } else {
                write_fact()?;
            }
        }
        Ok(())
    }
}

fn joined(result: Result<engine::Output, tokio::task::JoinError>) -> engine::Output {
    result.unwrap_or_else(|error| engine::Output::failed(format!("interpreter worker: {error}")))
}

/// Waits for a stopped cell's worker, refusing what it still asks for so a
/// full request channel cannot hold it.
async fn join_worker(cell: &mut engine::Cell) -> engine::Output {
    const STOPPED: &str = "cell cancelled or deadline exceeded; call not sent";
    cell.interrupt();
    loop {
        let request = tokio::select! {
            result = &mut cell.worker => return joined(result),
            request = cell.requests.recv() => request,
        };
        match request {
            Some(Request::Call(call)) => cell.reject(call.ticket, STOPPED),
            Some(Request::CallBatch(calls)) => {
                let rejections = calls
                    .into_iter()
                    .map(|c| (c.ticket, Err(STOPPED.to_owned())))
                    .collect();
                cell.settle_batch(rejections);
            }
            Some(Request::Helper { .. }) => cell.reply_helper(Err(STOPPED.into())),
            Some(Request::StoreAsync(_) | Request::Returned) => {}
            None => return joined((&mut cell.worker).await),
        }
    }
}

fn redact_value(value: &mut Value, secrets: &[String]) {
    if !secrets.iter().any(|secret| !secret.is_empty()) {
        return;
    }
    redact_value_nonempty(value, secrets);
}

fn contains_any_secret(secrets: &[String], text: &str) -> bool {
    secrets
        .iter()
        .any(|s| !s.is_empty() && text.contains(s.as_str()))
}

fn redact_value_nonempty(value: &mut Value, secrets: &[String]) {
    match value {
        Value::String(text) => {
            if contains_any_secret(secrets, text) {
                *text = redact_values(secrets, text);
            }
        }
        Value::Array(items) => {
            for item in items {
                redact_value_nonempty(item, secrets);
            }
        }
        Value::Object(items) => {
            let mut key_needs_redaction = false;
            for (k, v) in items.iter_mut() {
                redact_value_nonempty(v, secrets);
                if !key_needs_redaction && contains_any_secret(secrets, k) {
                    key_needs_redaction = true;
                }
            }
            if key_needs_redaction {
                *items = std::mem::take(items)
                    .into_iter()
                    .map(|(key, value)| (redact_values(secrets, &key), value))
                    .collect();
            }
        }
        _ => {}
    }
}

fn store_entry_bytes(key: &str, value: &Value) -> Option<usize> {
    let key_len = calls::json_serialized_len_bounded(&Value::String(key.to_owned()), 512)?;
    let val_len = calls::json_serialized_len_bounded(value, MAX_STATE_BYTES)?;
    Some(key_len + 1 + val_len + 1)
}

fn apply_store_incremental(
    values: &mut BTreeMap<String, Value>,
    key_bytes: &mut HashMap<String, usize>,
    estimate_bytes: &mut usize,
    key: &str,
    value: &Value,
) -> Result<(), String> {
    if key.is_empty() || key.len() > 128 {
        return Err("store key must contain 1-128 bytes".into());
    }
    let old_entry_bytes = key_bytes.get(key).copied().unwrap_or(0);
    if value.is_null() {
        if values.remove(key).is_some() {
            key_bytes.remove(key);
            *estimate_bytes = estimate_bytes.saturating_sub(old_entry_bytes).max(2);
        }
        return Ok(());
    }
    let Some(new_entry_bytes) = store_entry_bytes(key, value) else {
        return Err(
            "stored session values exceed 512 KiB; remove values with store(key,null)".into(),
        );
    };
    let next_est = (*estimate_bytes)
        .max(2)
        .saturating_sub(old_entry_bytes)
        .saturating_add(new_entry_bytes);
    if next_est.saturating_add(64) > MAX_STATE_BYTES {
        let old_entry = values.insert(key.to_owned(), value.clone());
        let exact = serde_json::to_vec(values)
            .map_err(|error| error.to_string())?
            .len();
        if exact > MAX_STATE_BYTES {
            match old_entry {
                Some(prev) => {
                    values.insert(key.to_owned(), prev);
                }
                None => {
                    values.remove(key);
                }
            }
            return Err(
                "stored session values exceed 512 KiB; remove values with store(key,null)".into(),
            );
        }
        key_bytes.insert(key.to_owned(), new_entry_bytes);
        *estimate_bytes = exact;
    } else {
        values.insert(key.to_owned(), value.clone());
        key_bytes.insert(key.to_owned(), new_entry_bytes);
        *estimate_bytes = next_est;
    }
    Ok(())
}
