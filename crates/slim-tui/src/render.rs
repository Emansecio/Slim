use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::api::{BlockId, UiEvent};
use crate::app::{AppState, FollowMode, ModelOverlay, ModelRow, ScrollAnchor};
use crate::block::{Block, BlockKind};
use crate::cache::{BoundedCache, WeightedCache};
use crate::composer::{Composer, DisplaySnapshot};
use crate::inspector::{InspectorKind, SearchFilter};
use crate::layout;
use crate::markdown::{LogicalLine, MarkdownStyles};
use crate::view_model::{Frame, ViewModel};
use ratatui::style::Style;
use ratatui::text::Line as RatatuiLine;

#[derive(Debug)]
pub struct EventCoalescer {
    data_capacity: usize,
    data: Vec<UiEvent>,
    control: Vec<UiEvent>,
    window: Duration,
    clock_origin: Instant,
    window_started: Option<Duration>,
}

impl EventCoalescer {
    pub fn new(data_capacity: usize, window: Duration) -> Self {
        Self {
            data_capacity: data_capacity.max(1),
            data: Vec::new(),
            control: Vec::new(),
            window,
            clock_origin: Instant::now(),
            window_started: None,
        }
    }

    pub fn push_control(&mut self, event: UiEvent) {
        self.control.push(event);
    }

    /// Adds one data event and returns a lossless ready chunk when capacity is
    /// reached. The caller must reduce the returned events before continuing.
    pub fn push_data(&mut self, event: UiEvent) -> Vec<UiEvent> {
        self.push_data_at(event, self.clock_origin.elapsed())
    }

    pub(crate) fn push_data_at(&mut self, event: UiEvent, now: Duration) -> Vec<UiEvent> {
        if let Some(UiEvent::AssistantDelta { text: current }) = self.data.last_mut() {
            if let UiEvent::AssistantDelta { text } = &event {
                current.push_str(text);
                return Vec::new();
            }
        }
        if let Some(UiEvent::ThinkingDelta { text: current }) = self.data.last_mut() {
            if let UiEvent::ThinkingDelta { text } = &event {
                current.push_str(text);
                return Vec::new();
            }
        }
        if let Some(UiEvent::ToolProgress {
            batch_id: current_batch,
            call_id: current_call,
            name: current_name,
            preview: current_preview,
            content_handle: current_handle,
        }) = self.data.last_mut()
        {
            if let UiEvent::ToolProgress {
                batch_id,
                call_id,
                name,
                preview,
                content_handle,
            } = &event
            {
                if current_batch == batch_id && current_call == call_id {
                    current_name.clone_from(name);
                    current_preview.clone_from(preview);
                    if content_handle.is_some() {
                        current_handle.clone_from(content_handle);
                    }
                    return Vec::new();
                }
            }
        }
        if let Some(UiEvent::UsageEstimate {
            request_id: current_request,
            context_tokens: current,
            context_window_tokens: current_window,
        }) = self.data.last_mut()
        {
            if let UiEvent::UsageEstimate {
                request_id,
                context_tokens,
                context_window_tokens,
            } = &event
            {
                if current_request == request_id && current_window == context_window_tokens {
                    *current = (*current).max(*context_tokens);
                    return Vec::new();
                }
            }
        }
        if let Some(UiEvent::UsageEstimateForRun {
            run_id: current_run,
            request_id: current_request,
            context_tokens: current,
            context_window_tokens: current_window,
        }) = self.data.last_mut()
        {
            if let UiEvent::UsageEstimateForRun {
                run_id,
                request_id,
                context_tokens,
                context_window_tokens,
            } = &event
            {
                if current_run == run_id
                    && current_request == request_id
                    && current_window == context_window_tokens
                {
                    *current = (*current).max(*context_tokens);
                    return Vec::new();
                }
            }
        }
        let ready = if self.data.len() >= self.data_capacity {
            self.flush()
        } else {
            Vec::new()
        };
        self.data.push(event);
        self.window_started.get_or_insert(now);
        ready
    }

    pub fn flush(&mut self) -> Vec<UiEvent> {
        let mut events = std::mem::take(&mut self.control);
        events.extend(std::mem::take(&mut self.data));
        self.window_started = None;
        events
    }

    pub fn window_elapsed(&self) -> bool {
        self.window_elapsed_at(self.clock_origin.elapsed())
    }

    pub(crate) fn time_until_flush(&self) -> Option<Duration> {
        self.time_until_flush_at(self.clock_origin.elapsed())
    }

    pub(crate) fn window_elapsed_at(&self, now: Duration) -> bool {
        self.window_started
            .is_some_and(|started| now.saturating_sub(started) >= self.window)
    }

    pub(crate) fn time_until_flush_at(&self, now: Duration) -> Option<Duration> {
        self.window_started
            .map(|started| self.window.saturating_sub(now.saturating_sub(started)))
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.data.is_empty() && self.control.is_empty()
    }
}

#[cfg(test)]
mod coalescer_tests {
    use std::time::Duration;

    use super::EventCoalescer;
    use crate::api::{ContentHandle, ToolBatchId, ToolCallId, UiEvent};
    use slim_core::{EventKind, SessionEvent};

    #[test]
    fn fake_monotonic_clock_reaches_window_without_sleeping() {
        let mut coalescer = EventCoalescer::new(16, Duration::from_millis(16));
        assert!(coalescer
            .push_data_at(
                UiEvent::AssistantDelta { text: "a".into() },
                Duration::from_millis(100),
            )
            .is_empty());
        assert!(!coalescer.window_elapsed_at(Duration::from_millis(115)));
        assert!(coalescer.window_elapsed_at(Duration::from_millis(116)));

        assert!(coalescer
            .push_data_at(
                UiEvent::AssistantDelta { text: "b".into() },
                Duration::from_millis(116),
            )
            .is_empty());
        assert!(!coalescer.is_empty());
        assert_eq!(
            coalescer.time_until_flush_at(Duration::from_millis(116)),
            Some(Duration::ZERO)
        );
        assert_eq!(
            coalescer.flush(),
            vec![UiEvent::AssistantDelta { text: "ab".into() }]
        );
        assert!(coalescer.is_empty());
    }

    #[test]
    fn thinking_and_tool_progress_coalesce_only_with_matching_identity() {
        let mut coalescer = EventCoalescer::new(16, Duration::from_millis(16));
        for text in ["reason ", "continued"] {
            coalescer.push_data(UiEvent::ThinkingDelta { text: text.into() });
        }
        let progress = |call: &str, preview: &str| UiEvent::ToolProgress {
            batch_id: crate::api::ToolBatchId("batch".into()),
            call_id: crate::api::ToolCallId(call.into()),
            name: "read".into(),
            preview: preview.into(),
            content_handle: None,
        };
        coalescer.push_data(progress("one", "old"));
        coalescer.push_data(progress("one", "latest"));
        coalescer.push_data(progress("two", "other"));

        let events = coalescer.flush();
        assert_eq!(
            events[0],
            UiEvent::ThinkingDelta {
                text: "reason continued".into()
            }
        );
        assert!(matches!(
            &events[1],
            UiEvent::ToolProgress { call_id, preview, .. }
                if call_id.0.as_ref() == "one" && preview == "latest"
        ));
        assert!(matches!(
            &events[2],
            UiEvent::ToolProgress { call_id, preview, .. }
                if call_id.0.as_ref() == "two" && preview == "other"
        ));
    }

    #[test]
    fn tool_progress_coalescing_preserves_handle_and_replaces_new_one() {
        let batch_id = ToolBatchId("batch-1".into());
        let call_id = ToolCallId("call-1".into());
        let output_handle = ContentHandle("output-handle".into());
        let progress =
            |preview: &str, content_handle: Option<ContentHandle>| UiEvent::ToolProgress {
                batch_id: batch_id.clone(),
                call_id: call_id.clone(),
                name: "shell".into(),
                preview: preview.into(),
                content_handle,
            };
        let process_finished = UiEvent::from_core(SessionEvent::new(
            2,
            EventKind::ToolProcessFinished {
                batch_id: "batch-1".into(),
                call_id: "call-1".into(),
                name: "shell".into(),
                process: slim_core::process::ProcessExecutionFacts {
                    exit_code: Some(7),
                    timed_out: true,
                    cancelled: false,
                    capture_may_be_incomplete: false,
                    stdout_bytes: 12,
                    stderr_bytes: 8,
                    stdout_discarded_bytes: 3,
                    stderr_discarded_bytes: 4,
                },
            },
        ))
        .expect("process-finished projection");
        assert!(matches!(
            &process_finished,
            UiEvent::ToolProgress {
                batch_id: projected_batch,
                call_id: projected_call,
                content_handle: None,
                preview,
                ..
            } if projected_batch == &batch_id
                && projected_call == &call_id
                && preview == "exit 7 · timed out · discarded 7 B"
        ));

        let mut coalescer = EventCoalescer::new(16, Duration::from_millis(16));
        coalescer.push_data(progress("full output", Some(output_handle.clone())));
        coalescer.push_data(process_finished);
        assert_eq!(
            coalescer.flush(),
            vec![progress(
                "exit 7 · timed out · discarded 7 B",
                Some(output_handle),
            )]
        );

        let old_handle = ContentHandle("old-handle".into());
        let replacement_handle = ContentHandle("replacement-handle".into());
        coalescer.push_data(progress("replacement", Some(old_handle)));
        coalescer.push_data(progress(
            "latest replacement",
            Some(replacement_handle.clone()),
        ));
        assert_eq!(
            coalescer.flush(),
            vec![progress("latest replacement", Some(replacement_handle))]
        );
    }
}

pub fn render(state: &AppState, width: u16, height: u16) -> Frame {
    let regions = layout::plan_with_session_rail(
        width,
        height,
        layout::todo_height(
            state.todo_dock_open,
            state.todo_items.len(),
            state
                .todo_items
                .iter()
                .any(|item| item.status == crate::api::TodoItemStatus::InProgress),
        ),
        !state.blocks().is_empty()
            && !crate::view_model::is_trivial_cwd(&state.cwd)
            && width >= 50
            && height >= 12,
    );
    ViewModel::derive_with_session_rail(state, regions.session_rail.height > 0, width)
}

/// Measured wrapped height of plain block text at a viewport width (§12.2).
/// Uses the same sanitized grapheme-greedy contract as materialization.
pub fn wrapped_row_count(text: &str, width: usize) -> usize {
    crate::markdown::plain_row_count(text, width.min(u16::MAX as usize) as u16)
}

/// Height of prose (thinking, user prompts) under the word wrap of
/// `markdown::render_prose`.
pub(crate) fn prose_row_count(text: &str, width: usize) -> usize {
    crate::markdown::prose_row_count(text, width.min(u16::MAX as usize) as u16)
}

/// The prompt's text starts after its marker (`"  ● "`), in the column the
/// agent's prose uses.
pub(crate) const USER_PROMPT_PREFIX_COLS: u16 = 4;

pub(crate) const PROSE_MAX_WIDTH: u16 = 84;

pub(crate) fn user_prompt_text_width(width: u16) -> u16 {
    width
        .saturating_sub(USER_PROMPT_PREFIX_COLS)
        .min(PROSE_MAX_WIDTH)
        .max(1)
}

/// Cells an open group steps its members in from its own header.
pub(crate) const GROUP_MEMBER_INDENT: u16 = 2;

/// Width left to a member of an open group once it steps in.
fn group_member_width(width: u16) -> u16 {
    width.saturating_sub(GROUP_MEMBER_INDENT).max(1)
}

/// Align reasoning text beneath the header after its marker and disclosure glyph.
pub(crate) fn thinking_body_width(width: u16) -> u16 {
    width.saturating_sub(4).min(PROSE_MAX_WIDTH).max(1)
}

/// Agent prose starts in the same text column as the user prompt, tool rows
/// and reasoning; only markers live in the two-cell gutter before it.
pub(crate) const ASSISTANT_PREFIX_COLS: u16 = 4;

/// Wrap width of agent prose. One cell stays reserved for the streaming
/// caret, so the width does not change when the message completes.
pub(crate) fn assistant_text_width(width: u16) -> u16 {
    width.saturating_sub(ASSISTANT_PREFIX_COLS + 1).max(1)
}

/// Rows of each member of an expanded tool group, without the turn boundary
/// the group's leader already accounts for; empty while the group is folded.
fn grouped_member_heights(
    members: &[Block],
    expanded: bool,
    width: u16,
    cache: &mut WrapCache,
) -> Vec<u64> {
    if !expanded {
        return Vec::new();
    }
    members
        .iter()
        .map(|member| {
            (block_height(member, group_member_width(width), cache)
                - usize::from(member.turn_boundary_before())) as u64
        })
        .collect()
}

/// Whether the leader of a presented span folds: thought, queued prompts and
/// the work of a turn always do; a tool does when it has a body to expand or
/// leads a group.
fn is_foldable_leader(leader: &Block, members: &[Block]) -> bool {
    match leader.kind() {
        BlockKind::Thinking(_) | BlockKind::QueuedUser(_) | BlockKind::Work(_) => true,
        BlockKind::Tool(tool) => {
            members.len() > 1 || tool.content_handle.is_some() || tool.has_expanded_body()
        }
        _ => false,
    }
}

fn block_height(block: &Block, width: u16, cache: &mut WrapCache) -> usize {
    let content_rows = match block.kind() {
        BlockKind::User(text) => {
            // The prompt's rows (the marker shares the first), the air that
            // closes the band, and the agent's header while the prompt waits
            // for its first output.
            prose_row_count(text, user_prompt_text_width(width) as usize).max(1)
                + 1
                + usize::from(block.awaiting_agent()) * crate::block::ResponseHeader::PENDING.rows()
        }
        BlockKind::Assistant(text) => {
            // The measured projection is shared with the render pass, so the
            // streaming body is parsed once per generation instead of twice.
            // The turn header is a leading row of the entry, not of the body.
            cache
                .markdown_rows(block, text, assistant_text_width(width))
                .max(1)
        }
        BlockKind::Thinking(text) => match block.fold {
            crate::block::FoldState::Expanded => {
                let cacheable = block.lifecycle != crate::block::BlockLifecycle::Streaming;
                1 + if cacheable {
                    cache.cached_body_rows(block, BodyKind::Thinking, width, true, || {
                        crate::thought::body_row_count(text, thinking_body_width(width))
                    })
                } else {
                    cache.cached_streaming_thinking_rows(block, text, width)
                }
            }
            // Collapsed and streaming thoughts are one row: the newest words
            // ride on the header.
            _ => 1,
        },
        // Tools/system/activity render as one summary row. Error and queued
        // prompt preserve their full multiline payload behind a four-cell role
        // prefix, using the same physical-row contract as materialization.
        BlockKind::Tool(state) => {
            if block.fold == crate::block::FoldState::Expanded {
                let cacheable = block.lifecycle != crate::block::BlockLifecycle::Streaming;
                let body = if state.has_expanded_body() {
                    if cacheable {
                        cache.cached_body_rows(block, BodyKind::ToolOutput, width, true, || {
                            wrapped_row_count(
                                &state.expanded_body(),
                                width.saturating_sub(4).max(1) as usize,
                            )
                        })
                    } else {
                        cache.cached_streaming_tool_rows(block, state, width)
                    }
                } else {
                    0
                };
                // The footer that says a page is loading or waiting sits
                // under the body, outside its cache.
                1 + body + usize::from(state.page_note().is_some())
            } else {
                1
            }
        }
        BlockKind::InteractionRequest(state) => {
            if state.acknowledgement.is_none() {
                0
            } else if matches!(
                state.kind,
                crate::block::InteractionRequestKind::Question { .. }
            ) {
                state
                    .layout_lines(width.saturating_sub(2).max(8) as usize)
                    .len()
            } else {
                crate::markdown::plain_row_count(
                    &state.display_text(),
                    width.saturating_sub(4).max(1),
                )
            }
        }
        // Short notes wrap under their own prefix instead of being cut.
        BlockKind::System(text) => crate::markdown::plain_row_count(
            text,
            width
                .saturating_sub(crate::runtime::SYSTEM_NOTE_PREFIX_CELLS)
                .max(1),
        ),
        BlockKind::Activity(text) => crate::markdown::plain_row_count(
            text,
            width
                .saturating_sub(crate::runtime::ACTIVITY_NOTE_PREFIX_CELLS)
                .max(1),
        ),
        BlockKind::Receipt(_) | BlockKind::Work(_) => 1,
        BlockKind::Error(text) | BlockKind::QueuedUser(text) => {
            crate::markdown::plain_row_count(text, width.saturating_sub(4).max(1))
        }
    };
    content_rows + usize::from(block.turn_boundary_before())
}

/// Visible-range index over prefix sums (§13.2): exact heights measured via
/// the wrap cache, first visible block found in O(log n). Rebuilt per frame —
/// building is O(n) over cached heights, no per-frame wrapping.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ScrollMetrics {
    pub viewport_start: u64,
    pub viewport_rows: u64,
    pub total_rows: u64,
    pub bottom_start: u64,
    pub top_anchor: Option<ScrollAnchor>,
    pub up_anchor: Option<ScrollAnchor>,
    pub down_anchor: Option<ScrollAnchor>,
    pub page_up_anchor: Option<ScrollAnchor>,
    pub page_down_anchor: Option<ScrollAnchor>,
    pub last_visible_foldable_anchor: Option<ScrollAnchor>,
}

/// `collapsed_rows` lists members that keep a row of their own under a
/// collapsed header (a group's failures), in display order.
fn record_grouped_member_rows(
    block_rows: &mut HashMap<crate::api::BlockId, (u64, u64)>,
    prefix: u64,
    members: &[Block],
    expanded: bool,
    member_heights: &[u64],
    collapsed_rows: &[usize],
) -> u64 {
    let rows = if expanded {
        1u64.saturating_add(member_heights.iter().sum())
    } else {
        1u64.saturating_add(collapsed_rows.len() as u64)
    };
    let mut next_prefix = prefix.saturating_add(1);
    for (index, member) in members.iter().enumerate() {
        let height = member_heights.get(index).copied().unwrap_or(0);
        let (member_prefix, member_rows) = if index == 0 {
            (prefix, rows)
        } else if expanded {
            (next_prefix, height)
        } else if let Some(row) = collapsed_rows.iter().position(|member| *member == index) {
            (prefix.saturating_add(1 + row as u64), 1)
        } else {
            (prefix, 1)
        };
        next_prefix = next_prefix.saturating_add(height);
        block_rows
            .entry(member.id.clone())
            .or_insert((member_prefix, member_rows));
    }
    prefix.saturating_add(rows)
}

pub struct HeightIndex<'a> {
    /// The block slice spans resolve against.
    blocks: &'a [Block],
    /// Shareable, borrow-free index content: (prefix, leader index, member
    /// span start..end) plus the per-block row map. A cached `Arc` is reused
    /// as-is while (content, fold, width) are unchanged — no O(n) rebuild.
    memo: Arc<HeightIndexMemo>,
    pub total_rows: u64,
}

/// Borrow-free, immutable index content shared between the built index and
/// the `WrapCache::height_indexes` memo table. Spans are resolved against the
/// block slice on demand via [`HeightIndex::entry`].
pub(crate) struct HeightIndexMemo {
    spans: Vec<(u64, usize, usize, usize)>,
    block_rows: HashMap<crate::api::BlockId, (u64, u64)>,
    total_rows: u64,
    block_count: usize,
}

impl<'a> HeightIndex<'a> {
    /// (prefix_rows_before, leader, members) — consecutive successful tools
    /// from one provider batch are grouped for presentation only (§11.4.1).
    pub fn entry(&self, index: usize) -> (u64, &'a Block, &'a [Block]) {
        let &(prefix, leader, start, end) = &self.memo.spans[index];
        (prefix, &self.blocks[leader], &self.blocks[start..end])
    }

    pub fn entry_start(&self, index: usize) -> usize {
        self.memo.spans[index].2
    }

    pub fn len(&self) -> usize {
        self.memo.spans.len()
    }

    pub fn is_empty(&self) -> bool {
        self.memo.spans.is_empty()
    }

    pub fn build(blocks: &'a [Block], width: u16, cache: &mut WrapCache) -> Self {
        Self::build_incremental(blocks, width, cache, None, 0)
    }

    pub(crate) fn build_incremental(
        blocks: &'a [Block],
        width: u16,
        cache: &mut WrapCache,
        prev_memo: Option<Arc<HeightIndexMemo>>,
        dirty_from: usize,
    ) -> Self {
        let resume = prev_memo.filter(|_| dirty_from > 0).and_then(|prev| {
            if prev.spans.is_empty()
                || dirty_from > prev.block_count
                || prev.block_count > blocks.len()
            {
                return None;
            }
            let span_idx = prev
                .spans
                .partition_point(|&(_, _, _, end)| end <= dirty_from);
            let mut resume_span_idx = span_idx.saturating_sub(1);
            let is_groupable_span = |idx: usize| -> bool {
                let (_, _, start, end) = prev.spans[idx];
                blocks.get(start..end).is_some_and(|slice| {
                    slice.iter().all(|block| {
                        matches!(
                            block.kind(),
                            BlockKind::Tool(_) | BlockKind::Thinking(_) | BlockKind::QueuedUser(_)
                        )
                    })
                })
            };
            // Step back across contiguous spans that can group or bridge with
            // blocks at or after `dirty_from` (e.g. Tool -> Thinking -> Tool).
            while resume_span_idx > 0 && is_groupable_span(resume_span_idx) {
                resume_span_idx -= 1;
            }
            if resume_span_idx == 0 {
                return None;
            }
            let (resume_prefix, _, resume_block_idx, _) = prev.spans[resume_span_idx];
            if resume_block_idx == 0 || resume_block_idx > blocks.len() {
                return None;
            }
            Some((prev, resume_span_idx, resume_prefix, resume_block_idx))
        });

        let (mut block_rows, mut spans, mut prefix, mut index) =
            if let Some((prev, resume_span_idx, resume_prefix, resume_block_idx)) = resume {
                // Mutate the prior memo in-place when uniquely owned (99.9% of
                // streaming frames), avoiding O(N) HashMap clones & Vec reallocs.
                match Arc::try_unwrap(prev) {
                    Ok(mut owned) => {
                        for block in &blocks[resume_block_idx..] {
                            owned.block_rows.remove(&block.id);
                        }
                        owned.spans.truncate(resume_span_idx);
                        (
                            owned.block_rows,
                            owned.spans,
                            resume_prefix,
                            resume_block_idx,
                        )
                    }
                    Err(shared) => {
                        let mut block_rows = shared.block_rows.clone();
                        for block in &blocks[resume_block_idx..] {
                            block_rows.remove(&block.id);
                        }
                        let mut spans = Vec::with_capacity(blocks.len());
                        spans.extend_from_slice(&shared.spans[..resume_span_idx]);
                        (block_rows, spans, resume_prefix, resume_block_idx)
                    }
                }
            } else {
                (
                    HashMap::with_capacity(blocks.len()),
                    Vec::with_capacity(blocks.len()),
                    0u64,
                    0usize,
                )
            };
        let mut pending_heights = Vec::new();
        while index < blocks.len() {
            let block = &blocks[index];
            // Grouped spans always start at `index`, so the leader's leading
            // rows (turn header or breathing row) are the span's and precede
            // every member row.
            let gap = crate::block::leading_rows(blocks, index) as u64;
            // The folded work of a finished turn: one row (and one per failure)
            // stands for every block it folds, which keep their place in the
            // transcript and resolve to that row for anchors and search.
            if matches!(block.kind(), BlockKind::Work(_))
                && block.fold != crate::block::FoldState::Expanded
            {
                let end = crate::work::span_end(blocks, index);
                let failure_rows: Vec<usize> =
                    crate::block::group_failure_rows(&blocks[index + 1..end])
                        .into_iter()
                        .map(|row| row.member + 1)
                        .collect();
                let entry_prefix = prefix;
                prefix = record_grouped_member_rows(
                    &mut block_rows,
                    prefix.saturating_add(gap),
                    &blocks[index..end],
                    false,
                    &[],
                    &failure_rows,
                );
                spans.push((entry_prefix, index, index, end));
                index = end;
                continue;
            }
            let tool_span = if crate::block::is_settled_tool(block) {
                crate::block::consecutive_settled_tool_span(blocks, index)
            } else {
                None
            };
            if let Some((start, end)) = tool_span {
                if crate::block::is_tool_group(blocks, start, end) && start == index {
                    let failure_rows: Vec<usize> = if block.group_expanded {
                        Vec::new()
                    } else {
                        crate::block::group_failure_rows(&blocks[start..end])
                            .into_iter()
                            .map(|row| row.member)
                            .collect()
                    };
                    let member_heights = grouped_member_heights(
                        &blocks[start..end],
                        block.group_expanded,
                        width,
                        cache,
                    );
                    let entry_prefix = prefix;
                    prefix = record_grouped_member_rows(
                        &mut block_rows,
                        prefix.saturating_add(gap),
                        &blocks[start..end],
                        block.group_expanded,
                        &member_heights,
                        &failure_rows,
                    );
                    spans.push((entry_prefix, start, start, end));
                    index = end;
                    continue;
                }
            }
            if crate::block::is_failed_tool(block) {
                if let Some((start, end)) =
                    crate::block::consecutive_identical_failed_tool_span(blocks, index)
                {
                    let tool_count = end.saturating_sub(start);
                    if tool_count > 1 && start == index {
                        let member_heights = grouped_member_heights(
                            &blocks[start..end],
                            block.group_expanded,
                            width,
                            cache,
                        );
                        let entry_prefix = prefix;
                        prefix = record_grouped_member_rows(
                            &mut block_rows,
                            prefix.saturating_add(gap),
                            &blocks[start..end],
                            block.group_expanded,
                            &member_heights,
                            &[],
                        );
                        spans.push((entry_prefix, start, start, end));
                        index = end;
                        continue;
                    }
                }
            }
            if crate::block::is_complete_thinking(block) {
                if let Some((start, end)) =
                    crate::block::consecutive_complete_thinking_span(blocks, index)
                {
                    let count = end.saturating_sub(start);
                    if count > 1 && start == index {
                        let members = &blocks[start..end];
                        let expanded = block.fold == crate::block::FoldState::Expanded;
                        let member_heights: Vec<u64> = if expanded {
                            members
                                .iter()
                                .map(|member| {
                                    cache.thinking_body_height(member, width, &mut pending_heights)
                                        as u64
                                })
                                .collect()
                        } else {
                            Vec::new()
                        };
                        let entry_prefix = prefix;
                        prefix = record_grouped_member_rows(
                            &mut block_rows,
                            prefix.saturating_add(gap),
                            members,
                            expanded,
                            &member_heights,
                            &[],
                        );
                        spans.push((entry_prefix, start, start, end));
                        index = end;
                        continue;
                    }
                }
            }
            if let Some((start, end)) = crate::block::consecutive_queued_user_span(blocks, index) {
                let expanded = block.fold == crate::block::FoldState::Expanded;
                let member_heights: Vec<u64> = if expanded {
                    blocks[start..end]
                        .iter()
                        .map(|member| match member.kind() {
                            BlockKind::QueuedUser(text) => crate::markdown::plain_row_count(
                                text,
                                width.saturating_sub(4).max(1),
                            ) as u64,
                            _ => 0,
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                let entry_prefix = prefix;
                prefix = record_grouped_member_rows(
                    &mut block_rows,
                    prefix.saturating_add(gap),
                    &blocks[start..end],
                    expanded,
                    &member_heights,
                    &[],
                );
                spans.push((entry_prefix, start, start, end));
                index = end;
                continue;
            }
            let key = (
                block.cache_identity(),
                block.content_generation(),
                width,
                block.fold_tag(),
                block.lifecycle_tag(),
            );
            let height = if let Some(height) = cache.heights.get(&key).copied() {
                height
            } else {
                cache.height_misses = cache.height_misses.saturating_add(1);
                let height = block_height(block, width, cache);
                pending_heights.push((key, height));
                height
            };
            let rows = height as u64 + gap;
            let boundary_rows = u64::from(block.turn_boundary_before()) + gap;
            block_rows.entry(block.id.clone()).or_insert((
                prefix.saturating_add(boundary_rows),
                rows.saturating_sub(boundary_rows).max(1),
            ));
            spans.push((prefix, index, index, index + 1));
            prefix = prefix.saturating_add(rows);
            index += 1;
        }
        // Defer inserts until the scan ends. Eager FIFO insertion can evict
        // the very next key and cascade into an all-miss frame at capacity+1.
        cache.remember_heights(pending_heights);
        Self {
            blocks,
            total_rows: prefix,
            memo: Arc::new(HeightIndexMemo {
                spans,
                block_rows,
                total_rows: prefix,
                block_count: blocks.len(),
            }),
        }
    }

    pub fn prefix_for_block(&self, id: &crate::api::BlockId) -> Option<u64> {
        self.memo.block_rows.get(id).map(|(prefix, _)| *prefix)
    }

    pub fn row_for_anchor(&self, anchor: &ScrollAnchor) -> Option<u64> {
        self.memo
            .block_rows
            .get(&anchor.block_id)
            .map(|(prefix, rows)| {
                prefix.saturating_add(anchor.row_offset.min(rows.saturating_sub(1)))
            })
    }

    pub fn anchor_for_row(&self, row: u64) -> Option<ScrollAnchor> {
        if self.memo.spans.is_empty() || row >= self.total_rows {
            return None;
        }
        let (index, skipped) = self.locate(row);
        let (_, leader, members) = self.entry(index);
        // Offsets are relative to the block's content start, as in
        // `row_for_anchor`; a leading blank row resolves to that start.
        let leading = self
            .prefix_for_block(&leader.id)
            .map_or(0, |prefix| prefix.saturating_sub(self.memo.spans[index].0));
        let leader_prefix = self.prefix_for_block(&leader.id)?;
        for member in members.iter().skip(1).rev() {
            let &(prefix, rows) = self.memo.block_rows.get(&member.id)?;
            if prefix > leader_prefix && row >= prefix && row < prefix.saturating_add(rows) {
                return Some(ScrollAnchor {
                    block_id: member.id.clone(),
                    row_offset: row.saturating_sub(prefix),
                });
            }
        }
        Some(ScrollAnchor {
            block_id: leader.id.clone(),
            row_offset: skipped.saturating_sub(leading),
        })
    }

    /// Anchor whose resolved row is at or before `row`. Leading blank rows
    /// resolve forward to their block, so upward moves step past them rather
    /// than resolving back to the row they started from.
    fn anchor_at_or_before(&self, row: u64) -> Option<ScrollAnchor> {
        let mut candidate = row;
        loop {
            let anchor = self.anchor_for_row(candidate)?;
            if self
                .row_for_anchor(&anchor)
                .is_some_and(|resolved| resolved <= row)
            {
                return Some(anchor);
            }
            if candidate == 0 {
                return None;
            }
            candidate -= 1;
        }
    }

    pub fn metrics(&self, mode: &FollowMode, viewport_rows: u64) -> ScrollMetrics {
        let has_visible_viewport = viewport_rows > 0;
        let effective_viewport_rows = viewport_rows.max(1);
        let bottom_start = self.total_rows.saturating_sub(effective_viewport_rows);
        let viewport_start = match mode {
            FollowMode::Top => 0,
            FollowMode::Pinned(anchor) => {
                self.row_for_anchor(anchor).unwrap_or(0).min(bottom_start)
            }
            FollowMode::LiveEdge { prompt_id } => prompt_id
                .as_ref()
                .and_then(|id| self.prefix_for_block(id))
                .filter(|prefix| self.total_rows.saturating_sub(*prefix) <= effective_viewport_rows)
                .unwrap_or(bottom_start),
        };
        let page = effective_viewport_rows;
        // Page-fill may start after the conventional full-page bottom. The
        // first upward gesture enters a fully populated historical viewport so
        // later appends cannot fill blank rows in a pinned view.
        let scroll_start = viewport_start.min(bottom_start);
        let up = scroll_start.saturating_sub(1);
        let down = scroll_start.saturating_add(1).min(bottom_start);
        let page_up = scroll_start.saturating_sub(page);
        let page_down = scroll_start.saturating_add(page).min(bottom_start);
        let viewport_end = viewport_start.saturating_add(viewport_rows);
        let last_visible_foldable_anchor = has_visible_viewport
            .then(|| self.last_visible_foldable_anchor(viewport_start, viewport_end))
            .flatten();
        let mut up_anchor = self.anchor_at_or_before(up);
        // Upward moves step past a blank row that cannot be anchored, so a
        // downward move whose anchor already resolves to the bottom must reach
        // it too; `None` tells the reducer there is nothing left below.
        let below_bottom = |anchor: Option<ScrollAnchor>| {
            anchor.filter(|anchor| {
                self.row_for_anchor(anchor)
                    .is_none_or(|resolved| resolved < bottom_start)
            })
        };
        let mut down_anchor = below_bottom(self.anchor_for_row(down));
        let mut page_up_anchor = self.anchor_at_or_before(page_up);
        let mut page_down_anchor = below_bottom(self.anchor_for_row(page_down));
        if self.total_rows <= viewport_rows {
            if let FollowMode::Pinned(anchor) = mode {
                let anchors = self.fitted_fold_anchors();
                if !anchors.is_empty() {
                    // A view resting on a block that is folded away (under a
                    // work row or a collapsed group) stands where its leader
                    // is: that is the row on screen.
                    let resting = self.visible_leader_anchor(anchor, &anchors);
                    let anchor = resting.as_ref().unwrap_or(anchor);
                    let current = anchors.iter().rposition(|target| {
                        target.block_id == anchor.block_id && target.row_offset <= anchor.row_offset
                    });
                    up_anchor = Some(
                        anchors[current.map_or(anchors.len() - 1, |index| index.saturating_sub(1))]
                            .clone(),
                    );
                    down_anchor = Some(
                        anchors[current.map_or(0, |index| (index + 1).min(anchors.len() - 1))]
                            .clone(),
                    );
                    page_up_anchor = anchors.first().cloned();
                    page_down_anchor = anchors.last().cloned();
                }
            }
        }
        ScrollMetrics {
            viewport_start,
            viewport_rows,
            total_rows: self.total_rows,
            bottom_start,
            top_anchor: self.anchor_for_row(viewport_start),
            up_anchor,
            down_anchor,
            page_up_anchor,
            page_down_anchor,
            last_visible_foldable_anchor,
        }
    }

    /// Index of the first entry intersecting `row`, plus rows to skip inside it.
    pub fn locate(&self, row: u64) -> (usize, u64) {
        if self.memo.spans.is_empty() {
            return (0, 0);
        }
        let idx = self
            .memo
            .spans
            .partition_point(|(prefix, _, _, _)| *prefix <= row)
            .saturating_sub(1)
            .min(self.memo.spans.len().saturating_sub(1));
        let skipped = row.saturating_sub(self.memo.spans[idx].0);
        (idx, skipped)
    }

    /// The anchor of the leader that presents `anchor`'s block, when the block
    /// itself is not one of `anchors` (it is folded under a leader).
    fn visible_leader_anchor(
        &self,
        anchor: &ScrollAnchor,
        anchors: &[ScrollAnchor],
    ) -> Option<ScrollAnchor> {
        if anchors
            .iter()
            .any(|target| target.block_id == anchor.block_id)
        {
            return None;
        }
        let position = self
            .blocks
            .iter()
            .position(|block| block.id == anchor.block_id)?;
        self.memo
            .spans
            .iter()
            .find(|&&(_, _, start, end)| start <= position && position < end)
            .map(|&(_, leader, _, _)| ScrollAnchor {
                block_id: self.blocks[leader].id.clone(),
                row_offset: 0,
            })
    }

    /// Focus targets come from the presented spans.
    /// Only a transcript that fits needs block navigation rather than scrolling.
    fn fitted_fold_anchors(&self) -> Vec<ScrollAnchor> {
        let mut anchors = Vec::new();
        for &(_, leader, start, end) in &self.memo.spans {
            let block = &self.blocks[leader];
            let members = &self.blocks[start..end];
            if is_foldable_leader(block, members) {
                anchors.push(ScrollAnchor {
                    block_id: block.id.clone(),
                    row_offset: 0,
                });
                if matches!(block.kind(), BlockKind::Tool(_))
                    && members.len() > 1
                    && block.group_expanded
                {
                    anchors.extend(members.iter().enumerate().map(|(index, member)| {
                        ScrollAnchor {
                            block_id: member.id.clone(),
                            row_offset: u64::from(index == 0),
                        }
                    }));
                }
            }
        }
        anchors
    }

    fn last_visible_foldable_anchor(
        &self,
        viewport_start: u64,
        viewport_end: u64,
    ) -> Option<ScrollAnchor> {
        let mut index = self
            .memo
            .spans
            .partition_point(|(prefix, _, _, _)| *prefix < viewport_end);
        while index > 0 {
            index -= 1;
            let (_, leader, start, end) = self.memo.spans[index];
            let block = &self.blocks[leader];
            let members = &self.blocks[start..end];
            // `block_rows` excludes leading blank rows from both its start and
            // its count, so the content end must use that same start.
            let Some(&(block_prefix, rows)) = self.memo.block_rows.get(&block.id) else {
                continue;
            };
            if block_prefix.saturating_add(rows) <= viewport_start {
                break;
            }
            if is_foldable_leader(block, members) {
                return Some(ScrollAnchor {
                    block_id: block.id.clone(),
                    row_offset: 0,
                });
            }
        }
        None
    }
}

/// Which heavy body renderer produced a cached line block. Kept as a plain
/// byte so the cache key stays cheap to hash.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BodyKind {
    User,
    Assistant,
    Thinking,
    ToolOutput,
    Interaction,
    Error,
    QueuedUser,
}

impl BodyKind {
    fn tag(self) -> u8 {
        match self {
            Self::User => 0,
            Self::Assistant => 1,
            Self::Thinking => 2,
            Self::ToolOutput => 3,
            Self::Interaction => 4,
            Self::Error => 5,
            Self::QueuedUser => 6,
        }
    }
}

/// The inspector rows are styled at paint time, while keyboard navigation only
/// needs their palette-independent row count. Keep the palette in the single
/// inspector memo key so a NoColor measurement can never poison a later paint.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub(crate) struct InspectorPaletteKey([Style; 7]);

impl InspectorPaletteKey {
    pub(crate) fn new(styles: [Style; 7]) -> Self {
        Self(styles)
    }
}

type InspectorMemoBaseKey = (Option<InspectorKind>, u64, u64, u64, u16);
type InspectorMemoKey = (InspectorMemoBaseKey, InspectorPaletteKey);

fn inspector_memo_base_key(
    state: &AppState,
    kind: Option<InspectorKind>,
    width: u16,
) -> InspectorMemoBaseKey {
    (
        kind,
        state.revisions.content,
        state.revisions.status,
        state.clock.elapsed_ms / 1_000,
        width,
    )
}

/// Block transition stamps found by one scan, valid while the content
/// revision holds and the clock does not move back past `now_ms`.
struct TransitionStamps {
    content_rev: u64,
    now_ms: u64,
    stamps: Vec<u64>,
}

/// Bounded caches for the render pipeline (§12.3/§12.4): heights keyed by
/// block generation, width and layout kind (folded/full/grouped body).
/// Eviction only drops derivations.
pub struct WrapCache {
    pub(crate) painted_selection: Option<crate::selection::PaintedSelection>,
    pub(crate) selection_scroll_anchor: Option<ScrollAnchor>,
    /// Content hit regions from the last painted frame: transcript, inspector.
    pub(crate) selection_regions: [Option<ratatui::layout::Rect>; 2],
    heights: BoundedCache<HeightKey, usize>,
    height_misses: u64,
    /// Wrapped body lines keyed by (identity, generation, width, body kind).
    /// Byte-weighted so a few large bodies cannot exhaust memory. Stable blocks
    /// are re-wrapped every frame today; this makes them render from the last
    /// wrap until their content changes.
    bodies: WeightedCache<(u64, u64, u16, u8), Arc<Vec<RatatuiLine<'static>>>>,
    /// Sticky hint from the last scrollback_index pass so overflowing sessions
    /// with fewer blocks than viewport height probe `width - 1` directly
    /// instead of building HeightIndex + parsing markdown tail twice per frame.
    pub(crate) last_scrollbar_active: bool,
    /// Bodies that bypass the LRU (streaming or oversized): a few most-recent
    /// derivations kept so height measurement and paint share one wrap per
    /// content generation instead of re-wrapping every frame.
    scratch_bodies: Vec<(BodyKey, Arc<Vec<RatatuiLine<'static>>>)>,
    /// Palette-independent wrapped rows populated during `block_height` for
    /// expanded `Thinking`/`Tool` blocks in `Streaming` so paint applies the
    /// active `Palette` without wrapping a second time or mixing color depths.
    scratch_raw_bodies: Vec<(BodyKey, Arc<ScratchRawBody>)>,
    /// Shared markdown projections keyed by (identity, generation, body width):
    /// one pulldown-cmark parse feeds both row counting and body rendering.
    #[allow(clippy::type_complexity)]
    projections: Vec<((u64, u64, u16, u8), Arc<Vec<LogicalLine>>)>,
    /// The projected stable prefixes of the body being streamed (capped at 2
    /// slots so alternating between `width` and `width - 1` keeps both warm).
    streaming_prefixes: Vec<StreamingPrefix>,
    /// Memoized wrapped streaming tails (capped at 2 slots so alternating
    /// between `width` and `width - 1` stays warm and empty-prefix bodies also hit).
    streaming_tail_memo: Vec<WrappedTailMemo>,
    /// Built height indexes keyed by (content rev, fold rev, width).
    height_indexes: HashMap<(u64, u64, u16), Arc<HeightIndexMemo>>,
    /// Transcript search results keyed by (query, filter, content rev).
    #[allow(clippy::type_complexity)]
    search_memo: Option<(
        (String, SearchFilter, u64),
        (Arc<[usize]>, Arc<std::collections::HashSet<BlockId>>),
    )>,
    /// Foldable selected-block probe keyed by (content, fold, scroll mode).
    /// Keyed by (content, fold, scroll mode, whether the wheel set the pin).
    #[allow(clippy::type_complexity)]
    selected_memo: Option<((u64, u64, FollowMode, bool), Option<BlockId>)>,
    /// Last collapsed tool-group leader keyed by (content, fold).
    tool_leader_memo: Option<((u64, u64), Option<BlockId>)>,
    /// Composer display snapshot keyed by (composer revision, width).
    composer_memo: Option<((u64, u16), DisplaySnapshot)>,
    /// Slash completion matches keyed by (query, skill list revision).
    #[allow(clippy::type_complexity)]
    slash_memo: Option<((String, u64), Arc<Vec<String>>)>,
    /// Model overlay flattened rows keyed by (filter, collapsed, catalog rev).
    #[allow(clippy::type_complexity)]
    model_rows_memo: Option<((String, [bool; 10], u64), Arc<Vec<ModelRow>>)>,
    /// Inspector panel lines keyed by (kind, content, status, second, width,
    /// palette). The row count is retained independently of the palette so a
    /// keyboard-only probe can reuse it without rebuilding styled lines.
    #[allow(clippy::type_complexity)]
    inspector_memo: Option<(InspectorMemoKey, Arc<Vec<RatatuiLine<'static>>>)>,
    /// Cached terminal `Palette` keyed by the active `Capabilities` so steady
    /// frames skip rebuilding 35+ styles every tick.
    theme_palette_memo: Option<(crate::theme::Capabilities, crate::runtime::Palette)>,
    /// Command palette matches keyed by the query — the open palette no
    /// longer re-filters the static command list per frame.
    palette_memo: Option<(String, Arc<Vec<&'static str>>)>,
    streaming_blocks_memo: Option<(u64, bool)>,
    /// Timestamps of block transitions that can still be inside their window.
    transition_stamps_memo: Option<TransitionStamps>,
    /// Lines of the blocks still being written: one key per content generation,
    /// so they never pass through (and empty) the stable block LRU.
    streaming_line_memos: Vec<(BlockLinesKey, Arc<Vec<RatatuiLine<'static>>>)>,
    /// Paint-side edge of the modal backdrop entrance: whether a frame was
    /// ever painted, whether the last one had a blocking modal, and the clock
    /// at which the open modal first appeared (`None` when it was already
    /// there on the first frame).
    frame_painted: bool,
    modal_was_open: bool,
    modal_opened_ms: Option<u64>,
    sheet_was_open: bool,
    sheet_opened_ms: Option<u64>,
    /// Fully-rendered block lines (header + body + boundary) keyed by
    /// [`BlockLinesKey`]. Stable blocks paint into the frame buffer by
    /// reference; only changed or animated blocks re-materialize.
    block_line_memos: WeightedCache<BlockLinesKey, Arc<Vec<RatatuiLine<'static>>>>,
    /// Footer/status rows keyed by their explicit inputs — the candidate
    /// strings are built once per state change, not per frame.
    footer_memo: Option<(FooterKey, Arc<Vec<String>>)>,
    /// Approval overlay metrics keyed by request identity, summary, pending
    /// flag, and geometry so pre-draw/input checks skip re-wrapping lines.
    pub(crate) approval_metrics_memo:
        Option<(ApprovalMetricsKey, (ratatui::layout::Rect, usize, usize))>,
    body_hits: u64,
    body_misses: u64,
    body_bypasses: u64,
    body_oversized_skips: u64,
}

// (identity, content generation, width, layout tag, lifecycle). Lifecycle is
// assigned directly without `touch_content`, so it cannot ride on the
// generation counter — a collapsed thinking block leaving `Streaming` must
// miss the cached preview height.
type HeightKey = (u64, u64, u16, u8, u8);
type BodyKey = (u64, u64, u16, u8);
/// (leader identity, member-state fold, flags, width) — see
/// [`WrapCache::get_block_lines`]. Animation is painted as a one-cell patch
/// after a cache hit, so the clock never invalidates stable block lines.
type BlockLinesKey = (u64, u64, u8, u16);

/// Footer inputs that decide the rendered rows. Values, not just revisions,
/// so the memo can never go stale when a field changes without a revision
/// bump (lifecycle/fold-style direct writes exist elsewhere in the state).
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ApprovalMetricsKey {
    pub(crate) request_id: crate::api::InteractionRequestId,
    pub(crate) response_pending: bool,
    pub(crate) summary: String,
    pub(crate) x: u16,
    pub(crate) bottom_y: u16,
    pub(crate) width: u16,
    pub(crate) inner_width: usize,
    pub(crate) max_height: u16,
}

#[derive(Clone, Eq, PartialEq)]
struct FooterKey {
    working: bool,
    prompt_preparing: bool,
    mode: slim_core::OperatingMode,
    pinned: bool,
    unseen: u32,
    authenticated: bool,
    activity: Option<crate::app::ActivityPhase>,
    retry: Option<crate::app::RetryState>,
    cancellation: Option<crate::app::CancellationState>,
    last_execution: Option<crate::app::ExecutionSummary>,
    retry_second: u64,
    context_tokens: u64,
    context_window_tokens: u64,
    content_rev: u64,
    status_rev: u64,
    width: u16,
    rows: u16,
    activity_visible: bool,
}

pub(crate) enum ScratchRawBody {
    Thinking(Vec<(String, bool)>),
    ToolOutput(Vec<(String, Option<crate::block::DiffRowKind>)>),
}

/// See `WrapCache::streaming_projection`.
struct OpenFence {
    start: usize,
    lines_start: usize,
    rows_before_fence: usize,
    marker: (u8, usize),
    indent: usize,
    diff: bool,
    projected_end: usize,
}

struct StreamingPrefix {
    identity: u64,
    width: u16,
    /// Bytes of the body the lines cover (outside any open fence).
    len: usize,
    lines: Vec<LogicalLine>,
    /// Rows the prefix wraps into, summed without the one-row floor.
    rows: usize,
    open_fence: Option<OpenFence>,
    /// The prefix rendered incrementally once per added logical line, keyed on
    /// `(styles, indent, wrapped_logical_lines, wrapped_rows)`.
    wrapped: Option<(
        MarkdownStyles,
        ratatui::text::Span<'static>,
        usize,
        Arc<Vec<RatatuiLine<'static>>>,
    )>,
}

struct WrappedTailMemo {
    identity: u64,
    generation: u64,
    width: u16,
    styles: MarkdownStyles,
    indent: ratatui::text::Span<'static>,
    gap: bool,
    lines: Arc<Vec<RatatuiLine<'static>>>,
}

const SCRATCH_BODY_SLOTS: usize = 4;
/// Line memos of blocks being written: the answer, a thought, a tool row
/// whose clock advances, one generation at a time per block; and stable
/// entries too large for the LRU.
const STREAMING_LINE_SLOTS: usize = 6;
const SCRATCH_PROJECTION_SLOTS: usize = 4;
const MAX_HEIGHT_INDEX_MEMOS: usize = 4;
const MAX_BLOCK_LINE_MEMOS: usize = 256;
const MAX_BLOCK_LINE_MEMO_BYTES: usize = 8 * 1024 * 1024;
const MAX_CACHED_BLOCK_LINES_BYTES: usize = 256 * 1024;

fn markdown_styles_equal(a: &MarkdownStyles, b: &MarkdownStyles) -> bool {
    a.text == b.text
        && a.h1 == b.h1
        && a.h2 == b.h2
        && a.h3 == b.h3
        && a.link == b.link
        && a.code == b.code
        && a.code_block == b.code_block
        && a.code_rail == b.code_rail
        && a.code_label == b.code_label
        && a.diff_add == b.diff_add
        && a.diff_remove == b.diff_remove
        && a.diff_add_bg == b.diff_add_bg
        && a.diff_remove_bg == b.diff_remove_bg
        && a.quote == b.quote
}

/// Single-slot memo: recomputes only when `key` changes. Every consumer is a
/// pure derivation of state, so a kept value can never be semantically stale.
fn memoized<K: PartialEq, V>(slot: &mut Option<(K, V)>, key: K, produce: impl FnOnce() -> V) -> &V {
    if slot.as_ref().is_none_or(|(stored, _)| *stored != key) {
        *slot = Some((key, produce()));
    }
    &slot.as_ref().expect("memo slot populated").1
}

impl WrapCache {
    /// Returns a cloned [`crate::runtime::Palette`] cached for `capabilities`.
    pub(crate) fn palette(
        &mut self,
        capabilities: crate::theme::Capabilities,
    ) -> crate::runtime::Palette {
        if let Some((cached_caps, palette)) = &self.theme_palette_memo {
            if *cached_caps == capabilities {
                return palette.clone();
            }
        }
        let palette = crate::runtime::Palette::of(capabilities);
        self.theme_palette_memo = Some((capabilities, palette.clone()));
        palette
    }

    /// Height index for the current frame: shares the memoized index content
    /// when (content, fold, width) are unchanged, and otherwise incrementally
    /// rebuilds from the span preceding `dirty_from` when a compatible prior
    /// memo exists for `(fold_rev, width)`.
    pub(crate) fn height_index<'a>(
        &mut self,
        blocks: &'a [Block],
        content_rev: u64,
        fold_rev: u64,
        width: u16,
        dirty_from: usize,
        dirty_base_content_rev: u64,
    ) -> HeightIndex<'a> {
        let key = (content_rev, fold_rev, width);
        if let Some(memo) = self.height_indexes.get(&key) {
            return HeightIndex {
                blocks,
                memo: Arc::clone(memo),
                total_rows: memo.total_rows,
            };
        }
        let prev_key = if dirty_from > 0 {
            self.height_indexes
                .keys()
                .copied()
                .filter(|(c, f, w)| *f == fold_rev && *w == width && *c >= dirty_base_content_rev)
                .max_by_key(|(c, _, _)| *c)
        } else {
            None
        };
        // Take ownership of the prior memo when we are about to evict it anyway
        // (same width, older content_rev), allowing `build_incremental` to mutate
        // its HashMap and Vec in place via `Arc::try_unwrap`.
        let prev_memo = prev_key.and_then(|k| self.height_indexes.remove(&k));
        let index = HeightIndex::build_incremental(blocks, width, self, prev_memo, dirty_from);
        self.height_indexes.retain(|(c, f, w), _| {
            *f == fold_rev && (*c == content_rev || (*c >= dirty_base_content_rev && *w != width))
        });
        if self.height_indexes.len() >= MAX_HEIGHT_INDEX_MEMOS {
            self.height_indexes.clear();
        }
        self.height_indexes.insert(key, Arc::clone(&index.memo));
        index
    }

    pub(crate) fn has_streaming_block(&mut self, blocks: &[Block], content_rev: u64) -> bool {
        *memoized(&mut self.streaming_blocks_memo, content_rev, || {
            blocks
                .iter()
                .rev()
                .any(|block| block.lifecycle == crate::block::BlockLifecycle::Streaming)
        })
    }

    /// Records one painted frame's blocking-modal state and returns when the
    /// open modal appeared. Only an open that follows a painted frame without
    /// one is an entrance; a modal replacing another keeps its timestamp, and
    /// a modal already open on the very first frame has none.
    pub(crate) fn note_modal_frame(&mut self, modal_open: bool, now_ms: u64) -> Option<u64> {
        if !modal_open {
            self.modal_opened_ms = None;
        } else if self.frame_painted && !self.modal_was_open {
            self.modal_opened_ms = Some(now_ms);
        }
        self.modal_was_open = modal_open;
        self.frame_painted = true;
        self.modal_opened_ms
    }

    pub(crate) fn note_sheet_frame(&mut self, sheet_open: bool, now_ms: u64) -> Option<u64> {
        if !sheet_open {
            self.sheet_opened_ms = None;
        } else if self.frame_painted && !self.sheet_was_open {
            self.sheet_opened_ms = Some(now_ms);
        }
        self.sheet_was_open = sheet_open;
        self.sheet_opened_ms
    }

    pub(crate) fn sheet_opened_ms(&self) -> Option<u64> {
        self.sheet_opened_ms
    }

    pub(crate) fn modal_opened_ms(&self) -> Option<u64> {
        self.modal_opened_ms
    }

    /// Distinct `started_ms`/`ended_ms` stamps of `blocks` that are still
    /// inside a `window_ms` transition at `now_ms`, in no particular order.
    ///
    /// The stamps are scanned once per content revision. A later `now_ms`
    /// only narrows the window, so the stamps found at the scan time are a
    /// superset of the live ones at any later time; callers apply the same
    /// window test and get what a full scan would. A clock that moves back
    /// rescans.
    #[cfg(test)]
    pub(crate) fn transition_stamps(
        &mut self,
        blocks: &[Block],
        content_rev: u64,
        now_ms: u64,
        window_ms: u64,
    ) -> &[u64] {
        self.transition_stamps_incremental(blocks, content_rev, 0, u64::MAX, now_ms, window_ms)
    }

    pub(crate) fn transition_stamps_incremental(
        &mut self,
        blocks: &[Block],
        content_rev: u64,
        dirty_from: usize,
        dirty_base_content_rev: u64,
        now_ms: u64,
        window_ms: u64,
    ) -> &[u64] {
        let live = |stamp: &u64| stamp.saturating_add(window_ms) > now_ms;
        match &mut self.transition_stamps_memo {
            Some(memo) if memo.content_rev == content_rev && memo.now_ms == now_ms => {}
            Some(memo) if memo.content_rev == content_rev && memo.now_ms < now_ms => {
                memo.stamps.retain(live);
                memo.now_ms = now_ms;
            }
            Some(memo)
                if dirty_from > 0
                    && dirty_from <= blocks.len()
                    && memo.content_rev >= dirty_base_content_rev
                    && memo.now_ms <= now_ms =>
            {
                memo.stamps.retain(live);
                for block in &blocks[dirty_from..] {
                    for stamp in [block.started_ms, block.ended_ms].into_iter().flatten() {
                        if live(&stamp) && !memo.stamps.contains(&stamp) {
                            memo.stamps.push(stamp);
                        }
                    }
                }
                memo.content_rev = content_rev;
                memo.now_ms = now_ms;
            }
            slot => {
                let mut stamps: Vec<u64> = blocks
                    .iter()
                    .flat_map(|block| [block.started_ms, block.ended_ms])
                    .flatten()
                    .filter(live)
                    .collect();
                stamps.sort_unstable();
                stamps.dedup();
                *slot = Some(TransitionStamps {
                    content_rev,
                    now_ms,
                    stamps,
                });
            }
        }
        &self
            .transition_stamps_memo
            .as_ref()
            .expect("transition stamps populated")
            .stamps
    }

    /// Markdown row count sharing the parse with the render pass: the
    /// projection produced here is reused by `wrapped_body` callers within
    /// the same content generation (the streaming tail's hot path).
    pub(crate) fn markdown_rows(&mut self, block: &Block, text: &str, width: u16) -> usize {
        let projection = self.markdown_projection(block, text, width);
        if block.lifecycle != crate::block::BlockLifecycle::Streaming {
            return crate::markdown::projected_row_count(&projection, width);
        }
        // The prefix keeps its row count; only the tail is counted again.
        let (prefix_rows, gap) = self
            .streaming_prefixes
            .iter()
            .find(|prefix| prefix.identity == block.cache_identity() && prefix.width == width)
            .map_or((0, 0), |prefix| {
                let gap = usize::from(
                    prefix.open_fence.is_none()
                        && crate::markdown::needs_gap_between(&prefix.lines, &projection),
                );
                (prefix.rows, gap)
            });
        (prefix_rows + gap + crate::markdown::projected_rows_sum(&projection, width)).max(1)
    }

    /// Wrapped parts of a streaming assistant body: an `Arc` over the
    /// incrementally-wrapped stable prefix (never cloned when only the visible
    /// viewport slice is painted), an optional blank gap row before the tail,
    /// and the newly-rendered tail rows.
    pub(crate) fn streaming_body_parts(
        &mut self,
        block: &Block,
        text: &str,
        width: u16,
        styles: MarkdownStyles,
        indent: ratatui::text::Span<'static>,
    ) -> (
        Option<Arc<Vec<RatatuiLine<'static>>>>,
        bool,
        Arc<Vec<RatatuiLine<'static>>>,
    ) {
        let identity = block.cache_identity();
        let generation = block.content_generation();
        let tail = self.markdown_projection(block, text, width);
        let indent_rows = |rows: Vec<RatatuiLine<'static>>| -> Vec<RatatuiLine<'static>> {
            rows.into_iter()
                .map(|mut line| {
                    let mut spans = Vec::with_capacity(line.spans.len() + 1);
                    spans.push(indent.clone());
                    spans.append(&mut line.spans);
                    RatatuiLine::from(spans)
                })
                .collect()
        };
        let prefix_arc = if let Some(prefix) = self
            .streaming_prefixes
            .iter_mut()
            .find(|prefix| prefix.identity == identity && prefix.width == width)
            .filter(|prefix| !prefix.lines.is_empty())
        {
            let rebuild = prefix
                .wrapped
                .as_ref()
                .is_none_or(|(rendered, stored_indent, _, _)| {
                    !markdown_styles_equal(rendered, &styles) || stored_indent != &indent
                });
            if rebuild {
                let rendered = indent_rows(crate::markdown::render_projected(
                    &prefix.lines,
                    width,
                    styles,
                ));
                prefix.wrapped = Some((
                    styles,
                    indent.clone(),
                    prefix.lines.len(),
                    Arc::new(rendered),
                ));
            } else if let Some((_, _, wrapped_lines, wrapped_arc)) = &mut prefix.wrapped {
                if *wrapped_lines < prefix.lines.len() {
                    let extra = indent_rows(crate::markdown::render_projected(
                        &prefix.lines[*wrapped_lines..],
                        width,
                        styles,
                    ));
                    Arc::make_mut(wrapped_arc).extend(extra);
                    *wrapped_lines = prefix.lines.len();
                }
            }
            prefix
                .wrapped
                .as_ref()
                .map(|(_, _, _, arc)| Arc::clone(arc))
        } else {
            None
        };
        if let Some(memo) = self.streaming_tail_memo.iter().find(|memo| {
            memo.identity == identity
                && memo.generation == generation
                && memo.width == width
                && markdown_styles_equal(&memo.styles, &styles)
                && memo.indent == indent
        }) {
            return (prefix_arc, memo.gap, Arc::clone(&memo.lines));
        }
        let (gap, tail_lines) = if tail.is_empty() && prefix_arc.is_some() {
            (false, Arc::new(Vec::new()))
        } else {
            let gap = if prefix_arc.is_some() {
                self.streaming_prefixes
                    .iter()
                    .find(|prefix| prefix.identity == identity && prefix.width == width)
                    .is_some_and(|prefix| {
                        prefix.open_fence.is_none()
                            && crate::markdown::needs_gap_between(&prefix.lines, &tail)
                    })
            } else {
                false
            };
            let rendered =
                Arc::new(indent_rows(crate::markdown::render_projected(&tail, width, styles)));
            (gap, rendered)
        };
        if let Some(slot) = self
            .streaming_tail_memo
            .iter_mut()
            .find(|memo| memo.identity == identity && memo.width == width)
        {
            slot.generation = generation;
            slot.styles = styles;
            slot.indent = indent;
            slot.gap = gap;
            slot.lines = Arc::clone(&tail_lines);
        } else {
            if self.streaming_tail_memo.len() >= 2 {
                self.streaming_tail_memo.remove(0);
            }
            self.streaming_tail_memo.push(WrappedTailMemo {
                identity,
                generation,
                width,
                styles,
                indent,
                gap,
                lines: Arc::clone(&tail_lines),
            });
        }
        (prefix_arc, gap, tail_lines)
    }

    /// The wrapped body of the answer being written: the stable prefix is
    /// wrapped once per advance and reused, the tail is wrapped per
    /// generation. `indent` opens every row (the prose column).
    #[cfg(test)]
    pub(crate) fn streaming_body(
        &mut self,
        block: &Block,
        text: &str,
        width: u16,
        styles: MarkdownStyles,
        indent: ratatui::text::Span<'static>,
    ) -> Vec<RatatuiLine<'static>> {
        let (prefix, gap, tail) =
            self.streaming_body_parts(block, text, width, styles, indent.clone());
        let mut lines = prefix.map_or_else(Vec::new, |arc| arc.as_ref().clone());
        if gap {
            lines.push(RatatuiLine::from(vec![indent]));
        }
        lines.extend(tail.iter().cloned());
        lines
    }

    /// The shared parse result for a markdown body, deduplicated across the
    /// height probe and the render pass for the same (block, generation,
    /// width).
    pub(crate) fn markdown_projection(
        &mut self,
        block: &Block,
        text: &str,
        width: u16,
    ) -> Arc<Vec<LogicalLine>> {
        let key = (
            block.cache_identity(),
            block.content_generation(),
            width,
            block.lifecycle_tag(),
        );
        if let Some((_, projection)) = self.projections.iter().find(|(stored, _)| *stored == key) {
            return projection.clone();
        }
        let projection = if block.lifecycle == crate::block::BlockLifecycle::Streaming {
            self.streaming_projection(block.cache_identity(), text, width)
        } else {
            crate::markdown::project_markdown(text, width)
        };
        let projection = Arc::new(projection);
        if self.projections.len() >= SCRATCH_PROJECTION_SLOTS {
            self.projections.remove(0);
        }
        self.projections.push((key, projection.clone()));
        projection
    }

    /// The projection of the tail of a body still streaming: the stable
    /// prefix (see `markdown::stable_prefix_len`) stays projected from one
    /// flush to the next and only the growing tail is parsed again, so a long
    /// reply costs its tail per frame, not its whole length. Open fenced code
    /// blocks advance line-by-line and are replaced with a full parse once
    /// closed.
    fn store_streaming_prefix(&mut self, prefix: StreamingPrefix) {
        if let Some(pos) = self
            .streaming_prefixes
            .iter()
            .position(|stored| stored.identity == prefix.identity && stored.width == prefix.width)
        {
            self.streaming_prefixes.remove(pos);
        }
        if self.streaming_prefixes.len() >= 2 {
            self.streaming_prefixes.remove(0);
        }
        self.streaming_prefixes.push(prefix);
    }

    fn streaming_projection(&mut self, identity: u64, text: &str, width: u16) -> Vec<LogicalLine> {
        let existing_idx = self
            .streaming_prefixes
            .iter()
            .position(|prefix| prefix.identity == identity && prefix.width == width);
        let kept = existing_idx
            .map(|idx| self.streaming_prefixes.remove(idx))
            .filter(|prefix| {
                prefix.len <= text.len()
                    && text.is_char_boundary(prefix.len)
                    && prefix.open_fence.as_ref().is_none_or(|fence| {
                        fence.start == prefix.len
                            && fence.projected_end <= text.len()
                            && text.is_char_boundary(fence.projected_end)
                    })
            });
        let mut prefix = kept.unwrap_or_else(|| StreamingPrefix {
            identity,
            width,
            len: 0,
            lines: Vec::new(),
            rows: 0,
            open_fence: None,
            wrapped: None,
        });

        if let Some(mut fence) = prefix.open_fence.take() {
            let remaining = &text[fence.projected_end..];
            let closing = remaining
                .split_inclusive('\n')
                .any(|line| crate::markdown::is_closing_fence_line(line, fence.marker));
            if closing {
                prefix.lines.truncate(fence.lines_start);
                prefix.rows = fence.rows_before_fence;
                if let Some((_, _, wrapped_lines, wrapped_arc)) = &mut prefix.wrapped {
                    if *wrapped_lines > fence.lines_start {
                        Arc::make_mut(wrapped_arc).truncate(fence.rows_before_fence);
                        *wrapped_lines = fence.lines_start;
                    }
                }
                prefix.len = fence.start;
            } else {
                if let Some(last_nl) = remaining.rfind('\n') {
                    let complete = &remaining[..=last_nl];
                    let old_len = prefix.lines.len();
                    for line in complete.split_inclusive('\n') {
                        prefix.lines.push(crate::markdown::project_open_fence_line(
                            line,
                            fence.indent,
                            fence.diff,
                        ));
                    }
                    fence.projected_end += complete.len();
                    prefix.rows +=
                        crate::markdown::projected_rows_sum(&prefix.lines[old_len..], width);
                }
                let tail = crate::markdown::project_open_fence_tail(
                    &text[fence.projected_end..],
                    fence.indent,
                    fence.diff,
                    fence.marker,
                );
                prefix.open_fence = Some(fence);
                self.store_streaming_prefix(prefix);
                return tail;
            }
        }

        let advance = crate::markdown::stable_prefix_len(&text[prefix.len..]);
        if advance > 0 {
            let start = prefix.len;
            let old_len = prefix.lines.len();
            crate::markdown::append_projection(
                &mut prefix.lines,
                crate::markdown::project_markdown(&text[start..start + advance], width),
            );
            prefix.len += advance;
            prefix.rows += crate::markdown::projected_rows_sum(&prefix.lines[old_len..], width);
        }

        if let Some(start_info) = crate::markdown::parse_open_fence_start(&text[prefix.len..]) {
            let after_header = &text[prefix.len + start_info.header_len..];
            let has_close = after_header
                .split_inclusive('\n')
                .any(|line| crate::markdown::is_closing_fence_line(line, start_info.marker));
            if !has_close {
                let lines_start = prefix.lines.len();
                let rows_before_fence = prefix.rows;
                if crate::markdown::projection_ends_with_text(&prefix.lines) {
                    prefix.lines.push(LogicalLine::default());
                }
                if let Some(label) = start_info.label.as_deref() {
                    prefix.lines.push(crate::markdown::code_label_line(label));
                }
                let mut projected_end = prefix.len + start_info.header_len;
                if let Some(last_nl) = after_header.rfind('\n') {
                    let complete = &after_header[..=last_nl];
                    for line in complete.split_inclusive('\n') {
                        prefix.lines.push(crate::markdown::project_open_fence_line(
                            line,
                            start_info.indent,
                            start_info.diff,
                        ));
                    }
                    projected_end += complete.len();
                }
                prefix.rows +=
                    crate::markdown::projected_rows_sum(&prefix.lines[lines_start..], width);
                prefix.open_fence = Some(OpenFence {
                    start: prefix.len,
                    lines_start,
                    rows_before_fence,
                    marker: start_info.marker,
                    indent: start_info.indent,
                    diff: start_info.diff,
                    projected_end,
                });
                let tail = crate::markdown::project_open_fence_tail(
                    &text[projected_end..],
                    start_info.indent,
                    start_info.diff,
                    start_info.marker,
                );
                self.store_streaming_prefix(prefix);
                return tail;
            }
        }

        let tail = crate::markdown::project_markdown(&text[prefix.len..], width);
        self.store_streaming_prefix(prefix);
        tail
    }

    pub(crate) fn cached_streaming_thinking_rows(
        &mut self,
        block: &Block,
        text: &str,
        width: u16,
    ) -> usize {
        let key = (
            block.cache_identity(),
            block.content_generation(),
            width,
            BodyKind::Thinking.tag(),
        );
        if let Some((_, raw)) = self
            .scratch_raw_bodies
            .iter()
            .find(|(stored, _)| *stored == key)
        {
            if let ScratchRawBody::Thinking(rows) = raw.as_ref() {
                return rows.len();
            }
        }
        let rows = crate::thought::body_rows(text, thinking_body_width(width));
        let count = rows.len();
        self.store_scratch_raw_body(key, ScratchRawBody::Thinking(rows));
        count
    }

    pub(crate) fn cached_streaming_tool_rows(
        &mut self,
        block: &Block,
        state: &crate::block::ToolState,
        width: u16,
    ) -> usize {
        let key = (
            block.cache_identity(),
            block.content_generation(),
            width,
            BodyKind::ToolOutput.tag(),
        );
        if let Some((_, raw)) = self
            .scratch_raw_bodies
            .iter()
            .find(|(stored, _)| *stored == key)
        {
            if let ScratchRawBody::ToolOutput(rows) = raw.as_ref() {
                return rows.len().max(1);
            }
        }
        let body_width = width.saturating_sub(4).max(1);
        let diff_rows = state.diff_rows();
        let rows: Vec<(String, Option<crate::block::DiffRowKind>)> = state
            .expanded_body()
            .split('\n')
            .enumerate()
            .flat_map(|(index, source)| {
                let kind = diff_rows.get(index).map(|(kind, _)| *kind);
                crate::markdown::render_plain(source, body_width)
                    .into_iter()
                    .map(move |row| (crate::markdown::pad_cells(&row, body_width as usize), kind))
            })
            .collect();
        let count = rows.len().max(1);
        self.store_scratch_raw_body(key, ScratchRawBody::ToolOutput(rows));
        count
    }

    pub(crate) fn scratch_raw_body(
        &self,
        block: &Block,
        kind: BodyKind,
        width: u16,
    ) -> Option<Arc<ScratchRawBody>> {
        let key = (
            block.cache_identity(),
            block.content_generation(),
            width,
            kind.tag(),
        );
        self.scratch_raw_bodies
            .iter()
            .find(|(stored, _)| *stored == key)
            .map(|(_, body)| Arc::clone(body))
    }

    fn store_scratch_raw_body(&mut self, key: BodyKey, body: ScratchRawBody) {
        if self.scratch_raw_bodies.len() >= SCRATCH_BODY_SLOTS {
            self.scratch_raw_bodies.remove(0);
        }
        self.scratch_raw_bodies.push((key, Arc::new(body)));
    }

    /// Row count reusing whichever body store applies: a hit returns the
    /// stored line count, a miss falls back to `count` — never produces a
    /// body just to measure it.
    pub(crate) fn cached_body_rows(
        &mut self,
        block: &Block,
        kind: BodyKind,
        width: u16,
        cacheable: bool,
        count: impl FnOnce() -> usize,
    ) -> usize {
        let key = (
            block.cache_identity(),
            block.content_generation(),
            width,
            kind.tag(),
        );
        if cacheable {
            if let Some(body) = self.bodies.get(&key) {
                return body.len();
            }
        } else if let Some((_, body)) = self
            .scratch_bodies
            .iter()
            .find(|(stored, _)| *stored == key)
        {
            return body.len();
        }
        count()
    }

    /// Transcript search results, recomputed only when the query, filter or
    /// block set changes — the open search bar no longer rescans every frame.
    pub(crate) fn search_matches(
        &mut self,
        blocks: &[Block],
        query: &str,
        filter: SearchFilter,
        content_rev: u64,
    ) -> (Arc<[usize]>, Arc<std::collections::HashSet<BlockId>>) {
        memoized(
            &mut self.search_memo,
            (query.to_owned(), filter, content_rev),
            || {
                let indices: Arc<[usize]> =
                    crate::inspector::search_match_indices_filtered(blocks, query, filter).into();
                let ids: std::collections::HashSet<BlockId> = indices
                    .iter()
                    .filter_map(|index| blocks.get(*index).map(|block| block.id.clone()))
                    .collect();
                (indices, Arc::new(ids))
            },
        )
        .clone()
    }

    /// Foldable block under the stable scroll anchor; the O(n) probe is
    /// skipped while (content, fold, scroll mode) are unchanged.
    pub(crate) fn selected_block(&mut self, state: &AppState) -> Option<BlockId> {
        memoized(
            &mut self.selected_memo,
            (
                state.revisions.content,
                state.revisions.fold,
                state.scroll.mode.clone(),
                state.scroll.pointer,
            ),
            || state.selected_block_id().cloned(),
        )
        .clone()
    }

    /// The most recent collapsed tool-group leader while a run is active.
    /// Keyed by the revisions so a spinner frame does not rescan, and a tool
    /// joining the group does.
    pub(crate) fn tool_group_leader(
        &mut self,
        blocks: &[Block],
        content_rev: u64,
        fold_rev: u64,
    ) -> Option<BlockId> {
        memoized(&mut self.tool_leader_memo, (content_rev, fold_rev), || {
            crate::runtime::last_collapsed_tool_group_leader(blocks)
        })
        .clone()
    }

    /// Composer display snapshot keyed by composer revision and width; the
    /// O(draft) rebuild only runs after an actual edit or resize.
    pub(crate) fn composer_snapshot(
        &mut self,
        composer: &Composer,
        width: u16,
    ) -> &DisplaySnapshot {
        memoized(
            &mut self.composer_memo,
            (composer.revision(), width),
            || composer.display_snapshot(width as usize),
        )
    }

    /// Slash completion matches; the filter runs only when the query or the
    /// skill list changes, not per frame while the popup is open.
    pub(crate) fn slash_matches(&mut self, state: &AppState, query: &str) -> Arc<Vec<String>> {
        memoized(
            &mut self.slash_memo,
            (query.to_owned(), state.skills_revision()),
            || Arc::new(crate::reducer::slash_matches_with_skills(state, query)),
        )
        .clone()
    }

    /// Flattened model-overlay rows keyed by (filter, collapsed, catalogs).
    pub(crate) fn model_rows(
        &mut self,
        overlay: &ModelOverlay,
        catalogs: &crate::app::ModelCatalogs<'_>,
        catalog_rev: u64,
    ) -> Arc<Vec<ModelRow>> {
        memoized(
            &mut self.model_rows_memo,
            (overlay.filter.clone(), overlay.collapsed, catalog_rev),
            || Arc::new(overlay.rows(catalogs)),
        )
        .clone()
    }

    /// Inspector panel lines keyed by (kind, content, status, wall second,
    /// width, palette) — the open inspector no longer rescans the transcript
    /// per frame. `None` renders the run summary.
    pub(crate) fn inspector_lines(
        &mut self,
        state: &AppState,
        kind: Option<InspectorKind>,
        palette: &crate::runtime::Palette,
        width: u16,
        palette_key: InspectorPaletteKey,
    ) -> Arc<Vec<RatatuiLine<'static>>> {
        let base = inspector_memo_base_key(state, kind, width);
        let key = (base, palette_key);
        if let Some((stored, lines)) = &self.inspector_memo {
            if *stored == key {
                return lines.clone();
            }
        }
        let lines = Arc::new(match kind {
            Some(kind) => crate::runtime::inspector_lines(state, kind, palette, width),
            None => crate::runtime::run_inspector_lines(state, palette, width),
        });
        // Color changes cannot change wrapping or row count; replacing the
        // styled projection keeps the same semantic key available to probes.
        self.inspector_memo = Some((key, lines.clone()));
        lines
    }

    /// Returns the current inspector projection and its palette-independent
    /// row count. Existing semantic input reuses the stored count even when a
    /// renderer palette changed, so keyboard navigation never rebuilds rows.
    pub(crate) fn inspector_line_metrics(
        &mut self,
        state: &AppState,
        kind: Option<InspectorKind>,
        palette: &crate::runtime::Palette,
        width: u16,
        palette_key: InspectorPaletteKey,
    ) -> Arc<Vec<RatatuiLine<'static>>> {
        let base = inspector_memo_base_key(state, kind, width);
        if let Some((stored, lines)) = &self.inspector_memo {
            if stored.0 == base {
                return lines.clone();
            }
        }
        let lines = Arc::new(match kind {
            Some(kind) => crate::runtime::inspector_lines(state, kind, palette, width),
            None => crate::runtime::run_inspector_lines(state, palette, width),
        });
        self.inspector_memo = Some(((base, palette_key), lines.clone()));
        lines
    }

    /// Command palette matches keyed by query; the filter over the static
    /// command list runs once per edit, not per frame.
    pub(crate) fn palette_matches(&mut self, query: &str) -> Arc<Vec<&'static str>> {
        memoized(&mut self.palette_memo, query.to_owned(), || {
            Arc::new(crate::reducer::palette_matches(query))
        })
        .clone()
    }

    /// Lookup for the per-block rendered-lines memo. The produce step needs
    /// `&mut WrapCache`, so get/store are split instead of a `memoized` call.
    pub(crate) fn get_block_lines(
        &mut self,
        key: &BlockLinesKey,
        streaming: bool,
    ) -> Option<Arc<Vec<RatatuiLine<'static>>>> {
        if streaming {
            return self
                .streaming_line_memos
                .iter()
                .find(|(stored, _)| stored == key)
                .map(|(_, lines)| Arc::clone(lines));
        }
        if let Some(lines) = self.block_line_memos.get(key) {
            return Some(lines.clone());
        }
        // Oversized stable entries live in the slots below.
        self.streaming_line_memos
            .iter()
            .find(|(stored, _)| stored == key)
            .map(|(_, lines)| Arc::clone(lines))
    }

    /// Stores produced block lines under `key`. Entries too large for the
    /// LRU's budget share the few slots of blocks still being written, so a
    /// long visible answer is not rebuilt on every frame.
    pub(crate) fn store_block_lines(
        &mut self,
        key: BlockLinesKey,
        lines: Vec<RatatuiLine<'static>>,
        streaming: bool,
    ) -> Arc<Vec<RatatuiLine<'static>>> {
        let lines = Arc::new(lines);
        let bytes = if streaming {
            0
        } else {
            cached_lines_bytes(&lines)
        };
        if streaming || bytes > MAX_CACHED_BLOCK_LINES_BYTES {
            // A block being written replaces its own previous generation.
            self.streaming_line_memos
                .retain(|(stored, _)| stored.0 != key.0);
            if self.streaming_line_memos.len() >= STREAMING_LINE_SLOTS {
                self.streaming_line_memos.remove(0);
            }
            self.streaming_line_memos.push((key, Arc::clone(&lines)));
            return lines;
        }
        self.block_line_memos.insert(key, lines.clone(), bytes);
        lines
    }

    /// Footer rows keyed by every input `footer_lines` reads — revisions plus
    /// the raw values, so nothing can serve stale rows.
    pub(crate) fn footer_lines(
        &mut self,
        state: &AppState,
        width: u16,
        rows: u16,
        activity_visible: bool,
    ) -> Arc<Vec<String>> {
        let key = FooterKey {
            working: state.working,
            prompt_preparing: state.prompt_is_busy(),
            mode: state.mode,
            pinned: state.scroll.is_pinned(),
            unseen: state.scroll.unseen,
            authenticated: state.authenticated,
            activity: state
                .activity
                .as_ref()
                .map(|activity| activity.phase.clone()),
            retry: state.retry.clone(),
            cancellation: state.cancellation,
            last_execution: state.last_execution.clone(),
            retry_second: if !activity_visible && state.retry.is_some() {
                state.clock.elapsed_ms / 1_000
            } else {
                0
            },
            context_tokens: state.context_tokens,
            context_window_tokens: state.context_window_tokens,
            content_rev: state.revisions.content,
            status_rev: state.revisions.status,
            width,
            rows,
            activity_visible,
        };
        memoized(&mut self.footer_memo, key, || {
            Arc::new(crate::view_model::footer_lines(
                state,
                width as usize,
                rows,
                activity_visible,
            ))
        })
        .clone()
    }

    pub(crate) fn remember_heights(&mut self, pending: Vec<(HeightKey, usize)>) {
        for (key, height) in pending {
            self.heights.insert(key, height);
        }
    }

    // Tag 3 measures only a grouped thinking member's body. It must not alias
    // standalone fold tags (0/1/2), which include headings/boundaries.
    pub(crate) fn thinking_body_height(
        &mut self,
        block: &Block,
        width: u16,
        pending: &mut Vec<(HeightKey, usize)>,
    ) -> usize {
        let key = (
            block.cache_identity(),
            block.content_generation(),
            width,
            3,
            block.lifecycle_tag(),
        );
        if let Some(height) = self.heights.get(&key) {
            return *height;
        }
        self.height_misses = self.height_misses.saturating_add(1);
        let height = match block.kind() {
            BlockKind::Thinking(text) => {
                crate::thought::body_row_count(text, thinking_body_width(width))
            }
            _ => 1,
        };
        pending.push((key, height));
        height
    }

    pub fn height_misses(&self) -> u64 {
        self.height_misses
    }

    pub fn body_hits(&self) -> u64 {
        self.body_hits
    }

    pub fn body_misses(&self) -> u64 {
        self.body_misses
    }

    pub fn body_bypasses(&self) -> u64 {
        self.body_bypasses
    }

    pub fn body_oversized_skips(&self) -> u64 {
        self.body_oversized_skips
    }

    pub fn body_evictions(&self) -> u64 {
        self.bodies.evictions()
    }

    pub fn body_retained_bytes(&self) -> usize {
        self.bodies.retained_bytes()
    }

    /// Looks up the cached wrapped body for a stable block, or computes and
    /// stores it via `produce` on a miss. Non-cacheable blocks (streaming or
    /// oversized) reuse a small scratch slot per content generation so the
    /// streaming tail wraps once per frame rather than once per use.
    pub fn wrapped_body<F, G>(
        &mut self,
        block: &crate::block::Block,
        kind: BodyKind,
        width: u16,
        cacheable: bool,
        produce: F,
        weight: G,
    ) -> Arc<Vec<RatatuiLine<'static>>>
    where
        F: FnOnce() -> Vec<RatatuiLine<'static>>,
        G: Fn(&[RatatuiLine<'static>]) -> usize,
    {
        let key = (
            block.cache_identity(),
            block.content_generation(),
            width,
            kind.tag(),
        );
        if !cacheable {
            if let Some((_, body)) = self
                .scratch_bodies
                .iter()
                .find(|(stored, _)| *stored == key)
            {
                self.body_hits = self.body_hits.saturating_add(1);
                return Arc::clone(body);
            }
            self.body_bypasses = self.body_bypasses.saturating_add(1);
            let body = Arc::new(produce());
            if self.scratch_bodies.len() >= SCRATCH_BODY_SLOTS {
                self.scratch_bodies.remove(0);
            }
            self.scratch_bodies.push((key, Arc::clone(&body)));
            return body;
        }
        if let Some(body) = self.bodies.get(&key) {
            self.body_hits = self.body_hits.saturating_add(1);
            return Arc::clone(body);
        }
        // A stable body too large for the LRU waits in a scratch slot.
        if let Some((_, body)) = self
            .scratch_bodies
            .iter()
            .find(|(stored, _)| *stored == key)
        {
            self.body_hits = self.body_hits.saturating_add(1);
            return Arc::clone(body);
        }
        self.body_misses = self.body_misses.saturating_add(1);
        let produced = produce();
        let bytes = weight(&produced);
        let body = Arc::new(produced);
        if bytes <= MAX_CACHED_BODY_BYTES {
            self.bodies.insert(key, Arc::clone(&body), bytes);
        } else {
            // Too large for the shared budget, but wrapping it again on
            // every frame it is visible costs milliseconds per frame: it
            // takes a scratch slot until newer oversized bodies push it out.
            self.body_oversized_skips = self.body_oversized_skips.saturating_add(1);
            if self.scratch_bodies.len() >= SCRATCH_BODY_SLOTS {
                self.scratch_bodies.remove(0);
            }
            self.scratch_bodies.push((key, Arc::clone(&body)));
        }
        body
    }
}

const MAX_BODY_CACHE_ENTRIES: usize = 4_096;
const MAX_BODY_CACHE_BYTES: usize = 16 * 1024 * 1024;
const MAX_CACHED_BODY_BYTES: usize = 128 * 1024;

/// Approximate retained heap size of a wrapped body: struct sizes plus the
/// heap bytes of every owned span string. Good enough for the global budget;
/// a bare `size_of::<Vec<_>>()` would undercount the dominant allocation.
pub(crate) fn cached_lines_bytes(lines: &[RatatuiLine<'static>]) -> usize {
    lines.iter().fold(0usize, |total, line| {
        total
            .saturating_add(std::mem::size_of::<RatatuiLine<'static>>())
            .saturating_add(line.spans.iter().fold(0usize, |sum, span| {
                sum.saturating_add(std::mem::size_of::<ratatui::text::Span<'static>>())
                    .saturating_add(span.content.len())
            }))
    })
}

impl Default for WrapCache {
    fn default() -> Self {
        Self {
            painted_selection: None,
            selection_scroll_anchor: None,
            selection_regions: [None, None],
            heights: BoundedCache::new(16_384),
            height_misses: 0,
            bodies: WeightedCache::new(MAX_BODY_CACHE_ENTRIES, MAX_BODY_CACHE_BYTES),
            last_scrollbar_active: false,
            scratch_bodies: Vec::new(),
            scratch_raw_bodies: Vec::new(),
            projections: Vec::new(),
            streaming_prefixes: Vec::new(),
            streaming_tail_memo: Vec::new(),
            height_indexes: HashMap::new(),
            search_memo: None,
            selected_memo: None,
            tool_leader_memo: None,
            composer_memo: None,
            slash_memo: None,
            model_rows_memo: None,
            theme_palette_memo: None,
            palette_memo: None,
            streaming_blocks_memo: None,
            transition_stamps_memo: None,
            streaming_line_memos: Vec::new(),
            frame_painted: false,
            modal_was_open: false,
            modal_opened_ms: None,
            sheet_was_open: false,
            sheet_opened_ms: None,
            block_line_memos: WeightedCache::new(MAX_BLOCK_LINE_MEMOS, MAX_BLOCK_LINE_MEMO_BYTES),
            footer_memo: None,
            approval_metrics_memo: None,
            inspector_memo: None,
            body_hits: 0,
            body_misses: 0,
            body_bypasses: 0,
            body_oversized_skips: 0,
        }
    }
}

#[cfg(test)]
mod height_cache_tests {
    use super::*;
    use crate::block::{Block, BlockKind, BlockLifecycle};

    #[test]
    fn streaming_body_matches_the_whole_body_at_every_length() {
        use ratatui::style::Style;
        use ratatui::text::Span;
        let text = "# Título\n\nPrimeiro parágrafo com várias palavras para quebrar na largura.\n\n```rust\nfn main() {}\n```\n\n```diff\n+added\n-removed\n context\n```\n\nPara\n\n  ```rust\n  code\n  ```\n\n  ```diff\n  +added\n  -removed\n  ```\n\n ```rust\n one\n ```\n\n   ~~~\n   three\n   ~~~\n\n  ```rust\n\tcode\n  ```\n\n   ```rust\n \tcode\n   ```\n\n  ```rust\n  \tcode\n  ```\n\n  ```rust\n  code\tmore\n  ```\n\n  ```diff\n\t+added\n  ```\n\n- item um\n- item dois com texto\n\n- item três solto\n\n- item\n\n  ```rust\n  code\n  ```\n\n- a\n\n  ---\n\n- b\n\n- c\n\n  # heading\n\n- d\n\n> citação\n\nParágrafo final.";
        let styles = MarkdownStyles {
            text: Style::default(),
            h1: Style::default(),
            h2: Style::default(),
            h3: Style::default(),
            link: Style::default(),
            code: Style::default(),
            code_block: Style::default(),
            code_rail: Style::default(),
            show_code_rail: false,
            code_label: Style::default(),
            diff_add: Style::default(),
            diff_remove: Style::default(),
            diff_add_bg: Style::default(),
            diff_remove_bg: Style::default(),
            quote: Style::default(),
        };
        let indent = Span::styled("    ", Style::default());
        let width = 24;
        let mut cache = WrapCache::default();
        let mut block = Block::new(
            "a".to_owned(),
            BlockKind::Assistant(String::new()),
            BlockLifecycle::Streaming,
        );
        let mut written = 0;
        for end in (1..=text.len()).filter(|end| text.is_char_boundary(*end)) {
            block.append_text(&text[written..end]);
            written = end;
            let slice = &text[..end];
            let rows = cache.markdown_rows(&block, slice, width);
            let lines = cache.streaming_body(&block, slice, width, styles, indent.clone());
            let whole = crate::markdown::project_markdown(slice, width);
            let expected: Vec<String> = crate::markdown::render_projected(&whole, width, styles)
                .into_iter()
                .map(|line| {
                    let mut spans = vec![indent.clone()];
                    spans.extend(line.spans);
                    format!("{:?}", RatatuiLine::from(spans))
                })
                .collect();
            let produced: Vec<String> = lines.iter().map(|line| format!("{line:?}")).collect();
            // A block that just opened (a fence with nothing after it yet)
            // projects a gap row in the whole that the split has not seen; it
            // settles on the next flush, so trailing blank rows are not compared.
            let settled = |rows: &[String]| -> Vec<String> {
                let blank = format!("{:?}", RatatuiLine::from(vec![indent.clone()]));
                let mut rows = rows.to_vec();
                while rows.last().is_some_and(|row| *row == blank) {
                    rows.pop();
                }
                rows
            };
            assert_eq!(
                settled(&produced),
                settled(&expected),
                "body of {end} bytes"
            );
            assert_eq!(lines.len(), rows, "measured vs painted rows of {end} bytes");
            assert!(
                rows.abs_diff(crate::markdown::projected_row_count(&whole, width)) <= 1,
                "rows of {end} bytes"
            );
        }
    }

    #[test]
    fn grouped_thinking_heights_reuse_and_invalidate_per_member() {
        let mut blocks: Vec<_> = (0..3)
            .map(|index| {
                Block::new(
                    format!("t{index}"),
                    BlockKind::Thinking("ação 日本語\n👩‍💻".into()),
                    BlockLifecycle::Complete,
                )
            })
            .collect();
        blocks[0].fold = crate::block::FoldState::Expanded;
        let mut cache = WrapCache::default();
        let expected = |blocks: &[Block], width: u16| {
            1 + blocks
                .iter()
                .map(|block| match block.kind() {
                    BlockKind::Thinking(text) => {
                        crate::thought::body_row_count(text, super::thinking_body_width(width))
                            as u64
                    }
                    _ => unreachable!(),
                })
                .sum::<u64>()
        };
        for width in [12, 12, 20, 12] {
            assert_eq!(
                HeightIndex::build(&blocks, width, &mut cache).total_rows,
                expected(&blocks, width)
            );
        }
        assert_eq!(cache.height_misses(), 6);
        blocks[1].append_text("\nnew row");
        assert_eq!(
            HeightIndex::build(&blocks, 12, &mut cache).total_rows,
            expected(&blocks, 12)
        );
        assert_eq!(cache.height_misses(), 7);
        blocks[0].fold = crate::block::FoldState::Collapsed;
        assert_eq!(HeightIndex::build(&blocks, 12, &mut cache).total_rows, 1);
        blocks[0].fold = crate::block::FoldState::Expanded;
        assert_eq!(
            HeightIndex::build(&blocks, 12, &mut cache).total_rows,
            expected(&blocks, 12)
        );
        assert_eq!(cache.height_misses(), 7);
        // A standalone heading must not reuse the grouped body-only height.
        assert_eq!(
            HeightIndex::build(&blocks[..1], 12, &mut cache).total_rows,
            block_height(&blocks[0], 12, &mut cache) as u64
        );
        let replacement = blocks[1].clone();
        blocks[1] = replacement;
        HeightIndex::build(&blocks, 12, &mut cache);
        assert_eq!(cache.height_misses(), 9);
    }

    #[test]
    fn grouped_thinking_eviction_preserves_exact_heights() {
        let mut blocks: Vec<_> = (0..5)
            .map(|index| {
                Block::new(
                    format!("t{index}"),
                    BlockKind::Thinking("line\n".into()),
                    BlockLifecycle::Complete,
                )
            })
            .collect();
        blocks[0].fold = crate::block::FoldState::Expanded;
        let mut cache = WrapCache {
            heights: BoundedCache::new(4),
            ..WrapCache::default()
        };
        for _ in 0..3 {
            assert_eq!(HeightIndex::build(&blocks, 80, &mut cache).total_rows, 11);
            assert_eq!(cache.heights.len(), 4);
        }
        assert_eq!(
            cache.height_misses(),
            7,
            "deferred insertion avoids a cascade of misses"
        );
    }

    #[test]
    fn retains_both_active_widths_without_recurring_misses() {
        let blocks: Vec<_> = (0..8_192)
            .map(|index| {
                Block::new(
                    format!("block-{index}"),
                    BlockKind::Assistant("one line".into()),
                    BlockLifecycle::Complete,
                )
            })
            .collect();
        let mut cache = WrapCache::default();

        HeightIndex::build(&blocks, 80, &mut cache);
        assert_eq!(cache.height_misses(), 8_192);
        HeightIndex::build(&blocks, 79, &mut cache);
        assert_eq!(cache.height_misses(), 16_384);

        HeightIndex::build(&blocks, 80, &mut cache);
        HeightIndex::build(&blocks, 79, &mut cache);
        assert_eq!(
            cache.height_misses(),
            16_384,
            "both active viewport widths should remain cached"
        );
    }

    #[test]
    fn metrics_finds_last_visible_foldable_across_viewports() {
        let mut cache = WrapCache::default();
        let mut blocks: Vec<Block> = (0..200)
            .map(|index| {
                Block::new(
                    format!("a{index}"),
                    BlockKind::Assistant("line".into()),
                    BlockLifecycle::Complete,
                )
            })
            .collect();
        for index in [60usize, 198] {
            blocks[index] = Block::new(
                format!("fold-{index}"),
                BlockKind::Thinking("t".into()),
                BlockLifecycle::Complete,
            );
        }
        let index = HeightIndex::build(&blocks, 80, &mut cache);
        let last_foldable = |block: &Block| {
            index
                .metrics(
                    &FollowMode::Pinned(ScrollAnchor {
                        block_id: block.id.clone(),
                        row_offset: 0,
                    }),
                    10,
                )
                .last_visible_foldable_anchor
                .map(|anchor| anchor.block_id)
        };
        assert_eq!(last_foldable(&blocks[0]), None);
        assert_eq!(last_foldable(&blocks[59]), Some(blocks[60].id.clone()));
        assert_eq!(last_foldable(&blocks[60]), Some(blocks[60].id.clone()));
        assert_eq!(last_foldable(&blocks[61]), None);
        assert_eq!(last_foldable(&blocks[199]), Some(blocks[198].id.clone()));
    }

    #[test]
    fn streaming_probe_memoizes_on_content_revision() {
        let mut cache = WrapCache::default();
        let mut blocks = vec![Block::new(
            "a",
            BlockKind::Assistant("x".into()),
            BlockLifecycle::Complete,
        )];
        assert!(!cache.has_streaming_block(&blocks, 1));
        blocks[0].lifecycle = BlockLifecycle::Streaming;
        assert!(!cache.has_streaming_block(&blocks, 1));
        assert!(cache.has_streaming_block(&blocks, 2));
    }

    #[test]
    fn body_cache_evicts_by_bytes_and_counts_bypasses() {
        let mut cache = WrapCache::default();
        let block = || {
            Block::new(
                String::from("stable"),
                BlockKind::Assistant("hello".into()),
                BlockLifecycle::Complete,
            )
        };
        // Streaming content bypasses the cache and never stores a derivation.
        let mut streaming = block();
        streaming.lifecycle = BlockLifecycle::Streaming;
        let produced = cache.wrapped_body(
            &streaming,
            BodyKind::Assistant,
            80,
            false,
            || vec![RatatuiLine::from("streaming")],
            cached_lines_bytes,
        );
        assert_eq!(produced.len(), 1);
        assert_eq!(cache.body_bypasses(), 1);
        assert_eq!(cache.body_hits(), 0);
        assert!(cache.bodies.is_empty());

        // A stable block caches its body and hits on the second lookup.
        let stable = block();
        let first = cache.wrapped_body(
            &stable,
            BodyKind::Assistant,
            80,
            true,
            || vec![RatatuiLine::from("stable")],
            cached_lines_bytes,
        );
        assert_eq!(first.len(), 1);
        assert_eq!(cache.body_misses(), 1);
        let second = cache.wrapped_body(
            &stable,
            BodyKind::Assistant,
            80,
            true,
            || vec![RatatuiLine::from("should not be produced")],
            cached_lines_bytes,
        );
        assert_eq!(second[0], RatatuiLine::from("stable"));
        assert_eq!(cache.body_hits(), 1);
        assert!(cache.body_retained_bytes() > 0);
    }

    #[test]
    fn incremental_height_index_matches_full_build_across_mutations() {
        let mut state = AppState::new();
        for turn in 0..4 {
            state.apply_event(crate::api::UiEvent::UserMessageAdded {
                text: format!("pergunta {turn}"),
            });
            state.apply_event(crate::api::UiEvent::ThinkingStarted);
            state.apply_event(crate::api::UiEvent::ThinkingDelta {
                text: format!("pensando {turn}"),
            });
            state.apply_event(crate::api::UiEvent::ThinkingEnded);
            for call in 0..3 {
                let batch_id = crate::api::ToolBatchId(format!("b-{turn}").into());
                let call_id = crate::api::ToolCallId(format!("c-{turn}-{call}").into());
                state.apply_event(crate::api::UiEvent::ToolStarted {
                    batch_id: batch_id.clone(),
                    call_id: call_id.clone(),
                    name: "read".into(),
                    arguments_summary: format!("src/f{call}.rs"),
                });
                state.apply_event(crate::api::UiEvent::ToolEnded {
                    batch_id,
                    call_id,
                    name: "read".into(),
                    success: true,
                    duration_ms: 5,
                });
            }
            state.apply_event(crate::api::UiEvent::AssistantDelta {
                text: format!("resposta {turn}"),
            });
            state.apply_event(crate::api::UiEvent::AssistantEnded);
        }

        let mut inc_cache = WrapCache::default();
        let initial = inc_cache.height_index(
            state.blocks(),
            state.revisions.content,
            state.revisions.fold,
            80,
            state.dirty_from_block(),
            state.dirty_base_content_rev(),
        );
        assert_eq!(
            initial.total_rows,
            HeightIndex::build(state.blocks(), 80, &mut WrapCache::default()).total_rows
        );
        state.clear_dirty_from_block();

        // Append a new streaming assistant turn and verify incremental == full build.
        state.apply_event(crate::api::UiEvent::UserMessageAdded {
            text: "última".into(),
        });
        for chunk in ["linha 1\n", "linha 2\n", "linha 3"] {
            state.apply_event(crate::api::UiEvent::AssistantDelta { text: chunk.into() });
            let inc = inc_cache.height_index(
                state.blocks(),
                state.revisions.content,
                state.revisions.fold,
                80,
                state.dirty_from_block(),
                state.dirty_base_content_rev(),
            );
            let full = HeightIndex::build(state.blocks(), 80, &mut WrapCache::default());
            assert_eq!(inc.total_rows, full.total_rows);
            assert_eq!(inc.len(), full.len());
            for span_idx in 0..full.len() {
                assert_eq!(inc.entry(span_idx).0, full.entry(span_idx).0);
                assert_eq!(inc.entry_start(span_idx), full.entry_start(span_idx));
            }
            for block in state.blocks() {
                assert_eq!(
                    inc.prefix_for_block(&block.id),
                    full.prefix_for_block(&block.id)
                );
            }
            state.clear_dirty_from_block();
        }
    }

    #[test]
    fn streaming_scratch_raw_bodies_populate_during_height_probe() {
        let mut cache = WrapCache::default();
        let mut thinking = Block::new(
            "t1",
            BlockKind::Thinking("**Título**\n\ncorpo longo".into()),
            BlockLifecycle::Streaming,
        );
        thinking.fold = crate::block::FoldState::Expanded;

        let mut tool = Block::new(
            "tool1",
            BlockKind::Tool(crate::block::ToolState {
                name: "patch".into(),
                edit_diff: Some(slim_core::ToolEditDiff {
                    path: "a.rs".into(),
                    hunks: vec![slim_core::ToolEditHunk {
                        start_line: 1,
                        removed: vec!["old".into()],
                        added: vec!["new".into()],
                    }],
                    truncated: false,
                }),
                ..crate::block::ToolState::default()
            }),
            BlockLifecycle::Streaming,
        );
        tool.fold = crate::block::FoldState::Expanded;

        let blocks = [thinking, tool];
        let _ = HeightIndex::build(&blocks, 40, &mut cache);
        assert!(matches!(
            cache.scratch_raw_body(&blocks[0], BodyKind::Thinking, 40).as_deref(),
            Some(ScratchRawBody::Thinking(rows)) if rows.len() == 3
        ));
        assert!(matches!(
            cache.scratch_raw_body(&blocks[1], BodyKind::ToolOutput, 40).as_deref(),
            Some(ScratchRawBody::ToolOutput(rows)) if !rows.is_empty()
        ));
    }

    #[test]
    fn incremental_height_index_merges_settled_tools_across_complete_thinking_bridge() {
        let mut state = AppState::new();
        // Prefix turn so `resume_span_idx > 0` exercises the incremental path.
        state.apply_event(crate::api::UiEvent::UserMessageAdded {
            text: "prev".into(),
        });
        state.apply_event(crate::api::UiEvent::AssistantDelta {
            text: "done".into(),
        });
        state.apply_event(crate::api::UiEvent::AssistantEnded);

        state.apply_event(crate::api::UiEvent::UserMessageAdded { text: "hi".into() });
        let b1 = crate::api::ToolBatchId("b1".into());
        let c1 = crate::api::ToolCallId("c1".into());
        state.apply_event(crate::api::UiEvent::ToolStarted {
            batch_id: b1.clone(),
            call_id: c1.clone(),
            name: "read".into(),
            arguments_summary: "first_file.rs".into(),
        });
        state.apply_event(crate::api::UiEvent::ToolEnded {
            batch_id: b1,
            call_id: c1,
            name: "read".into(),
            success: true,
            duration_ms: 5,
        });
        state.apply_event(crate::api::UiEvent::ThinkingStarted);
        state.apply_event(crate::api::UiEvent::ThinkingDelta {
            text: "thinking bridge".into(),
        });
        state.apply_event(crate::api::UiEvent::ThinkingEnded);

        let b2 = crate::api::ToolBatchId("b2".into());
        let c2 = crate::api::ToolCallId("c2".into());
        state.apply_event(crate::api::UiEvent::ToolStarted {
            batch_id: b2.clone(),
            call_id: c2.clone(),
            name: "read".into(),
            arguments_summary: "second_file.rs".into(),
        });

        let mut inc_cache = WrapCache::default();
        let before_settle = inc_cache.height_index(
            state.blocks(),
            state.revisions.content,
            state.revisions.fold,
            80,
            state.dirty_from_block(),
            state.dirty_base_content_rev(),
        );
        // [User(0), Assistant(1), User(2), Tool(3), Thinking(4), Tool(5 streaming)]
        assert_eq!(before_settle.len(), 6);
        state.clear_dirty_from_block();

        state.apply_event(crate::api::UiEvent::ToolEnded {
            batch_id: b2,
            call_id: c2,
            name: "read".into(),
            success: true,
            duration_ms: 5,
        });
        let inc = inc_cache.height_index(
            state.blocks(),
            state.revisions.content,
            state.revisions.fold,
            80,
            state.dirty_from_block(),
            state.dirty_base_content_rev(),
        );
        let full = HeightIndex::build(state.blocks(), 80, &mut WrapCache::default());
        assert_eq!(inc.memo.spans, full.memo.spans);
        assert_eq!(inc.total_rows, full.total_rows);
        // [User(0), Assistant(1), User(2), grouped Tool(3)..Tool(5)]
        assert_eq!(inc.len(), 4);
    }

    #[test]
    fn streaming_prefix_stays_warm_across_width_alternation() {
        use ratatui::style::Style;
        use ratatui::text::Span;

        let mut state = AppState::new();
        state.apply_event(crate::api::UiEvent::UserMessageAdded {
            text: "pergunta".into(),
        });

        let mut cache = WrapCache::default();
        let w = 40u16;
        let styles = MarkdownStyles {
            text: Style::default(),
            h1: Style::default(),
            h2: Style::default(),
            h3: Style::default(),
            link: Style::default(),
            code: Style::default(),
            code_block: Style::default(),
            code_rail: Style::default(),
            show_code_rail: false,
            code_label: Style::default(),
            diff_add: Style::default(),
            diff_remove: Style::default(),
            diff_add_bg: Style::default(),
            diff_remove_bg: Style::default(),
            quote: Style::default(),
        };
        let indent = Span::styled("    ", Style::default());

        let mut crossed_viewport = false;
        let mut prev_len_w = 0usize;
        let mut prev_len_w_minus_1 = 0usize;
        let mut alternations = 0usize;

        for i in 0..30 {
            state.apply_event(crate::api::UiEvent::AssistantDelta {
                text: format!("Parágrafo {i} com texto suficiente para quebrar e avançar.\n\n"),
            });
            let idx_w = cache.height_index(
                state.blocks(),
                state.revisions.content,
                state.revisions.fold,
                w,
                state.dirty_from_block(),
                state.dirty_base_content_rev(),
            );
            if idx_w.total_rows > 20 {
                crossed_viewport = true;
                let _ = cache.height_index(
                    state.blocks(),
                    state.revisions.content,
                    state.revisions.fold,
                    w - 1,
                    state.dirty_from_block(),
                    state.dirty_base_content_rev(),
                );
                let assistant = state.blocks().last().expect("assistant block");
                let text = match assistant.kind() {
                    BlockKind::Assistant(text) => text.as_str(),
                    _ => unreachable!(),
                };
                let (prefix_arc, gap, tail) = cache.streaming_body_parts(
                    assistant,
                    text,
                    super::assistant_text_width(w - 1),
                    styles,
                    indent.clone(),
                );
                let parts_rows =
                    prefix_arc.as_ref().map_or(0, |arc| arc.len()) + usize::from(gap) + tail.len();
                let measured_rows =
                    cache.markdown_rows(assistant, text, super::assistant_text_width(w - 1));
                assert_eq!(parts_rows, measured_rows);

                let id = assistant.cache_identity();
                let body_w = super::assistant_text_width(w);
                let body_w1 = super::assistant_text_width(w - 1);
                let len_w = cache
                    .streaming_prefixes
                    .iter()
                    .find(|p| p.identity == id && p.width == body_w)
                    .map_or(0, |p| p.len);
                let len_w1 = cache
                    .streaming_prefixes
                    .iter()
                    .find(|p| p.identity == id && p.width == body_w1)
                    .map_or(0, |p| p.len);
                assert!(len_w > 0, "prefix at width {body_w} should stay warm");
                assert!(len_w1 > 0, "prefix at width {body_w1} should stay warm");
                assert!(
                    len_w >= prev_len_w,
                    "prefix at width {body_w} reset from {prev_len_w} to {len_w}"
                );
                assert!(
                    len_w1 >= prev_len_w_minus_1,
                    "prefix at width {body_w1} reset from {prev_len_w_minus_1} to {len_w1}"
                );
                prev_len_w = len_w;
                prev_len_w_minus_1 = len_w1;
                alternations += 1;
            }
            state.clear_dirty_from_block();
        }
        assert!(crossed_viewport);
        assert!(alternations >= 5);
        assert_eq!(cache.streaming_prefixes.len(), 2);
    }

    #[test]
    fn streaming_body_parts_memoizes_tail_arc_for_unchanged_generation() {
        use ratatui::style::Style;
        use ratatui::text::Span;
        let styles = MarkdownStyles {
            text: Style::default(),
            h1: Style::default(),
            h2: Style::default(),
            h3: Style::default(),
            link: Style::default(),
            code: Style::default(),
            code_block: Style::default(),
            code_rail: Style::default(),
            show_code_rail: false,
            code_label: Style::default(),
            diff_add: Style::default(),
            diff_remove: Style::default(),
            diff_add_bg: Style::default(),
            diff_remove_bg: Style::default(),
            quote: Style::default(),
        };
        let indent = Span::styled("    ", Style::default());
        let mut cache = WrapCache::default();
        let mut block = Block::new(
            "tail-memo".to_owned(),
            BlockKind::Assistant(String::new()),
            BlockLifecycle::Streaming,
        );
        block.append_text("tail text with no blank line yet");
        let text = match block.kind() {
            BlockKind::Assistant(text) => text.as_str(),
            _ => unreachable!(),
        };
        let (_, _, first) = cache.streaming_body_parts(&block, text, 40, styles, indent.clone());
        let (_, _, second) = cache.streaming_body_parts(&block, text, 40, styles, indent);
        assert!(Arc::ptr_eq(&first, &second));
    }

    #[test]
    fn transition_stamps_incremental_reuses_same_ms_and_prunes_on_advance() {
        let mut cache = WrapCache::default();
        let mut block = Block::new(
            "t-1".to_owned(),
            BlockKind::Assistant("ok".to_owned()),
            BlockLifecycle::Complete,
        );
        block.ended_ms = Some(100);
        let blocks = [block];

        let first = cache
            .transition_stamps_incremental(&blocks, 1, 0, 0, 150, 200)
            .to_vec();
        assert_eq!(first, vec![100]);

        let same_ms = cache
            .transition_stamps_incremental(&blocks, 1, 0, 0, 150, 200)
            .to_vec();
        assert_eq!(same_ms, vec![100]);

        let expired = cache
            .transition_stamps_incremental(&blocks, 1, 0, 0, 300, 200)
            .to_vec();
        assert!(expired.is_empty());
    }
}
