//! Three-stage speculative execution during SSE streaming:
//! - Stage 1 (streaming deltas): non-blocking slab pre-warm before tool
//!   arguments finish streaming.
//! - Stage 2 (call completion across all wires): speculatively dispatch
//!   read-only `read`/`list`/`search`, and allowlisted readonly
//!   `git` shell calls on `Responses`, `Anthropic`, and `Chat`/`Devin` wires.
//! - Stage 3 (`SpeculativeHazardTracker`): fail-closed tracking of mutated
//!   paths so disjoint `read`/`list` calls after clean `write`/`patch` still
//!   overlap while overlapping/ambiguous reads barrier cleanly.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::Semaphore;

use super::tool_schedule::is_serial_barrier;
use super::*;
use crate::provider::ProviderEvent;

const MAX_PREWARM_PATHS_PER_TURN: usize = 16;
const MAX_PREWARM_CONCURRENCY: usize = 4;

pub(crate) fn speculative_v2_enabled() -> bool {
    !std::env::var_os("SLIM_SPECULATIVE_V2")
        .is_some_and(|v| v == "0" || v.eq_ignore_ascii_case("false"))
}

pub(crate) enum SpeculativeOutcome {
    Native {
        fingerprint: String,
        outcome: ToolExecutionOutcome,
    },
    ReadOnlyShell {
        fingerprint: String,
        outcome: ToolExecutionOutcome,
    },
    ExternalReadOnly {
        raw_arguments: String,
        outcome: ToolExecutionOutcome,
        extra_artifacts: Vec<crate::context::ArtifactHandle>,
    },
}

pub(crate) struct SpeculativeReadEntry {
    pub(crate) fingerprint: String,
    pub(crate) revision_before: u64,
    pub(crate) fs_epoch_before: u64,
    pub(crate) git_dirty_epoch_before: u64,
    pub(crate) handle: tokio::task::JoinHandle<Option<SpeculativeOutcome>>,
}

pub(crate) struct SpeculativePreparedEntry {
    pub(crate) mode: crate::OperatingMode,
    pub(crate) cwd: PathBuf,
    pub(crate) name: String,
    pub(crate) arguments: String,
    pub(crate) revision_before: u64,
    pub(crate) prepared: Arc<PreparedToolInvocation>,
}

#[derive(Default)]
struct JsonObjectTracker {
    started: bool,
    depth: usize,
    in_string: bool,
    escaped: bool,
    closed: bool,
}

impl JsonObjectTracker {
    fn push(&mut self, fragment: &str) -> bool {
        if self.closed {
            return true;
        }
        for ch in fragment.chars() {
            if !self.started {
                if ch.is_whitespace() {
                    continue;
                }
                if ch == '{' {
                    self.started = true;
                    self.depth = 1;
                } else {
                    // Not an object literal; stop trying brace completion.
                    return false;
                }
                continue;
            }
            if self.in_string {
                if self.escaped {
                    self.escaped = false;
                } else if ch == '\\' {
                    self.escaped = true;
                } else if ch == '"' {
                    self.in_string = false;
                }
                continue;
            }
            match ch {
                '"' => self.in_string = true,
                '{' => self.depth = self.depth.saturating_add(1),
                '}' => {
                    self.depth = self.depth.saturating_sub(1);
                    if self.depth == 0 {
                        self.closed = true;
                        return true;
                    }
                }
                _ => {}
            }
        }
        self.closed
    }
}

struct StreamingCallBuffer {
    id: String,
    name: String,
    args: String,
    initial_args: Option<String>,
    scanned_offset: usize,
    dispatched: bool,
    tracker: JsonObjectTracker,
}

impl StreamingCallBuffer {
    fn new(id: String, name: String) -> Self {
        Self {
            id,
            name,
            args: String::new(),
            initial_args: None,
            scanned_offset: 0,
            dispatched: false,
            tracker: JsonObjectTracker::default(),
        }
    }
}

#[derive(Default)]
pub(super) struct SpeculativeHazardTracker {
    hard_barrier: bool,
    open_non_readonly: HashSet<String>,
    mutated_paths: Vec<PathBuf>,
    mutated_keys: HashSet<String>,
}

impl SpeculativeHazardTracker {
    pub(super) fn on_call_started(&mut self, key: &str, name: &str) {
        if !matches!(
            name,
            "read" | "list" | "search" | "history_recall" | "todo" | "artifact_read"
        ) {
            self.open_non_readonly.insert(key.to_owned());
        }
    }

    pub(super) fn record_non_readonly_complete(
        &mut self,
        key: &str,
        name: &str,
        prepared: Option<&PreparedToolInvocation>,
    ) {
        self.open_non_readonly.remove(key);
        if self.hard_barrier {
            return;
        }
        if let Some(prep) = prepared {
            if matches!(name, "write" | "patch")
                && prep.error.is_none()
                && !is_serial_barrier(prep)
                && !prep.target_paths.is_empty()
            {
                for path in &prep.target_paths {
                    self.mutated_paths.push(path.clone());
                    self.mutated_keys.insert(crate::tools::path_identity(path));
                }
                return;
            }
        }
        self.hard_barrier = true;
    }

    pub(super) fn force_barrier(&mut self) {
        self.hard_barrier = true;
    }

    pub(super) fn can_speculate(&self, name: &str, prepared: &PreparedToolInvocation) -> bool {
        if self.hard_barrier || !self.open_non_readonly.is_empty() {
            return false;
        }
        if self.mutated_paths.is_empty() {
            return true;
        }
        // Post-mutation Stage 3: only disjoint single-path `read` or non-ancestor `list`
        // may speculate ahead.
        match name {
            "read" => {
                prepared.target_paths.len() == 1
                    && !self
                        .mutated_keys
                        .contains(&crate::tools::path_identity(&prepared.target_paths[0]))
            }
            "list" => {
                if prepared.target_paths.len() != 1 {
                    return false;
                }
                let list_root = &prepared.target_paths[0];
                !self
                    .mutated_paths
                    .iter()
                    .any(|mutated| mutated.starts_with(list_root) || list_root.starts_with(mutated))
            }
            _ => false,
        }
    }
}

pub(crate) struct StreamSpeculatorConfig {
    pub(crate) mode: crate::OperatingMode,
    pub(crate) cwd: PathBuf,
    pub(crate) canonical_workspace: Option<PathBuf>,
    pub(crate) max_read_calls: usize,
    pub(crate) tools: ToolRegistry,
    pub(crate) mcp: Option<Arc<super::McpManager>>,
    pub(crate) artifact_store: Option<crate::context::ArtifactStore>,
    pub(crate) accepts_tool_result_images: bool,
    pub(crate) known_artifact_ids: Arc<HashSet<String>>,
    pub(crate) subagents: Option<super::SubagentRegistry>,
    pub(crate) session_history_archive: Option<PathBuf>,
    pub(crate) spec_cancel: CancellationToken,
    pub(crate) run_cancel: Option<CancellationToken>,
    pub(crate) sensitive_values: Vec<String>,
}

pub(crate) struct StreamSpeculator {
    cfg: StreamSpeculatorConfig,
    prewarm_sem: Arc<Semaphore>,
    warmed_paths: HashSet<String>,
    anthropic_blocks: HashMap<u32, StreamingCallBuffer>,
    /// Tracks the just-opened Anthropic `tool_use` block so its paired
    /// `ProviderEvent::ToolCall` from `content_block_start` does not trip the
    /// legacy `force_barrier()`.
    last_anthropic_start: Option<(u32, String)>,
    chat_slots: HashMap<u32, StreamingCallBuffer>,
    /// Maps tool-call ids to distinct synthetic slots when a Chat/Connect wire
    /// omits `index` (`index: None`), preventing parallel calls from colliding.
    chat_id_to_slot: HashMap<String, u32>,
    next_synthetic_chat_slot: u32,
    active_chat_index: Option<u32>,
    hazards: SpeculativeHazardTracker,
    dispatched_ids: HashSet<String>,
    dispatched: Vec<(String, SpeculativeReadEntry)>,
    prepared_calls: Vec<(String, SpeculativePreparedEntry)>,
    prewarm_handles: Vec<tokio::task::JoinHandle<()>>,
    aborted_by_secret: bool,
}

impl StreamSpeculator {
    pub(super) fn new(cfg: StreamSpeculatorConfig) -> Self {
        Self {
            cfg,
            prewarm_sem: Arc::new(Semaphore::new(MAX_PREWARM_CONCURRENCY)),
            warmed_paths: HashSet::new(),
            anthropic_blocks: HashMap::new(),
            last_anthropic_start: None,
            chat_slots: HashMap::new(),
            chat_id_to_slot: HashMap::new(),
            next_synthetic_chat_slot: 10_000,
            active_chat_index: None,
            hazards: SpeculativeHazardTracker::default(),
            dispatched_ids: HashSet::new(),
            dispatched: Vec::new(),
            prepared_calls: Vec::new(),
            prewarm_handles: Vec::new(),
            aborted_by_secret: false,
        }
    }

    fn is_readonly_direct_mcp(&self, name: &str) -> bool {
        super::native_mcp_direct::is_direct_mcp_call(name)
            && self
                .cfg
                .mcp
                .as_ref()
                .is_some_and(|manager| manager.is_direct_tool_read_only(name))
    }

    pub(super) fn take_prepared(&mut self) -> Vec<(String, SpeculativePreparedEntry)> {
        if self.aborted_by_secret {
            self.prepared_calls.clear();
            return Vec::new();
        }
        std::mem::take(&mut self.prepared_calls)
    }

    pub(super) fn on_event(&mut self, event: &ProviderEvent) {
        if self.aborted_by_secret
            || self
                .cfg
                .run_cancel
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
        {
            return;
        }
        match event {
            // Wire::Responses complete tool call
            ProviderEvent::ToolCallComplete {
                index,
                id,
                name,
                arguments,
            } => {
                let slot_idx = if self.chat_slots.contains_key(index) {
                    Some(*index)
                } else if !id.is_empty() {
                    self.chat_id_to_slot.get(id).copied()
                } else {
                    None
                };
                if let Some(slot_idx) = slot_idx {
                    self.chat_slots.remove(&slot_idx);
                    self.hazards
                        .open_non_readonly
                        .remove(&format!("c:{slot_idx}"));
                    if self.active_chat_index == Some(slot_idx) {
                        self.active_chat_index = None;
                    }
                } else {
                    self.hazards.open_non_readonly.remove(&format!("c:{index}"));
                }
                if !id.is_empty() && self.dispatched_ids.contains(id) {
                    return;
                }
                self.dispatch_complete_call(id, name, arguments);
            }
            // Wire::Anthropic streaming tool call
            ProviderEvent::ToolCallStart { index, id, name } => {
                if !self.is_readonly_direct_mcp(name) {
                    self.hazards.on_call_started(&format!("a:{index}"), name);
                }
                self.anthropic_blocks
                    .insert(*index, StreamingCallBuffer::new(id.clone(), name.clone()));
                self.last_anthropic_start = Some((*index, name.clone()));
            }
            ProviderEvent::ToolCallInputDelta {
                index,
                partial_json,
            } => {
                self.last_anthropic_start = None;
                let closed = {
                    let Some(buf) = self.anthropic_blocks.get_mut(index) else {
                        return;
                    };
                    buf.args.push_str(partial_json);
                    buf.tracker.push(partial_json)
                };
                self.scan_buffer_for_prewarm_anthropic(*index);
                if closed {
                    if let Some(buf) = self.anthropic_blocks.get_mut(index) {
                        if !buf.dispatched && !buf.id.is_empty() && !buf.name.is_empty() {
                            buf.dispatched = true;
                            let id = buf.id.clone();
                            let name = buf.name.clone();
                            let args = buf.args.clone();
                            self.hazards.open_non_readonly.remove(&format!("a:{index}"));
                            self.dispatch_complete_call(&id, &name, &args);
                        }
                    }
                }
            }
            ProviderEvent::ContentBlockStop { index } => {
                if self
                    .last_anthropic_start
                    .as_ref()
                    .is_some_and(|(start_idx, _)| start_idx == index)
                {
                    self.last_anthropic_start = None;
                }
                if let Some(mut buf) = self.anthropic_blocks.remove(index) {
                    if !buf.dispatched && !buf.id.is_empty() && !buf.name.is_empty() {
                        buf.dispatched = true;
                        let args = if !buf.args.trim().is_empty() {
                            buf.args.as_str()
                        } else if let Some(initial) = buf.initial_args.as_deref() {
                            initial
                        } else {
                            "{}"
                        };
                        self.hazards.open_non_readonly.remove(&format!("a:{index}"));
                        self.dispatch_complete_call(&buf.id, &buf.name, args);
                    }
                }
            }
            // Wire::Chat / Devin streaming tool call deltas
            ProviderEvent::ToolCallDelta {
                index,
                id,
                name,
                arguments,
            } => {
                self.last_anthropic_start = None;
                let effective_index = match index {
                    Some(idx) => *idx,
                    None => {
                        if let Some(id_val) = id.as_deref().filter(|s| !s.is_empty()) {
                            if let Some(&mapped) = self.chat_id_to_slot.get(id_val) {
                                mapped
                            } else {
                                let slot = self.next_synthetic_chat_slot;
                                self.next_synthetic_chat_slot =
                                    self.next_synthetic_chat_slot.saturating_add(1);
                                self.chat_id_to_slot.insert(id_val.to_owned(), slot);
                                slot
                            }
                        } else {
                            self.active_chat_index.unwrap_or(0)
                        }
                    }
                };
                if self
                    .active_chat_index
                    .is_some_and(|prev| prev != effective_index)
                {
                    if let Some(prev_idx) = self.active_chat_index {
                        self.flush_chat_slot(prev_idx);
                    }
                }
                self.active_chat_index = Some(effective_index);
                let closed = {
                    let slot = self.chat_slots.entry(effective_index).or_insert_with(|| {
                        StreamingCallBuffer::new(String::new(), String::new())
                    });
                    if let Some(id_val) = id.as_deref().filter(|s| !s.is_empty()) {
                        slot.id = id_val.to_owned();
                    }
                    if let Some(name_val) = name.as_deref().filter(|s| !s.is_empty()) {
                        slot.name = name_val.to_owned();
                        if !super::native_mcp_direct::is_direct_mcp_call(name_val)
                            || !self.cfg.mcp.as_ref().is_some_and(|manager| {
                                manager.is_direct_tool_read_only(name_val)
                            })
                        {
                            self.hazards
                                .on_call_started(&format!("c:{effective_index}"), name_val);
                        }
                    }
                    if !arguments.is_empty() {
                        slot.args.push_str(arguments);
                        slot.tracker.push(arguments)
                    } else {
                        false
                    }
                };
                if !arguments.is_empty() {
                    self.scan_buffer_for_prewarm_chat(effective_index);
                    if closed {
                        self.flush_chat_slot(effective_index);
                    }
                }
            }
            ProviderEvent::ToolCall { name, arguments } => {
                if contains_sensitive(&self.cfg.sensitive_values, name)
                    || super::stream_normalizer::sensitive_tool_arguments(
                        arguments,
                        &self.cfg.sensitive_values,
                    )
                {
                    self.aborted_by_secret = true;
                    self.cfg.spec_cancel.cancel();
                } else if let Some((start_idx, start_name)) = self.last_anthropic_start.take() {
                    if start_name == *name {
                        if let Some(buf) = self.anthropic_blocks.get_mut(&start_idx) {
                            let trimmed = arguments.trim();
                            if !trimmed.is_empty() && trimmed != "{}" {
                                buf.initial_args = Some(arguments.clone());
                            }
                            return;
                        }
                    }
                    self.hazards.force_barrier();
                } else {
                    self.hazards.force_barrier();
                }
            }
            ProviderEvent::Stopped { .. } => {
                let remaining_chat: Vec<u32> = self.chat_slots.keys().copied().collect();
                for idx in remaining_chat {
                    self.flush_chat_slot(idx);
                }
            }
            _ => {}
        }
    }

    pub(super) fn finish(
        self,
        stream_ok: bool,
    ) -> (
        Vec<(String, SpeculativeReadEntry)>,
        Vec<tokio::task::JoinHandle<()>>,
    ) {
        if !stream_ok || self.aborted_by_secret {
            self.cfg.spec_cancel.cancel();
            for (_, entry) in self.dispatched {
                entry.handle.abort();
            }
            for h in self.prewarm_handles {
                h.abort();
            }
            return (Vec::new(), Vec::new());
        }
        (self.dispatched, self.prewarm_handles)
    }

    fn flush_chat_slot(&mut self, index: u32) {
        let Some(slot) = self.chat_slots.get_mut(&index) else {
            return;
        };
        if slot.dispatched || slot.id.is_empty() || slot.name.is_empty() {
            return;
        }
        let candidate = if slot.args.trim().is_empty() {
            "{}".to_owned()
        } else {
            slot.args.clone()
        };
        if matches!(
            super::tool_arguments::object_arguments(&candidate).1,
            super::tool_arguments::ArgumentShape::Object
        ) {
            slot.dispatched = true;
            let id = slot.id.clone();
            let name = slot.name.clone();
            self.hazards.open_non_readonly.remove(&format!("c:{index}"));
            self.dispatch_complete_call(&id, &name, &candidate);
        }
    }

    fn scan_buffer_for_prewarm_anthropic(&mut self, index: u32) {
        let paths = {
            let Some(buf) = self.anthropic_blocks.get_mut(&index) else {
                return;
            };
            extract_paths_from_buffer(buf)
        };
        self.enqueue_path_prewarms(&paths);
    }

    fn scan_buffer_for_prewarm_chat(&mut self, index: u32) {
        let paths = {
            let Some(buf) = self.chat_slots.get_mut(&index) else {
                return;
            };
            extract_paths_from_buffer(buf)
        };
        self.enqueue_path_prewarms(&paths);
    }

    fn enqueue_path_prewarms(&mut self, raw_paths: &[String]) {
        if raw_paths.is_empty() {
            return;
        }
        let Some(canon_ws) = self.cfg.canonical_workspace.as_ref() else {
            return;
        };
        for raw in raw_paths {
            if self.warmed_paths.len() >= MAX_PREWARM_PATHS_PER_TURN {
                break;
            }
            if contains_sensitive(&self.cfg.sensitive_values, raw) {
                self.aborted_by_secret = true;
                self.cfg.spec_cancel.cancel();
                return;
            }
            if !self.warmed_paths.insert(raw.clone()) {
                continue;
            }
            if let Some(daemon) = crate::project_index::existing_for_workspace(&canon_ws) {
                let candidate = canon_ws.join(&raw);
                if daemon.peek_file_cached(&candidate).is_some() {
                    continue;
                }
            }
            let canon_ws_clone = canon_ws.clone();
            let raw_clone = raw.clone();
            let sem = Arc::clone(&self.prewarm_sem);
            let cancel = self.cfg.spec_cancel.clone();
            let handle = tokio::spawn(async move {
                let Ok(_permit) = sem.acquire_owned().await else {
                    return;
                };
                if cancel.is_cancelled() {
                    return;
                }
                let _ = tokio::task::spawn_blocking(move || {
                    let abs =
                        crate::tools::resolve_workspace_path_from_root(&canon_ws_clone, &raw_clone)
                        .ok()?;
                    if let Some(daemon) = crate::project_index::existing_for_path(&abs) {
                        let _ = daemon.read_file_cached(&abs);
                    }
                    Some(abs)
                })
                        .await;
            });
            self.prewarm_handles.push(handle);
        }
    }

    fn dispatch_complete_call(&mut self, id: &str, name: &str, arguments: &str) {
        if id.is_empty() || name.is_empty() {
            self.hazards.force_barrier();
            return;
        }
        if contains_sensitive(&self.cfg.sensitive_values, name)
            || super::stream_normalizer::sensitive_tool_arguments(
                arguments,
                &self.cfg.sensitive_values,
            )
        {
            self.aborted_by_secret = true;
            self.cfg.spec_cancel.cancel();
            return;
        }
        if !self.dispatched_ids.insert(id.to_owned()) {
            return;
        }
        if name == "todo" {
            return;
        }
        if matches!(name, "artifact_read" | "history_recall") {
            if self.dispatched.len() >= self.cfg.max_read_calls
                || self.hazards.hard_barrier
                || !self.hazards.open_non_readonly.is_empty()
            {
                return;
            }
            let revision_before = self.cfg.tools.workspace_revision();
            let tools_clone = self.cfg.tools.clone();
            let raw_args = arguments.to_owned();
            let spec_cancel = self.cfg.spec_cancel.clone();
            let run_cancel = self.cfg.run_cancel.clone();
            let handle = if name == "artifact_read" {
                let Some(store) = self.cfg.artifact_store.clone() else {
                    return;
                };
                let accepts_images = self.cfg.accepts_tool_result_images;
                let known_ids = Arc::clone(&self.cfg.known_artifact_ids);
                let subagents = self.cfg.subagents.clone();
                spawn_speculative_read(run_cancel, spec_cancel, move || {
                    let started_at = Instant::now();
                    let outcome = match super::native_artifact::read_artifact_standalone(
                        Some(&store),
                        accepts_images,
                        &known_ids,
                        subagents.as_ref(),
                        &raw_args,
                        16 * 1024,
                    ) {
                        Ok((output, media)) => ToolExecutionOutcome {
                            result: ToolResult {
                                name: "artifact_read".to_owned(),
                                success: true,
                                output,
                                artifact: None,
                                media,
                            },
                            receipt: ToolExecutionReceipt::unobserved(
                                revision_before,
                                tools_clone.workspace_revision(),
                                u64::try_from(started_at.elapsed().as_micros()).unwrap_or(u64::MAX),
                            ),
                        },
                        Err(_) => return None,
                    };
                    Some(SpeculativeOutcome::ExternalReadOnly {
                        raw_arguments: raw_args,
                        outcome,
                        extra_artifacts: Vec::new(),
                    })
                })
            } else {
                let Some(archive) = self.cfg.session_history_archive.clone() else {
                    return;
                };
                spawn_speculative_read(run_cancel, spec_cancel, move || {
                    let started_at = Instant::now();
                    let outcome = match super::native_history::run_history_recall_from_archive(
                        Some(archive.as_path()),
                        &raw_args,
                    ) {
                        Ok(output) => ToolExecutionOutcome {
                            result: ToolResult::ok("history_recall", output),
                            receipt: ToolExecutionReceipt::unobserved(
                                revision_before,
                                tools_clone.workspace_revision(),
                                u64::try_from(started_at.elapsed().as_micros()).unwrap_or(u64::MAX),
                            ),
                        },
                        Err(_) => return None,
                    };
                    Some(SpeculativeOutcome::ExternalReadOnly {
                        raw_arguments: raw_args,
                        outcome,
                        extra_artifacts: Vec::new(),
                    })
                })
            };
            self.dispatched.push((
                id.to_owned(),
                SpeculativeReadEntry {
                    fingerprint: String::new(),
                    revision_before,
                    fs_epoch_before: 0,
                    git_dirty_epoch_before: 0,
                    handle,
                },
            ));
            return;
        }
        if self.is_readonly_direct_mcp(name) {
            if self.dispatched.len() >= self.cfg.max_read_calls
                || self.hazards.hard_barrier
                || !self.hazards.open_non_readonly.is_empty()
                || !self.hazards.mutated_paths.is_empty()
            {
                return;
            }
            let revision_before = self.cfg.tools.workspace_revision();
            let fs_epoch_before = self
                .cfg
                .canonical_workspace
                .as_ref()
                .and_then(|root| crate::project_index::existing_for_workspace(root))
                .map_or(0, |d| d.fs_epoch());
            let tools_clone = self.cfg.tools.clone();
            let mcp = self.cfg.mcp.clone();
            let store = self.cfg.artifact_store.clone();
            let secrets = self.cfg.sensitive_values.clone();
            let accepts_images = self.cfg.accepts_tool_result_images;
            let name_owned = name.to_owned();
            let raw_args = arguments.to_owned();
            let spec_cancel = self.cfg.spec_cancel.clone();
            let run_cancel = self.cfg.run_cancel.clone();
            let handle = tokio::spawn(async move {
                if run_cancel
                    .as_ref()
                    .is_some_and(CancellationToken::is_cancelled)
                    || spec_cancel.is_cancelled()
                {
                    return None;
                }
                let started_at = Instant::now();
                let cancellation = spec_cancel.mcp_cancellation();
                let render_env = super::native_mcp::render::RenderEnv {
                    store: store.as_ref(),
                    secrets: &secrets,
                    accepts_tool_result_images: accepts_images,
                };
                let (result, extra_artifacts) = super::native_mcp_direct::run_mcp_route(
                    mcp,
                    &name_owned,
                    &raw_args,
                    cancellation,
                    None,
                    &render_env,
                )
                .await;
                if !result.success || spec_cancel.is_cancelled() {
                    return None;
                }
                Some(SpeculativeOutcome::ExternalReadOnly {
                    raw_arguments: raw_args,
                    outcome: ToolExecutionOutcome {
                        result,
                        receipt: ToolExecutionReceipt::unobserved(
                            revision_before,
                            tools_clone.workspace_revision(),
                            u64::try_from(started_at.elapsed().as_micros()).unwrap_or(u64::MAX),
                        ),
                    },
                    extra_artifacts,
                })
            });
            self.dispatched.push((
                id.to_owned(),
                SpeculativeReadEntry {
                    fingerprint: String::new(),
                    revision_before,
                    fs_epoch_before,
                    git_dirty_epoch_before: 0,
                    handle,
                },
            ));
            return;
        }

        let is_shell_ro = name == "shell"
            && self.cfg.mode.allows_mutation()
            && is_allowlisted_readonly_shell(arguments);
        let is_native_ro = matches!(name, "read" | "list" | "search");
        if !is_native_ro && !is_shell_ro {
            if matches!(name, "write" | "patch") && !self.hazards.hard_barrier {
                let revision_before = self.cfg.tools.workspace_revision();
                let prepared = Arc::new(self.cfg.tools.prepare_invocation(
                    self.cfg.mode,
                    &self.cfg.cwd,
                    name,
                    arguments,
                ));
                self.hazards
                    .record_non_readonly_complete(id, name, Some(&prepared));
                self.prepared_calls.push((
                    id.to_owned(),
                    SpeculativePreparedEntry {
                        mode: self.cfg.mode,
                        cwd: self.cfg.cwd.clone(),
                        name: name.to_owned(),
                        arguments: arguments.to_owned(),
                        revision_before,
                        prepared,
                    },
                ));
            } else {
                self.hazards.record_non_readonly_complete(id, name, None);
            }
            return;
        }

        if self.dispatched.len() >= self.cfg.max_read_calls
            || self.hazards.hard_barrier
            || !self.hazards.open_non_readonly.is_empty()
            || (!self.hazards.mutated_paths.is_empty() && !matches!(name, "read" | "list"))
        {
            return;
        }

        let revision_before = self.cfg.tools.workspace_revision();
        let (fs_epoch_before, git_dirty_epoch_before) = self
            .cfg
            .canonical_workspace
            .as_ref()
            .and_then(|root| crate::project_index::existing_for_workspace(root))
            .map_or((0, 0), |d| (d.fs_epoch(), d.git_dirty_epoch()));

        // Offload invocation preparation off the async SSE thread for calls that
        // do not require synchronous Stage-3 path checks (`read`/`list`).
        if !matches!(name, "read" | "list") {
            let tools_clone = self.cfg.tools.clone();
            let mode = self.cfg.mode;
            let cwd = self.cfg.cwd.clone();
            let name_owned = name.to_owned();
            let args_owned = arguments.to_owned();
            let spec_cancel = self.cfg.spec_cancel.clone();
            let run_cancel = self.cfg.run_cancel.clone();
            let is_shell = is_shell_ro;
            let handle = spawn_speculative_read(run_cancel, spec_cancel.clone(), move || {
                let prepared = tools_clone.prepare_invocation(mode, cwd, &name_owned, &args_owned);
                execute_speculative_prepared(&tools_clone, &prepared, &spec_cancel, is_shell)
            });
            self.dispatched.push((
                id.to_owned(),
                SpeculativeReadEntry {
                    fingerprint: String::new(),
                    revision_before,
                    fs_epoch_before,
                    git_dirty_epoch_before,
                    handle,
                },
            ));
            return;
        }

        let prepared = Arc::new(self.cfg.tools.prepare_invocation(
            self.cfg.mode,
            &self.cfg.cwd,
            name,
            arguments,
        ));
        self.prepared_calls.push((
            id.to_owned(),
            SpeculativePreparedEntry {
                mode: self.cfg.mode,
                cwd: self.cfg.cwd.clone(),
                name: name.to_owned(),
                arguments: arguments.to_owned(),
                revision_before,
                prepared: Arc::clone(&prepared),
            },
        ));
        if prepared.error.is_some() || !self.hazards.can_speculate(name, &prepared) {
            return;
        }

        let fingerprint = prepared.canonical_fingerprint.clone();

        let tools_clone = self.cfg.tools.clone();
        let spec_cancel = self.cfg.spec_cancel.clone();
        let run_cancel = self.cfg.run_cancel.clone();
        let handle = spawn_speculative_read(run_cancel, spec_cancel.clone(), move || {
            execute_speculative_prepared(&tools_clone, &prepared, &spec_cancel, false)
        });
        self.dispatched.push((
            id.to_owned(),
            SpeculativeReadEntry {
                fingerprint,
                revision_before,
                fs_epoch_before,
                git_dirty_epoch_before,
                handle,
            },
        ));
    }
}

fn spawn_speculative_read(
    run_cancel: Option<CancellationToken>,
    spec_cancel: CancellationToken,
    run: impl FnOnce() -> Option<SpeculativeOutcome> + Send + 'static,
) -> tokio::task::JoinHandle<Option<SpeculativeOutcome>> {
    tokio::task::spawn_blocking(move || {
        if run_cancel
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
            || spec_cancel.is_cancelled()
        {
            return None;
        }
        let _native_work = run_cancel
            .as_ref()
            .map(CancellationToken::track_native_work);
        run()
    })
}

fn execute_speculative_prepared(
    tools: &ToolRegistry,
    prepared: &crate::tools::PreparedToolInvocation,
    spec_cancel: &CancellationToken,
    is_shell: bool,
) -> Option<SpeculativeOutcome> {
    if prepared.error.is_some() {
        return None;
    }
    if !is_shell
        && !prepared
            .spec
            .is_some_and(|spec| spec.effect_class == ToolEffectClass::SnapshotRead)
    {
        return None;
    }
    let fingerprint = prepared.canonical_fingerprint.clone();
    let outcome =
        tools.execute_prepared_with_cancellation_and_progress(prepared, Some(spec_cancel), |_| {});
    Some(if is_shell {
        SpeculativeOutcome::ReadOnlyShell {
            fingerprint,
            outcome,
        }
    } else {
        SpeculativeOutcome::Native {
            fingerprint,
            outcome,
        }
    })
}

fn contains_sensitive(secrets: &[String], text: &str) -> bool {
    !secrets.is_empty() && super::redaction::redact_values(secrets, text) != text
}

fn extract_paths_from_buffer(buf: &mut StreamingCallBuffer) -> Vec<String> {
    let mut paths = Vec::new();
    let bytes = buf.args.as_bytes();
    let mut cursor = buf.scanned_offset.min(bytes.len());

    while let Some(rel_pos) = buf.args[cursor..].find("\"path\"") {
        let key_pos = cursor + rel_pos;
        let mut p = key_pos + "\"path\"".len();
        while p < bytes.len() && bytes[p].is_ascii_whitespace() {
            p += 1;
        }
        if bytes.get(p) != Some(&b':') {
            cursor = p;
            continue;
        }
        p += 1;
        while p < bytes.len() && bytes[p].is_ascii_whitespace() {
            p += 1;
        }
        if bytes.get(p) != Some(&b'"') {
            cursor = key_pos;
            break;
        }
        let open_quote = p;
        p += 1;
        let mut closed_quote = None;
        while p < bytes.len() {
            if bytes[p] == b'\\' {
                p = p.saturating_add(2);
                continue;
            }
            if bytes[p] == b'"' {
                closed_quote = Some(p);
                break;
            }
            p += 1;
        }
        let Some(end_quote) = closed_quote else {
            // Incomplete JSON string: retry cleanly on next delta.
            cursor = key_pos;
            break;
        };
        if let Ok(decoded) = serde_json::from_str::<String>(&buf.args[open_quote..=end_quote]) {
            if !decoded.trim().is_empty() {
                paths.push(decoded);
            }
        }
        cursor = end_quote + 1;
    }

    if cursor == buf.scanned_offset && !buf.args[cursor..].contains("\"path\"") {
        buf.scanned_offset = buf
            .args
            .floor_char_boundary(buf.args.len().saturating_sub(7));
    } else {
        buf.scanned_offset = cursor;
    }
    paths
}

pub(crate) fn is_strictly_readonly_codemode_program(_code: &str) -> bool {
    false
}

pub(crate) fn is_allowlisted_readonly_shell(args_json: &str) -> bool {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(args_json) else {
        return false;
    };
    is_allowlisted_readonly_shell_inner(&val)
}

/// Strictly fail-closed classifier for already-prepared `shell` invocations.
/// Mirrors `is_allowlisted_readonly_shell_value` without re-parsing JSON.
pub(crate) fn is_allowlisted_readonly_shell_prepared(
    prepared: &crate::tools::PreparedToolInvocation,
) -> bool {
    if prepared.name != "shell" || prepared.error.is_some() {
        return false;
    }
    let crate::tools::PreparedToolArguments::Shell {
        command,
        args,
        yield_ms,
        stdin,
        ..
    } = &prepared.arguments
    else {
        return false;
    };
    if *stdin || *yield_ms != crate::tools::DEFAULT_SHELL_YIELD_MS {
        return false;
    }
    is_allowlisted_readonly_shell_parts(command, args.as_deref())
}

fn is_allowlisted_readonly_shell_inner(val: &Value) -> bool {
    let Some(obj) = val.as_object() else {
        return false;
    };
    if obj.get("background").and_then(Value::as_bool) == Some(true)
        || obj.contains_key("yield_ms")
        || obj.contains_key("stdin")
    {
        return false;
    }
    let Some(command) = obj.get("command").and_then(Value::as_str) else {
        return false;
    };
    let args_vec: Option<Vec<String>> =
        if let Some(args) = obj.get("args").and_then(Value::as_array) {
        let mut collected = Vec::with_capacity(args.len());
        for a in args {
            let Some(s) = a.as_str() else {
                return false;
            };
            collected.push(s.to_owned());
        }
        Some(collected)
    } else if obj.get("args").is_some_and(|a| !a.is_null()) {
        return false;
    } else {
        None
    };
    is_allowlisted_readonly_shell_parts_with_echo(command, args_vec.as_deref(), false)
}

fn is_allowlisted_readonly_shell_parts(
    command: &str,
    explicit_args: Option<&[String]>,
) -> bool {
    is_allowlisted_readonly_shell_parts_with_echo(command, explicit_args, false)
}

fn is_allowlisted_readonly_shell_parts_with_echo(
    command: &str,
    explicit_args: Option<&[String]>,
    allow_echo: bool,
) -> bool {
    let trimmed = command.trim();
    let has_shell_meta = |s: &str| {
        s.chars().any(|c| {
            matches!(
                c,
                '&' | '|'
                    | ';'
                    | '>'
                    | '<'
                    | '`'
                    | '$'
                    | '('
                    | ')'
                    | '{'
                    | '}'
                    | '\''
                    | '"'
                    | '\\'
                    | '\n'
                    | '\r'
                    | '*'
                    | '?'
            )
        })
    };
    let (program, tokens): (&str, Vec<&str>) = if let Some(args) = explicit_args {
        if trimmed.contains(char::is_whitespace) {
            return false;
        }
        (trimmed, args.iter().map(String::as_str).collect())
    } else if has_shell_meta(trimmed) {
        return false;
    } else {
        let mut parts = trimmed.split_whitespace();
        let Some(prog) = parts.next() else {
            return false;
        };
        (prog, parts.collect())
    };

    if program == "git" {
        let Some(&subcmd) = tokens.first() else {
            return false;
        };
        if !matches!(
            subcmd,
            "status" | "diff" | "log" | "show" | "branch" | "rev-parse"
        ) {
            return false;
        }
        for &arg in &tokens[1..] {
            if arg == "-c"
                || arg == "-C"
                || arg == "-o"
                || arg.starts_with("--git-dir")
                || arg.starts_with("--work-tree")
                || arg.starts_with("--exec-path")
                || arg.starts_with("--output")
                || arg.starts_with("-c=")
            {
                return false;
            }
        }
        if subcmd == "branch" {
            for &arg in &tokens[1..] {
                if !matches!(
                    arg,
                    "--list"
                        | "--show-current"
                        | "-a"
                        | "--all"
                        | "-r"
                        | "--remotes"
                        | "-v"
                        | "-vv"
                ) {
                    return false;
                }
            }
        }
        return true;
    }

    match program {
        "pwd" | "which" | "wc" | "ls" | "head" | "stat" | "cat" => true,
        "echo" => allow_echo,
        "tail" => !tokens.iter().any(|a| {
            *a == "-f"
                || *a == "-F"
                || *a == "--follow"
                || a.starts_with("--follow=")
                || (a.starts_with('-')
                    && !a.starts_with("--")
                    && a[1..].bytes().any(|b| b == b'f' || b == b'F'))
        }),
        "rg" => !tokens
            .iter()
            .any(|a| *a == "--pre" || a.starts_with("--pre=")),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ProviderEvent;
    use crate::runtime::temp_root::TempRoot;

    fn make_cfg(root: &Path, mode: crate::OperatingMode) -> StreamSpeculatorConfig {
        StreamSpeculatorConfig {
            mode,
            cwd: root.to_path_buf(),
            canonical_workspace: std::fs::canonicalize(root).ok(),
            max_read_calls: 16,
            tools: ToolRegistry::default(),
            mcp: None,
            artifact_store: None,
            accepts_tool_result_images: false,
            known_artifact_ids: Arc::new(HashSet::new()),
            subagents: None,
            session_history_archive: None,
            spec_cancel: CancellationToken::new(),
            run_cancel: None,
            sensitive_values: vec!["TOP_SECRET_CRED".to_owned()],
        }
    }

    #[tokio::test]
    async fn speculates_artifact_read_during_sse_streaming() {
        let root = TempRoot::new("spec-artifact-read");
        let store = crate::context::ArtifactStore::new(root.join("artifacts")).unwrap();
        let handle = store.put("test-log", b"line1\nline2\nline3\n").unwrap();
        let mut known = HashSet::new();
        known.insert(handle.id.clone());
        let mut cfg = make_cfg(&root, crate::OperatingMode::Auto);
        cfg.artifact_store = Some(store);
        cfg.known_artifact_ids = Arc::new(known);
        let mut spec = StreamSpeculator::new(cfg);
        let args = serde_json::json!({"id": handle.id}).to_string();
        spec.on_event(&ProviderEvent::ToolCallComplete {
            index: 0,
            id: "call_art_1".into(),
            name: "artifact_read".into(),
            arguments: args.clone(),
        });
        let (dispatched, _) = spec.finish(true);
        assert_eq!(dispatched.len(), 1);
        let (id, entry) = dispatched.into_iter().next().unwrap();
        assert_eq!(id, "call_art_1");
        let outcome = entry.handle.await.unwrap().expect("speculative artifact_read");
        match outcome {
            SpeculativeOutcome::ExternalReadOnly {
                raw_arguments,
                outcome,
                ..
            } => {
                assert_eq!(raw_arguments, args);
                assert!(outcome.result.success);
                assert!(outcome.result.output.contains("line2"));
            }
            _ => panic!("expected ExternalReadOnly outcome"),
        }
    }

    #[test]
    fn incremental_json_path_extractor_handles_split_fragments_and_patch_files() {
        let mut buf = StreamingCallBuffer::new("c1".into(), "patch".into());
        assert_eq!(extract_paths_from_buffer(&mut buf), Vec::<String>::new());

        buf.args.push_str(r#"{"files":[{"pa"#);
        assert_eq!(extract_paths_from_buffer(&mut buf), Vec::<String>::new());

        buf.args.push_str(r#"th":"src/al"#);
        assert_eq!(extract_paths_from_buffer(&mut buf), Vec::<String>::new());

        buf.args
            .push_str(r#"pha.rs","edits":[]},{"path":"src/beta.rs"#);
        assert_eq!(
            extract_paths_from_buffer(&mut buf),
            vec!["src/alpha.rs".to_owned()]
        );

        buf.args.push_str(r#"","edits":[]}]}"#);
        assert_eq!(
            extract_paths_from_buffer(&mut buf),
            vec!["src/beta.rs".to_owned()]
        );
    }

    #[test]
    fn path_extractor_survives_multibyte_text_at_its_resume_offsets() {
        // The scan resumes 7 bytes before the end of what arrived: that offset
        // must never land inside a character.
        let mut buf = StreamingCallBuffer::new("c1".into(), "mcp".into());
        buf.args.push_str(r#"{"value":"descriç123456"#);
        assert_eq!(extract_paths_from_buffer(&mut buf), Vec::<String>::new());
        buf.args.push_str(r#"","path":"src/a.rs"}"#);
        assert_eq!(
            extract_paths_from_buffer(&mut buf),
            vec!["src/a.rs".to_owned()]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn multiwire_completion_and_stage3_hazard_tracker_work() {
        let root = TempRoot::new("spec-v2-multiwire");
        std::fs::write(root.join("a.txt"), "AAA\n").unwrap();
        std::fs::write(root.join("b.txt"), "BBB\n").unwrap();
        std::fs::write(root.join("c.txt"), "CCC\n").unwrap();

        let mut spec = StreamSpeculator::new(make_cfg(&root, crate::OperatingMode::Auto));

        // 1) Anthropic wire: patch a.txt completes cleanly (Stage 3 tracks mutated path `a.txt`).
        spec.on_event(&ProviderEvent::ToolCallStart {
            index: 0,
            id: "call_patch".into(),
            name: "patch".into(),
        });
        spec.on_event(&ProviderEvent::ToolCallInputDelta {
            index: 0,
            partial_json: r#"{"path":"a.txt","edits":[{"expected":"AAA","replacement":"AAA2"}]}"#
                .into(),
        });
        spec.on_event(&ProviderEvent::ContentBlockStop { index: 0 });

        // 2) Chat wire: disjoint read b.txt closes brace cleanly -> DISPATCHED!
        spec.on_event(&ProviderEvent::ToolCallDelta {
            index: Some(1),
            id: Some("call_read_b".into()),
            name: Some("read".into()),
            arguments: r#"{"path":"b.txt"}"#.into(),
        });

        // 3) Responses wire: overlapping read a.txt -> MUST BE BLOCKED by Stage 3!
        spec.on_event(&ProviderEvent::ToolCallComplete {
            index: 2,
            id: "call_read_a".into(),
            name: "read".into(),
            arguments: r#"{"path":"a.txt"}"#.into(),
        });

        // 4) Search after mutation -> MUST BE BLOCKED by Stage 3!
        spec.on_event(&ProviderEvent::ToolCallComplete {
            index: 3,
            id: "call_search".into(),
            name: "search".into(),
            arguments: r#"{"query":"BBB"}"#.into(),
        });

        let (entries, _) = spec.finish(true);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, "call_read_b");
        let (_, entry) = entries.into_iter().next().unwrap();
        let outcome = entry.handle.await.unwrap().expect("read_b outcome");
        match outcome {
            SpeculativeOutcome::Native { outcome, .. } => {
                assert_eq!(outcome.result.output, "BBB\n");
            }
            _ => panic!("expected Native outcome"),
        }
    }

    #[tokio::test]
    async fn sensitive_secret_in_stream_aborts_speculation() {
        let root = TempRoot::new("spec-v2-secret");
        std::fs::write(root.join("normal.txt"), "hi\n").unwrap();
        let mut spec = StreamSpeculator::new(make_cfg(&root, crate::OperatingMode::Auto));
        spec.on_event(&ProviderEvent::ToolCallComplete {
            index: 0,
            id: "c1".into(),
            name: "read".into(),
            arguments: r#"{"path":"normal.txt"}"#.into(),
        });
        spec.on_event(&ProviderEvent::ToolCallComplete {
            index: 1,
            id: "c2".into(),
            name: "read".into(),
            arguments: r#"{"path":"TOP_SECRET_CRED"}"#.into(),
        });
        let (entries, _) = spec.finish(true);
            assert!(
            entries.is_empty(),
            "secret gate must abort and discard all speculative tasks"
            );
        }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn anthropic_real_adapter_events_dispatch_speculative_reads() {
        use crate::provider::{AnthropicAdapter, ProviderAdapter, ProviderConfig};

        let root = TempRoot::new("spec-v2-anthropic-real");
        std::fs::write(root.join("alpha.txt"), "ALPHA\n").unwrap();
        std::fs::write(root.join("beta.txt"), "BETA\n").unwrap();

        let adapter = AnthropicAdapter::new(ProviderConfig::anthropic(
            "https://api.anthropic.com/v1/messages",
            "claude-sonnet-4-6",
            "sk-ant-test",
        ))
        .unwrap();
        let mut spec = StreamSpeculator::new(make_cfg(&root, crate::OperatingMode::Auto));

        // Feed real parsed SSE events from AnthropicAdapter::parse_event — including
        // the paired ToolCallStart + ToolCall emitted on content_block_start.
        let sse_frames = [
            json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": { "type": "tool_use", "id": "toolu_1", "name": "read", "input": {} }
            }),
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": { "type": "input_json_delta", "partial_json": r#"{"path":"alpha.txt"}"# }
            }),
            json!({ "type": "content_block_stop", "index": 0 }),
            json!({
                "type": "content_block_start",
                "index": 1,
                "content_block": { "type": "tool_use", "id": "toolu_2", "name": "read", "input": {} }
            }),
            json!({
                "type": "content_block_delta",
                "index": 1,
                "delta": { "type": "input_json_delta", "partial_json": r#"{"path":"beta.txt"}"# }
            }),
            json!({ "type": "content_block_stop", "index": 1 }),
        ];
        for frame in &sse_frames {
            for event in adapter.parse_event(frame).unwrap() {
                spec.on_event(&event);
            }
        }

        let (entries, _) = spec.finish(true);
        assert_eq!(
            entries.len(),
            2,
            "both Anthropic read tool calls must dispatch speculatively during streaming"
        );
        let mut outputs = Vec::new();
        for (id, entry) in entries {
            let outcome = entry.handle.await.unwrap().expect("speculative read");
            match outcome {
                SpeculativeOutcome::Native { outcome, .. } => {
                    outputs.push((id, outcome.result.output));
                }
                _ => panic!("expected Native outcome"),
            }
        }
        assert_eq!(outputs[0], ("toolu_1".into(), "ALPHA\n".into()));
        assert_eq!(outputs[1], ("toolu_2".into(), "BETA\n".into()));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn devin_parallel_tool_calls_without_index_dispatch_all_speculatively() {
        let root = TempRoot::new("spec-v2-devin-parallel");
        std::fs::write(root.join("one.txt"), "ONE\n").unwrap();
        std::fs::write(root.join("two.txt"), "TWO\n").unwrap();

        let mut spec = StreamSpeculator::new(make_cfg(&root, crate::OperatingMode::Auto));

        // Even when a Chat/Connect provider omits `index`, distinct `id`s must map to
        // distinct slots and all dispatch speculatively.
        spec.on_event(&ProviderEvent::ToolCallDelta {
            index: None,
            id: Some("call_1".into()),
            name: Some("read".into()),
            arguments: r#"{"path":"one.txt"}"#.into(),
        });
        spec.on_event(&ProviderEvent::ToolCallDelta {
            index: None,
            id: Some("call_2".into()),
            name: Some("read".into()),
            arguments: r#"{"path":"two.txt"}"#.into(),
        });

        let (entries, _) = spec.finish(true);
        assert_eq!(
            entries.len(),
            2,
            "parallel tool calls with index: None must both dispatch speculatively"
        );
        assert_eq!(entries[0].0, "call_1");
        assert_eq!(entries[1].0, "call_2");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn codex_delta_followed_by_tool_call_complete_dispatches_once_and_clears_hazard() {
        let root = TempRoot::new("spec-v2-codex-dedup");
        std::fs::write(root.join("alpha.txt"), "ALPHA\n").unwrap();
        std::fs::write(root.join("beta.txt"), "BETA\n").unwrap();

        let mut spec = StreamSpeculator::new(make_cfg(&root, crate::OperatingMode::Auto));

        // Simulate Codex wire: output_item.added + arguments.delta + output_item.done.
        spec.on_event(&ProviderEvent::ToolCallDelta {
            index: Some(0),
            id: Some("call_alpha".into()),
            name: Some("read".into()),
            arguments: String::new(),
        });
        spec.on_event(&ProviderEvent::ToolCallDelta {
            index: Some(0),
            id: None,
            name: None,
            arguments: r#"{"path":"alpha.txt"}"#.into(),
        });
        spec.on_event(&ProviderEvent::ToolCallComplete {
            index: 0,
            id: "call_alpha".into(),
            name: "read".into(),
            arguments: r#"{"path":"alpha.txt"}"#.into(),
        });

        // Non-readonly call whose output_item.added had no delta closing '}' before
        // output_item.done must clear its "c:1" open_non_readonly entry so a disjoint
        // read can still speculate (Stage 3).
        spec.on_event(&ProviderEvent::ToolCallDelta {
            index: Some(1),
            id: Some("call_write".into()),
            name: Some("write".into()),
            arguments: String::new(),
        });
        spec.on_event(&ProviderEvent::ToolCallComplete {
            index: 1,
            id: "call_write".into(),
            name: "write".into(),
            arguments: r#"{"path":"gamma.txt","content":"GAMMA"}"#.into(),
        });
        spec.on_event(&ProviderEvent::ToolCallComplete {
            index: 2,
            id: "call_beta".into(),
            name: "read".into(),
            arguments: r#"{"path":"beta.txt"}"#.into(),
        });

        let (entries, _) = spec.finish(true);
        let ids: Vec<&str> = entries.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["call_alpha", "call_beta"],
            "Codex ToolCallComplete must deduplicate call_alpha and clear c:1 hazard for call_beta"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn history_recall_does_not_trip_hard_barrier_for_following_reads() {
        let root = TempRoot::new("spec-v2-history-recall");
        std::fs::write(root.join("alpha.txt"), "ALPHA\n").unwrap();

        let mut spec = StreamSpeculator::new(make_cfg(&root, crate::OperatingMode::Auto));
        spec.on_event(&ProviderEvent::ToolCallStart {
            index: 0,
            id: "toolu_hist".into(),
            name: "history_recall".into(),
        });
        spec.on_event(&ProviderEvent::ToolCallInputDelta {
            index: 0,
            partial_json: r#"{"query":"previous decision"}"#.into(),
        });
        spec.on_event(&ProviderEvent::ContentBlockStop { index: 0 });

        spec.on_event(&ProviderEvent::ToolCallStart {
            index: 1,
            id: "toolu_read".into(),
            name: "read".into(),
        });
        spec.on_event(&ProviderEvent::ToolCallInputDelta {
            index: 1,
            partial_json: r#"{"path":"alpha.txt"}"#.into(),
        });
        spec.on_event(&ProviderEvent::ContentBlockStop { index: 1 });

        let (entries, _) = spec.finish(true);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, "toolu_read");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn todo_and_artifact_read_do_not_block_following_speculative_reads() {
        let root = TempRoot::new("spec-v2-todo-artifact-read");
        std::fs::write(root.join("alpha.txt"), "ALPHA\n").unwrap();

        let mut spec = StreamSpeculator::new(make_cfg(&root, crate::OperatingMode::Auto));
        spec.on_event(&ProviderEvent::ToolCallStart {
            index: 0,
            id: "toolu_todo".into(),
            name: "todo".into(),
        });
        spec.on_event(&ProviderEvent::ToolCallInputDelta {
            index: 0,
            partial_json: r#"{"todos":[{"title":"check","status":"in_progress"}]}"#.into(),
        });
        spec.on_event(&ProviderEvent::ContentBlockStop { index: 0 });

        spec.on_event(&ProviderEvent::ToolCallStart {
            index: 1,
            id: "toolu_art".into(),
            name: "artifact_read".into(),
        });
        spec.on_event(&ProviderEvent::ToolCallInputDelta {
            index: 1,
            partial_json: r#"{"id":"art-1"}"#.into(),
        });
        spec.on_event(&ProviderEvent::ContentBlockStop { index: 1 });

        spec.on_event(&ProviderEvent::ToolCallStart {
            index: 2,
            id: "toolu_read".into(),
            name: "read".into(),
        });
        spec.on_event(&ProviderEvent::ToolCallInputDelta {
            index: 2,
            partial_json: r#"{"path":"alpha.txt"}"#.into(),
        });
        spec.on_event(&ProviderEvent::ContentBlockStop { index: 2 });

        let (entries, _) = spec.finish(true);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, "toolu_read");
    }

    #[test]
    fn readonly_shell_allowlist_blocks_tail_follow() {
        assert!(!is_allowlisted_readonly_shell(
            r#"{"command":"tail -f app.log"}"#
        ));
        assert!(!is_allowlisted_readonly_shell(
            r#"{"command":"tail -F app.log"}"#
        ));
        assert!(!is_allowlisted_readonly_shell(
            r#"{"command":"tail --follow app.log"}"#
        ));
        assert!(!is_allowlisted_readonly_shell(
            r#"{"command":"tail -n10f app.log"}"#
        ));
        assert!(is_allowlisted_readonly_shell(
            r#"{"command":"tail -n 20 app.log"}"#
        ));
        assert!(is_allowlisted_readonly_shell(
            r#"{"command":"cat app.log"}"#
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_cancel_propagates_to_spec_cancel_and_drains_native_work() {
        let root = TempRoot::new("spec-cancel-child");
        std::fs::write(root.join("sample.txt"), "ok\n").unwrap();
        let run_cancel = CancellationToken::new();
        let spec_cancel = run_cancel.child();
        let mut cfg = make_cfg(&root, crate::OperatingMode::Auto);
        cfg.spec_cancel = spec_cancel.clone();
        cfg.run_cancel = Some(run_cancel.clone());
        let mut spec = StreamSpeculator::new(cfg);

        spec.on_event(&ProviderEvent::ToolCallComplete {
            index: 0,
            id: "r1".into(),
            name: "read".into(),
            arguments: r#"{"path":"sample.txt"}"#.into(),
        });
        spec.on_event(&ProviderEvent::ToolCallComplete {
            index: 1,
            id: "s1".into(),
            name: "shell".into(),
            arguments: r#"{"command":"ls"}"#.into(),
        });

        run_cancel.cancel();
        drop(spec);
        assert!(spec_cancel.is_cancelled());
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            run_cancel.wait_for_native_work(),
        )
            .await
            .expect("wait_for_native_work completes promptly after run_cancel");
    }
}
