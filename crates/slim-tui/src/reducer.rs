use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use unicode_segmentation::UnicodeSegmentation;

use crate::api::{
    BlockId, LoginProvider, McpStatusView, ModelAlias, OpenCodeModelView, PromptOrigin,
    ReasoningEffort, UiCommand, UiEvent,
};
use crate::app::{
    AppState, EffortOverlay, EffortTarget, FollowMode, FrameClock, LoginOverlay, LoginStage,
    McpConfirm, ModelCatalogs, ModelOverlay, ModelRow, NotificationPriority, ScrollAnchor,
};
use crate::block::{BlockKind, InteractionRequestKind};
use crate::composer::ComposerError;
use crate::input::{classify_enter, normalize, EnterIntent};
use crate::inspector::{search_match_indices_filtered, InspectorKind, SearchState};
use crate::picker::{ensure_visible_start, move_selection, PICKER_NOMINAL_CAPACITY};
use crate::render::ScrollMetrics;
use crate::session_picker::{PickerKind, PickerRow};

const MAX_QUEUED_PROMPTS: usize = 8;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Action {
    UiEventReceived(UiEvent),
    /// CLI startup prompt routed through the same admission reducer as an
    /// interactive submission.
    SubmitInitialPrompt(String),
    Key(KeyEvent),
    Paste(String),
    /// Composer paste from the system clipboard: the image attachment and the
    /// clipboard text are read together so the reducer keeps precedence (§20)
    /// and the modal gates in a single place.
    ClipboardPull {
        image: Option<String>,
        text: Option<String>,
    },
    /// A clipboard image was detected but could not be materialized.
    ClipboardImageFailed {
        message: String,
    },
    Resize,
    /// Up/Down with an empty composer recalls a sent prompt (`older` is Up).
    HistoryRecall {
        older: bool,
    },
    ToggleTodoDock,
    ToggleBlock(BlockId),
    Scroll {
        intent: ScrollIntent,
        metrics: ScrollMetrics,
    },
    /// The mouse wheel over the transcript: it moves the viewport and nothing
    /// else (no selection, no jumps between foldable rows).
    WheelScroll {
        intent: ScrollIntent,
        metrics: ScrollMetrics,
    },
    InspectorScroll {
        intent: ScrollIntent,
        total_rows: usize,
        capacity: usize,
    },
    /// Scrolls the content of a pending approval/question before a decision
    /// key is accepted. Runtime supplies the painted row geometry.
    ScrollApproval {
        intent: ScrollIntent,
        total_rows: usize,
        capacity: usize,
    },
    /// Updates the reducer's decision gate from the current painted viewport.
    /// The runtime computes this boolean; the reducer only records it.
    SetApprovalContentAccessible(bool),
    /// Clears a mouse selection after runtime verifies that its painted
    /// geometry no longer maps to the frozen text snapshot.
    ClearScreenSelection,
    /// The terminal window gained or lost focus: motion pauses while the
    /// window is in the background.
    TerminalFocus(bool),
    /// Synchronizes event timestamps without scheduling a frame.
    SyncClock(FrameClock),
    /// Motion clock (§10.3): the loop sends ticks only while animating.
    Tick(FrameClock),
    /// One-second semantic timer for elapsed labels under reduced motion.
    StatusTick(FrameClock),
    ClipboardCompleted {
        success: bool,
    },
    StartScreenSelection {
        x: u16,
        y: u16,
        area: Option<ratatui::layout::Rect>,
    },
    /// Starts a transcript selection while pinning the viewport to the row
    /// anchor captured by the runtime painter.
    StartPinnedScreenSelection {
        x: u16,
        y: u16,
        area: Option<ratatui::layout::Rect>,
        anchor: ScrollAnchor,
    },
    UpdateScreenSelection {
        x: u16,
        y: u16,
    },
    FinishScreenSelection,
    MouseSecondary,
    RequestClipboardPaste,
    RequestShutdown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScrollIntent {
    Up,
    Down,
    PageUp,
    PageDown,
    Top,
    LiveEdge,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Effect {
    Send(UiCommand),
    CopyToClipboard(String),
    /// Pulls the system clipboard once: image and/or text (§20). The runtime
    /// only performs the IO; `Action::ClipboardPull` keeps the decision.
    PasteFromClipboard,
    RequestRender,
}

fn clear_screen_selection(state: &mut AppState) {
    state.selection = None;
    state.selection_area = None;
    state.selection_text.clear();
}

fn prepare_prompt(state: &mut AppState, prompt: String, origin: PromptOrigin) -> Option<Effect> {
    let admission = state.begin_prompt_preparation(prompt.clone(), origin)?;
    Some(Effect::Send(UiCommand::PreparePrompt { prompt, admission }))
}

/// Single mutation route (DESIGN-SLIM-TUI §4.1/§9.2): every state change flows
/// through here; the runtime only executes the returned effects.
pub fn reduce(state: &mut AppState, action: Action) -> Vec<Effect> {
    let mut effects = reduce_action(state, action);
    // Completion popups only flag that they need data; the fetch is issued here
    // so every edit path stays a plain state change.
    if let Some(command) = state.take_workspace_files_request() {
        effects.push(Effect::Send(command));
    }
    effects
}

fn reduce_action(state: &mut AppState, action: Action) -> Vec<Effect> {
    match action {
        Action::UiEventReceived(event) => {
            // G244 (§7.4): a provider terminal or locally handled prompt is a
            // queue boundary. After applying it, admit exactly one queued
            // prompt, FIFO, into preparation.
            let local_skill_selection = matches!(
                &event,
                UiEvent::RestoreDraft { text } if selected_skill_draft(state, text)
            );
            let prompt_boundary = local_skill_selection
                || matches!(
                    &event,
                    UiEvent::PromptPreparationHandled { .. }
                        | UiEvent::PromptRunCompleted { .. }
                        | UiEvent::PromptRunStopped { .. }
                        | UiEvent::PromptRunCancelled { .. }
                        | UiEvent::PromptRunFailed {
                            run_id: Some(_),
                            ..
                        }
                        | UiEvent::RunCompleted { .. }
                        | UiEvent::RunStopped { .. }
                        | UiEvent::RunCancelled { .. }
                        | UiEvent::RunFailed { .. }
                        // A steer refunded while idle lands as a queued
                        // prompt and must drain immediately.
                        | UiEvent::QueuedUserAdded { .. }
                );
            let run_starting = matches!(
                &event,
                UiEvent::RunStarted { .. } | UiEvent::PromptRunStarted { .. }
            );
            let skills_changed = matches!(
                &event,
                UiEvent::WorkspaceChanged { .. }
                    | UiEvent::SessionSnapshot { .. }
                    | UiEvent::SessionRestored { .. }
                    | UiEvent::SessionCleared { .. }
            );
            let jobs_changed = matches!(&event, UiEvent::JobsChanged { .. });
            state.apply_event(event);
            let cancel_started_run = state.take_cancelled_prompt_run_start();
            if cancel_started_run.is_some() {
                state.request_cancel_active_run();
                return vec![Effect::Send(UiCommand::CancelRun), Effect::RequestRender];
            }
            if skills_changed {
                sync_slash_suggestions(state);
            }
            let mut effects = vec![Effect::RequestRender];
            if jobs_changed {
                if let Some(overlay) = &state.jobs_overlay {
                    if overlay.detail
                        && overlay.requested == (None, None)
                        && matches!(
                            overlay.scroll,
                            crate::inspector::InspectorScroll::FromEnd(0)
                        )
                    {
                        if let Some(job) = state.jobs.get(overlay.selected) {
                            effects.push(Effect::Send(UiCommand::JobOutput {
                                id: job.id.clone(),
                                offset: None,
                                before: None,
                            }));
                        }
                    }
                }
            }
            if prompt_boundary && !state.working && !state.prompt_is_busy() && !state.queue_paused {
                if let Some(prompt) = state.pop_queued_prompt() {
                    if let Some(effect) = prepare_prompt(state, prompt, PromptOrigin::Queued) {
                        effects.push(effect);
                    }
                }
            }
            if run_starting && !state.queue_paused {
                // Prompts typed during preparation (or refunded leftovers)
                // join the run that just started instead of waiting for its
                // end.
                while let Some(prompt) = state.pop_queued_prompt() {
                    effects.push(Effect::Send(UiCommand::Steer(prompt)));
                }
            }
            effects
        }
        Action::SubmitInitialPrompt(prompt) => {
            if prompt.trim().is_empty() {
                return vec![Effect::RequestRender];
            }
            if !state.composer.is_empty() {
                let draft = state.composer.payload();
                state.enqueue_queued_prompt_front(draft);
                state.queue_paused = true;
                state.composer.clear();
            }
            state.composer.insert_text(prompt);
            state.revisions.composer += 1;
            submit_composer(state)
        }
        Action::Key(key) => {
            if key.code == KeyCode::Esc && state.selection.is_some() {
                clear_screen_selection(state);
                return vec![Effect::RequestRender];
            }
            if !is_ctrl_c(&key) {
                clear_screen_selection(state);
            }
            reduce_key(state, key)
        }
        Action::Paste(payload) => {
            // G250: paste never edits the composer underneath a stacked modal
            // (model/effort/mcp overlays do not accept pulls). Search and the
            // palette are also capturing input surfaces: a pull reaching the
            // composer while they own the keyboard edits a hidden draft.
            // The /mcp sign-in panel is the exception: its redirect-URL field
            // takes the pull.
            if let Some(overlay) = state.mcp_overlay.as_mut() {
                if let Some(signin) = overlay.signin.as_mut() {
                    let text: String = payload
                        .chars()
                        .filter(|character| !character.is_control() && !character.is_whitespace())
                        .collect();
                    // A toast would be hidden while /mcp is open: the warning
                    // goes on the modal's own notice row.
                    if !signin
                        .input
                        .push_str_bounded(&text, crate::app::MCP_SIGNIN_INPUT_MAX_CHARS)
                    {
                        overlay.notice =
                            Some("URL grande demais (limite de 4096 caracteres)".into());
                    }
                    state.revisions.status += 1;
                    return vec![Effect::RequestRender];
                }
            }
            let single_line_paste = |text: &str| -> String {
                text.replace(['\r', '\n'], " ")
                    .chars()
                    .take(256)
                    .collect()
            };
            if let Some(mut search) = state.search.take() {
                let sanitized = single_line_paste(&payload);
                if !sanitized.is_empty() {
                    search.query.push_str(&sanitized);
                    search.selected = 0;
                    let matches = search_match_indices_filtered(
                        state.blocks(),
                        &search.query,
                        search.filter,
                    );
                    if let Some(index) = matches.first().copied() {
                        state.scroll.mode = FollowMode::Pinned(ScrollAnchor {
                            block_id: state.blocks()[index].id.clone(),
                            row_offset: 0,
                        });
                        state.scroll.pointer = false;
                        state.revisions.viewport += 1;
                    }
                }
                state.search = Some(search);
                state.revisions.focus += 1;
                return vec![Effect::RequestRender];
            }
            if let Some(mut query) = state.palette_query.take() {
                let sanitized = single_line_paste(&payload);
                if !sanitized.is_empty() {
                    query.push_str(&sanitized);
                    state.palette_selected = 0;
                    state.palette_viewport_start = 0;
                }
                state.palette_query = Some(query);
                state.revisions.focus += 1;
                return vec![Effect::RequestRender];
            }
            if let Some(mut overlay) = state.model_overlay.take() {
                let sanitized = single_line_paste(&payload);
                if !sanitized.is_empty() {
                    overlay.filter.push_str(&sanitized);
                    reset_model_filter_selection(&mut overlay, &state.model_catalogs());
                }
                state.model_overlay = Some(overlay);
                state.revisions.status += 1;
                return vec![Effect::RequestRender];
            }
            if let Some(mut picker) = state.session_picker.take() {
                let sanitized = single_line_paste(&payload);
                if !sanitized.is_empty() {
                    picker.filter.push_str(&sanitized);
                    picker.selected = 0;
                    picker.viewport_start = 0;
                    picker.clamp_selection();
                }
                state.session_picker = Some(picker);
                state.revisions.focus += 1;
                return vec![Effect::RequestRender];
            }
            if state.effort_overlay.is_some()
                || state.mcp_overlay.is_some()
                || state.jobs_overlay.is_some()
                || state.job_exit_confirm.is_some()
            {
                return vec![Effect::RequestRender];
            }
            if let Some(stage) = state
                .login_overlay
                .as_mut()
                .map(|overlay| &mut overlay.stage)
            {
                match stage {
                    LoginStage::ApiKey(api_key) => {
                        if !api_key.push_str_bounded(&payload, 4_096) {
                            state.push_notification_with_priority(
                                "Chave de API grande demais (limite de 4096 caracteres).".into(),
                                NotificationPriority::Warning,
                            );
                        }
                        state.revisions.status += 1;
                        return vec![Effect::RequestRender];
                    }
                    LoginStage::ManualCode(code) => {
                        if !code.push_str_bounded(payload.trim(), 4_096) {
                            state.push_notification_with_priority(
                                "Código grande demais (limite de 4096 caracteres).".into(),
                                NotificationPriority::Warning,
                            );
                        }
                        state.revisions.status += 1;
                        return vec![Effect::RequestRender];
                    }
                    LoginStage::Providers => {}
                }
            }
            if paste_blocked(state) {
                return vec![Effect::RequestRender];
            }
            match state.composer.try_paste(payload) {
                Ok(_) => {
                    state.revisions.composer += 1;
                    sync_slash_suggestions(state);
                }
                Err(ComposerError::DraftTooLarge) => {
                    state.push_notification_with_priority(
                        "Rascunho grande demais (limite de 1 MiB).".into(),
                        NotificationPriority::Warning,
                    );
                    state.revisions.status += 1;
                }
            }
            vec![Effect::RequestRender]
        }
        Action::ClipboardPull { image, text } => {
            // The login API-key field is a text target: an image on the
            // clipboard must not steal its paste. Model/effort overlays and a
            // pending interaction keep the historical no-op.
            let modal = state.login_overlay.is_some()
                || state.model_overlay.is_some()
                || state.effort_overlay.is_some()
                || state.mcp_overlay.is_some()
                || state.jobs_overlay.is_some()
                || state.job_exit_confirm.is_some()
                || state.session_picker.is_some()
                || state.search.is_some()
                || state.palette_query.is_some()
                || paste_blocked(state);
            if let (Some(path), false) = (image, modal) {
                return vec![
                    Effect::Send(UiCommand::AttachImage(path)),
                    Effect::RequestRender,
                ];
            }
            match text.filter(|text| !text.is_empty()) {
                Some(text) => reduce(state, Action::Paste(text)),
                None => vec![Effect::RequestRender],
            }
        }
        Action::ClipboardImageFailed { message } => {
            state.push_notification_with_priority(message, NotificationPriority::Error);
            state.revisions.status += 1;
            vec![Effect::RequestRender]
        }
        Action::Resize => {
            clear_screen_selection(state);
            vec![Effect::RequestRender]
        }
        Action::TerminalFocus(focused) => {
            state.terminal_focused = focused;
            vec![Effect::RequestRender]
        }
        Action::HistoryRecall { older } => {
            if state.recall_prompt(older) {
                sync_slash_suggestions(state);
                // A recalled prompt is history, not an edit in progress: its
                // `@paths` must not pop the completion over the next Up.
                state.mention_suggestions = None;
            }
            vec![Effect::RequestRender]
        }
        Action::ToggleTodoDock => {
            state.todo_dock_open = !state.todo_dock_open;
            state.todo_focused = false;
            state.todo_dock_user_preference = Some(state.todo_dock_open);
            state.revisions.status += 1;
            vec![Effect::RequestRender]
        }
        Action::ToggleBlock(id) => {
            clear_screen_selection(state);
            let (changed, command) = state.activate_block(&id);
            let mut effects = command.into_iter().map(Effect::Send).collect::<Vec<_>>();
            if changed {
                effects.push(Effect::RequestRender);
            }
            effects
        }
        Action::Scroll { intent, metrics } => {
            clear_screen_selection(state);
            reduce_scroll(state, intent, &metrics, false);
            vec![Effect::RequestRender]
        }
        Action::WheelScroll { intent, metrics } => {
            clear_screen_selection(state);
            reduce_scroll(state, intent, &metrics, true);
            vec![Effect::RequestRender]
        }
        Action::InspectorScroll {
            intent,
            total_rows,
            capacity,
        } => {
            clear_screen_selection(state);
            reduce_inspector_scroll(state, intent, total_rows, capacity)
        }
        Action::ScrollApproval {
            intent,
            total_rows,
            capacity,
        } => {
            clear_screen_selection(state);
            reduce_approval_scroll(state, intent, total_rows, capacity)
        }
        Action::SetApprovalContentAccessible(accessible) => {
            if state.approval_content_accessible != accessible {
                state.approval_content_accessible = accessible;
                state.revisions.status += 1;
            }
            vec![Effect::RequestRender]
        }
        Action::ClearScreenSelection => {
            clear_screen_selection(state);
            vec![Effect::RequestRender]
        }
        Action::SyncClock(clock) => {
            state.clock = clock;
            state.prune_notifications();
            Vec::new()
        }
        Action::StatusTick(clock) if state.jobs_overlay.is_some() && state.running_jobs() > 0 => {
            state.clock = clock;
            state.prune_notifications();
            vec![Effect::Send(UiCommand::JobsRefresh), Effect::RequestRender]
        }
        Action::Tick(clock) | Action::StatusTick(clock) => {
            state.clock = clock;
            state.prune_notifications();
            vec![Effect::RequestRender]
        }
        Action::ClipboardCompleted { success } => {
            if success {
                // Repeated copies refresh one quiet confirmation, not a stack.
                state
                    .notifications
                    .retain(|notice| notice.message != "Copiado");
            }
            if success {
                state.push_notification("Copiado".into());
            } else {
                state.push_notification_with_priority(
                    "Área de transferência indisponível".into(),
                    NotificationPriority::Error,
                );
            }
            state.revisions.status += 1;
            vec![Effect::RequestRender]
        }
        Action::StartScreenSelection { x, y, area } => {
            let pos = crate::selection::ScreenPos::new(x, y);
            state.selection = area.map(|_| crate::selection::ScreenSelection {
                anchor: pos,
                head: pos,
            });
            state.selection_area = area;
            state.selection_text.clear();
            vec![Effect::RequestRender]
        }
        Action::StartPinnedScreenSelection { x, y, area, anchor } => {
            state.scroll.mode = FollowMode::Pinned(anchor);
            state.scroll.pointer = false;
            state.revisions.viewport += 1;
            reduce(state, Action::StartScreenSelection { x, y, area })
        }
        Action::UpdateScreenSelection { x, y } => {
            if let Some(selection) = &mut state.selection {
                selection.head = crate::selection::ScreenPos::new(x, y);
            }
            vec![Effect::RequestRender]
        }
        Action::FinishScreenSelection => {
            if state
                .selection
                .is_some_and(|selection| selection.is_empty())
            {
                state.selection = None;
                state.selection_area = None;
                state.selection_text.clear();
            }
            vec![Effect::RequestRender]
        }
        Action::MouseSecondary => {
            if crate::selection::has_copyable_text(&state.selection_text) {
                vec![
                    Effect::CopyToClipboard(state.selection_text.clone()),
                    Effect::RequestRender,
                ]
            } else if state.selection.is_some() {
                // An empty/invalidated drag is not a request to paste.
                vec![Effect::RequestRender]
            } else {
                vec![Effect::PasteFromClipboard]
            }
        }
        Action::RequestClipboardPaste => vec![Effect::PasteFromClipboard],
        Action::RequestShutdown => {
            if state.running_jobs() > 0 {
                state.job_exit_confirm = Some(UiCommand::Shutdown);
                return vec![Effect::RequestRender];
            }
            state.shutdown = true;
            vec![Effect::Send(UiCommand::Shutdown), Effect::RequestRender]
        }
    }
}

fn is_ctrl_c(key: &KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char('\u{3}'))
        || (matches!(key.code, KeyCode::Char('c' | 'C'))
            && key.modifiers.contains(KeyModifiers::CONTROL))
}

fn is_ctrl_v(key: &KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char('v' | 'V')) && key.modifiers.contains(KeyModifiers::CONTROL)
}

fn is_shift_insert(key: &KeyEvent) -> bool {
    key.code == KeyCode::Insert && key.modifiers.contains(KeyModifiers::SHIFT)
}

/// Shared command order and visual groups for Ctrl+P and the slash popup.
/// Selection walks commands only; headers are presentation.
/// Groups follow what a command acts on: the conversation, the run, the
/// account and its integrations, or the details of what happened.
pub const COMMAND_GROUPS: &[(&str, &[&str])] = &[
    ("help", &["/help"]),
    (
        "conversation",
        &["/new", "/resume", "/rename", "/rewind", "/compact"],
    ),
    (
        "runtime",
        &[
            "/model",
            "/model --default",
            "/image",
            "/queue",
            "/retry",
        ],
    ),
    ("account", &["/login", "/logout", "/mcp"]),
    (
        "inspect",
        &[
            "/diff",
            "/activity",
            "/session",
            "/diagnostics",
            "/jobs",
        ],
    ),
];

/// Search commands by their literal name or the visible Portuguese purpose.
/// Slash completion remains prefix-based; the palette is an intent search.
pub fn palette_matches(query: &str) -> Vec<&'static str> {
    let needle = query.trim_start_matches('/').to_lowercase();
    COMMAND_GROUPS
        .iter()
        .flat_map(|(_, commands)| commands.iter().copied())
        .filter(|command| {
            command
                .trim_start_matches('/')
                .to_lowercase()
                .contains(&needle)
                || palette_description(command)
                    .to_lowercase()
                    .contains(&needle)
        })
        .collect()
}

/// One-line purpose per palette command, shown muted next to the name so the
/// palette stays discoverable without reading docs. Vocabulary mirrors the
/// footer (`signed out`), the login modal (`Connect provider`) and the model
/// overlay (`Select model`).
pub fn palette_description(command: &str) -> &'static str {
    match command {
        "/help" => "atalhos e comandos",
        "/login" => "conectar provedor",
        "/logout" => "sair",
        "/new" => "nova sessão",
        "/resume" => "retomar sessão",
        "/rename" => "nomear esta sessão",
        "/rewind" => "voltar a um turno",
        "/queue" => "gerenciar prompts pendentes",
        "/model" => "modelo desta sessão",
        "/model --default" => "salvar modelo atual como padrão",
        "/mode" => "alternar modo",
        "/compact" => "resumir contexto",
        "/image" => "anexar imagem",
        "/mcp" => "servidores MCP",
        "/jobs" => "processos em segundo plano",
        "/diff" => "ver alterações",
        "/activity" => "ver atividade",
        "/session" => "árvore da sessão",
        "/diagnostics" => "tempos do provedor",
        "/retry" => "retomar conexão pausada",
        _ => "",
    }
}

/// Commands matching the token under edit (W7): prefix match on the text
/// after the `/`. Empty query lists every command.
pub fn slash_matches(query: &str) -> Vec<&'static str> {
    COMMAND_GROUPS
        .iter()
        .flat_map(|(_, commands)| commands.iter().copied())
        .filter(|command| command.trim_start_matches('/').starts_with(query))
        .collect()
}

pub fn is_native_slash_command(name: &str) -> bool {
    name == "models"
        || COMMAND_GROUPS
            .iter()
            .flat_map(|(_, commands)| commands.iter())
            .any(|command| command.trim_start_matches('/') == name)
}

pub(crate) fn slash_matches_with_skills(state: &AppState, query: &str) -> Vec<String> {
    let mut matches = slash_matches(query)
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    for skill in state.skill_names() {
        if is_native_slash_command(skill) {
            continue;
        }
        let command = format!("/{skill}");
        if command.trim_start_matches('/').starts_with(query) && !matches.contains(&command) {
            matches.push(command);
        }
    }
    matches
}

fn selected_skill_draft(state: &AppState, text: &str) -> bool {
    let trimmed = text.trim();
    let Some(name) = trimmed.strip_prefix('/') else {
        return false;
    };
    !name.contains(char::is_whitespace)
        && !is_native_slash_command(name)
        && state.skill_names().iter().any(|skill| skill == name)
}

/// The `/`-token under the cursor (whitespace-delimited span containing the
/// cursor), so the popup works whether the slash ends the draft or sits
/// mid-sentence. Returns the char span plus the text after `/`.
fn slash_token_span(composer: &crate::composer::Composer) -> Option<(usize, usize, String)> {
    if let Some(span) = composer.token_at_cursor('/') {
        return Some(span);
    }
    let cursor = composer.cursor();
    if cursor > composer.char_count() {
        return None;
    }
    let mut start = 0usize;
    let mut first = None;
    let mut end = None;
    let mut query = String::new();
    for (index, character) in composer.payload_chars().enumerate() {
        if index >= cursor {
            if character.is_whitespace() {
                end = Some(index);
                break;
            }
        } else if character.is_whitespace() {
            start = index + 1;
            first = None;
            query.clear();
            continue;
        }
        if index == start {
            first = Some(character);
        } else if index > start {
            query.push(character);
        }
    }
    let end = end.unwrap_or_else(|| composer.char_count());
    (first == Some('/')).then_some((start, end, query))
}

fn replace_slash_token(state: &mut AppState, command: &str) {
    let Some((start, end, _)) = slash_token_span(&state.composer) else {
        return;
    };
    let payload = state.composer.payload();
    let byte_at = |index: usize| {
        payload
            .char_indices()
            .nth(index)
            .map_or(payload.len(), |(byte, _)| byte)
    };
    let tail = &payload[byte_at(end)..];
    let needs_space = tail.is_empty() || !tail.starts_with(char::is_whitespace);
    let replacement = if needs_space {
        format!("{command} ")
    } else {
        command.to_owned()
    };
    // Preserve paste chips and undo history whenever the token sits in normal text.
    if state.composer.replace_range(start, end, &replacement) {
        return;
    }
    let mut rebuilt = String::with_capacity(payload.len() + command.len() + 1);
    rebuilt.push_str(&payload[..byte_at(start)]);
    rebuilt.push_str(&replacement);
    rebuilt.push_str(tail);
    state.composer.clear();
    state.composer.insert_text(rebuilt);
    let target = start + replacement.chars().count();
    while state.composer.cursor() > target {
        if !state.composer.move_left() {
            break;
        }
    }
}

fn has_modal_overlay(state: &AppState) -> bool {
    state.login_overlay.is_some()
        || state.effort_overlay.is_some()
        || state.model_overlay.is_some()
        || state.mcp_overlay.is_some()
        || state.jobs_overlay.is_some()
        || state.job_exit_confirm.is_some()
        || state.session_picker.is_some()
}

fn sync_slash_suggestions(state: &mut AppState) {
    if state.pending_interaction().is_some() || has_modal_overlay(state) {
        state.slash_suggestions = None;
        state.mention_suggestions = None;
        return;
    }
    state.slash_suggestions = slash_token_span(&state.composer).and_then(|(_, _, query)| {
        let commands = slash_matches_with_skills(state, &query);
        (!commands.is_empty()).then_some(crate::app::SlashSuggestions { query, selected: 0 })
    });
    state.sync_mention_suggestions();
}

/// Replaces the `@` token under edit with the chosen path and leaves the
/// cursor after the separating space. Chips elsewhere in the draft survive.
fn complete_mention(state: &mut AppState) {
    let Some(suggestions) = state.mention_suggestions.take() else {
        return;
    };
    let Some(path) = suggestions
        .matches
        .get(suggestions.selected)
        .and_then(|index| state.workspace_files.get(*index))
        .cloned()
    else {
        return;
    };
    let payload_len = state.composer.char_count();
    let tail_is_space = suggestions.end < payload_len
        && state
            .composer
            .payload_chars()
            .nth(suggestions.end)
            .is_some_and(char::is_whitespace);
    let replacement = if tail_is_space {
        format!("@{path}")
    } else {
        format!("@{path} ")
    };
    if state
        .composer
        .replace_range(suggestions.start, suggestions.end, &replacement)
    {
        if tail_is_space {
            state.composer.move_right();
        }
        state.revisions.composer += 1;
    }
}

/// `@` completion keys: arrows navigate, Tab and Enter complete (Enter never
/// sends), Esc dismisses. With no candidate yet (list still loading), only
/// Esc is claimed so Enter still submits the draft.
fn reduce_mention_key(state: &mut AppState, key: KeyEvent) -> Option<Vec<Effect>> {
    let suggestions = state.mention_suggestions.as_ref()?;
    let selected = suggestions.selected;
    let total = suggestions.matches.len();
    if key.code == KeyCode::Esc {
        state.mention_suggestions = None;
        return Some(vec![Effect::RequestRender]);
    }
    if total == 0 {
        return None;
    }
    match key.code {
        KeyCode::Up => {
            state.mention_suggestions.as_mut()?.selected = move_selection(selected, total, -1);
            state.menu_focus_at_ms = Some(state.clock.elapsed_ms);
        }
        KeyCode::Down => {
            state.mention_suggestions.as_mut()?.selected = move_selection(selected, total, 1);
            state.menu_focus_at_ms = Some(state.clock.elapsed_ms);
        }
        KeyCode::Home => {
            state.mention_suggestions.as_mut()?.selected = 0;
            state.menu_focus_at_ms = Some(state.clock.elapsed_ms);
        }
        KeyCode::End => {
            state.mention_suggestions.as_mut()?.selected = total - 1;
            state.menu_focus_at_ms = Some(state.clock.elapsed_ms);
        }
        KeyCode::Tab | KeyCode::Enter => complete_mention(state),
        _ => return None,
    }
    Some(vec![Effect::RequestRender])
}

/// Slash autocomplete key handling (W7): arrows navigate, Tab completes into
/// the draft, Enter completes and executes, Esc dismisses. Any other key
/// falls through to normal composer editing (which re-syncs the popup).
fn reduce_slash_key(state: &mut AppState, key: KeyEvent) -> Option<Vec<Effect>> {
    let suggestions = state.slash_suggestions.as_ref()?;
    let selected = suggestions.selected;
    let matches = slash_matches_with_skills(state, &suggestions.query);
    let effects = match key.code {
        KeyCode::Up => {
            state.slash_suggestions.as_mut()?.selected =
                move_selection(selected, matches.len(), -1);
            state.menu_focus_at_ms = Some(state.clock.elapsed_ms);
            vec![Effect::RequestRender]
        }
        KeyCode::Down => {
            state.slash_suggestions.as_mut()?.selected = move_selection(selected, matches.len(), 1);
            state.menu_focus_at_ms = Some(state.clock.elapsed_ms);
            vec![Effect::RequestRender]
        }
        KeyCode::Home => {
            state.slash_suggestions.as_mut()?.selected = 0;
            state.menu_focus_at_ms = Some(state.clock.elapsed_ms);
            vec![Effect::RequestRender]
        }
        KeyCode::End => {
            state.slash_suggestions.as_mut()?.selected = matches.len().saturating_sub(1);
            state.menu_focus_at_ms = Some(state.clock.elapsed_ms);
            vec![Effect::RequestRender]
        }
        KeyCode::Tab => {
            if let Some(command) = matches.get(selected) {
                replace_slash_token(state, command);
                state.slash_suggestions = None;
                state.mention_suggestions = None;
                state.revisions.composer += 1;
            }
            vec![Effect::RequestRender]
        }
        KeyCode::Esc => {
            state.slash_suggestions = None;
            state.mention_suggestions = None;
            vec![Effect::RequestRender]
        }
        KeyCode::Enter => {
            let selected_is_skill = matches
                .get(selected)
                .is_some_and(|command| !is_native_slash_command(command.trim_start_matches('/')));
            if let Some(command) = matches.get(selected) {
                replace_slash_token(state, command);
            }
            state.slash_suggestions = None;
            state.mention_suggestions = None;
            if state.working && selected_is_skill {
                return Some(enqueue_queued(state));
            }
            if state.working && session_command(state.composer.payload().trim()) {
                state.push_notification(
                    "Há uma execução ativa; aguarde ou cancele antes de retomar".into(),
                );
                state.revisions.status += 1;
                return Some(vec![Effect::RequestRender]);
            }
            submit_composer(state)
        }
        _ => return None,
    };
    Some(effects)
}

/// G244 (§7.4): while a run is active, Submit/Steer deliver the draft to
/// the live run at the next turn boundary; the worker shows it as a user
/// message (`UserMessageAdded`) and refunds it to the queue if the run
/// ended first.
fn steer_active(state: &mut AppState) -> Vec<Effect> {
    let prompt = state.composer.payload();
    if prompt.trim().is_empty() {
        return vec![];
    }
    if session_command(prompt.trim()) {
        state.push_notification(
            "Comandos de sessão exigem uma execução inativa; aguarde ou cancele".into(),
        );
        state.revisions.status += 1;
        return vec![Effect::RequestRender];
    }
    if user_shell_body(prompt.trim()).is_some() {
        state.push_notification(
            "Comandos com ! rodam só sem execução ativa; aguarde ou cancele".into(),
        );
        state.revisions.status += 1;
        return vec![Effect::RequestRender];
    }
    state.remember_prompt(&prompt);
    state.composer.clear();
    state.slash_suggestions = None;
    state.mention_suggestions = None;
    vec![Effect::Send(UiCommand::Steer(prompt))]
}

/// G244 (§7.4): while a run is active, a skill selection (or a queue
/// recovery) enqueues the draft as a visible `QueuedUser` block (FIFO).
/// Drained one-prompt-per-run by `UiEventReceived`.
fn enqueue_queued(state: &mut AppState) -> Vec<Effect> {
    let prompt = state.composer.payload();
    if prompt.trim().is_empty() {
        return vec![];
    }
    if session_command(prompt.trim()) {
        state.push_notification(
            "Comandos de sessão exigem uma execução inativa; aguarde ou cancele".into(),
        );
        state.revisions.status += 1;
        return vec![Effect::RequestRender];
    }
    if user_shell_body(prompt.trim()).is_some() {
        state.push_notification(
            "Comandos com ! rodam só sem execução ativa; aguarde ou cancele".into(),
        );
        state.revisions.status += 1;
        return vec![Effect::RequestRender];
    }
    if state.queued_prompts.len() >= MAX_QUEUED_PROMPTS {
        state.push_notification_with_priority(
            format!("Fila de prompts cheia ({MAX_QUEUED_PROMPTS})."),
            NotificationPriority::Warning,
        );
        return vec![Effect::RequestRender];
    }
    state.remember_prompt(&prompt);
    state.composer.clear();
    state.slash_suggestions = None;
    state.mention_suggestions = None;
    state.enqueue_queued_prompt(prompt);
    vec![Effect::RequestRender]
}

/// G220: a pending approval or structured question owns the keyboard, so paste
/// never edits the composer underneath it.
fn paste_blocked(state: &AppState) -> bool {
    state.pending_interaction().is_some_and(|interaction| {
        interaction.response_pending
            || matches!(&interaction.kind, InteractionRequestKind::Approval { .. })
            || matches!(
                &interaction.kind,
                InteractionRequestKind::Question { options, .. }
                    if !options.is_empty() && !interaction.custom_question_answer
            )
    })
}

fn reduce_key(state: &mut AppState, key: KeyEvent) -> Vec<Effect> {
    if let Some(command) = state.job_exit_confirm.clone() {
        if key.code == KeyCode::Esc || is_ctrl_c(&key) {
            state.job_exit_confirm = None;
            return vec![Effect::RequestRender];
        }
        if key.code == KeyCode::Enter {
            state.job_exit_confirm = None;
            if command == UiCommand::Shutdown {
                state.shutdown = true;
            }
            return vec![Effect::Send(command), Effect::RequestRender];
        }
        return vec![];
    }
    if state.jobs_overlay.is_some() {
        if is_ctrl_c(&key) {
            return reduce_jobs_key(state, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        }
        return reduce_jobs_key(state, key);
    }
    // The /mcp sign-in panel owns the keyboard, Ctrl+C included (it cancels
    // the sign-in instead of aborting a run or quitting).
    if state
        .mcp_overlay
        .as_ref()
        .is_some_and(|overlay| overlay.signin.is_some())
    {
        return reduce_mcp_signin_key(state, key);
    }
    // G250: Ctrl+P must not open the palette over a stacked modal (login,
    // effort, model) — those gates dispatch first, so add the guard here.
    // A pending interaction owns the keyboard (G220/§16.4): palette, search,
    // inspector and overlays must not open on top of it.
    let interaction_pending = state.pending_interaction().is_some();
    let overlays_open = has_modal_overlay(state) || interaction_pending;
    if is_ctrl_c(&key) && crate::selection::has_copyable_text(&state.selection_text) {
        return vec![
            Effect::CopyToClipboard(state.selection_text.clone()),
            Effect::RequestRender,
        ];
    }
    if is_ctrl_c(&key) && state.selection.is_some() {
        return vec![Effect::RequestRender];
    }
    if is_ctrl_v(&key) || is_shift_insert(&key) {
        return vec![Effect::PasteFromClipboard];
    }
    if is_ctrl_c(&key) {
        if state.palette_query.take().is_some() {
            state.revisions.focus += 1;
            return vec![Effect::RequestRender];
        }
        if state.search.take().is_some() {
            state.revisions.focus += 1;
            return vec![Effect::RequestRender];
        }
        if state.login_overlay.is_some() {
            return reduce_login_key(state, key);
        }
        if state.effort_overlay.take().is_some() {
            state.revisions.status += 1;
            return vec![Effect::RequestRender];
        }
        if state.model_overlay.take().is_some() {
            state.revisions.status += 1;
            return vec![Effect::RequestRender];
        }
        if state.mcp_overlay.is_some() {
            return reduce_mcp_key(state, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        }
        if state.session_picker.take().is_some() {
            state.revisions.focus += 1;
            return vec![Effect::RequestRender];
        }
        if state.slash_suggestions.take().is_some() || state.mention_suggestions.take().is_some() {
            state.revisions.focus += 1;
            return vec![Effect::RequestRender];
        }
        if state.inspector.active.is_some() && state.inspector.focused {
            state.inspector.focused = false;
            state.revisions.focus += 1;
            return vec![Effect::RequestRender];
        }
        if state.prompt_is_busy() {
            return state.cancel_prompt_preparation().map_or_else(
                || vec![Effect::RequestRender],
                |admission| {
                    vec![
                        Effect::Send(UiCommand::CancelPromptPreparation { admission }),
                        Effect::RequestRender,
                    ]
                },
            );
        }
        if state.working {
            state.request_cancel_active_run();
            return vec![Effect::Send(UiCommand::CancelRun), Effect::RequestRender];
        }
        if state.user_shell.is_some() {
            return vec![Effect::Send(UiCommand::CancelRun), Effect::RequestRender];
        }
        if state.composer.payload().is_empty() {
            return reduce(state, Action::RequestShutdown);
        }
        state.composer.clear();
        state.slash_suggestions = None;
        state.mention_suggestions = None;
        state.revisions.content += 1;
        return vec![Effect::RequestRender];
    }
    // Command palette (§15.7-style overlay): Ctrl+P or F1 toggles; typing filters;
    // Enter submits the top match as a composer submission.
    if ((key.code == KeyCode::Char('p') && key.modifiers.contains(KeyModifiers::CONTROL))
        || (key.code == KeyCode::F(1) && key.modifiers == KeyModifiers::NONE))
        && !overlays_open
    {
        state.palette_query = match state.palette_query.take() {
            Some(_) => None,
            None => {
                state.palette_selected = 0;
                state.palette_viewport_start = 0;
                state.menu_focus_at_ms = Some(state.clock.elapsed_ms);
                Some(String::new())
            }
        };
        state.revisions.focus += 1;
        return vec![Effect::RequestRender];
    }
    if state.palette_query.is_some() {
        return reduce_palette_key(state, key);
    }
    if key.code == KeyCode::Char('f')
        && key.modifiers.contains(KeyModifiers::CONTROL)
        && !overlays_open
    {
        state.search = state.search.take().is_none().then(SearchState::default);
        state.inspector.active = None;
        state.slash_suggestions = None;
        state.mention_suggestions = None;
        state.revisions.focus += 1;
        return vec![Effect::RequestRender];
    }
    if state.search.is_some() {
        return reduce_search_key(state, key);
    }
    if state.login_overlay.is_some() {
        return reduce_login_key(state, key);
    }
    // Effort sits on top of the model overlay (G239): keeping the parent
    // alive lets Esc return with selection, filter and folds intact.
    if state.effort_overlay.is_some() {
        return reduce_effort_key(state, key);
    }
    if state.model_overlay.is_some() {
        return reduce_model_key(state, key);
    }
    if state.mcp_overlay.is_some() {
        return reduce_mcp_key(state, key);
    }
    if state.session_picker.is_some() {
        return reduce_session_picker_key(state, key);
    }
    if state.slash_suggestions.is_some() {
        if let Some(effects) = reduce_slash_key(state, key) {
            return effects;
        }
    }
    if state.mention_suggestions.is_some() {
        if let Some(effects) = reduce_mention_key(state, key) {
            return effects;
        }
    }
    if key.code == KeyCode::F(6)
        && key.modifiers == KeyModifiers::NONE
        && state.inspector.active.is_some()
        && !state.inspector.focused
        && !interaction_pending
    {
        state.inspector.focused = true;
        state.revisions.focus += 1;
        return vec![Effect::RequestRender];
    }
    if state.inspector.active.is_some() && state.inspector.focused {
        if let Some(effects) = reduce_inspector_key(state, key) {
            return effects;
        }
    }
    let inspector = if !interaction_pending && key.modifiers.contains(KeyModifiers::CONTROL) {
        match key.code {
            KeyCode::Char('d') => Some(InspectorKind::Diff),
            KeyCode::Char('j') => Some(InspectorKind::Activity),
            KeyCode::Char('r') => Some(InspectorKind::SessionTree),
            KeyCode::Char('g') => Some(InspectorKind::Diagnostics),
            _ => None,
        }
    } else {
        None
    };
    if let Some(kind) = inspector {
        state.search = None;
        state.inspector.toggle(kind);
        state.revisions.focus += 1;
        return vec![Effect::RequestRender];
    }
    if key.code == KeyCode::Char('y') && key.modifiers.contains(KeyModifiers::CONTROL) {
        // A view resting on a block folded into its turn's work (a search
        // hit) copies that block's own text; the row stands for it on screen.
        let folded = match &state.scroll.mode {
            FollowMode::Pinned(anchor) if !state.scroll.pointer => state
                .blocks()
                .iter()
                .enumerate()
                .find(|(_, block)| block.id == anchor.block_id)
                .filter(|(index, _)| {
                    crate::work::collapsed_row_over(state.blocks(), *index).is_some()
                })
                .and_then(|(_, block)| copyable_block_text(block)),
            _ => None,
        };
        let selected = folded.or_else(|| {
            state.selected_block_id().and_then(|id| {
                state
                    .blocks()
                    .iter()
                    .find(|block| &block.id == id)
                    .and_then(copyable_block_text)
            })
        });
        let text = selected.or_else(|| {
            state
                .blocks()
                .iter()
                .rev()
                .find_map(|block| match block.kind() {
                    BlockKind::Assistant(text) => Some(text.clone()),
                    _ => None,
                })
        });
        return text.map_or_else(
            || {
                state.push_notification("Nada para copiar".into());
                state.revisions.status += 1;
                vec![Effect::RequestRender]
            },
            |text| vec![Effect::CopyToClipboard(text), Effect::RequestRender],
        );
    }
    if key.code == KeyCode::Esc && state.inspector.active.take().is_some() {
        state.inspector.focused = false;
        state.revisions.focus += 1;
        return vec![Effect::RequestRender];
    }
    // G250: spec §17.2 bindings that were missing. Ctrl+L opens the model
    // overlay (same as /model); Ctrl+T toggles the Todo dock. Both sit after
    // the overlay gates, so they never fire beneath a stacked modal.
    if key.code == KeyCode::Char('l')
        && key.modifiers.contains(KeyModifiers::CONTROL)
        && !interaction_pending
    {
        let mut effects = open_model_overlay(state);
        effects.push(Effect::RequestRender);
        return effects;
    }
    if key.code == KeyCode::Char('t') && key.modifiers.contains(KeyModifiers::CONTROL) {
        return reduce(state, Action::ToggleTodoDock);
    }
    if !interaction_pending && state.inspector.active.is_none() {
        if key.code == KeyCode::Char('t')
            && key.modifiers == KeyModifiers::ALT
            && !state.todo_items.is_empty()
        {
            state.todo_focused = !state.todo_focused;
            state.todo_dock_open = true;
            state.todo_dock_user_preference = Some(true);
            state.revisions.focus += 1;
            return vec![Effect::RequestRender];
        }
        if state.todo_focused {
            return reduce_todo_key(state, key);
        }
    }
    if let Some(effects) = reduce_interaction_key(state, key) {
        return effects;
    }
    if key.code == KeyCode::Esc && state.prompt_is_busy() {
        return state.cancel_prompt_preparation().map_or_else(
            || vec![Effect::RequestRender],
            |admission| {
                vec![
                    Effect::Send(UiCommand::CancelPromptPreparation { admission }),
                    Effect::RequestRender,
                ]
            },
        );
    }
    if key.code == KeyCode::Esc && state.working {
        state.request_cancel_active_run();
        return vec![Effect::Send(UiCommand::CancelRun), Effect::RequestRender];
    }
    if key.code == KeyCode::Esc && state.user_shell.is_some() {
        return vec![Effect::Send(UiCommand::CancelRun), Effect::RequestRender];
    }
    if key.code == KeyCode::Enter
        && key.kind == KeyEventKind::Press
        && key.modifiers == KeyModifiers::NONE
        && state.composer.is_empty()
    {
        if let Some(id) = state.selected_block_id().cloned() {
            return reduce(state, Action::ToggleBlock(id));
        }
    }
    if key.code == KeyCode::Enter
        && key.kind == KeyEventKind::Press
        && (state.working || state.prompt_is_busy())
        && state.composer.payload().trim() == "/resume"
    {
        state
            .push_notification("Há uma execução ativa; aguarde ou cancele antes de retomar".into());
        state.revisions.status += 1;
        return vec![Effect::RequestRender];
    }
    if key.code == KeyCode::Enter
        && key.kind == KeyEventKind::Press
        && (state.working || state.prompt_is_busy())
        && state.composer.payload().trim().starts_with("/queue")
    {
        return submit_composer(state);
    }
    // Native slash commands that stay local or hit the worker's read-only
    // arms must not queue as prompt text mid-run: /compact defers to a safe
    // boundary; /mcp opens the overlay (its mutating UiCommands are rejected
    // by the active-run catch-all with a notification).
    if key.code == KeyCode::Enter
        && key.kind == KeyEventKind::Press
        && (state.working || state.prompt_is_busy())
    {
        let payload = state.composer.payload();
        let payload = payload.trim();
        if payload == "/retry"
            || payload == "/model --default"
            || payload.starts_with("/compact")
            || payload == "/jobs"
            || payload.starts_with("!&")
            || payload == "/mcp"
            || payload.starts_with("/mcp ")
        {
            return submit_composer(state);
        }
    }
    match classify_enter(normalize(key), state.working || state.prompt_is_busy()) {
        EnterIntent::Submit if state.working || state.prompt_is_busy() => {
            return steer_active(state)
        }
        EnterIntent::Submit => return submit_composer(state),
        EnterIntent::Steer => return steer_active(state),
        EnterIntent::Newline => {
            state.composer.insert_text("\n");
            state.revisions.composer += 1;
            sync_slash_suggestions(state);
            return vec![Effect::RequestRender];
        }
        EnterIntent::Ignore => {}
    }
    match key.code {
        KeyCode::Char('z' | 'Z')
            if key.modifiers.contains(KeyModifiers::CONTROL)
                && !key.modifiers.contains(KeyModifiers::ALT) =>
        {
            let changed = if key.modifiers.contains(KeyModifiers::SHIFT) {
                state.composer.redo()
            } else {
                state.composer.undo()
            };
            if changed {
                state.revisions.composer += 1;
                sync_slash_suggestions(state);
            }
        }
        KeyCode::Left | KeyCode::Right
            if key.modifiers.contains(KeyModifiers::CONTROL)
                && !key.modifiers.contains(KeyModifiers::ALT) =>
        {
            if state.composer.move_word(key.code == KeyCode::Right) {
                state.revisions.focus += 1;
                sync_slash_suggestions(state);
            }
        }
        KeyCode::Backspace | KeyCode::Delete
            if key.modifiers.contains(KeyModifiers::CONTROL)
                && !key.modifiers.contains(KeyModifiers::ALT) =>
        {
            if state.composer.delete_word(key.code == KeyCode::Delete) {
                state.revisions.composer += 1;
                sync_slash_suggestions(state);
            }
        }
        KeyCode::Char(character)
            if !key.modifiers.contains(KeyModifiers::CONTROL)
                || key.modifiers.contains(KeyModifiers::ALT) =>
        {
            // G245: a draft over the 1 MiB limit is reported, not silently
            // dropped (mirrors the paste arm).
            if state
                .composer
                .try_insert_text(character.to_string())
                .is_err()
            {
                state.push_notification_with_priority(
                    "Rascunho grande demais (limite de 1 MiB).".into(),
                    NotificationPriority::Warning,
                );
                state.revisions.status += 1;
            }
            state.revisions.composer += 1;
            sync_slash_suggestions(state);
        }
        KeyCode::Backspace if state.composer.backspace() => {
            state.revisions.composer += 1;
            sync_slash_suggestions(state);
        }
        KeyCode::Delete if state.composer.delete() => {
            state.revisions.composer += 1;
            sync_slash_suggestions(state);
        }
        KeyCode::Left if state.composer.move_left() => {
            state.revisions.focus += 1;
            sync_slash_suggestions(state);
        }
        KeyCode::Right if state.composer.move_right() => {
            state.revisions.focus += 1;
            sync_slash_suggestions(state);
        }
        KeyCode::Up if state.composer.move_up() => {
            state.revisions.focus += 1;
            sync_slash_suggestions(state);
        }
        KeyCode::Down if state.composer.move_down() => {
            state.revisions.focus += 1;
            sync_slash_suggestions(state);
        }
        KeyCode::Home if state.composer.move_home() => {
            state.revisions.focus += 1;
            sync_slash_suggestions(state);
        }
        KeyCode::End if state.composer.move_end() => {
            state.revisions.focus += 1;
            sync_slash_suggestions(state);
        }
        _ => {}
    }
    vec![Effect::RequestRender]
}

fn reduce_todo_key(state: &mut AppState, key: KeyEvent) -> Vec<Effect> {
    let indices = crate::todo::ordered_indices(state);
    let current = indices
        .iter()
        .position(|index| *index == state.todo_selected)
        .unwrap_or(0);
    let last = indices.len().saturating_sub(1);
    let next = match key.code {
        KeyCode::Up => current.saturating_sub(1),
        KeyCode::Down => current.saturating_add(1).min(last),
        KeyCode::PageUp => current.saturating_sub(4),
        KeyCode::PageDown => current.saturating_add(4).min(last),
        KeyCode::Home => 0,
        KeyCode::End => last,
        KeyCode::Left => {
            state.todo_title_offset = state.todo_title_offset.saturating_sub(8);
            current
        }
        KeyCode::Right => {
            let length = state.todo_items.get(state.todo_selected).map_or(0, |item| {
                crate::todo::title(&crate::todo::item_text(item))
                    .graphemes(true)
                    .count()
            });
            state.todo_title_offset = state
                .todo_title_offset
                .saturating_add(8)
                .min(length.saturating_sub(1));
            current
        }
        KeyCode::Esc => {
            state.todo_focused = false;
            state.todo_dock_open = false;
            state.todo_dock_user_preference = Some(false);
            current
        }
        KeyCode::Tab | KeyCode::Enter => {
            state.todo_focused = false;
            current
        }
        _ => return vec![],
    };
    if next != current {
        state.todo_title_offset = 0;
    }
    if let Some(index) = indices.get(next) {
        state.todo_selected = *index;
    }
    state.revisions.focus += 1;
    vec![Effect::RequestRender]
}

fn copyable_block_text(block: &crate::block::Block) -> Option<String> {
    match block.kind() {
        BlockKind::User(text)
        | BlockKind::Assistant(text)
        | BlockKind::Thinking(text)
        | BlockKind::System(text)
        | BlockKind::Error(text)
        | BlockKind::Activity(text)
        | BlockKind::QueuedUser(text) => Some(text.clone()),
        BlockKind::Receipt(receipt) => Some(receipt.summary()),
        BlockKind::Work(work) => Some(work.summary()),
        BlockKind::Tool(tool) => (!tool.materialized_output.is_empty())
            .then(|| tool.materialized_output.clone())
            .or_else(|| (!tool.preview.is_empty()).then(|| tool.preview.clone())),
        BlockKind::InteractionRequest(request) => Some(request.display_text()),
    }
}

fn reduce_inspector_key(state: &mut AppState, key: KeyEvent) -> Option<Vec<Effect>> {
    let kind = state.inspector.active?;
    if !state.inspector.focused {
        return None;
    }
    match key.code {
        KeyCode::Esc => {
            state.inspector.active = None;
            state.inspector.focused = false;
            state.inspector.scroll.top();
        }
        KeyCode::Tab | KeyCode::F(6) if key.modifiers.is_empty() => {
            state.inspector.focused = false;
        }
        // One Detalhes panel: ←→ move between its tabs.
        KeyCode::Left | KeyCode::Right if key.modifiers.is_empty() => {
            state.inspector.active = Some(kind.step(key.code == KeyCode::Right));
            state.inspector.scroll = crate::inspector::InspectorScroll::default();
        }
        KeyCode::Up => state.inspector.scroll.up(1),
        KeyCode::Down => state.inspector.scroll.down(1),
        KeyCode::PageUp => state.inspector.scroll.up(PICKER_NOMINAL_CAPACITY),
        KeyCode::PageDown => state.inspector.scroll.down(PICKER_NOMINAL_CAPACITY),
        KeyCode::Home => state.inspector.scroll.top(),
        KeyCode::End => state.inspector.scroll.end(),
        // Global inspector/mode/copy shortcuts pass through; plain typing is
        // swallowed while the inspector holds focus so it never leaks into the
        // composer.
        KeyCode::Char('d' | 'j' | 'r' | 'g' | 'y' | 't' | 'l')
            if key.modifiers.contains(KeyModifiers::CONTROL) =>
        {
            return None;
        }
        _ => return Some(Vec::new()),
    }
    state.revisions.focus += 1;
    Some(vec![Effect::RequestRender])
}

fn reduce_inspector_scroll(
    state: &mut AppState,
    intent: ScrollIntent,
    total_rows: usize,
    capacity: usize,
) -> Vec<Effect> {
    if state.inspector.active.is_none() {
        return Vec::new();
    }
    match intent {
        ScrollIntent::Up => state.inspector.scroll.up_bounded(1, total_rows, capacity),
        ScrollIntent::Down => state.inspector.scroll.down_bounded(1, total_rows, capacity),
        ScrollIntent::PageUp => {
            state
                .inspector
                .scroll
                .up_bounded(PICKER_NOMINAL_CAPACITY, total_rows, capacity)
        }
        ScrollIntent::PageDown => {
            state
                .inspector
                .scroll
                .down_bounded(PICKER_NOMINAL_CAPACITY, total_rows, capacity)
        }
        ScrollIntent::Top => state.inspector.scroll.top(),
        ScrollIntent::LiveEdge => state.inspector.scroll.end(),
    }
    state.revisions.focus += 1;
    vec![Effect::RequestRender]
}

fn reduce_approval_scroll(
    state: &mut AppState,
    intent: ScrollIntent,
    total_rows: usize,
    capacity: usize,
) -> Vec<Effect> {
    if state.pending_interaction().is_none() {
        return Vec::new();
    }
    match intent {
        ScrollIntent::Up => state.approval_scroll.up_bounded(1, total_rows, capacity),
        ScrollIntent::Down => state.approval_scroll.down_bounded(1, total_rows, capacity),
        ScrollIntent::PageUp => {
            state
                .approval_scroll
                .up_bounded(PICKER_NOMINAL_CAPACITY, total_rows, capacity)
        }
        ScrollIntent::PageDown => {
            state
                .approval_scroll
                .down_bounded(PICKER_NOMINAL_CAPACITY, total_rows, capacity)
        }
        ScrollIntent::Top => state.approval_scroll.top(),
        ScrollIntent::LiveEdge => state.approval_scroll.end(),
    }
    state.revisions.focus += 1;
    vec![Effect::RequestRender]
}

fn reduce_search_key(state: &mut AppState, key: KeyEvent) -> Vec<Effect> {
    let mut search = state.search.take().unwrap_or_default();
    match key.code {
        KeyCode::Esc => {
            state.revisions.focus += 1;
            return vec![Effect::RequestRender];
        }
        KeyCode::Tab => {
            search.filter = search.filter.next();
            search.selected = 0;
        }
        KeyCode::Backspace => {
            search.query.pop();
            search.selected = 0;
        }
        KeyCode::Char(character)
            if !character.is_control()
                && (!key.modifiers.contains(KeyModifiers::CONTROL)
                    || key.modifiers.contains(KeyModifiers::ALT)) =>
        {
            search.query.push(character);
            search.selected = 0;
        }
        _ => {}
    }
    // One transcript scan per key: match navigation and pinning share it
    // (navigation used to rescan the identical query a second time).
    let matches = search_match_indices_filtered(state.blocks(), &search.query, search.filter);
    match key.code {
        KeyCode::Enter | KeyCode::Down if !matches.is_empty() => {
            search.selected = (search.selected + 1) % matches.len();
        }
        KeyCode::Up if !matches.is_empty() => {
            search.selected = search.selected.checked_sub(1).unwrap_or(matches.len() - 1);
        }
        _ => {}
    }
    if matches.is_empty() {
        search.selected = 0;
    } else if search.selected >= matches.len() {
        search.selected = matches.len() - 1;
    }
    if let Some(index) = matches.get(search.selected).copied() {
        state.scroll.mode = FollowMode::Pinned(ScrollAnchor {
            block_id: state.blocks()[index].id.clone(),
            row_offset: 0,
        });
        state.scroll.pointer = false;
        state.revisions.viewport += 1;
    }
    state.search = Some(search);
    state.revisions.focus += 1;
    vec![Effect::RequestRender]
}

fn reduce_interaction_key(state: &mut AppState, key: KeyEvent) -> Option<Vec<Effect>> {
    let interaction = state.pending_interaction()?.clone();
    if interaction.response_pending {
        return Some(Vec::new());
    }
    match interaction.kind {
        InteractionRequestKind::Input { .. }
            if key.code == KeyCode::Enter
                && key.kind == KeyEventKind::Press
                && key.modifiers == KeyModifiers::NONE =>
        {
            Some(submit_pending_input(state))
        }
        InteractionRequestKind::Approval { .. }
            if key.modifiers == KeyModifiers::NONE
                && matches!(key.code, KeyCode::Char('y' | 'Y' | 'n' | 'N')) =>
        {
            if key.kind != KeyEventKind::Press {
                return Some(Vec::new());
            }
            if !state.approval_content_accessible {
                return Some(vec![Effect::RequestRender]);
            }
            let approved = matches!(key.code, KeyCode::Char('y' | 'Y'));
            if !state.mark_interaction_response_pending(&interaction.request_id) {
                return Some(vec![Effect::RequestRender]);
            }
            let command = if approved {
                UiCommand::Approve {
                    request_id: interaction.request_id,
                }
            } else {
                UiCommand::Reject {
                    request_id: interaction.request_id,
                }
            };
            Some(vec![Effect::Send(command), Effect::RequestRender])
        }
        InteractionRequestKind::Approval { .. }
            if key.code == KeyCode::Esc && key.modifiers == KeyModifiers::NONE =>
        {
            if key.kind != KeyEventKind::Press || !state.approval_content_accessible {
                return Some(vec![Effect::RequestRender]);
            }
            if !state.mark_interaction_response_pending(&interaction.request_id) {
                return Some(vec![Effect::RequestRender]);
            }
            Some(vec![
                Effect::Send(UiCommand::Reject {
                    request_id: interaction.request_id,
                }),
                Effect::RequestRender,
            ])
        }
        InteractionRequestKind::Approval { .. }
            if key.code == KeyCode::Enter && key.modifiers == KeyModifiers::NONE =>
        {
            Some(vec![Effect::RequestRender])
        }
        InteractionRequestKind::Approval { .. } => Some(Vec::new()),
        InteractionRequestKind::Question { ref options, .. }
            if key.code == KeyCode::Esc
                && key.modifiers == KeyModifiers::NONE
                && interaction.custom_question_answer
                && !options.is_empty() =>
        {
            state.deactivate_custom_question_answer(&interaction.request_id);
            Some(vec![Effect::RequestRender])
        }
        InteractionRequestKind::Question { .. }
            if key.kind == KeyEventKind::Press
                && key.modifiers == KeyModifiers::NONE
                && matches!(key.code, KeyCode::Up | KeyCode::Down) =>
        {
            state.move_question_selection(&interaction.request_id, key.code == KeyCode::Down);
            Some(vec![Effect::RequestRender])
        }
        InteractionRequestKind::Question { ref options, .. }
            if key.kind == KeyEventKind::Press
                && key.modifiers == KeyModifiers::NONE
                && matches!(key.code, KeyCode::Char('1'..='9'))
                && !interaction.custom_question_answer =>
        {
            let KeyCode::Char(digit) = key.code else {
                return Some(Vec::new());
            };
            let index = digit.to_digit(10).unwrap_or_default() as usize - 1;
            if index < options.len() {
                state.select_question_option(&interaction.request_id, index);
            }
            Some(vec![Effect::RequestRender])
        }
        InteractionRequestKind::Question { options, .. }
            if key.code == KeyCode::Enter
                && key.kind == KeyEventKind::Press
                && key.modifiers == KeyModifiers::NONE =>
        {
            if options.is_empty() || interaction.custom_question_answer {
                return Some(submit_pending_question_custom(state));
            }
            if interaction.selected_question_option == options.len() {
                state.activate_custom_question_answer(&interaction.request_id);
                return Some(vec![Effect::RequestRender]);
            }
            let index = interaction.selected_question_option;
            let Some(option) = options.get(index) else {
                return Some(vec![Effect::RequestRender]);
            };
            let Ok(answer) = slim_core::QuestionAnswer::option(index, option.label.clone()) else {
                return Some(vec![Effect::RequestRender]);
            };
            if !state.mark_interaction_response_pending(&interaction.request_id) {
                return Some(vec![Effect::RequestRender]);
            }
            state.record_question_answer(&interaction.request_id, option.label.clone());
            Some(vec![
                Effect::Send(UiCommand::AnswerQuestion {
                    request_id: interaction.request_id,
                    answer,
                }),
                Effect::RequestRender,
            ])
        }
        InteractionRequestKind::Question { options, .. }
            if options.is_empty() || interaction.custom_question_answer =>
        {
            None
        }
        InteractionRequestKind::Question { .. } => Some(Vec::new()),
        _ => None,
    }
}

fn submit_pending_question_custom(state: &mut AppState) -> Vec<Effect> {
    let Some(interaction) = state.pending_interaction().cloned() else {
        return vec![Effect::RequestRender];
    };
    if !matches!(interaction.kind, InteractionRequestKind::Question { .. })
        || interaction.response_pending
    {
        return vec![Effect::RequestRender];
    }
    let Ok(answer) = slim_core::QuestionAnswer::custom(state.composer.payload().trim().to_owned())
    else {
        return vec![Effect::RequestRender];
    };
    if !state.mark_interaction_response_pending(&interaction.request_id) {
        return vec![Effect::RequestRender];
    }
    let submitted = state.composer.payload().trim().to_owned();
    state.record_question_answer(&interaction.request_id, submitted);
    state.composer.clear();
    state.slash_suggestions = None;
    state.mention_suggestions = None;
    state.revisions.content += 1;
    vec![
        Effect::Send(UiCommand::AnswerQuestion {
            request_id: interaction.request_id,
            answer,
        }),
        Effect::RequestRender,
    ]
}

fn submit_pending_input(state: &mut AppState) -> Vec<Effect> {
    let Some(interaction) = state.pending_interaction().cloned() else {
        return vec![Effect::RequestRender];
    };
    if !matches!(interaction.kind, InteractionRequestKind::Input { .. })
        || interaction.response_pending
    {
        return vec![Effect::RequestRender];
    }
    let answer = state.composer.payload();
    if answer.trim().is_empty() {
        return vec![Effect::RequestRender];
    }
    if !state.mark_interaction_response_pending(&interaction.request_id) {
        return vec![Effect::RequestRender];
    }
    state.composer.clear();
    state.slash_suggestions = None;
    state.mention_suggestions = None;
    state.revisions.content += 1;
    vec![
        Effect::Send(UiCommand::AnswerInput {
            request_id: interaction.request_id,
            answer,
        }),
        Effect::RequestRender,
    ]
}

/// G250: opens the grouped model overlay (both catalogs) and requests a
/// refresh of each. Backs both `/model`/`/models` and the Ctrl+L shortcut so
/// the two entry points stay in lockstep.
fn open_model_overlay(state: &mut AppState) -> Vec<Effect> {
    // Unified grouped overlay: both provider catalogs are always
    // listed; selecting a model of a non-connected provider is
    // rejected by the CLI handler with a notification.
    state.effort_overlay = None;
    state.slash_suggestions = None;
    state.mention_suggestions = None;
    let mut overlay =
        ModelOverlay::for_current(&state.model, state.auth_provider, &state.model_catalogs());
    overlay.pending_fast = state.codex_fast;
    state.model_overlay = Some(overlay);
    state.menu_focus_at_ms = Some(state.clock.elapsed_ms);
    state.revisions.status += 1;
    vec![
        Effect::Send(UiCommand::RefreshModels {
            provider: LoginProvider::OpenAiCodex,
        }),
        Effect::Send(UiCommand::RefreshModels {
            provider: LoginProvider::OpenCodeGo,
        }),
        Effect::Send(UiCommand::RefreshModels {
            provider: LoginProvider::ClinePass,
        }),
        Effect::Send(UiCommand::RefreshModels {
            provider: LoginProvider::CommandCode,
        }),
        Effect::Send(UiCommand::RefreshModels {
            provider: LoginProvider::OpenCodeZen,
        }),
        Effect::Send(UiCommand::RefreshModels {
            provider: LoginProvider::OpenDesign,
        }),
        Effect::Send(UiCommand::RefreshModels {
            provider: LoginProvider::Devin,
        }),
        Effect::Send(UiCommand::RefreshModels {
            provider: LoginProvider::AntigravityCli,
        }),
        Effect::Send(UiCommand::RefreshModels {
            provider: LoginProvider::QoderCli,
        }),
        Effect::Send(UiCommand::RefreshModels {
            provider: LoginProvider::GoogleVertex,
        }),
    ]
}

/// Splits `/mcp` arguments shell-style: whitespace separates tokens, single
/// quotes are literal, double quotes group (a backslash only escapes a double
/// quote there, so Windows paths survive), and `""` is an empty argument.
fn split_command_words(input: &str) -> Result<Vec<String>, &'static str> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\'' => {
                in_token = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(inner) => current.push(inner),
                        None => return Err("aspas não fechadas"),
                    }
                }
            }
            '"' => {
                in_token = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') if chars.peek() == Some(&'"') => {
                            chars.next();
                            current.push('"');
                        }
                        Some(inner) => current.push(inner),
                        None => return Err("aspas não fechadas"),
                    }
                }
            }
            ch if ch.is_whitespace() => {
                if in_token {
                    words.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            other => {
                in_token = true;
                current.push(other);
            }
        }
    }
    if in_token {
        words.push(current);
    }
    Ok(words)
}

/// `/mcp <args>` forms: `add <name> <command> [args…] [--global]`,

/// `add <name> --url <url> [--global]`, `remove|rm <name>`,
/// `reconnect|disconnect <name>`, `enable|disable <name>`,
/// `login <name> [redirect-url]`, `logout <name>`, `trust [name]`,
/// `untrust [name]`, `reload`. Arguments may be quoted. HTTP headers are not settable here — they belong in slim.toml
/// where secrets stay out of transcripts.
fn parse_mcp_args(
    state: &mut AppState,
    args: &str,
    effects: &mut Vec<Effect>,
    keep_draft: &mut bool,
) {
    const USAGE: &str =
        "Uso: /mcp [add <nome> <comando..>|--url <url>] [--global] | remove <nome> | reconnect <nome> | disconnect <nome> | enable <nome> | disable <nome> | login <nome> [url-de-redirecionamento] | logout <nome> | trust [nome] | untrust [nome] | reload";
    let words = match split_command_words(args) {
        Ok(words) => words,
        Err(message) => {
            state.push_notification(format!("/mcp: {message}"));
            *keep_draft = true;
            return;
        }
    };
    let mut tokens = words.iter().map(String::as_str).peekable();
    match tokens.next() {
        Some("add") => {
            let Some(name) = tokens.next() else {
                state.push_notification(USAGE.into());
                *keep_draft = true;
                return;
            };
            let rest: Vec<&str> = tokens.collect();
            let global = rest.contains(&"--global");
            let rest: Vec<&str> = rest
                .into_iter()
                .filter(|token| *token != "--global")
                .collect();
            let (command, url, args) = match rest.as_slice() {
                ["--url", url] => (None, Some((*url).to_owned()), Vec::new()),
                [command, args @ ..] if !command.is_empty() && !command.starts_with('-') => (
                    Some((*command).to_owned()),
                    None,
                    args.iter().map(|s| (*s).to_owned()).collect(),
                ),
                _ => {
                    state.push_notification(USAGE.into());
                    *keep_draft = true;
                    return;
                }
            };
            let valid_name = !name.is_empty()
                && name.len() <= 64
                && name
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-');
            if !valid_name {
                state.push_notification(
                    "Nome de servidor inválido (use letras, dígitos, _ e -).".into(),
                );
                *keep_draft = true;
                return;
            }
            effects.push(Effect::Send(UiCommand::McpAdd {
                name: name.to_owned(),
                command,
                args,
                url,
                global,
            }));
        }
        Some("remove") | Some("rm") => {
            if let Some(name) = tokens.next() {
                effects.push(Effect::Send(UiCommand::McpRemove {
                    name: name.to_owned(),
                }));
            } else {
                state.push_notification(USAGE.into());
                *keep_draft = true;
            }
        }
        Some("reconnect") => {
            if let Some(name) = tokens.next() {
                effects.push(Effect::Send(UiCommand::McpReconnect {
                    name: name.to_owned(),
                }));
            } else {
                state.push_notification(USAGE.into());
                *keep_draft = true;
            }
        }
        Some("disconnect") => {
            if let Some(name) = tokens.next() {
                effects.push(Effect::Send(UiCommand::McpDisconnect {
                    name: name.to_owned(),
                }));
            } else {
                state.push_notification(USAGE.into());
                *keep_draft = true;
            }
        }
        Some("login") => {
            if let Some(name) = tokens.next() {
                effects.push(Effect::Send(UiCommand::McpLogin {
                    name: name.to_owned(),
                    redirect_url: tokens.next().map(str::to_owned),
                }));
            } else {
                state.push_notification(USAGE.into());
                *keep_draft = true;
            }
        }
        Some("logout") => {
            if let Some(name) = tokens.next() {
                effects.push(Effect::Send(UiCommand::McpLogout {
                    name: name.to_owned(),
                }));
            } else {
                state.push_notification(USAGE.into());
                *keep_draft = true;
            }
        }
        Some("enable") | Some("disable") => {
            let enabled = words.first().map(String::as_str) == Some("enable");
            if let Some(name) = tokens.next() {
                effects.push(Effect::Send(UiCommand::McpEnable {
                    name: name.to_owned(),
                    enabled,
                }));
            } else {
                state.push_notification(USAGE.into());
                *keep_draft = true;
            }
        }
        Some("trust") | Some("untrust") => {
            let trust = words.first().map(String::as_str) == Some("trust");
            effects.push(Effect::Send(UiCommand::McpTrust {
                trust,
                name: tokens.next().map(str::to_owned),
            }));
        }
        Some("reload") => {
            effects.push(Effect::Send(UiCommand::McpRefresh));
        }
        _ => {
            state.push_notification(USAGE.into());
            *keep_draft = true;
        }
    }
}

/// `/new`, `/resume`, `/rewind` and `/rename` (with or without an argument):
/// they swap or edit the session, so they wait for an idle worker.
fn session_command(command: &str) -> bool {
    let name = command.split_whitespace().next().unwrap_or_default();
    matches!(name, "/new" | "/resume" | "/rewind" | "/rename")
}

fn session_management_busy(state: &AppState) -> bool {
    state.working || state.prompt_is_busy() || state.user_shell.is_some()
}

/// `/resume` and `/rewind` lists: type to filter, arrows move, Enter acts,
/// Esc closes. Resuming the open or a locked session is refused in place.
fn reduce_session_picker_key(state: &mut AppState, key: KeyEvent) -> Vec<Effect> {
    let Some(picker) = state.session_picker.as_mut() else {
        return vec![];
    };
    let total = picker.rows().len();
    let page = PICKER_NOMINAL_CAPACITY as isize;
    match key.code {
        KeyCode::Esc => {
            state.session_picker = None;
            state.revisions.focus += 1;
            return vec![Effect::RequestRender];
        }
        KeyCode::Up => {
            picker.selected = move_selection(picker.selected, total, -1);
            state.menu_focus_at_ms = Some(state.clock.elapsed_ms);
        }
        KeyCode::Down => {
            picker.selected = move_selection(picker.selected, total, 1);
            state.menu_focus_at_ms = Some(state.clock.elapsed_ms);
        }
        KeyCode::PageUp => {
            picker.selected = move_selection(picker.selected, total, -page);
            state.menu_focus_at_ms = Some(state.clock.elapsed_ms);
        }
        KeyCode::PageDown => {
            picker.selected = move_selection(picker.selected, total, page);
            state.menu_focus_at_ms = Some(state.clock.elapsed_ms);
        }
        KeyCode::Home => {
            picker.selected = 0;
            state.menu_focus_at_ms = Some(state.clock.elapsed_ms);
        }
        KeyCode::End => {
            picker.selected = total.saturating_sub(1);
            state.menu_focus_at_ms = Some(state.clock.elapsed_ms);
        }
        KeyCode::Backspace => {
            if picker.filter.pop().is_none() {
                return vec![];
            }
            picker.selected = 0;
            picker.viewport_start = 0;
            picker.clamp_selection();
        }
        KeyCode::Char(character)
            if !character.is_control()
                && (!key.modifiers.contains(KeyModifiers::CONTROL)
                    || key.modifiers.contains(KeyModifiers::ALT)) =>
        {
            picker.filter.push(character);
            picker.selected = 0;
            picker.viewport_start = 0;
            picker.clamp_selection();
        }
        KeyCode::Enter => {
            return confirm_session_picker(state, !key.modifiers.contains(KeyModifiers::SHIFT));
        }
        _ => return vec![],
    }
    let (selected, total) = (picker.selected, picker.rows().len());
    picker.viewport_start = ensure_visible_start(
        picker.viewport_start,
        selected,
        total,
        PICKER_NOMINAL_CAPACITY,
    );
    state.revisions.focus += 1;
    vec![Effect::RequestRender]
}

fn confirm_session_picker(state: &mut AppState, restore_if_available: bool) -> Vec<Effect> {
    let Some(picker) = state.session_picker.as_ref() else {
        return vec![];
    };
    let command = match picker.selected_row() {
        Some(PickerRow::Session(session)) if session.current => {
            state.push_notification("Esta já é a sessão aberta".into());
            state.revisions.status += 1;
            return vec![Effect::RequestRender];
        }
        Some(PickerRow::Session(session)) if session.in_use => {
            state.push_notification("Sessão em uso por outro processo".into());
            state.revisions.status += 1;
            return vec![Effect::RequestRender];
        }
        Some(PickerRow::Session(session)) => UiCommand::ResumeSession {
            id: session.id.clone(),
        },
        Some(PickerRow::Turn(turn)) => UiCommand::RewindSession {
            first_seq: turn.first_seq,
            restore_files: restore_if_available && turn.has_checkpoint,
        },
        None => return vec![],
    };
    state.session_picker = None;
    state.revisions.focus += 1;
    if state.running_jobs() > 0 {
        state.job_exit_confirm = Some(command);
        vec![Effect::RequestRender]
    } else {
        vec![Effect::Send(command), Effect::RequestRender]
    }
}

/// Body of a `!command` draft; `None` for ordinary text and for `!!…`, which
/// stays a literal prompt starting with `!`.
fn user_shell_body(command: &str) -> Option<&str> {
    let body = command.strip_prefix('!')?;
    (!body.starts_with('!')).then(|| body.trim())
}

fn submit_composer(state: &mut AppState) -> Vec<Effect> {
    // One reverse scan over the blocks; the two dispatch arms used to run
    // `pending_interaction` once each.
    if let Some(interaction) = state.pending_interaction() {
        match &interaction.kind {
            InteractionRequestKind::Input { .. } => return submit_pending_input(state),
            InteractionRequestKind::Question { .. } => {
                return submit_pending_question_custom(state);
            }
            _ => {}
        }
    }
    let prompt = state.composer.payload();
    let command = prompt.trim().to_owned();
    if state.prompt_is_busy()
        && command.starts_with('/')
        && !command.starts_with("/queue")
        && command != "/jobs"
    {
        state
            .push_notification("Aguarde ou cancele a preparação antes de executar comandos".into());
        state.revisions.status += 1;
        return vec![Effect::RequestRender];
    }
    let mut effects = Vec::new();
    // Locally rejected slash input (unknown model, missing path, signed-out
    // compaction) keeps the draft so the user can fix and resubmit it instead
    // of retyping after the 5 s toast expires.
    let mut keep_draft = false;
    let shortcut = login_shortcut(&command);
    match command.as_str() {
        "" => {}
        "/jobs" => {
            state.jobs_overlay = Some(crate::app::JobsOverlay::default());
            effects.push(Effect::Send(UiCommand::JobsRefresh));
            state.revisions.focus += 1;
        }
        _ if command.starts_with("!&") => {
            let body = command[2..].trim();
            if body.is_empty() {
                state.push_notification("Uso: !& COMANDO".into());
                keep_draft = true;
            } else if !state.mode.allows_mutation() {
                state.push_notification("Comandos com !& exigem Auto ou Code (/mode auto)".into());
                keep_draft = true;
            } else {
                effects.push(Effect::Send(UiCommand::RunBackgroundShell {
                    command: body.into(),
                }));
            }
            state.revisions.status += 1;
        }
        "/retry" => effects.push(Effect::Send(UiCommand::RetryProvider)),
        "/model --default" => {
            if state.working {
                state.push_notification(
                    "Aguarde ou cancele a execução antes de salvar o padrão".into(),
                );
                keep_draft = true;
            } else {
                effects.push(Effect::Send(UiCommand::SaveModelDefault));
            }
        }
        "/help" => {
            state.push_notification(
                "F1 / Ctrl+P comandos · Ctrl+Z desfazer · Ctrl+Shift+Z refazer · Ctrl+←/→ palavra · Ctrl+Backspace/Delete apagar palavra · /model --default salvar padrão · /retry retomar conexão · ↑ prompt anterior · @arquivo anexa · !comando roda no modo Auto · !& comando em segundo plano · /jobs controla processos · Esc cancelar"
                    .into(),
            );
            state.revisions.status += 1;
        }
        "/login" => {
            state.login_overlay = Some(LoginOverlay::default());
            state.revisions.status += 1;
        }
        _ if shortcut.is_some() => {
            if let Some(shortcut) = shortcut {
                state.login_overlay = Some(match shortcut.flow {
                    LoginFlow::Oauth(provider) => {
                        effects.push(Effect::Send(UiCommand::StartLogin(provider)));
                        LoginOverlay {
                            selected: shortcut.selected,
                            in_progress: true,
                            ..LoginOverlay::default()
                        }
                    }
                    LoginFlow::ApiKey => LoginOverlay {
                        selected: shortcut.selected,
                        stage: LoginStage::ApiKey(Default::default()),
                        ..LoginOverlay::default()
                    },
                });
                state.revisions.status += 1;
            }
        }
        "/logout" => {
            if state.running_jobs() > 0 {
                state.job_exit_confirm = Some(UiCommand::Logout);
            } else {
                effects.push(Effect::Send(UiCommand::Logout));
            }
            state.revisions.status += 1;
        }
        "/new" => {
            if session_management_busy(state) {
                state.push_notification(
                    "Há uma execução ativa; aguarde ou cancele antes de iniciar uma nova sessão"
                        .into(),
                );
                keep_draft = true;
            } else if state.running_jobs() > 0 {
                // Leaving the session ends its jobs: confirm first, as /resume.
                state.job_exit_confirm = Some(UiCommand::NewSession);
            } else {
                effects.push(Effect::Send(UiCommand::NewSession));
            }
            state.revisions.status += 1;
        }
        "/resume" => {
            if session_management_busy(state) {
                state.push_notification(
                    "Há uma execução ativa; aguarde ou cancele antes de mudar de sessão".into(),
                );
                keep_draft = true;
            } else {
                effects.extend(
                    state
                        .open_session_picker(PickerKind::Resume)
                        .map(Effect::Send),
                );
            }
            state.revisions.status += 1;
        }
        _ if command == "/rewind" || command.starts_with("/rewind ") => {
            let arg = command.strip_prefix("/rewind").unwrap_or_default().trim();
            if session_management_busy(state) {
                state.push_notification(
                    "Há uma execução ativa; aguarde ou cancele antes de mudar de sessão".into(),
                );
                keep_draft = true;
            } else if arg.is_empty() {
                effects.extend(
                    state
                        .open_session_picker(PickerKind::Rewind)
                        .map(Effect::Send),
                );
            } else if arg == "--undo" {
                if state.running_jobs() > 0 {
                    state.job_exit_confirm = Some(UiCommand::UndoLastRewind);
                } else {
                    effects.push(Effect::Send(UiCommand::UndoLastRewind));
                }
            } else {
                state.push_notification("Uso: /rewind · /rewind --undo".into());
                keep_draft = true;
            }
            state.revisions.status += 1;
        }
        _ if command == "/rename" || command.starts_with("/rename ") => {
            let title = command.strip_prefix("/rename").unwrap_or_default().trim();
            if session_management_busy(state) {
                state.push_notification(
                    "Há uma execução ativa; aguarde ou cancele antes de renomear".into(),
                );
                keep_draft = true;
            } else if title.is_empty() {
                let current = state
                    .session_title
                    .as_deref()
                    .map_or_else(|| "sem nome".to_owned(), |title| format!("\"{title}\""));
                state.push_notification(format!(
                    "Sessão {current} · Uso: /rename TÍTULO · /rename --clear remove o nome"
                ));
            } else {
                effects.push(Effect::Send(UiCommand::RenameSession {
                    title: if title == "--clear" {
                        String::new()
                    } else {
                        title.to_owned()
                    },
                }));
            }
            state.revisions.status += 1;
        }

        _ if command == "/queue" || command.starts_with("/queue ") => {
            if !reduce_queue_command(state, &command, &mut effects) {
                keep_draft = true;
            } else if command.starts_with("/queue edit ") {
                // The selected queued text is deliberately returned to the
                // composer for editing; do not clear that draft as a slash
                // command side effect.
                keep_draft = true;
            }
        }
        _ if command == "/mode" || command.starts_with("/mode ") => {
            state.push_notification("Slim opera exclusivamente em modo autônomo (Auto).".into());
            state.revisions.status += 1;
        }
        _ if command == "/image" || command.starts_with("/image ") => {
            let path = if command == "/image" {
                ""
            } else {
                command.trim_start_matches("/image ").trim()
            };
            if path.is_empty() {
                state.push_notification("Uso: /image CAMINHO".into());
                keep_draft = true;
            } else {
                effects.push(Effect::Send(UiCommand::AttachImage(path.to_owned())));
            }
            state.revisions.status += 1;
        }
        "/diff" | "/activity" | "/session" | "/diagnostics" => {
            let kind = match command.as_str() {
                "/diff" => InspectorKind::Diff,
                "/activity" => InspectorKind::Activity,
                "/session" => InspectorKind::SessionTree,
                _ => InspectorKind::Diagnostics,
            };
            state.inspector.toggle(kind);
            state.revisions.focus += 1;
        }
        _ if command == "/compact" || command.starts_with("/compact ") => {
            if state.authenticated {
                let instructions = if command == "/compact" {
                    String::new()
                } else {
                    command.trim_start_matches("/compact ").trim().to_owned()
                };
                effects.push(Effect::Send(UiCommand::Compact { instructions }));
            } else {
                state.push_notification("Nenhum provedor conectado. Use /login.".into());
                keep_draft = true;
            }
            state.revisions.status += 1;
        }
        "/mcp" => {
            // Search owns the keyboard before overlays do (reduce_key order):
            // clear it so the new overlay is actually reachable.
            state.search = None;
            state.mcp_overlay = Some(crate::app::McpOverlay::default());
            effects.push(Effect::Send(UiCommand::McpRefresh));
            effects.push(Effect::Send(UiCommand::McpWatch { on: true }));
            state.revisions.status += 1;
        }
        _ if command.starts_with("/mcp ") => {
            parse_mcp_args(
                state,
                command.trim_start_matches("/mcp "),
                &mut effects,
                &mut keep_draft,
            );
            state.revisions.status += 1;
        }
        "/model" | "/models" => {
            // G250: the shared helper also backs Ctrl+L, so the two paths
            // stay in lockstep (same overlay, same refresh commands).
            effects.extend(open_model_overlay(state));
        }
        _ if command.starts_with("/model ") => {
            let value = command.trim_start_matches("/model ").trim();
            match state.auth_provider {
                Some(LoginProvider::OpenAiCodex) => {
                    // `sol`/`terra`/`luna` stay shortcuts; every other value
                    // must be a model of the account's Codex catalog.
                    let model = ModelAlias::parse(value).map_or_else(
                        || {
                            state
                                .codex_models
                                .iter()
                                .find(|model| model.id.eq_ignore_ascii_case(value))
                                .cloned()
                        },
                        |alias| {
                            state
                                .codex_models
                                .iter()
                                .find(|model| model.id == alias.id())
                                .cloned()
                        },
                    );
                    if let Some(model) = model {
                        let effort = state
                            .codex_models
                            .iter()
                            .find(|candidate| candidate.id == model.id)
                            .map_or(state.effort, |candidate| {
                                catalog_effort(&candidate.reasoning_levels, state.effort)
                            });
                        effects.push(Effect::Send(UiCommand::SetModel {
                            provider: LoginProvider::OpenAiCodex,
                            model: model.id,
                            effort: Some(effort),
                            fast: state.codex_fast,
                        }));
                    } else {
                        state.push_notification("Modelo Codex desconhecido. Use /models.".into());
                        keep_draft = true;
                    }
                }
                Some(LoginProvider::OpenCodeGo) => {
                    if let Some(model) = state
                        .open_code_models
                        .iter()
                        .find(|model| model.id == value)
                    {
                        let effort = catalog_effort(&model.reasoning_levels, state.effort);
                        effects.push(Effect::Send(UiCommand::SetModel {
                            provider: LoginProvider::OpenCodeGo,
                            model: model.id.clone(),
                            effort: Some(effort),
                            fast: false,
                        }));
                    } else {
                        state.push_notification(
                            "Modelo OpenCode Go desconhecido. Use /models.".into(),
                        );
                        keep_draft = true;
                    }
                }
                Some(LoginProvider::OpenCodeZen) => {
                    if let Some(model) = state.zen_models.iter().find(|model| model.id == value) {
                        let effort = catalog_effort(&model.reasoning_levels, state.effort);
                        effects.push(Effect::Send(UiCommand::SetModel {
                            provider: LoginProvider::OpenCodeZen,
                            model: model.id.clone(),
                            effort: Some(effort),
                            fast: false,
                        }));
                    } else {
                        state.push_notification(
                            "Modelo OpenCode Zen desconhecido. Use /models.".into(),
                        );
                        keep_draft = true;
                    }
                }
                Some(LoginProvider::ClinePass) => {
                    // G249: textual `/model <id>` also works while ClinePass is
                    // connected; use the same effort step as the model picker.
                    let found = catalog_entry(&state.cline_pass_models, value);
                    select_stepped_model(
                        state,
                        &mut effects,
                        &mut keep_draft,
                        found,
                        "Modelo ClinePass desconhecido. Use /models.",
                        EffortTarget::ClinePass,
                        |model, effort| UiCommand::SetModel {
                            provider: LoginProvider::ClinePass,
                            model,
                            effort: Some(effort),
                            fast: false,
                        },
                    );
                }
                Some(LoginProvider::CommandCode) => {
                    let found = catalog_entry(&state.command_code_models, value);
                    select_stepped_model(
                        state,
                        &mut effects,
                        &mut keep_draft,
                        found,
                        "Modelo Command Code desconhecido. Use /models.",
                        EffortTarget::CommandCode,
                        |model, effort| UiCommand::SetModel {
                            provider: LoginProvider::CommandCode,
                            model,
                            effort: Some(effort),
                            fast: false,
                        },
                    );
                }
                Some(LoginProvider::OpenDesign) => {
                    let found = catalog_entry(&state.open_design_models, value);
                    select_stepped_model(
                        state,
                        &mut effects,
                        &mut keep_draft,
                        found,
                        "Modelo Open Design desconhecido. Use /models.",
                        EffortTarget::OpenDesign,
                        |model, effort| UiCommand::SetModel {
                            provider: LoginProvider::OpenDesign,
                            model,
                            effort: Some(effort),
                            fast: false,
                        },
                    );
                }
                Some(LoginProvider::Devin) => {
                    let found = catalog_entry(&state.devin_models, value);
                    select_stepped_model(
                        state,
                        &mut effects,
                        &mut keep_draft,
                        found,
                        "Modelo Devin desconhecido. Use /models.",
                        EffortTarget::Devin,
                        |model, effort| UiCommand::SetModel {
                            provider: LoginProvider::Devin,
                            model,
                            effort: Some(effort),
                            fast: false,
                        },
                    );
                }
                Some(LoginProvider::AntigravityCli) => {
                    let found = catalog_entry(&state.antigravity_models, value);
                    select_stepped_model(
                        state,
                        &mut effects,
                        &mut keep_draft,
                        found,
                        "Modelo Antigravity CLI desconhecido. Use /models.",
                        EffortTarget::Antigravity,
                        |model, effort| UiCommand::SetModel {
                            provider: LoginProvider::AntigravityCli,
                            model,
                            effort: Some(effort),
                            fast: false,
                        },
                    );
                }
                Some(LoginProvider::QoderCli) => {
                    let found = catalog_entry(&state.qoder_models, value);
                    select_stepped_model(
                        state,
                        &mut effects,
                        &mut keep_draft,
                        found,
                        "Modelo Qoder CLI desconhecido. Use /models.",
                        EffortTarget::Qoder,
                        |model, effort| UiCommand::SetModel {
                            provider: LoginProvider::QoderCli,
                            model,
                            effort: Some(effort),
                            fast: false,
                        },
                    );
                }
                Some(LoginProvider::GoogleVertex) => {
                    let found = catalog_entry(&state.vertex_models, value);
                    select_stepped_model(
                        state,
                        &mut effects,
                        &mut keep_draft,
                        found,
                        "Modelo Google Vertex AI desconhecido. Use /models.",
                        EffortTarget::Vertex,
                        |model, effort| UiCommand::SetModel {
                            provider: LoginProvider::GoogleVertex,
                            model,
                            effort: Some(effort),
                            fast: false,
                        },
                    );
                }
                Some(LoginProvider::Xai) => {
                    if slim_core::provider::is_xai_model_id(value) {
                        let levels = slim_core::provider::gateway_reasoning_levels(
                            slim_core::provider::ProviderKind::Xai,
                            value,
                        )
                        .iter()
                        .filter_map(|level| ReasoningEffort::parse(level))
                        .collect();
                        state.effort_overlay = Some(EffortOverlay::for_catalog(
                            EffortTarget::Xai(value.to_owned()),
                            levels,
                            state.effort,
                        ));
                    } else {
                        state.push_notification(
                            "Modelo xAI desconhecido. Use grok-4.3, grok-4.5, grok-4.6 ou grok-build-0.1."
                                .into(),
                        );
                        keep_draft = true;
                    }
                }
                Some(LoginProvider::Anthropic) => {
                    let levels = vec![
                        ReasoningEffort::Low,
                        ReasoningEffort::Medium,
                        ReasoningEffort::High,
                        ReasoningEffort::Max,
                    ];
                    state.effort_overlay = Some(EffortOverlay::for_catalog(
                        EffortTarget::Anthropic(value.to_owned()),
                        levels,
                        state.effort,
                    ));
                }
                _ => {
                    state.push_notification(
                        "Conecte Anthropic, OpenAI Codex, OpenCode Go, ClinePass, Command Code, xAI ou Open Design antes de selecionar um modelo."
                            .into(),
                    );
                    keep_draft = true;
                }
            }
            state.revisions.status += 1;
        }
        _ if user_shell_body(&command).is_some() => {
            let body = user_shell_body(&command).unwrap_or_default().to_owned();
            if body.is_empty() {
                state.push_notification("Uso: !COMANDO".into());
                keep_draft = true;
            } else if state.working || state.prompt_is_busy() || state.user_shell.is_some() {
                state.push_notification(
                    "Há uma execução ativa; aguarde ou cancele antes de rodar um comando com !"
                        .into(),
                );
                keep_draft = true;
            } else if !state.mode.allows_mutation() {
                state.push_notification(
                    "Comandos com ! exigem o modo Auto ou Code (/mode auto)".into(),
                );
                keep_draft = true;
            } else if let Some(request_id) = state.begin_user_shell() {
                effects.push(Effect::Send(UiCommand::RunUserShell {
                    request_id,
                    command: body,
                }));
            } else {
                keep_draft = true;
            }
            state.revisions.status += 1;
        }
        // Let the worker resolve dynamic skill commands. This also keeps
        // unknown slash commands fail-closed without losing the draft.
        _ if command.starts_with('/') => {
            submit_direct_prompt(state, prompt, &mut effects, &mut keep_draft);
        }
        _ if !state.authenticated => {
            state.push_notification("Nenhum provedor conectado. Use /login.".into());
            state.revisions.status += 1;
            return effects;
        }
        _ if state.user_shell.is_some() => {
            state.push_notification(
                "Um comando com ! está rodando; aguarde ou cancele com Esc".into(),
            );
            state.revisions.status += 1;
            keep_draft = true;
        }
        _ => {
            submit_direct_prompt(state, prompt, &mut effects, &mut keep_draft);
        }
    }
    // Draft is cleared on every accepted submission (slash command or send);
    // preserved when signed out with a plain prompt (spec §15.3) and when a
    // slash command is rejected locally (`keep_draft`) so the user can fix it.
    if (command.starts_with('/') || user_shell_body(&command).is_some() || state.authenticated)
        && !keep_draft
    {
        state.remember_prompt(&command);
        state.composer.clear();
        state.revisions.content += 1;
    }
    state.slash_suggestions = None;
    state.mention_suggestions = None;
    effects.push(Effect::RequestRender);
    effects
}

/// A `/login <provider>` shortcut: the provider row it selects and how it
/// proceeds (browser/device flow started at once, or the API-key field).
#[derive(Clone, Copy)]
struct LoginShortcut {
    selected: usize,
    flow: LoginFlow,
}

#[derive(Clone, Copy)]
enum LoginFlow {
    Oauth(LoginProvider),
    ApiKey,
}

/// `selected` matches `LoginOverlay::provider`'s row order.
fn login_shortcut(command: &str) -> Option<LoginShortcut> {
    let (selected, flow) = match command.strip_prefix("/login ")? {
        "anthropic" => (0, LoginFlow::Oauth(LoginProvider::Anthropic)),
        "codex" | "openai-codex" => (1, LoginFlow::Oauth(LoginProvider::OpenAiCodex)),
        "opencode" | "opencode-go" => (2, LoginFlow::ApiKey),
        "clinepass" | "cline-pass" => (3, LoginFlow::ApiKey),
        "command-code" | "commandcode" | "cmd" => (4, LoginFlow::ApiKey),
        "open-design" | "opendesign" | "od" => (7, LoginFlow::ApiKey),
        "devin" => (8, LoginFlow::ApiKey),
        "xai" | "grok" => (5, LoginFlow::Oauth(LoginProvider::Xai)),
        "opencode-zen" | "zen" => (6, LoginFlow::ApiKey),
        "antigravity" | "antigravity-cli" | "agy" => {
            (9, LoginFlow::Oauth(LoginProvider::AntigravityCli))
        }
        "qoder" | "qoder-cli" | "qodercli" => (10, LoginFlow::Oauth(LoginProvider::QoderCli)),
        "vertex" | "google-vertex" | "vertex-ai" => (11, LoginFlow::ApiKey),
        _ => return None,
    };
    Some(LoginShortcut { selected, flow })
}

/// The id and effort ladder of the catalog model named `id`, if listed.
fn catalog_entry(models: &[OpenCodeModelView], id: &str) -> Option<(String, Vec<ReasoningEffort>)> {
    models
        .iter()
        .find(|model| model.id == id)
        .map(|model| (model.id.clone(), model.reasoning_levels.clone()))
}

/// Textual `/model <id>` for catalogs whose effort is stepped in the picker:
/// a model without levels is set at the current effort, one with levels opens
/// the effort overlay; an unknown id keeps the draft for correction.
fn select_stepped_model(
    state: &mut AppState,
    effects: &mut Vec<Effect>,
    keep_draft: &mut bool,
    found: Option<(String, Vec<ReasoningEffort>)>,
    unknown: &str,
    target: fn(String) -> EffortTarget,
    set: fn(String, ReasoningEffort) -> UiCommand,
) {
    match found {
        Some((model, levels)) if levels.is_empty() => {
            effects.push(Effect::Send(set(model, state.effort)));
        }
        Some((model, levels)) => {
            state.effort_overlay = Some(EffortOverlay::for_catalog(
                target(model),
                levels,
                state.effort,
            ));
        }
        None => {
            state.push_notification(unknown.into());
            *keep_draft = true;
        }
    }
}

/// A plain or unknown-slash prompt sent as typed; when it cannot be admitted
/// right now the draft stays so nothing the user wrote is lost.
fn submit_direct_prompt(
    state: &mut AppState,
    prompt: String,
    effects: &mut Vec<Effect>,
    keep_draft: &mut bool,
) {
    if let Some(effect) = prepare_prompt(state, prompt, PromptOrigin::Direct) {
        effects.push(effect);
    } else {
        state.push_notification_with_priority(
            "Não foi possível admitir o prompt agora; tente novamente".into(),
            NotificationPriority::Warning,
        );
        *keep_draft = true;
    }
}

/// Handles local queue controls. Queue positions are intentionally parsed as
/// one-based human positions and resolved against the current deque, so an
/// item removed earlier cannot leave a stale index embedded in the transcript.
fn reduce_queue_command(state: &mut AppState, command: &str, effects: &mut Vec<Effect>) -> bool {
    let mut parts = command.split_whitespace();
    let _queue = parts.next();
    let action = parts.next().unwrap_or("status");
    let position = parts.next();
    if parts.next().is_some() {
        state.push_notification("Uso: /queue [status|pause|resume|edit N|remove N]".into());
        state.revisions.status += 1;
        return false;
    }

    match action {
        "status" if position.is_none() => {
            let status = if state.queue_paused {
                "pausada"
            } else {
                "ativa"
            };
            state.push_notification(format!("Fila {status} · {} pendente(s)", state.queue_len()));
            state.revisions.status += 1;
            true
        }
        "pause" if position.is_none() => {
            state.queue_paused = true;
            state.push_notification(format!("Fila pausada · {} pendente(s)", state.queue_len()));
            state.revisions.status += 1;
            true
        }
        "resume" if position.is_none() => {
            if state.working || state.prompt_is_busy() {
                state.push_notification(
                    "A fila pode ser retomada após a preparação ou execução atual".into(),
                );
                state.revisions.status += 1;
                return true;
            }
            state.queue_paused = false;
            if let Some(prompt) = state.pop_queued_prompt() {
                if let Some(effect) = prepare_prompt(state, prompt.clone(), PromptOrigin::Queued) {
                    effects.push(effect);
                    state.push_notification("Fila retomada".into());
                } else {
                    state.enqueue_queued_prompt_front(prompt);
                    state.queue_paused = true;
                    state.push_notification("Não foi possível admitir o item da fila".into());
                }
            } else {
                state.push_notification("Fila vazia".into());
            }
            state.revisions.status += 1;
            true
        }
        "remove" if position.is_some() => {
            let Some(index) = parse_queue_position(position.unwrap()) else {
                state.push_notification("Posição de fila inválida".into());
                state.revisions.status += 1;
                return false;
            };
            if state.remove_queued_prompt(index).is_some() {
                state.push_notification(format!("Item {} removido da fila", position.unwrap()));
                state.revisions.status += 1;
                true
            } else {
                state.push_notification("Posição de fila inexistente".into());
                state.revisions.status += 1;
                false
            }
        }
        "edit" if position.is_some() => {
            let Some(index) = parse_queue_position(position.unwrap()) else {
                state.push_notification("Posição de fila inválida".into());
                state.revisions.status += 1;
                return false;
            };
            let Some(prompt) = state.take_queued_prompt_for_edit(index) else {
                state.push_notification("Posição de fila inexistente".into());
                state.revisions.status += 1;
                return false;
            };
            state.composer.clear();
            state.composer.insert_text(prompt);
            sync_slash_suggestions(state);
            state.revisions.composer += 1;
            true
        }
        _ => {
            state.push_notification("Uso: /queue [status|pause|resume|edit N|remove N]".into());
            state.revisions.status += 1;
            false
        }
    }
}

fn parse_queue_position(value: &str) -> Option<usize> {
    let position = value.parse::<usize>().ok()?;
    position.checked_sub(1)
}

/// Effort sent when a model is selected without the interactive step (textual
/// `/model <id>`) or when the model declares no levels: the session choice when
/// the model supports it, otherwise its first level.
fn catalog_effort(levels: &[ReasoningEffort], current: ReasoningEffort) -> ReasoningEffort {
    if levels.contains(&current) {
        current
    } else {
        levels.first().copied().unwrap_or(ReasoningEffort::High)
    }
}

fn reduce_model_key(state: &mut AppState, key: KeyEvent) -> Vec<Effect> {
    let Some(mut overlay) = state.model_overlay.clone() else {
        return vec![];
    };
    let rows = overlay.rows(&state.model_catalogs());
    match key.code {
        KeyCode::Esc => {
            state.model_overlay = None;
            return vec![Effect::RequestRender];
        }
        KeyCode::Up => {
            overlay.selected = move_selection(overlay.selected, rows.len(), -1);
            overlay.selection_lost = false;
        }
        KeyCode::Down => {
            overlay.selected = move_selection(overlay.selected, rows.len(), 1);
            overlay.selection_lost = false;
        }
        KeyCode::PageUp => {
            overlay.selected = move_selection(
                overlay.selected,
                rows.len(),
                -(PICKER_NOMINAL_CAPACITY as isize),
            );
            overlay.selection_lost = false;
        }
        KeyCode::PageDown => {
            overlay.selected = move_selection(
                overlay.selected,
                rows.len(),
                PICKER_NOMINAL_CAPACITY as isize,
            );
            overlay.selection_lost = false;
        }
        KeyCode::Home => {
            overlay.selected = 0;
            overlay.selection_lost = false;
        }
        KeyCode::End => {
            overlay.selected = rows.len().saturating_sub(1);
            overlay.selection_lost = false;
        }
        KeyCode::Left | KeyCode::Right => {
            let Some(choice) = rows
                .get(overlay.selected)
                .and_then(|row| row.choice(&state.model_catalogs()))
            else {
                return vec![];
            };
            if choice.levels.is_empty() {
                return vec![];
            }
            let index = choice
                .levels
                .iter()
                .position(|level| *level == overlay.pending_effort(&choice, state.effort))
                .or_else(|| {
                    choice
                        .levels
                        .iter()
                        .position(|level| *level == state.effort)
                })
                .unwrap_or(0);
            let next = if key.code == KeyCode::Left {
                index.saturating_sub(1)
            } else {
                (index + 1).min(choice.levels.len() - 1)
            };
            overlay.set_pending_effort(choice.target, choice.levels[next]);
        }
        KeyCode::Tab => {
            if rows
                .get(overlay.selected)
                .is_some_and(|row| matches!(row, ModelRow::Codex(_)))
            {
                overlay.pending_fast = !overlay.pending_fast;
            } else {
                return vec![];
            }
        }
        KeyCode::Char(' ') if overlay.filter.is_empty() => {
            if let Some(ModelRow::Header(group)) = rows.get(overlay.selected) {
                overlay.toggle_collapsed(*group);
            } else {
                overlay.filter.push(' ');
                reset_model_filter_selection(&mut overlay, &state.model_catalogs());
            }
        }
        KeyCode::Backspace => {
            if overlay.filter.pop().is_some() {
                reset_model_filter_selection(&mut overlay, &state.model_catalogs());
            }
        }
        KeyCode::Char(character)
            if !character.is_control()
                && (!key.modifiers.contains(KeyModifiers::CONTROL)
                    || key.modifiers.contains(KeyModifiers::ALT)) =>
        {
            overlay.filter.push(character);
            reset_model_filter_selection(&mut overlay, &state.model_catalogs());
        }
        KeyCode::Enter => {
            if overlay.selection_lost {
                state.push_notification(
                    "O modelo em foco saiu do catálogo. Escolha outro modelo.".into(),
                );
                state.revisions.status += 1;
                return vec![Effect::RequestRender];
            }
            let Some(row) = rows.get(overlay.selected) else {
                return vec![Effect::RequestRender];
            };
            if let ModelRow::Header(group) = row {
                overlay.toggle_collapsed(*group);
                state.model_overlay = Some(overlay);
                return vec![Effect::RequestRender];
            }
            let Some(choice) = row.choice(&state.model_catalogs()) else {
                return vec![Effect::RequestRender];
            };
            let effort = overlay.pending_effort(&choice, state.effort);
            if !choice.levels.is_empty() && !choice.levels.contains(&effort) {
                state.push_notification(
                    "Os níveis de esforço deste modelo mudaram. Escolha um nível disponível."
                        .into(),
                );
                state.revisions.status += 1;
                return vec![Effect::RequestRender];
            }
            let command = set_model_command(choice.target, effort, overlay.pending_fast);
            state.model_overlay = None;
            return vec![Effect::Send(command), Effect::RequestRender];
        }
        _ => return vec![],
    }
    let updated_rows = overlay.rows(&state.model_catalogs());
    overlay.viewport_start = ensure_visible_start(
        overlay.viewport_start,
        overlay.selected,
        updated_rows.len(),
        PICKER_NOMINAL_CAPACITY,
    );
    state.model_overlay = Some(overlay);
    state.menu_focus_at_ms = Some(state.clock.elapsed_ms);
    state.revisions.status += 1;
    vec![Effect::RequestRender]
}

/// After a filter edit: reselect the first model row and reset the viewport.
fn reset_model_filter_selection(overlay: &mut ModelOverlay, catalogs: &ModelCatalogs<'_>) {
    overlay.selected = first_model_row(&overlay.rows(catalogs));
    overlay.viewport_start = 0;
    overlay.selection_lost = false;
}

fn first_model_row(rows: &[ModelRow]) -> usize {
    rows.iter()
        .position(|row| !matches!(row, ModelRow::Header(_)))
        .unwrap_or(0)
}

fn reduce_jobs_key(state: &mut AppState, key: KeyEvent) -> Vec<Effect> {
    let mut overlay = state.jobs_overlay.take().expect("jobs overlay");
    let id = state.jobs.get(overlay.selected).map(|j| j.id.clone());
    let mut effects = Vec::new();
    match key.code {
        KeyCode::Esc if overlay.detail => {
            overlay.detail = false;
        }
        KeyCode::Esc => {
            state.revisions.focus += 1;
            return vec![Effect::RequestRender];
        }
        KeyCode::Char('c') => {
            if let Some(id) = id {
                effects.push(Effect::CopyToClipboard(id));
            }
        }
        KeyCode::Char('i' | 'x') => {
            if let Some(id) = id {
                effects.push(Effect::Send(UiCommand::JobControl {
                    id,
                    interrupt: key.code == KeyCode::Char('i'),
                }));
            }
        }
        KeyCode::Enter if !overlay.detail => {
            if let Some(id) = id {
                overlay.detail = true;
                overlay.output.clear();
                overlay.page_start = 0;
                overlay.next_offset = 0;
                overlay.truncated = false;
                overlay.requested = (None, None);
                overlay.scroll.end();
                effects.push(Effect::Send(UiCommand::JobOutput {
                    id,
                    offset: None,
                    before: None,
                }));
            }
        }
        KeyCode::Up if overlay.detail => overlay.scroll.up(1),
        KeyCode::Down if overlay.detail => overlay.scroll.down(1),
        KeyCode::PageUp if overlay.detail && overlay.page_start > 0 => {
            if let Some(id) = id {
                overlay.requested = (None, Some(overlay.page_start));
                overlay.scroll.top();
                effects.push(Effect::Send(UiCommand::JobOutput {
                    id,
                    offset: None,
                    before: Some(overlay.page_start),
                }));
            }
        }
        KeyCode::PageUp if overlay.detail => overlay.scroll.up(10),
        KeyCode::PageDown if overlay.detail && overlay.truncated => {
            if let Some(id) = id {
                overlay.page_start = overlay.next_offset;
                overlay.requested = (Some(overlay.page_start), None);
                overlay.scroll.top();
                effects.push(Effect::Send(UiCommand::JobOutput {
                    id,
                    offset: Some(overlay.page_start),
                    before: None,
                }));
            }
        }
        KeyCode::PageDown if overlay.detail => overlay.scroll.down(10),
        KeyCode::Home if overlay.detail => {
            if let Some(id) = id {
                overlay.page_start = 0;
                overlay.requested = (Some(0), None);
                overlay.scroll.top();
                effects.push(Effect::Send(UiCommand::JobOutput {
                    id,
                    offset: Some(0),
                    before: None,
                }));
            }
        }
        KeyCode::End if overlay.detail => {
            if let Some(id) = id {
                overlay.requested = (None, None);
                overlay.scroll.end();
                effects.push(Effect::Send(UiCommand::JobOutput {
                    id,
                    offset: None,
                    before: None,
                }));
            }
        }
        KeyCode::Up => {
            overlay.selected = overlay.selected.saturating_sub(1);
            state.menu_focus_at_ms = Some(state.clock.elapsed_ms);
        }
        KeyCode::Down => {
            overlay.selected = (overlay.selected + 1).min(state.jobs.len().saturating_sub(1));
            state.menu_focus_at_ms = Some(state.clock.elapsed_ms);
        }
        KeyCode::PageUp => {
            overlay.selected = overlay.selected.saturating_sub(PICKER_NOMINAL_CAPACITY);
            state.menu_focus_at_ms = Some(state.clock.elapsed_ms);
        }
        KeyCode::PageDown => {
            overlay.selected = (overlay.selected + PICKER_NOMINAL_CAPACITY)
                .min(state.jobs.len().saturating_sub(1));
            state.menu_focus_at_ms = Some(state.clock.elapsed_ms);
        }
        KeyCode::Home => {
            overlay.selected = 0;
            state.menu_focus_at_ms = Some(state.clock.elapsed_ms);
        }
        KeyCode::End => {
            overlay.selected = state.jobs.len().saturating_sub(1);
            state.menu_focus_at_ms = Some(state.clock.elapsed_ms);
        }
        _ => {}
    }
    state.jobs_overlay = Some(overlay);
    state.revisions.focus += 1;
    effects.push(Effect::RequestRender);
    effects
}

/// `/mcp` overlay keys (DESIGN-SLIM-TUI §15.7.2): ↑↓/Home/End navigate, Enter
/// tests (connects lazily), `r` reconnects, `x` disconnects, `a` enables or
/// disables, `l` signs in (HTTP), `o` signs out (HTTP, confirmed), `t` trusts
/// the project, `d`/`Delete` arm removal (`y`/`Enter` confirms, anything else
/// cancels), `R` reloads, `Esc` closes and stops the worker's status watch.
fn reduce_mcp_key(state: &mut AppState, key: KeyEvent) -> Vec<Effect> {
    let Some(mut overlay) = state.mcp_overlay.clone() else {
        return vec![];
    };
    // Destructive bindings are plain key presses: a Ctrl/Alt-modified char
    // must not confirm a removal or fire a reconnect underneath the overlay.
    if key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    {
        return vec![];
    }
    if let Some(confirm) = overlay.confirm.take() {
        state.mcp_overlay = Some(overlay);
        state.revisions.status += 1;
        return match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                let command = match confirm {
                    McpConfirm::Remove(name) => UiCommand::McpRemove { name },
                    McpConfirm::Logout(name) => UiCommand::McpLogout { name },
                };
                vec![Effect::Send(command), Effect::RequestRender]
            }
            _ => vec![Effect::RequestRender],
        };
    }
    let count = state.mcp_servers.len();
    let selected = state.mcp_servers.get(overlay.selected).cloned();
    let acts = matches!(
        key.code,
        KeyCode::Enter
            | KeyCode::Delete
            | KeyCode::Char('r' | 'x' | 'a' | 'l' | 'o' | 't' | 'd' | 'R')
    );
    if acts {
        // The previous answer belongs to the previous action.
        overlay.notice = None;
    }
    let mut effects = Vec::new();
    match key.code {
        KeyCode::Esc => {
            state.mcp_overlay = None;
            return vec![
                Effect::Send(UiCommand::McpWatch { on: false }),
                Effect::RequestRender,
            ];
        }
        KeyCode::Up => {
            overlay.selected = move_selection(overlay.selected, count, -1);
            state.menu_focus_at_ms = Some(state.clock.elapsed_ms);
        }
        KeyCode::Down => {
            overlay.selected = move_selection(overlay.selected, count, 1);
            state.menu_focus_at_ms = Some(state.clock.elapsed_ms);
        }
        KeyCode::Home => {
            overlay.selected = 0;
            state.menu_focus_at_ms = Some(state.clock.elapsed_ms);
        }
        KeyCode::End => {
            overlay.selected = count.saturating_sub(1);
            state.menu_focus_at_ms = Some(state.clock.elapsed_ms);
        }
        KeyCode::Enter => {
            if let Some(server) = selected {
                effects.push(Effect::Send(UiCommand::McpTest { name: server.name }));
            }
        }
        KeyCode::Char('r') => {
            if let Some(server) = selected {
                effects.push(Effect::Send(UiCommand::McpReconnect { name: server.name }));
            }
        }
        KeyCode::Char('R') => effects.push(Effect::Send(UiCommand::McpRefresh)),
        KeyCode::Char('x') => {
            if let Some(server) = selected {
                effects.push(Effect::Send(UiCommand::McpDisconnect { name: server.name }));
            }
        }
        KeyCode::Char('a') => {
            if let Some(server) = selected {
                let enabled = server.status == McpStatusView::Disabled;
                effects.push(Effect::Send(UiCommand::McpEnable {
                    name: server.name,
                    enabled,
                }));
            }
        }
        KeyCode::Char('l') => {
            if let Some(server) = selected {
                if server.transport == "http" {
                    effects.push(Effect::Send(UiCommand::McpLogin {
                        name: server.name,
                        redirect_url: None,
                    }));
                } else {
                    overlay.notice = Some("Login OAuth só vale para servidores http".into());
                }
            }
        }
        KeyCode::Char('o') => {
            if let Some(server) = selected {
                if server.transport == "http" {
                    overlay.confirm = Some(McpConfirm::Logout(server.name));
                } else {
                    overlay.notice = Some("Login OAuth só vale para servidores http".into());
                }
            }
        }
        KeyCode::Char('t') => {
            if let Some(server) = selected {
                if server.status == McpStatusView::Untrusted {
                    effects.push(Effect::Send(UiCommand::McpTrust {
                        trust: true,
                        name: Some(server.name),
                    }));
                } else {
                    overlay.notice = Some("Só servidores de projeto sem confiança usam t".into());
                }
            }
        }
        KeyCode::Char('d') | KeyCode::Delete => {
            if let Some(server) = selected {
                overlay.confirm = Some(McpConfirm::Remove(server.name));
            }
        }
        _ => return vec![],
    }
    overlay.viewport_start = ensure_visible_start(
        overlay.viewport_start,
        overlay.selected,
        count,
        PICKER_NOMINAL_CAPACITY,
    );
    state.mcp_overlay = Some(overlay);
    state.revisions.status += 1;
    effects.push(Effect::RequestRender);
    effects
}

/// Sign-in panel keys: text and paste fill the redirect-URL field, `Enter`
/// hands it to the running sign-in, `Ctrl+Y` copies the authorization URL,
/// `Esc`/`Ctrl+C` cancel the sign-in.
fn reduce_mcp_signin_key(state: &mut AppState, key: KeyEvent) -> Vec<Effect> {
    if is_ctrl_v(&key) || is_shift_insert(&key) {
        return vec![Effect::PasteFromClipboard];
    }
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let Some(overlay) = state.mcp_overlay.as_mut() else {
        return vec![];
    };
    let Some(signin) = overlay.signin.as_mut() else {
        return vec![];
    };
    let mut effects = Vec::new();
    match key.code {
        KeyCode::Esc => return cancel_mcp_signin(state),
        KeyCode::Char('c') if control => return cancel_mcp_signin(state),
        KeyCode::Char('y') if control => {
            effects.push(Effect::CopyToClipboard(signin.url.expose().to_owned()));
        }
        KeyCode::Enter => {
            if signin.input.is_empty() {
                return vec![];
            }
            let redirect = std::mem::take(&mut signin.input);
            effects.push(Effect::Send(UiCommand::McpLogin {
                name: signin.name.clone(),
                redirect_url: Some(redirect.expose().to_owned()),
            }));
        }
        KeyCode::Backspace => {
            signin.input.pop();
        }
        KeyCode::Char(character)
            if !control && !alt && !character.is_control() && !character.is_whitespace() =>
        {
            let mut buffer = [0_u8; 4];
            if !signin.input.push_str_bounded(
                character.encode_utf8(&mut buffer),
                crate::app::MCP_SIGNIN_INPUT_MAX_CHARS,
            ) {
                overlay.notice = Some("URL grande demais (limite de 4096 caracteres)".into());
            }
        }
        _ => return vec![],
    }
    state.revisions.status += 1;
    effects.push(Effect::RequestRender);
    effects
}

/// Dismisses the sign-in panel and stops the sign-in behind it.
fn cancel_mcp_signin(state: &mut AppState) -> Vec<Effect> {
    let mut effects = Vec::new();
    if let Some(overlay) = state.mcp_overlay.as_mut() {
        if let Some(signin) = overlay.signin.take() {
            effects.push(Effect::Send(UiCommand::McpLoginCancel {
                name: signin.name,
            }));
        }
        if overlay.signin_only {
            state.mcp_overlay = None;
        }
    }
    state.revisions.status += 1;
    state.revisions.focus += 1;
    effects.push(Effect::RequestRender);
    effects
}

fn reduce_effort_key(state: &mut AppState, key: KeyEvent) -> Vec<Effect> {
    let Some(overlay) = state.effort_overlay.clone() else {
        return vec![];
    };
    let levels = overlay.levels();
    match key.code {
        KeyCode::Esc => {
            // Back to the model list underneath (G239): selection, filter and
            // folds were never torn down.
            state.effort_overlay = None;
        }
        KeyCode::Up | KeyCode::Left => {
            if let Some(current) = state.effort_overlay.as_mut() {
                current.selected = current.selected.saturating_sub(1);
                state.menu_focus_at_ms = Some(state.clock.elapsed_ms);
            }
        }
        KeyCode::Down | KeyCode::Right => {
            if let Some(current) = state.effort_overlay.as_mut() {
                current.selected = (current.selected + 1).min(levels.len().saturating_sub(1));
                state.menu_focus_at_ms = Some(state.clock.elapsed_ms);
            }
        }
        KeyCode::PageUp | KeyCode::Home => {
            if let Some(current) = state.effort_overlay.as_mut() {
                current.selected = 0;
                state.menu_focus_at_ms = Some(state.clock.elapsed_ms);
            }
        }
        KeyCode::PageDown | KeyCode::End => {
            if let Some(current) = state.effort_overlay.as_mut() {
                current.selected = levels.len().saturating_sub(1);
                state.menu_focus_at_ms = Some(state.clock.elapsed_ms);
            }
        }
        // Tab only toggles the Codex service tier; catalog models have no
        // speed knob, so the key stays inert instead of flipping a hidden flag.
        KeyCode::Tab if overlay.speed_toggle() => {
            if let Some(current) = state.effort_overlay.as_mut() {
                current.fast = !current.fast;
            }
        }
        KeyCode::Tab => return vec![],
        KeyCode::Enter => {
            let effort = overlay.effort();
            state.effort_overlay = None;
            let command = set_model_command(overlay.target, effort, overlay.fast);
            return vec![Effect::Send(command), Effect::RequestRender];
        }
        _ => return vec![],
    }
    state.revisions.status += 1;
    vec![Effect::RequestRender]
}

fn set_model_command(target: EffortTarget, effort: ReasoningEffort, fast: bool) -> UiCommand {
    let (provider, model, fast) = match target {
        EffortTarget::Codex(model) => (LoginProvider::OpenAiCodex, model, fast),
        EffortTarget::OpenCodeGo(model) => (LoginProvider::OpenCodeGo, model, false),
        EffortTarget::Zen(model) => (LoginProvider::OpenCodeZen, model, false),
        EffortTarget::ClinePass(model) => (LoginProvider::ClinePass, model, false),
        EffortTarget::CommandCode(model) => (LoginProvider::CommandCode, model, false),
        EffortTarget::Xai(model) => (LoginProvider::Xai, model, false),
        EffortTarget::OpenDesign(model) => (LoginProvider::OpenDesign, model, false),
        EffortTarget::Devin(model) => (LoginProvider::Devin, model, false),
        EffortTarget::Antigravity(model) => (LoginProvider::AntigravityCli, model, false),
        EffortTarget::Qoder(model) => (LoginProvider::QoderCli, model, false),
        EffortTarget::Vertex(model) => (LoginProvider::GoogleVertex, model, false),
        EffortTarget::Anthropic(model) => (LoginProvider::Anthropic, model, false),
    };
    UiCommand::SetModel {
        provider,
        model,
        effort: Some(effort),
        fast,
    }
}

fn reduce_login_key(state: &mut AppState, key: KeyEvent) -> Vec<Effect> {
    let Some(overlay) = state.login_overlay.clone() else {
        return vec![];
    };
    if key.code == KeyCode::Esc || is_ctrl_c(&key) {
        if key.code == KeyCode::Esc
            && !overlay.in_progress
            && matches!(overlay.stage, LoginStage::ApiKey(_))
        {
            if let Some(current) = state.login_overlay.as_mut() {
                current.stage = LoginStage::Providers;
            }
            state.revisions.status += 1;
            return vec![Effect::RequestRender];
        }
        let mut effects = Vec::new();
        if overlay.in_progress || matches!(overlay.stage, LoginStage::ManualCode(_)) {
            effects.push(Effect::Send(UiCommand::CancelLogin));
        }
        state.login_overlay = None;
        state.revisions.status += 1;
        effects.push(Effect::RequestRender);
        return effects;
    }
    if overlay.in_progress {
        return vec![];
    }
    if let LoginStage::ManualCode(ref code) = overlay.stage {
        match key.code {
            KeyCode::Backspace => {
                if let Some(LoginOverlay {
                    stage: LoginStage::ManualCode(current),
                    ..
                }) = state.login_overlay.as_mut()
                {
                    current.pop();
                }
            }
            KeyCode::Char(character)
                if !character.is_control()
                    && (!key.modifiers.contains(KeyModifiers::CONTROL)
                        || key.modifiers.contains(KeyModifiers::ALT)) =>
            {
                if code.char_len() < 4_096 {
                    if let Some(LoginOverlay {
                        stage: LoginStage::ManualCode(current),
                        ..
                    }) = state.login_overlay.as_mut()
                    {
                        current.push(character);
                    }
                }
            }
            KeyCode::Enter if !code.expose().trim().is_empty() => {
                if let Some(current) = state.login_overlay.as_mut() {
                    current.in_progress = true;
                    current.progress = Some("Concluindo login…".into());
                }
                return vec![
                    Effect::Send(UiCommand::SubmitLoginCode { code: code.clone() }),
                    Effect::RequestRender,
                ];
            }
            _ => return vec![],
        }
        state.revisions.status += 1;
        return vec![Effect::RequestRender];
    }
    if let LoginStage::ApiKey(ref api_key) = overlay.stage {
        match key.code {
            KeyCode::Backspace => {
                if let Some(LoginOverlay {
                    stage: LoginStage::ApiKey(current),
                    ..
                }) = state.login_overlay.as_mut()
                {
                    current.pop();
                }
            }
            KeyCode::Char(character)
                if !character.is_control()
                    && (!key.modifiers.contains(KeyModifiers::CONTROL)
                        || key.modifiers.contains(KeyModifiers::ALT)) =>
            {
                if api_key.char_len() < 4_096 {
                    if let Some(LoginOverlay {
                        stage: LoginStage::ApiKey(current),
                        ..
                    }) = state.login_overlay.as_mut()
                    {
                        current.push(character);
                    }
                }
            }
            KeyCode::Enter
                if !api_key.is_empty() || overlay.provider() == LoginProvider::GoogleVertex =>
            {
                if let Some(current) = state.login_overlay.as_mut() {
                    current.in_progress = true;
                }
                let provider = overlay.provider();
                return vec![
                    Effect::Send(UiCommand::SaveApiKey {
                        provider,
                        api_key: api_key.clone(),
                    }),
                    Effect::RequestRender,
                ];
            }
            _ => return vec![],
        }
        state.revisions.status += 1;
        return vec![Effect::RequestRender];
    }
    match key.code {
        KeyCode::Up => {
            if let Some(current) = state.login_overlay.as_mut() {
                current.selected = current.selected.saturating_sub(1);
                state.menu_focus_at_ms = Some(state.clock.elapsed_ms);
            }
        }
        KeyCode::Down => {
            if let Some(current) = state.login_overlay.as_mut() {
                current.selected = (current.selected + 1).min(11);
                state.menu_focus_at_ms = Some(state.clock.elapsed_ms);
            }
        }
        KeyCode::Home => {
            if let Some(current) = state.login_overlay.as_mut() {
                current.selected = 0;
                state.menu_focus_at_ms = Some(state.clock.elapsed_ms);
            }
        }
        KeyCode::End => {
            if let Some(current) = state.login_overlay.as_mut() {
                current.selected = 11;
                state.menu_focus_at_ms = Some(state.clock.elapsed_ms);
            }
        }
        KeyCode::Enter
            if overlay.provider() == LoginProvider::OpenCodeGo
                || overlay.provider() == LoginProvider::OpenCodeZen
                || overlay.provider() == LoginProvider::ClinePass
                || overlay.provider() == LoginProvider::CommandCode
                || overlay.provider() == LoginProvider::OpenDesign
                || overlay.provider() == LoginProvider::GoogleVertex =>
        {
            if let Some(current) = state.login_overlay.as_mut() {
                current.stage = LoginStage::ApiKey(Default::default());
            }
            state.revisions.status += 1;
            return vec![Effect::RequestRender];
        }
        KeyCode::Enter => {
            let provider = overlay.provider();
            if let Some(current) = state.login_overlay.as_mut() {
                current.in_progress = true;
            }
            return vec![
                Effect::Send(UiCommand::StartLogin(provider)),
                Effect::RequestRender,
            ];
        }
        _ => return vec![],
    }
    state.revisions.status += 1;
    vec![Effect::RequestRender]
}

fn reduce_palette_key(state: &mut AppState, key: KeyEvent) -> Vec<Effect> {
    let mut query = state.palette_query.clone().unwrap_or_default();
    let matches = palette_matches(&query);
    match key.code {
        KeyCode::Esc | KeyCode::F(1) => state.palette_query = None,
        KeyCode::Backspace => {
            query.pop();
            state.palette_query = Some(query);
            state.palette_selected = 0;
            state.palette_viewport_start = 0;
        }
        KeyCode::Up => {
            state.palette_selected = move_selection(state.palette_selected, matches.len(), -1)
        }
        KeyCode::Down => {
            state.palette_selected = move_selection(state.palette_selected, matches.len(), 1)
        }
        KeyCode::PageUp => {
            state.palette_selected = move_selection(
                state.palette_selected,
                matches.len(),
                -(PICKER_NOMINAL_CAPACITY as isize),
            )
        }
        KeyCode::PageDown => {
            state.palette_selected = move_selection(
                state.palette_selected,
                matches.len(),
                PICKER_NOMINAL_CAPACITY as isize,
            )
        }
        KeyCode::Home => state.palette_selected = 0,
        KeyCode::End => state.palette_selected = matches.len().saturating_sub(1),
        KeyCode::Enter => {
            state.palette_query = None;
            let command = matches
                .get(state.palette_selected)
                .copied()
                .unwrap_or_default();
            if command.is_empty() {
                state.revisions.focus += 1;
                return vec![Effect::RequestRender];
            }
            if matches!(command, "/rename" | "/image" | "/queue") {
                state.composer.clear();
                state.composer.insert_text(format!("{command} "));
                state.revisions.composer += 1;
                state.revisions.focus += 1;
                return vec![Effect::RequestRender];
            }
            // The palette is a temporary navigation surface. Dispatch through
            // the same slash handler, then restore the exact draft (including
            // cursor, attachments and undo history) behind it.
            let draft = std::mem::take(&mut state.composer);
            state.composer.insert_text(command);
            let effects = submit_composer(state);
            state.composer = draft;
            state.revisions.content += 1;
            let mut all = effects;
            all.insert(0, Effect::RequestRender);
            return all;
        }
        KeyCode::Char(character)
            if !character.is_control()
                && (!key.modifiers.contains(KeyModifiers::CONTROL)
                    || key.modifiers.contains(KeyModifiers::ALT)) =>
        {
            query.push(character);
            state.palette_query = Some(query);
            state.palette_selected = 0;
            state.palette_viewport_start = 0;
        }
        _ => {}
    }
    let updated_total = state
        .palette_query
        .as_deref()
        .map(palette_matches)
        .map_or(0, |matches| matches.len());
    if updated_total > 0 {
        state.palette_selected = state.palette_selected.min(updated_total - 1);
    } else {
        state.palette_selected = 0;
    }
    state.palette_viewport_start = ensure_visible_start(
        state.palette_viewport_start,
        state.palette_selected,
        updated_total,
        PICKER_NOMINAL_CAPACITY,
    );
    if state.palette_query.is_some() {
        state.menu_focus_at_ms = Some(state.clock.elapsed_ms);
    }
    state.revisions.focus += 1;
    vec![Effect::RequestRender]
}

/// Moves the viewport. `wheel` is the mouse wheel: the same steps, but never
/// fold navigation, and it leaves no block selected. Keyboard moves keep
/// selecting whatever block the pinned view rests on.
fn reduce_scroll(state: &mut AppState, intent: ScrollIntent, metrics: &ScrollMetrics, wheel: bool) {
    if metrics.viewport_rows == 0 {
        return;
    }
    if wheel && metrics.total_rows <= metrics.viewport_rows {
        // Everything is on screen: there is nothing to scroll. A selection
        // made earlier by keyboard is dropped, the view stays where it is.
        if state.scroll.pointer != state.scroll.is_pinned() {
            state.scroll.pointer = state.scroll.is_pinned();
            state.revisions.viewport += 1;
        }
        return;
    }
    let was_live = state.scroll.is_live_edge();
    let live_mode = state.scroll.mode.clone();
    let pin = |anchor: Option<crate::app::ScrollAnchor>| {
        anchor.map_or(FollowMode::Top, FollowMode::Pinned)
    };
    let fold_navigation = matches!(
        intent,
        ScrollIntent::Up | ScrollIntent::Down | ScrollIntent::PageUp | ScrollIntent::PageDown
    );
    let fitted_fold_mode = if wheel {
        None
    } else if was_live && intent == ScrollIntent::Up {
        metrics
            .last_visible_foldable_anchor
            .clone()
            .map(FollowMode::Pinned)
    } else if fold_navigation && !was_live && metrics.total_rows <= metrics.viewport_rows {
        fitted_fold_navigation(metrics, intent)
    } else {
        None
    };
    state.scroll.mode = if let Some(mode) = fitted_fold_mode {
        mode
    } else {
        match intent {
            ScrollIntent::LiveEdge => FollowMode::LiveEdge { prompt_id: None },
            ScrollIntent::Top => FollowMode::Top,
            ScrollIntent::Up => pin(metrics.up_anchor.clone()),
            ScrollIntent::PageUp => pin(metrics.page_up_anchor.clone()),
            ScrollIntent::Down => {
                if was_live {
                    live_mode
                } else if metrics.viewport_start.saturating_add(1) >= metrics.bottom_start
                    || metrics.down_anchor.is_none()
                {
                    FollowMode::LiveEdge { prompt_id: None }
                } else {
                    pin(metrics.down_anchor.clone())
                }
            }
            ScrollIntent::PageDown => {
                if was_live {
                    live_mode
                } else if metrics
                    .viewport_start
                    .saturating_add(metrics.viewport_rows.max(1))
                    >= metrics.bottom_start
                    || metrics.page_down_anchor.is_none()
                {
                    FollowMode::LiveEdge { prompt_id: None }
                } else {
                    pin(metrics.page_down_anchor.clone())
                }
            }
        }
    };
    state.scroll.pointer = wheel && state.scroll.is_pinned();
    if state.scroll.is_live_edge() {
        state.scroll.unseen = 0;
    }
    state.revisions.viewport += 1;
}

fn fitted_fold_navigation(metrics: &ScrollMetrics, intent: ScrollIntent) -> Option<FollowMode> {
    let anchor = match intent {
        ScrollIntent::Up => &metrics.up_anchor,
        ScrollIntent::Down => &metrics.down_anchor,
        ScrollIntent::PageUp => &metrics.page_up_anchor,
        ScrollIntent::PageDown => &metrics.page_down_anchor,
        ScrollIntent::Top | ScrollIntent::LiveEdge => return None,
    };
    anchor.clone().map(FollowMode::Pinned)
}
#[cfg(test)]
mod tests;

#[cfg(test)]
mod palette_tests;

#[cfg(test)]
mod slash_tests;

#[cfg(test)]
mod queued_prompt_tests;

#[cfg(test)]
mod history_tests;
#[cfg(test)]
mod mcp_tests;
#[cfg(test)]
mod mention_tests;
#[cfg(test)]
mod picker_tests;
#[cfg(test)]
mod shell_tests;

#[cfg(test)]
mod fix_l9_tests {
    use super::*;
    use crate::api::CatalogSource;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(ch: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
    }

    fn sample_model(id: &str) -> OpenCodeModelView {
        OpenCodeModelView {
            id: id.into(),
            name: id.into(),
            context_window_tokens: 128_000,
            max_output_tokens: 8_192,
            reasoning_levels: vec![ReasoningEffort::Low, ReasoningEffort::High],
            accepts_images: true,
        }
    }

    #[test]
    fn f38_ctrl_l_over_slash_popup_routes_navigation_and_enter_to_model_overlay() {
        let mut state = AppState::new();
        state.auth_provider = Some(LoginProvider::GoogleVertex);
        state.model = "gemini-alpha".into();
        state.apply_event(UiEvent::VertexCatalogLoaded {
            models: vec![sample_model("gemini-alpha"), sample_model("gemini-beta")],
            source: CatalogSource::Fallback,
        });

        reduce(&mut state, Action::Key(key(KeyCode::Char('/'))));
        assert!(state.slash_suggestions.is_some());

        reduce(&mut state, Action::Key(ctrl('l')));
        assert!(state.model_overlay.is_some());
        assert!(state.slash_suggestions.is_none());
        assert!(state.mention_suggestions.is_none());

        // Skills/workspace updates must not reopen slash suggestions beneath a modal.
        reduce(
            &mut state,
            Action::UiEventReceived(UiEvent::WorkspaceChanged {
                cwd: "/tmp/demo".into(),
                skill_names: vec!["demo-skill".into()],
            }),
        );
        assert!(state.slash_suggestions.is_none());

        let initial_selected = state.model_overlay.as_ref().unwrap().selected;
        reduce(&mut state, Action::Key(key(KeyCode::Down)));
        assert_eq!(
            state.model_overlay.as_ref().unwrap().selected,
            initial_selected + 1
        );

        let effects = reduce(&mut state, Action::Key(key(KeyCode::Enter)));
        assert!(state.model_overlay.is_none());
        assert_eq!(state.composer.payload(), "/");
        assert!(effects.iter().any(|effect| matches!(
            effect,
            Effect::Send(UiCommand::SetModel {
                provider: LoginProvider::GoogleVertex,
                model,
                ..
            }) if model == "gemini-beta"
        )));
    }

    #[test]
    fn f38_modal_handles_ctrl_c_before_stale_suggestions() {
        let mut state = AppState::new();
        state.composer.insert_text("/");
        sync_slash_suggestions(&mut state);
        assert!(state.slash_suggestions.is_some());

        state.model_overlay = Some(ModelOverlay::for_current(
            &state.model,
            state.auth_provider,
            &state.model_catalogs(),
        ));
        reduce(&mut state, Action::Key(ctrl('c')));
        assert!(state.model_overlay.is_none());
        assert!(state.slash_suggestions.is_some());
    }

    #[test]
    fn f39_single_line_inputs_reject_newline_control_chars() {
        let newline = Action::Key(key(KeyCode::Char('\n')));

        let mut search_state = AppState::new();
        search_state.search = Some(SearchState::default());
        reduce(&mut search_state, newline.clone());
        assert_eq!(search_state.search.as_ref().unwrap().query, "");

        let mut picker_state = AppState::new();
        let _ = picker_state.open_session_picker(PickerKind::Resume);
        reduce(&mut picker_state, newline.clone());
        assert_eq!(picker_state.session_picker.as_ref().unwrap().filter, "");

        let mut model_state = AppState::new();
        model_state.model_overlay = Some(ModelOverlay::for_current(
            &model_state.model,
            model_state.auth_provider,
            &model_state.model_catalogs(),
        ));
        reduce(&mut model_state, newline.clone());
        assert_eq!(model_state.model_overlay.as_ref().unwrap().filter, "");

        let mut api_key_state = AppState::new();
        api_key_state.login_overlay = Some(LoginOverlay {
            selected: 0,
            stage: LoginStage::ApiKey(Default::default()),
            in_progress: false,
            ..Default::default()
        });
        reduce(&mut api_key_state, newline.clone());
        assert!(matches!(
            api_key_state.login_overlay.as_ref().unwrap().stage,
            LoginStage::ApiKey(ref value) if value.expose().is_empty()
        ));

        let mut manual_code_state = AppState::new();
        manual_code_state.login_overlay = Some(LoginOverlay {
            selected: 0,
            stage: LoginStage::ManualCode(Default::default()),
            in_progress: false,
            ..Default::default()
        });
        reduce(&mut manual_code_state, newline.clone());
        assert!(matches!(
            manual_code_state.login_overlay.as_ref().unwrap().stage,
            LoginStage::ManualCode(ref value) if value.expose().is_empty()
        ));

        let mut palette_state = AppState::new();
        palette_state.palette_query = Some(String::new());
        reduce(&mut palette_state, newline);
        assert_eq!(palette_state.palette_query.as_deref(), Some(""));
    }
}
