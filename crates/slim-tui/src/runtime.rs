use std::io;
use std::sync::mpsc::Receiver;
use std::sync::mpsc::TryRecvError;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Alignment;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block as RatatuiBlock, BorderType, Borders, Clear, Paragraph, Wrap};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use slim_core::runtime::mode_name;

use crate::api::{
    BlockId, LoginProvider, QueueJournalBridge, TodoItemStatus, UiChannels, UiCommand,
};
use crate::app::{
    ActivityPhase, AppState, EffortOverlay, LoginOverlay, LoginStage, ModelCatalogs, ModelOverlay,
    ModelRow, NotificationPriority, SlashSuggestions, INFO_TOAST_TTL_MS,
};
use crate::block::{
    question_option_marker, wrap_words, Block, BlockKind, BlockLifecycle, DiffRowKind, FoldState,
    InteractionRequestKind, InteractionRequestState, ToolPageNote,
};
use crate::fullscreen::FullscreenBackend;
use crate::input::{DecodedEvent, PasteStreamDecoder};
use crate::inspector::{is_mutating_tool, InspectorKind};
use crate::layout::{plan_with_session_rail_and_composer, todo_height, Rect};
use crate::markdown::{render_plain, render_prose, sanitize_terminal_text, MarkdownStyles};
use crate::picker::{
    ensure_visible_start, truncate_cells, visible_window, PICKER_NOMINAL_CAPACITY,
};
use crate::reducer::{blocking_modal_open, reduce, Action, Effect, ScrollIntent};
use crate::render::{
    cached_lines_bytes, thinking_body_width, user_prompt_text_width, BodyKind, EventCoalescer,
    InspectorPaletteKey, ScratchRawBody, ScrollMetrics, WrapCache,
};
use crate::runtime_wait::{
    next_visual_deadline, runtime_clock, wait_for_runtime_signal, InputPump, WaitOutcome,
};
use crate::theme::{
    detect_capabilities_fast, glyph, mix_rgb, resolve_os_reduced_motion, resolve_theme,
    to_terminal_color, Capabilities, ColorDepth, MENU_SELECTION_BG,
};

const MENU_FOCUS_FLASH_MS: u64 = 150;
use crate::view_model::{
    activity_elapsed, activity_label, activity_phase_label, assistant_label, budget_label,
    budget_near_limit, completed_tool_phrase, display_cwd, format_context, is_trivial_cwd,
    run_status_label, session_rail_projection, tool_effect, tool_target, tool_title,
    truncate_display_width, ToolEffect,
};

/// Composer prompt is ASCII on purpose (G264): `›` (U+203A) is East-Asian
/// Ambiguous and Windows consoles advance two cells while Ratatui counts one,
/// which parks the caret on the last typed letter.
const COMPOSER_PROMPT: &str = "> ";
const COMPOSER_OVERFLOW_HINT: &str = "<";
const CONTROL_BATCH_LIMIT: usize = 32;
// One event may already be removed from the bounded lane into the prefetch
// slot when a control event establishes a causal barrier.
const STREAM_BATCH_LIMIT: usize = crate::api::STREAM_EVENT_CAPACITY + 1;
const DOCKED_INSPECTOR_MIN_WIDTH: u16 = 100;
const INFO_TOAST_HIGHLIGHT_MS: u64 = crate::block::TOOL_SETTLE_MS;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LaneDrain {
    Open,
    Exhausted,
    Closed,
}

fn receive_batch(
    receiver: &Receiver<crate::api::UiEvent>,
    limit: usize,
    prefetched: &mut Vec<crate::api::UiEvent>,
) -> (Vec<crate::api::UiEvent>, LaneDrain) {
    // `prefetched` holds events popped while probing before the wait; they go
    // first so per-lane FIFO order is preserved.
    let mut events = std::mem::take(prefetched);
    while events.len() < limit {
        match receiver.try_recv() {
            Ok(event) => events.push(event),
            Err(TryRecvError::Empty) => return (events, LaneDrain::Open),
            Err(TryRecvError::Disconnected) => return (events, LaneDrain::Closed),
        }
    }
    (events, LaneDrain::Exhausted)
}

/// Pulls one already-queued event into `prefetched`; used to probe a lane
/// without sleeping between the last drain and the wait.
fn prefetch_event(
    receiver: &Receiver<crate::api::UiEvent>,
    prefetched: &mut Vec<crate::api::UiEvent>,
) -> bool {
    match receiver.try_recv() {
        Ok(event) => {
            prefetched.push(event);
            true
        }
        Err(_) => false,
    }
}

/// Clipboard work runs off the UI thread (§20): image pulls can take hundreds
/// of milliseconds between OLE access, DIB→PNG encode and temp-file writes.
enum ClipboardOutcome {
    Pulled(Result<crate::clipboard::ClipboardContent, String>),
    Copied(bool),
}

pub fn run_app(channels: UiChannels) -> io::Result<()> {
    run_app_with_initial_prompt(channels, None)
}

pub fn run_app_with_initial_prompt(
    channels: UiChannels,
    initial_prompt: Option<String>,
) -> io::Result<()> {
    run_app_with_initial_prompt_and_bridge(channels, initial_prompt, QueueJournalBridge::new())
}

pub fn run_app_with_initial_prompt_and_bridge(
    channels: UiChannels,
    initial_prompt: Option<String>,
    queue_bridge: QueueJournalBridge,
) -> io::Result<()> {
    let (capabilities, needs_motion_probe) = detect_capabilities_fast();
    let mut backend = FullscreenBackend::start(capabilities)?;
    let motion_probe_rx = if needs_motion_probe {
        let (tx, rx) = std::sync::mpsc::channel();
        let wake = channels.wake.clone();
        match std::thread::Builder::new()
            .name("slim-tui-motion".into())
            .spawn(move || {
                let reduced = resolve_os_reduced_motion();
                if tx.send(reduced).is_ok() {
                    wake.notify();
                }
            }) {
            Ok(_) => Some(rx),
            Err(_) => None,
        }
    } else {
        None
    };
    let result = run_loop(
        &mut backend,
        &channels,
        capabilities,
        initial_prompt,
        queue_bridge,
        motion_probe_rx,
    );
    let _ = channels.commands.send(UiCommand::Shutdown);
    let shutdown = backend.shutdown();
    result.and(shutdown)
}

fn run_loop(
    backend: &mut FullscreenBackend,
    channels: &UiChannels,
    mut capabilities: Capabilities,
    initial_prompt: Option<String>,
    queue_bridge: QueueJournalBridge,
    mut motion_probe_rx: Option<Receiver<bool>>,
) -> io::Result<()> {
    let mut state = AppState::new();
    let mut queue = crate::prompt_queue::PersistentQueue::with_initial_prompt_and_bridge(
        initial_prompt,
        queue_bridge,
    );
    let mut dirty = true;
    let started = Instant::now();
    let mut last_motion_frame = 0;
    let mut last_status_second = 0;
    let mut control_closed = false;
    let mut stream_closed = false;
    let mut render_cache = WrapCache::default();
    let mut paste_decoder = PasteStreamDecoder::default();
    let mut coalescer = EventCoalescer::new(1024, Duration::from_millis(16));
    let mut visible_stream = VisibleStreamState::default();
    let mut pending_urgent_draw = false;
    let mut last_draw_at: Option<Instant> = None;
    let (clipboard_tx, clipboard_rx) = std::sync::mpsc::channel::<ClipboardOutcome>();
    let mut control_prefetched = Vec::new();
    let mut stream_prefetched = Vec::new();
    let mut input = InputPump::start(channels.wake.clone())?;
    // Terminal size is only re-queried on resize events; the query is an OS
    // call on Windows.
    let mut size = backend.terminal().size()?;
    loop {
        let mut urgent_draw = pending_urgent_draw;
        let clock = runtime_clock(started.elapsed());
        let effects = queue.reduce(&mut state, Action::SyncClock(clock))?;
        run_effects(channels, &clipboard_tx, effects)?;

        if let Some(rx) = motion_probe_rx.as_ref() {
            match rx.try_recv() {
                Ok(reduced) => {
                    if capabilities.reduced_motion != reduced {
                        capabilities.reduced_motion = reduced;
                        dirty = true;
                    }
                    motion_probe_rx = None;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    motion_probe_rx = None;
                }
            }
        }

        // Clipboard jobs report back through the wake signal like lane events.
        while let Ok(outcome) = clipboard_rx.try_recv() {
            let action = match outcome {
                ClipboardOutcome::Pulled(Ok(content)) => Action::ClipboardPull {
                    image: content.image_path,
                    text: content.text,
                },
                ClipboardOutcome::Pulled(Err(message)) => Action::ClipboardImageFailed {
                    message: format!("Clipboard image: {message}"),
                },
                ClipboardOutcome::Copied(success) => Action::ClipboardCompleted { success },
            };
            let effects = queue.reduce(&mut state, action)?;
            run_effects(channels, &clipboard_tx, effects)?;
            dirty = true;
            urgent_draw = true;
        }

        let (control_events, control_drain) = if control_closed {
            (Vec::new(), LaneDrain::Closed)
        } else {
            receive_batch(
                &channels.events,
                CONTROL_BATCH_LIMIT,
                &mut control_prefetched,
            )
        };
        let (stream_events, stream_drain) = if stream_closed {
            (Vec::new(), LaneDrain::Closed)
        } else {
            receive_batch(
                &channels.events_data,
                STREAM_BATCH_LIMIT,
                &mut stream_prefetched,
            )
        };
        if !control_events.is_empty() || !stream_events.is_empty() {
            channels.lane_space.notify_waiter();
        }
        let data_barrier = control_requires_data_barrier(&control_events);
        let mut stream_events = Some(stream_events);
        if data_barrier {
            urgent_draw |= reduce_stream_events(
                &mut queue,
                channels,
                &mut state,
                &mut coalescer,
                &mut visible_stream,
                &mut dirty,
                &clipboard_tx,
                stream_events.take().expect("stream batch"),
                true,
            )?;
        }
        if !control_events.is_empty() && !coalescer.is_empty() {
            for event in coalescer.flush() {
                let effects = queue.reduce(&mut state, Action::UiEventReceived(event))?;
                run_effects(channels, &clipboard_tx, effects)?;
                dirty = true;
            }
        }
        if !control_events.is_empty() {
            urgent_draw = true;
        }
        for event in control_events {
            update_visible_stream_state(&event, &mut visible_stream);
            let effects = queue.reduce(&mut state, Action::UiEventReceived(event))?;
            run_effects(channels, &clipboard_tx, effects)?;
            dirty = true;
        }
        control_closed = control_drain == LaneDrain::Closed;

        let frame_budget_ready =
            last_draw_at.is_none_or(|at| at.elapsed() >= Duration::from_millis(16));
        if let Some(stream_events) = stream_events {
            urgent_draw |= reduce_stream_events(
                &mut queue,
                channels,
                &mut state,
                &mut coalescer,
                &mut visible_stream,
                &mut dirty,
                &clipboard_tx,
                stream_events,
                frame_budget_ready,
            )?;
        }
        stream_closed = stream_drain == LaneDrain::Closed;
        if stream_closed
            || coalescer.window_elapsed()
            || (frame_budget_ready && !coalescer.is_empty())
        {
            for event in coalescer.flush() {
                let effects = queue.reduce(&mut state, Action::UiEventReceived(event))?;
                run_effects(channels, &clipboard_tx, effects)?;
                dirty = true;
            }
        }
        if control_drain == LaneDrain::Exhausted || stream_drain == LaneDrain::Exhausted {
            channels.wake.notify();
        }
        if state.shutdown {
            return Ok(());
        }
        let mut frame_layout: Option<(crate::layout::LayoutRegions, bool)> = None;
        let resize_frame_budget_ready = last_draw_at
            .is_none_or(|at| at.elapsed() >= Duration::from_millis(16));
        if dirty && (urgent_draw || resize_frame_budget_ready) {
            if let Some(accessible) =
                approval_content_accessible(&state, (size.width, size.height), &mut render_cache)
            {
                if state.approval_content_accessible != accessible {
                    let effects = queue
                        .reduce(&mut state, Action::SetApprovalContentAccessible(accessible))?;
                    run_effects(channels, &clipboard_tx, effects)?;
                }
            }
            // Extract from the painted frame. After Terminal::draw swaps
            // buffers, current_buffer_mut is the reset back buffer.
            let (regions, motion_visible) =
                draw_state(backend, &mut state, capabilities, &mut render_cache)?;
            last_draw_at = Some(Instant::now());
            frame_layout = Some((regions, motion_visible));
            // Event-driven draws already paint the current animation/status
            // clock. Do not immediately request the same frame via a deadline.
            last_motion_frame = state.clock.frame;
            last_status_second = state.clock.elapsed_ms / 1_000;
            dirty = false;
            pending_urgent_draw = false;
        }
        if control_closed && stream_closed {
            return Ok(());
        }

        let (deadline, motion_visible, status_visible, next_expiry_ms) =
            if frame_layout.is_none() && dirty {
                // Already waiting for the next frame-budget slot to draw; skip
                // redundant layout/motion/deadline scans on this pass.
                let deadline = [
                    coalescer.time_until_flush(),
                    frame_budget_deadline(true, last_draw_at, Instant::now()),
                ]
                .into_iter()
                .flatten()
                .min();
                (deadline, false, false, None)
            } else {
                let (regions, motion_visible) = match frame_layout {
                    Some(layout) => layout,
                    None => {
                        let regions =
                            plan_regions(&state, size.width, size.height, &mut render_cache);
                        let motion_visible =
                            motion_on_screen(&state, capabilities, &mut render_cache, &regions);
                        (regions, motion_visible)
                    }
                };
                // The footer's activity row needs one-second semantic redraws for
                // retry countdowns, cancellation labels and elapsed metadata. This
                // remains a status tick (not an animation loop) and is disabled only
                // while a blocking modal owns the frame.
                let status_visible =
                    status_clock_visible(&state, activity_rows(&state, &regions));
                let toast_count = toast_row_count(&state, regions.scrollback.height);
                let elapsed = started.elapsed();
                let next_toast_deadline_ms = next_toast_visual_deadline_ms(
                    &state,
                    runtime_clock(elapsed).elapsed_ms,
                    toast_count,
                    !capabilities.reduced_motion,
                );
                let next_transition_deadline_ms = next_transition_visual_deadline_ms(
                    &state,
                    runtime_clock(elapsed).elapsed_ms,
                    capabilities,
                    &mut render_cache,
                );
                let next_welcome_deadline_ms: Option<u64> = None;
                let next_expiry_ms = [
                    next_toast_deadline_ms,
                    next_transition_deadline_ms,
                    next_welcome_deadline_ms,
                ]
                .into_iter()
                .flatten()
                .min();
                let visual_deadline = next_visual_deadline(
                    elapsed,
                    last_motion_frame,
                    last_status_second,
                    motion_visible,
                    status_visible,
                    next_expiry_ms,
                );
                let deadline = [
                    visual_deadline,
                    coalescer.time_until_flush(),
                    frame_budget_deadline(!coalescer.is_empty(), last_draw_at, Instant::now()),
                ]
                .into_iter()
                .flatten()
                .min();
                (deadline, motion_visible, status_visible, next_expiry_ms)
            };
        // Arming before the probes closes the race between the last drain and
        // the wait: producers only signal while a waiter is armed, so the
        // prefetch/pending-input checks are the single place that decides.
        channels.wake.arm();
        let outcome = if prefetch_event(&channels.events, &mut control_prefetched)
            | prefetch_event(&channels.events_data, &mut stream_prefetched)
        {
            WaitOutcome::Wake
        } else if input.pending()? {
            WaitOutcome::Input
        } else {
            wait_for_runtime_signal(&channels.wake, deadline)?
        };
        channels.wake.disarm();
        // On Unix input arrives through the wake signal as well; it goes
        // first, and the lanes are drained at the top of the next pass.
        #[cfg(unix)]
        let outcome = if input.pending()? {
            WaitOutcome::Input
        } else {
            outcome
        };
        match outcome {
            WaitOutcome::Wake => {}
            WaitOutcome::Input => {
                // Drain the reader's buffered events: crossterm can read ahead,
                // which would otherwise strand input until the next OS signal.
                let mut handled = 0usize;
                let mut input_pending = false;
                let mut pending_resize = false;
                let mut pending_wheel = PendingWheel::default();
                while let Some(event) = input.next()? {
                    input_pending = input.pending()?;
                    if let Event::Resize(width, height) = event {
                        size = ratatui::layout::Size { width, height };
                        pending_resize = true;
                        handled += 1;
                        if handled >= 64 || !input_pending {
                            break;
                        }
                        continue;
                    }
                    if let Event::Mouse(mouse) = event {
                        let step = match mouse.kind {
                            crossterm::event::MouseEventKind::ScrollUp => Some(-1),
                            crossterm::event::MouseEventKind::ScrollDown => Some(1),
                            _ => None,
                        };
                        if let Some(step) = step {
                            if let Some(flushed) = pending_wheel.push(mouse, step) {
                                flush_pending_wheel(
                                    flushed,
                                    &mut queue,
                                    channels,
                                    &clipboard_tx,
                                    &mut state,
                                    (size.width, size.height),
                                    &mut render_cache,
                                    &mut dirty,
                                )?;
                            }
                            handled += 1;
                            if handled >= 64 || !input_pending {
                                break;
                            }
                            continue;
                        }
                    }
                    if !pending_wheel.is_empty() {
                        flush_pending_wheel(
                            pending_wheel.take(),
                            &mut queue,
                            channels,
                            &clipboard_tx,
                            &mut state,
                            (size.width, size.height),
                            &mut render_cache,
                            &mut dirty,
                        )?;
                    }
                    // Input is drained in batches. A drag and copy can arrive
                    // before the next normal draw, so materialize the latest
                    // bounded selection before the reducer consumes its text.
                    if dirty && state.selection.is_some() && is_selection_copy_event(&event) {
                        draw_state(backend, &mut state, capabilities, &mut render_cache)?;
                        last_motion_frame = state.clock.frame;
                        last_status_second = state.clock.elapsed_ms / 1_000;
                        dirty = false;
                    }
                    for decoded in paste_decoder.feed(event, input_pending) {
                        if !state.terminal_focused && implies_terminal_focus(&decoded) {
                            let effects = queue.reduce(&mut state, Action::TerminalFocus(true))?;
                            run_effects(channels, &clipboard_tx, effects)?;
                        }
                        let action = match decoded {
                            DecodedEvent::Paste(payload) => Some(Action::Paste(payload)),
                            DecodedEvent::Event(event) => terminal_action(
                                event,
                                &state,
                                (size.width, size.height),
                                &mut render_cache,
                            ),
                        };
                        if let Some(action) = action {
                            let effects = queue.reduce(&mut state, action)?;
                            run_effects(channels, &clipboard_tx, effects)?;
                            dirty = true;
                            pending_urgent_draw = true;
                        }
                    }
                    handled += 1;
                    if handled >= 64 || !input_pending {
                        break;
                    }
                }
                if pending_resize {
                    if let Some(action) = terminal_action(
                        Event::Resize(size.width, size.height),
                        &state,
                        (size.width, size.height),
                        &mut render_cache,
                    ) {
                        let effects = queue.reduce(&mut state, action)?;
                        run_effects(channels, &clipboard_tx, effects)?;
                        dirty = true;
                    }
                }
                if !pending_wheel.is_empty() {
                    flush_pending_wheel(
                        pending_wheel.take(),
                        &mut queue,
                        channels,
                        &clipboard_tx,
                        &mut state,
                        (size.width, size.height),
                        &mut render_cache,
                        &mut dirty,
                    )?;
                }
                // Queue exhausted: a held marker prefix was literal input and
                // the burst heuristic resets for the next drain.
                if !input_pending {
                    for decoded in paste_decoder.end_of_input() {
                        let DecodedEvent::Event(event) = decoded else {
                            continue;
                        };
                        if let Some(action) = terminal_action(
                            event,
                            &state,
                            (size.width, size.height),
                            &mut render_cache,
                        ) {
                            let effects = queue.reduce(&mut state, action)?;
                            run_effects(channels, &clipboard_tx, effects)?;
                            dirty = true;
                            pending_urgent_draw = true;
                        }
                    }
                }
            }
            WaitOutcome::Deadline => {
                let clock = runtime_clock(started.elapsed());
                let motion_due = motion_visible && clock.frame > last_motion_frame;
                let status_second = clock.elapsed_ms / 1_000;
                let status_due = status_visible && status_second > last_status_second;
                if motion_due || status_due {
                    if motion_due {
                        last_motion_frame = clock.frame;
                    }
                    if status_due {
                        last_status_second = status_second;
                    }
                    let action = if motion_due {
                        Action::Tick(clock)
                    } else {
                        Action::StatusTick(clock)
                    };
                    let effects = queue.reduce(&mut state, action)?;
                    run_effects(channels, &clipboard_tx, effects)?;
                    dirty = true;
                } else if next_expiry_ms.is_some_and(|deadline_ms| clock.elapsed_ms >= deadline_ms)
                {
                    let effects = queue.reduce(&mut state, Action::SyncClock(clock))?;
                    run_effects(channels, &clipboard_tx, effects)?;
                    dirty = true;
                }
            }
        }
    }
}

/// Typing or pasting only reaches a focused terminal. A focus-in report that
/// never arrived (a multiplexer, a terminal that sends only one of the two)
/// must not leave the motion clock off for the rest of the session.
fn implies_terminal_focus(decoded: &DecodedEvent) -> bool {
    matches!(
        decoded,
        DecodedEvent::Paste(_) | DecodedEvent::Event(Event::Key(_) | Event::Paste(_))
    )
}

/// How long after the last resize event the frame waits before measuring
/// the transcript at the new size.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PendingWheel {
    column: u16,
    row: u16,
    modifiers: KeyModifiers,
    delta: i32,
}

impl Default for PendingWheel {
    fn default() -> Self {
        Self {
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
            delta: 0,
        }
    }
}

impl PendingWheel {
    fn push(&mut self, mouse: MouseEvent, step: i32) -> Option<Self> {
        let flush = self.delta != 0
            && (self.column != mouse.column
                || self.row != mouse.row
                || self.modifiers != mouse.modifiers
                || self.delta.signum() != step.signum());
        let previous = flush.then(|| self.take());
        self.column = mouse.column;
        self.row = mouse.row;
        self.modifiers = mouse.modifiers;
        self.delta = self.delta.saturating_add(step);
        previous
    }

    fn take(&mut self) -> Self {
        std::mem::take(self)
    }

    fn is_empty(&self) -> bool {
        self.delta == 0
    }

    fn events(self) -> impl Iterator<Item = Event> {
        let kind = if self.delta < 0 {
            MouseEventKind::ScrollUp
        } else {
            MouseEventKind::ScrollDown
        };
        let steps = self.delta.unsigned_abs().min(6) as usize;
        (0..steps).map(move |_| {
            Event::Mouse(MouseEvent {
                kind,
                column: self.column,
                row: self.row,
                modifiers: self.modifiers,
            })
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn flush_pending_wheel(
    pending: PendingWheel,
    queue: &mut crate::prompt_queue::PersistentQueue,
    channels: &UiChannels,
    clipboard_tx: &std::sync::mpsc::Sender<ClipboardOutcome>,
    state: &mut AppState,
    size: (u16, u16),
    render_cache: &mut WrapCache,
    dirty: &mut bool,
) -> io::Result<()> {
    for synthetic in pending.events() {
        if let Some(action) = terminal_action(synthetic, state, size, render_cache) {
            let effects = queue.reduce(state, action)?;
            run_effects(channels, clipboard_tx, effects)?;
            *dirty = true;
        }
    }
    Ok(())
}

fn control_requires_data_barrier(events: &[crate::api::UiEvent]) -> bool {
    events.iter().any(|event| {
        !event.is_control()
            || matches!(
                event,
                crate::api::UiEvent::RunCancelled { .. }
                    | crate::api::UiEvent::PromptPreparationCancelled { .. }
                    | crate::api::UiEvent::PromptPreparationFailed { .. }
                    | crate::api::UiEvent::PromptPreparationHandled { .. }
            )
    })
}

#[derive(Clone, Copy, Debug, Default)]
struct VisibleStreamState {
    thinking: bool,
    assistant: bool,
}

fn frame_budget_deadline(
    dirty: bool,
    last_draw_at: Option<Instant>,
    now: Instant,
) -> Option<Duration> {
    if !dirty {
        return None;
    }
    let Some(at) = last_draw_at else {
        return Some(Duration::ZERO);
    };
    Some(Duration::from_millis(16).saturating_sub(now.saturating_duration_since(at)))
}

fn update_visible_stream_state(
    event: &crate::api::UiEvent,
    visible_stream: &mut VisibleStreamState,
) {
    match event {
        crate::api::UiEvent::ThinkingEnded => {
            visible_stream.thinking = false;
        }
        crate::api::UiEvent::RunStarted { .. }
        | crate::api::UiEvent::PromptRunStarted { .. }
        | crate::api::UiEvent::AssistantEnded
        | crate::api::UiEvent::RunCompleted { .. }
        | crate::api::UiEvent::RunStopped { .. }
        | crate::api::UiEvent::RunCancelled { .. }
        | crate::api::UiEvent::RunFailed { .. } => {
            *visible_stream = VisibleStreamState::default();
        }
        _ => {}
    }
}

/// Stream-lane events that cannot merge with adjacent deltas (lifecycle,
/// tool boundaries, approvals, user echoes, errors) should render immediately
/// at the end of the current batch instead of waiting for the 16 ms coalescing
/// window, while staying on `events_data` to preserve FIFO order after deltas.
fn event_requires_immediate_flush(event: &crate::api::UiEvent) -> bool {
    !matches!(
        event,
        crate::api::UiEvent::AssistantDelta { .. }
            | crate::api::UiEvent::ThinkingDelta { .. }
            | crate::api::UiEvent::ToolProgress { .. }
            | crate::api::UiEvent::UsageEstimate { .. }
            | crate::api::UiEvent::UsageEstimateForRun { .. }
            | crate::api::UiEvent::UsagePartial { .. }
    )
}

#[allow(clippy::too_many_arguments)]
fn reduce_stream_events(
    queue: &mut crate::prompt_queue::PersistentQueue,
    channels: &UiChannels,
    state: &mut AppState,
    coalescer: &mut EventCoalescer,
    visible_stream: &mut VisibleStreamState,
    dirty: &mut bool,
    clipboard_tx: &std::sync::mpsc::Sender<ClipboardOutcome>,
    events: Vec<crate::api::UiEvent>,
    force_flush: bool,
) -> io::Result<bool> {
    let mut flush_after = force_flush;
    let mut urgent_visual = false;
    for event in events {
        update_visible_stream_state(&event, visible_stream);
        if event_requires_immediate_flush(&event) {
            flush_after = true;
            urgent_visual = true;
        }
        let first_visible = match &event {
            crate::api::UiEvent::ThinkingDelta { .. } if !visible_stream.thinking => {
                visible_stream.thinking = true;
                true
            }
            crate::api::UiEvent::AssistantDelta { .. } if !visible_stream.assistant => {
                visible_stream.assistant = true;
                true
            }
            _ => false,
        };
        if first_visible {
            urgent_visual = true;
        }
        for ready in coalescer.push_data(event) {
            let effects = queue.reduce(state, Action::UiEventReceived(ready))?;
            run_effects(channels, clipboard_tx, effects)?;
            *dirty = true;
        }
        if first_visible {
            for ready in coalescer.flush() {
                let effects = queue.reduce(state, Action::UiEventReceived(ready))?;
                run_effects(channels, clipboard_tx, effects)?;
                *dirty = true;
            }
        }
    }
    if flush_after {
        for event in coalescer.flush() {
            let effects = queue.reduce(state, Action::UiEventReceived(event))?;
            run_effects(channels, clipboard_tx, effects)?;
            *dirty = true;
        }
    }
    Ok(urgent_visual)
}

/// Executes one action's effects. Clipboard IO is dispatched to a worker
/// thread; the outcome lands on the `clipboard` channel and wakes the loop
/// like any lane event, so a slow image pull no longer blocks the UI.
fn run_effects(
    channels: &UiChannels,
    clipboard: &std::sync::mpsc::Sender<ClipboardOutcome>,
    effects: Vec<Effect>,
) -> io::Result<()> {
    for effect in effects {
        match effect {
            Effect::Send(command) => send(&channels.commands, command)?,
            Effect::CopyToClipboard(text) => {
                let sink = clipboard.clone();
                let wake = channels.wake.clone();
                std::thread::spawn(move || {
                    let success = crate::clipboard::copy_text(&text).is_ok();
                    let _ = sink.send(ClipboardOutcome::Copied(success));
                    wake.notify();
                });
            }
            Effect::PasteFromClipboard => {
                let sink = clipboard.clone();
                let wake = channels.wake.clone();
                std::thread::spawn(move || {
                    let outcome = ClipboardOutcome::Pulled(crate::clipboard::pull());
                    let _ = sink.send(outcome);
                    wake.notify();
                });
            }
            Effect::RequestRender => {}
        }
    }
    Ok(())
}

fn send(commands: &std::sync::mpsc::Sender<UiCommand>, command: UiCommand) -> io::Result<()> {
    commands
        .send(command)
        .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "TUI runtime disconnected"))
}

fn any_sheet_open(state: &AppState) -> bool {
    state.model_overlay.is_some()
        || state.session_picker.is_some()
        || state.effort_overlay.is_some()
        || state.login_overlay.is_some()
        || state.jobs_overlay.is_some()
        || state.mcp_overlay.is_some()
        || state.palette_query.is_some()
        || state.slash_suggestions.is_some()
        || state.mention_suggestions.is_some()
}

/// Only destructive exit/switch confirmations dim the transcript behind them.
/// Pickers and non-destructive sheets (`/login`, `/jobs`, `/mcp`) keep the
/// conversation visible above at full contrast, matching Pi.
fn dimmed_modal_open(state: &AppState) -> bool {
    state.job_exit_confirm.is_some()
}

fn navigation_captured(state: &AppState) -> bool {
    mouse_navigation_captured(state) || state.inspector.active.is_some() || state.todo_focused
}

/// The run's activity is a row of the footer while anything is in flight.
fn activity_in_footer(state: &AppState) -> bool {
    state.working || state.activity.is_some()
}

fn activity_rows(state: &AppState, regions: &crate::layout::LayoutRegions) -> u16 {
    u16::from(activity_in_footer(state) && regions.operational.height > 0)
}

/// The status tick pauses only behind a blocking modal. Popups, search, a
/// pending question, todo focus and inspectors capture input but leave the
/// frame readable, so elapsed times and retry countdowns keep advancing.
fn status_clock_visible(state: &AppState, activity_rows: u16) -> bool {
    (state.jobs_overlay.is_some() && state.running_jobs() > 0)
        || (state.working && state.todo_dock_open && !state.todo_items.is_empty())
        || (!dimmed_modal_open(state)
            && (activity_rows > 0 || state.working || state.retry.is_some()))
}

/// Maps terminal events onto reducer Actions. Overlays, slash, palette,
/// inspectors and a pending structured question keep arrows; otherwise they
/// become transcript scroll.
pub fn terminal_action(
    event: Event,
    state: &AppState,
    size: (u16, u16),
    cache: &mut WrapCache,
) -> Option<Action> {
    // A pending copy must not become cancel/quit/paste when its pre-input
    // draw (or a resize in the same input batch) invalidated the selection.
    if is_selection_copy_event(&event)
        && cache
            .painted_selection
            .as_ref()
            .is_some_and(|snapshot| !snapshot.valid)
    {
        return None;
    }
    match event {
        Event::Key(key) if key.kind == crossterm::event::KeyEventKind::Press => {
            // Re-check the painted approval card at dispatch time.  Resize
            // and Y/N can arrive in one input batch, before the dirty-frame
            // pass has synchronized the reducer's accessibility flag.
            let pending_unack_approval = state.pending_interaction().is_some_and(|i| {
                matches!(i.kind, InteractionRequestKind::Approval { .. })
                    && i.acknowledgement.is_none()
            });
            let approval_metrics = if pending_unack_approval {
                approval_overlay_metrics(state, size, cache)
            } else {
                None
            };
            if pending_unack_approval
                && approval_metrics
                    .is_none_or(|(_, total_rows, capacity)| total_rows == 0 || capacity == 0)
                && key.modifiers == KeyModifiers::NONE
                && matches!(key.code, KeyCode::Char('y' | 'Y' | 'n' | 'N'))
            {
                return Some(Action::SetApprovalContentAccessible(false));
            }
            if let Some((_, total_rows, capacity)) = approval_metrics {
                if let Some(intent) = inspector_scroll_intent(key) {
                    return Some(Action::ScrollApproval {
                        intent,
                        total_rows,
                        capacity,
                    });
                }
            }
            if inspector_has_keyboard_focus(state) {
                if let Some(intent) = inspector_scroll_intent(key) {
                    if let Some(area) = inspector_panel_area_for_size(state, size, cache) {
                        return Some(inspector_scroll_action(state, area, intent, cache));
                    }
                }
            }
            if !navigation_captured(state) {
                // Up/Down recall sent prompts when the composer is empty at the
                // live edge (and while a recalled prompt is untouched). Scrolling
                // the transcript stays on PageUp/PageDown, and Up/Down navigate
                // its blocks once the view is pinned.
                if key.modifiers == KeyModifiers::NONE
                    && matches!(key.code, KeyCode::Up | KeyCode::Down)
                    && state.history_recall_applies(key.code == KeyCode::Up)
                {
                    return Some(Action::HistoryRecall {
                        older: key.code == KeyCode::Up,
                    });
                }
                if key.code == KeyCode::Enter
                    && key.modifiers == KeyModifiers::NONE
                    && state.composer.is_empty()
                    && state.scroll.is_live_edge()
                {
                    let metrics = measure_scrollback(state, size.0, size.1, cache);
                    if let Some(anchor) = metrics.last_visible_foldable_anchor {
                        return Some(Action::ToggleBlock(anchor.block_id));
                    }
                }
                if key.modifiers == KeyModifiers::NONE
                    && ((key.code == KeyCode::Up
                        && state.composer.is_multiline()
                        && !state.composer.cursor_on_first_line())
                        || (key.code == KeyCode::Down
                            && state.composer.is_multiline()
                            && !state.composer.cursor_on_last_line()))
                {
                    return Some(Action::Key(key));
                }
                let intent = match key.code {
                    KeyCode::Up => Some(ScrollIntent::Up),
                    KeyCode::Down => Some(ScrollIntent::Down),
                    KeyCode::PageUp => Some(ScrollIntent::PageUp),
                    KeyCode::PageDown => Some(ScrollIntent::PageDown),
                    // Home/End edit the cursor whenever a draft is present;
                    // Ctrl+Home / Ctrl+End always jump the transcript.
                    KeyCode::Home
                        if state.composer.is_empty()
                            || key.modifiers.contains(KeyModifiers::CONTROL) =>
                    {
                        Some(ScrollIntent::Top)
                    }
                    KeyCode::End
                        if state.composer.is_empty()
                            || key.modifiers.contains(KeyModifiers::CONTROL) =>
                    {
                        Some(ScrollIntent::LiveEdge)
                    }
                    _ => None,
                };
                if let Some(intent) = intent {
                    return Some(Action::Scroll {
                        intent,
                        metrics: measure_scrollback(state, size.0, size.1, cache),
                    });
                }
            }
            Some(Action::Key(key))
        }
        Event::Paste(payload) => Some(Action::Paste(payload)),
        Event::Resize(_, _) => {
            if state.selection.is_some() {
                if let Some(snapshot) = &mut cache.painted_selection {
                    snapshot.valid = false;
                }
            }
            Some(Action::Resize)
        }
        Event::FocusGained => Some(Action::TerminalFocus(true)),
        Event::FocusLost => Some(Action::TerminalFocus(false)),
        Event::Mouse(mouse) => mouse_action(mouse, state, size, cache),
        _ => None,
    }
}

/// Scrolls the inspector panel at `area`, measured without painting it.
fn inspector_scroll_action(
    state: &AppState,
    area: ratatui::layout::Rect,
    intent: ScrollIntent,
    cache: &mut WrapCache,
) -> Action {
    let palette = Palette::of(Capabilities::plain());
    let metrics =
        inspector_panel_metrics(state, state.inspector.active, area, &palette, cache, false);
    Action::InspectorScroll {
        intent,
        total_rows: metrics.total_rows,
        capacity: metrics.capacity,
    }
}

fn mouse_action(
    mouse: MouseEvent,
    state: &AppState,
    size: (u16, u16),
    cache: &mut WrapCache,
) -> Option<Action> {
    match mouse.kind {
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
            if let Some((area, total_rows, capacity)) = approval_overlay_metrics(state, size, cache)
            {
                // A pending approval owns the pointer. Scroll only when the
                // wheel is over its card; clicks elsewhere are ignored.
                if area_contains(area, mouse.column, mouse.row) {
                    let intent = if mouse.kind == MouseEventKind::ScrollUp {
                        ScrollIntent::Up
                    } else {
                        ScrollIntent::Down
                    };
                    return Some(Action::ScrollApproval {
                        intent,
                        total_rows,
                        capacity,
                    });
                }
                return None;
            }
            // A visible modal owns the pointer just as it owns the keyboard;
            // never move the transcript behind a menu or prompt.
            if mouse_navigation_captured(state) {
                return None;
            }
            let intent = if mouse.kind == MouseEventKind::ScrollUp {
                ScrollIntent::Up
            } else {
                ScrollIntent::Down
            };
            if let Some(area) = inspector_panel_area_for_size(state, size, cache)
                .filter(|area| area_contains(*area, mouse.column, mouse.row))
            {
                return Some(inspector_scroll_action(state, area, intent, cache));
            }
            Some(Action::WheelScroll {
                intent,
                metrics: measure_scrollback(state, size.0, size.1, cache),
            })
        }
        MouseEventKind::Down(MouseButton::Left) => {
            let area = (!mouse_navigation_captured(state))
                .then(|| {
                    cache
                        .selection_regions
                        .iter()
                        .rev()
                        .flatten()
                        .copied()
                        .find(|area| area_contains(*area, mouse.column, mouse.row))
                })
                .flatten();
            if area.is_some() && area == cache.selection_regions[0] {
                if let Some(anchor) = cache.selection_scroll_anchor.clone() {
                    return Some(Action::StartPinnedScreenSelection {
                        x: mouse.column,
                        y: mouse.row,
                        area,
                        anchor,
                    });
                }
            }
            Some(Action::StartScreenSelection {
                x: mouse.column,
                y: mouse.row,
                area,
            })
        }
        MouseEventKind::Drag(MouseButton::Left) => Some(Action::UpdateScreenSelection {
            x: mouse.column,
            y: mouse.row,
        }),
        MouseEventKind::Up(MouseButton::Left) => Some(Action::FinishScreenSelection),
        MouseEventKind::Down(MouseButton::Right) => Some(Action::MouseSecondary),
        MouseEventKind::Down(MouseButton::Middle) => Some(Action::RequestClipboardPaste),
        _ => None,
    }
}

fn is_selection_copy_event(event: &Event) -> bool {
    matches!(event, Event::Mouse(mouse) if mouse.kind == MouseEventKind::Down(MouseButton::Right))
        || matches!(event, Event::Key(key) if key.kind == crossterm::event::KeyEventKind::Press
            && key.code == KeyCode::Char('c') && key.modifiers == KeyModifiers::CONTROL)
}

fn mouse_navigation_captured(state: &AppState) -> bool {
    blocking_modal_open(state)
        || state.search.is_some()
        || state.slash_suggestions.is_some()
        || state.mention_suggestions.is_some()
        || state.pending_interaction().is_some()
}

fn area_contains(area: ratatui::layout::Rect, column: u16, row: u16) -> bool {
    column >= area.x
        && column < area.x.saturating_add(area.width)
        && row >= area.y
        && row < area.y.saturating_add(area.height)
}

fn selection_area(state: &AppState, cache: &WrapCache) -> Option<ratatui::layout::Rect> {
    let area = state.selection_area?;
    if mouse_navigation_captured(state) {
        return None;
    }
    // Appending rows below the selected text may grow the painted region.
    // Preserve the original range; the painted-cell comparison below also
    // handles a scrollbar appearing outside the selected cells.
    cache
        .selection_regions
        .iter()
        .flatten()
        .find(|current| current.x == area.x && current.y == area.y)
        .map(|current| area.intersection(*current))
}

#[cfg(test)]
fn extract_visible_selection(state: &AppState, cache: &WrapCache) -> String {
    cache
        .painted_selection
        .as_ref()
        .filter(|snapshot| snapshot.valid && Some(snapshot.selection) == state.selection)
        .map(|snapshot| snapshot.text.clone())
        .unwrap_or_default()
}

fn sync_visible_selection_text(state: &mut AppState, cache: &WrapCache) {
    let next = cache
        .painted_selection
        .as_ref()
        .filter(|snapshot| snapshot.valid && Some(snapshot.selection) == state.selection)
        .map_or("", |snapshot| snapshot.text.as_str());
    if state.selection_text != next {
        state.selection_text.clear();
        state.selection_text.push_str(next);
    }
}

fn validate_painted_selection_spans(
    frame: &mut ratatui::Frame,
    state: &AppState,
    cache: &mut WrapCache,
) -> Option<Vec<crate::selection::TextSpan>> {
    let Some(selection) = state.selection else {
        cache.painted_selection = None;
        return None;
    };
    let Some(area) = selection_area(state, cache) else {
        if let Some(snapshot) = &mut cache.painted_selection {
            snapshot.valid = false;
        }
        return None;
    };
    let (valid, spans) = crate::selection::sync_painted_selection(
        frame.buffer_mut(),
        selection,
        area,
        &mut cache.painted_selection,
        !state.selection_text.is_empty(),
    );
    valid.then_some(spans)
}

#[cfg(test)]
fn validate_painted_selection(
    frame: &mut ratatui::Frame,
    state: &AppState,
    cache: &mut WrapCache,
) -> bool {
    validate_painted_selection_spans(frame, state, cache).is_some()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct WorkspaceRegions {
    transcript: ratatui::layout::Rect,
    inspector: Option<ratatui::layout::Rect>,
}

fn inspector_has_keyboard_focus(state: &AppState) -> bool {
    state.inspector.active.is_some() && state.inspector.focused && !mouse_navigation_captured(state)
}

fn inspector_scroll_intent(key: crossterm::event::KeyEvent) -> Option<ScrollIntent> {
    if key.modifiers != KeyModifiers::NONE {
        return None;
    }
    match key.code {
        KeyCode::Up => Some(ScrollIntent::Up),
        KeyCode::Down => Some(ScrollIntent::Down),
        KeyCode::PageUp => Some(ScrollIntent::PageUp),
        KeyCode::PageDown => Some(ScrollIntent::PageDown),
        KeyCode::Home => Some(ScrollIntent::Top),
        KeyCode::End => Some(ScrollIntent::LiveEdge),
        _ => None,
    }
}

fn inspector_overlay_area(frame_area: ratatui::layout::Rect) -> ratatui::layout::Rect {
    let width = ((u32::from(frame_area.width) * 9) / 10) as u16;
    let height = ((u32::from(frame_area.height) * 7) / 10) as u16;
    centered(frame_area, width.max(12), height.max(4))
}

fn inspector_panel_area_for_size(
    state: &AppState,
    size: (u16, u16),
    cache: &mut WrapCache,
) -> Option<ratatui::layout::Rect> {
    state.inspector.active?;
    let frame_area = ratatui::layout::Rect {
        x: 0,
        y: 0,
        width: size.0,
        height: size.1,
    };
    let regions = plan_regions(state, size.0, size.1, cache);
    let scrollback = to_ratatui(regions.scrollback);
    let workspace = workspace_regions(state, scrollback);
    Some(
        workspace
            .inspector
            .unwrap_or_else(|| inspector_overlay_area(frame_area)),
    )
}

struct InspectorPanelMetrics {
    inner: ratatui::layout::Rect,
    lines: Arc<Vec<Line<'static>>>,
    total_rows: usize,
    capacity: usize,
    start: usize,
    end: usize,
}

fn inspector_inner_area(area: ratatui::layout::Rect) -> ratatui::layout::Rect {
    ratatui::layout::Rect {
        x: area.x.saturating_add(1),
        y: area.y.saturating_add(1),
        width: area.width.saturating_sub(2),
        height: area.height.saturating_sub(2),
    }
}

fn inspector_palette_key(palette: &Palette) -> InspectorPaletteKey {
    InspectorPaletteKey::new([
        palette.muted,
        palette.secondary,
        palette.text,
        palette.warning,
        palette.success,
        palette.error,
        palette.tool,
    ])
}

fn inspector_panel_metrics(
    state: &AppState,
    kind: Option<InspectorKind>,
    area: ratatui::layout::Rect,
    palette: &Palette,
    cache: &mut WrapCache,
    paint: bool,
) -> InspectorPanelMetrics {
    let inner = inspector_inner_area(area);
    let palette_key = inspector_palette_key(palette);
    let lines = if paint {
        cache.inspector_lines(state, kind, palette, inner.width, palette_key)
    } else {
        cache.inspector_line_metrics(state, kind, palette, inner.width, palette_key)
    };
    let total_rows = lines.len();
    let overflow = total_rows > usize::from(inner.height);
    let capacity = usize::from(inner.height)
        .saturating_sub(usize::from(overflow))
        .max(1);
    let start = state.inspector.scroll.start(total_rows, capacity);
    let end = start.saturating_add(capacity).min(total_rows);
    InspectorPanelMetrics {
        inner,
        lines,
        total_rows,
        capacity,
        start,
        end,
    }
}

fn workspace_regions(state: &AppState, scrollback: ratatui::layout::Rect) -> WorkspaceRegions {
    let workspace = scrollback;
    let inspector_visible =
        state.inspector.active.is_some() && workspace.width >= DOCKED_INSPECTOR_MIN_WIDTH;
    if !inspector_visible {
        return WorkspaceRegions {
            transcript: workspace,
            inspector: None,
        };
    }
    let inspector_width = (((u32::from(workspace.width) * 38) / 100) as u16)
        .clamp(34, 52)
        .min(workspace.width.saturating_sub(40));
    if inspector_width == 0 {
        return WorkspaceRegions {
            transcript: workspace,
            inspector: None,
        };
    }
    let transcript_width = workspace.width - inspector_width;
    WorkspaceRegions {
        transcript: ratatui::layout::Rect {
            width: transcript_width,
            ..workspace
        },
        inspector: Some(ratatui::layout::Rect {
            x: workspace.x + transcript_width,
            width: inspector_width,
            ..workspace
        }),
    }
}

fn collapsed_span_end(blocks: &[Block], index: usize) -> Option<usize> {
    let block = &blocks[index];
    if matches!(block.kind(), BlockKind::Work(_)) && block.fold != FoldState::Expanded {
        return Some(crate::work::span_end(blocks, index));
    }
    if crate::block::is_settled_tool(block) {
        if let Some((start, end)) = crate::block::consecutive_settled_tool_span(blocks, index) {
            if crate::block::is_tool_group(blocks, start, end)
                && start == index
                && !block.group_expanded
            {
                return Some(end);
            }
        }
    }
    if crate::block::is_failed_tool(block) {
        if let Some((start, end)) =
            crate::block::consecutive_identical_failed_tool_span(blocks, index)
        {
            if end.saturating_sub(start) > 1 && start == index && !block.group_expanded {
                return Some(end);
            }
        }
    }
    if crate::block::is_complete_thinking(block) {
        if let Some((start, end)) = crate::block::consecutive_complete_thinking_span(blocks, index)
        {
            if end.saturating_sub(start) > 1 && start == index && block.fold != FoldState::Expanded
            {
                return Some(end);
            }
        }
    }
    if let Some((start, end)) = crate::block::consecutive_queued_user_span(blocks, index) {
        if start == index && block.fold != FoldState::Expanded {
            return Some(end);
        }
    }
    None
}

/// Whether the transcript certainly needs a scrollbar: a lower bound of the
/// rows it presents already exceeds the viewport. Blocks folded under a
/// collapsed work row or collapsed group present nothing of their own, so the
/// header row stands for all of them.
fn scrollbar_is_guaranteed(blocks: &[Block], viewport: u64) -> bool {
    if viewport == 0 {
        return false;
    }
    let vp = viewport as usize;
    let mut min_rows = 0usize;
    let mut index = 0;
    while index < blocks.len() {
        let span_end = collapsed_span_end(blocks, index);
        let block = &blocks[index];
        let base = match block.kind() {
            BlockKind::User(_) => 2,
            BlockKind::InteractionRequest(request) if request.acknowledgement.is_none() => 0,
            _ => 1,
        };
        let boundary = if span_end.is_some() {
            0
        } else {
            usize::from(block.turn_boundary_before())
        };
        min_rows =
            min_rows.saturating_add(base + boundary + crate::block::leading_rows(blocks, index));
        if min_rows > vp {
            return true;
        }
        index = span_end.unwrap_or(index + 1);
    }
    false
}

/// The height index of the transcript in a region `width` cells wide and
/// `viewport` rows tall, with the width its content wraps to and whether a
/// scrollbar takes the last column. Measuring and painting share this, so a
/// scroll position is always computed against the rows that get painted.
fn scrollback_index<'a>(
    state: &'a AppState,
    width: u16,
    viewport: u64,
    cache: &mut WrapCache,
) -> (crate::render::HeightIndex<'a>, u16, bool) {
    let content_rev = state.revisions.content;
    let fold_rev = state.revisions.fold;
    let dirty_from = state.dirty_from_block();
    let dirty_base = state.dirty_base_content_rev();
    if cache.last_scrollbar_active || scrollbar_is_guaranteed(state.blocks(), viewport) {
        let content_width = width.saturating_sub(1);
        let index = cache.height_index(
            state.blocks(),
            content_rev,
            fold_rev,
            content_width,
            dirty_from,
            dirty_base,
        );
        if viewport > 0 && index.total_rows > viewport {
            cache.last_scrollbar_active = true;
            return (index, content_width, true);
        }
        let full_index = cache.height_index(
            state.blocks(),
            content_rev,
            fold_rev,
            width,
            dirty_from,
            dirty_base,
        );
        cache.last_scrollbar_active = false;
        return (full_index, width, false);
    }
    let index = cache.height_index(
        state.blocks(),
        content_rev,
        fold_rev,
        width,
        dirty_from,
        dirty_base,
    );
    if viewport > 0 && index.total_rows > viewport {
        let content_width = width.saturating_sub(1);
        let index = cache.height_index(
            state.blocks(),
            content_rev,
            fold_rev,
            content_width,
            dirty_from,
            dirty_base,
        );
        cache.last_scrollbar_active = true;
        return (index, content_width, true);
    }
    cache.last_scrollbar_active = false;
    (index, width, false)
}

pub fn measure_scrollback(
    state: &AppState,
    width: u16,
    height: u16,
    cache: &mut WrapCache,
) -> ScrollMetrics {
    let regions = plan_regions(state, width, height, cache);
    let workspace = workspace_regions(state, to_ratatui(regions.scrollback));
    let notices = toast_row_count(state, workspace.transcript.height);
    let viewport = u64::from(workspace.transcript.height.saturating_sub(notices));
    let (index, _, _) = scrollback_index(state, workspace.transcript.width, viewport, cache);
    index.metrics(&state.scroll.mode, viewport)
}

#[cfg(test)]
fn menu_line(
    mut spans: Vec<Span<'static>>,
    selected: bool,
    width: usize,
    palette: &Palette,
) -> Line<'static> {
    if selected {
        let occupied: usize = spans.iter().map(Span::width).sum();
        if occupied < width {
            spans.push(Span::styled(
                " ".repeat(width - occupied),
                palette.menu_selected,
            ));
        }
        Line::from(spans).style(palette.menu_selected)
    } else {
        Line::from(spans)
    }
}

fn draw_state(
    backend: &mut FullscreenBackend,
    state: &mut AppState,
    capabilities: Capabilities,
    cache: &mut WrapCache,
) -> io::Result<(crate::layout::LayoutRegions, bool)> {
    let mut rendered_layout = None;
    backend.draw_synchronized(|frame| {
        let layout = render_frame_regions(frame, state, capabilities, cache);
        sync_visible_selection_text(state, cache);
        rendered_layout = Some(layout);
    })?;
    state.clear_dirty_from_block();
    if state.selection.is_some()
        && cache
            .painted_selection
            .as_ref()
            .is_none_or(|snapshot| !snapshot.valid)
    {
        let _ = reduce(state, Action::ClearScreenSelection);
    }
    Ok(rendered_layout.expect("frame rendered"))
}

pub fn render_frame(
    frame: &mut ratatui::Frame,
    state: &AppState,
    capabilities: Capabilities,
    cache: &mut WrapCache,
) {
    let _ = render_frame_regions(frame, state, capabilities, cache);
}

pub(crate) fn render_frame_regions(
    frame: &mut ratatui::Frame,
    state: &AppState,
    capabilities: Capabilities,
    cache: &mut WrapCache,
) -> (crate::layout::LayoutRegions, bool) {
    let sheet_open = any_sheet_open(state);
    let sheet_opened_ms = cache.note_sheet_frame(sheet_open, state.clock.elapsed_ms);
    let modal_open = dimmed_modal_open(state);
    let modal_opened_ms = cache.note_modal_frame(modal_open, state.clock.elapsed_ms);
    cache.selection_regions = [None, None];
    cache.selection_scroll_anchor = None;
    let mut palette = cache.palette(capabilities);
    if sheet_open {
        palette.focus_accent = focus_accent_style(
            palette.accent_bold,
            state.menu_focus_at_ms,
            state.clock.elapsed_ms,
            capabilities,
        );
        palette.sheet_top_rule = sheet_rule_style(
            palette.sheet_top_rule,
            palette.accent,
            sheet_opened_ms,
            state.clock.elapsed_ms,
            capabilities,
        );
    }
    let area = frame.area();
    frame.render_widget(
        ratatui::widgets::Block::default().style(palette.background),
        area,
    );
    let regions = plan_regions(state, area.width, area.height, cache);
    let session_visible = regions.session_rail.height > 0;
    let scrollback = to_ratatui(regions.scrollback);
    let workspace = workspace_regions(state, scrollback);
    let band = workspace_band(&workspace);
    let cursor_target = input_cursor_target(state);

    if session_visible {
        render_session_rail(
            frame,
            chrome_area(to_ratatui(regions.session_rail), band),
            state,
            &palette,
            capabilities,
        );
    }
    // The rail may suppress its spinner when it is hidden, idle, or otherwise
    // not useful.  Keep that decision separate from the user's motion
    // preference: completed blocks still receive the short transition
    // emphasis whenever reduced motion is not requested.
    let motion_visible = motion_on_screen(state, capabilities, cache, &regions);
    let rail_motion_capabilities = Capabilities {
        reduced_motion: capabilities.reduced_motion || !motion_visible,
        ..capabilities
    };
    let spinner_motion_enabled = !rail_motion_capabilities.reduced_motion;
    let (search_matches, matched_ids) = state.search.as_ref().map_or_else(
        || (Arc::default(), Arc::default()),
        |search| {
            cache.search_matches(
                state.blocks(),
                &search.query,
                search.filter,
                state.revisions.content,
            )
        },
    );
    let painted_phase = render_scrollback(
        frame,
        workspace.transcript,
        state,
        &palette,
        cache,
        capabilities,
        spinner_motion_enabled,
        !capabilities.reduced_motion,
        &search_matches,
        &matched_ids,
        session_visible,
    );
    if regions.todo.height > 0 {
        render_todo_dock(
            frame,
            chrome_area(to_ratatui(regions.todo), band),
            state,
            &palette,
            capabilities,
        );
    }
    render_divider(
        frame,
        chrome_area(to_ratatui(regions.todo_divider), band),
        palette.border,
    );
    let composer_area = chrome_area(to_ratatui(regions.composer), band);
    render_composer(
        frame,
        composer_area,
        state,
        &palette,
        capabilities,
        cache,
        cursor_target == Some(InputCursorTarget::Composer),
    );
    if let Some(suggestions) = &state.slash_suggestions {
        let matches = cache.slash_matches(state, &suggestions.query);
        render_slash_popup(
            frame,
            composer_area,
            suggestions,
            &matches,
            capabilities,
            &palette,
        );
    }
    if let Some(suggestions) = &state.mention_suggestions {
        render_mention_popup(
            frame,
            composer_area,
            suggestions,
            state,
            capabilities,
            &palette,
        );
    }
    render_interaction_overlay(frame, composer_area, state, &palette, capabilities);
    let activity = (activity_rows(state, &regions) > 0).then_some(FooterActivity {
        capabilities: Capabilities {
            reduced_motion: rail_motion_capabilities.reduced_motion
                || painted_phase.thinking_header,
            ..capabilities
        },
        painted: painted_phase,
        motion_allowed: !capabilities.reduced_motion,
    });
    render_operational_bar(
        frame,
        chrome_area(to_ratatui(regions.operational), band),
        state,
        &palette,
        capabilities,
        activity,
        cache,
    );
    if let Some(inspector) = workspace.inspector {
        render_inspector_panel(
            frame,
            inspector,
            state,
            state.inspector.active,
            &palette,
            capabilities,
            cache,
        );
    } else if let Some(kind) = state.inspector.active {
        // A floating inspector owns the content surface; do not select behind it.
        cache.selection_regions[0] = None;
        render_inspector_overlay(
            frame,
            scrollback,
            state,
            kind,
            &palette,
            capabilities,
            cache,
        );
    }
    if state.search.is_some() {
        render_search_bar(
            frame,
            workspace.transcript,
            state,
            &palette,
            &search_matches,
            cursor_target == Some(InputCursorTarget::Search),
        );
    }
    if modal_open {
        // The backdrop settles in; the modal drawn after it is never delayed.
        let entrance = modal_opened_ms
            .and_then(|at| backdrop_entrance_phase(at, state.clock.elapsed_ms, capabilities));
        dim_backdrop(
            frame,
            entrance.map_or(palette.backdrop, |step| palette.backdrop_entrance[step]),
        );
    }
    if let Some(overlay) = &state.model_overlay {
        let rows = cache.model_rows(overlay, &state.model_catalogs(), state.catalog_revision);
        render_model_overlay(
            frame,
            band,
            overlay,
            &state.model,
            state.auth_provider,
            state.effort,
            &state.model_catalogs(),
            &rows,
            &palette,
            capabilities,
            cursor_target == Some(InputCursorTarget::ModelFilter),
        );
    }
    if state.jobs_overlay.is_some() || state.job_exit_confirm.is_some() {
        render_jobs_overlay(frame, band, state, &palette, capabilities);
    }
    if let Some(overlay) = &state.mcp_overlay {
        mcp_view::render(
            frame,
            band,
            overlay,
            &state.mcp_servers,
            &palette,
            capabilities,
            cursor_target == Some(InputCursorTarget::McpSignIn),
        );
    }
    if let Some(picker) = &state.session_picker {
        render_session_picker(
            frame,
            band,
            picker,
            &palette,
            capabilities,
            cursor_target == Some(InputCursorTarget::SessionFilter),
        );
    }
    if let Some(overlay) = &state.effort_overlay {
        render_effort_overlay(
            frame,
            band,
            overlay,
            state.effort,
            &crate::api::ModelAlias::parse(&state.model)
                .map_or_else(|| state.model.clone(), |alias| alias.label().to_owned()),
            &palette,
            capabilities,
        );
    }
    if let Some(overlay) = &state.login_overlay {
        render_login_overlay(
            frame,
            band,
            overlay,
            &palette,
            capabilities,
            cursor_target == Some(InputCursorTarget::LoginApiKey),
        );
    }
    if let Some(query) = &state.palette_query {
        render_palette(
            frame,
            band,
            query,
            state.palette_selected,
            state.palette_viewport_start,
            &palette,
            capabilities,
            cache,
            cursor_target == Some(InputCursorTarget::Palette),
        );
    }
    if let Some(spans) = validate_painted_selection_spans(frame, state, cache) {
        crate::selection::highlight_spans(frame.buffer_mut(), &spans, palette.selection);
    }

    (regions, motion_visible)
}

/// Width available to draft text after the shared chrome inset, composer
/// border and ASCII prompt. This is the same budget used by `render_composer`
/// and keeps layout height/paint wrapping in lockstep across resize probes.
fn composer_text_budget_for_viewport(viewport_width: u16, _viewport_height: u16) -> u16 {
    horizontal_inset(ratatui::layout::Rect::new(0, 0, viewport_width, 1))
        .width
        .saturating_sub(UnicodeWidthStr::width(COMPOSER_PROMPT) as u16)
        .max(1)
}

fn composer_text_budget_for_area(area_width: u16, _boxed: bool) -> usize {
    area_width
        .saturating_sub(UnicodeWidthStr::width(COMPOSER_PROMPT) as u16)
        .max(1) as usize
}

fn plan_regions(
    state: &AppState,
    width: u16,
    height: u16,
    cache: &mut WrapCache,
) -> crate::layout::LayoutRegions {
    let todo_rows = todo_height(
        state.todo_dock_open,
        state.todo_items.len(),
        state
            .todo_items
            .iter()
            .any(|item| item.status == TodoItemStatus::InProgress),
    );
    let show_session =
        !state.blocks().is_empty() && !is_trivial_cwd(&state.cwd) && width >= 50 && height >= 12;
    let snapshot_width = composer_text_budget_for_viewport(width, height);
    let composer_lines = cache
        .composer_snapshot(&state.composer, snapshot_width)
        .total_lines
        .saturating_add(attachment_rows(&state.attachment_labels));
    plan_with_session_rail_and_composer(width, height, todo_rows, show_session, composer_lines)
}

fn welcome_visible(state: &AppState) -> bool {
    state.blocks().is_empty()
        && state.visible_notifications().next().is_none()
        && !state.working
        && !state.prompt_is_busy()
}

fn toast_row_count(state: &AppState, area_height: u16) -> u16 {
    if area_height == 0
        || state.mcp_overlay.is_some()
        || state.jobs_overlay.is_some()
        || state.job_exit_confirm.is_some()
    {
        return 0;
    }
    state.visible_toast_tail(3).len().min(area_height as usize) as u16
}

fn next_toast_visual_deadline_ms(
    state: &AppState,
    now_ms: u64,
    notice_count: u16,
    highlight_enabled: bool,
) -> Option<u64> {
    if notice_count == 0 {
        return None;
    }
    state
        .visible_toast_tail(usize::from(notice_count))
        .into_iter()
        .map(|notification| {
            let expiry_ms = notification.created_ms.saturating_add(INFO_TOAST_TTL_MS);
            if highlight_enabled {
                if let Some(step_ms) = next_settle_boundary_ms(notification.created_ms, now_ms) {
                    return step_ms;
                }
            }
            expiry_ms
        })
        .min()
}

/// The next instant a timed visual changes without any motion tick: the next
/// step of a settle emphasis or of the modal backdrop entrance, or the end of
/// the menu focus flash. Block timestamps come from the per-revision memo, so
/// the cost follows the blocks still inside a window, not the session size.
fn next_transition_visual_deadline_ms(
    state: &AppState,
    now_ms: u64,
    capabilities: Capabilities,
    cache: &mut WrapCache,
) -> Option<u64> {
    if capabilities.reduced_motion {
        return None;
    }
    let mut deadline: Option<u64> = None;
    let mut consider = |at_ms: Option<u64>| {
        let Some(next) = at_ms.and_then(|at_ms| next_settle_boundary_ms(at_ms, now_ms)) else {
            return;
        };
        deadline = Some(deadline.map_or(next, |current| current.min(next)));
    };
    consider(state.confirmed_setting.as_ref().map(|(_, at_ms)| *at_ms));
    consider(state.activity.as_ref().map(|activity| activity.started_ms));
    consider(
        state
            .cancellation
            .as_ref()
            .map(|cancellation| cancellation.requested_ms),
    );
    consider(state.retry.as_ref().map(|retry| retry.scheduled_ms));
    consider(
        state
            .last_execution
            .as_ref()
            .map(|execution| execution.ended_ms),
    );
    for &stamp in cache.transition_stamps_incremental(
        state.blocks(),
        state.revisions.content,
        state.dirty_from_block(),
        state.dirty_base_content_rev(),
        now_ms,
        INFO_TOAST_HIGHLIGHT_MS,
    ) {
        consider(Some(stamp));
    }
    if let Some(next) = cache
        .modal_opened_ms()
        .filter(|_| backdrop_entrance_enabled(capabilities) && dimmed_modal_open(state))
        .and_then(|opened| {
            next_step_boundary_ms(
                opened,
                now_ms,
                BACKDROP_ENTRANCE_STEP_MS,
                BACKDROP_ENTRANCE_MS,
            )
        })
    {
        deadline = Some(deadline.map_or(next, |current| current.min(next)));
    }
    if let Some(next) = cache
        .sheet_opened_ms()
        .filter(|_| backdrop_entrance_enabled(capabilities) && any_sheet_open(state))
        .and_then(|opened| {
            next_step_boundary_ms(opened, now_ms, SHEET_ENTRANCE_STEP_MS, SHEET_ENTRANCE_MS)
        })
    {
        deadline = Some(deadline.map_or(next, |current| current.min(next)));
    }
    if matches!(
        capabilities.color_depth,
        ColorDepth::TrueColor | ColorDepth::Ansi256
    ) && any_sheet_open(state)
    {
        if let Some(next) = state
            .menu_focus_at_ms
            .and_then(|at_ms| next_step_boundary_ms(at_ms, now_ms, 50, MENU_FOCUS_FLASH_MS))
        {
            deadline = Some(deadline.map_or(next, |current: u64| current.min(next)));
        }
    }
    deadline
}

/// Whether the run is animating at all. Only a blocking modal (dimmed
/// backdrop) pauses it; popups, search, todo focus, a pending question and
/// inspectors leave the animated surfaces readable, so they keep moving.
/// A terminal without focus keeps moving too: a run is often watched from
/// beside the window that has it, and a still frame there reads as a hang.
fn motion_needed(state: &AppState, capabilities: Capabilities, cache: &mut WrapCache) -> bool {
    if capabilities.reduced_motion
        || welcome_visible(state)
        || dimmed_modal_open(state)
        || state.cancellation.is_some()
        || state.retry.is_some()
        || activity_stalled(state)
    {
        return false;
    }
    state.working || cache.has_streaming_block(state.blocks(), state.revisions.content)
}

/// Silence after which the run is shown waiting rather than busy: the
/// footer names it (`sem novo conteúdo há …`), the spinner slows to the
/// one-second status tick and the motion clock stops. Twelve seconds, not
/// five: a provider commonly takes several seconds to the first token, and at
/// five the spinner dropped to 1 Hz while the model was still starting.
const ACTIVITY_STALL_MS: u64 = 12_000;

/// The provider has produced nothing for [`ACTIVITY_STALL_MS`] while the run
/// is still working. A tool that is executing is busy, not stalled: a build
/// or a test suite is silent for minutes, and the footer already says for
/// how long (`sem progresso há …`).
fn activity_stalled(state: &AppState) -> bool {
    state.working
        && state.cancellation.is_none()
        && state.retry.is_none()
        && !matches!(
            state.activity.as_ref().map(|activity| &activity.phase),
            Some(ActivityPhase::RunningTool(_))
        )
        && last_useful_update_age_ms(state).is_some_and(|age| age >= ACTIVITY_STALL_MS)
}

/// Motion is worth a repaint only when something animated is on screen: the
/// footer's activity spinner, or the transcript's thinking header, live tool
/// mark and streaming caret. Those exist only while the run is working, and
/// a floating inspector covers the transcript, so it leaves just the footer.
fn motion_on_screen(
    state: &AppState,
    capabilities: Capabilities,
    cache: &mut WrapCache,
    regions: &crate::layout::LayoutRegions,
) -> bool {
    if !motion_needed(state, capabilities, cache) {
        return false;
    }
    activity_rows(state, regions) > 0
        || (state.working
            && (state.inspector.active.is_none()
                || workspace_regions(state, to_ratatui(regions.scrollback))
                    .inspector
                    .is_some()))
}

/// Which live rows of the current phase the transcript painted this frame.
/// The footer's activity row drops the phase label it would only repeat.
#[derive(Clone, Copy, Debug, Default)]
struct PaintedPhase {
    /// The streaming `Pensando` header.
    thinking_header: bool,
    /// The row of a running tool call.
    live_tool: bool,
    /// A streaming assistant reply already showing text on screen.
    streaming_assistant: bool,
}

// The transcript painter keeps its independent layout, motion, notice, and
// search inputs explicit so callers cannot accidentally conflate their state.
#[allow(clippy::too_many_arguments)]
fn render_scrollback(
    frame: &mut ratatui::Frame,
    area: ratatui::layout::Rect,
    state: &AppState,
    palette: &Palette,
    cache: &mut WrapCache,
    capabilities: Capabilities,
    spinner_motion_enabled: bool,
    notice_highlight_enabled: bool,
    search_matches: &[usize],
    matched_ids: &std::collections::HashSet<crate::api::BlockId>,
    session_visible: bool,
) -> PaintedPhase {
    if area.width == 0 || area.height == 0 {
        return PaintedPhase::default();
    }
    frame.render_widget(
        ratatui::widgets::Block::default().style(palette.surface),
        area,
    );
    if welcome_visible(state) {
        render_welcome(frame, area, state, palette, capabilities);
        return PaintedPhase::default();
    }
    let notice_count = toast_row_count(state, area.height);
    let viewport = u64::from(area.height.saturating_sub(notice_count));
    let (index, content_width, scrollbar) = scrollback_index(state, area.width, viewport, cache);
    let content_rev = state.revisions.content;
    let fold_rev = state.revisions.fold;
    let metrics = index.metrics(&state.scroll.mode, viewport);
    let bottom = metrics.bottom_start;
    let start_row = metrics.viewport_start;
    cache.selection_scroll_anchor = metrics.top_anchor;
    let (mut idx, mut skip_rows) = index.locate(start_row);
    let mut rows = 0usize;
    // Geometric visibility is kept separate from animation capability.  A
    // visible streaming header suppresses the ActivityRail duplicate even
    // when reduced-motion or no-color leaves its glyph static.
    let mut streaming_header_visible = false;
    let mut live_tool_visible = false;
    let mut streaming_assistant_visible = false;
    let selected = cache.selected_block(state);
    let has_active_settle_stamp = !capabilities.reduced_motion
        && matches!(
            capabilities.color_depth,
            ColorDepth::TrueColor | ColorDepth::Ansi256
        )
        && cache
            .transition_stamps_incremental(
                state.blocks(),
                content_rev,
                state.dirty_from_block(),
                state.dirty_base_content_rev(),
                state.clock.elapsed_ms,
                INFO_TOAST_HIGHLIGHT_MS,
            )
            .iter()
            .any(|&stamp| stamp.saturating_add(SHEET_ENTRANCE_MS) > state.clock.elapsed_ms);
    let selected_search_id = state.search.as_ref().and_then(|search| {
        search_matches
            .get(search.selected)
            .and_then(|index| state.blocks().get(*index))
            .map(|block| &block.id)
    });
    let live_collapsed_group = if state.working {
        cache.tool_group_leader(state.blocks(), content_rev, fold_rev)
    } else {
        None
    };
    // Anchor short transcripts from the top with one breathing row below the
    // session rail when vertical space permits.
    let leading_space = u16::from(
        session_visible && viewport >= 12 && start_row == 0 && index.total_rows < viewport,
    );
    let text_area = ratatui::layout::Rect {
        x: area.x,
        y: area.y + leading_space,
        width: content_width,
        height: area.height.saturating_sub(leading_space),
    };
    let capacity = viewport.saturating_sub(u64::from(leading_space)) as usize;
    let buf = frame.buffer_mut();
    // One call in flight: its row moves and the footer stays still. Several
    // keep their still marks and leave the moving one to the footer.
    let single_live = tool_activity_is_active(state) && single_live_tool(state);
    let mut y = text_area.y;
    while idx < index.len() && rows < capacity && y < text_area.bottom() {
        let block_index = index.entry_start(idx);
        let (_, block, members) = index.entry(idx);
        idx += 1;
        let response_header = crate::block::response_header(state.blocks(), block_index);
        let selected_member = selected.as_ref().filter(|id| {
            matches!(block.kind(), BlockKind::Tool(_))
                && members.len() > 1
                && block.group_expanded
                && (*id != &block.id
                    || matches!(&state.scroll.mode, crate::app::FollowMode::Pinned(anchor)
                        if anchor.block_id == block.id && anchor.row_offset > 0))
        });
        let is_selected = selected.as_ref() == Some(&block.id) && selected_member.is_none();
        let show_enter_hint = is_selected
            || (state.scroll.is_live_edge()
                && metrics
                    .last_visible_foldable_anchor
                    .as_ref()
                    .is_some_and(|anchor| anchor.block_id == block.id)
                && (matches!(block.kind(), BlockKind::QueuedUser(_))
                    || live_collapsed_group
                        .as_ref()
                        .is_some_and(|leader| leader == &block.id)));
        let transition_gap = crate::block::transition_gap_with_header(
            state.blocks(),
            block_index,
            response_header.is_some(),
        );
        // Row of the block's own first line inside the entry: below whatever
        // leads it. For a Thinking block that is its header.
        let lead_rows = usize::from(block.turn_boundary_before())
            + response_header.map_or(0, crate::block::ResponseHeader::rows)
            + usize::from(transition_gap);
        let thinking_header_index =
            if members.len() == 1 && matches!(block.kind(), BlockKind::Thinking(_)) {
                lead_rows
            } else {
                0
            };
        let live_tool_candidate = members.len() == 1
            && matches!(block.kind(), BlockKind::Tool(tool) if !tool.historical)
            && matches!(
                block.lifecycle,
                BlockLifecycle::Pending | BlockLifecycle::Streaming
            );
        let skipped = usize::try_from(skip_rows).unwrap_or(usize::MAX);
        let thinking_header_candidate = matches!(block.kind(), BlockKind::Thinking(_))
            && block.lifecycle == BlockLifecycle::Streaming
            && skipped <= thinking_header_index;
        let ctx = BlockRender {
            palette,
            width: content_width,
            capabilities,
            selected: is_selected,
            frame: state.clock.frame,
            now_ms: state.clock.elapsed_ms,
            animate_thinking: spinner_motion_enabled
                && !streaming_header_visible
                && !capabilities.reduced_motion
                && thinking_header_candidate,
            caret_stalled: caret_is_stalled(state),
            narration: members.len() == 1
                && crate::block::is_narration(state.blocks(), block_index),
        };
        // Key on everything the produced lines depend on: each member's
        // generation/lifecycle/fold/timing folded together, selection and the
        // enter hint on the leader, and the wrap width.  The animated Thinking
        // glyph and the streaming caret are patched into the painted rows
        // after these static lines.  Only a member that is still running
        // contributes the current second (its clock), so ordinary clock ticks
        // never invalidate the rest of the transcript cache.
        let mut member_state = 0u64;
        for member in members {
            member_state = member_state
                .wrapping_mul(31)
                .wrapping_add(member.content_generation())
                .wrapping_mul(31)
                .wrapping_add(u64::from(member.lifecycle_tag()))
                .wrapping_mul(31)
                .wrapping_add(u64::from(member.fold_tag()))
                .wrapping_mul(31)
                .wrapping_add(member.started_ms.unwrap_or(u64::MAX))
                .wrapping_mul(31)
                .wrapping_add(member.ended_ms.unwrap_or(u64::MAX));
            if matches!(member.kind(), BlockKind::Thinking(_) | BlockKind::Tool(_))
                && member.lifecycle == BlockLifecycle::Streaming
            {
                member_state = member_state
                    .wrapping_mul(31)
                    .wrapping_add(state.clock.elapsed_ms / 1_000);
            }
            if matches!(member.kind(), BlockKind::Tool(_)) {
                member_state =
                    member_state
                        .wrapping_mul(31)
                        .wrapping_add(u64::from(tool_settle_level(
                            member,
                            state.clock.elapsed_ms,
                            capabilities,
                        )));
            }
            // Transition emphasis is a short-lived visual state. Key the
            // memo on its settle step (zero outside the window) so the style
            // advances and expires without adding the full frame clock to
            // every block cache entry.
            let settle = settle_phase(
                member.ended_ms.or(member.started_ms),
                state.clock.elapsed_ms,
                capabilities,
            );
            member_state = member_state
                .wrapping_mul(31)
                .wrapping_add(settle.map_or(0, |phase| u64::from(phase) + 1));
        }
        if let Some(header) = response_header {
            member_state = member_state
                .wrapping_mul(31)
                .wrapping_add(header.cache_tag());
        }
        member_state = member_state
            .wrapping_mul(31)
            .wrapping_add(selected_member.map_or(0, |id| {
                members
                    .iter()
                    .position(|member| &member.id == id)
                    .map_or(0, |index| index as u64 + 1)
            }));
        let key = (
            block.cache_identity(),
            member_state,
            u8::from(is_selected)
                | u8::from(show_enter_hint) << 1
                | u8::from(transition_gap) << 2
                | u8::from(ctx.narration) << 3,
            content_width,
        );
        // A block still being written gets a new key every generation; it
        // keeps its own slot instead of walking through the stable LRU.
        let streaming_entry = members
            .iter()
            .any(|member| member.lifecycle == BlockLifecycle::Streaming);
        let search_match = !matched_ids.is_empty()
            && (matched_ids.contains(&block.id)
                || members
                    .iter()
                    .any(|member| matched_ids.contains(&member.id)));
        let block_start_y = y;
        let (skip, written, total_block_len, last_line_width, thinking_header_present) =
            if members.len() == 1
                && block.lifecycle == BlockLifecycle::Streaming
                && matches!(block.kind(), BlockKind::Assistant(_))
            {
                let BlockKind::Assistant(text) = block.kind() else {
                    unreachable!();
                };
                let mut head = if let Some(header) = response_header {
                    response_header_lines(header, &ctx)
                } else {
                    Vec::new()
                };
                if transition_gap {
                    head.push(Line::default());
                }
                if block.turn_boundary_before() {
                    head.push(Line::default());
                }
                let text_width = crate::render::assistant_text_width(content_width);
                let styles = assistant_markdown_styles(palette, capabilities);
                const _: () = assert!(crate::render::ASSISTANT_PREFIX_COLS == 4);
                let indent = Span::styled("    ", palette.surface);
                let (prefix_arc, gap, tail_arc) =
                    cache.streaming_body_parts(block, text, text_width, styles, indent.clone());
                let reserved = Span::styled(" ", palette.assistant);
                let prefix_len = prefix_arc.as_ref().map_or(0, |arc| arc.len());
                let mut gap_line = gap.then(|| Line::from(vec![indent.clone()]));
                let tail_len = tail_arc.len();
                let mut extra_tail_line: Option<Line<'static>> = None;
                let mut reserve_cell: Option<(usize, usize)> = None;
                if tail_len > 0 {
                    let orig_w = tail_arc[tail_len - 1].width();
                    reserve_cell = Some((head.len() + prefix_len + usize::from(gap_line.is_some()) + tail_len - 1, orig_w));
                } else if let Some(gap_row) = gap_line.as_mut() {
                    gap_row.spans.push(reserved);
                } else if let Some(arc) = prefix_arc.as_ref().filter(|arc| !arc.is_empty()) {
                    let orig_w = arc[arc.len() - 1].width();
                    reserve_cell = Some((head.len() + arc.len() - 1, orig_w));
                } else {
                    extra_tail_line = Some(Line::from(vec![indent, reserved]));
                }
                let head_len = head.len();
                let gap_len = usize::from(gap_line.is_some());
                let extra_tail_len = usize::from(extra_tail_line.is_some());
                let total_len = head_len + prefix_len + gap_len + tail_len + extra_tail_len;
                let skip = (skip_rows as usize).min(total_len);
                skip_rows = 0;
                let written = total_len
                    .saturating_sub(skip)
                    .min(capacity.saturating_sub(rows))
                    .min(usize::from(text_area.bottom().saturating_sub(y)));
                let (full_fg, quiet_fg) = (palette.text.fg, palette.secondary.fg);
                for idx_in_block in skip..skip + written {
                    let line: &Line<'static> = if idx_in_block < head_len {
                        &head[idx_in_block]
                    } else {
                        let rel = idx_in_block - head_len;
                        if rel < prefix_len {
                            &prefix_arc.as_ref().expect("prefix")[rel]
                        } else if rel < prefix_len + gap_len {
                            gap_line.as_ref().expect("gap")
                        } else if rel < prefix_len + gap_len + tail_len {
                            &tail_arc[rel - prefix_len - gap_len]
                        } else {
                            extra_tail_line.as_ref().expect("extra tail")
                        }
                    };
                    buf.set_line(text_area.x, y, line, content_width);
                    if ctx.narration {
                        if let (Some(full), Some(quiet)) = (full_fg, quiet_fg) {
                            if full != quiet {
                                let end_x = text_area
                                    .x
                                    .saturating_add(line.width().min(usize::from(content_width)) as u16)
                                    .min(text_area.right());
                                for x in text_area.x..end_x {
                                    let cell = &mut buf[(x, y)];
                                    if cell.fg == full {
                                        cell.fg = quiet;
                                    }
                                }
                            }
                        }
                    }
                    if let Some((target_row, orig_w)) = reserve_cell {
                        if idx_in_block == target_row && orig_w < usize::from(content_width) {
                            let rx = text_area.x.saturating_add(orig_w as u16);
                            if rx < text_area.right() && y < text_area.bottom() {
                                buf[(rx, y)].set_char(' ').set_style(palette.assistant);
                            }
                        }
                    }
                    y += 1;
                }
                if written > 0 {
                    streaming_assistant_visible = true;
                }
                let last_width = if let Some((_, orig_w)) = reserve_cell {
                    orig_w.saturating_add(1)
                } else {
                    extra_tail_line
                        .as_ref()
                        .or(gap_line.as_ref())
                        .or_else(|| head.last())
                        .map_or(0, Line::width)
                };
                (skip, written, total_len, last_width, None)
            } else {
                let cached_lines = cache.get_block_lines(&key, streaming_entry);
                let block_lines = cached_lines.unwrap_or_else(|| {
                    // Cache only the stable projection. In particular, never
                    // retain a frame-specific spinner glyph in the body/header
                    // memo.
                    let static_ctx = BlockRender {
                        palette: ctx.palette,
                        width: ctx.width,
                        capabilities: ctx.capabilities,
                        selected: ctx.selected,
                        frame: ctx.frame,
                        now_ms: ctx.now_ms,
                        animate_thinking: false,
                        caret_stalled: ctx.caret_stalled,
                        narration: ctx.narration,
                    };
                    let mut built = if matches!(block.kind(), BlockKind::QueuedUser(_)) {
                        grouped_queued_user_lines(block, members, show_enter_hint, &static_ctx)
                    } else if matches!(block.kind(), BlockKind::Work(_)) {
                        work_lines(block, members, &static_ctx, cache)
                    } else if members.len() > 1 {
                        if crate::block::is_failed_tool(block)
                            && !members.iter().any(crate::block::is_complete_tool)
                        {
                            grouped_failed_tool_lines(
                                block,
                                members,
                                show_enter_hint,
                                selected_member,
                                &static_ctx,
                                cache,
                            )
                        } else if crate::block::is_complete_thinking(block) {
                            grouped_thinking_lines(block, members, &static_ctx, cache)
                        } else {
                            grouped_tool_lines(
                                block,
                                members,
                                show_enter_hint,
                                selected_member,
                                &static_ctx,
                                cache,
                            )
                        }
                    } else {
                        safe_block_lines(block, &static_ctx, cache)
                    };
                    if transition_gap {
                        built.insert(0, Line::default());
                    }
                    if let Some(header) = response_header {
                        let mut lines = response_header_lines(header, &static_ctx);
                        lines.append(&mut built);
                        built = lines;
                    }
                    cache.store_block_lines(key, built, streaming_entry)
                });
                let skip = (skip_rows as usize).min(block_lines.len());
                skip_rows = 0;
                let written = block_lines
                    .len()
                    .saturating_sub(skip)
                    .min(capacity.saturating_sub(rows))
                    .min(usize::from(text_area.bottom().saturating_sub(y)));
                // Lines are pre-wrapped to `content_width` by the same contract
                // the HeightIndex measures; writing straight into the buffer
                // avoids materializing an owned Vec<Line> per frame.
                for line in &block_lines[skip..skip + written] {
                    buf.set_line(text_area.x, y, line, content_width);
                    y += 1;
                }
                let last_width = block_lines.last().map_or(0, Line::width);
                let pending_label = block
                    .awaiting_agent()
                    .then(|| block_lines.len().saturating_sub(1));
                (skip, written, block_lines.len(), last_width, pending_label)
            };
        // The streaming caret fills the cell reserved at the end of the answer
        // being written: a one-cell patch, so blinking never rebuilds lines.
        if members.len() == 1
            && matches!(block.kind(), BlockKind::Assistant(_))
            && block.lifecycle == BlockLifecycle::Streaming
            && written > 0
            && skip + written == total_block_len
        {
            let caret_style = streaming_caret_style(
                palette.assistant,
                palette.muted,
                ctx.frame,
                ctx.caret_stalled,
                capabilities,
            );
            if let Some(style) = caret_style {
                let x = text_area
                    .x
                    .saturating_add(last_line_width.saturating_sub(1) as u16);
                if x < text_area.right() {
                    buf[(x, y - 1)].set_char('\u{258f}').set_style(style);
                }
            }
        }
        if text_area.width > 0 {
            let awaiting_header_only =
                block.awaiting_agent() && matches!(block.kind(), BlockKind::User(_)) && total_block_len > 0;
            if let Some(raw_tone) =
                rail_tone(block, palette).or_else(|| awaiting_header_only.then_some(palette.assistant))
            {
                let tone = raw_tone;
                // The turn's edge: one cell of tone down the gutter of every row
                // the block painted, over the surfaces already there (the prompt
                // band, a diff, a code block). The breathing rows between blocks
                // keep their own row.
                let rail = glyph(capabilities, '\u{258f}', '|');
                let header_rows = response_header.map_or(0, crate::block::ResponseHeader::rows);
                // The rail starts at the label that opens the turn: the blank row
                // above it and the breathing rows between blocks keep their own
                // row.
                let lead_blank = response_header.map_or(0, |header| usize::from(header.lead_blank));
                // A prompt still waiting for the agent ends with the agent's header:
                // its label is the last row of the block.
                let pending_label = thinking_header_present;
                // The `● Slim` label is the agent's, whichever block carries it.
                let label_row = response_header.map(|_| lead_blank).or(pending_label);
                let gap_row = transition_gap.then_some(header_rows);
                let boundary_row = block
                    .turn_boundary_before()
                    .then_some(header_rows + usize::from(transition_gap));
                let user_air_row = (matches!(
                    block.kind(),
                    BlockKind::User(_) | BlockKind::QueuedUser(_)
                ) && !block.awaiting_agent()
                    && total_block_len > 0)
                    .then_some(total_block_len - 1);
                for (offset, row) in (block_start_y..y).enumerate() {
                    let index = skip + offset;
                    if (awaiting_header_only && index + 1 != total_block_len)
                        || index < lead_blank
                        || Some(index) == gap_row
                        || Some(index) == boundary_row
                        || Some(index) == user_air_row
                    {
                        continue;
                    }
                    // A row under the keyboard cursor keeps its marker where the
                    // rail would stand: the cursor is the reader's own position.
                    if buf[(text_area.x, row)].symbol() == ">" {
                        continue;
                    }
                    let cell = &mut buf[(text_area.x, row)];
                    cell.set_char(rail);
                    let fg = if Some(index) == label_row {
                        if response_header.is_some_and(|header| header.failed) {
                            palette.error.fg
                        } else if response_header.is_some_and(|header| header.cancelled) {
                            palette.warning.fg
                        } else {
                            palette.assistant.fg
                        }
                    } else {
                        tone.fg
                    };
                    if let Some(fg) = fg {
                        cell.set_fg(fg);
                    }
                }
            }
        }
        // Subtle 200ms settle flash on the `●` dot when an assistant answer finishes.
        if has_active_settle_stamp {
            if let Some(header) = response_header.filter(|h| !h.failed && !h.cancelled) {
                let dot_index = usize::from(header.lead_blank);
                if dot_index >= skip && dot_index < skip + written && text_area.width > 2 {
                    let ended_ms = state.blocks()[block_index..]
                        .iter()
                        .take_while(|b| {
                            !matches!(b.kind(), BlockKind::User(_) | BlockKind::QueuedUser(_))
                        })
                        .filter(|b| {
                            matches!(b.kind(), BlockKind::Assistant(_))
                                && b.lifecycle == BlockLifecycle::Complete
                        })
                        .filter_map(|b| b.ended_ms)
                        .last();
                    if let Some(ended_ms) = ended_ms {
                        let settled_dot = answer_settle_style(
                            palette.assistant_bold,
                            Some(ended_ms),
                            ctx.now_ms,
                            capabilities,
                        );
                        if settled_dot != palette.assistant_bold {
                            let row = block_start_y + (dot_index - skip) as u16;
                            buf[(text_area.x + 2, row)].set_style(settled_dot);
                        }
                    }
                }
            }
        }
        if search_match && written > 0 {
            let selected_match = selected_search_id
                .is_some_and(|id| id == &block.id || members.iter().any(|member| &member.id == id));
            let highlight = if selected_match {
                palette.surface_alt.patch(palette.accent_bold)
            } else {
                palette.surface_alt
            };
            buf.set_style(
                ratatui::layout::Rect {
                    x: text_area.x,
                    y: y - written as u16,
                    width: content_width,
                    height: written as u16,
                },
                highlight,
            );
        }
        // Thinking lines are cached without the clock.  Patch exactly the
        // indicator cell on the visible streaming header, preserving the
        // cached cell's foreground/background/modifiers (including selection
        // and search overlays).
        let header_written = skip <= thinking_header_index
            && skip.saturating_add(written) > thinking_header_index
            && thinking_header_candidate;
        if header_written {
            streaming_header_visible = true;
        }
        if live_tool_candidate && skip <= lead_rows && skip.saturating_add(written) > lead_rows {
            live_tool_visible = true;
            let glyph_x = text_area.x.saturating_add(2);
            let glyph_y = block_start_y.saturating_add((lead_rows - skip) as u16);
            // The motion clock stops while the run stalls; the mark then steps
            // once a second with the footer's indicator instead of freezing.
            let stalled = activity_stalled(state);
            if single_live
                && (spinner_motion_enabled || stalled)
                && !capabilities.reduced_motion
                && glyph_x < text_area.right()
                && glyph_y < text_area.bottom()
            {
                // The row is cached with its still mark; only this cell moves.
                let mark = if stalled {
                    slow_spinner_glyph(state.clock.elapsed_ms, capabilities)
                } else {
                    spinner_glyph(state.clock.frame, capabilities)
                };
                buf[(glyph_x, glyph_y)].set_char(mark);
                if !stalled {
                    if let Some(fg) = pulse_style(palette.accent, ctx.frame, 0.40, capabilities).fg
                    {
                        buf[(glyph_x, glyph_y)].set_fg(fg);
                    }
                    // Shimmer the command/verb segment before the ` · ` elapsed separator.
                    let label_x = glyph_x.saturating_add(2);
                    let mut label_len = 0u16;
                    let right = text_area.right();
                    while label_x.saturating_add(label_len) < right {
                        let cx = label_x.saturating_add(label_len);
                        if buf[(cx, glyph_y)].symbol() == "·" {
                            label_len = label_len.saturating_sub(1);
                            break;
                        }
                        label_len += 1;
                    }
                    while label_len > 0
                        && buf[(label_x + label_len - 1, glyph_y)].symbol() == " "
                    {
                        label_len -= 1;
                    }
                    if let Some(base_fg) = palette.text.fg {
                        apply_buffer_shimmer(
                            buf,
                            label_x,
                            glyph_y,
                            label_len,
                            base_fg,
                            ctx.frame,
                            capabilities,
                        );
                    }
                }
            }
        }
        if header_written
            && !ctx.animate_thinking
            && activity_stalled(state)
            && !capabilities.reduced_motion
        {
            // The motion clock is off while the run stalls; the marker steps
            // once a second with the footer's indicator.
            let glyph_x = text_area.x.saturating_add(2);
            let glyph_y =
                block_start_y.saturating_add((thinking_header_index.saturating_sub(skip)) as u16);
            if glyph_x < text_area.right() && glyph_y < text_area.bottom() {
                buf[(glyph_x, glyph_y)]
                    .set_char(slow_spinner_glyph(state.clock.elapsed_ms, capabilities));
            }
        }
        if ctx.animate_thinking && header_written {
            let glyph_x = text_area.x.saturating_add(2);
            let glyph_y =
                block_start_y.saturating_add((thinking_header_index.saturating_sub(skip)) as u16);
            if glyph_x < text_area.right() && glyph_y < text_area.bottom() {
                buf[(glyph_x, glyph_y)].set_char(spinner_glyph(ctx.frame, ctx.capabilities));
                if let Some(fg) =
                    pulse_style(palette.accent, ctx.frame, 0.40, ctx.capabilities).fg
                {
                    buf[(glyph_x, glyph_y)].set_fg(fg);
                }
                if let Some(base_fg) = palette.reasoning.fg {
                    let label_len = THINKING_LABEL.chars().count() as u16;
                    apply_buffer_shimmer(
                        buf,
                        glyph_x.saturating_add(2),
                        glyph_y,
                        label_len,
                        base_fg,
                        ctx.frame,
                        ctx.capabilities,
                    );
                }
            }
        }
        rows += written;
    }
    // Optimistic prompt echo: render the user's message and pending `● Slim`
    // header immediately while `prompt_preparation` runs, avoiding a frozen
    // welcome screen or blank gap before the worker emits `UserMessageAdded`.
    if state.scroll.is_live_edge() {
        if let Some(prep) = state.current_prompt_preparation() {
            let trimmed = prep.prompt.trim_start();
            if !trimmed.is_empty() && !trimmed.starts_with('/') {
                if !state.blocks().is_empty() && y < text_area.bottom() {
                    y += 1;
                }
                let preview_ctx = BlockRender {
                    palette,
                    width: content_width,
                    capabilities,
                    selected: false,
                    frame: state.clock.frame,
                    now_ms: state.clock.elapsed_ms,
                    animate_thinking: false,
                    caret_stalled: false,
                    narration: false,
                };
                let preview = user_message_lines(&prep.prompt, &preview_ctx, None, true);
                let mut slim_row = None;
                for (i, line) in preview.iter().enumerate() {
                    if y >= text_area.bottom() {
                        break;
                    }
                    buf.set_line(text_area.x, y, line, content_width);
                    if i + 1 == preview.len() {
                        slim_row = Some(y);
                    }
                    y += 1;
                }
                if let Some(row) = slim_row {
                    if text_area.width > 0 {
                        let cell = &mut buf[(text_area.x, row)];
                        cell.set_char(glyph(capabilities, '\u{258f}', '|'));
                        if let Some(fg) = palette.assistant.fg {
                            cell.set_fg(fg);
                        }
                    }
                }
            }
        }
    }
    // Only painted transcript rows, excluding its gutter, scrollbar and toasts.
    let selection_rect = ratatui::layout::Rect {
        x: text_area.x.saturating_add(2),
        y: text_area.y,
        width: content_width.saturating_sub(2),
        height: y.saturating_sub(text_area.y).min(viewport as u16),
    };
    if selection_rect.width > 0 && selection_rect.height > 0 {
        cache.selection_regions[0] = Some(selection_rect);
    }
    if scrollbar {
        let track = viewport.max(1);
        let thumb = ((viewport * viewport) / index.total_rows.max(1)).clamp(1, track);
        let max_top = track.saturating_sub(thumb);
        let thumb_top = start_row
            .saturating_mul(max_top)
            .checked_div(bottom)
            .unwrap_or(0)
            .min(max_top);
        // One cell per row, written straight into the buffer: building a
        // `Vec<Line>` for a Paragraph costs ~3 allocations per visible row
        // on every frame the scrollbar is painted.
        let bar_x = area.x + area.width.saturating_sub(1);
        // Where shades are fine enough, color alone sets the thumb apart and
        // it stays a hairline; coarser depths keep the heavier stroke.
        let thumb_glyph = if matches!(
            capabilities.color_depth,
            ColorDepth::TrueColor | ColorDepth::Ansi256
        ) {
            "│"
        } else {
            "┃"
        };
        for row in 0..track {
            let (glyph, style) = if row >= thumb_top && row < thumb_top.saturating_add(thumb) {
                (thumb_glyph, palette.scrollbar_thumb)
            } else {
                ("│", palette.scrollbar_track)
            };
            frame
                .buffer_mut()
                .set_string(bar_x, area.y + row as u16, glyph, style);
        }
    }
    if notice_count > 0 {
        let history_count = state.notification_history().len().saturating_sub(1);
        let available_width = area.width.saturating_sub(2) as usize;
        let notices: Vec<Line> = state
            .visible_toast_tail(notice_count as usize)
            .into_iter()
            .map(|notice| {
                let label = notification_toast_label(notice, history_count, available_width);
                let base_style = match notice.priority {
                    NotificationPriority::Error => palette.error,
                    NotificationPriority::Warning => palette.warning,
                    NotificationPriority::Info => palette.muted,
                };
                let style = settled(
                    base_style,
                    notice_highlight_enabled
                        .then(|| {
                            settle_phase_since(
                                state.clock.elapsed_ms.saturating_sub(notice.created_ms),
                            )
                        })
                        .flatten(),
                    capabilities.color_depth,
                );
                Line::from(vec![
                    Span::styled("  ", palette.surface),
                    Span::styled(label, style),
                ])
            })
            .collect();
        let toast_area = ratatui::layout::Rect {
            x: area.x,
            y: area.y + area.height - notice_count,
            width: area.width,
            height: notice_count,
        };
        frame.render_widget(Paragraph::new(notices).style(palette.surface), toast_area);
    }
    PaintedPhase {
        thinking_header: streaming_header_visible,
        live_tool: live_tool_visible,
        streaming_assistant: streaming_assistant_visible,
    }
}

fn notification_toast_label(
    notice: &crate::app::Notification,
    history_count: usize,
    max_width: usize,
) -> String {
    let mut label = sanitize_terminal_text(notice.as_str());
    if notice.repeat_count > 1 {
        label.push_str(&format!(" · {}x", notice.repeat_count));
    }
    if history_count > 0 {
        label.push_str(&format!(
            " · +{} histórico{}",
            history_count,
            if history_count == 1 { "" } else { "s" }
        ));
    }
    // The `…` marks that the Diagnostics history holds the full text; the
    // marker is counted in terminal cells, so wide glyphs cannot spill.
    truncate_cells(&label, max_width)
}

/// Inputs of the footer's activity row, decided where the transcript painted.
#[derive(Clone, Copy, Debug)]
struct FooterActivity {
    capabilities: Capabilities,
    painted: PaintedPhase,
    // The user's motion preference. `capabilities.reduced_motion` also turns
    // on whenever the motion clock is idle (a retry wait, a modal), which is
    // not a request for stillness.
    motion_allowed: bool,
}

/// The run's phase as the footer reads it: indicator, phase (or the run total
/// when the transcript already shows the phase), elapsed, staleness and
/// near-limit budgets, fitted to `width` cells. Every state reads the same
/// way: what is going on, then for how long.
fn activity_spans(
    state: &AppState,
    width: u16,
    palette: &Palette,
    activity: FooterActivity,
    show_budgets: bool,
) -> Vec<Span<'static>> {
    let FooterActivity {
        capabilities,
        painted,
        motion_allowed,
    } = activity;
    let elapsed = activity_elapsed(state);
    let cancellation = state.cancellation.as_ref();
    let retry = state.retry.as_ref();
    // The transcript shows the phase, the rail shows the run: while the live
    // row of the current phase is on screen the rail carries the run total
    // instead of repeating the phase label. A single running call is a
    // restatement of its row; several are summarized only by the label.
    let phase_in_transcript = match state.activity.as_ref().map(|activity| &activity.phase) {
        Some(ActivityPhase::Thinking) => painted.thinking_header,
        Some(ActivityPhase::Responding) => painted.streaming_assistant && !activity_stalled(state),
        _ => painted.live_tool && tool_activity_is_active(state) && single_live_tool(state),
    };
    let run_total = state
        .run_started_ms
        .map(|started| state.clock.elapsed_ms.saturating_sub(started) / 1_000)
        .filter(|_| phase_in_transcript && cancellation.is_none() && retry.is_none());
    let semantic_style = if cancellation.is_some() || retry.is_some() {
        palette.warning
    } else {
        palette.text
    };
    let semantic_style = settled(
        semantic_style,
        freshest_phase([
            settle_phase(
                cancellation.map(|value| value.requested_ms),
                state.clock.elapsed_ms,
                capabilities,
            ),
            settle_phase(
                retry.map(|value| value.scheduled_ms),
                state.clock.elapsed_ms,
                capabilities,
            ),
            settle_phase(
                state.activity.as_ref().map(|value| value.started_ms),
                state.clock.elapsed_ms,
                capabilities,
            ),
        ]),
        capabilities.color_depth,
    );
    // Waiting on a retry or a cancellation is not a busy loop, so the
    // motion clock stays off. The label already says which wait it is and
    // the color marks it; the marker advances once a second with the
    // status tick, so the wait visibly is not stuck.
    let indicator = if cancellation.is_some() || retry.is_some() {
        if motion_allowed {
            slow_spinner_glyph(state.clock.elapsed_ms, capabilities)
        } else {
            glyph(
                capabilities,
                '\u{21bb}',
                if retry.is_some() { '~' } else { '!' },
            )
        }
    } else if motion_allowed && activity_stalled(state) {
        // Waiting, not working: one step per second says the run is alive
        // without a busy spinner over a stalled phase.
        slow_spinner_glyph(state.clock.elapsed_ms, capabilities)
    } else {
        spinner_glyph(state.clock.frame, capabilities)
    };
    let shimmer_active = motion_allowed
        && !capabilities.reduced_motion
        && !activity_stalled(state)
        && cancellation.is_none()
        && retry.is_none();
    let indicator_style = if shimmer_active {
        pulse_style(semantic_style, state.clock.frame, 0.38, capabilities)
    } else {
        semantic_style
    };
    let mut spans = if let Some(total) = run_total {
        // The row of the phase is on screen and carries the one moving
        // indicator; here a still mark and the run's clock are enough.
        vec![
            Span::styled(
                format!("{} ", glyph(capabilities, '\u{25cb}', '~')),
                palette.secondary,
            ),
            Span::styled(format!("{RUN_LABEL} · {total}s"), palette.secondary),
        ]
    } else {
        let mut spans = vec![Span::styled(format!("{indicator} "), indicator_style)];
        let phase_text = activity_label(state);
        if shimmer_active {
            spans.extend(shimmer_spans(
                &phase_text,
                semantic_style,
                state.clock.frame,
                capabilities,
            ));
        } else {
            spans.push(Span::styled(phase_text, semantic_style));
        }
        if elapsed > 0 {
            spans.push(Span::styled(format!(" · {elapsed}s"), palette.muted));
        }
        spans
    };
    if let Some(age) = last_useful_update_age_ms(state) {
        if age >= ACTIVITY_STALL_MS && cancellation.is_none() && retry.is_none() {
            let stale_label = if tool_activity_is_active(state) {
                "sem progresso"
            } else {
                "sem novo conteúdo"
            };
            let stale = format!(" · {stale_label} há {}", duration_label(age));
            let occupied: usize = spans.iter().map(|span| span.width()).sum();
            if occupied + UnicodeWidthStr::width(stale.as_str()) <= width as usize {
                spans.push(Span::styled(stale, palette.muted));
            }
        }
    }
    if show_budgets {
        for (name, used, limit) in [
            ("turnos", state.turns_used, state.max_turns),
            ("leituras", state.tools_used_read, state.max_read_tool_calls),
            (
                "edições",
                state.tools_used_mutating,
                state.max_mutating_tool_calls,
            ),
        ] {
            if !budget_near_limit(used, limit) {
                continue;
            }
            let counter = format!(" · {name} {used}/{limit}");
            let occupied: usize = spans.iter().map(|span| span.width()).sum();
            if occupied + UnicodeWidthStr::width(counter.as_str()) <= width as usize {
                spans.push(Span::styled(counter, palette.warning));
            }
        }
    }
    spans
}

/// Spans cut to `width` cells, closing with `…` when something was dropped.
fn truncate_spans(spans: Vec<Span<'static>>, width: usize) -> Vec<Span<'static>> {
    let total: usize = spans.iter().map(Span::width).sum();
    if total <= width {
        return spans;
    }
    let budget = width.saturating_sub(1);
    let mut used = 0usize;
    let mut kept = Vec::new();
    let mut last_style = Style::default();
    for span in spans {
        if used >= budget {
            break;
        }
        last_style = span.style;
        let room = budget - used;
        if span.width() <= room {
            used += span.width();
            kept.push(span);
        } else {
            let cut = truncate_cells(&span.content, room);
            used += UnicodeWidthStr::width(cut.as_str());
            kept.push(Span::styled(cut, span.style));
        }
    }
    if width > 0 {
        kept.push(Span::styled("…", last_style));
    }
    kept
}

fn last_useful_update_age_ms(state: &AppState) -> Option<u64> {
    let latest = [state.last_provider_content_ms, state.last_tool_progress_ms]
        .into_iter()
        .flatten()
        .max()
        .or(state.run_started_ms)?;
    Some(state.clock.elapsed_ms.saturating_sub(latest))
}

/// Exactly one tool call is in flight, so its transcript row says all that
/// the rail's phase label would.
fn single_live_tool(state: &AppState) -> bool {
    state
        .active_turn_blocks()
        .iter()
        .filter(|block| {
            matches!(
                block.lifecycle,
                BlockLifecycle::Pending | BlockLifecycle::Streaming
            ) && matches!(block.kind(), BlockKind::Tool(tool) if !tool.historical)
        })
        .take(2)
        .count()
        == 1
}

fn tool_activity_is_active(state: &AppState) -> bool {
    matches!(
        state.activity.as_ref().map(|activity| &activity.phase),
        Some(
            ActivityPhase::PreparingTool(_)
                | ActivityPhase::QueuedTool(_)
                | ActivityPhase::RunningTool(_)
        )
    )
}

pub(crate) fn last_collapsed_tool_group_leader(blocks: &[Block]) -> Option<BlockId> {
    let mut index = blocks.len();
    while index > 0 {
        index -= 1;
        let block = &blocks[index];
        if !matches!(block.kind(), BlockKind::Tool(_)) {
            continue;
        }
        let group = crate::block::consecutive_settled_tool_span(blocks, index)
            .filter(|(start, end)| crate::block::is_tool_group(blocks, *start, *end));
        let span = if let Some((start, _)) = group {
            Some((start, true))
        } else if crate::block::is_failed_tool(block) {
            crate::block::consecutive_identical_failed_tool_span(blocks, index)
                .map(|(start, end)| (start, end.saturating_sub(start) > 1))
        } else {
            None
        };
        let Some((start, grouped)) = span else {
            continue;
        };
        if grouped && !blocks[start].group_expanded {
            return Some(blocks[start].id.clone());
        }
        index = start;
    }
    None
}

fn grouped_tool_lines(
    leader: &Block,
    members: &[Block],
    show_enter_hint: bool,
    selected_member: Option<&BlockId>,
    ctx: &BlockRender<'_>,
    cache: &mut WrapCache,
) -> Vec<Line<'static>> {
    let accumulated_duration_ms: Option<u64> =
        members
            .iter()
            .try_fold(0u64, |acc, block| match block.kind() {
                BlockKind::Tool(tool) => tool
                    .duration_ms
                    .map(|duration| acc.saturating_add(duration)),
                _ => Some(acc),
            });
    let duration = batch_duration_ms(members)
        .map(|value| format!(" · {}", duration_label(value)))
        .or_else(|| {
            accumulated_duration_ms.map(|value| format!(" · acumulado {}", duration_label(value)))
        })
        .unwrap_or_default();
    let failures = if leader.group_expanded {
        crate::block::GroupFailures::default()
    } else {
        crate::block::group_failures(members)
    };
    // Refused calls a later success made moot: counted here, listed on Enter.
    let duration = format!("{duration}{}", rejection_tally(failures.folded_rejections));
    let marker = if ctx.selected { "> " } else { "  " };
    // An open group points down, like an open thought; closed it keeps the
    // check that says its calls settled.
    let complete = if leader.group_expanded {
        glyph(ctx.capabilities, '\u{25be}', 'v')
    } else {
        glyph(ctx.capabilities, '\u{2713}', '+')
    };
    let names: Vec<&str> = members
        .iter()
        .filter_map(|block| match block.kind() {
            // The check stands for what passed. A failed call has its own
            // row below and is not repeated under the check.
            BlockKind::Tool(tool) if crate::block::is_complete_tool(block) => {
                Some(tool.name.as_str())
            }
            _ => None,
        })
        .collect();
    let tool_count = names.len();
    let phrase = completed_tool_phrase(&names);
    let detailed = if phrase.is_empty() {
        format!("{tool_count} ferramentas{duration}")
    } else {
        format!("{phrase}{duration}")
    };
    let compact = format!("{tool_count} ferramentas{duration}");
    let chrome = UnicodeWidthStr::width(marker)
        + UnicodeWidthStr::width(" ")
        + UnicodeWidthChar::width(complete).unwrap_or(0);
    let named = (tool_count <= 2)
        .then(|| {
            named_group_detail(
                members,
                &duration,
                (ctx.width as usize).saturating_sub(chrome),
            )
        })
        .flatten();
    let detail = if let Some(named) = named {
        named
    } else if chrome + UnicodeWidthStr::width(detailed.as_str()) <= ctx.width as usize {
        detailed
    } else {
        compact
    };
    let glyph_text = format!("{complete} ");
    let completion_phase = freshest_phase(
        members
            .iter()
            .filter(|member| matches!(member.lifecycle, BlockLifecycle::Complete))
            .map(|member| settle_phase(member.ended_ms, ctx.now_ms, ctx.capabilities)),
    );
    // The row takes the weight of the most consequential call it folds.
    let strongest = members
        .iter()
        .filter(|block| crate::block::is_complete_tool(block))
        .filter_map(|block| match block.kind() {
            BlockKind::Tool(tool) => Some(tool_effect(&tool.name)),
            _ => None,
        })
        .max()
        .unwrap_or(ToolEffect::Observes);
    let completion_style = if completion_phase.is_some() {
        settled(
            ctx.palette.success,
            completion_phase,
            ctx.capabilities.color_depth,
        )
    } else {
        settled_marker_style(strongest, ctx.palette)
    };
    let content_width = ctx.width as usize;
    let label_style = if completion_phase.is_some() {
        settled(
            ctx.palette.secondary,
            completion_phase,
            ctx.capabilities.color_depth,
        )
    } else {
        settled_verb_style(strongest, ctx.palette)
    };
    let mut lines = vec![tool_group_header_line(
        marker,
        (glyph_text, completion_style),
        (detail, label_style),
        leader.group_expanded,
        show_enter_hint,
        content_width,
        ctx.palette,
    )];
    if leader.group_expanded {
        lines.extend(grouped_tool_member_lines(
            members,
            selected_member,
            ctx,
            cache,
        ));
    } else {
        lines.extend(group_failure_lines(
            members,
            &failures.rows,
            selected_member,
            ctx,
            cache,
        ));
    }
    lines
}

/// ` · 3 recusadas`: refused calls a group folded into its header.
fn rejection_tally(count: usize) -> String {
    match count {
        0 => String::new(),
        1 => " · 1 recusada".into(),
        count => format!(" · {count} recusadas"),
    }
}

/// What a small group did, in its own words: the short label of each call
/// (`Editou src/parser.rs · $ cargo test parser`) so consecutive groups can be
/// told apart. A long label is shortened with the usual ellipsis down to a
/// readable minimum; when the labels still do not fit `room` cells the group
/// reads as counts instead.
fn named_group_detail(members: &[Block], duration: &str, room: usize) -> Option<String> {
    const MIN_LABEL_CELLS: usize = 14;
    let mut labels: Vec<String> = members
        .iter()
        .filter(|block| crate::block::is_complete_tool(block))
        .map(tool_short_label)
        .collect::<Option<_>>()?;
    let separators = UnicodeWidthStr::width(" · ") * labels.len().saturating_sub(1);
    let fixed = separators + UnicodeWidthStr::width(duration);
    let total = |labels: &[String]| -> usize {
        labels
            .iter()
            .map(|label| UnicodeWidthStr::width(label.as_str()))
            .sum::<usize>()
            + fixed
    };
    // The longest label gives up what it can (down to the floor), then the
    // next one, until everything fits or every label is at its floor.
    while total(&labels) > room {
        let excess = total(&labels) - room;
        let longest = labels
            .iter()
            .enumerate()
            .filter(|(_, label)| UnicodeWidthStr::width(label.as_str()) > MIN_LABEL_CELLS)
            .max_by_key(|(_, label)| UnicodeWidthStr::width(label.as_str()))
            .map(|(index, _)| index)?;
        let current = UnicodeWidthStr::width(labels[longest].as_str());
        let target = current.saturating_sub(excess).max(MIN_LABEL_CELLS);
        labels[longest] = truncate_cells(&labels[longest], target);
    }
    Some(format!("{}{duration}", labels.join(" · ")))
}

/// One call as its collapsed row names it, without status or timing: the verb
/// and target (`Leu src/parser.rs`), or `$ command` for a shell call. A call
/// with no target says nothing a count does not, so it has no label.
fn tool_short_label(block: &Block) -> Option<String> {
    let BlockKind::Tool(tool) = block.kind() else {
        return None;
    };
    let name = sanitize_terminal_text(&tool.name);
    let args = sanitize_terminal_text(&tool.arguments_summary);
    let target = first_tool_segment(&args).map(|segment| tool_target(&segment))?;
    if is_command_target(&target) {
        return Some(target);
    }
    Some(format!("{} {target}", tool_title(&name, block.lifecycle)))
}

/// Rows a collapsed group keeps for its failures, one step in from the
/// header: the failed call as its own row reads it with `×N` for identical
/// repeats, a short `depois passou` row when the same call later succeeded,
/// or one short row per refusal reason shared by calls with different targets.
fn group_failure_lines(
    members: &[Block],
    rows: &[crate::block::GroupFailureRow],
    selected_member: Option<&BlockId>,
    ctx: &BlockRender<'_>,
    cache: &mut WrapCache,
) -> Vec<Line<'static>> {
    rows.iter()
        .map(|row| {
            let member = &members[row.member];
            if row.recovered || !row.same_call {
                return short_failure_line(member, row, selected_member, ctx);
            }
            let suffix = if row.repeats > 1 {
                format!(" · ×{}", row.repeats)
            } else {
                String::new()
            };
            let width = ctx
                .width
                .saturating_sub(2)
                .saturating_sub(UnicodeWidthStr::width(suffix.as_str()) as u16)
                .max(1);
            let mut line = tool_member_lines(
                member,
                selected_member == Some(&member.id),
                ctx.palette,
                ctx.capabilities,
                width,
                ctx.frame,
                ctx.now_ms,
                false,
                cache,
            )
            .into_iter()
            .next()
            .unwrap_or_default();
            let mut spans = vec![Span::raw("  ")];
            spans.append(&mut line.spans);
            if !suffix.is_empty() {
                spans.push(Span::styled(suffix, ctx.palette.secondary));
            }
            Line::from(spans)
        })
        .collect()
}

/// A failure in one short row: what failed and how. A failure the group later
/// fixed says `depois passou` and recedes; a refusal shared by calls with
/// different targets names none of them. Durations and the rest of the output
/// stay behind Enter.
fn short_failure_line(
    member: &Block,
    row: &crate::block::GroupFailureRow,
    selected_member: Option<&BlockId>,
    ctx: &BlockRender<'_>,
) -> Line<'static> {
    let BlockKind::Tool(tool) = member.kind() else {
        return Line::default();
    };
    let name = sanitize_terminal_text(&tool.name);
    let target = first_tool_segment(&sanitize_terminal_text(&tool.arguments_summary))
        .map(|segment| tool_target(&segment));
    let command_row =
        target.as_deref().is_some_and(is_command_target) || (!row.same_call && name == "shell");
    let title = match target.as_deref() {
        Some(target) if is_command_target(target) => target[..1].to_owned(),
        _ if command_row => "$".to_owned(),
        _ => tool_title(&name, BlockLifecycle::Failed),
    };
    let mut parts = vec![ToolDetailPart::fixed(title.clone())];
    if let Some(target) = target.filter(|_| row.same_call) {
        parts.push(ToolDetailPart::flexible(command_text(target, command_row), 0, 1).attached());
    }
    if let Some(reason) = short_failure_reason(&tool.preview)
        .split(" · ")
        .next()
        .filter(|reason| !reason.is_empty())
    {
        parts.push(ToolDetailPart::flexible(reason.to_owned(), 1, 1));
    }
    if row.repeats > 1 {
        parts.push(ToolDetailPart::fixed(format!("×{}", row.repeats)));
    }
    if row.recovered {
        parts.push(ToolDetailPart::fixed("depois passou".into()));
    }
    let marker = if selected_member == Some(&member.id) {
        "> "
    } else {
        "  "
    };
    let glyph_text = format!("{} ", glyph(ctx.capabilities, '\u{2715}', 'x'));
    let occupied = 2 + UnicodeWidthStr::width(marker) + UnicodeWidthStr::width(glyph_text.as_str());
    let detail = fit_tool_detail(parts, (ctx.width as usize).saturating_sub(occupied));
    // Fixed later in the same group: the mark recedes instead of alarming.
    let (glyph_style, text_style) = if row.recovered {
        (ctx.palette.muted, ctx.palette.muted)
    } else {
        (ctx.palette.error, ctx.palette.secondary)
    };
    let mut spans = vec![
        Span::raw("  "),
        Span::styled(marker.to_owned(), ctx.palette.muted),
        Span::styled(glyph_text, glyph_style),
    ];
    spans.extend(tool_detail_spans(&detail, &title, text_style, ctx.palette));
    Line::from(spans)
}

/// Returns wall-clock duration for a grouped batch when every non-historical
/// tool member has both lifecycle timestamps.  Parallel calls therefore do
/// not inflate the headline with the sum of their individual durations.
fn batch_duration_ms(members: &[Block]) -> Option<u64> {
    let mut started = None;
    let mut ended = None;
    let mut saw_tool = false;
    for block in members {
        let BlockKind::Tool(tool) = block.kind() else {
            continue;
        };
        if tool.historical {
            continue;
        }
        saw_tool = true;
        let block_started = block.started_ms?;
        let block_ended = block.ended_ms?;
        started = Some(started.map_or(block_started, |value: u64| value.min(block_started)));
        ended = Some(ended.map_or(block_ended, |value: u64| value.max(block_ended)));
    }
    if saw_tool {
        Some(ended?.saturating_sub(started?))
    } else {
        None
    }
}

fn grouped_thinking_lines(
    leader: &Block,
    members: &[Block],
    ctx: &BlockRender<'_>,
    cache: &mut WrapCache,
) -> Vec<Line<'static>> {
    let count = members
        .iter()
        .filter(|block| crate::block::is_complete_thinking(block))
        .count()
        .max(members.len());
    let mut lines = vec![thinking_header(leader, count, ctx)];
    if leader.fold == FoldState::Expanded {
        for member in members {
            let BlockKind::Thinking(text) = member.kind() else {
                continue;
            };
            lines.extend(
                cache
                    .wrapped_body(
                        member,
                        BodyKind::Thinking,
                        ctx.width,
                        member.lifecycle != BlockLifecycle::Streaming,
                        || thinking_body_lines(text, ctx.width, ctx.palette),
                        cached_lines_bytes,
                    )
                    .iter()
                    .cloned(),
            );
        }
    }
    lines
}

/// An expanded thought under its header: italic in the reasoning hue, apart
/// from the answer, with the titles of a summary upright and bold.
fn thinking_body_lines(text: &str, width: u16, palette: &Palette) -> Vec<Line<'static>> {
    let rows = crate::thought::body_rows(text, thinking_body_width(width));
    thinking_body_lines_from_rows(&rows, palette)
}

fn thinking_body_lines_from_rows(rows: &[(String, bool)], palette: &Palette) -> Vec<Line<'static>> {
    let prose = palette.reasoning.add_modifier(Modifier::ITALIC);
    let title = palette.reasoning.add_modifier(Modifier::BOLD);
    rows.iter()
        .map(|(row, is_title)| {
            Line::from(Span::styled(
                format!("    {row}"),
                if *is_title { title } else { prose },
            ))
        })
        .collect()
}

fn grouped_failed_tool_lines(
    leader: &Block,
    members: &[Block],
    show_enter_hint: bool,
    selected_member: Option<&BlockId>,
    ctx: &BlockRender<'_>,
    cache: &mut WrapCache,
) -> Vec<Line<'static>> {
    let count = members
        .iter()
        .filter(|block| crate::block::is_failed_tool(block))
        .count();
    let (name, preview, target) = match leader.kind() {
        BlockKind::Tool(tool) => (
            sanitize_terminal_text(&tool.name),
            sanitize_terminal_text(&tool.preview),
            first_tool_segment(&sanitize_terminal_text(&tool.arguments_summary))
                .map(|segment| (tool_target(&segment), segment))
                .filter(|(target, segment)| target != segment)
                .map(|(target, _)| target),
        ),
        _ => (String::new(), String::new(), None),
    };
    let reason_text = short_failure_reason(&preview);
    let command_row = target.as_deref().is_some_and(is_command_target);
    let title = match target.as_deref() {
        Some(target) if command_row => target[..1].to_owned(),
        _ => tool_title(&name, BlockLifecycle::Failed),
    };
    let mut parts = vec![ToolDetailPart::fixed(title)];
    if let Some(target) = target {
        parts.push(ToolDetailPart::flexible(command_text(target, command_row), 0, 1).attached());
    }
    if count > 1 {
        parts.push(ToolDetailPart::fixed(format!("×{count}")).attached());
    }
    if reason_text.is_empty() {
        parts.push(ToolDetailPart::fixed("falhou".into()));
    } else {
        parts.push(ToolDetailPart::flexible(reason_text, 1, 1));
    }
    let marker = if ctx.selected { "> " } else { "  " };
    let failed = if leader.group_expanded {
        glyph(ctx.capabilities, '\u{25be}', 'v')
    } else {
        glyph(ctx.capabilities, '\u{2715}', 'x')
    };
    let glyph_text = format!("{failed} ");
    let marker_width = UnicodeWidthStr::width(marker);
    let content_width = ctx.width as usize;
    let occupied = marker_width + UnicodeWidthStr::width(glyph_text.as_str());
    let reason = fit_tool_detail(parts, content_width.saturating_sub(occupied));
    let mut lines = vec![tool_group_header_line(
        marker,
        (glyph_text, ctx.palette.error),
        (reason, ctx.palette.secondary),
        leader.group_expanded,
        show_enter_hint,
        content_width,
        ctx.palette,
    )];
    if leader.group_expanded {
        lines.extend(grouped_tool_member_lines(
            members,
            selected_member,
            ctx,
            cache,
        ));
    }
    lines
}

fn tool_group_header_line(
    marker: &str,
    glyph: (String, Style),
    label: (String, Style),
    expanded: bool,
    show_enter_hint: bool,
    width: usize,
    palette: &Palette,
) -> Line<'static> {
    let hint = "Enter detalhes";
    let marker_width = UnicodeWidthStr::width(marker);
    let header_width =
        UnicodeWidthStr::width(glyph.0.as_str()) + UnicodeWidthStr::width(label.0.as_str());
    let hint_width = UnicodeWidthStr::width(hint);
    let mut spans = vec![
        Span::styled(marker.to_owned(), palette.muted),
        Span::styled(glyph.0, glyph.1),
        Span::styled(label.0, label.1),
    ];
    if !expanded && show_enter_hint && marker_width + header_width + 3 + hint_width <= width {
        spans.push(Span::raw("   "));
        spans.push(Span::styled(hint.to_owned(), palette.muted));
    }
    Line::from(spans)
}

fn inspector_tool_row_parts(
    lifecycle: BlockLifecycle,
    tool_name: &str,
    historical: bool,
    palette: &Palette,
    symbols: (&'static str, &'static str, &'static str, &'static str),
) -> (&'static str, Style, String, Style) {
    if historical {
        (
            "-",
            palette.muted,
            format!("{tool_name} · histórico"),
            palette.muted,
        )
    } else {
        let (done, failed, cancelled, active) = symbols;
        let (status, status_style) = match lifecycle {
            BlockLifecycle::Complete => (done, palette.success),
            BlockLifecycle::Failed => (failed, palette.error),
            BlockLifecycle::Cancelled => (cancelled, palette.warning),
            BlockLifecycle::Pending | BlockLifecycle::Streaming => (active, palette.tool),
        };
        (status, status_style, tool_name.to_owned(), palette.text)
    }
}

fn grouped_tool_member_lines(
    members: &[Block],
    selected: Option<&BlockId>,
    ctx: &BlockRender<'_>,
    cache: &mut WrapCache,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    // The members of an open group sit one step in from its header; so do
    // the details and the thoughts that belong to them.
    let width = ctx
        .width
        .saturating_sub(crate::render::GROUP_MEMBER_INDENT)
        .max(1);
    for member in members {
        let member_ctx = BlockRender {
            selected: selected == Some(&member.id),
            width,
            ..*ctx
        };
        let rows = if matches!(member.kind(), BlockKind::Tool(_)) {
            tool_member_lines(
                member,
                member_ctx.selected,
                ctx.palette,
                ctx.capabilities,
                width,
                ctx.frame,
                ctx.now_ms,
                true,
                cache,
            )
        } else {
            safe_block_lines(member, &member_ctx, cache)
        };
        lines.extend(rows.into_iter().map(|mut row| {
            row.spans.insert(
                0,
                Span::raw(" ".repeat(usize::from(crate::render::GROUP_MEMBER_INDENT))),
            );
            row
        }));
    }
    lines
}

fn short_failure_reason(preview: &str) -> String {
    let line = tool_preview_line(preview);
    let mut kept = Vec::new();
    for part in line.split(" · ").filter(|part| !part.is_empty()) {
        if is_tool_telemetry_segment(part) {
            continue;
        }
        kept.push(part);
    }
    if kept.is_empty() {
        line.split(" · ")
            .find(|part| !part.is_empty())
            .unwrap_or("")
            .to_owned()
    } else {
        kept.join(" · ")
    }
}

fn is_tool_telemetry_segment(part: &str) -> bool {
    let lower = part.to_ascii_lowercase();
    lower.contains('=')
        || lower.starts_with("out ")
        || lower.starts_with("err ")
        || lower.starts_with("stdout")
        || lower.starts_with("stderr")
}

/// Marker of a settled call: green only where a change was applied.
fn settled_marker_style(effect: ToolEffect, palette: &Palette) -> Style {
    if effect == ToolEffect::Changes {
        palette.success
    } else {
        palette.muted
    }
}

/// Verb of a settled call: reads recede; commands and edits read one step up.
fn settled_verb_style(effect: ToolEffect, palette: &Palette) -> Style {
    if effect == ToolEffect::Observes {
        palette.muted
    } else {
        palette.secondary
    }
}

#[allow(clippy::too_many_arguments)]
fn tool_member_lines(
    block: &Block,
    selected: bool,
    palette: &Palette,
    capabilities: Capabilities,
    width: u16,
    _frame: u64,
    now_ms: u64,
    expanded_member: bool,
    cache: &mut WrapCache,
) -> Vec<Line<'static>> {
    let BlockKind::Tool(state) = block.kind() else {
        return Vec::new();
    };
    let effect = tool_effect(&state.name);
    let (glyph_text, glyph_style, name_style, status) = match block.lifecycle {
        BlockLifecycle::Pending => (
            format!("{} ", glyph(capabilities, '\u{25cb}', 'o')),
            palette.muted,
            palette.tool,
            None,
        ),
        BlockLifecycle::Streaming => (
            format!("{} ", glyph(capabilities, '\u{25cb}', '~')),
            palette.accent,
            palette.text,
            None,
        ),
        BlockLifecycle::Complete if state.historical => {
            ("- ".into(), palette.muted, palette.muted, Some("histórico"))
        }
        BlockLifecycle::Complete => (
            format!("{} ", glyph(capabilities, '\u{2713}', '+')),
            settled_marker_style(effect, palette),
            settled_verb_style(effect, palette),
            None,
        ),
        BlockLifecycle::Failed => (
            format!("{} ", glyph(capabilities, '\u{2715}', 'x')),
            palette.error,
            palette.secondary,
            Some("falhou"),
        ),
        BlockLifecycle::Cancelled => (
            format!("{} ", glyph(capabilities, '\u{25a0}', 'x')),
            palette.warning,
            palette.muted,
            Some("cancelada"),
        ),
    };
    // The glyph and the verb ease from a brighter tone to their resting one
    // right after the call settles, success or failure.
    let settle = tool_settle_level(block, now_ms, capabilities);
    let glyph_style = tool_settled(glyph_style, settle, capabilities.color_depth);
    let name_style = tool_settled(name_style, settle, capabilities.color_depth);
    let marker = if selected { "> " } else { "  " };
    let name = sanitize_terminal_text(&state.name);
    let args = sanitize_terminal_text(&state.arguments_summary);
    // A running command's last output line rides after the clock instead of
    // among the call's own segments. Its collapsed row is the command, the
    // clock and that line: the byte counts and the time limit are telemetry
    // and wait behind Enter, the limit coming forward only when it is close.
    let live_shell =
        block.lifecycle == BlockLifecycle::Streaming && !state.historical && state.name == "shell";
    let quiet_live = live_shell && block.fold != FoldState::Expanded && !expanded_member;
    let preview_line = tool_preview_line(&state.preview);
    let (live_tail, preview) = match live_shell
        .then(|| split_shell_progress(&preview_line))
        .flatten()
    {
        Some((tail, _)) if quiet_live => (tail, String::new()),
        Some((tail, counts)) => (tail, counts),
        None => (None, preview_line),
    };
    let limit_is_far = |segment: &str| {
        limit_segment_ms(segment).is_some_and(|limit| {
            let elapsed = now_ms.saturating_sub(block.started_ms.unwrap_or(now_ms));
            elapsed.saturating_mul(5) < limit.saturating_mul(4)
        })
    };
    let first_target = first_tool_segment(&args).map(|segment| tool_target(&segment));
    let command_row = !state.historical && first_target.as_deref().is_some_and(is_command_target);
    let show_args = !state.historical
        && (block.lifecycle == BlockLifecycle::Streaming
            || block.fold == FoldState::Expanded
            || expanded_member);
    let collapsed_failure = matches!(block.lifecycle, BlockLifecycle::Failed)
        && block.fold != FoldState::Expanded
        && !expanded_member;
    let show_preview = !state.historical
        && (show_args || block.lifecycle == BlockLifecycle::Failed)
        && !collapsed_failure;
    // A collapsed completed call still carries useful evidence. Keep one
    // short argument segment (the target) and one preview segment (the
    // observable result) on its summary row; the full payload remains behind
    // Enter details.
    let show_compact_context = !state.historical
        && !show_args
        && !collapsed_failure
        && block.fold != FoldState::Expanded
        && matches!(
            block.lifecycle,
            BlockLifecycle::Complete | BlockLifecycle::Cancelled
        );
    // Collapsed rows (settled or failed) keep the call's target and its
    // edit size; the full argument list stays behind Enter details.
    // A failure keeps only a recognized target: unknown `key=value`
    // arguments read as telemetry next to the failure reason.
    let compact_target = (show_compact_context || collapsed_failure)
        .then(|| first_tool_segment(&args))
        .flatten()
        .map(|segment| (tool_target(&segment), segment))
        .filter(|(target, segment)| !collapsed_failure || target != segment)
        .map(|(target, _)| command_text(target, command_row));
    let compact_stats = (show_compact_context || collapsed_failure)
        .then(|| {
            args.split(" · ")
                .find(|segment| edit_stats_segment(segment).is_some())
                .map(str::to_owned)
        })
        .flatten();
    let compact_result = show_compact_context
        .then(|| first_tool_segment(&preview))
        .flatten()
        .and_then(|segment| compact_tool_result(&name, segment));
    let failure_reason = collapsed_failure
        .then(|| short_failure_reason(&preview))
        .filter(|reason| !reason.is_empty());
    // A preview segment that only restates the target (`src/lib.rs`,
    // `patched src/lib.rs:2`) says nothing the title row does not.
    let preview_segments: Vec<&str> = preview
        .split(" · ")
        .filter(|value| !value.is_empty())
        .filter(|value| {
            !show_args
                || command_row
                || first_target
                    .as_deref()
                    .is_none_or(|target| target.chars().count() < 3 || !value.contains(target))
        })
        .collect();
    let preview_shown = (show_preview && !preview_segments.is_empty())
        || failure_reason.is_some()
        || compact_result.is_some();
    // Restored calls keep their raw name: a past-tense verb would imply an
    // outcome that history does not record. A command reads as itself: `$`
    // or `!` already says it runs, and the glyph says how it settled.
    let title = if state.historical {
        name
    } else if command_row {
        first_target
            .as_deref()
            .and_then(|target| target.split(' ').next())
            .unwrap_or("$")
            .to_owned()
    } else {
        tool_title(&name, block.lifecycle)
    };
    let mut parts = vec![ToolDetailPart::fixed(title.clone())];
    if show_args {
        for (index, value) in args
            .split(" · ")
            .filter(|value| !value.is_empty())
            .enumerate()
            .filter(|(index, value)| *index == 0 || !quiet_live || !limit_is_far(value))
        {
            parts.push(if index == 0 {
                ToolDetailPart::flexible(command_text(tool_target(value), command_row), 0, 1)
                    .attached()
            } else {
                ToolDetailPart::fixed(value.to_owned())
            });
        }
    } else {
        if let Some(target) = compact_target {
            parts.push(ToolDetailPart::flexible(target, 0, 1).attached());
        }
        if let Some(stats) = compact_stats {
            parts.push(ToolDetailPart::fixed(stats));
        }
    }
    if let Some(reason) = failure_reason {
        parts.push(ToolDetailPart::flexible(reason, 1, 1));
    } else if show_preview {
        for (index, value) in preview_segments.into_iter().enumerate() {
            parts.push(if index == 0 {
                ToolDetailPart::flexible(value.to_owned(), 1, 1)
            } else {
                ToolDetailPart::fixed(value.to_owned())
            });
        }
    } else if let Some(result) = compact_result {
        parts.push(ToolDetailPart::flexible(result, 1, 1));
    }
    if let Some(value) = state.duration_ms {
        parts.push(ToolDetailPart::fixed(duration_label(value)));
    } else if block.lifecycle == BlockLifecycle::Streaming {
        // Same slot the settled duration takes, so the row keeps its shape and
        // a parallel batch shows which call is the slow one.
        if let Some(elapsed) = running_elapsed_label(block.started_ms, now_ms) {
            parts.push(ToolDetailPart::fixed(elapsed));
        }
    }
    if let Some(value) = status.filter(|_| !preview_shown) {
        parts.push(ToolDetailPart::fixed(value.to_owned()));
    }
    let occupied = UnicodeWidthStr::width(marker) + UnicodeWidthStr::width(glyph_text.as_str());
    let available = (width as usize).saturating_sub(occupied);
    // The selected row says what Enter does to it, on the right, and only
    // when the row keeps enough room for its own words.
    let hint = state
        .enter_hint(block.fold)
        .filter(|_| selected)
        .filter(|hint| available >= TOOL_HINT_MIN_DETAIL_CELLS + 2 + hint.len());
    let hint_reserve = hint.map_or(0, |hint| hint.len() + 2);
    let available = available.saturating_sub(hint_reserve);
    let detail = fit_tool_detail(parts, available);
    let mut header_spans = vec![
        Span::styled(marker.to_owned(), palette.muted),
        Span::styled(glyph_text, glyph_style),
    ];
    header_spans.extend(tool_detail_spans(&detail, &title, name_style, palette));
    if let Some(tail) = live_tail {
        // Whatever the row leaves free, never more: nothing else shrinks for
        // it and the row keeps its single line.
        let room = available.saturating_sub(
            UnicodeWidthStr::width(detail.as_str()) + UnicodeWidthStr::width(" · "),
        );
        if room >= LIVE_TAIL_MIN_CELLS {
            header_spans.push(Span::styled(" · ", palette.muted));
            header_spans.push(Span::styled(crate::thought::fit(&tail, room), palette.tail));
        }
    }
    if let Some(hint) = hint {
        let used: usize = header_spans
            .iter()
            .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
            .sum();
        let gap = (width as usize).saturating_sub(used + hint.len());
        if gap >= 2 {
            header_spans.push(Span::raw(" ".repeat(gap)));
            header_spans.push(Span::styled(hint, palette.secondary));
        }
    }
    let mut lines = vec![Line::from(header_spans)];
    if block.fold == FoldState::Expanded && state.has_expanded_body() {
        let body_width = width.saturating_sub(4).max(1);
        // The rail keeps its quiet tone; only the block's surface carries over.
        let rail = palette.code_rail.patch(Style {
            bg: palette.code_block.bg,
            ..Style::default()
        });
        let streaming = block.lifecycle == BlockLifecycle::Streaming;
        let pre_wrapped = if streaming {
            cache.scratch_raw_body(block, BodyKind::ToolOutput, width)
        } else {
            None
        };
        let style_for_kind = |kind: Option<DiffRowKind>| match kind {
            Some(DiffRowKind::Added) => palette.diff_add.patch(palette.diff_add_bg),
            Some(DiffRowKind::Removed) => palette.diff_remove.patch(palette.diff_remove_bg),
            Some(DiffRowKind::Header) => palette.muted.patch(palette.code_block),
            None => palette.secondary.patch(palette.code_block),
        };
        if let Some(ScratchRawBody::ToolOutput(rows)) = pre_wrapped.as_deref() {
            lines.extend(rows.iter().map(|(padded, kind)| {
                Line::from(vec![
                    Span::raw("  "),
                    Span::styled(TOOL_BODY_RAIL, rail),
                    Span::styled(padded.clone(), style_for_kind(*kind)),
                ])
            }));
        } else {
            lines.extend(
                cache
                    .wrapped_body(
                        block,
                        BodyKind::ToolOutput,
                        width,
                        !streaming,
                        || {
                            // The typed projection preserves the text measured by
                            // layout and keeps tool output independent of diff markers.
                            let diff_rows = state.diff_rows();
                            state
                                .expanded_body()
                                .split('\n')
                                .enumerate()
                                .flat_map(|(index, source)| {
                                    // The details sit on the same surface as a code
                                    // block: a rail on the left and the block's
                                    // background behind every row.
                                    let style =
                                        style_for_kind(diff_rows.get(index).map(|(kind, _)| *kind));
                                    render_plain(source, body_width)
                                        .into_iter()
                                        .map(move |row| {
                                            Line::from(vec![
                                                Span::raw("  "),
                                                Span::styled(TOOL_BODY_RAIL, rail),
                                                Span::styled(
                                                    pad_cells(&row, body_width as usize),
                                                    style,
                                                ),
                                            ])
                                        })
                                })
                                .collect()
                        },
                        cached_lines_bytes,
                    )
                    .iter()
                    .cloned(),
            );
        }
    }
    if block.fold == FoldState::Expanded {
        if let Some(note) = state.page_note() {
            let text = match note {
                ToolPageNote::Loading => "carregando\u{2026}".to_owned(),
                ToolPageNote::MorePages => {
                    format!("{} Enter para mais", glyph(capabilities, '\u{22ef}', '.'))
                }
            };
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(TOOL_BODY_RAIL, palette.code_rail),
                Span::styled(text, palette.muted),
            ]));
        }
    }
    lines
}

/// The rail that frames an open call's details, like a code block's.
const TOOL_BODY_RAIL: &str = "\u{2502} ";

/// Fewest cells a selected call's own detail keeps before the Enter hint
/// gives way.
const TOOL_HINT_MIN_DETAIL_CELLS: usize = 24;

/// Narrowest tail worth showing; below it the row would only show a stub.
const LIVE_TAIL_MIN_CELLS: usize = 8;

/// Splits the progress of a running command (`<last line> · out N B · err M B`)
/// into its last output line, whitespace folded, and the byte counts. Nothing
/// has been printed yet when the line is the harness's `no output yet`; a
/// preview in any other shape is left alone.
fn split_shell_progress(preview: &str) -> Option<(Option<String>, String)> {
    let segments: Vec<&str> = preview.split(" · ").collect();
    let [line @ .., out, err] = segments.as_slice() else {
        return None;
    };
    if line.is_empty() || !out.starts_with("out ") || !err.starts_with("err ") {
        return None;
    }
    let line = line.join(" · ");
    let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
    let counts = format!("{out} · {err}");
    Some((
        (!line.is_empty() && line != "no output yet").then_some(line),
        counts,
    ))
}

/// The time limit a command's summary states (`limit 600s`, `limit 250ms`).
fn limit_segment_ms(segment: &str) -> Option<u64> {
    let value = segment.strip_prefix("limit ")?;
    match value.strip_suffix("ms") {
        Some(millis) => millis.parse().ok(),
        None => value
            .strip_suffix('s')?
            .parse::<u64>()
            .ok()
            .map(|seconds| seconds.saturating_mul(1_000)),
    }
}

/// First line of a tool's preview as a summary row reads it. Runtime
/// annotations (`[note: …]`) belong to the details view, and a managed job's
/// control text (`job_id=… state=… elapsed_ms=…`) reads as a sentence; the
/// row already carries the elapsed time in its own slot.
fn tool_preview_line(preview: &str) -> String {
    let line = sanitize_terminal_text(preview.lines().next().unwrap_or_default());
    let line = match line.find("[note:") {
        Some(start) => line[..start].trim_end_matches([' ', '·']).to_owned(),
        None => line,
    };
    let mut words = line.split_whitespace();
    if let (Some(id), Some(state), Some(elapsed), None) =
        (words.next(), words.next(), words.next(), words.next())
    {
        if let (Some(id), Some(state), Some(_)) = (
            id.strip_prefix("job_id="),
            state.strip_prefix("state="),
            elapsed.strip_prefix("elapsed_ms="),
        ) {
            return format!("{id} {}", job_state_label(state));
        }
    }
    line
}

fn first_tool_segment(value: &str) -> Option<String> {
    value
        .split(" · ")
        .map(str::trim)
        .find(|part| !part.is_empty())
        .map(str::to_owned)
}

/// A model command (`$ cmd`) or a user command (`! cmd`).
fn is_command_target(target: &str) -> bool {
    target.starts_with("$ ") || target.starts_with("! ")
}

/// The command without its sigil, which the row already shows as its title.
fn command_text(target: String, command_row: bool) -> String {
    if command_row && is_command_target(&target) {
        target[2..].to_owned()
    } else {
        target
    }
}

/// `+N -M` line stats that the event projection appends to a patch summary.
fn edit_stats_segment(segment: &str) -> Option<(&str, &str)> {
    let digits = |value: &str| !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit());
    let (added, removed) = segment.trim().strip_prefix('+')?.split_once(" -")?;
    (digits(added) && digits(removed)).then_some((added, removed))
}

/// Collapsed result segment worth a row: a clean exit and the textual
/// patch/write receipts add nothing that the title and stats do not say.
fn compact_tool_result(name: &str, segment: String) -> Option<String> {
    (!matches!(name, "patch" | "write") && segment != "exit 0").then_some(segment)
}

fn tool_detail_spans(
    detail: &str,
    title: &str,
    action_style: Style,
    palette: &Palette,
) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    for (index, segment) in detail.split(" · ").enumerate() {
        if index > 0 {
            spans.push(Span::styled(" · ", palette.muted));
        }
        // The title and its attached target share the first segment.
        if let Some(target) = (index == 0)
            .then(|| segment.strip_prefix(title))
            .flatten()
            .and_then(|rest| rest.strip_prefix(' '))
        {
            spans.push(Span::styled(title.to_owned(), action_style));
            spans.push(Span::styled(format!(" {target}"), palette.secondary));
            continue;
        }
        if index > 0 {
            if let Some((added, removed)) = edit_stats_segment(segment) {
                spans.push(Span::styled(format!("+{added}"), palette.diff_add));
                spans.push(Span::styled(" ", palette.muted));
                spans.push(Span::styled(format!("-{removed}"), palette.diff_remove));
                continue;
            }
        }
        let style = if index == 0 {
            action_style
        } else if is_duration_segment(segment) {
            palette.muted
        } else {
            palette.secondary
        };
        spans.push(Span::styled(segment.to_owned(), style));
    }
    spans
}

fn is_duration_segment(segment: &str) -> bool {
    let trimmed = segment.trim();
    let numeric = |value: &str| {
        !value.is_empty()
            && value
                .chars()
                .all(|character| character.is_ascii_digit() || character == '.')
    };
    trimmed.strip_suffix("ms").is_some_and(numeric)
        || trimmed.strip_suffix('s').is_some_and(|value| {
            numeric(value)
                || value
                    .split_once('m')
                    .is_some_and(|(minutes, seconds)| numeric(minutes) && numeric(seconds))
        })
}

/// Whole-second clock for a call that is still running (`12s`, `1m05s`).
/// Nothing is shown in the first second, so quick calls never flash a `0s`.
fn running_elapsed_label(started_ms: Option<u64>, now_ms: u64) -> Option<String> {
    let seconds = now_ms.saturating_sub(started_ms?) / 1_000;
    match seconds {
        0 => None,
        1..=59 => Some(format!("{seconds}s")),
        _ => Some(format!("{}m{:02}s", seconds / 60, seconds % 60)),
    }
}

struct ToolDetailPart {
    text: String,
    shrink_priority: Option<u8>,
    min_width: usize,
    /// Joined to the previous part by a space instead of ` · `, so a verb
    /// and its target read as one phrase.
    attached: bool,
}

impl ToolDetailPart {
    fn fixed(text: String) -> Self {
        Self {
            text,
            shrink_priority: None,
            min_width: 0,
            attached: false,
        }
    }

    fn flexible(text: String, priority: u8, min_width: usize) -> Self {
        Self {
            text,
            shrink_priority: Some(priority),
            min_width,
            attached: false,
        }
    }

    fn attached(mut self) -> Self {
        self.attached = true;
        self
    }
}

fn fit_tool_detail(mut parts: Vec<ToolDetailPart>, width: usize) -> String {
    for priority in [0, 1] {
        while tool_detail_width(&parts) > width {
            let Some(index) = parts
                .iter()
                .position(|part| part.shrink_priority == Some(priority))
            else {
                break;
            };
            let excess = tool_detail_width(&parts).saturating_sub(width);
            let current = UnicodeWidthStr::width(parts[index].text.as_str());
            let target = current.saturating_sub(excess);
            if target >= parts[index].min_width {
                parts[index].text = truncate_cells(&parts[index].text, target);
                break;
            }
            parts.remove(index);
        }
    }
    let mut joined = String::new();
    for (index, part) in parts.into_iter().enumerate() {
        if index > 0 {
            joined.push_str(if part.attached { " " } else { " · " });
        }
        joined.push_str(&part.text);
    }
    truncate_cells(&joined, width)
}

fn tool_detail_width(parts: &[ToolDetailPart]) -> usize {
    let separators = parts
        .iter()
        .skip(1)
        .map(|part| {
            if part.attached {
                1
            } else {
                UnicodeWidthStr::width(" · ")
            }
        })
        .sum::<usize>();
    parts
        .iter()
        .map(|part| UnicodeWidthStr::width(part.text.as_str()))
        .sum::<usize>()
        .saturating_add(separators)
}

fn duration_label(value: u64) -> String {
    if value == 0 {
        "<1ms".into()
    } else if value < 1000 {
        format!("{value}ms")
    } else if value < 60_000 {
        format!("{:.1}s", value as f64 / 1000.0)
    } else {
        format!("{}m{:02}s", value / 60_000, (value % 60_000) / 1000)
    }
}

/// The emphasis of a fresh change is a brightness settle: the foreground
/// starts lifted toward white and steps back to its resting color over
/// [`INFO_TOAST_HIGHLIGHT_MS`], one step per motion frame. The lift of each
/// step is the share of the way to white.
const SETTLE_STEPS: u64 = 5;
const SETTLE_STEP_MS: u64 = INFO_TOAST_HIGHLIGHT_MS / SETTLE_STEPS;
const SETTLE_LIFT: [f32; SETTLE_STEPS as usize] = [0.55, 0.44, 0.30, 0.16, 0.06];

/// Settle step for something that happened `elapsed_ms` ago: `0` is the
/// brightest, `None` once the style is back at rest.
fn settle_phase_since(elapsed_ms: u64) -> Option<u8> {
    (elapsed_ms < INFO_TOAST_HIGHLIGHT_MS)
        .then(|| (elapsed_ms / SETTLE_STEP_MS).min(SETTLE_STEPS - 1) as u8)
}

/// The next instant after `now_ms` at which a stepped transition that began
/// at `at_ms` moves to its next step; the last boundary ends the `total_ms`
/// window. `None` once the window is over.
fn next_step_boundary_ms(at_ms: u64, now_ms: u64, step_ms: u64, total_ms: u64) -> Option<u64> {
    let elapsed = now_ms.saturating_sub(at_ms);
    (elapsed < total_ms).then(|| {
        let next = (elapsed / step_ms + 1) * step_ms;
        at_ms.saturating_add(next.min(total_ms))
    })
}

fn next_settle_boundary_ms(at_ms: u64, now_ms: u64) -> Option<u64> {
    next_step_boundary_ms(at_ms, now_ms, SETTLE_STEP_MS, INFO_TOAST_HIGHLIGHT_MS)
}

/// The backdrop of a modal settles to its resting tone in two steps (the same
/// pace as the settle emphasis) after the modal opens.
const BACKDROP_ENTRANCE_STEPS: u64 = 2;
const BACKDROP_ENTRANCE_STEP_MS: u64 = SETTLE_STEP_MS;
const BACKDROP_ENTRANCE_MS: u64 = BACKDROP_ENTRANCE_STEP_MS * BACKDROP_ENTRANCE_STEPS;
/// Share of the way from the resting backdrop to the text color, per step.
const BACKDROP_ENTRANCE_LIFT: [f32; BACKDROP_ENTRANCE_STEPS as usize] = [0.5, 0.25];

/// Only depths that can tell shades apart show the entrance; at the others
/// the backdrop is the resting one from the first frame.
fn backdrop_entrance_enabled(capabilities: Capabilities) -> bool {
    !capabilities.reduced_motion
        && matches!(
            capabilities.color_depth,
            ColorDepth::TrueColor | ColorDepth::Ansi256
        )
}

/// Entrance step (`0` is the lightest) of a modal opened at `opened_ms`.
fn backdrop_entrance_phase(
    opened_ms: u64,
    now_ms: u64,
    capabilities: Capabilities,
) -> Option<usize> {
    let elapsed = now_ms.saturating_sub(opened_ms);
    (backdrop_entrance_enabled(capabilities) && elapsed < BACKDROP_ENTRANCE_MS)
        .then(|| (elapsed / BACKDROP_ENTRANCE_STEP_MS).min(BACKDROP_ENTRANCE_STEPS - 1) as usize)
}

fn settle_phase(at_ms: Option<u64>, now_ms: u64, capabilities: Capabilities) -> Option<u8> {
    if capabilities.reduced_motion {
        return None;
    }
    settle_phase_since(now_ms.saturating_sub(at_ms?))
}

/// The freshest settle step among several changes.
fn freshest_phase(phases: impl IntoIterator<Item = Option<u8>>) -> Option<u8> {
    phases.into_iter().flatten().min()
}

/// `style` with the emphasis of a fresh change. Truecolor and 256-color
/// terminals get the lifted foreground of the current step; depths that
/// cannot tell shades apart keep the weight.
fn settled(style: Style, phase: Option<u8>, depth: ColorDepth) -> Style {
    let Some(phase) = phase else {
        return style;
    };
    if matches!(depth, ColorDepth::TrueColor | ColorDepth::Ansi256) {
        if let Some(fg) = style
            .fg
            .and_then(|fg| crate::theme::lift_color(fg, depth, SETTLE_LIFT[usize::from(phase)]))
        {
            return style.fg(fg);
        }
    }
    style.add_modifier(Modifier::BOLD)
}

/// Steps the tool settle is quantized to: the lines of a row are memoized per
/// level, so a motion frame inside the window only re-lays that one row.
const TOOL_SETTLE_LEVELS: u8 = 5;
/// Share of the way to white the glyph starts from.
const TOOL_SETTLE_LIFT: f32 = 0.55;

/// How far a tool row that just settled still is from its resting tone, from
/// `TOOL_SETTLE_LEVELS` (just settled) down to `0` (at rest). The curve is a
/// smoothstep: it leaves quickly and lands softly.
/// Reduced motion shows the resting tone at once.
fn tool_settle_level(block: &Block, now_ms: u64, capabilities: Capabilities) -> u8 {
    if capabilities.reduced_motion || !crate::block::is_settled_tool(block) {
        return 0;
    }
    let Some(ended) = block.ended_ms else {
        return 0;
    };
    let elapsed = now_ms.saturating_sub(ended);
    if elapsed >= crate::block::TOOL_SETTLE_MS {
        return 0;
    }
    let progress = elapsed as f32 / crate::block::TOOL_SETTLE_MS as f32;
    let remaining = 1.0 - progress * progress * (3.0 - 2.0 * progress);
    ((remaining * f32::from(TOOL_SETTLE_LEVELS)).ceil() as u8).clamp(1, TOOL_SETTLE_LEVELS)
}

/// `style` with the tone of settle `level`: truecolor and 256-color terminals
/// get the exact shade between the lifted and the resting foreground; depths
/// that cannot tell shades apart carry the first moments in weight.
fn tool_settled(style: Style, level: u8, depth: ColorDepth) -> Style {
    if level == 0 {
        return style;
    }
    if matches!(depth, ColorDepth::TrueColor | ColorDepth::Ansi256) {
        let lift = TOOL_SETTLE_LIFT * f32::from(level) / f32::from(TOOL_SETTLE_LEVELS);
        if let Some(fg) = style
            .fg
            .and_then(|fg| crate::theme::lift_color(fg, depth, lift))
        {
            return style.fg(fg);
        }
    }
    style.add_modifier(Modifier::BOLD)
}

fn block_transition_phase(block: &Block, ctx: &BlockRender<'_>) -> Option<u8> {
    settle_phase(
        block.ended_ms.or(block.started_ms),
        ctx.now_ms,
        ctx.capabilities,
    )
}

/// Tone of the rail that runs down a block's rows: the turn's edge. The
/// user's side keeps the ivory of its marker. The agent's side takes a hue
/// only where something is happening: the identity green under the answer
/// being written, the violet of a thought in progress, the blue of a call
/// still running. Everything settled, an error that closed the turn included,
/// shares the quiet tone of a border, so color on the edge always means now.
fn rail_tone(block: &Block, palette: &Palette) -> Option<Style> {
    let live = matches!(
        block.lifecycle,
        BlockLifecycle::Pending | BlockLifecycle::Streaming
    );
    match block.kind() {
        BlockKind::Assistant(_) if live => Some(palette.assistant),
        BlockKind::Thinking(_) if live => Some(palette.reasoning),
        BlockKind::Tool(_) if live => Some(palette.accent),
        BlockKind::Error(_) => Some(palette.error),
        _ => None,
    }
}

/// Marker of the prompt's header: echoes the composer prompt (`❯`), falling
/// back to ASCII `>` under `NO_COLOR`.
fn user_marker(capabilities: Capabilities) -> char {
    match capabilities.color_depth {
        ColorDepth::None => '>',
        ColorDepth::TrueColor | ColorDepth::Ansi256 | ColorDepth::Ansi16 => '❯',
    }
}

fn user_message_lines(
    text: &str,
    ctx: &BlockRender<'_>,
    settle: Option<u8>,
    awaiting_agent: bool,
) -> Vec<Line<'static>> {
    let marker_style = if settle.is_some() {
        settled(ctx.palette.accent_bold, settle, ctx.capabilities.color_depth)
    } else {
        ctx.palette.accent_bold
    };
    let indent = " ".repeat(crate::render::USER_PROMPT_PREFIX_COLS as usize);
    let mut rows = render_prose(text, user_prompt_text_width(ctx.width));
    if rows.is_empty() {
        rows.push(String::new());
    }
    let mut lines: Vec<Line<'static>> = rows
        .into_iter()
        .enumerate()
        .map(|(index, row)| {
            let text = Span::styled(row, ctx.palette.user_text);
            if index == 0 {
                Line::from(vec![
                    Span::raw("  "),
                    Span::styled(
                        format!("{} ", user_marker(ctx.capabilities)),
                        marker_style,
                    ),
                    text,
                ])
            } else {
                Line::from(vec![Span::raw(indent.clone()), text])
            }
        })
        .collect();
    // One row of air keeps the next turn off the user prompt.
    lines.push(Line::default());
    if awaiting_agent {
        // The agent has not produced anything yet. Its header is already
        // here, in the row the first block will take over.
        lines.extend(response_header_lines(
            crate::block::ResponseHeader {
                cancelled: false,
                failed: false,
                lead_blank: false,
            },
            ctx,
        ));
    }
    lines
}

fn question_block_lines(
    state: &InteractionRequestState,
    ctx: &BlockRender<'_>,
    settle: Option<u8>,
) -> Vec<Line<'static>> {
    let width = ctx.width.saturating_sub(2).max(8) as usize;
    let depth = ctx.capabilities.color_depth;
    let Some((question, answer)) = state.question_record_rows(width) else {
        return state
            .layout_lines(width)
            .into_iter()
            .map(|row| Line::from(Span::styled(row, ctx.palette.secondary)))
            .collect();
    };
    // The question recedes once answered; the answer is what the turn keeps.
    let answer_style = if state
        .acknowledgement
        .as_ref()
        .is_some_and(|ack| ack.accepted)
    {
        settled(ctx.palette.text, settle, depth)
    } else {
        ctx.palette.muted
    };
    let rows = |rows: Vec<String>, marker: &'static str, marker_style: Style, body_style: Style| {
        rows.into_iter()
            .map(move |row| match row.strip_prefix(marker) {
                Some(body) => Line::from(vec![
                    Span::styled(marker, marker_style),
                    Span::styled(body.to_owned(), body_style),
                ]),
                None => Line::from(Span::styled(row, body_style)),
            })
    };
    rows(
        question,
        crate::block::QUESTION_RECORD_MARKER,
        ctx.palette.accent,
        ctx.palette.secondary,
    )
    .chain(rows(
        answer,
        crate::block::QUESTION_ANSWER_MARKER,
        ctx.palette.muted,
        answer_style,
    ))
    .collect()
}

/// Immutable per-frame render inputs threaded through the block renderer.
/// Bundled so `block_lines` stays under clippy's argument-count lint.
struct BlockRender<'a> {
    palette: &'a Palette,
    width: u16,
    capabilities: Capabilities,
    selected: bool,
    frame: u64,
    now_ms: u64,
    animate_thinking: bool,
    caret_stalled: bool,
    /// The block is prose written between calls, not the turn's answer.
    narration: bool,
}

/// Streaming caret cadence: on for ten motion frames (500 ms at 20 fps), then off.
const CARET_BLINK_FRAMES: u64 = 10;
/// Provider silence after which the caret stops blinking and dims, a few
/// seconds before the ActivityRail says it in words.
const CARET_STALL_MS: u64 = 2_000;

fn caret_is_stalled(state: &AppState) -> bool {
    state
        .last_provider_content_ms
        .map(|at| state.clock.elapsed_ms.saturating_sub(at))
        .is_some_and(|silent| silent >= CARET_STALL_MS)
}

/// `● Slim ─────` opens the agent's side of a turn, in the same gutter as the
/// prompt's marker: the label and the rule that sets the turn apart share one
/// row. Cancellation or failure of any prose segment of the turn is reported
/// here and mutes the label.
fn response_header_lines(
    header: crate::block::ResponseHeader,
    ctx: &BlockRender<'_>,
) -> Vec<Line<'static>> {
    let label_style = if header.cancelled || header.failed {
        ctx.palette.secondary
    } else {
        ctx.palette.assistant_bold
    };
    // The marker is the turn's state: green while it runs or after it
    // succeeded, amber when interrupted, red when a segment failed.
    let marker_style = if header.failed {
        ctx.palette.error
    } else if header.cancelled {
        ctx.palette.warning
    } else {
        ctx.palette.assistant_bold
    };
    // Color alone cannot tell the outcomes apart (16 colors, NO_COLOR), so a
    // failed or interrupted turn also takes the shape tool rows use for it.
    // Every marker is one cell, so the name always starts in the text column.
    let marker = if header.failed {
        glyph(ctx.capabilities, '\u{2715}', 'x')
    } else if header.cancelled {
        glyph(ctx.capabilities, '\u{25a0}', '!')
    } else {
        glyph(ctx.capabilities, '●', '*')
    };
    let lifecycle = if header.cancelled {
        BlockLifecycle::Cancelled
    } else {
        BlockLifecycle::Complete
    };
    let mut lines = Vec::with_capacity(header.rows());
    if header.lead_blank {
        lines.push(Line::default());
    }
    let label = assistant_label(lifecycle);
    let spans = vec![
        Span::raw("  "),
        Span::styled(format!("{marker} "), marker_style),
        Span::styled(label, label_style),
    ];
    lines.push(Line::from(spans));
    lines
}

fn thinking_header(block: &Block, count: usize, ctx: &BlockRender<'_>) -> Line<'static> {
    let streaming = block.lifecycle == BlockLifecycle::Streaming;
    let expanded = block.fold == FoldState::Expanded;
    let indicator = if streaming {
        if ctx.animate_thinking {
            spinner_glyph(ctx.frame, ctx.capabilities)
        } else {
            glyph(ctx.capabilities, '\u{25cb}', '~')
        }
    } else if expanded {
        glyph(ctx.capabilities, '\u{25be}', 'v')
    } else {
        glyph(ctx.capabilities, '\u{25b8}', '>')
    };
    // Same grammar as a tool row: the progressive while it runs, the past
    // once it settled.
    let phase_label = match block.lifecycle {
        BlockLifecycle::Streaming => THINKING_LABEL.into(),
        BlockLifecycle::Cancelled => "Pensamento interrompido".into(),
        BlockLifecycle::Failed => "Pensamento falhou".into(),
        _ if count > 1 => format!("Pensou ×{count}"),
        _ => "Pensou".into(),
    };
    let label = if streaming {
        // A running clock counts whole seconds, like a running tool; the
        // decimal appears once the thought has a measured duration.
        running_elapsed_label(block.started_ms, ctx.now_ms).map_or(phase_label.clone(), |clock| {
            format!("{phase_label} · {clock}")
        })
    } else {
        thinking_duration_ms(block, ctx.now_ms)
            .filter(|_| count <= 1)
            .filter(|duration| *duration > 0)
            .map_or(phase_label.clone(), |duration| {
                format!("{phase_label} · {}", duration_label(duration))
            })
    };
    let label = truncate_cells(&label, ctx.width.saturating_sub(4) as usize);
    let end_phase = (!streaming)
        .then(|| block_transition_phase(block, ctx))
        .flatten();
    // The thought reads in the reasoning hue whether it streams or has
    // settled; only the marker of a streaming one keeps the blue of every
    // live indicator. The spinner is the row's only motion.
    let label_style = settled(
        ctx.palette.reasoning,
        end_phase,
        ctx.capabilities.color_depth,
    );
    let mut spans = vec![
        Span::styled(if ctx.selected { "> " } else { "  " }, ctx.palette.muted),
        Span::styled(
            format!("{indicator} "),
            if streaming {
                ctx.palette.accent
            } else {
                ctx.palette.reasoning
            },
        ),
        Span::styled(label.clone(), label_style),
    ];
    let hint = ctx.selected.then_some(if expanded {
        "Enter recolher"
    } else {
        "Enter expandir"
    });
    let mut used = 4 + UnicodeWidthStr::width(label.as_str());
    // A streaming thought says what it is on about on the same row, so it
    // takes one row however long it gets; the full text is behind Enter.
    if streaming && !expanded {
        if let BlockKind::Thinking(text) = block.kind() {
            let reserved = hint.map_or(0, |hint| hint.len() + 2);
            let room = (ctx.width as usize)
                .saturating_sub(used + reserved + 3)
                .min(THINKING_STATUS_CELLS);
            // A headline is a settled statement and reads upright; words
            // still arriving keep the italic of the thought itself.
            let status = crate::thought::status(text, room).map(|status| match status {
                crate::thought::Status::Headline(text) => (text, ctx.palette.secondary),
                crate::thought::Status::Tail(text) => (
                    text,
                    ctx.palette.reasoning_dim.add_modifier(Modifier::ITALIC),
                ),
            });
            if let Some((status, style)) = status {
                used += 3 + UnicodeWidthStr::width(status.as_str());
                spans.push(Span::styled(" · ", ctx.palette.muted));
                spans.push(Span::styled(status, style));
            }
        }
    }
    if let Some(hint) = hint {
        if used + 2 + hint.len() <= ctx.width as usize {
            spans.push(Span::raw(
                " ".repeat(ctx.width as usize - used - hint.len()),
            ));
            spans.push(Span::styled(hint, ctx.palette.secondary));
        }
    }
    Line::from(spans)
}

/// Widest the status of a streaming thought gets, so the row reads as a
/// glance rather than a paragraph.
const THINKING_STATUS_CELLS: usize = 96;

fn thinking_duration_ms(block: &Block, now_ms: u64) -> Option<u64> {
    let started = block.started_ms?;
    let ended = block
        .ended_ms
        .or_else(|| (block.lifecycle == BlockLifecycle::Streaming).then_some(now_ms))?;
    Some(ended.saturating_sub(started))
}

fn grouped_queued_user_lines(
    leader: &Block,
    members: &[Block],
    show_enter_hint: bool,
    ctx: &BlockRender<'_>,
) -> Vec<Line<'static>> {
    let expanded = leader.fold == FoldState::Expanded;
    let indicator = if expanded {
        glyph(ctx.capabilities, '\u{25be}', 'v')
    } else {
        glyph(ctx.capabilities, '\u{25b8}', '>')
    };
    let hint = if show_enter_hint && !expanded && ctx.width >= 27 {
        "  Enter textos"
    } else {
        ""
    };
    // The row owns the queue's count; the composer border keeps only what
    // asks for action (a paused queue, Enter queues).
    let queued = members
        .iter()
        .filter(|member| matches!(member.kind(), BlockKind::QueuedUser(_)))
        .count();
    let mut label = if queued > 1 {
        format!("{queued} na fila")
    } else {
        String::from("Na fila")
    };
    if !expanded {
        if let BlockKind::QueuedUser(text) = leader.kind() {
            let safe = sanitize_terminal_text(text);
            let preview = safe.lines().next().unwrap_or_default().trim();
            if !preview.is_empty() {
                label.push_str(" · ");
                label.push_str(preview);
            }
        }
    }
    let label = truncate_cells(
        &label,
        usize::from(ctx.width.saturating_sub(4)).saturating_sub(UnicodeWidthStr::width(hint)),
    );
    let mut lines = vec![Line::from(vec![
        Span::styled(if ctx.selected { "> " } else { "  " }, ctx.palette.muted),
        Span::styled(format!("{indicator} {label}{hint}"), ctx.palette.muted),
    ])];
    if expanded {
        for member in members {
            let BlockKind::QueuedUser(text) = member.kind() else {
                continue;
            };
            let phase = block_transition_phase(member, ctx);
            let style = if phase.is_some() {
                settled(ctx.palette.warning, phase, ctx.capabilities.color_depth)
            } else {
                ctx.palette.muted
            };
            lines.extend(
                render_plain(text, ctx.width.saturating_sub(4).max(1))
                    .into_iter()
                    .enumerate()
                    .map(|(index, row)| {
                        let prefix = if index == 0 { "  … " } else { "    " };
                        Line::from(Span::styled(format!("{prefix}{row}"), style))
                    }),
            );
        }
    }
    lines
}

fn block_lines(block: &Block, ctx: &BlockRender<'_>, cache: &mut WrapCache) -> Vec<Line<'static>> {
    let mut lines = match block.kind() {
        BlockKind::User(text) => user_message_lines(
            text,
            ctx,
            block_transition_phase(block, ctx),
            block.awaiting_agent(),
        ),
        BlockKind::Assistant(text) => assistant_body(
            text,
            ctx,
            block.lifecycle == BlockLifecycle::Streaming,
            cache,
            block,
        ),
        BlockKind::Thinking(text) => {
            let streaming = block.lifecycle == BlockLifecycle::Streaming;
            let mut lines = vec![thinking_header(block, 1, ctx)];
            if block.fold == FoldState::Expanded {
                // Expanded bodies are wrapped once per generation during height
                // probing and shared with paint without re-wrapping or mixing
                // palette depths.
                let pre_wrapped = if streaming {
                    cache.scratch_raw_body(block, BodyKind::Thinking, ctx.width)
                } else {
                    None
                };
                if let Some(ScratchRawBody::Thinking(rows)) = pre_wrapped.as_deref() {
                    lines.extend(thinking_body_lines_from_rows(rows, ctx.palette));
                } else {
                    lines.extend(
                        cache
                            .wrapped_body(
                                block,
                                BodyKind::Thinking,
                                ctx.width,
                                !streaming,
                                || thinking_body_lines(text, ctx.width, ctx.palette),
                                cached_lines_bytes,
                            )
                            .iter()
                            .cloned(),
                    );
                }
            }
            lines
        }
        BlockKind::Tool(_) => tool_member_lines(
            block,
            ctx.selected,
            ctx.palette,
            ctx.capabilities,
            ctx.width,
            ctx.frame,
            ctx.now_ms,
            false,
            cache,
        ),
        BlockKind::InteractionRequest(state) => {
            if state.acknowledgement.is_none() {
                Vec::new()
            } else {
                question_block_lines(state, ctx, block_transition_phase(block, ctx))
            }
        }
        BlockKind::System(text) => note_lines(text, "  sistema · ", SYSTEM_NOTE_PREFIX_CELLS, ctx),
        BlockKind::Error(text) => render_plain(text, ctx.width.saturating_sub(4).max(1))
            .into_iter()
            .enumerate()
            .map(|(index, row)| {
                let prefix = if index == 0 {
                    format!("  {} ", glyph(ctx.capabilities, '\u{2715}', 'x'))
                } else {
                    "    ".into()
                };
                Line::from(vec![
                    Span::styled(prefix, ctx.palette.error),
                    Span::styled(row, ctx.palette.text),
                ])
            })
            .collect(),
        BlockKind::Activity(text) => note_lines(text, "  · ", ACTIVITY_NOTE_PREFIX_CELLS, ctx),
        BlockKind::QueuedUser(_) => {
            grouped_queued_user_lines(block, std::slice::from_ref(block), ctx.selected, ctx)
        }
        BlockKind::Receipt(receipt) => vec![receipt_line(receipt, ctx)],
        BlockKind::Work(_) => work_lines(block, std::slice::from_ref(block), ctx, cache),
    };
    if block.turn_boundary_before() {
        lines.insert(0, Line::default());
    }
    lines
}

/// The row that folds the work of a finished turn: `▸ Trabalhou 12s · 4
/// leituras, 2 edições, 2 comandos`, then one row per failure, stepped in as a
/// collapsed group steps them. Opened, it is only the row (`▾`): the blocks it
/// folded are back in the transcript as they were. `members` is the row alone
/// when open, or the row followed by what it folds.
fn work_lines(
    leader: &Block,
    members: &[Block],
    ctx: &BlockRender<'_>,
    cache: &mut WrapCache,
) -> Vec<Line<'static>> {
    let BlockKind::Work(work) = leader.kind() else {
        return Vec::new();
    };
    let expanded = leader.fold == FoldState::Expanded;
    let palette = ctx.palette;
    let marker = if ctx.selected { "> " } else { "  " };
    let indicator = if expanded {
        glyph(ctx.capabilities, '\u{25be}', 'v')
    } else {
        glyph(ctx.capabilities, '\u{25b8}', '>')
    };
    let strongest = members[1..]
        .iter()
        .filter_map(|block| match block.kind() {
            BlockKind::Tool(tool) => Some(tool_effect(&tool.name)),
            _ => None,
        })
        .max()
        .unwrap_or(ToolEffect::Observes);
    let width = usize::from(ctx.width);
    let hint = ctx.selected.then_some(if expanded {
        "Enter recolher"
    } else {
        "Enter expandir"
    });
    let mut used =
        UnicodeWidthStr::width(marker) + UnicodeWidthChar::width(indicator).unwrap_or(0);
    used += 1;
    let mut spans = vec![
        Span::styled(marker.to_owned(), palette.muted),
        Span::styled(format!("{indicator} "), palette.muted),
    ];
    let mut push = |text: String, style: Style, used: &mut usize| {
        *used += UnicodeWidthStr::width(text.as_str());
        spans.push(Span::styled(text, style));
    };
    push(
        crate::work::WORK_LABEL.to_owned(),
        settled_verb_style(strongest, palette),
        &mut used,
    );
    if let Some(duration) = work.duration_ms {
        push(
            format!(" {}", crate::receipt::format_duration(duration)),
            palette.muted,
            &mut used,
        );
    }
    let failures = if expanded {
        crate::block::GroupFailures::default()
    } else {
        crate::block::group_failures(&members[1..])
    };
    let rejected = rejection_tally(failures.folded_rejections);
    let tally = if work.tally.is_empty() {
        rejected.trim_start_matches(" · ").to_owned()
    } else {
        format!("{}{rejected}", work.tally)
    };
    if !tally.is_empty() {
        let reserved = hint.map_or(0, |hint| hint.len() + 2);
        let room = width.saturating_sub(used + reserved + UnicodeWidthStr::width(" · "));
        if room > 0 {
            push(" · ".into(), palette.muted, &mut used);
            push(truncate_cells(&tally, room), palette.muted, &mut used);
        }
    }
    if let Some(hint) = hint {
        if used + 3 + hint.len() <= width {
            spans.push(Span::raw("   "));
            spans.push(Span::styled(hint, palette.muted));
        }
    }
    let mut lines = vec![Line::from(spans)];
    if !expanded {
        lines.extend(group_failure_lines(
            &members[1..],
            &failures.rows,
            None,
            ctx,
            cache,
        ));
    }
    lines
}

/// The row that closes a turn with its result: `✓ 3 arquivos · +42 -7   Ctrl+D
/// diff`. The marker follows the turn: an interrupted run is amber, a last
/// command that failed is red (and said in words), a run that changed files is
/// green. Pieces are dropped from the right when the row is too narrow, the
/// shortcut first.
fn receipt_line(receipt: &crate::receipt::ReceiptState, ctx: &BlockRender<'_>) -> Line<'static> {
    use crate::receipt::{ReceiptOutcome, ReceiptSegment};
    let palette = ctx.palette;
    let (marker, marker_style) = if receipt.outcome == ReceiptOutcome::Interrupted {
        (glyph(ctx.capabilities, '\u{25a0}', 'x'), palette.warning)
    } else if receipt.last_command_ok == Some(false) {
        (glyph(ctx.capabilities, '\u{2715}', 'x'), palette.error)
    } else {
        (glyph(ctx.capabilities, '\u{2713}', '+'), palette.success)
    };
    let mut pieces: Vec<Vec<(String, Style)>> = Vec::new();
    if receipt.outcome == ReceiptOutcome::Interrupted {
        pieces.push(vec![("interrompido".into(), palette.warning)]);
    }
    for segment in receipt.segments() {
        pieces.push(match segment {
            ReceiptSegment::Text(text) => vec![(text, palette.muted)],
            ReceiptSegment::Lines {
                added,
                removed,
                partial,
            } => {
                let mut parts = vec![
                    (format!("+{added}"), palette.diff_add),
                    (" ".to_owned(), palette.muted),
                    (format!("-{removed}"), palette.diff_remove),
                ];
                if partial {
                    parts.push((crate::receipt::PARTIAL_SUFFIX.to_owned(), palette.muted));
                }
                parts
            }
        });
    }
    let width = |parts: &[(String, Style)]| -> usize {
        parts
            .iter()
            .map(|(text, _)| UnicodeWidthStr::width(text.as_str()))
            .sum()
    };
    let mut spans = vec![
        Span::raw("  "),
        Span::styled(format!("{marker} "), marker_style),
    ];
    let mut used = 4usize;
    let limit = usize::from(ctx.width);
    for (index, piece) in pieces.iter().enumerate() {
        let separator = if index == 0 { 0 } else { 3 };
        if used + separator + width(piece) > limit {
            break;
        }
        if separator > 0 {
            spans.push(Span::styled(" · ", palette.muted));
        }
        used += separator + width(piece);
        spans.extend(
            piece
                .iter()
                .map(|(text, style)| Span::styled(text.clone(), *style)),
        );
    }
    const HINT: &str = "Ctrl+D diff";
    if receipt.files > 0 && used + 3 + HINT.len() <= limit {
        spans.push(Span::styled(format!("   {HINT}"), palette.muted));
    }
    Line::from(spans)
}

/// Cells the `  sistema · ` prefix of a system note takes.
pub(crate) const SYSTEM_NOTE_PREFIX_CELLS: u16 = 12;
/// Cells the `  · ` prefix of an activity note takes.
pub(crate) const ACTIVITY_NOTE_PREFIX_CELLS: u16 = 4;

/// A quiet one-line note that wraps under its own prefix when the terminal
/// is narrower than it; the continuation rows keep the prefix's indent so
/// the note still reads as one.
fn note_lines(
    text: &str,
    prefix: &str,
    prefix_cells: u16,
    ctx: &BlockRender<'_>,
) -> Vec<Line<'static>> {
    let body_width = ctx.width.saturating_sub(prefix_cells).max(1);
    render_plain(text, body_width)
        .into_iter()
        .enumerate()
        .map(|(index, row)| {
            let lead = if index == 0 {
                prefix.to_owned()
            } else {
                " ".repeat(prefix_cells as usize)
            };
            Line::from(Span::styled(format!("{lead}{row}"), ctx.palette.muted))
        })
        .collect()
}

fn assistant_markdown_styles(palette: &Palette, capabilities: Capabilities) -> MarkdownStyles {
    MarkdownStyles {
        text: palette.text,
        h1: palette.h1,
        h2: palette.heading,
        h3: palette.secondary.add_modifier(Modifier::BOLD),
        link: palette.link,
        code: palette.inline_code,
        code_block: palette.code_block,
        code_rail: palette.code_rail,
        show_code_rail: matches!(
            capabilities.color_depth,
            ColorDepth::Ansi16 | ColorDepth::None
        ),
        code_label: palette.code_label,
        diff_add: palette.diff_add,
        diff_remove: palette.diff_remove,
        diff_add_bg: palette.diff_add_bg,
        diff_remove_bg: palette.diff_remove_bg,
        quote: palette.quote,
    }
}

fn assistant_body(
    text: &str,
    ctx: &BlockRender<'_>,
    streaming: bool,
    cache: &mut WrapCache,
    block: &Block,
) -> Vec<Line<'static>> {
    let text_width = crate::render::assistant_text_width(ctx.width);
    let styles = assistant_markdown_styles(ctx.palette, ctx.capabilities);
    const _: () = assert!(crate::render::ASSISTANT_PREFIX_COLS == 4);
    let indent = Span::styled("    ", ctx.palette.surface);
    // One markdown parse per block generation feeds both the height probe and
    // this render: a stable body wraps once into the LRU, indent included;
    // the body being written keeps its prefix wrapped and wraps its tail.
    let mut lines = if streaming {
        let (prefix, gap, tail) =
            cache.streaming_body_parts(block, text, text_width, styles, indent.clone());
        let mut lines = prefix.map_or_else(Vec::new, |arc| arc.as_ref().clone());
        if gap {
            lines.push(Line::from(vec![indent.clone()]));
        }
        lines.extend(tail.iter().cloned());
        lines
    } else {
        let projection = cache.markdown_projection(block, text, text_width);
        let wrapped = cache.wrapped_body(
            block,
            BodyKind::Assistant,
            ctx.width,
            true,
            || {
                crate::markdown::render_projected(&projection, text_width, styles)
                    .into_iter()
                    .map(|mut line| {
                        let mut spans = Vec::with_capacity(line.spans.len() + 1);
                        spans.push(indent.clone());
                        spans.append(&mut line.spans);
                        Line::from(spans)
                    })
                    .collect()
            },
            cached_lines_bytes,
        );
        wrapped.as_ref().clone()
    };
    // Prose between calls is the agent talking on its way to the answer: it
    // reads one step down, and only the answer keeps the full tone.
    if ctx.narration {
        let (full, quiet) = (ctx.palette.text.fg, ctx.palette.secondary.fg);
        for span in lines.iter_mut().flat_map(|line| line.spans.iter_mut()) {
            if span.style.fg == full {
                span.style.fg = quiet;
            }
        }
    }
    // The cell reserved for the streaming caret always exists and is cached
    // blank; the caret itself is painted into it after the lines (see
    // `render_scrollback`), so its blinking never rebuilds the block.
    let reserved = Span::styled(" ", ctx.palette.assistant);
    if let Some(last) = lines.last_mut() {
        last.spans.push(reserved);
    } else {
        lines.push(Line::from(vec![indent, reserved]));
    }
    lines
}

fn safe_block_lines(
    block: &Block,
    ctx: &BlockRender<'_>,
    cache: &mut WrapCache,
) -> Vec<Line<'static>> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        block_lines(block, ctx, cache)
    }))
    .unwrap_or_else(|_| {
        vec![Line::from(Span::styled(
            "  ⚠ block unavailable",
            ctx.palette.muted,
        ))]
    })
}

fn question_composer_hint(state: &AppState) -> Option<&'static str> {
    let interaction = state.pending_interaction()?;
    if interaction.response_pending {
        return Some("aguardando confirmação");
    }
    match &interaction.kind {
        InteractionRequestKind::Approval { .. } if !state.approval_content_accessible => {
            Some("aprovação · amplie o terminal para ler")
        }
        InteractionRequestKind::Approval { .. } => Some("aprovação · Y/N"),
        InteractionRequestKind::Input { .. } => Some("resposta · Enter"),
        InteractionRequestKind::Question { options, .. } => {
            if options.is_empty() || interaction.custom_question_answer {
                Some("resposta · Enter")
            } else {
                Some("escolha · ↑↓ Enter")
            }
        }
    }
}

fn composer_is_focused(state: &AppState) -> bool {
    state.login_overlay.is_none()
        && state.model_overlay.is_none()
        && state.effort_overlay.is_none()
        && state.mcp_overlay.is_none()
        && state.jobs_overlay.is_none()
        && state.job_exit_confirm.is_none()
        && state.session_picker.is_none()
        && state.palette_query.is_none()
        && state.search.is_none()
        && !(state.inspector.active.is_some() && state.inspector.focused)
        && !interaction_blocks_composer(state)
}

/// Returns whether the frame owns a text caret.  List and choice overlays
/// intentionally keep the native cursor hidden; only their filter fields (and
/// the API-key field) capture text input.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum InputCursorTarget {
    Composer,
    LoginApiKey,
    Search,
    ModelFilter,
    SessionFilter,
    Palette,
    McpSignIn,
}

fn input_cursor_target(state: &AppState) -> Option<InputCursorTarget> {
    // Match the visual/input priority: the last painted capturing overlay
    // wins, while a non-text modal suppresses every cursor beneath it.
    if state.palette_query.is_some() {
        return Some(InputCursorTarget::Palette);
    }
    if let Some(login) = &state.login_overlay {
        return matches!(
            &login.stage,
            LoginStage::ApiKey(_) | LoginStage::ManualCode(_)
        )
        .then_some(InputCursorTarget::LoginApiKey)
        .filter(|_| !login.in_progress);
    }
    if state
        .mcp_overlay
        .as_ref()
        .is_some_and(|overlay| overlay.signin.is_some())
    {
        return Some(InputCursorTarget::McpSignIn);
    }
    if state.effort_overlay.is_some()
        || state.mcp_overlay.is_some()
        || state.jobs_overlay.is_some()
        || state.job_exit_confirm.is_some()
    {
        return None;
    }
    if state.session_picker.is_some() {
        return Some(InputCursorTarget::SessionFilter);
    }
    if state.model_overlay.is_some() {
        return Some(InputCursorTarget::ModelFilter);
    }
    if state.search.is_some() {
        return Some(InputCursorTarget::Search);
    }
    composer_is_focused(state).then_some(InputCursorTarget::Composer)
}

fn interaction_blocks_composer(state: &AppState) -> bool {
    let Some(interaction) = state.pending_interaction() else {
        return false;
    };
    if interaction.response_pending {
        return true;
    }
    match &interaction.kind {
        InteractionRequestKind::Approval { .. } => true,
        InteractionRequestKind::Question { options, .. } => {
            !options.is_empty() && !interaction.custom_question_answer
        }
        InteractionRequestKind::Input { .. } => false,
    }
}

fn pad_cells(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let used = UnicodeWidthStr::width(text);
    if used > width {
        return truncate_cells(text, width);
    }
    let mut padded = text.to_owned();
    padded.push_str(&" ".repeat(width - used));
    padded
}

/// Rows of wrapped interaction text never run wider than this, however wide
/// the dropdown itself is.
const INTERACTION_TEXT_WIDTH: usize = 72;
/// The interaction dropdown rests on the composer: only its top border takes
/// a row.
const INTERACTION_CHROME_ROWS: u16 = 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct InteractionOverlayGeometry {
    x: u16,
    bottom_y: u16,
    width: u16,
    inner_width: usize,
    max_height: u16,
}

fn interaction_overlay_geometry(
    frame_area: ratatui::layout::Rect,
    composer_area: ratatui::layout::Rect,
) -> Option<InteractionOverlayGeometry> {
    // A card shorter than four rows cannot expose its border, content and
    // controls reliably.  Report it as unavailable to approval gating so a
    // tiny resize never leaves an apparently actionable Y/N prompt whose
    // summary is clipped out of the terminal.
    if frame_area.width < 24 || frame_area.height < 4 || composer_area.y < 4 {
        return None;
    }
    let width = composer_area.width;
    let inner_width = width.saturating_sub(4).max(8) as usize;
    let max_height = composer_area.y.min(frame_area.height);
    if max_height < 4 {
        return None;
    }
    Some(InteractionOverlayGeometry {
        x: composer_area.x,
        bottom_y: composer_area.y,
        width,
        inner_width,
        max_height,
    })
}

fn approval_overlay_geometry_for_size(
    state: &AppState,
    size: (u16, u16),
    cache: &mut WrapCache,
) -> Option<InteractionOverlayGeometry> {
    let interaction = state.pending_interaction()?;
    if !matches!(interaction.kind, InteractionRequestKind::Approval { .. })
        || interaction.acknowledgement.is_some()
    {
        return None;
    }
    let regions = plan_regions(state, size.0, size.1, cache);
    let workspace = workspace_regions(state, to_ratatui(regions.scrollback));
    let band = workspace_band(&workspace);
    let composer_area = chrome_area(to_ratatui(regions.composer), band);
    let frame_area = ratatui::layout::Rect {
        x: 0,
        y: 0,
        width: size.0,
        height: size.1,
    };
    interaction_overlay_geometry(frame_area, composer_area)
}

fn approval_overlay_metrics(
    state: &AppState,
    size: (u16, u16),
    cache: &mut WrapCache,
) -> Option<(ratatui::layout::Rect, usize, usize)> {
    let geometry = approval_overlay_geometry_for_size(state, size, cache)?;
    let interaction = state.pending_interaction()?;
    let InteractionRequestKind::Approval { summary } = &interaction.kind else {
        return None;
    };
    if let Some((cached_key, cached)) = cache.approval_metrics_memo.as_ref() {
        if cached_key.request_id == interaction.request_id
            && cached_key.response_pending == interaction.response_pending
            && cached_key.x == geometry.x
            && cached_key.bottom_y == geometry.bottom_y
            && cached_key.width == geometry.width
            && cached_key.inner_width == geometry.inner_width
            && cached_key.max_height == geometry.max_height
            && cached_key.summary == *summary
        {
            return Some(*cached);
        }
    }
    let palette = Palette::of(Capabilities::plain());
    let mut lines = interaction_overlay_lines(interaction, geometry.inner_width, &palette);
    let bordered = |content: usize| (content as u16).saturating_add(INTERACTION_CHROME_ROWS);
    if bordered(lines.len()) > geometry.max_height {
        lines.retain(line_has_text);
    }
    let height = bordered(lines.len()).min(geometry.max_height);
    let inner_rows = height.saturating_sub(INTERACTION_CHROME_ROWS) as usize;
    let metrics = if inner_rows == 0 || lines.is_empty() {
        (
            ratatui::layout::Rect {
                x: geometry.x,
                y: geometry.bottom_y.saturating_sub(height),
                width: geometry.width,
                height,
            },
            lines.len(),
            0,
        )
    } else {
        // One row is reserved for the range hint whenever the approval needs to
        // scroll.  The content itself is never replaced by an ellipsis.
        let capacity = if lines.len() > inner_rows {
            inner_rows.saturating_sub(1).max(1)
        } else {
            inner_rows
        };
        (
            ratatui::layout::Rect {
                x: geometry.x,
                y: geometry.bottom_y.saturating_sub(height),
                width: geometry.width,
                height,
            },
            lines.len(),
            capacity,
        )
    };
    cache.approval_metrics_memo = Some((
        crate::render::ApprovalMetricsKey {
            request_id: interaction.request_id.clone(),
            response_pending: interaction.response_pending,
            summary: summary.clone(),
            x: geometry.x,
            bottom_y: geometry.bottom_y,
            width: geometry.width,
            inner_width: geometry.inner_width,
            max_height: geometry.max_height,
        },
        metrics,
    ));
    Some(metrics)
}

fn approval_content_accessible(
    state: &AppState,
    size: (u16, u16),
    cache: &mut WrapCache,
) -> Option<bool> {
    let interaction = state.pending_interaction()?;
    if !matches!(interaction.kind, InteractionRequestKind::Approval { .. })
        || interaction.acknowledgement.is_some()
    {
        return None;
    }
    let Some((_, total_rows, capacity)) = approval_overlay_metrics(state, size, cache) else {
        return Some(false);
    };
    Some(total_rows > 0 && capacity > 0)
}

fn overlay_option_row(
    text: &str,
    inner_width: usize,
    selected: bool,
    palette: &Palette,
    label: bool,
) -> Line<'static> {
    let padded = pad_cells(&sanitize_terminal_text(text), inner_width);
    let style = if selected && label {
        palette.text
    } else if label {
        palette.secondary
    } else {
        palette.muted
    };
    let style = if selected {
        style.patch(palette.menu_selected)
    } else {
        style
    };
    Line::from(Span::styled(format!(" {padded}"), style))
}

fn overlay_option_lines(
    label: &str,
    description: &str,
    selected: bool,
    inner_width: usize,
    palette: &Palette,
) -> Vec<Line<'static>> {
    let prefix = question_option_marker(selected);
    let hang_width = UnicodeWidthStr::width(prefix).min(inner_width.saturating_sub(1));
    let body_width = inner_width
        .min(INTERACTION_TEXT_WIDTH)
        .saturating_sub(hang_width)
        .max(1);
    let hang = " ".repeat(hang_width);
    let mut lines = wrap_words(label, body_width)
        .into_iter()
        .enumerate()
        .map(|(index, row)| {
            let text = if index == 0 {
                format!("{prefix}{row}")
            } else {
                format!("{hang}{row}")
            };
            overlay_option_row(&text, inner_width, selected, palette, true)
        })
        .collect::<Vec<_>>();
    if !description.is_empty() {
        lines.extend(wrap_words(description, body_width).into_iter().map(|row| {
            overlay_option_row(
                &format!("{hang}{row}"),
                inner_width,
                selected,
                palette,
                false,
            )
        }));
    }
    lines
}

fn interaction_overlay_lines(
    interaction: &InteractionRequestState,
    inner_width: usize,
    palette: &Palette,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let push_wrapped = |lines: &mut Vec<Line<'static>>, text: &str, style: Style| {
        for row in wrap_words(text, inner_width.min(INTERACTION_TEXT_WIDTH)) {
            lines.push(Line::from(Span::styled(
                format!(" {}", pad_cells(&sanitize_terminal_text(&row), inner_width)),
                style,
            )));
        }
    };
    match &interaction.kind {
        InteractionRequestKind::Question { question, options } => {
            push_wrapped(&mut lines, question, palette.heading);
            if !options.is_empty() {
                lines.push(Line::default());
                for (option_index, option) in options.iter().enumerate() {
                    let selected = !interaction.custom_question_answer
                        && interaction.selected_question_option == option_index;
                    lines.extend(overlay_option_lines(
                        &option.label,
                        &option.description,
                        selected,
                        inner_width,
                        palette,
                    ));
                }
                // Typing a free answer keeps the focus on the row that
                // opened it; the composer below holds the caret.
                let other_selected = interaction.custom_question_answer
                    || interaction.selected_question_option == options.len();
                lines.extend(overlay_option_lines(
                    "Outro...",
                    "",
                    other_selected,
                    inner_width,
                    palette,
                ));
            }
        }
        InteractionRequestKind::Approval { summary } => {
            push_wrapped(&mut lines, summary, palette.text);
            if !interaction.response_pending {
                lines.push(Line::default());
                push_wrapped(&mut lines, "Y aprovar · N rejeitar", palette.muted);
            }
        }
        InteractionRequestKind::Input { prompt, options } => {
            push_wrapped(&mut lines, prompt, palette.heading);
            if !options.is_empty() {
                push_wrapped(
                    &mut lines,
                    &format!("opções: {}", options.join(" · ")),
                    palette.muted,
                );
            }
        }
    }
    lines
}

fn line_has_text(line: &Line<'_>) -> bool {
    line.spans
        .iter()
        .any(|span| !span.content.as_ref().trim().is_empty())
}

/// On short screens, keep the focused choice visible and spend remaining rows
/// on its description. Keyboard selection drives this viewport as in pickers.
fn compact_question_lines(
    interaction: &InteractionRequestState,
    inner_width: usize,
    capacity: usize,
    palette: &Palette,
) -> Option<Vec<Line<'static>>> {
    let InteractionRequestKind::Question { question, options } = &interaction.kind else {
        return None;
    };
    if options.is_empty() || capacity < 2 {
        return None;
    }
    let question = sanitize_terminal_text(question);
    let mut lines = wrap_words(&question, inner_width)
        .into_iter()
        .take(capacity.saturating_sub(1))
        .map(|row| overlay_option_row(&row, inner_width, false, palette, true))
        .collect::<Vec<_>>();
    let selected = interaction.selected_question_option.min(options.len());
    let window = visible_window(
        options.len() + 1,
        selected,
        capacity.saturating_sub(lines.len()),
        0,
    );
    for index in window {
        let label = options
            .get(index)
            .map_or("Outro...", |option| option.label.as_str());
        let selected_here = !interaction.custom_question_answer && index == selected;
        let marker = question_option_marker(selected_here);
        let numbered = if index < options.len() && index < 9 {
            format!("{}. {label}", index + 1)
        } else {
            label.to_owned()
        };
        let label = truncate_cells(
            &sanitize_terminal_text(&numbered),
            inner_width.saturating_sub(UnicodeWidthStr::width(marker)),
        );
        lines.push(overlay_option_row(
            &format!("{marker}{label}"),
            inner_width,
            selected_here,
            palette,
            true,
        ));
    }
    if let Some(option) = options.get(selected) {
        let description = sanitize_terminal_text(&option.description);
        for row in wrap_words(&description, inner_width.saturating_sub(4).max(1))
            .into_iter()
            .filter(|row| !row.is_empty())
            .take(capacity.saturating_sub(lines.len()))
        {
            lines.push(overlay_option_row(
                &format!("    {row}"),
                inner_width,
                true,
                palette,
                false,
            ));
        }
    }
    Some(lines)
}

fn render_interaction_overlay(
    frame: &mut ratatui::Frame,
    composer_area: ratatui::layout::Rect,
    state: &AppState,
    palette: &Palette,
    capabilities: Capabilities,
) {
    let Some(interaction) = state.pending_interaction() else {
        return;
    };
    if interaction.acknowledgement.is_some() {
        return;
    }
    let frame_area = frame.area();
    let Some(geometry) = interaction_overlay_geometry(frame_area, composer_area) else {
        return;
    };
    let width = geometry.width;
    let inner_width = geometry.inner_width;
    let interaction_phase = freshest_phase(
        state
            .blocks()
            .iter()
            .rev()
            .filter(|block| {
                block.lifecycle == BlockLifecycle::Pending
                    && matches!(block.kind(), BlockKind::InteractionRequest(_))
            })
            .map(|block| settle_phase(block.started_ms, state.clock.elapsed_ms, capabilities)),
    );
    let mut lines = interaction_overlay_lines(interaction, inner_width, palette);
    let max_height = geometry.max_height;
    let bordered = |content: usize| (content as u16).saturating_add(INTERACTION_CHROME_ROWS);
    let approval = matches!(interaction.kind, InteractionRequestKind::Approval { .. });
    if bordered(lines.len()) > max_height {
        lines.retain(line_has_text);
    }
    if !approval && bordered(lines.len()) > max_height {
        if let Some(compact) = compact_question_lines(
            interaction,
            inner_width,
            max_height.saturating_sub(INTERACTION_CHROME_ROWS) as usize,
            palette,
        ) {
            lines = compact;
        }
    }
    let mut height = bordered(lines.len()).min(max_height);
    let inner_rows = height.saturating_sub(INTERACTION_CHROME_ROWS) as usize;
    if approval {
        let total_rows = lines.len();
        if total_rows > inner_rows {
            let capacity = inner_rows.saturating_sub(1).max(1);
            let start = state.approval_scroll.start(total_rows, capacity);
            let end = start.saturating_add(capacity).min(total_rows);
            let mut visible = lines[start..end].to_vec();
            visible.push(Line::from(Span::styled(
                format!(" ↑↓ rolar · {}-{}/{}", start + 1, end, total_rows),
                palette.muted,
            )));
            lines = visible;
        }
    } else if lines.len() > inner_rows {
        if inner_rows > 1 {
            lines.truncate(inner_rows.saturating_sub(1));
            lines.push(Line::from(Span::styled(
                format!(" {}", pad_cells("…", inner_width)),
                palette.muted,
            )));
        } else {
            lines.truncate(inner_rows);
        }
        height = bordered(lines.len()).min(max_height);
    }
    let area = ratatui::layout::Rect {
        x: composer_area.x,
        y: composer_area.y.saturating_sub(height),
        width,
        height,
    };
    let border_style = settled(
        palette.border_focus,
        interaction_phase,
        capabilities.color_depth,
    );
    frame.render_widget(Clear, area);
    frame.render_widget(
        RatatuiBlock::default().style(palette.background),
        area,
    );
    let mut sheet = Vec::with_capacity(lines.len().saturating_add(1));
    sheet.push(Line::from(Span::styled(
        "─".repeat(usize::from(width)),
        border_style,
    )));
    let rail = glyph(capabilities, '▏', '|').to_string();
    let content_budget = usize::from(width).saturating_sub(1);
    for line in lines {
        let mut spans = Vec::with_capacity(line.spans.len() + 1);
        spans.push(Span::styled(rail.clone(), border_style));
        spans.extend(line.spans);
        let used: usize = spans.iter().map(Span::width).sum();
        if used > content_budget + 1 {
            sheet.push(Line::from(truncate_spans(spans, content_budget + 1)));
        } else {
            sheet.push(Line::from(spans));
        }
    }
    frame.render_widget(Paragraph::new(sheet).style(palette.background), area);
}

fn render_inspector_overlay(
    frame: &mut ratatui::Frame,
    scrollback: ratatui::layout::Rect,
    state: &AppState,
    kind: InspectorKind,
    palette: &Palette,
    capabilities: Capabilities,
    cache: &mut WrapCache,
) {
    if scrollback.width < 12 || scrollback.height < 4 {
        return;
    }
    let area = inspector_overlay_area(frame.area());
    render_inspector_panel(frame, area, state, Some(kind), palette, capabilities, cache);
}

fn render_inspector_panel(
    frame: &mut ratatui::Frame,
    area: ratatui::layout::Rect,
    state: &AppState,
    kind: Option<InspectorKind>,
    palette: &Palette,
    capabilities: Capabilities,
    cache: &mut WrapCache,
) {
    if area.width < 12 || area.height < 4 {
        return;
    }
    frame.render_widget(Clear, area);
    let border_style = if kind.is_some() {
        palette.border_focus
    } else {
        palette.border
    };
    let block = RatatuiBlock::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(border_style)
        .title(inspector_tabs(kind, area.width, palette));
    frame.render_widget(block.style(palette.surface_alt), area);
    let metrics = inspector_panel_metrics(state, kind, area, palette, cache, true);
    let content_area = ratatui::layout::Rect {
        height: (metrics.end - metrics.start).min(usize::from(metrics.inner.height)) as u16,
        ..metrics.inner
    };
    if content_area.width > 0 && content_area.height > 0 {
        cache.selection_regions[1] = Some(content_area);
    }
    let mut visible = metrics.lines[metrics.start..metrics.end].to_vec();
    let last_run_phase = state.last_execution.as_ref().and_then(|execution| {
        settle_phase(
            Some(execution.ended_ms),
            state.clock.elapsed_ms,
            capabilities,
        )
    });
    if last_run_phase.is_some() {
        if let Some(line) = visible.iter_mut().find(|line| {
            line.spans
                .first()
                .is_some_and(|span| span.content.as_ref().trim_start().starts_with("Última"))
        }) {
            for span in &mut line.spans {
                span.style = settled(span.style, last_run_phase, capabilities.color_depth);
            }
        }
    }
    if metrics.total_rows > metrics.capacity {
        let footer = format!(
            " ↑↓ rolar · {}-{}/{} · Home/End",
            metrics.start.saturating_add(1),
            metrics.end,
            metrics.total_rows
        );
        visible.push(Line::from(Span::styled(
            truncate_cells(&footer, metrics.inner.width.saturating_sub(1) as usize),
            palette.muted,
        )));
    }
    frame.render_widget(
        Paragraph::new(visible)
            .style(palette.surface_alt)
            .wrap(Wrap { trim: false }),
        metrics.inner,
    );
}

fn inspector_title(kind: InspectorKind) -> &'static str {
    match kind {
        InspectorKind::Diff => "Alterações",
        InspectorKind::Activity => "Atividade",
        InspectorKind::SessionTree => "Sessão",
        InspectorKind::Diagnostics => "Diagnósticos",
    }
}

/// Title of the Detalhes panel: every tab with the open one lit, and how to
/// move between them when it fits; a narrow panel names only the open tab
/// and its place. The four views are one panel, not four.
fn inspector_tabs(kind: Option<InspectorKind>, width: u16, palette: &Palette) -> Line<'static> {
    let Some(kind) = kind else {
        return Line::from(Span::styled(" Execução ", palette.accent_bold));
    };
    let budget = usize::from(width).saturating_sub(4);
    let labels = InspectorKind::TABS.map(inspector_title);
    let strip_width = labels
        .iter()
        .map(|label| UnicodeWidthStr::width(*label))
        .sum::<usize>()
        + 3 * (labels.len() - 1)
        + 2;
    const HINT: &str = " ←→ abas · Esc ";
    if strip_width <= budget {
        let mut spans = vec![Span::styled(" ", palette.muted)];
        for (index, tab) in InspectorKind::TABS.iter().enumerate() {
            if index > 0 {
                spans.push(Span::styled(" · ", palette.muted));
            }
            spans.push(Span::styled(
                inspector_title(*tab),
                if *tab == kind {
                    palette.accent_bold
                } else {
                    palette.muted
                },
            ));
        }
        spans.push(Span::styled(
            if strip_width + UnicodeWidthStr::width(HINT) <= budget {
                HINT
            } else {
                " "
            },
            palette.muted,
        ));
        return Line::from(spans);
    }
    let position = InspectorKind::TABS
        .iter()
        .position(|tab| *tab == kind)
        .unwrap_or(0)
        + 1;
    let place = format!(" {position}/{} ←→ ", InspectorKind::TABS.len());
    let title = inspector_title(kind);
    let mut spans = vec![Span::styled(format!(" {title}"), palette.accent_bold)];
    if UnicodeWidthStr::width(title) + 1 + UnicodeWidthStr::width(place.as_str()) <= budget {
        spans.push(Span::styled(place, palette.muted));
    } else {
        spans.push(Span::styled(" ", palette.muted));
    }
    Line::from(spans)
}

pub(crate) fn run_inspector_lines(
    state: &AppState,
    palette: &Palette,
    width: u16,
) -> Vec<Line<'static>> {
    let truncate = |text: &str| {
        crate::view_model::truncate_display_width(
            &sanitize_terminal_text(text),
            width.saturating_sub(11) as usize,
        )
    };
    let row = |label: &str, value: String, style: Style| {
        Line::from(vec![
            Span::styled(format!(" {label:<9}"), palette.secondary),
            Span::styled(truncate(&value), style),
        ])
    };
    let status = run_status_label(state);
    let status_style = if state.working {
        palette.warning
    } else if state.authenticated {
        palette.success
    } else {
        palette.muted
    };
    let active = state.working || state.activity.is_some();
    let phase = if active {
        activity_label(state)
    } else {
        "Ocioso".into()
    };
    let elapsed = if active {
        format!("{}s", activity_elapsed(state))
    } else {
        "--".into()
    };
    let content_clock =
        semantic_clock_label(state.clock.elapsed_ms, state.last_provider_content_ms);
    let tool_clock = semantic_clock_label(state.clock.elapsed_ms, state.last_tool_progress_ms);
    let reasoning = reasoning_classification_label(state.reasoning_classification);
    let mut completed_tools = 0usize;
    let mut failed_tools = 0usize;
    let mut active_tools = 0usize;
    let mut errors = 0usize;
    for block in state.blocks() {
        if block.lifecycle == BlockLifecycle::Failed || matches!(block.kind(), BlockKind::Error(_))
        {
            errors = errors.saturating_add(1);
        }
        if !matches!(block.kind(), BlockKind::Tool(_)) {
            continue;
        }
        match block.lifecycle {
            BlockLifecycle::Complete => completed_tools = completed_tools.saturating_add(1),
            BlockLifecycle::Failed | BlockLifecycle::Cancelled => {
                failed_tools = failed_tools.saturating_add(1);
            }
            BlockLifecycle::Pending | BlockLifecycle::Streaming => {
                active_tools = active_tools.saturating_add(1);
            }
        }
    }
    let tools = if active_tools > 0 {
        format!(
            "{completed_tools} concluída(s) · {failed_tools} falha(s) · {active_tools} ativa(s)"
        )
    } else {
        format!("{completed_tools} concluída(s) · {failed_tools} falha(s)")
    };
    let error_style = if errors > 0 {
        palette.warning
    } else {
        palette.muted
    };
    let mut lines = vec![
        row("Estado", status.into(), status_style),
        row("Fase", phase, palette.text),
        row("Decorrido", elapsed, palette.muted),
        row("Conteúdo", content_clock, palette.muted),
        row("Progresso", tool_clock, palette.muted),
        row("Raciocínio", reasoning.into(), palette.muted),
        Line::default(),
        row("Ferramentas", tools, palette.text),
        row("Erros", errors.to_string(), error_style),
        row(
            "Turnos",
            budget_label(state.turns_used, state.max_turns),
            palette.text,
        ),
        row("Contexto", format_context(state, true), palette.text),
        Line::default(),
        Line::from(Span::styled(" Ctrl+J  atividade", palette.muted)),
        Line::from(Span::styled(" Ctrl+D  alterações", palette.muted)),
        Line::from(Span::styled(" Ctrl+R  sessão", palette.muted)),
        Line::from(Span::styled(" Ctrl+G  diagnósticos", palette.muted)),
    ];
    if let Some(execution) = &state.last_execution {
        let pending = if execution.pending_count > 0 {
            format!(
                " · {} pendente{}",
                execution.pending_count,
                if execution.pending_count == 1 {
                    ""
                } else {
                    "s"
                }
            )
        } else {
            String::new()
        };
        lines.insert(
            3,
            row(
                "Última",
                format!(
                    "{} · {}{pending}",
                    execution_outcome_label(execution.outcome),
                    duration_label(execution.duration_ms)
                ),
                palette.muted,
            ),
        );
    }
    if let Some(reason) = state
        .retry
        .as_ref()
        .and_then(|retry| retry.reason.as_deref())
    {
        lines.push(row("Motivo", reason.to_owned(), palette.muted));
    }
    if state.working {
        lines.push(Line::from(Span::styled(
            " Ctrl+C  cancelar execução",
            palette.warning,
        )));
    }
    lines
}

pub(crate) fn inspector_lines(
    state: &AppState,
    kind: InspectorKind,
    palette: &Palette,
    width: u16,
) -> Vec<Line<'static>> {
    let truncate = |text: &str| {
        crate::view_model::truncate_display_width(
            &sanitize_terminal_text(text),
            width.saturating_sub(2) as usize,
        )
    };
    let mut lines = Vec::new();
    match kind {
        InspectorKind::Diff => {
            // The files first, with the lines each one gained and lost; the
            // operations that produced them follow.
            let changes = crate::receipt::file_changes(state.blocks());
            if !changes.is_empty() {
                lines.push(Line::from(Span::styled(" Arquivos", palette.secondary)));
                for change in &changes {
                    let stats = (change.added > 0 || change.removed > 0).then(|| {
                        format!(
                            "{}+{} -{}",
                            if change.exact { "" } else { "~" },
                            change.added,
                            change.removed
                        )
                    });
                    let stats_width = stats.as_ref().map_or(0, |text| text.len() + 2);
                    let path = crate::view_model::truncate_middle(
                        &sanitize_terminal_text(&change.path),
                        (width as usize).saturating_sub(4 + stats_width).max(4),
                    );
                    let mut spans = vec![
                        Span::styled(" ✓ ", palette.success),
                        Span::styled(path, palette.text),
                    ];
                    if stats.is_some() {
                        spans.push(Span::styled("  ", palette.muted));
                        if !change.exact {
                            spans.push(Span::styled("~", palette.muted));
                        }
                        spans.push(Span::styled(format!("+{}", change.added), palette.diff_add));
                        spans.push(Span::styled(" ", palette.muted));
                        spans.push(Span::styled(
                            format!("-{}", change.removed),
                            palette.diff_remove,
                        ));
                    }
                    lines.push(Line::from(spans));
                }
                lines.push(Line::default());
                lines.push(Line::from(Span::styled(" Operações", palette.secondary)));
            }
            for block in state.blocks() {
                let BlockKind::Tool(tool) = block.kind() else {
                    continue;
                };
                if !is_mutating_tool(&tool.name) {
                    continue;
                }
                let (status, status_style, name, name_style) = inspector_tool_row_parts(
                    block.lifecycle,
                    &tool.name,
                    tool.historical,
                    palette,
                    ("✓", "×", "×", "·"),
                );
                lines.push(Line::from(vec![
                    Span::styled(format!(" {status} "), status_style),
                    Span::styled(truncate(&name), name_style),
                ]));
                if !tool.arguments_summary.is_empty() {
                    lines.push(Line::from(Span::styled(
                        format!("   {}", truncate(&tool.arguments_summary)),
                        palette.muted,
                    )));
                }
            }
            if lines.is_empty() {
                lines.push(Line::from(Span::styled(
                    " Nenhuma operação de alteração reportada",
                    palette.muted,
                )));
            }
        }
        InspectorKind::Activity => {
            if state.activity.is_some()
                || state.last_provider_content_ms.is_some()
                || state.last_tool_progress_ms.is_some()
                || state.reasoning_classification.is_some()
            {
                lines.push(Line::from(Span::styled(" Relógios", palette.secondary)));
                lines.push(Line::from(vec![
                    Span::styled(" Conteúdo ", palette.secondary),
                    Span::styled(
                        semantic_clock_label(
                            state.clock.elapsed_ms,
                            state.last_provider_content_ms,
                        ),
                        palette.muted,
                    ),
                ]));
                lines.push(Line::from(vec![
                    Span::styled(" Progresso ", palette.secondary),
                    Span::styled(
                        semantic_clock_label(state.clock.elapsed_ms, state.last_tool_progress_ms),
                        palette.muted,
                    ),
                ]));
                lines.push(Line::from(vec![
                    Span::styled(" Raciocínio ", palette.secondary),
                    Span::styled(
                        truncate(reasoning_classification_label(
                            state.reasoning_classification,
                        )),
                        palette.muted,
                    ),
                ]));
                lines.push(Line::default());
            }
            if state.activity.is_some() {
                lines.push(Line::from(Span::styled(
                    format!(" · {}", truncate(&activity_label(state))),
                    palette.warning,
                )));
                lines.push(Line::default());
            }
            if !state.activity_timeline.is_empty() {
                lines.push(Line::from(Span::styled(" Cronologia", palette.secondary)));
                let origin = state
                    .run_started_ms
                    .or_else(|| state.last_execution.as_ref().map(|run| run.started_ms))
                    .unwrap_or(0);
                for entry in state.activity_timeline.iter().rev().take(12).rev() {
                    let label = activity_phase_label(&entry.phase);
                    lines.push(Line::from(vec![
                        Span::styled(
                            format!(
                                " +{} ",
                                duration_label(entry.timestamp_ms.saturating_sub(origin))
                            ),
                            palette.muted,
                        ),
                        Span::styled(truncate(&label), palette.text),
                    ]));
                }
                lines.push(Line::default());
            }
            if !state.execution_history.is_empty() {
                lines.push(Line::from(Span::styled(" Execuções", palette.secondary)));
                for execution in state.execution_history.iter().rev().take(8).rev() {
                    let outcome_style = match execution.outcome {
                        crate::app::RunOutcomeKind::Completed => palette.success,
                        crate::app::RunOutcomeKind::Interrupted => palette.warning,
                        crate::app::RunOutcomeKind::Failed => palette.error,
                    };
                    let pending = if execution.pending_count > 0 {
                        format!(
                            " · {} pendente{}",
                            execution.pending_count,
                            if execution.pending_count == 1 {
                                ""
                            } else {
                                "s"
                            }
                        )
                    } else {
                        String::new()
                    };
                    lines.push(Line::from(vec![
                        Span::styled(format!(" #{} ", execution.run_id), palette.muted),
                        Span::styled(execution_outcome_label(execution.outcome), outcome_style),
                        Span::styled(
                            format!(" · {}{pending}", duration_label(execution.duration_ms)),
                            palette.muted,
                        ),
                    ]));
                }
                lines.push(Line::default());
            }
            for block in state.blocks() {
                let BlockKind::Tool(tool) = block.kind() else {
                    continue;
                };
                let duration = tool
                    .duration_ms
                    .map(|duration| format!(" · {}", duration_label(duration)))
                    .unwrap_or_default();
                let (status, status_style, name, name_style) = inspector_tool_row_parts(
                    block.lifecycle,
                    &tool.name,
                    tool.historical,
                    palette,
                    ("✓", "✕", "■", "◌"),
                );
                lines.push(Line::from(vec![
                    Span::styled(format!(" {status} "), status_style),
                    Span::styled(truncate(&name), name_style),
                    Span::styled(duration, palette.muted),
                ]));
            }
            if lines.is_empty() {
                lines.push(Line::from(Span::styled(
                    " Nenhuma atividade ainda",
                    palette.muted,
                )));
            }
        }
        InspectorKind::SessionTree => {
            for (index, block) in state.blocks().iter().enumerate() {
                let receipt_text: String;
                let (label, text) = match block.kind() {
                    BlockKind::Receipt(receipt) => {
                        receipt_text = receipt.summary();
                        ("Recibo", receipt_text.as_str())
                    }
                    BlockKind::Work(work) => {
                        receipt_text = work.summary();
                        ("Trabalho", receipt_text.as_str())
                    }
                    BlockKind::User(text) => ("Você", text.as_str()),
                    BlockKind::Assistant(text) => ("Slim", text.as_str()),
                    BlockKind::Thinking(text) => ("Pensamento", text.as_str()),
                    BlockKind::Tool(tool) => ("Ferramenta", tool.name.as_str()),
                    BlockKind::InteractionRequest(_) => ("Entrada", "solicitação"),
                    BlockKind::System(text) => ("Sistema", text.as_str()),
                    BlockKind::Error(text) => ("Erro", text.as_str()),
                    BlockKind::Activity(text) => ("Atividade", text.as_str()),
                    BlockKind::QueuedUser(text) => ("Fila", text.as_str()),
                };
                let summary = text.lines().next().unwrap_or_default();
                lines.push(Line::from(vec![
                    Span::styled(format!(" {:>2} ", index + 1), palette.muted),
                    Span::styled(format!("{label:<8}"), palette.secondary),
                    Span::styled(truncate(summary), palette.text),
                ]));
            }
            if lines.is_empty() {
                lines.push(Line::from(Span::styled(" Sessão vazia", palette.muted)));
            }
        }
        InspectorKind::Diagnostics => {
            let provider = state
                .auth_provider
                .map(|provider| format!("{provider:?}"))
                .unwrap_or_else(|| "nenhum".into());
            let rows = [
                ("provedor", provider),
                ("modelo", state.model.clone()),
                ("modo", mode_name(state.mode).to_owned()),
                ("blocos", state.blocks().len().to_string()),
                (
                    "ferramentas",
                    format!(
                        "leituras {} · alterações {}",
                        budget_label(state.tools_used_read, state.max_read_tool_calls),
                        budget_label(state.tools_used_mutating, state.max_mutating_tool_calls),
                    ),
                ),
                ("turnos", budget_label(state.turns_used, state.max_turns)),
                ("contexto", format_context(state, false)),
                ("latência", format_provider_timings(state)),
            ];
            for (label, value) in rows {
                lines.push(Line::from(vec![
                    Span::styled(format!(" {label:<9}"), palette.secondary),
                    Span::styled(truncate(&value), palette.text),
                ]));
            }
            append_notification_history(&mut lines, state, palette, width);
        }
    }
    lines
}

fn semantic_clock_label(now_ms: u64, timestamp_ms: Option<u64>) -> String {
    let Some(timestamp_ms) = timestamp_ms else {
        return "--".into();
    };
    let elapsed = now_ms.saturating_sub(timestamp_ms);
    if elapsed == 0 {
        "agora".into()
    } else {
        format!("há {}", duration_label(elapsed))
    }
}

fn reasoning_classification_label(
    classification: Option<slim_core::ReasoningClassification>,
) -> &'static str {
    match classification {
        Some(slim_core::ReasoningClassification::Summary) => {
            "Resumo de raciocínio disponibilizado pelo provedor"
        }
        Some(slim_core::ReasoningClassification::Text) => {
            "Texto de raciocínio disponibilizado pelo provedor"
        }
        None => "Classificação não informada",
    }
}

fn append_notification_history(
    lines: &mut Vec<Line<'static>>,
    state: &AppState,
    palette: &Palette,
    width: u16,
) {
    if state.notification_history().is_empty() {
        return;
    }
    lines.push(Line::default());
    lines.push(Line::from(Span::styled(" Notificações", palette.secondary)));
    let content_width = width.saturating_sub(4) as usize;
    for notice in state.notification_history().iter().rev().take(8) {
        let prefix = if notice.repeat_count > 1 {
            format!(" ×{} ", notice.repeat_count)
        } else {
            " ·  ".to_owned()
        };
        let prefix_width = UnicodeWidthStr::width(prefix.as_str());
        let rows = wrap_words(
            &sanitize_terminal_text(notice.as_str()),
            content_width.saturating_sub(prefix_width).max(1),
        );
        let message_style = match notice.priority {
            NotificationPriority::Error => palette.error,
            NotificationPriority::Warning => palette.warning,
            NotificationPriority::Info => palette.text,
        };
        for (index, row) in rows.into_iter().enumerate() {
            let indent = if index == 0 {
                prefix.clone()
            } else {
                " ".repeat(prefix_width)
            };
            lines.push(Line::from(vec![
                Span::styled(format!(" {indent}"), palette.muted),
                Span::styled(row, message_style),
            ]));
        }
    }
}

fn execution_outcome_label(outcome: crate::app::RunOutcomeKind) -> &'static str {
    match outcome {
        crate::app::RunOutcomeKind::Completed => "concluída",
        crate::app::RunOutcomeKind::Interrupted => "interrompida",
        crate::app::RunOutcomeKind::Failed => "falhou",
    }
}

fn format_provider_timings(state: &AppState) -> String {
    let value = |timing: Option<u64>| timing.map_or_else(|| "--".into(), |ms| format!("{ms}ms"));
    format!(
        "hdr {} · byte {} · sem {}",
        value(state.provider_timings.headers_ms),
        value(state.provider_timings.first_byte_ms),
        value(state.provider_timings.first_semantic_ms)
    )
}

/// Provider group names of the model picker, by group index.
fn model_group_title(index: usize) -> &'static str {
    match index {
        0 => "OpenAI Codex",
        1 => "OpenCode Go",
        2 => "ClinePass",
        3 => "Command Code",
        4 => "OpenCode Zen",
        5 => "Open Design",
        6 => "Devin",
        7 => "Antigravity CLI",
        8 => "Qoder CLI",
        _ => "Google Vertex AI",
    }
}

fn model_group_of(provider: LoginProvider) -> usize {
    match provider {
        LoginProvider::OpenAiCodex | LoginProvider::Anthropic | LoginProvider::Xai => 0,
        LoginProvider::OpenCodeGo => 1,
        LoginProvider::ClinePass => 2,
        LoginProvider::CommandCode => 3,
        LoginProvider::OpenCodeZen => 4,
        LoginProvider::OpenDesign => 5,
        LoginProvider::Devin => 6,
        LoginProvider::AntigravityCli => 7,
        LoginProvider::QoderCli => 8,
        LoginProvider::GoogleVertex => 9,
    }
}

/// Key glyphs of a picker's hint bar: spelled consistently at all color depths.
struct HintKeys {
    up_down: &'static str,
    left_right: &'static str,
    enter: &'static str,
    tab: &'static str,
    esc: &'static str,
}

/// The hint bar's keys at this terminal's depth.
fn hint_keys(_capabilities: Capabilities) -> HintKeys {
    HintKeys {
        up_down: "↑↓",
        left_right: "←→",
        enter: "Enter",
        tab: "Tab",
        esc: "Esc",
    }
}

const SPINNER_FRAMES: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
/// Motion frames each spinner glyph stays for: two ticks at 50 ms = 100 ms/step
/// (10 steps a second, smooth braille turn).
const SPINNER_FRAME_HOLD: usize = 2;
/// What the footer calls a run whose phase the transcript is already showing.
const RUN_LABEL: &str = "Trabalhando";
/// Same spinner for terminals told not to use color (`NO_COLOR`): ASCII, so it
/// survives fonts without braille, and half as fast because it has 4 frames.
const ASCII_SPINNER_FRAMES: [char; 4] = ['|', '/', '-', '\\'];
/// Four frames of the braille spinner, one quarter turn apart, for states
/// that advance once per second (retry wait, cancellation).
const SLOW_SPINNER_FRAMES: [char; 4] = ['⠋', '⠹', '⠼', '⠧'];

/// Whether glyphs may animate. Color has nothing to do with it: `NO_COLOR`
/// removes hue, not movement; only the reduced-motion preference stops it.
fn spinner_glyph(frame: u64, capabilities: Capabilities) -> char {
    if capabilities.reduced_motion {
        glyph(capabilities, '\u{25cb}', '~')
    } else if capabilities.color_depth == ColorDepth::None {
        ASCII_SPINNER_FRAMES
            [(frame as usize / (2 * SPINNER_FRAME_HOLD)) % ASCII_SPINNER_FRAMES.len()]
    } else {
        SPINNER_FRAMES[(frame as usize / SPINNER_FRAME_HOLD) % SPINNER_FRAMES.len()]
    }
}

/// Label of a thought that is still streaming.
const THINKING_LABEL: &str = "Pensando";
/// One step per second, driven by the status tick instead of the motion
/// clock, so waiting states show life without arming a faster timer.
fn slow_spinner_glyph(elapsed_ms: u64, capabilities: Capabilities) -> char {
    let step = (elapsed_ms / 1_000) as usize % SLOW_SPINNER_FRAMES.len();
    if capabilities.color_depth == ColorDepth::None {
        ASCII_SPINNER_FRAMES[step]
    } else {
        SLOW_SPINNER_FRAMES[step]
    }
}

/// Recedes everything already painted so a centered modal reads as the only
/// active surface. Foregrounds fade and lose weight; backgrounds (user band,
/// code, diff) keep their shape.
fn dim_backdrop(frame: &mut ratatui::Frame, backdrop: Style) {
    let area = frame.area();
    let buffer = frame.buffer_mut();
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            let cell = &mut buffer[(x, y)];
            if cell.symbol() == " " {
                continue;
            }
            if let Some(fg) = backdrop.fg {
                cell.set_fg(fg);
            }
            cell.modifier.remove(Modifier::BOLD);
            cell.modifier.insert(backdrop.add_modifier);
        }
    }
}

fn centered(
    area: ratatui::layout::Rect,
    requested_width: u16,
    requested_height: u16,
) -> ratatui::layout::Rect {
    let width = requested_width.min(area.width);
    let height = requested_height.min(area.height);
    ratatui::layout::Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    }
}

fn to_ratatui(rect: Rect) -> ratatui::layout::Rect {
    ratatui::layout::Rect {
        x: rect.x,
        y: rect.y,
        width: rect.width,
        height: rect.height,
    }
}

fn workspace_band(workspace: &WorkspaceRegions) -> ratatui::layout::Rect {
    match workspace.inspector {
        Some(inspector) => ratatui::layout::Rect {
            x: workspace.transcript.x,
            y: workspace.transcript.y,
            width: workspace.transcript.width.saturating_add(inspector.width),
            height: workspace.transcript.height,
        },
        None => workspace.transcript,
    }
}

fn align_to_band(
    area: ratatui::layout::Rect,
    band: ratatui::layout::Rect,
) -> ratatui::layout::Rect {
    let x = area.x.max(band.x);
    let end = (area.x + area.width).min(band.x + band.width);
    ratatui::layout::Rect {
        x,
        width: end.saturating_sub(x),
        ..area
    }
}

fn chrome_area(area: ratatui::layout::Rect, band: ratatui::layout::Rect) -> ratatui::layout::Rect {
    horizontal_inset(align_to_band(area, band))
}

fn horizontal_inset(area: ratatui::layout::Rect) -> ratatui::layout::Rect {
    if area.width >= 60 {
        ratatui::layout::Rect {
            x: area.x + 2,
            width: area.width - 4,
            ..area
        }
    } else if area.width > 2 {
        ratatui::layout::Rect {
            x: area.x + 1,
            width: area.width - 2,
            ..area
        }
    } else {
        area
    }
}

mod chrome;
mod motion;
mod overlays;
mod palette;
use chrome::*;
use motion::*;
use overlays::*;
pub(crate) use palette::Palette;

mod mcp_view;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod s3_tests {
    use super::*;
    use crate::api::{ToolBatchId, ToolCallId, UiEvent};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn test_caps() -> Capabilities {
        Capabilities {
            color_depth: ColorDepth::TrueColor,
            mouse: false,
            clipboard: false,
            images: false,
            reduced_motion: false,
        }
    }

    #[test]
    fn zero_width_render_frame_with_user_and_assistant_does_not_panic() {
        let mut state = AppState::new();
        state.apply_event(UiEvent::UserMessageAdded {
            text: "hello".into(),
        });
        state.apply_event(UiEvent::AssistantDelta {
            text: "world".into(),
        });
        state.apply_event(UiEvent::AssistantEnded);

        let mut cache = WrapCache::default();
        let mut terminal = Terminal::new(TestBackend::new(0, 12)).expect("terminal");
        terminal
            .draw(|frame| render_frame(frame, &state, test_caps(), &mut cache))
            .expect("zero-width draw");
    }

    #[test]
    fn model_group_title_covers_open_design_and_devin() {
        assert_eq!(
            model_group_title(model_group_of(LoginProvider::OpenDesign)),
            "Open Design"
        );
        assert_eq!(
            model_group_title(model_group_of(LoginProvider::Devin)),
            "Devin"
        );
        assert_eq!(
            model_group_title(model_group_of(LoginProvider::AntigravityCli)),
            "Antigravity CLI"
        );
        assert_eq!(
            model_group_title(model_group_of(LoginProvider::QoderCli)),
            "Qoder CLI"
        );
        assert_eq!(
            model_group_title(model_group_of(LoginProvider::GoogleVertex)),
            "Google Vertex AI"
        );
    }

    #[test]
    fn collapsed_tool_group_does_not_reserve_scrollbar_without_overflow() {
        let mut state = AppState::new();
        state.apply_event(UiEvent::UserMessageAdded {
            text: "run tools".into(),
        });
        for i in 0..25 {
            let batch_id = ToolBatchId(format!("b{i}").into());
            let call_id = ToolCallId(format!("c{i}").into());
            state.apply_event(UiEvent::ToolStarted {
                batch_id: batch_id.clone(),
                call_id: call_id.clone(),
                name: "read".into(),
                arguments_summary: format!("file_{i}.rs"),
            });
            state.apply_event(UiEvent::ToolEnded {
                batch_id,
                call_id,
                name: "read".into(),
                success: true,
                duration_ms: 5,
            });
        }
        let mut cache = WrapCache::default();
        let (_index, content_width, scrollbar) = scrollback_index(&state, 80, 20, &mut cache);
        assert!(!scrollbar);
        assert_eq!(content_width, 80);
    }

    #[test]
    fn wrap_cache_palette_memoizes_and_refreshes_on_capability_change() {
        let mut cache = WrapCache::default();
        let truecolor = test_caps();
        let none_caps = Capabilities {
            color_depth: ColorDepth::None,
            ..truecolor
        };
        let p1 = cache.palette(truecolor);
        let p2 = cache.palette(truecolor);
        assert_eq!(p1.text, p2.text);
        assert_ne!(p1.text.fg, Some(ratatui::style::Color::Reset));
        let p3 = cache.palette(none_caps);
        assert_eq!(p3.text.fg, Some(ratatui::style::Color::Reset));
        let p4 = cache.palette(truecolor);
        assert_eq!(p4.text, p1.text);
    }

    #[test]
    fn prompt_preparation_events_require_data_barrier_for_activity_order() {
        use crate::api::{PromptAdmission, PromptGeneration, PromptId, PromptOrigin};
        let admission = PromptAdmission {
            id: PromptId(3),
            generation: PromptGeneration(1),
            origin: PromptOrigin::Direct,
        };
        for event in [
            UiEvent::PromptPreparationCancelled { admission },
            UiEvent::PromptPreparationFailed {
                admission,
                message: "failed".into(),
            },
            UiEvent::PromptPreparationHandled {
                admission,
                restore_draft: None,
            },
        ] {
            assert!(
                control_requires_data_barrier(&[event]),
                "prompt preparation terminal must wait for queued ActivityChanged"
            );
        }
    }

    #[test]
    fn pending_wheel_preserves_coordinates_modifiers_and_flushes_on_change() {
        let mut wheel = PendingWheel::default();
        let down_a = MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 72,
            row: 6,
            modifiers: KeyModifiers::NONE,
        };
        assert!(wheel.push(down_a, 1).is_none());
        assert!(wheel.push(down_a, 1).is_none());
        // Coordinate change flushes the first batch with original coords.
        let down_b = MouseEvent {
            column: 10,
            ..down_a
        };
        let flushed = wheel.push(down_b, 1).expect("flush on coord change");
        let events: Vec<_> = flushed.events().collect();
        assert_eq!(events.len(), 2);
        assert!(events.iter().all(|event| matches!(
            event,
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 72,
                row: 6,
                modifiers: KeyModifiers::NONE,
            })
        )));
        // Direction change flushes immediately.
        let up_b = MouseEvent {
            kind: MouseEventKind::ScrollUp,
            ..down_b
        };
        let flushed_dir = wheel.push(up_b, -1).expect("flush on direction change");
        assert!(matches!(
            flushed_dir.events().next(),
            Some(Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 10,
                row: 6,
                modifiers: KeyModifiers::NONE,
            }))
        ));
        // Modifier change flushes immediately.
        let up_shift = MouseEvent {
            modifiers: KeyModifiers::SHIFT,
            ..up_b
        };
        let flushed_mod = wheel.push(up_shift, -1).expect("flush on modifier change");
        assert!(matches!(
            flushed_mod.events().next(),
            Some(Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 10,
                row: 6,
                modifiers: KeyModifiers::NONE,
            }))
        ));
        let last: Vec<_> = wheel.take().events().collect();
        assert!(matches!(
            last.as_slice(),
            [Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 10,
                row: 6,
                modifiers: KeyModifiers::SHIFT,
            })]
        ));
    }

    #[test]
    fn coalesced_wheel_hits_inspector_and_approval_overlay_at_pointer_coords() {
        // Inspector panel scroll.
        let mut state = AppState::new();
        state.inspector.active = Some(crate::inspector::InspectorKind::Activity);
        let size = (120, 30);
        let mut cache = WrapCache::default();
        let inspector_area =
            inspector_panel_area_for_size(&state, size, &mut cache).expect("inspector area");
        let mut wheel = PendingWheel::default();
        let over_inspector = MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: inspector_area.x + 1,
            row: inspector_area.y + 1,
            modifiers: KeyModifiers::NONE,
        };
        wheel.push(over_inspector, 1);
        let action = terminal_action(
            wheel.take().events().next().unwrap(),
            &state,
            size,
            &mut cache,
        );
        assert!(
            matches!(action, Some(Action::InspectorScroll { .. })),
            "expected inspector scroll, got {action:?}"
        );
        let origin_action = terminal_action(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            &state,
            size,
            &mut cache,
        );
        assert!(
            matches!(origin_action, Some(Action::WheelScroll { .. })),
            "expected origin scroll to hit transcript, got {origin_action:?}"
        );

        // Approval overlay scroll.
        let mut approval_state = AppState::new();
        approval_state.apply_event(UiEvent::ApprovalRequired {
            request_id: crate::api::InteractionRequestId("req-1".into()),
            summary: "line\n".repeat(40),
            persisted: false,
        });
        let (approval_area, _, _) =
            approval_overlay_metrics(&approval_state, (80, 24), &mut cache)
                .expect("approval overlay area");
        let over_approval = MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: approval_area.x + 1,
            row: approval_area.y + 1,
            modifiers: KeyModifiers::NONE,
        };
        wheel.push(over_approval, 1);
        let approval_action = terminal_action(
            wheel.take().events().next().unwrap(),
            &approval_state,
            (80, 24),
            &mut cache,
        );
        assert!(
            matches!(approval_action, Some(Action::ScrollApproval { .. })),
            "expected approval scroll, got {approval_action:?}"
        );
        let approval_origin = terminal_action(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            &approval_state,
            (80, 24),
            &mut cache,
        );
        assert!(approval_origin.is_none());
    }
}
