use super::{
    control_requires_data_barrier, footer_line, menu_line, notification_toast_label, receive_batch,
    terminal_action, toast_row_count, update_visible_stream_state, LaneDrain, Palette,
    CONTROL_BATCH_LIMIT, STREAM_BATCH_LIMIT,
};
use crate::api::{
    McpServerView, McpStatusView, TodoItemStatus, TodoItemView, ToolBatchId, ToolCallId, UiEvent,
    STREAM_EVENT_CAPACITY,
};
use crate::app::{
    ActivityPhase, ActivityState, AppState, ConfirmedSetting, FrameClock, McpOverlay,
    SlashSuggestions,
};
use crate::reducer::{reduce, Action, ScrollIntent};
use crate::render::WrapCache;
use crate::runtime::render_frame;
use crate::selection::{ScreenPos, ScreenSelection};
use crate::theme::{Capabilities, ColorDepth};
use crossterm::event::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::backend::TestBackend;
use ratatui::style::{Color, Modifier};
use ratatui::text::Span;
use ratatui::widgets::Paragraph;
use ratatui::Terminal;
use std::sync::mpsc;

fn caps() -> Capabilities {
    Capabilities {
        color_depth: ColorDepth::TrueColor,
        mouse: false,
        clipboard: false,
        images: false,
        reduced_motion: false,
    }
}

#[test]
fn palette_rows_keep_the_description_a_reading_measure_from_the_name() {
    let palette = Palette::of(caps());
    let text = |line: &ratatui::text::Line<'_>| -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    };
    // Wide enough: the name keeps its column and the description follows it.
    let wide = text(&super::palette_command_line(
        "/model --default",
        false,
        64,
        caps(),
        &palette,
    ));
    assert!(wide.starts_with("  /model --default"), "{wide}");
    assert!(wide.contains("salvar modelo atual"), "{wide}");
    // Too narrow to read a description: it is dropped, never a stub glued to
    // the name.
    let narrow = text(&super::palette_command_line(
        "/model --default",
        false,
        32,
        caps(),
        &palette,
    ));
    assert_eq!(narrow.trim_end(), "  /model --default", "{narrow}");
}

fn transition_deadline(state: &AppState, now_ms: u64, capabilities: Capabilities) -> Option<u64> {
    super::next_transition_visual_deadline_ms(
        state,
        now_ms,
        capabilities,
        &mut WrapCache::default(),
    )
}

#[test]
fn tool_preview_hides_runtime_notes_and_job_control_text() {
    use super::tool_preview_line;
    assert_eq!(
        tool_preview_line(
            "job_id=shell-54 state=running elapsed_ms=1016
control hint"
        ),
        "shell-54 rodando"
    );
    assert_eq!(
        tool_preview_line("job_id=shell-9 state=completed elapsed_ms=40"),
        "shell-9 concluído"
    );
    assert_eq!(
        tool_preview_line("exit 1 · timed out · [note: pipe capture may be incomplete]"),
        "exit 1 · timed out"
    );
    assert_eq!(
        tool_preview_line("exit 3 · [note: nonzero exit with empty stderr — a · b]"),
        "exit 3"
    );
    // Anything else, including a job line with extra fields, is left alone.
    assert_eq!(
        tool_preview_line("job_id=shell-1 start_offset=0 next_offset=4 output_bytes=4"),
        "job_id=shell-1 start_offset=0 next_offset=4 output_bytes=4"
    );
    assert_eq!(tool_preview_line("exit 0"), "exit 0");
}

#[test]
fn question_focus_tints_label_and_description_without_changing_text() {
    for color_depth in [
        ColorDepth::TrueColor,
        ColorDepth::Ansi256,
        ColorDepth::Ansi16,
        ColorDepth::None,
    ] {
        let palette = Palette::of(Capabilities {
            color_depth,
            ..caps()
        });
        for label in [true, false] {
            let focused = super::overlay_option_row(">   opção 界", 24, true, &palette, label);
            let resting = super::overlay_option_row(">   opção 界", 24, false, &palette, label);
            assert_eq!(focused.to_string(), resting.to_string());
            assert_eq!(focused.spans[0].style.bg, palette.menu_selected.bg);
            assert_eq!(resting.spans[0].style.bg, None);
            assert!(focused.to_string().contains(">   opção 界"));
        }
    }
}

fn mouse_event(kind: MouseEventKind, column: u16, row: u16) -> Event {
    Event::Mouse(MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    })
}

fn state_with_transcript() -> AppState {
    let mut state = AppState::new();
    state.apply_event(UiEvent::UserMessageAdded {
        text: "hello from the transcript".into(),
    });
    state
}

#[test]
fn selected_menu_line_fills_the_row_and_keeps_no_color_fallbacks() {
    let palette = Palette::of(caps());
    assert_ne!(palette.menu_selected.bg, palette.surface_alt.bg);
    assert_eq!(palette.menu_selected.bg, Some(Color::Rgb(0x19, 0x20, 0x2A)));
    let ansi = Palette::of(Capabilities {
        color_depth: ColorDepth::Ansi16,
        ..caps()
    });
    assert_ne!(ansi.menu_selected.bg, ansi.surface_alt.bg);
    assert_eq!(ansi.menu_selected.bg, Some(Color::DarkGray));
    let ansi256 = Palette::of(Capabilities {
        color_depth: ColorDepth::Ansi256,
        ..caps()
    });
    assert_ne!(ansi256.menu_selected.bg, ansi256.surface_alt.bg);

    let mut terminal = Terminal::new(TestBackend::new(20, 1)).expect("terminal");
    terminal
        .draw(|frame| {
            frame.render_widget(
                Paragraph::new(vec![menu_line(
                    vec![Span::styled("> Option", palette.accent_bold)],
                    true,
                    20,
                    &palette,
                )]),
                frame.area(),
            );
        })
        .expect("draw");
    let buffer = terminal.backend().buffer();
    for x in 0..20 {
        assert_eq!(buffer[(x, 0)].bg, Color::Rgb(0x19, 0x20, 0x2A));
    }

    let no_color = Palette::of(Capabilities {
        color_depth: ColorDepth::None,
        ..caps()
    });
    assert_eq!(no_color.menu_selected.bg, Some(Color::Reset));
    let fallback = menu_line(
        vec![Span::styled("> Option", no_color.accent_bold)],
        true,
        20,
        &no_color,
    );
    assert_eq!(fallback.spans[0].content.chars().next(), Some('>'));
    assert!(fallback.spans[0]
        .style
        .add_modifier
        .contains(Modifier::BOLD));
}

#[test]
fn wide_terminal_does_not_open_the_run_inspector_by_default() {
    let state = state_with_transcript();
    let frame = render_to_string(&state, 160, 24);
    assert!(
        !frame.contains("Ctrl+J  activity"),
        "wide transcript must not dock the Run inspector:\n{frame}"
    );
    assert!(
        !frame.contains("Ctrl+D  changes"),
        "wide transcript must not dock inspector shortcuts:\n{frame}"
    );
}

#[test]
fn explicit_inspector_still_docks_on_a_wide_terminal() {
    let mut state = state_with_transcript();
    state.inspector.active = Some(crate::inspector::InspectorKind::Activity);
    let frame = render_to_string(&state, 160, 24);
    assert!(
        frame.contains("Atividade"),
        "Ctrl+J must still dock the activity inspector:\n{frame}"
    );
}

fn complete_tool(state: &mut AppState, batch: &str, call: &str, name: &str, duration_ms: u64) {
    state.apply_event(UiEvent::ToolStarted {
        batch_id: ToolBatchId(batch.into()),
        call_id: ToolCallId(call.into()),
        name: name.into(),
        arguments_summary: String::new(),
    });
    state.apply_event(UiEvent::ToolEnded {
        batch_id: ToolBatchId(batch.into()),
        call_id: ToolCallId(call.into()),
        name: name.into(),
        success: true,
        duration_ms,
    });
}

#[test]
fn a_stalled_run_stops_the_motion_clock_until_content_arrives() {
    let mut state = AppState::new();
    state.apply_event(UiEvent::run_started(1));
    state.apply_event(UiEvent::AssistantDelta {
        text: "primeiras palavras".into(),
    });
    let mut cache = WrapCache::default();
    let arrived = state.last_provider_content_ms.expect("content stamped");
    state.clock.elapsed_ms = arrived + super::ACTIVITY_STALL_MS - 1;
    assert!(super::motion_needed(&state, caps(), &mut cache));
    assert!(!super::activity_stalled(&state));
    state.clock.elapsed_ms = arrived + super::ACTIVITY_STALL_MS;
    assert!(super::activity_stalled(&state));
    assert!(
        !super::motion_needed(&state, caps(), &mut cache),
        "five silent seconds stop the motion clock"
    );
    // The footer's marker then steps with the status tick, not a still glyph.
    let frame = render_to_string(&state, 80, 24);
    let slow = super::slow_spinner_glyph(state.clock.elapsed_ms, caps());
    assert!(frame.contains(slow), "{frame}");
    state.apply_event(UiEvent::AssistantDelta {
        text: " e mais".into(),
    });
    assert!(super::motion_needed(&state, caps(), &mut cache));
    // A wait that is not the run's (a retry) keeps its own marker.
    state.retry = Some(crate::app::RetryState {
        attempt: 1,
        limit: 3,
        wait_ms: 1_000,
        scheduled_ms: state.clock.elapsed_ms,
        reason: None,
    });
    assert!(!super::activity_stalled(&state));
}

#[test]
fn an_unfocused_terminal_keeps_the_run_animated() {
    let mut state = AppState::new();
    state.apply_event(UiEvent::run_started(1));
    let mut cache = WrapCache::default();
    assert!(super::motion_needed(&state, caps(), &mut cache));
    reduce(&mut state, Action::TerminalFocus(false));
    assert!(
        super::motion_needed(&state, caps(), &mut cache),
        "a run watched from another window must not look hung"
    );
    assert_eq!(
        super::terminal_action(Event::FocusGained, &state, (80, 24), &mut cache),
        Some(Action::TerminalFocus(true))
    );
}

#[test]
fn typing_implies_focus_but_pointer_motion_does_not() {
    use crate::input::DecodedEvent;
    let key = Event::Key(crossterm::event::KeyEvent::new(
        crossterm::event::KeyCode::Char('a'),
        KeyModifiers::NONE,
    ));
    assert!(super::implies_terminal_focus(&DecodedEvent::Event(key)));
    assert!(super::implies_terminal_focus(&DecodedEvent::Paste(
        "texto".into()
    )));
    let moved = Event::Mouse(MouseEvent {
        kind: MouseEventKind::Moved,
        column: 1,
        row: 1,
        modifiers: KeyModifiers::NONE,
    });
    assert!(!super::implies_terminal_focus(&DecodedEvent::Event(moved)));
    assert!(!super::implies_terminal_focus(&DecodedEvent::Event(
        Event::FocusLost
    )));
}

#[test]
fn a_tool_call_being_written_or_executed_is_not_a_stalled_run() {
    let mut state = AppState::new();
    state.apply_event(UiEvent::run_started(1));
    state.apply_event(UiEvent::AssistantDelta {
        text: "vou escrever o arquivo".into(),
    });
    state.apply_event(UiEvent::AssistantEnded);
    let mut cache = WrapCache::default();
    // The model streams the call's arguments: the announced size grows.
    for step in 1..=40u64 {
        state.clock.elapsed_ms += 250;
        state.apply_event(UiEvent::ProviderPhaseChanged {
            phase: slim_core::ProviderPhase::PreparingTool,
            label: format!("Preparing tool · write · {step} KB"),
            elapsed_ms: 0,
        });
        assert!(!super::activity_stalled(&state), "step {step}");
    }
    assert!(super::motion_needed(&state, caps(), &mut cache));
    // The provider then goes quiet for real.
    state.clock.elapsed_ms += super::ACTIVITY_STALL_MS;
    assert!(super::activity_stalled(&state));
    // A running tool is silent by nature and keeps the motion clock.
    state.apply_event(UiEvent::ToolStarted {
        batch_id: ToolBatchId("b".into()),
        call_id: ToolCallId("c".into()),
        name: "bash".into(),
        arguments_summary: "cargo test".into(),
    });
    state.clock.elapsed_ms += 3 * super::ACTIVITY_STALL_MS;
    assert!(matches!(
        state.activity.as_ref().map(|activity| &activity.phase),
        Some(ActivityPhase::RunningTool(_))
    ));
    assert!(!super::activity_stalled(&state));
    assert!(super::motion_needed(&state, caps(), &mut cache));
}

#[test]
fn a_visible_answer_too_large_for_the_cache_is_wrapped_once() {
    use crate::block::{Block, BlockKind, BlockLifecycle};
    let mut state = AppState::new();
    let text = "Um parágrafo comum com **ênfase** e `código` que quebra em linhas. ".repeat(4_000);
    assert!(text.len() > 256 * 1024);
    assert!(state.append_block(Block::new(
        "grande",
        BlockKind::Assistant(text),
        BlockLifecycle::Complete,
    )));
    let mut terminal = Terminal::new(TestBackend::new(120, 40)).expect("terminal");
    let mut cache = WrapCache::default();
    terminal
        .draw(|frame| render_frame(frame, &state, caps(), &mut cache))
        .expect("first draw");
    assert!(cache.body_oversized_skips() > 0, "fixture must be oversized");
    let wrapped = (
        cache.body_misses(),
        cache.body_bypasses(),
        cache.body_oversized_skips(),
    );
    for frame in 1..=5 {
        state.clock.frame = frame;
        state.clock.elapsed_ms = frame * 83;
        terminal
            .draw(|frame| render_frame(frame, &state, caps(), &mut cache))
            .expect("redraw");
    }
    assert_eq!(
        wrapped,
        (
            cache.body_misses(),
            cache.body_bypasses(),
            cache.body_oversized_skips(),
        ),
        "a redraw with the same content must reuse the wrapped answer"
    );
}

#[test]
fn pending_interaction_is_found_after_a_request_at_a_new_revision() {
    let mut state = AppState::new();
    state.apply_event(UiEvent::run_started(1));
    assert!(state.pending_interaction().is_none());
    assert!(state.pending_interaction().is_none());
    state.apply_event(UiEvent::ApprovalRequired {
        request_id: crate::api::InteractionRequestId("r1".into()),
        summary: "rm -rf build".into(),
        persisted: false,
    });
    assert!(state.pending_interaction().is_some());
}

#[test]
fn assistant_prose_breathes_before_tools_while_thinking_stays_flush() {
    let mut state = AppState::new();
    state.apply_event(UiEvent::UserMessageAdded {
        text: "question".into(),
    });
    state.apply_event(UiEvent::run_started(1));
    state.apply_event(UiEvent::ThinkingStarted);
    state.apply_event(UiEvent::ThinkingDelta {
        text: "plan".into(),
    });
    state.apply_event(UiEvent::ThinkingEnded);
    complete_tool(&mut state, "b1", "c1", "list", 3);
    complete_tool(&mut state, "b1", "c2", "read", 4);
    state.apply_event(UiEvent::AssistantDelta {
        text: "Vou explorar o projeto.\n\n".into(),
    });
    state.apply_event(UiEvent::AssistantEnded);
    complete_tool(&mut state, "b2", "c3", "list", 5);
    complete_tool(&mut state, "b2", "c4", "read", 7);
    state.apply_event(UiEvent::ThinkingStarted);
    state.apply_event(UiEvent::ThinkingDelta {
        text: "still thinking".into(),
    });
    state.clock.elapsed_ms = 249;

    let frame = render_to_string(&state, 80, 24);
    let rows: Vec<&str> = frame.lines().collect();
    let explore = rows
        .iter()
        .position(|row| row.contains("Vou explorar"))
        .unwrap_or_else(|| panic!("assistant body missing\n{frame}"));
    let second_tools = rows
        .iter()
        .rposition(|row| row.contains("1 leitura, list"))
        .unwrap_or_else(|| panic!("second tools missing\n{frame}"));
    let thinking = rows
        .iter()
        .position(|row| row.contains("Pensando"))
        .unwrap_or_else(|| panic!("thinking missing\n{frame}"));
    assert_eq!(
        second_tools,
        explore + 2,
        "one breathing row separates assistant prose from the next tool row\n{frame}"
    );
    assert!(rows[explore + 1].trim().is_empty(), "{frame}");
    assert_eq!(
        thinking,
        second_tools + 1,
        "thinking must sit flush against the tool row\n{frame}"
    );
}

#[test]
fn assistant_continuation_breathes_after_tools_and_scroll_up_never_sticks() {
    let mut state = AppState::new();
    state.apply_event(UiEvent::UserMessageAdded {
        text: "question".into(),
    });
    state.apply_event(UiEvent::run_started(1));
    state.apply_event(UiEvent::AssistantDelta {
        text: "Primeiro trecho.".into(),
    });
    state.apply_event(UiEvent::AssistantEnded);
    complete_tool(&mut state, "b1", "c1", "read", 3);
    state.apply_event(UiEvent::AssistantDelta {
        text: "Continuação.".into(),
    });
    state.apply_event(UiEvent::AssistantEnded);
    state.clock.elapsed_ms = 10_000;

    let frame = render_to_string(&state, 80, 24);
    let rows: Vec<&str> = frame.lines().collect();
    let tool = rows
        .iter()
        .position(|row| row.contains("read") || row.contains("Leu"))
        .unwrap_or_else(|| panic!("tool row missing\n{frame}"));
    let continuation = rows
        .iter()
        .position(|row| row.contains("Continuação"))
        .unwrap_or_else(|| panic!("continuation missing\n{frame}"));
    assert_eq!(continuation, tool + 2, "{frame}");
    assert!(rows[tool + 1].trim().is_empty(), "{frame}");

    // Every upward step must move: blank leading rows resolve to their block,
    // so the Up anchor steps past them instead of resolving to the start row.
    let mut cache = crate::render::WrapCache::default();
    let index = crate::render::HeightIndex::build(state.blocks(), 80, &mut cache);
    let mut mode = crate::app::FollowMode::Pinned(
        index
            .anchor_for_row(index.total_rows - 1)
            .expect("bottom anchor"),
    );
    let mut previous = u64::MAX;
    loop {
        let metrics = index.metrics(&mode, 1);
        if metrics.viewport_start == 0 {
            break;
        }
        assert!(
            metrics.viewport_start < previous,
            "scroll up stuck at {}",
            metrics.viewport_start
        );
        previous = metrics.viewport_start;
        mode = crate::app::FollowMode::Pinned(metrics.up_anchor.expect("up anchor"));
    }
}

#[test]
fn left_drag_selects_and_right_click_copies_or_pastes() {
    let mut state = AppState::new();
    state.apply_event(UiEvent::AssistantDelta {
        text: "hello world".into(),
    });
    let mut cache = WrapCache::default();
    let size = (80, 24);
    let mut terminal = Terminal::new(TestBackend::new(size.0, size.1)).unwrap();
    terminal
        .draw(|frame| render_frame(frame, &state, caps(), &mut cache))
        .unwrap();
    let area = cache.selection_regions[0].unwrap();
    let row = area.bottom() - 1;
    // Agent prose starts in the text column, after the two-cell gutter.
    let start = terminal_action(
        mouse_event(MouseEventKind::Down(MouseButton::Left), 4, row),
        &state,
        size,
        &mut cache,
    );
    reduce(&mut state, start.expect("start"));
    let drag = terminal_action(
        mouse_event(MouseEventKind::Drag(MouseButton::Left), 8, row),
        &state,
        size,
        &mut cache,
    );
    reduce(&mut state, drag.expect("drag"));
    assert_eq!(
        state.selection,
        Some(ScreenSelection {
            anchor: ScreenPos::new(4, row),
            head: ScreenPos::new(8, row),
        })
    );
    let mut copied = String::new();
    terminal
        .draw(|frame| {
            render_frame(frame, &state, caps(), &mut cache);
            copied = super::extract_visible_selection(&state, &cache);
        })
        .unwrap();
    assert_eq!(copied, "hello");
    state.selection_text = copied;
    let right = terminal_action(
        mouse_event(MouseEventKind::Down(MouseButton::Right), 6, 1),
        &state,
        size,
        &mut cache,
    );
    assert_eq!(right, Some(Action::MouseSecondary));
    assert!(reduce(&mut state, right.unwrap())
        .contains(&crate::reducer::Effect::CopyToClipboard("hello".into())));
    let middle = terminal_action(
        mouse_event(MouseEventKind::Down(MouseButton::Middle), 6, 1),
        &state,
        size,
        &mut cache,
    );
    assert_eq!(middle, Some(Action::RequestClipboardPaste));
}

#[test]
fn selection_stays_in_transcript_when_dragged_over_composer() {
    let mut state = AppState::new();
    state.apply_event(UiEvent::AssistantDelta {
        text: "alpha  \nbeta".into(),
    });
    state.apply_event(UiEvent::AssistantEnded);
    state.composer.insert_text("PRIVATE DRAFT");
    let mut cache = WrapCache::default();
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal
        .draw(|frame| render_frame(frame, &state, caps(), &mut cache))
        .unwrap();
    let buffer = terminal.backend().buffer();
    let row = (0..24)
        .find(|y| {
            (0..80)
                .map(|x| buffer[(x, *y)].symbol())
                .collect::<String>()
                .contains("alpha")
        })
        .unwrap();
    for event in [
        mouse_event(MouseEventKind::Down(MouseButton::Left), 2, row),
        mouse_event(MouseEventKind::Drag(MouseButton::Left), 70, 23),
        mouse_event(MouseEventKind::Up(MouseButton::Left), 70, 23),
    ] {
        let action = terminal_action(event, &state, (80, 24), &mut cache).unwrap();
        reduce(&mut state, action);
    }
    assert!(
        state.selection_text.is_empty(),
        "drag has not been painted yet"
    );
    let copy_event = mouse_event(MouseEventKind::Down(MouseButton::Right), 70, 23);
    assert!(super::is_selection_copy_event(&copy_event));
    let mut copied = String::new();
    terminal
        .draw(|frame| {
            render_frame(frame, &state, caps(), &mut cache);
            copied = super::extract_visible_selection(&state, &cache);
        })
        .unwrap();
    assert!(
        copied.contains("alpha") && copied.contains("beta"),
        "{copied:?}"
    );
    assert!(
        !copied.contains("PRIVATE DRAFT") && !copied.contains("Ctrl+C"),
        "{copied:?}"
    );
    let selected_bg = Palette::of(caps()).selection;
    let area = state.selection_area.unwrap();
    let buffer = terminal.backend().buffer();
    for y in 0..24 {
        for x in 0..80 {
            if buffer[(x, y)].bg == selected_bg {
                assert!(super::area_contains(area, x, y));
                assert!(x < 10, "padding at {x},{y} was highlighted");
            }
        }
    }
    state.selection_text = copied.clone();
    let action = terminal_action(copy_event, &state, (80, 24), &mut cache).unwrap();
    assert!(reduce(&mut state, action).contains(&crate::reducer::Effect::CopyToClipboard(copied)));
    let action = terminal_action(
        mouse_event(MouseEventKind::Down(MouseButton::Left), 3, 21),
        &state,
        (80, 24),
        &mut cache,
    )
    .unwrap();
    reduce(&mut state, action);
    assert!(
        state.selection.is_none(),
        "composer does not start transcript selection"
    );
}

#[test]
fn transcript_selection_survives_unrelated_growth_without_following_tail() {
    let mut state = AppState::new();
    state.apply_event(UiEvent::AssistantDelta {
        text: "alpha".into(),
    });
    state.apply_event(UiEvent::AssistantEnded);
    let mut cache = WrapCache::default();
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal
        .draw(|frame| render_frame(frame, &state, caps(), &mut cache))
        .unwrap();
    let area = cache.selection_regions[0].unwrap();
    let row = area.bottom() - 1;
    // The selection region starts at the gutter; prose starts two cells in.
    for event in [
        mouse_event(MouseEventKind::Down(MouseButton::Left), area.x + 2, row),
        mouse_event(MouseEventKind::Drag(MouseButton::Left), area.x + 6, row),
    ] {
        let action = terminal_action(event, &state, (80, 24), &mut cache).unwrap();
        reduce(&mut state, action);
    }
    assert!(state.scroll.is_pinned());
    let mut selected = String::new();
    terminal
        .draw(|frame| {
            render_frame(frame, &state, caps(), &mut cache);
            selected = super::extract_visible_selection(&state, &cache);
        })
        .unwrap();
    assert_eq!(selected, "alpha");
    state.selection_text = selected.clone();
    state.apply_event(UiEvent::UserMessageAdded {
        text: "unrelated message".into(),
    });
    state.apply_event(UiEvent::AssistantDelta {
        text: "unrelated\n".repeat(30),
    });
    terminal
        .draw(|frame| {
            render_frame(frame, &state, caps(), &mut cache);
            selected = super::extract_visible_selection(&state, &cache);
        })
        .unwrap();
    assert_eq!(selected, "alpha");
}

#[test]
fn changed_selected_cells_cannot_silently_retarget_copy() {
    let mut state = AppState::new();
    let area = ratatui::layout::Rect::new(0, 0, 5, 1);
    state.selection = Some(ScreenSelection {
        anchor: ScreenPos::new(0, 0),
        head: ScreenPos::new(4, 0),
    });
    state.selection_area = Some(area);
    let mut cache = WrapCache::default();
    cache.selection_regions[0] = Some(area);
    let mut terminal = Terminal::new(TestBackend::new(5, 1)).unwrap();
    terminal
        .draw(|frame| {
            frame.render_widget(Paragraph::new("alpha"), area);
            assert!(super::validate_painted_selection(frame, &state, &mut cache));
        })
        .unwrap();
    state.selection_text = "alpha".into();
    for text in ["omega", "alpha"] {
        terminal
            .draw(|frame| {
                frame.render_widget(Paragraph::new(text), area);
                assert!(!super::validate_painted_selection(
                    frame, &state, &mut cache
                ));
                assert!(super::extract_visible_selection(&state, &cache).is_empty());
            })
            .unwrap();
    }
    reduce(&mut state, Action::ClearScreenSelection);
    for event in [
        mouse_event(MouseEventKind::Down(MouseButton::Right), 1, 0),
        Event::Key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('c'),
            KeyModifiers::CONTROL,
        )),
    ] {
        assert!(terminal_action(event, &state, (5, 1), &mut cache).is_none());
    }
    assert!(!state.shutdown);
}

#[test]
fn resize_then_copy_in_one_batch_does_not_cancel_or_paste() {
    let mut state = AppState::new();
    let area = ratatui::layout::Rect::new(0, 0, 5, 1);
    let selection = ScreenSelection {
        anchor: ScreenPos::new(0, 0),
        head: ScreenPos::new(4, 0),
    };
    state.selection = Some(selection);
    state.selection_area = Some(area);
    state.selection_text = "alpha".into();
    let mut cache = WrapCache::default();
    let mut buffer = ratatui::buffer::Buffer::empty(area);
    buffer.set_string(0, 0, "alpha", ratatui::style::Style::default());
    cache.painted_selection = Some(crate::selection::capture_selection(
        &buffer, selection, area,
    ));
    let resize = terminal_action(Event::Resize(4, 1), &state, (4, 1), &mut cache).unwrap();
    reduce(&mut state, resize);
    assert!(state.selection.is_none());
    for event in [
        mouse_event(MouseEventKind::Down(MouseButton::Right), 1, 0),
        Event::Key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('c'),
            KeyModifiers::CONTROL,
        )),
    ] {
        assert!(terminal_action(event, &state, (4, 1), &mut cache).is_none());
    }
}

#[test]
fn selection_inside_inspector_excludes_border_and_transcript() {
    let mut state = AppState::new();
    state.apply_event(UiEvent::AssistantDelta {
        text: "TRANSCRIPT ONLY".into(),
    });
    state.activity = None;
    state.inspector.active = Some(crate::inspector::InspectorKind::Activity);
    let mut cache = WrapCache::default();
    let mut terminal = Terminal::new(TestBackend::new(120, 24)).unwrap();
    terminal
        .draw(|frame| render_frame(frame, &state, caps(), &mut cache))
        .unwrap();
    let area = cache.selection_regions[1].unwrap();
    for event in [
        mouse_event(MouseEventKind::Down(MouseButton::Left), area.x, area.y),
        mouse_event(MouseEventKind::Drag(MouseButton::Left), 0, 23),
    ] {
        let action = terminal_action(event, &state, (120, 24), &mut cache).unwrap();
        reduce(&mut state, action);
    }
    let mut copied = String::new();
    terminal
        .draw(|frame| {
            render_frame(frame, &state, caps(), &mut cache);
            copied = super::extract_visible_selection(&state, &cache);
        })
        .unwrap();
    assert!(copied.contains("Cronologia"), "{copied:?}");
    assert!(
        !copied.contains("TRANSCRIPT ONLY") && !copied.contains("scroll") && !copied.contains('│'),
        "{copied:?}"
    );
}

#[test]
fn wheel_still_scrolls_when_mouse_is_captured() {
    let state = AppState::new();
    let mut cache = WrapCache::default();
    let action = terminal_action(
        mouse_event(MouseEventKind::ScrollUp, 0, 0),
        &state,
        (80, 24),
        &mut cache,
    );
    assert!(matches!(
        action,
        Some(Action::WheelScroll {
            intent: ScrollIntent::Up,
            ..
        })
    ));
}

#[test]
fn slash_popup_keeps_a_late_selection_visible_in_a_small_viewport() {
    let mut state = AppState::new();
    state.apply_event(UiEvent::WorkspaceChanged {
        cwd: state.cwd.clone(),
        skill_names: (0..20).map(|index| format!("skill-{index:02}")).collect(),
    });
    state.slash_suggestions = Some(SlashSuggestions {
        query: "skill".into(),
        selected: 15,
    });

    let frame = render_to_string(&state, 32, 10);

    assert!(frame.contains("/skill-15"), "{frame}");
    assert!(!frame.contains("/skill-00"), "{frame}");
}

#[test]
fn slash_skills_with_a_shared_prefix_remain_distinct_at_minimum_size() {
    let mut state = AppState::new();
    state.apply_event(UiEvent::WorkspaceChanged {
        cwd: state.cwd.clone(),
        skill_names: vec!["typescript-symbols".into(), "typescript-refs".into()],
    });
    reduce(&mut state, Action::Paste("/typescript".into()));
    reduce(
        &mut state,
        Action::Key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Down,
            KeyModifiers::NONE,
        )),
    );

    let frame = render_to_string(&state, 40, 8);
    assert!(frame.contains("/typescript-symbols"), "{frame}");
    assert!(frame.contains("→ /typescript-refs"), "{frame}");

    reduce(
        &mut state,
        Action::Key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Tab,
            KeyModifiers::NONE,
        )),
    );
    assert_eq!(state.composer.payload(), "/typescript-refs ");
    assert!(state.slash_suggestions.is_none());
}

fn render_to_string(state: &AppState, width: u16, height: u16) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("terminal");
    terminal
        .draw(|frame| render_frame(frame, state, caps(), &mut WrapCache::default()))
        .expect("draw");
    let buffer = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..buffer.area.height {
        for x in 0..buffer.area.width {
            out.push(buffer[(x, y)].symbol().chars().next().unwrap_or(' '));
        }
        out.push('\n');
    }
    out
}

#[test]
fn migrated_causal_suffix_and_cancel_wait_for_queued_stream_data() {
    let tool_output = UiEvent::ToolOutput {
        batch_id: ToolBatchId("batch-1".into()),
        call_id: ToolCallId("call-1".into()),
        name: "mcp".into(),
        output: "mcp operation outcome is uncertain".into(),
        content_handle: None,
    };
    let tool_ended = UiEvent::ToolEnded {
        batch_id: ToolBatchId("batch-1".into()),
        call_id: ToolCallId("call-1".into()),
        name: "read".into(),
        success: false,
        duration_ms: 1,
    };
    assert!(control_requires_data_barrier(&[tool_output]));
    assert!(control_requires_data_barrier(&[tool_ended]));
    assert!(control_requires_data_barrier(&[UiEvent::RunCancelled {
        run_id: 1,
    }]));
    assert!(!control_requires_data_barrier(&[
        UiEvent::AuthStateChanged {
            provider: None,
            authenticated: false,
        },
    ]));
    let mut visible_stream = super::VisibleStreamState {
        thinking: true,
        assistant: true,
    };
    update_visible_stream_state(
        &UiEvent::RunStarted {
            run_id: 2,
            max_mutating_tool_calls: 1,
            max_read_tool_calls: 1,
            max_turns: 1,
        },
        &mut visible_stream,
    );
    assert!(!visible_stream.thinking && !visible_stream.assistant);
}

#[test]
fn approval_decision_is_blocked_when_resize_hides_the_card() {
    let mut state = AppState::new();
    state.apply_event(UiEvent::ApprovalRequired {
        request_id: crate::api::InteractionRequestId("approval-1".into()),
        summary: "uma solicitação que precisa ser lida".into(),
        persisted: false,
    });
    // Simulate a previously readable frame followed by a resize and Y in
    // the same input batch.  terminal_action must revalidate geometry
    // before allowing the reducer to see a decision key.
    state.approval_content_accessible = true;
    let mut cache = WrapCache::default();
    let action = terminal_action(
        Event::Key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('y'),
            crossterm::event::KeyModifiers::NONE,
        )),
        &state,
        (20, 3),
        &mut cache,
    )
    .expect("inaccessible approval still yields a reducer action");
    assert!(matches!(
        action,
        Action::SetApprovalContentAccessible(false)
    ));
    reduce(&mut state, action);
    assert!(!state.approval_content_accessible);
    assert_eq!(
        super::question_composer_hint(&state),
        Some("aprovação · amplie o terminal para ler")
    );
}

#[test]
fn approval_overlay_metrics_memoizes_and_invalidates_on_change() {
    let mut state = AppState::new();
    state.apply_event(UiEvent::ApprovalRequired {
        request_id: crate::api::InteractionRequestId("approval-memo".into()),
        summary: "rm -rf build".into(),
        persisted: false,
    });
    let mut cache = WrapCache::default();
    let first = super::approval_overlay_metrics(&state, (80, 24), &mut cache)
        .expect("metrics at 80x24");
    assert!(cache.approval_metrics_memo.is_some());
    let cached = super::approval_overlay_metrics(&state, (80, 24), &mut cache)
        .expect("cached metrics at 80x24");
    assert_eq!(first, cached);

    let resized = super::approval_overlay_metrics(&state, (40, 10), &mut cache)
        .expect("metrics at 40x10");
    assert_ne!(first.0, resized.0);

    let mut state2 = AppState::new();
    state2.apply_event(UiEvent::ApprovalRequired {
        request_id: crate::api::InteractionRequestId("approval-memo-2".into()),
        summary: "long approval summary word ".repeat(12),
        persisted: false,
    });
    let changed = super::approval_overlay_metrics(&state2, (80, 24), &mut cache)
        .expect("metrics for new approval");
    assert!(changed.1 > first.1);
}

#[test]
fn streaming_narration_recolors_in_place_and_reserves_caret_cell() {
    let mut state = AppState::new();
    state.apply_event(UiEvent::RunStarted {
        run_id: 1,
        max_turns: 10,
        max_read_tool_calls: 10,
        max_mutating_tool_calls: 10,
    });
    state.apply_event(UiEvent::AssistantDelta {
        text: "Pensando no plano".into(),
    });
    state.apply_event(UiEvent::ToolStarted {
        batch_id: crate::api::ToolBatchId("b1".into()),
        call_id: crate::api::ToolCallId("c1".into()),
        name: "read".into(),
        arguments_summary: "README.md".into(),
    });
    let capabilities = Capabilities {
        color_depth: ColorDepth::TrueColor,
        mouse: false,
        clipboard: false,
        images: false,
        reduced_motion: false,
    };
    let palette = Palette::of(capabilities);
    let mut cache = WrapCache::default();
    let backend = ratatui::backend::TestBackend::new(60, 16);
    let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
    terminal
        .draw(|frame| {
            super::render_frame(frame, &state, capabilities, &mut cache);
        })
        .expect("draw");
    let buffer = terminal.backend().buffer();
    let row = (0..16)
        .find(|&y| {
            (0..60)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .contains("Pensando no plano")
        })
        .expect("narration row rendered");
    let text_x = (0..60)
        .find(|&x| buffer[(x, row)].symbol() == "P")
        .expect("P column");
    assert_eq!(Some(buffer[(text_x, row)].fg), palette.secondary.fg);

    // Caret reservation test on a streaming assistant block at the end of the transcript.
    let mut stream_state = AppState::new();
    stream_state.apply_event(UiEvent::RunStarted {
        run_id: 2,
        max_turns: 10,
        max_read_tool_calls: 10,
        max_mutating_tool_calls: 10,
    });
    stream_state.apply_event(UiEvent::AssistantDelta {
        text: "ola".into(),
    });
    let mut stream_cache = WrapCache::default();
    terminal
        .draw(|frame| {
            super::render_frame(frame, &stream_state, capabilities, &mut stream_cache);
        })
        .expect("draw streaming");
    let stream_buf = terminal.backend().buffer();
    let s_row = (0..16)
        .find(|&y| {
            (0..60)
                .map(|x| stream_buf[(x, y)].symbol())
                .collect::<String>()
                .contains("ola")
        })
        .expect("streaming row rendered");
    let a_x = (0..60)
        .find(|&x| stream_buf[(x, s_row)].symbol() == "a")
        .expect("a column");
    let caret_cell = &stream_buf[(a_x + 1, s_row)];
    assert_eq!(caret_cell.symbol(), "\u{258f}");
}

#[test]
fn toasts_keep_one_principal_row_and_expose_history() {
    let mut state = AppState::new();
    state.apply_event(UiEvent::UserMessageAdded {
        text: "prompt".into(),
    });
    state.push_notification("first notice".into());
    state.push_notification("second notice".into());
    let frame = render_to_string(&state, 80, 24);
    assert!(
        frame.contains("second notice") && frame.contains("+1 histórico"),
        "latest toast should expose bounded history:\n{frame}"
    );
    assert!(
        !frame.contains("first notice"),
        "history is inspector-only:\n{frame}"
    );
    assert_eq!(toast_row_count(&state, 24), 1);
}

#[test]
fn toast_deadline_tracks_highlight_then_expiry_and_skips_hidden_rows() {
    let mut state = AppState::new();
    state.push_notification("notice".into());
    let count = toast_row_count(&state, 24);
    assert_eq!(count, 1);
    // The highlight settles in steps; each one is a deadline of its own.
    for (now, next) in [
        (0, super::SETTLE_STEP_MS),
        (super::SETTLE_STEP_MS - 1, super::SETTLE_STEP_MS),
        (super::SETTLE_STEP_MS, 2 * super::SETTLE_STEP_MS),
        (2 * super::SETTLE_STEP_MS, 3 * super::SETTLE_STEP_MS),
        (4 * super::SETTLE_STEP_MS, super::INFO_TOAST_HIGHLIGHT_MS),
    ] {
        assert_eq!(
            super::next_toast_visual_deadline_ms(&state, now, count, true),
            Some(next),
            "now={now}"
        );
    }
    assert_eq!(
        super::next_toast_visual_deadline_ms(&state, super::INFO_TOAST_HIGHLIGHT_MS, count, true,),
        Some(crate::app::INFO_TOAST_TTL_MS)
    );
    assert_eq!(
        super::next_toast_visual_deadline_ms(&state, 0, count, false),
        Some(crate::app::INFO_TOAST_TTL_MS)
    );

    state.mcp_overlay = Some(McpOverlay::default());
    let hidden_count = toast_row_count(&state, 24);
    assert_eq!(hidden_count, 0);
    assert_eq!(
        super::next_toast_visual_deadline_ms(&state, 0, hidden_count, true),
        None
    );
}

#[test]
fn toast_settles_in_color_steps_and_reduced_motion_is_stable() {
    let mut state = AppState::new();
    state.push_notification("notice".into());
    let render = |state: &AppState, capabilities| {
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
        terminal
            .draw(|frame| {
                super::render_frame(frame, state, capabilities, &mut WrapCache::default())
            })
            .expect("draw");
        terminal.backend().buffer().clone()
    };
    let notice_style = |buffer: &ratatui::buffer::Buffer| {
        for y in 0..buffer.area.height {
            let row = (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>();
            if let Some(x) = row.find("notice") {
                let cell = &buffer[(x as u16, y)];
                return (cell.fg, cell.modifier);
            }
        }
        panic!("notice cell")
    };
    let resting = Palette::of(caps()).muted.fg.expect("muted fg");
    let lifted = |step: usize| {
        crate::theme::lift_color(resting, ColorDepth::TrueColor, super::SETTLE_LIFT[step])
            .expect("rgb fg")
    };
    let brightness = |color: Color| match color {
        Color::Rgb(r, g, b) => u32::from(r) + u32::from(g) + u32::from(b),
        other => panic!("{other:?}"),
    };

    // One step per motion frame; weight never changes at truecolor.
    for (now, step) in [
        (0, 0),
        (49, 0),
        (50, 1),
        (99, 1),
        (100, 2),
        (149, 2),
        (150, 3),
        (199, 3),
        (200, 4),
        (249, 4),
    ] {
        state.clock.elapsed_ms = now;
        let (fg, modifier) = notice_style(&render(&state, caps()));
        assert_eq!(fg, lifted(step), "now={now}");
        assert!(!modifier.contains(Modifier::BOLD), "now={now}");
    }
    assert!(brightness(lifted(0)) > brightness(lifted(1)));
    assert!(brightness(lifted(1)) > brightness(lifted(2)));
    assert!(brightness(lifted(2)) > brightness(resting));

    state.clock.elapsed_ms = super::INFO_TOAST_HIGHLIGHT_MS;
    let stable = render(&state, caps());
    assert_eq!(
        notice_style(&stable),
        (resting, Modifier::empty()),
        "back to the resting style, exactly"
    );
    state.clock.elapsed_ms += 1_000;
    assert_eq!(stable, render(&state, caps()));

    let reduced = Capabilities {
        reduced_motion: true,
        ..caps()
    };
    state.clock.elapsed_ms = 0;
    let reduced_initial = render(&state, reduced);
    assert_eq!(notice_style(&reduced_initial), (resting, Modifier::empty()));
    state.clock.elapsed_ms = super::INFO_TOAST_HIGHLIGHT_MS - 1;
    assert_eq!(reduced_initial, render(&state, reduced));

    // Depths without shades keep the weight flip.
    let ansi16 = Capabilities {
        color_depth: ColorDepth::Ansi16,
        ..caps()
    };
    state.clock.elapsed_ms = 0;
    assert!(notice_style(&render(&state, ansi16))
        .1
        .contains(Modifier::BOLD));
    state.clock.elapsed_ms = super::INFO_TOAST_HIGHLIGHT_MS;
    assert!(!notice_style(&render(&state, ansi16))
        .1
        .contains(Modifier::BOLD));
}

fn mcp_server_view(
    name: &str,
    target: &str,
    status: McpStatusView,
    error: Option<&str>,
) -> McpServerView {
    McpServerView {
        name: name.into(),
        transport: "stdio",
        target: target.into(),
        status,
        tools: None,
        error: error.map(str::to_owned),
        ..Default::default()
    }
}

#[test]
fn mcp_overlay_keeps_error_and_hints_on_their_own_rows() {
    let mut state = AppState::new();
    state.authenticated = true;
    state.mcp_overlay = Some(McpOverlay {
        selected: 1,
        ..McpOverlay::default()
    });
    state.mcp_servers = vec![
        mcp_server_view(
            "burp-hunt",
            r"C:\Users\User\AppData\Local\Programs\Python\Python312\python.exe -B proxy.py",
            McpStatusView::Disconnected,
            None,
        ),
        mcp_server_view(
            "chrome-devtools",
            "npx -y chrome-devtools-mcp@latest",
            McpStatusView::Failed,
            Some("%1 não é um aplicativo Win32 válido. (os error 193)"),
        ),
    ];
    let frame = render_to_string(&state, 80, 24);
    assert!(
        frame.contains("chrome-devtools") && frame.contains("Enter test"),
        "{frame}"
    );
    assert!(
        frame.contains("os error 193") && frame.contains("python.exe"),
        "target and error must remain readable:\n{frame}"
    );
    assert!(
        !frame.contains("npx -y chrome-devtools-mcp@latest %1") && !frame.contains("Entertest"),
        "error and hints must not be jammed onto one truncated row:\n{frame}"
    );
}

#[test]
fn mcp_overlay_marks_untrusted_project_servers_with_the_trust_hint() {
    let mut state = AppState::new();
    state.authenticated = true;
    state.mcp_overlay = Some(McpOverlay::default());
    state.mcp_servers = vec![mcp_server_view(
        "proj-tools",
        "node server.js",
        McpStatusView::Untrusted,
        None,
    )];
    let frame = render_to_string(&state, 80, 24);
    assert!(
        frame.contains("proj-tools") && frame.contains("projeto sem confiança"),
        "{frame}"
    );
    let flat = frame.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(flat.contains("/mcp trust"), "{frame}");
}

#[test]
fn mcp_overlay_marks_servers_that_need_sign_in_with_the_login_hint() {
    let mut state = AppState::new();
    state.authenticated = true;
    state.mcp_overlay = Some(McpOverlay::default());
    state.mcp_servers = vec![mcp_server_view(
        "notion",
        "https://mcp.notion.example/mcp",
        McpStatusView::NeedsAuth,
        None,
    )];
    let frame = render_to_string(&state, 80, 24);
    assert!(
        frame.contains("notion") && frame.contains("requer login"),
        "{frame}"
    );
    assert!(frame.contains("/mcp login"), "{frame}");
}

#[test]
fn mcp_overlay_hides_status_toast() {
    let mut state = AppState::new();
    state.authenticated = true;
    state
        .notifications
        .push("mcp chrome-devtools: %1 não é um aplicativo Win32 válido. (os error 193)".into());
    state.mcp_overlay = Some(McpOverlay::default());
    state.mcp_servers = vec![mcp_server_view(
        "chrome-devtools",
        "npx -y chrome-devtools-mcp@latest",
        McpStatusView::Failed,
        Some("%1 não é um aplicativo Win32 válido. (os error 193)"),
    )];
    let frame = render_to_string(&state, 80, 24);
    assert!(
        !frame.contains("mcp chrome-devtools:"),
        "toast must not sit on the overlay:\n{frame}"
    );
    assert_eq!(toast_row_count(&state, 24), 0);
}

#[test]
fn wide_activity_rail_includes_turn_and_this_turn_tool_budgets() {
    let mut state = AppState::new();
    state.apply_event(UiEvent::run_started_with_budget(1, 32, 96, 128));
    state.apply_event(UiEvent::UsageEstimateForRun {
        run_id: 1,
        request_id: 1,
        context_tokens: 100,
        context_window_tokens: 128_000,
    });
    let wide = render_to_string(&state, 80, 24);
    assert!(!wide.contains("turnos 1/128"), "{wide}");
    assert!(!wide.contains("leituras 0/96"), "{wide}");
    assert!(!wide.contains("edições 0/32"), "{wide}");
    assert!(wide.contains("Esc parar"), "{wide}");
    state.turns_used = 103;
    state.tools_used_read = 77;
    state.tools_used_mutating = 2;
    let counters = render_to_string(&state, 80, 24);
    assert!(counters.contains("turnos 103/128"), "{counters}");
    assert!(counters.contains("leituras 77/96"), "{counters}");
    assert!(!counters.contains("edições 2/32"), "{counters}");
    assert!(
        counters.contains("Esc"),
        "the stop control wins over the counters: {counters}"
    );
    let narrow = render_to_string(&state, 71, 24);
    assert!(!narrow.contains("turn 103/128"), "{narrow}");
}

#[test]
fn footer_model_keeps_identity_and_effort_with_cell_safe_elision() {
    let mut state = AppState::new();
    state.authenticated = true;
    state.model = "model-宇宙-with-a-very-long-provider-qualified-name".into();
    for width in [38, 58, 78, 118] {
        let label = crate::view_model::model_metadata(&state, width as usize - 2);
        assert!(label.contains("model-"), "{width}: {label}");
        assert!(
            label.contains("(high)"),
            "effort stays beside the model: {width}: {label}"
        );
        assert!(
            !label.contains("Auto") || width < 78,
            "metadata leaves mode to its own footer row: {width}: {label}"
        );
        assert!(unicode_width::UnicodeWidthStr::width(label.as_str()) <= width as usize - 2);
        assert_eq!(label.contains('…'), width < 78, "{width}: {label}");
    }
    state.authenticated = false;
    assert!(super::composer_label(&state, 38, 1).is_empty());
    assert!(crate::view_model::model_metadata(&state, 38).is_empty());
}

#[test]
fn footer_values_are_accented_while_shortcut_descriptions_stay_muted() {
    let mut state = AppState::new();
    state.authenticated = true;
    let palette = super::Palette::of(caps());
    let line = footer_line(
        0,
        2,
        "Auto · GPT-5.6 Sol (high) · ctx ~7%",
        &state,
        true,
        caps(),
        &palette,
    );
    assert_eq!(line.spans[0].style, palette.secondary);
    assert_eq!(line.spans[1].style, palette.muted);
    assert_eq!(line.spans[2].style, palette.secondary);
    assert_eq!(line.spans[3].style, palette.muted);
    assert_eq!(line.spans[4].style, palette.muted);
}

#[test]
fn footer_highlights_hidden_phase_and_unread_value_without_highlighting_controls() {
    let mut state = AppState::new();
    state.working = true;
    state.scroll.mode = crate::app::FollowMode::Top;
    state.scroll.unseen = 4;
    let palette = super::Palette::of(caps());
    let line = footer_line(
        1,
        2,
        "Thinking · Esc stop · 4 new · End latest",
        &state,
        false,
        caps(),
        &palette,
    );
    assert_eq!(line.spans[0].style, palette.secondary);
    assert_eq!(line.spans[2].style, palette.muted);
    assert_eq!(line.spans[4].style, palette.warning);
    assert_eq!(line.spans[6].style, palette.muted);

    let visible_controls = footer_line(
        0,
        1,
        "Esc stop · Ctrl+C cancel",
        &state,
        true,
        caps(),
        &palette,
    );
    assert!(visible_controls
        .spans
        .iter()
        .all(|span| span.style == palette.muted));
}

#[test]
fn activity_inspector_ages_advance_on_status_ticks() {
    let mut state = AppState::new();
    state.apply_event(UiEvent::run_started(1));
    state.apply_event(UiEvent::AssistantDelta {
        text: "observed".into(),
    });
    state.inspector.active = Some(crate::inspector::InspectorKind::Activity);
    assert!(super::status_clock_visible(&state, 0));
    let mut cache = WrapCache::default();
    let mut terminal = Terminal::new(TestBackend::new(144, 32)).unwrap();
    terminal
        .draw(|frame| render_frame(frame, &state, caps(), &mut cache))
        .unwrap();
    reduce(
        &mut state,
        Action::StatusTick(FrameClock {
            frame: 24,
            elapsed_ms: 2_000,
        }),
    );
    terminal
        .draw(|frame| render_frame(frame, &state, caps(), &mut cache))
        .unwrap();
    let buffer = terminal.backend().buffer();
    let text = (0..32)
        .map(|y| {
            (0..144)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("há 2.0s"), "{text}");
    state.palette_query = Some(String::new());
    // Non-destructive palette keeps the live status clock ticking above it.
    assert!(super::status_clock_visible(&state, 0));
    state.palette_query = None;
    state.job_exit_confirm = Some(crate::api::UiCommand::Shutdown);
    assert!(!super::status_clock_visible(&state, 0));
    state.job_exit_confirm = None;
    state.working = false;
    assert!(!super::status_clock_visible(&state, 0));
}

#[test]
fn motion_and_status_clock_pause_only_behind_a_blocking_modal() {
    let mut cache = WrapCache::default();
    let mut working = AppState::new();
    working.authenticated = true;
    working.apply_event(UiEvent::run_started(1));
    assert!(super::motion_needed(&working, caps(), &mut cache));

    type Surface = fn(&mut AppState);
    let non_blocking: [(&str, Surface); 5] = [
        ("slash popup", |state| {
            state.slash_suggestions = Some(SlashSuggestions {
                query: String::new(),
                selected: 0,
            });
        }),
        ("search", |state| {
            state.search = Some(crate::inspector::SearchState {
                query: String::new(),
                selected: 0,
                filter: crate::inspector::SearchFilter::All,
            });
        }),
        ("todo focus", |state| state.todo_focused = true),
        ("activity inspector", |state| {
            state.inspector.active = Some(crate::inspector::InspectorKind::Activity);
        }),
        ("diagnostics inspector", |state| {
            state.inspector.active = Some(crate::inspector::InspectorKind::Diagnostics);
        }),
    ];
    for (name, open) in non_blocking {
        let mut state = working.clone();
        open(&mut state);
        assert!(
            super::motion_needed(&state, caps(), &mut cache),
            "{name} must not freeze motion"
        );
        assert!(
            super::status_clock_visible(&state, 1),
            "{name} must not freeze the status clock"
        );
    }

    let mut modal = working.clone();
    modal.palette_query = Some(String::new());
    assert!(super::blocking_modal_open(&modal));
    // Non-destructive picker/palette sheets keep the live transcript ticking.
    assert!(super::motion_needed(&modal, caps(), &mut cache));
    assert!(super::status_clock_visible(&modal, 1));
    modal.job_exit_confirm = Some(crate::api::UiCommand::Shutdown);
    assert!(!super::motion_needed(&modal, caps(), &mut cache));
    assert!(!super::status_clock_visible(&modal, 1));
    // Keyboard/mouse capture is untouched by the motion split.
    let mut popup = working;
    popup.slash_suggestions = Some(SlashSuggestions {
        query: String::new(),
        selected: 0,
    });
    assert!(super::navigation_captured(&popup));
    assert!(super::mouse_navigation_captured(&popup));
}

#[test]
fn motion_follows_visible_animation_not_the_activity_rail_row() {
    let mut state = AppState::new();
    state.authenticated = true;
    state.apply_event(UiEvent::run_started(1));
    state.apply_event(UiEvent::UserMessageAdded {
        text: "pedido".into(),
    });
    state.apply_event(UiEvent::ThinkingStarted);
    state.apply_event(UiEvent::ThinkingDelta {
        text: "Inspect the current state".into(),
    });
    // An open todo dock outranks the rail when height runs out (layout.rs).
    state.todo_dock_open = true;
    state.todo_items = ["a", "b", "c"]
        .map(|title| TodoItemView {
            reason: None,
            id: None,
            title: title.into(),
            status: TodoItemStatus::Pending,
        })
        .to_vec();
    let mut cache = WrapCache::default();
    let (width, short) = (80, 8);
    let regions = super::plan_regions(&state, width, short, &mut cache);
    assert!(regions.scrollback.height > 0);
    assert!(super::motion_on_screen(
        &state,
        caps(),
        &mut cache,
        &regions
    ));

    // The visible streaming header owns the shimmer, so the frame changes
    // with the motion clock even without a rail row.
    let render = |state: &AppState| {
        let mut terminal = Terminal::new(TestBackend::new(width, short)).unwrap();
        terminal
            .draw(|frame| render_frame(frame, state, caps(), &mut WrapCache::default()))
            .unwrap();
        terminal.backend().buffer().clone()
    };
    let first = render(&state);
    state.clock.frame = 6;
    assert_ne!(first, render(&state), "header sweep must advance");

    // A floating inspector (narrow terminal) covers the transcript; the
    // footer's activity spinner stays visible beside it.
    state.inspector.active = Some(crate::inspector::InspectorKind::Diagnostics);
    assert!(super::motion_on_screen(
        &state,
        caps(),
        &mut cache,
        &regions
    ));
    // A docked inspector leaves the transcript on screen.
    let wide = super::plan_regions(&state, 144, short, &mut cache);
    assert!(super::motion_on_screen(&state, caps(), &mut cache, &wide));

    // Not working and nothing streaming: no hidden-rail motion.
    state.inspector.active = None;
    state.apply_event(UiEvent::RunCompleted { run_id: 1 });
    let idle = super::plan_regions(&state, width, short, &mut cache);
    assert!(!super::motion_on_screen(&state, caps(), &mut cache, &idle));
}

#[test]
fn microtransition_settles_in_steps_expires_at_249ms_and_reduced_motion_is_immediate() {
    let mut state = AppState::new();
    state.authenticated = true;
    state.confirmed_setting = Some((ConfirmedSetting::Mode, 0));
    let palette = super::Palette::of(caps());
    let resting = palette.secondary;
    let lifted = |step: usize| {
        resting.fg(crate::theme::lift_color(
            resting.fg.expect("fg"),
            ColorDepth::TrueColor,
            super::SETTLE_LIFT[step],
        )
        .expect("rgb"))
    };

    // The loop is woken at every step boundary the function reports, and the
    // style at that instant is the next step; the last boundary lands exactly
    // on the resting style.
    let mut now = 0;
    let mut steps = Vec::new();
    while let Some(next) = transition_deadline(&state, now, caps()) {
        state.clock.elapsed_ms = now;
        steps.push((
            now,
            super::footer_segment_style("Auto", false, false, &state, caps(), &palette),
        ));
        assert!(next > now, "the deadline must move forward");
        now = next;
    }
    assert_eq!(
        steps,
        vec![
            (0, lifted(0)),
            (50, lifted(1)),
            (100, lifted(2)),
            (150, lifted(3)),
            (200, lifted(4)),
        ]
    );
    assert_eq!(now, super::INFO_TOAST_HIGHLIGHT_MS);
    state.clock.elapsed_ms = now;
    assert_eq!(
        super::footer_segment_style("Auto", false, false, &state, caps(), &palette),
        resting,
        "expired style is exactly the resting one"
    );
    assert_eq!(transition_deadline(&state, now, caps()), None);

    let reduced = Capabilities {
        reduced_motion: true,
        ..caps()
    };
    state.clock.elapsed_ms = 0;
    assert_eq!(
        super::footer_segment_style("Auto", false, false, &state, reduced, &palette),
        resting
    );
    assert_eq!(transition_deadline(&state, 0, reduced), None);

    // Depths without shades keep the weight flip for the same window.
    let ansi16 = Capabilities {
        color_depth: ColorDepth::Ansi16,
        ..caps()
    };
    let ansi_palette = super::Palette::of(ansi16);
    for (now, bold) in [(0, true), (166, true), (250, false)] {
        state.clock.elapsed_ms = now;
        let style =
            super::footer_segment_style("Auto", false, false, &state, ansi16, &ansi_palette);
        assert_eq!(
            style.add_modifier.contains(Modifier::BOLD),
            bold,
            "now={now}"
        );
        assert_eq!(style.fg, ansi_palette.secondary.fg);
    }
}

#[test]
fn palette_focus_flash_expires_once_and_reduced_motion_keeps_the_stable_row() {
    let mut state = AppState::new();
    state.palette_query = Some("mo".into());
    state.menu_focus_at_ms = Some(0);
    let selected_bg = |state: &AppState, capabilities: Capabilities| {
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
        terminal
            .draw(|frame| render_frame(frame, state, capabilities, &mut WrapCache::default()))
            .expect("draw");
        let buffer = terminal.backend().buffer();
        // Row 0 is the panel's own header, which starts the same way.
        let (x, y) = (1..buffer.area.height)
            .flat_map(|y| (0..buffer.area.width).map(move |x| (x, y)))
            .find(|&(x, y)| {
                buffer[(x, y)].symbol() == "→"
                    && buffer[(x + 1, y)].symbol() == " "
                    && buffer[(x + 2, y)].symbol() == "/"
            })
            .expect("selected row marker");
        (buffer[(x, y)].bg, buffer[(x, y)].fg)
    };
    assert_eq!(transition_deadline(&state, 0, caps()), Some(50));
    assert_eq!(transition_deadline(&state, 50, caps()), Some(100));
    assert_eq!(
        transition_deadline(&state, 100, caps()),
        Some(super::MENU_FOCUS_FLASH_MS)
    );
    // OLED sheet uses `#0B0C0F` surface with `#141A22` active row wash and sparking accent arrow.
    let (bg, fg) = selected_bg(&state, caps());
    assert_eq!(bg, Color::Rgb(0x14, 0x1A, 0x22));
    let resting_fg = Palette::of(caps()).accent.fg.expect("accent fg");
    let luma = |c: Color| match c {
        Color::Rgb(r, g, b) => 2126 * u32::from(r) + 7152 * u32::from(g) + 722 * u32::from(b),
        other => panic!("expected Rgb, got {other:?}"),
    };
    assert!(
        luma(fg) > luma(resting_fg),
        "expected sparked focus arrow above resting accent"
    );
    state.clock.elapsed_ms = super::MENU_FOCUS_FLASH_MS;
    assert_eq!(
        transition_deadline(&state, state.clock.elapsed_ms, caps()),
        None
    );
    let (settled_bg, settled_fg) = selected_bg(&state, caps());
    assert_eq!(settled_bg, Color::Rgb(0x14, 0x1A, 0x22));
    assert_eq!(settled_fg, resting_fg);
    let reduced = Capabilities {
        reduced_motion: true,
        ..caps()
    };
    state.clock.elapsed_ms = 0;
    assert_eq!(transition_deadline(&state, 0, reduced), None);
    let (reduced_bg, reduced_fg) = selected_bg(&state, reduced);
    assert_eq!(reduced_bg, Color::Rgb(0x14, 0x1A, 0x22));
    assert_eq!(reduced_fg, resting_fg);
}

#[test]
fn a_settling_tool_row_is_woken_only_inside_the_hold_window_and_never_when_reduced() {
    let mut state = AppState::new();
    state.apply_event(UiEvent::ToolStarted {
        batch_id: ToolBatchId("b".into()),
        call_id: ToolCallId("c".into()),
        name: "read".into(),
        arguments_summary: "path=a.rs".into(),
    });
    state.clock.elapsed_ms = 1_000;
    state.apply_event(UiEvent::ToolEnded {
        batch_id: ToolBatchId("b".into()),
        call_id: ToolCallId("c".into()),
        name: "read".into(),
        success: true,
        duration_ms: 1_000,
    });
    let block = state.blocks()[0].clone();
    let level = |elapsed: u64, capabilities: Capabilities| {
        super::tool_settle_level(&block, 1_000 + elapsed, capabilities)
    };
    // The curve is the window of the hold: starts at the top, only ever goes
    // down, lands on rest exactly when the row joins its group.
    let curve: Vec<u8> = [0, 40, 83, 120, 166, 200, 248]
        .into_iter()
        .map(|elapsed| level(elapsed, caps()))
        .collect();
    assert_eq!(curve[0], super::TOOL_SETTLE_LEVELS);
    assert!(curve.windows(2).all(|pair| pair[0] >= pair[1]), "{curve:?}");
    assert!(curve.iter().all(|level| *level >= 1), "{curve:?}");
    assert_eq!(level(crate::block::TOOL_SETTLE_MS, caps()), 0);
    let reduced = Capabilities {
        reduced_motion: true,
        ..caps()
    };
    assert_eq!(level(0, reduced), 0);
    // The loop is woken at the boundaries of that window, then left alone:
    // no timer runs once the row is at rest, and none runs when reduced.
    let mut now = 1_000;
    let mut wakes = 0;
    while let Some(next) = transition_deadline(&state, now, caps()) {
        assert!(next > now && next <= 1_000 + crate::block::TOOL_SETTLE_MS);
        now = next;
        wakes += 1;
    }
    assert_eq!(wakes, 5);
    assert_eq!(transition_deadline(&state, 1_000, reduced), None);
}

#[test]
fn idle_completed_block_keeps_frame_emphasis_when_spinner_is_suppressed() {
    let mut state = AppState::new();
    state.authenticated = true;
    state.apply_event(UiEvent::UserMessageAdded {
        text: "mensagem aceita".into(),
    });
    // One cache across every frame: the block memo must follow the step.
    let mut cache = WrapCache::default();
    let user_marker = |state: &AppState, capabilities: Capabilities, cache: &mut WrapCache| {
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
        terminal
            .draw(|frame| super::render_frame(frame, state, capabilities, cache))
            .expect("draw");
        let buffer = terminal.backend().buffer();
        for row in 0..buffer.area.height {
            for column in 0..buffer.area.width {
                if matches!(buffer[(column, row)].symbol(), "❯" | ">") {
                    return (buffer[(column, row)].fg, buffer[(column, row)].modifier);
                }
            }
        }
        panic!("user marker");
    };
    let resting = Palette::of(caps()).accent_bold.fg.expect("accent fg");

    for (now, step) in [(0, 0), (50, 1), (100, 2), (150, 3), (200, 4)] {
        state.clock.elapsed_ms = now;
        let (fg, modifier) = user_marker(&state, caps(), &mut cache);
        let expected =
            crate::theme::lift_color(resting, ColorDepth::TrueColor, super::SETTLE_LIFT[step])
                .expect("rgb");
        assert_eq!(fg, expected, "now={now}");
        assert!(modifier.contains(Modifier::BOLD), "now={now}");
    }
    state.clock.elapsed_ms = super::INFO_TOAST_HIGHLIGHT_MS;
    assert_eq!(
        user_marker(&state, caps(), &mut cache),
        (resting, Modifier::BOLD),
        "settled marker is the resting one"
    );

    // Reduced motion never emphasizes; Ansi16 keeps the weight.
    state.clock.elapsed_ms = 0;
    let reduced = Capabilities {
        reduced_motion: true,
        ..caps()
    };
    assert_eq!(
        user_marker(&state, reduced, &mut WrapCache::default()),
        (resting, Modifier::BOLD)
    );
    let ansi16 = Capabilities {
        color_depth: ColorDepth::Ansi16,
        ..caps()
    };
    assert!(user_marker(&state, ansi16, &mut WrapCache::default())
        .1
        .contains(Modifier::BOLD));
    state.clock.elapsed_ms = super::INFO_TOAST_HIGHLIGHT_MS;
    assert!(user_marker(&state, ansi16, &mut WrapCache::default())
        .1
        .contains(Modifier::BOLD));
}

#[test]
fn todo_active_marker_is_stable_when_the_primary_indicator_animates() {
    let mut state = AppState::new();
    state.authenticated = true;
    state.working = true;
    state.todo_dock_open = true;
    state.todo_items = vec![TodoItemView {
        reason: None,
        id: None,
        title: "inspect state".into(),
        status: TodoItemStatus::InProgress,
    }];

    let render = |state: &AppState| {
        let mut terminal = Terminal::new(TestBackend::new(100, 24)).expect("terminal");
        terminal
            .draw(|frame| super::render_frame(frame, state, caps(), &mut WrapCache::default()))
            .expect("draw");
        terminal.backend().buffer().clone()
    };
    let first = render(&state);
    state.clock.frame = 2;
    let second = render(&state);

    let todo_marker = |buffer: &ratatui::buffer::Buffer| {
        let row = (0..buffer.area.height)
            .find(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, *y)].symbol())
                    .collect::<String>()
                    .contains("inspect state")
            })
            .expect("TODO row");
        let marker_x = (0..buffer.area.width)
            .find(|x| matches!(buffer[(*x, row)].symbol(), "◌" | "~"))
            .expect("TODO active marker");
        buffer[(marker_x, row)].symbol().to_owned()
    };
    assert_eq!(todo_marker(&first), todo_marker(&second));
    assert_ne!(
        first, second,
        "the activity rail/thinking indicator should remain the animated owner"
    );
}

#[test]
fn todo_dock_prioritizes_actionable_items_and_neutralizes_cancelled() {
    let mut state = AppState::new();
    state.authenticated = true;
    state.todo_dock_open = true;
    state.todo_items = vec![
        TodoItemView {
            reason: None,
            id: None,
            title: "old completed".into(),
            status: TodoItemStatus::Completed,
        },
        TodoItemView {
            reason: None,
            id: None,
            title: "still pending".into(),
            status: TodoItemStatus::Pending,
        },
        TodoItemView {
            reason: None,
            id: None,
            title: "blocked dependency".into(),
            status: TodoItemStatus::Blocked,
        },
        TodoItemView {
            reason: None,
            id: None,
            title: "cancelled branch".into(),
            status: TodoItemStatus::Cancelled,
        },
    ];
    let frame = render_to_string(&state, 100, 24);
    let blocked = frame.find("blocked dependency").expect("blocked row");
    let pending = frame.find("still pending").expect("pending row");
    let cancelled = frame.find("cancelled branch").expect("cancelled row");
    let completed = frame.find("old completed").expect("completed row");
    assert!(blocked < pending && pending < cancelled && cancelled < completed);
    let cancelled_row = frame
        .lines()
        .find(|line| line.contains("cancelled branch"))
        .expect("cancelled line");
    assert!(!cancelled_row.contains('x') && !cancelled_row.contains('✕'));
}

#[test]
fn thinking_pulse_moves_to_visible_header_and_freezes_with_motion_disabled() {
    use ratatui::backend::TestBackend;
    let mut state = AppState::new();
    state.authenticated = true;
    state.apply_event(UiEvent::run_started(1));
    state.apply_event(UiEvent::UserMessageAdded {
        text: "history\n".repeat(80),
    });
    state.apply_event(UiEvent::ThinkingStarted);
    state.apply_event(UiEvent::ThinkingDelta {
        text: "Inspect the current state".into(),
    });
    let render = |state: &AppState, capabilities| {
        let mut terminal = ratatui::Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| {
                super::render_frame(frame, state, capabilities, &mut WrapCache::default())
            })
            .unwrap();
        terminal.backend().buffer().clone()
    };
    for at_top in [false, true] {
        if at_top {
            state.scroll.mode = crate::app::FollowMode::Top;
        }
        state.clock.frame = 0;
        let first = render(&state, caps());
        state.clock.frame = 6;
        let next = render(&state, caps());
        let changed = first
            .content
            .iter()
            .zip(&next.content)
            .enumerate()
            .filter_map(|(i, (a, b))| (a != b).then_some(i))
            .collect::<Vec<_>>();
        assert!(!changed.is_empty(), "the pulse must move");
        let thinking_rows = (0..24)
            .filter(|y| {
                (0..80)
                    .map(|x| first[(x, *y)].symbol())
                    .collect::<String>()
                    .contains("Pensando")
            })
            .collect::<Vec<_>>();
        assert_eq!(
            thinking_rows.len(),
            1,
            "Thinking belongs to the visible header or the ActivityRail, never both"
        );
        // The pulse is one indicator: the spinner cell and the sweep across
        // the label, all on the row that owns Thinking (the header, or the
        // rail when the header is out of view) and nowhere else.
        assert!(
            changed
                .iter()
                .all(|index| index / 80 == thinking_rows[0] as usize),
            "pulse belongs to the visible reasoning header, or rail if offscreen: {changed:?}"
        );
        let reduced = Capabilities {
            reduced_motion: true,
            ..caps()
        };
        let still = render(&state, reduced);
        state.clock.frame = 12;
        assert_eq!(still, render(&state, reduced));
        state.clock.frame = 6;

        // Without color the same pulse moves, as weight: NO_COLOR is not a
        // request for stillness.
        let plain = Capabilities {
            color_depth: ColorDepth::None,
            ..caps()
        };
        state.clock.frame = 0;
        let first = render(&state, plain);
        state.clock.frame = 6;
        let next = render(&state, plain);
        let moved = first
            .content
            .iter()
            .zip(&next.content)
            .filter(|(a, b)| a != b)
            .count();
        assert!(moved >= 1, "the ASCII spinner moves under NO_COLOR");
    }
    state.apply_event(UiEvent::RunCompleted { run_id: 1 });
    let finished = render(&state, caps());
    state.clock.frame = 18;
    assert_eq!(finished, render(&state, caps()));
}

#[test]
fn thinking_header_patch_handles_boundary_anchor_offsets_without_body_work() {
    use crate::app::{FollowMode, ScrollAnchor};
    use crate::block::{Block, BlockKind, BlockLifecycle, FoldState};

    let mut state = AppState::new();
    state.authenticated = true;
    // Keep the pinned thinking block below the viewport so the anchor
    // produces a non-zero `skip_rows` value inside its boundary-prefixed
    // line block.
    for index in 0..24 {
        assert!(state.append_block(Block::new(
            format!("history-{index}"),
            BlockKind::Assistant("history row".into()),
            BlockLifecycle::Complete,
        )));
    }
    let mut thinking = Block::new(
        "streaming-thinking",
        BlockKind::Thinking("first body\nsecond body".into()),
        BlockLifecycle::Streaming,
    );
    thinking.fold = FoldState::Expanded;
    thinking.set_turn_boundary_before(true);
    assert!(thinking.turn_boundary_before());
    let thinking_id = thinking.id.clone();
    assert!(state.append_block(thinking));
    for index in 0..24 {
        assert!(state.append_block(Block::new(
            format!("tail-{index}"),
            BlockKind::Assistant("tail row".into()),
            BlockLifecycle::Complete,
        )));
    }
    state.working = true;

    let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("terminal");
    let mut cache = WrapCache::default();
    for (row_offset, header_expected) in [(0, true), (1, false)] {
        state.scroll.mode = FollowMode::Pinned(ScrollAnchor {
            block_id: thinking_id.clone(),
            row_offset,
        });
        state.clock.frame = 0;
        terminal
            .draw(|frame| render_frame(frame, &state, caps(), &mut cache))
            .expect("initial draw");
        let first = terminal.backend().buffer().clone();
        let body_counters = (
            cache.body_hits(),
            cache.body_misses(),
            cache.body_bypasses(),
            cache.body_oversized_skips(),
        );

        state.clock.frame = 6;
        terminal
            .draw(|frame| render_frame(frame, &state, caps(), &mut cache))
            .expect("animated draw");
        let second = terminal.backend().buffer().clone();
        let changed = first
            .content
            .iter()
            .zip(&second.content)
            .enumerate()
            .filter_map(|(index, (before, after))| (before != after).then_some(index))
            .collect::<Vec<_>>();
        assert_eq!(
            body_counters,
            (
                cache.body_hits(),
                cache.body_misses(),
                cache.body_bypasses(),
                cache.body_oversized_skips(),
            ),
            "clock-only redraw must not re-render the Thinking body"
        );
        let header_row = (0..12).find(|row| {
            (0..80)
                .map(|column| first[(column, *row)].symbol())
                .collect::<String>()
                .contains("Pensando")
        });
        if header_expected {
            let header_row = header_row.expect("visible Thinking header") as usize;
            // All changes stay on the live Thinking header (spinner/shimmer)
            // or the pulsing live violet rail down column 0 of the block.
            let off_header_non_rail: Vec<(usize, usize)> = changed
                .iter()
                .map(|index| (index / 80, index % 80))
                .filter(|&(row, col)| !(col == 0 || (row == header_row && (col == 2 || (4..12).contains(&col)))))
                .collect();
            assert!(
                off_header_non_rail.is_empty(),
                "unexpected animated cells: {off_header_non_rail:?}"
            );
            assert!(
                changed.iter().any(|index| *index % 80 == 2 && *index / 80 == header_row),
                "spinner cell moves on header row"
            );
        } else {
            assert!(
                header_row.is_none(),
                "row_offset=1 should leave the boundary-prefixed header offscreen"
            );
            let off_rail_or_footer: Vec<(usize, usize)> = changed
                .iter()
                .map(|index| (index / 80, index % 80))
                .filter(|&(row, col)| !(col == 0 || row == 11))
                .collect();
            assert!(
                off_rail_or_footer.is_empty(),
                "offscreen Thinking only pulses the rail or footer: {off_rail_or_footer:?}"
            );
        }
    }
}

#[test]
fn residual_thinking_header_keeps_real_activity_label_without_second_spinner() {
    use crate::block::{Block, BlockKind, BlockLifecycle};

    let mut state = AppState::new();
    state.authenticated = true;
    state.working = true;
    let mut thinking = Block::new(
        "streaming-thinking",
        BlockKind::Thinking("plan".into()),
        BlockLifecycle::Streaming,
    );
    thinking.set_turn_boundary_before(true);
    assert!(state.append_block(thinking));
    state.activity = Some(ActivityState {
        phase: ActivityPhase::RunningTool("read".into()),
        started_ms: 0,
    });
    state.clock.elapsed_ms = 2_000;

    let render = |state: &AppState| {
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
        terminal
            .draw(|frame| render_frame(frame, state, caps(), &mut WrapCache::default()))
            .expect("draw");
        terminal.backend().buffer().clone()
    };
    let first = render(&state);
    let rail_row = (0..24)
        .find(|row| {
            (0..80)
                .map(|column| first[(column, *row)].symbol())
                .collect::<String>()
                .contains("Lendo")
        })
        .expect("real activity rail label");
    let rail_before = (0..80)
        .map(|column| first[(column, rail_row)].clone())
        .collect::<Vec<_>>();
    let header_rows = (0..24)
        .filter(|row| {
            (0..80)
                .map(|column| first[(column, *row)].symbol())
                .collect::<String>()
                .contains("Pensando")
        })
        .count();
    assert_eq!(
        header_rows, 1,
        "the residual header must not duplicate in rail"
    );

    state.clock.frame = 6;
    let second = render(&state);
    let rail_after = (0..80)
        .map(|column| second[(column, rail_row)].clone())
        .collect::<Vec<_>>();
    assert_eq!(rail_before, rail_after, "rail glyph must stay static");
}

#[test]
fn activity_pulse_changes_one_cell_and_stops_with_reduced_motion() {
    use ratatui::backend::TestBackend;
    let mut state = AppState::new();
    state.authenticated = true;
    state.apply_event(UiEvent::run_started(1));
    state.apply_event(UiEvent::ToolStarted {
        batch_id: ToolBatchId("pulse".into()),
        call_id: ToolCallId("pulse".into()),
        name: "read".into(),
        arguments_summary: "path=src/main.rs".into(),
    });
    let render = |state: &AppState, capabilities| {
        let mut terminal = ratatui::Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal
            .draw(|frame| {
                super::render_frame(frame, state, capabilities, &mut WrapCache::default())
            })
            .unwrap();
        terminal.backend().buffer().clone()
    };
    let first = render(&state, caps());
    state.clock.frame = 6;
    let next = render(&state, caps());
    let changed = first
        .content
        .iter()
        .zip(&next.content)
        .filter(|(a, b)| a != b)
        .count();
    assert!(changed >= 1, "activity glyph and shimmer animate");
    assert_eq!(first.content.len(), next.content.len());
    let reduced = crate::theme::Capabilities {
        reduced_motion: true,
        ..caps()
    };
    let still = render(&state, reduced);
    state.clock.frame = 12;
    assert_eq!(still, render(&state, reduced));
    let mut motion_cache = WrapCache::default();
    assert!(!super::motion_needed(&state, reduced, &mut motion_cache));
    state.apply_event(UiEvent::RunCompleted { run_id: 1 });
    assert!(!super::motion_needed(&state, caps(), &mut motion_cache));
}

#[test]
fn idle_down_becomes_scroll_without_an_overlay() {
    let state = AppState::new();
    let mut cache = WrapCache::default();
    let action = terminal_action(
        crossterm::event::Event::Key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Down,
            crossterm::event::KeyModifiers::NONE,
        )),
        &state,
        (80, 24),
        &mut cache,
    )
    .expect("action");
    assert!(matches!(
        action,
        Action::Scroll {
            intent: ScrollIntent::Down,
            ..
        }
    ));
}

fn pinned_state_with_draft() -> AppState {
    let mut state = AppState::new();
    state.apply_event(UiEvent::UserMessageAdded {
        text: "something to read back".into(),
    });
    let anchor = crate::app::ScrollAnchor {
        block_id: state.blocks().last().expect("block").id.clone(),
        row_offset: 0,
    };
    state.scroll.mode = crate::app::FollowMode::Pinned(anchor);
    state.composer.insert_text("half-typed draft");
    state
}

fn key_action(state: &AppState, code: crossterm::event::KeyCode) -> Action {
    let mut cache = WrapCache::default();
    terminal_action(
        crossterm::event::Event::Key(crossterm::event::KeyEvent::new(
            code,
            crossterm::event::KeyModifiers::NONE,
        )),
        state,
        (80, 24),
        &mut cache,
    )
    .expect("action")
}

#[test]
fn end_keeps_composer_cursor_while_pinned_with_draft_and_ctrl_end_scrolls() {
    let state = pinned_state_with_draft();
    assert!(state.scroll.is_pinned());
    let action = key_action(&state, crossterm::event::KeyCode::End);
    assert!(
        matches!(action, Action::Key(_)),
        "non-empty draft must keep End in composer: {action:?}"
    );
    let mut cache = WrapCache::default();
    let ctrl_end = terminal_action(
        crossterm::event::Event::Key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::End,
            crossterm::event::KeyModifiers::CONTROL,
        )),
        &state,
        (80, 24),
        &mut cache,
    )
    .expect("action");
    assert!(
        matches!(
            ctrl_end,
            Action::Scroll {
                intent: ScrollIntent::LiveEdge,
                ..
            }
        ),
        "Ctrl+End must jump to live edge: {ctrl_end:?}"
    );
}

#[test]
fn home_keeps_composer_cursor_while_pinned_with_draft_and_ctrl_home_scrolls() {
    let state = pinned_state_with_draft();
    let action = key_action(&state, crossterm::event::KeyCode::Home);
    assert!(
        matches!(action, Action::Key(_)),
        "non-empty draft must keep Home in composer: {action:?}"
    );
    let mut cache = WrapCache::default();
    let ctrl_home = terminal_action(
        crossterm::event::Event::Key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Home,
            crossterm::event::KeyModifiers::CONTROL,
        )),
        &state,
        (80, 24),
        &mut cache,
    )
    .expect("action");
    assert!(
        matches!(
            ctrl_home,
            Action::Scroll {
                intent: ScrollIntent::Top,
                ..
            }
        ),
        "Ctrl+Home must jump to top: {ctrl_home:?}"
    );
}

#[test]
fn footer_line_highlights_portuguese_unread_alert_in_warning() {
    let mut state = pinned_state_with_draft();
    state.scroll.unseen = 3;
    let caps = Capabilities {
        color_depth: ColorDepth::TrueColor,
        mouse: false,
        clipboard: false,
        images: false,
        reduced_motion: true,
    };
    let palette = Palette::of(caps);
    let line = footer_line(
        1,
        2,
        "3 novas · End recentes",
        &state,
        false,
        caps,
        &palette,
    );
    let unread_span = line
        .spans
        .iter()
        .find(|span| span.content.contains("3 novas"))
        .expect("unread span");
    assert_eq!(unread_span.style.fg, palette.warning.fg);
}

#[test]
fn end_moves_cursor_while_typing_at_live_edge() {
    let mut state = AppState::new();
    state.composer.insert_text("half-typed draft");
    assert!(state.scroll.is_live_edge());
    let action = key_action(&state, crossterm::event::KeyCode::End);
    assert!(
        matches!(action, Action::Key(_)),
        "live-edge End must keep editing the cursor: {action:?}"
    );
}

#[test]
fn control_lane_yields_after_its_batch_budget() {
    let (sender, receiver) = mpsc::channel();
    for index in 0..=CONTROL_BATCH_LIMIT {
        sender
            .send(UiEvent::Notification {
                message: index.to_string(),
            })
            .expect("enqueue control event");
    }

    let (batch, state) = receive_batch(&receiver, CONTROL_BATCH_LIMIT, &mut Vec::new());

    assert_eq!(batch.len(), CONTROL_BATCH_LIMIT);
    assert_eq!(state, LaneDrain::Exhausted);
    assert!(receiver.try_recv().is_ok(), "next event must remain queued");
}

#[test]
fn stream_lane_yields_after_its_batch_budget() {
    let (sender, receiver) = mpsc::channel();
    for index in 0..=STREAM_BATCH_LIMIT {
        sender
            .send(UiEvent::AssistantDelta {
                text: index.to_string(),
            })
            .expect("enqueue stream event");
    }

    let (batch, state) = receive_batch(&receiver, STREAM_BATCH_LIMIT, &mut Vec::new());

    assert_eq!(batch.len(), STREAM_BATCH_LIMIT);
    assert_eq!(state, LaneDrain::Exhausted);
    assert!(receiver.try_recv().is_ok(), "next event must remain queued");
}

#[test]
fn data_barrier_drains_prefetched_event_and_full_bounded_stream_lane() {
    let (sender, receiver) = mpsc::sync_channel(STREAM_EVENT_CAPACITY);
    let mut prefetched = vec![UiEvent::AssistantDelta {
        text: "prefetched-before-control".into(),
    }];
    for index in 0..STREAM_EVENT_CAPACITY {
        sender
            .send(UiEvent::AssistantDelta {
                text: format!("queued-{index}"),
            })
            .expect("fill bounded stream lane");
    }

    let (batch, state) = receive_batch(&receiver, STREAM_BATCH_LIMIT, &mut prefetched);

    assert_eq!(batch.len(), STREAM_EVENT_CAPACITY + 1);
    assert_eq!(state, LaneDrain::Exhausted);
    assert!(matches!(
        batch.first(),
        Some(UiEvent::AssistantDelta { text }) if text == "prefetched-before-control"
    ));
    assert!(matches!(
        batch.last(),
        Some(UiEvent::AssistantDelta { text }) if text == &format!("queued-{}", STREAM_EVENT_CAPACITY - 1)
    ));
    assert!(
        receiver.try_recv().is_err(),
        "all earlier stream events precede control"
    );
}

#[test]
fn spinner_glyph_cycles_braille_and_honors_fallbacks() {
    let full = caps();
    // Two ticks per glyph at 50 ms clock: ten steps a second.
    assert_eq!(super::spinner_glyph(0, full), '⠋');
    assert_eq!(super::spinner_glyph(1, full), '⠋');
    assert_eq!(super::spinner_glyph(2, full), '⠙');
    assert_eq!(super::spinner_glyph(4, full), '⠹');
    assert_eq!(super::spinner_glyph(19, full), '⠏');
    assert_eq!(super::spinner_glyph(20, full), '⠋');

    let reduced = Capabilities {
        reduced_motion: true,
        ..full
    };
    assert_eq!(super::spinner_glyph(0, reduced), '\u{25cb}');
    assert_eq!(super::spinner_glyph(1, reduced), '\u{25cb}');

    // NO_COLOR removes hue, not movement: an ASCII spinner, half the speed of
    // the braille one because it has four frames instead of ten (four 50 ms
    // frames per glyph = 200 ms/step).
    let no_color = Capabilities {
        color_depth: ColorDepth::None,
        ..full
    };
    let ascii: Vec<char> = (0..16)
        .map(|frame| super::spinner_glyph(frame, no_color))
        .collect();
    assert_eq!(
        ascii,
        ['|', '|', '|', '|', '/', '/', '/', '/', '-', '-', '-', '-', '\\', '\\', '\\', '\\']
    );
    // Only the reduced-motion preference stops it, and then it is the static
    // ASCII marker.
    let plain_and_reduced = Capabilities {
        reduced_motion: true,
        ..no_color
    };
    assert_eq!(super::spinner_glyph(0, plain_and_reduced), '~');
    assert_eq!(super::spinner_glyph(6, plain_and_reduced), '~');
}

#[test]
fn no_color_keeps_the_motion_clock_and_only_reduced_motion_stops_it() {
    let mut state = AppState::new();
    state.authenticated = true;
    state.apply_event(UiEvent::run_started(1));
    let mut cache = WrapCache::default();
    let plain = Capabilities {
        color_depth: ColorDepth::None,
        ..caps()
    };
    assert!(super::motion_needed(&state, caps(), &mut cache));
    assert!(super::motion_needed(&state, plain, &mut cache));
    let reduced = Capabilities {
        reduced_motion: true,
        ..plain
    };
    assert!(!super::motion_needed(&state, reduced, &mut cache));
}

#[test]
fn slow_spinner_steps_once_a_second_and_falls_back_to_ascii() {
    let full = caps();
    let steps: Vec<char> = [0, 999, 1_000, 2_000, 3_000, 4_000, 5_500]
        .into_iter()
        .map(|elapsed_ms| super::slow_spinner_glyph(elapsed_ms, full))
        .collect();
    assert_eq!(steps, ['⠋', '⠋', '⠹', '⠼', '⠧', '⠋', '⠹']);
    let no_color = Capabilities {
        color_depth: ColorDepth::None,
        ..full
    };
    let ascii: Vec<char> = (0..5)
        .map(|second| super::slow_spinner_glyph(second * 1_000, no_color))
        .collect();
    assert_eq!(ascii, ['|', '/', '-', '\\', '|']);
}

fn paint_with(
    state: &AppState,
    capabilities: Capabilities,
    cache: &mut WrapCache,
) -> ratatui::buffer::Buffer {
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
    terminal
        .draw(|frame| render_frame(frame, state, capabilities, cache))
        .expect("draw");
    terminal.backend().buffer().clone()
}

/// A non-space cell no modal covers: its foreground is the backdrop's.
fn backdrop_fg(buffer: &ratatui::buffer::Buffer) -> Color {
    let area = buffer.area();
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            let cell = &buffer[(x, y)];
            if cell.symbol() != " " {
                return cell.fg;
            }
        }
    }
    buffer[(0, 0)].fg
}

fn rgb_brightness(color: Color) -> u32 {
    match color {
        Color::Rgb(r, g, b) => u32::from(r) + u32::from(g) + u32::from(b),
        other => panic!("{other:?}"),
    }
}

#[test]
fn modal_backdrop_settles_in_two_steps_while_the_modal_is_never_delayed() {
    let mut state = AppState::new();
    let mut cache = WrapCache::default();
    let palette = Palette::of(caps());
    let step_fg = |step: usize| palette.backdrop_entrance[step].fg.expect("step fg");
    let resting = palette.backdrop.fg.expect("backdrop fg");
    assert!(rgb_brightness(step_fg(0)) > rgb_brightness(step_fg(1)));
    assert!(rgb_brightness(step_fg(1)) > rgb_brightness(resting));

    // A frame without a modal, then the open: the edge is detected at paint.
    state.clock.elapsed_ms = 1_000;
    assert_ne!(
        backdrop_fg(&paint_with(&state, caps(), &mut cache)),
        resting
    );
    assert_eq!(
        super::next_transition_visual_deadline_ms(&state, 1_000, caps(), &mut cache),
        None
    );
    state.job_exit_confirm = Some(crate::api::UiCommand::Shutdown);
    state.clock.elapsed_ms = 1_040;
    let first = paint_with(&state, caps(), &mut cache);
    assert_eq!(backdrop_fg(&first), step_fg(0));
    // The dialog itself is at full contrast from the first frame: its own
    // warning text is painted over the receded transcript.
    let dialog_fg = (0..first.area.height)
        .flat_map(|y| (0..first.area.width).map(move |x| (x, y)))
        .map(|(x, y)| first[(x, y)].fg)
        .find(|fg| Some(*fg) == palette.warning.fg)
        .expect("dialog text");
    assert_ne!(dialog_fg, step_fg(0));
    assert_ne!(dialog_fg, resting);

    // The loop is handed each step boundary even though motion is paused.
    let mut now = 1_040;
    let mut seen = Vec::new();
    while let Some(next) =
        super::next_transition_visual_deadline_ms(&state, now, caps(), &mut cache)
    {
        seen.push(next);
        now = next;
        state.clock.elapsed_ms = now;
        let expected = if now < 1_040 + 2 * super::SETTLE_STEP_MS {
            step_fg(1)
        } else {
            resting
        };
        assert_eq!(
            backdrop_fg(&paint_with(&state, caps(), &mut cache)),
            expected,
            "now={now}"
        );
    }
    assert_eq!(seen, vec![1_040 + 50, 1_040 + 100]);
    assert!(!super::motion_needed(&state, caps(), &mut cache));

    // Switching confirmations later does not replay the entrance.
    state.job_exit_confirm = Some(crate::api::UiCommand::Logout);
    state.clock.elapsed_ms = 2_000;
    assert_eq!(
        backdrop_fg(&paint_with(&state, caps(), &mut cache)),
        resting
    );
    assert_eq!(
        super::next_transition_visual_deadline_ms(&state, 2_000, caps(), &mut cache),
        None
    );

    // Nor does a switch in the middle of the entrance restart it.
    state.job_exit_confirm = None;
    state.clock.elapsed_ms = 3_000;
    paint_with(&state, caps(), &mut cache);
    state.job_exit_confirm = Some(crate::api::UiCommand::Shutdown);
    state.clock.elapsed_ms = 3_010;
    assert_eq!(
        backdrop_fg(&paint_with(&state, caps(), &mut cache)),
        step_fg(0)
    );
    state.job_exit_confirm = Some(crate::api::UiCommand::Logout);
    state.clock.elapsed_ms = 3_100;
    assert_eq!(
        backdrop_fg(&paint_with(&state, caps(), &mut cache)),
        step_fg(1)
    );

    // Closing is instant: no backdrop and no pending deadline.
    state.job_exit_confirm = None;
    state.clock.elapsed_ms = 3_110;
    assert_ne!(
        backdrop_fg(&paint_with(&state, caps(), &mut cache)),
        resting
    );
    assert_eq!(
        super::next_transition_visual_deadline_ms(&state, 3_110, caps(), &mut cache),
        None
    );
}

#[test]
fn modal_backdrop_entrance_is_off_for_reduced_motion_and_shadeless_depths_and_first_frames() {
    let open = |capabilities: Capabilities, warm_up: bool| {
        let mut state = AppState::new();
        let mut cache = WrapCache::default();
        if warm_up {
            paint_with(&state, capabilities, &mut cache);
        }
        state.job_exit_confirm = Some(crate::api::UiCommand::Shutdown);
        state.clock.elapsed_ms = 10;
        let fg = backdrop_fg(&paint_with(&state, capabilities, &mut cache));
        let deadline =
            super::next_transition_visual_deadline_ms(&state, 10, capabilities, &mut cache);
        (fg, deadline)
    };
    let resting = Palette::of(caps()).backdrop.fg.expect("backdrop fg");
    let reduced = Capabilities {
        reduced_motion: true,
        ..caps()
    };
    assert_eq!(open(reduced, true), (resting, None));
    let ansi16 = Capabilities {
        color_depth: ColorDepth::Ansi16,
        ..caps()
    };
    let ansi16_resting = Palette::of(ansi16).backdrop.fg.expect("backdrop fg");
    assert_eq!(open(ansi16, true), (ansi16_resting, None));
    assert_eq!(open(ansi16, false), (ansi16_resting, None));
    // A modal on the very first painted frame has no earlier frame to enter from.
    assert_eq!(open(caps(), false), (resting, None));
    // After a frame without it, the same open is an entrance.
    let (fg, deadline) = open(caps(), true);
    assert_ne!(fg, resting);
    assert_eq!(deadline, Some(10 + super::SETTLE_STEP_MS));
}

#[test]
fn composer_dropdowns_focus_with_the_accent_label_on_the_selection_bar() {
    let mut state = AppState::new();
    state.slash_suggestions = Some(SlashSuggestions {
        query: String::new(),
        selected: 1,
    });
    let palette = Palette::of(caps());
    let buffer = paint_with(&state, caps(), &mut WrapCache::default());
    let marker = (0..buffer.area.height)
        .flat_map(|y| (0..buffer.area.width).map(move |x| (x, y)))
        .find(|&(x, y)| {
            buffer[(x, y)].symbol() == "→"
                && buffer[(x + 1, y)].symbol() == " "
                && buffer[(x + 2, y)].symbol() == "/"
        })
        .expect("focused slash row");
    for x in [marker.0, marker.0 + 2] {
        let cell = &buffer[(x, marker.1)];
        assert_eq!(Some(cell.fg), palette.accent.fg, "x={x}");
        assert!(cell.modifier.contains(Modifier::BOLD), "x={x}");
    }
}

fn parallel_tool_event(call: &str, ended: bool) -> UiEvent {
    let batch_id = ToolBatchId("batch".into());
    let call_id = ToolCallId(call.into());
    if ended {
        UiEvent::ToolEnded {
            batch_id,
            call_id,
            name: "read_file".into(),
            success: true,
            duration_ms: 5,
        }
    } else {
        UiEvent::ToolStarted {
            batch_id,
            call_id,
            name: "read_file".into(),
            arguments_summary: String::new(),
        }
    }
}

#[test]
fn transition_deadline_memo_matches_a_full_scan_of_every_block() {
    // Reference: the original behavior, a walk over every block.
    let full_scan = |state: &AppState, now: u64| -> Option<u64> {
        assert!(
            state.confirmed_setting.is_none()
                && state.cancellation.is_none()
                && state.retry.is_none()
                && state.last_execution.is_none()
        );
        state
            .blocks()
            .iter()
            .flat_map(|block| [block.started_ms, block.ended_ms])
            .chain([state.activity.as_ref().map(|activity| activity.started_ms)])
            .flatten()
            .filter_map(|at| super::next_settle_boundary_ms(at, now))
            .min()
    };

    let mut state = AppState::new();
    let mut cache = WrapCache::default();
    // Old blocks cost the memo nothing once their window is over.
    for _ in 0..300 {
        state.apply_event(UiEvent::UserMessageAdded { text: "old".into() });
    }
    assert!(cache
        .transition_stamps(state.blocks(), state.revisions.content, 10_000, 249)
        .is_empty());

    // Parallel calls finish out of order, and new content arrives meanwhile.
    let base = 10_000;
    let schedule = [
        (100, "a", false),
        (120, "b", false),
        (130, "c", false),
        (300, "c", true),
        (400, "b", true),
        (500, "a", true),
    ];
    let mut pending = schedule.into_iter().peekable();
    for offset in (0..=900).step_by(3) {
        let now = base + offset;
        state.clock.elapsed_ms = now;
        while pending.peek().is_some_and(|(at, _, _)| *at <= offset) {
            let (at, call, ended) = pending.next().expect("event");
            state.clock.elapsed_ms = base + at;
            state.apply_event(parallel_tool_event(call, ended));
            state.clock.elapsed_ms = now;
        }
        if offset == 639 {
            state.apply_event(UiEvent::UserMessageAdded { text: "new".into() });
        }
        let rev = state.revisions.content;
        assert_eq!(
            super::next_transition_visual_deadline_ms(&state, now, caps(), &mut cache),
            full_scan(&state, now),
            "now={now} rev={rev}"
        );
        // A clock that moves back must rescan, not reuse a narrowed window.
        if offset % 51 == 0 && offset > 0 {
            let earlier = now - 40;
            assert_eq!(
                super::next_transition_visual_deadline_ms(&state, earlier, caps(), &mut cache),
                full_scan(&state, earlier),
                "earlier={earlier} rev={rev}"
            );
        }
    }
    assert!(pending.next().is_none());
    // Everything has settled: nothing is left to wake for.
    assert_eq!(
        super::next_transition_visual_deadline_ms(&state, base + 5_000, caps(), &mut cache),
        None
    );
}

#[test]
fn completed_tool_marker_settles_through_the_block_cache_and_returns_to_rest() {
    let mut state = AppState::new();
    complete_tool(&mut state, "batch", "call", "read_file", 5);
    let mut cache = WrapCache::default();
    let marker_style = |state: &AppState, cache: &mut WrapCache| {
        let buffer = paint_with(state, caps(), cache);
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                if buffer[(x, y)].symbol() == "\u{2713}" {
                    return (buffer[(x, y)].fg, buffer[(x, y)].modifier);
                }
            }
        }
        panic!("completed marker")
    };
    let mut fgs = Vec::new();
    for now in [0, 83, 166] {
        state.clock.elapsed_ms = now;
        let (fg, modifier) = marker_style(&state, &mut cache);
        assert!(!modifier.contains(Modifier::BOLD), "now={now}");
        fgs.push(fg);
    }
    state.clock.elapsed_ms = super::INFO_TOAST_HIGHLIGHT_MS;
    let rest = marker_style(&state, &mut cache);
    assert!(!rest.1.contains(Modifier::BOLD));
    assert!(rgb_brightness(fgs[0]) > rgb_brightness(fgs[1]));
    assert!(rgb_brightness(fgs[1]) > rgb_brightness(fgs[2]));
    assert!(rgb_brightness(fgs[2]) > rgb_brightness(rest.0));
    // The resting style is what a cold cache paints at that instant.
    assert_eq!(rest, marker_style(&state, &mut WrapCache::default()));
}

#[test]
fn a_long_toast_ends_in_exactly_one_ellipsis_within_the_available_width() {
    use unicode_width::UnicodeWidthStr;

    let notice = crate::app::Notification::from(
        "Fila recuperada: uma execução ficou sem confirmação, confira os efeitos",
    );
    for width in [2usize, 5, 12, 30] {
        let label = notification_toast_label(&notice, 3, width);
        assert_eq!(label.matches('…').count(), 1, "{label:?} at {width}");
        assert!(label.ends_with('…'), "{label:?} at {width}");
        assert!(label.width() <= width, "{label:?} at {width}");
    }
    let fits = notification_toast_label(&crate::app::Notification::from("curto"), 0, 30);
    assert_eq!(fits, "curto");
}

#[test]
fn session_snapshot_waits_for_session_cleared_in_same_wakeup() {
    let root = std::env::temp_dir().join(format!(
        "slim-runtime-snapshot-barrier-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let cwd: String = root.to_string_lossy().into();
    let after_snapshot = UiEvent::SessionSnapshot {
        session_id: crate::api::SessionId("after-new".into()),
        cwd: cwd.clone(),
        skill_names: vec![],
    };
    assert!(control_requires_data_barrier(std::slice::from_ref(
        &after_snapshot
    )));

    let (cmd_tx, _cmd_rx) = mpsc::channel();
    let (ctrl_tx, ctrl_rx) = mpsc::sync_channel(8);
    let (data_tx, data_rx) = mpsc::sync_channel(8);
    let (clipboard_tx, _clipboard_rx) = mpsc::channel();
    let channels = crate::api::UiChannels {
        commands: cmd_tx,
        wake: crate::api::WakeSignal::new().unwrap(),
        lane_space: crate::api::WakeSignal::new().unwrap(),
        events: ctrl_rx,
        events_data: data_rx,
    };

    let bridge = crate::api::QueueJournalBridge::new();
    let mut state = AppState::new();
    let mut queue =
        crate::prompt_queue::PersistentQueue::with_initial_prompt_and_bridge(None, bridge);
    queue
        .reduce(
            &mut state,
            Action::UiEventReceived(UiEvent::SessionSnapshot {
                session_id: crate::api::SessionId("before-new".into()),
                cwd: cwd.clone(),
                skill_names: vec![],
            }),
        )
        .unwrap();

    // Queue SessionCleared (data lane) and SessionSnapshot (control lane) in the same wakeup.
    data_tx
        .send(UiEvent::SessionCleared {
            cwd,
            skill_names: vec![],
        })
        .unwrap();
    ctrl_tx.send(after_snapshot).unwrap();

    let (control_events, _) = receive_batch(&channels.events, CONTROL_BATCH_LIMIT, &mut Vec::new());
    let (stream_events, _) =
        receive_batch(&channels.events_data, STREAM_BATCH_LIMIT, &mut Vec::new());
    let mut coalescer = super::EventCoalescer::new(1024, std::time::Duration::from_millis(16));
    let mut visible_stream = super::VisibleStreamState::default();
    let mut dirty = false;

    assert!(control_requires_data_barrier(&control_events));
    super::reduce_stream_events(
        &mut queue,
        &channels,
        &mut state,
        &mut coalescer,
        &mut visible_stream,
        &mut dirty,
        &clipboard_tx,
        stream_events,
        true,
    )
    .unwrap();
    for event in control_events {
        let effects = queue
            .reduce(&mut state, Action::UiEventReceived(event))
            .unwrap();
        super::run_effects(&channels, &clipboard_tx, effects).unwrap();
    }

    assert_eq!(
        state.session_id,
        Some(crate::api::SessionId("after-new".into())),
        "SessionCleared must reduce before SessionSnapshot so the new session is preserved"
    );
    assert!(queue.snapshot().is_some());
    assert_eq!(
        slim_core::session::PromptQueueJournal::open(&root, "after-new")
            .err()
            .map(|e| e.kind()),
        Some(std::io::ErrorKind::ResourceBusy),
        "after-new journal must remain attached"
    );

    drop(queue);
    std::fs::remove_dir_all(root).unwrap();
}

fn drain_single_wakeup_via_lane_routing(
    events: Vec<UiEvent>,
    state: &mut AppState,
    queue: &mut crate::prompt_queue::PersistentQueue,
) {
    let (cmd_tx, _cmd_rx) = mpsc::channel();
    let (ctrl_tx, ctrl_rx) = mpsc::sync_channel(16);
    let (data_tx, data_rx) = mpsc::sync_channel(16);
    let (clipboard_tx, _clipboard_rx) = mpsc::channel();
    let channels = crate::api::UiChannels {
        commands: cmd_tx,
        wake: crate::api::WakeSignal::new().unwrap(),
        lane_space: crate::api::WakeSignal::new().unwrap(),
        events: ctrl_rx,
        events_data: data_rx,
    };

    for event in events {
        if event.is_control() {
            ctrl_tx.send(event).unwrap();
        } else {
            data_tx.send(event).unwrap();
        }
    }

    let (control_events, _) = receive_batch(&channels.events, CONTROL_BATCH_LIMIT, &mut Vec::new());
    let (stream_events, _) =
        receive_batch(&channels.events_data, STREAM_BATCH_LIMIT, &mut Vec::new());
    let mut coalescer = super::EventCoalescer::new(1024, std::time::Duration::from_millis(16));
    let mut visible_stream = super::VisibleStreamState::default();
    let mut dirty = false;
    let data_barrier = control_requires_data_barrier(&control_events);
    let mut stream_events = Some(stream_events);

    if data_barrier {
        super::reduce_stream_events(
            queue,
            &channels,
            state,
            &mut coalescer,
            &mut visible_stream,
            &mut dirty,
            &clipboard_tx,
            stream_events.take().expect("stream batch"),
            true,
        )
        .unwrap();
    }
    for event in control_events {
        let effects = queue
            .reduce(state, Action::UiEventReceived(event))
            .unwrap();
        super::run_effects(&channels, &clipboard_tx, effects).unwrap();
    }
    if let Some(stream_events) = stream_events {
        super::reduce_stream_events(
            queue,
            &channels,
            state,
            &mut coalescer,
            &mut visible_stream,
            &mut dirty,
            &clipboard_tx,
            stream_events,
            false,
        )
        .unwrap();
    }
    for event in coalescer.flush() {
        let effects = queue
            .reduce(state, Action::UiEventReceived(event))
            .unwrap();
        super::run_effects(&channels, &clipboard_tx, effects).unwrap();
    }
}

#[test]
fn session_restored_and_todo_changed_in_same_wakeup_preserves_todos() {
    let root = std::env::temp_dir().join(format!(
        "slim-runtime-todo-lane-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let cwd: String = root.to_string_lossy().into();
    let expected_items = vec![TodoItemView {
        reason: None,
        id: Some(1),
        title: "restored task".into(),
        status: TodoItemStatus::InProgress,
    }];
    let todo_event = UiEvent::TodoChanged {
        items: expected_items.clone(),
    };
    assert!(!todo_event.is_control());

    let mut state = AppState::new();
    let mut queue = crate::prompt_queue::PersistentQueue::with_initial_prompt_and_bridge(
        None,
        crate::api::QueueJournalBridge::new(),
    );
    drain_single_wakeup_via_lane_routing(
        vec![
            UiEvent::SessionRestored {
                session_id: crate::api::SessionId("restored-todo".into()),
                cwd,
                messages: Vec::new(),
                skill_names: Vec::new(),
            },
            todo_event,
        ],
        &mut state,
        &mut queue,
    );

    assert_eq!(state.todo_items, expected_items);
    drop(queue);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn session_cleared_and_queued_user_added_in_same_wakeup_preserves_queued_prompt() {
    let queued_event = UiEvent::QueuedUserAdded {
        text: "follow-up".into(),
        position: 0,
    };
    assert!(!queued_event.is_control());

    // Idle after SessionCleared: QueuedUserAdded drains into prompt preparation
    // instead of being wiped by SessionCleared overtaking/trailing it.
    let mut idle_state = AppState::new();
    let mut idle_queue = crate::prompt_queue::PersistentQueue::with_initial_prompt_and_bridge(
        None,
        crate::api::QueueJournalBridge::new(),
    );
    drain_single_wakeup_via_lane_routing(
        vec![
            UiEvent::SessionCleared {
                cwd: "/tmp/workspace".into(),
                skill_names: Vec::new(),
            },
            queued_event.clone(),
        ],
        &mut idle_state,
        &mut idle_queue,
    );
    assert_eq!(
        idle_state
            .current_prompt_preparation()
            .map(|prep| prep.prompt.as_str()),
        Some("follow-up")
    );

    // Working after SessionCleared + RunStarted: QueuedUserAdded stays in
    // `queued_prompts` and `blocks`.
    let mut working_state = AppState::new();
    let mut working_queue = crate::prompt_queue::PersistentQueue::with_initial_prompt_and_bridge(
        None,
        crate::api::QueueJournalBridge::new(),
    );
    drain_single_wakeup_via_lane_routing(
        vec![
            UiEvent::SessionCleared {
                cwd: "/tmp/workspace".into(),
                skill_names: Vec::new(),
            },
            UiEvent::run_started(1),
            queued_event,
        ],
        &mut working_state,
        &mut working_queue,
    );

    assert_eq!(
        working_state
            .queued_prompts
            .iter()
            .cloned()
            .collect::<Vec<_>>(),
        vec!["follow-up".to_owned()]
    );
    assert!(working_state.blocks().iter().any(|block| {
        matches!(block.kind(), crate::block::BlockKind::QueuedUser(text) if text == "follow-up")
    }));
}

#[test]
fn tool_started_and_tool_source_in_same_wakeup_attaches_program_source() {
    let batch_id = ToolBatchId("batch-1".into());
    let call_id = ToolCallId("call-1".into());
    let tool_source = UiEvent::ToolSource {
        batch_id: batch_id.clone(),
        call_id: call_id.clone(),
        source: "return 42;".into(),
    };
    assert!(!tool_source.is_control());

    let mut state = AppState::new();
    let mut queue = crate::prompt_queue::PersistentQueue::with_initial_prompt_and_bridge(
        None,
        crate::api::QueueJournalBridge::new(),
    );
    drain_single_wakeup_via_lane_routing(
        vec![
            UiEvent::ToolStarted {
                batch_id,
                call_id,
                name: "codemode".into(),
                arguments_summary: String::new(),
            },
            tool_source,
        ],
        &mut state,
        &mut queue,
    );

    assert!(!state.snapshot_resync_needed());
    assert!(
        !state
            .notifications
            .iter()
            .any(|notification| notification.as_str().contains("Código órfão")),
        "unexpected lifecycle anomaly: {:?}",
        state.notifications
    );
    assert!(state.blocks().iter().any(|block| {
        matches!(
            block.kind(),
            crate::block::BlockKind::Tool(tool)
                if tool.program_source.as_deref() == Some("return 42;")
        )
    }));
}

#[test]
fn boundary_stream_events_flush_immediately_without_waiting_for_coalescer_window() {
    let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
    let (_ctrl_tx, ctrl_rx) = std::sync::mpsc::sync_channel(16);
    let (_data_tx, data_rx) = std::sync::mpsc::sync_channel(16);
    let channels = crate::api::UiChannels {
        commands: cmd_tx,
        events: ctrl_rx,
        events_data: data_rx,
        wake: crate::api::WakeSignal::new().unwrap(),
        lane_space: crate::api::WakeSignal::new().unwrap(),
    };
    let (clipboard_tx, _clipboard_rx) = std::sync::mpsc::channel();
    let mut state = AppState::new();
    let mut queue = crate::prompt_queue::PersistentQueue::with_initial_prompt_and_bridge(
        None,
        crate::api::QueueJournalBridge::new(),
    );
    let mut coalescer =
        crate::runtime::EventCoalescer::new(1024, std::time::Duration::from_secs(60));
    let mut visible_stream = super::VisibleStreamState {
        thinking: true,
        assistant: true,
    };
    let mut dirty = false;

    // Pure deltas remain buffered inside the coalescing window.
    let urgent = super::reduce_stream_events(
        &mut queue,
        &channels,
        &mut state,
        &mut coalescer,
        &mut visible_stream,
        &mut dirty,
        &clipboard_tx,
        vec![UiEvent::AssistantDelta {
            text: "hello ".into(),
        }],
        false,
    )
    .unwrap();
    assert!(!urgent);
    assert!(
        !coalescer.is_empty(),
        "pure delta must stay buffered until window elapses"
    );

    // A boundary event (RunCompleted) flushes the buffered delta and itself immediately in FIFO order.
    let urgent = super::reduce_stream_events(
        &mut queue,
        &channels,
        &mut state,
        &mut coalescer,
        &mut visible_stream,
        &mut dirty,
        &clipboard_tx,
        vec![
            UiEvent::AssistantDelta {
                text: "world".into(),
            },
            UiEvent::RunCompleted { run_id: 1 },
        ],
        false,
    )
    .unwrap();
    assert!(urgent);
    assert!(
        coalescer.is_empty(),
        "boundary event must flush coalescer immediately"
    );
    assert!(dirty);
}

#[test]
fn sheet_rule_style_settles_from_accent_to_rest_over_200ms() {
    let palette = Palette::of(caps());
    let rest = palette.sheet_top_rule;
    let accent = palette.accent;
    let at_open = super::sheet_rule_style(rest, accent, Some(100), 100, caps());
    let mid = super::sheet_rule_style(rest, accent, Some(100), 200, caps());
    let settled = super::sheet_rule_style(rest, accent, Some(100), 300, caps());
    assert_eq!(at_open, accent);
    assert_ne!(mid, accent);
    assert_ne!(mid, rest);
    assert_eq!(settled, rest);
    let reduced = Capabilities {
        reduced_motion: true,
        ..caps()
    };
    assert_eq!(
        super::sheet_rule_style(rest, accent, Some(100), 100, reduced),
        rest
    );
}

#[test]
fn frame_budget_deadline_wakes_dirty_throttled_frame() {
    let now = std::time::Instant::now();
    assert_eq!(super::frame_budget_deadline(false, Some(now), now), None);
    let wait = super::frame_budget_deadline(true, Some(now), now).expect("deadline");
    assert!(wait <= std::time::Duration::from_millis(16));
    assert_eq!(
        super::frame_budget_deadline(true, None, now),
        Some(std::time::Duration::ZERO)
    );
    let old = now.checked_sub(std::time::Duration::from_millis(32)).unwrap();
    assert_eq!(
        super::frame_budget_deadline(true, Some(old), now),
        Some(std::time::Duration::ZERO)
    );
}

#[test]
fn first_assistant_delta_after_thinking_flushes_immediately() {
    let mut state = AppState::new();
    let (cmd_tx, _cmd_rx) = mpsc::channel();
    let (_ctrl_tx, ctrl_rx) = mpsc::sync_channel(4);
    let (_data_tx, data_rx) = mpsc::sync_channel(4);
    let (clipboard_tx, _clipboard_rx) = mpsc::channel();
    let channels = crate::api::UiChannels {
        commands: cmd_tx,
        wake: crate::api::WakeSignal::new().unwrap(),
        lane_space: crate::api::WakeSignal::new().unwrap(),
        events: ctrl_rx,
        events_data: data_rx,
    };
    let mut queue = crate::prompt_queue::PersistentQueue::with_initial_prompt_and_bridge(
        None,
        crate::api::QueueJournalBridge::new(),
    );
    let mut coalescer =
        crate::runtime::EventCoalescer::new(1024, std::time::Duration::from_secs(60));
    let mut visible_stream = super::VisibleStreamState::default();
    let mut dirty = false;

    let urgent_think = super::reduce_stream_events(
        &mut queue,
        &channels,
        &mut state,
        &mut coalescer,
        &mut visible_stream,
        &mut dirty,
        &clipboard_tx,
        vec![UiEvent::ThinkingDelta {
            text: "plan".into(),
        }],
        false,
    )
    .unwrap();
    assert!(urgent_think);
    assert!(coalescer.is_empty());

    let urgent_end = super::reduce_stream_events(
        &mut queue,
        &channels,
        &mut state,
        &mut coalescer,
        &mut visible_stream,
        &mut dirty,
        &clipboard_tx,
        vec![UiEvent::ThinkingEnded],
        false,
    )
    .unwrap();
    assert!(urgent_end);

    let urgent_first_answer = super::reduce_stream_events(
        &mut queue,
        &channels,
        &mut state,
        &mut coalescer,
        &mut visible_stream,
        &mut dirty,
        &clipboard_tx,
        vec![UiEvent::AssistantDelta {
            text: "Oi!".into(),
        }],
        false,
    )
    .unwrap();
    assert!(urgent_first_answer);
    assert!(coalescer.is_empty(), "first assistant delta must bypass coalescer");
}

#[test]
fn optimistic_prompt_echo_replaces_welcome_and_skips_slash_commands() {
    let mut state = AppState::new();
    state.authenticated = true;
    state.composer.insert_text("Oi");
    reduce(
        &mut state,
        Action::Key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Enter,
            crossterm::event::KeyModifiers::NONE,
        )),
    );
    assert!(state.prompt_is_busy());
    assert!(!super::welcome_visible(&state));
    let frame = render_to_string(&state, 80, 24);
    assert!(!frame.contains("◆ SLIM"), "welcome must dismiss immediately:\n{frame}");
    assert!(frame.contains("❯ Oi"), "optimistic prompt must appear:\n{frame}");
    assert!(frame.contains("● Slim"), "pending agent header must appear:\n{frame}");

    let mut slash_state = AppState::new();
    slash_state.authenticated = true;
    slash_state.begin_prompt_preparation("/model".into(), crate::api::PromptOrigin::Direct);
    let slash_frame = render_to_string(&slash_state, 80, 24);
    assert!(!slash_frame.contains("❯ /model"), "slash command must not echo:\n{slash_frame}");
}

#[test]
fn composer_text_budget_matches_chrome_area_across_inset_breakpoint() {
    for width in [40u16, 59, 60, 80, 120] {
        let band = ratatui::layout::Rect::new(0, 0, width, 24);
        let area = super::chrome_area(ratatui::layout::Rect::new(0, 0, width, 3), band);
        assert_eq!(
            usize::from(super::composer_text_budget_for_viewport(width, 24)),
            super::composer_text_budget_for_area(area.width, true),
            "viewport budget mismatch at width={width}"
        );
    }
}
