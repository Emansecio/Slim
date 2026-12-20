use super::*;

pub(super) fn render_session_rail(
    frame: &mut ratatui::Frame,
    area: ratatui::layout::Rect,
    state: &AppState,
    palette: &Palette,
    capabilities: Capabilities,
) {
    if area.height == 0 {
        return;
    }
    frame.render_widget(
        ratatui::widgets::Block::default().style(palette.surface),
        area,
    );
    let projection = session_rail_projection(state, area.width as usize, state.working);
    let mut spans = session_rail_spans(
        &projection.identity,
        projection.title.clone(),
        projection.folder.clone(),
        palette,
        capabilities,
    );
    // Where the session runs is all this row says; who it talks to (provider,
    // model, effort) reads together in the footer.
    if projection.gap > 0 {
        spans.push(Span::raw(" ".repeat(projection.gap)));
    }
    if !projection.status.is_empty() {
        spans.push(Span::styled(projection.status, palette.secondary));
    }
    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(palette.surface),
        area,
    );
}

/// The rail as spans: the brand (and a session title's lead-in) in the
/// secondary tone, the title and the project folder in the text tone, and the
/// rest (separators, the parent path) quiet. With `NO_COLOR` the tones
/// collapse into one, so the project folder is told apart by weight alone.
pub(super) fn session_rail_spans(
    identity: &str,
    title: Option<std::ops::Range<usize>>,
    folder: Option<std::ops::Range<usize>>,
    palette: &Palette,
    capabilities: Capabilities,
) -> Vec<Span<'static>> {
    let on_boundary = |range: &std::ops::Range<usize>| {
        identity.is_char_boundary(range.start) && identity.is_char_boundary(range.end)
    };
    let title = title.filter(on_boundary);
    let folder = folder.filter(on_boundary);
    let folder_style = if capabilities.color_depth == ColorDepth::None {
        palette.secondary.add_modifier(Modifier::BOLD)
    } else {
        palette.secondary
    };
    // Where the muted lead ends: before the title, or after `SLIM`.
    let lead_end = match &title {
        Some(range) => range.start,
        None if identity.starts_with("SLIM") => 4,
        None => 0,
    };
    let mut cuts = vec![0, lead_end.min(identity.len()), identity.len()];
    for range in title.iter().chain(folder.iter()) {
        cuts.extend([range.start, range.end]);
    }
    cuts.sort_unstable();
    cuts.dedup();
    cuts.windows(2)
        .filter(|pair| pair[0] < pair[1])
        .map(|pair| {
            let (start, end) = (pair[0], pair[1]);
            let inside = |range: &Option<std::ops::Range<usize>>| {
                range
                    .as_ref()
                    .is_some_and(|range| range.start <= start && end <= range.end)
            };
            let style = if inside(&title) {
                palette.secondary
            } else if inside(&folder) {
                folder_style
            } else if end <= lead_end {
                palette.muted
            } else {
                palette.muted
            };
            Span::styled(identity[start..end].to_owned(), style)
        })
        .collect()
}


pub(super) fn render_todo_dock(
    frame: &mut ratatui::Frame,
    area: ratatui::layout::Rect,
    state: &AppState,
    palette: &Palette,
    capabilities: Capabilities,
) {
    frame.render_widget(
        ratatui::widgets::Block::default().style(palette.surface_alt),
        area,
    );
    if area.height == 0 || area.width == 0 {
        return;
    }
    let width = area.width as usize;
    let summary = crate::todo::summary(state);
    if area.height == 1 {
        let compact = crate::todo::compact_summary(state, width);
        let parts: Vec<&str> = compact.split(" · ").collect();
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut used = 0usize;
        for (index, part) in parts.iter().enumerate() {
            if index > 0 {
                if used + 3 > width {
                    break;
                }
                spans.push(Span::styled(" · ", palette.muted));
                used += 3;
            }
            let room = width.saturating_sub(used);
            if room == 0 {
                break;
            }
            if index == 0 && part.starts_with("TODO ") {
                let rest = &part[5..];
                spans.push(Span::styled("TODO ", palette.muted));
                used += 5;
                let title_room = width.saturating_sub(used);
                let shown = truncate_cells(rest, title_room);
                used += UnicodeWidthStr::width(shown.as_str());
                spans.push(Span::styled(shown, palette.text));
            } else {
                let style = if part.contains("bloquead") {
                    palette.error
                } else if part.contains("andamento") {
                    palette.warning
                } else {
                    palette.secondary
                };
                let shown = truncate_cells(part, room);
                used += UnicodeWidthStr::width(shown.as_str());
                spans.push(Span::styled(shown, style));
            }
        }
        frame.render_widget(Paragraph::new(Line::from(spans)), area);
        return;
    }
    let indices = crate::todo::ordered_indices(state);
    let capacity = area.height.saturating_sub(2).max(1) as usize;
    let selected = indices
        .iter()
        .position(|index| *index == state.todo_selected)
        .unwrap_or(0);
    let window = visible_window(
        indices.len(),
        if state.todo_focused { selected } else { 0 },
        capacity,
        0,
    );
    let start = window.start;
    let end = window.end;
    let mut rows = vec![Line::from(Span::styled(
        truncate_cells(&summary, width),
        if state.todo_focused {
            palette.text
        } else {
            palette.secondary
        },
    ))];
    for index in &indices[start..end] {
        let item = &state.todo_items[*index];
        let selected = state.todo_focused && *index == state.todo_selected;
        let (marker, fallback, style) = match item.status {
            TodoItemStatus::InProgress => ('◌', '~', palette.warning),
            TodoItemStatus::Blocked => ('!', '!', palette.error),
            TodoItemStatus::Pending => ('○', 'o', palette.text),
            TodoItemStatus::Completed => ('✓', '+', palette.muted),
            TodoItemStatus::Cancelled => ('×', 'x', palette.muted),
        };
        let offset = if selected { state.todo_title_offset } else { 0 };
        let label = truncate_cells(
            &crate::todo::visible_title(&crate::todo::item_text(item), offset),
            width.saturating_sub(3),
        );
        let row = Line::from(vec![
            Span::styled(if selected { "> " } else { "  " }, palette.text),
            Span::styled(glyph(capabilities, marker, fallback).to_string(), style),
            Span::styled(
                label,
                if selected {
                    style.add_modifier(Modifier::BOLD)
                } else {
                    style
                },
            ),
        ]);
        rows.push(if selected {
            row.style(palette.menu_selected)
        } else {
            row
        });
    }
    if rows.len() < area.height as usize {
        let hidden = indices.len().saturating_sub(end - start);
        let mut hint = if state.todo_focused {
            format!(
                "{}/{} · ↑↓ tarefas · ←→ título · Tab voltar · Esc recolher",
                selected + 1,
                indices.len()
            )
        } else {
            "Alt+T navegar · Ctrl+T recolher".into()
        };
        if hidden > 0 {
            hint = format!("+{hidden} fora da vista · {hint}");
        }
        if let Some(updated) = state.todo_updated_ms {
            // Relative age is visible only while running, when the status clock ticks.
            if state.working {
                hint.push_str(&format!(
                    " · atualizado há {}s",
                    state.clock.elapsed_ms.saturating_sub(updated) / 1000
                ));
            }
        }
        rows.push(Line::from(Span::styled(
            truncate_cells(&hint, width),
            palette.secondary,
        )));
    }
    frame.render_widget(Paragraph::new(rows).style(palette.surface_alt), area);
}


pub(super) fn render_welcome(
    frame: &mut ratatui::Frame,
    area: ratatui::layout::Rect,
    state: &AppState,
    palette: &Palette,
    capabilities: Capabilities,
) {
    let connected = state.authenticated;
    let title_style = palette
        .text
        .patch(Style::default().add_modifier(Modifier::BOLD));
    let inset = if area.width > 4 { 2 } else { 1 };
    let content_area = if area.width > inset * 2 {
        ratatui::layout::Rect {
            x: area.x + inset,
            width: area.width - (inset * 2),
            ..area
        }
    } else {
        area
    };
    let block_width = content_area.width as usize;
    let lines = if connected {
        let mut lines = vec![Line::from(vec![
            Span::styled("◆ ", palette.assistant),
            Span::styled("SLIM", title_style),
            Span::styled(concat!("  v", env!("CARGO_PKG_VERSION")), palette.muted),
        ])];
        if area.height >= 2 && !is_trivial_cwd(&state.cwd) {
            lines.push(Line::from(Span::styled(
                truncate_display_width(&display_cwd(&state.cwd), block_width),
                palette.muted,
            )));
        }
        lines
    } else if area.height <= 5 {
        let mut lines = vec![
            Line::from(vec![
                Span::styled("◆ ", palette.accent),
                Span::styled("SLIM", title_style),
                Span::styled(concat!("  v", env!("CARGO_PKG_VERSION")), palette.muted),
            ]),
            Line::from(vec![
                Span::styled("○ ", palette.muted),
                Span::styled("Não conectado · /login", palette.accent),
            ]),
        ];
        if area.height >= 3 {
            lines.push(Line::from(Span::styled(
                truncate_display_width("Use /login para conectar", block_width),
                palette.accent,
            )));
        }
        lines
    } else {
        let mut lines = vec![
            Line::from(vec![
                Span::styled("◆ ", palette.accent),
                Span::styled("SLIM", title_style),
                Span::styled(concat!("  v", env!("CARGO_PKG_VERSION")), palette.muted),
            ]),
            Line::from(vec![
                Span::styled("○ ", palette.muted),
                Span::styled(
                    truncate_display_width("Não conectado", block_width.saturating_sub(2)),
                    palette.muted,
                ),
            ]),
            Line::from(Span::styled(
                truncate_display_width("Use /login para conectar", block_width),
                palette.accent,
            )),
        ];
        if area.height >= 7 && !is_trivial_cwd(&state.cwd) {
            lines.push(Line::from(Span::styled(
                truncate_display_width(&display_cwd(&state.cwd), block_width),
                palette.muted,
            )));
        }
        lines
    };
    let _ = capabilities;
    let welcome_height = (lines.len() as u16).min(content_area.height);
    // Optically centered: a little more air below than above.
    let top = content_area.height.saturating_sub(welcome_height) * 2 / 5;
    let welcome_area = ratatui::layout::Rect {
        y: content_area.y + top,
        height: welcome_height,
        ..content_area
    };
    frame.render_widget(
        Paragraph::new(lines).alignment(Alignment::Center),
        welcome_area,
    );
}


pub(super) fn render_divider(frame: &mut ratatui::Frame, area: ratatui::layout::Rect, style: Style) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "─".repeat(area.width as usize),
            style,
        ))),
        area,
    );
}


pub(super) fn composer_label(state: &AppState, area_width: u16, total_lines: usize) -> String {
    let lines = (total_lines > 1).then(|| format!("{total_lines} linhas"));
    let question = question_composer_hint(state).map(str::to_owned);
    let queue = if state.queue_paused {
        let pending = state.queued_prompts.len();
        Some(format!(
            "fila pausada · {pending} pendente{} · /queue resume",
            if pending == 1 { "" } else { "s" }
        ))
    } else if state.working && !state.composer.is_empty() {
        Some("Enter envia agora".to_owned())
    } else {
        None
    };
    let images = (!state.attachment_labels.is_empty()).then(|| {
        format!(
            "{} imagem{}",
            state.attachment_labels.len(),
            if state.attachment_labels.len() == 1 {
                ""
            } else {
                "s"
            }
        )
    });
    let metadata = [question, queue, images, lines]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
    if metadata.is_empty() {
        String::new()
    } else {
        format!(
            " {} ",
            truncate_cells(&metadata, area_width.saturating_sub(4) as usize)
        )
    }
}

pub(super) fn render_composer(
    frame: &mut ratatui::Frame,
    area: ratatui::layout::Rect,
    state: &AppState,
    palette: &Palette,
    capabilities: Capabilities,
    cache: &mut WrapCache,
    cursor_focused: bool,
) {
    if area.height == 0 {
        return;
    }
    let focused = cursor_focused;
    let draft = state.composer.payload();
    let shell_mode = draft.starts_with('!') && !draft.starts_with("!!");
    let prompt = if shell_mode {
        "! "
    } else if capabilities.color_depth == ColorDepth::None {
        "> "
    } else {
        "❯ "
    };
    let glyph_style = if !focused {
        palette.muted
    } else if shell_mode {
        palette.warning
    } else {
        palette.accent
    };
    let prompt_width = UnicodeWidthStr::width(prompt);
    let boxed = area.height >= 3;
    // Keyed by composer revision + width: unchanged drafts skip the O(draft)
    // snapshot rebuild every frame.
    let snapshot_width = composer_text_budget_for_area(area.width, boxed);
    let snapshot = cache.composer_snapshot(&state.composer, snapshot_width as u16);
    let content_area = if boxed {
        let label = composer_label(state, area.width, snapshot.total_lines);
        let rule_style = if (shell_mode && focused) || state.cancellation.is_some() {
            palette.warning
        } else {
            palette.border
        };
        let rule_width = usize::from(area.width);
        let buf = frame.buffer_mut();
        buf.set_style(area, palette.composer_bg);
        let top_rule = Line::from(Span::styled("─".repeat(rule_width), rule_style));
        buf.set_line(area.x, area.y, &top_rule, area.width);
        let bottom_rule = if label.is_empty() || rule_width < 6 {
            Line::from(Span::styled("─".repeat(rule_width), rule_style))
        } else {
            let lead = 2usize;
            let label_w = UnicodeWidthStr::width(label.as_str()).min(rule_width.saturating_sub(lead));
            let shown_label = truncate_cells(&label, label_w);
            let shown_w = UnicodeWidthStr::width(shown_label.as_str());
            let tail = rule_width.saturating_sub(lead + shown_w);
            let mut spans = vec![
                Span::styled("─".repeat(lead), rule_style),
                Span::styled(shown_label, palette.muted),
            ];
            if tail > 0 {
                spans.push(Span::styled("─".repeat(tail), rule_style));
            }
            Line::from(spans)
        };
        buf.set_line(
            area.x,
            area.bottom().saturating_sub(1),
            &bottom_rule,
            area.width,
        );
        ratatui::layout::Rect {
            x: area.x,
            y: area.y + 1,
            width: area.width,
            height: area.height - 2,
        }
    } else {
        frame.render_widget(RatatuiBlock::default().style(palette.composer_bg), area);
        area
    };
    if content_area.width == 0 || content_area.height == 0 {
        return;
    }
    let text_budget = composer_text_budget_for_area(content_area.width, false);
    let attachment_rows = attachment_rows(&state.attachment_labels);
    let total_rows = attachment_rows + snapshot.total_lines;
    let cursor_row = attachment_rows + snapshot.cursor_line;
    let visible_rows = content_area.height as usize;
    let max_start = total_rows.saturating_sub(visible_rows);
    let start = cursor_row
        .saturating_sub(visible_rows.saturating_sub(1))
        .min(max_start);
    let end = start.saturating_add(visible_rows).min(total_rows);
    let mut cursor_x = prompt_width;
    let placeholder = composer_placeholder(state, focused);
    let mut rendered = Vec::with_capacity(end.saturating_sub(start));
    for row_index in start..end {
        if row_index < attachment_rows {
            let label = if row_index + 1 == attachment_rows
                && state.attachment_labels.len() > attachment_rows
            {
                format!(
                    "imagem · +{} mais",
                    state.attachment_labels.len() - row_index
                )
            } else {
                format!("imagem · {}", state.attachment_labels[row_index])
            };
            rendered.push(Line::from(vec![
                Span::styled("  ", palette.composer_bg),
                Span::styled(
                    truncate_cells(&sanitize_terminal_text(&label), text_budget),
                    palette.secondary,
                ),
            ]));
            continue;
        }
        let line_index = row_index - attachment_rows;
        let line = sanitize_terminal_text(&snapshot.lines[line_index]);
        let is_cursor_line = line_index == snapshot.cursor_line;
        let (hint, visible, local_cursor) = if is_cursor_line {
            composer_cursor_window(&line, snapshot.cursor_cell, text_budget)
        } else {
            ("", take_head_cells(&line, text_budget), 0)
        };
        if is_cursor_line {
            cursor_x = prompt_width + UnicodeWidthStr::width(hint) + local_cursor;
        }
        if let Some(placeholder) = placeholder.filter(|_| is_cursor_line && line.is_empty()) {
            rendered.push(Line::from(vec![
                Span::styled(prompt, glyph_style),
                Span::styled(truncate_cells(placeholder, text_budget), palette.muted),
            ]));
            continue;
        }
        rendered.push(Line::from(vec![
            Span::styled(
                if is_cursor_line { prompt } else { "  " },
                if is_cursor_line {
                    glyph_style
                } else {
                    palette.muted
                },
            ),
            Span::styled(hint.to_owned(), palette.muted),
            Span::styled(visible, palette.text.patch(palette.composer_bg)),
        ]));
    }
    frame.render_widget(
        Paragraph::new(rendered).style(palette.composer_bg),
        content_area,
    );
    if focused {
        let cursor_y = cursor_row.saturating_sub(start) as u16;
        frame.set_cursor_position((
            content_area.x + (cursor_x as u16).min(content_area.width.saturating_sub(1)),
            content_area.y + cursor_y.min(content_area.height.saturating_sub(1)),
        ));
    }
}

/// Muted hint on an empty, focused composer once the conversation started.
/// The welcome keeps its own contextual hint, and pending questions or
/// attachments already describe what Enter does.
pub(super) fn composer_placeholder(state: &AppState, focused: bool) -> Option<&'static str> {
    if !focused
        || !state.composer.is_empty()
        || !state.attachment_labels.is_empty()
        || question_composer_hint(state).is_some()
    {
        return None;
    }
    if state.blocks().is_empty() {
        return Some(if state.authenticated {
            "Descreva uma tarefa · @ arquivo"
        } else {
            "Use /login para conectar"
        });
    }
    Some(if state.working {
        "Enviar enquanto executa…"
    } else {
        "Próxima tarefa…"
    })
}

pub(super) fn attachment_rows(labels: &[String]) -> usize {
    labels.len().min(2)
}

pub(super) fn composer_cursor_window(
    text: &str,
    cursor_cell: usize,
    budget: usize,
) -> (&'static str, String, usize) {
    let width = UnicodeWidthStr::width(text);
    if width <= budget {
        return ("", text.to_owned(), cursor_cell.min(width));
    }
    if cursor_cell < budget {
        return ("", take_head_cells(text, budget), cursor_cell);
    }
    let hint_width = UnicodeWidthStr::width(COMPOSER_OVERFLOW_HINT);
    let reserve_cursor = usize::from(cursor_cell >= width);
    let visible_budget = budget.saturating_sub(hint_width + reserve_cursor);
    let start_cell = cursor_cell.saturating_sub(visible_budget);
    (
        COMPOSER_OVERFLOW_HINT,
        take_cell_window(text, start_cell, visible_budget),
        cursor_cell.saturating_sub(start_cell),
    )
}

pub(super) fn take_head_cells(text: &str, budget: usize) -> String {
    take_cell_window(text, 0, budget)
}

pub(super) fn take_cell_window(text: &str, start_cell: usize, budget: usize) -> String {
    let mut position = 0usize;
    let mut used = 0usize;
    let mut visible = String::new();
    for grapheme in text.graphemes(true) {
        let width = UnicodeWidthStr::width(grapheme);
        if position + width <= start_cell {
            position += width;
            continue;
        }
        if used + width > budget {
            break;
        }
        visible.push_str(grapheme);
        used += width;
        position += width;
    }
    visible
}

pub(super) fn render_operational_bar(
    frame: &mut ratatui::Frame,
    area: ratatui::layout::Rect,
    state: &AppState,
    palette: &Palette,
    capabilities: Capabilities,
    activity: Option<FooterActivity>,
    cache: &mut WrapCache,
) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let activity_visible = activity.is_some();
    if area.height == 1 && area.width >= 72 {
        let line = split_footer_line(state, area, palette, capabilities, activity, cache);
        let buf = frame.buffer_mut();
        buf.set_style(area, palette.surface);
        buf.set_line(area.x, area.y, &line, area.width);
        return;
    }
    let lines = cache.footer_lines(state, area.width, area.height, activity_visible);
    let buf = frame.buffer_mut();
    buf.set_style(area, palette.surface);
    let last = lines.len().saturating_sub(1);
    for (index, text) in lines.iter().enumerate() {
        let line = match activity {
            // The last row is where the run reads: its phase, then the
            // controls that fit beside it. Controls win over the phase.
            Some(activity) if index == last => {
                activity_footer_line(state, area, palette, capabilities, activity, cache)
            }
            _ => footer_line(
                index,
                area.height,
                text,
                state,
                activity_visible,
                capabilities,
                palette,
            ),
        };
        buf.set_line(area.x, area.y + index as u16, &line, area.width);
    }
}

/// Single-row `fx`-style split status bar (`width >= 72`): metadata or live
/// shimmer phase on the left, contextual controls flush-right.
fn split_footer_line(
    state: &AppState,
    area: ratatui::layout::Rect,
    palette: &Palette,
    capabilities: Capabilities,
    activity: Option<FooterActivity>,
    cache: &mut WrapCache,
) -> Line<'static> {
    let width = usize::from(area.width);
    let activity_visible = activity.is_some();
    let controls_full = cache
        .footer_lines(state, area.width, 2, activity_visible)
        .last()
        .cloned()
        .unwrap_or_default();
    let (left_spans, right_spans) = if let Some(act) = activity {
        let near_budget = budget_near_limit(state.turns_used, state.max_turns)
            || budget_near_limit(state.tools_used_read, state.max_read_tool_calls)
            || budget_near_limit(state.tools_used_mutating, state.max_mutating_tool_calls);
        let controls_w = UnicodeWidthStr::width(controls_full.as_str());
        let right_text = if !near_budget && width > controls_w + 18 {
            let meta_budget = width.saturating_sub(controls_w + 5).min(48);
            let meta = crate::view_model::model_metadata(state, meta_budget);
            if !meta.is_empty()
                && UnicodeWidthStr::width(meta.as_str()) + 3 + controls_w + 12 <= width
            {
                format!("{meta} · {controls_full}")
            } else {
                controls_full.clone()
            }
        } else {
            controls_full.clone()
        };
        let right_w = UnicodeWidthStr::width(right_text.as_str());
        let left_budget = width.saturating_sub(right_w + 2);
        let mut left = if left_budget > 0 {
            activity_spans(
                state,
                left_budget.min(usize::from(u16::MAX)) as u16,
                palette,
                act,
                true,
            )
        } else {
            Vec::new()
        };
        let left_w: usize = left.iter().map(Span::width).sum();
        if left_w > left_budget {
            left = truncate_spans(left, left_budget);
        }
        let right = footer_line(1, 2, &right_text, state, true, capabilities, palette)
            .spans
            .into_iter()
            .map(|span| {
                let keep_alert = span.style.fg == palette.warning.fg
                    || span.style.fg == palette.error.fg;
                if keep_alert {
                    span
                } else {
                    Span::styled(span.content, palette.muted)
                }
            })
            .collect();
        (left, right)
    } else if !state.authenticated {
        let left = footer_line(1, 2, &controls_full, state, false, capabilities, palette).spans;
        let left_w: usize = left.iter().map(Span::width).sum();
        let meta = crate::view_model::model_metadata(state, width.saturating_sub(left_w + 2));
        let right_text = if !meta.is_empty() {
            meta
        } else {
            "Ctrl+C sair".to_owned()
        };
        let right_w = UnicodeWidthStr::width(right_text.as_str());
        let right = if left_w + 2 + right_w <= width {
            vec![Span::styled(right_text, palette.muted)]
        } else {
            Vec::new()
        };
        (left, right)
    } else {
        let right_spans =
            footer_line(1, 2, &controls_full, state, false, capabilities, palette).spans;
        let right_w: usize = right_spans.iter().map(Span::width).sum();
        let left_budget = width.saturating_sub(right_w + 2);
        let meta = crate::view_model::model_metadata(state, left_budget);
        let left_spans = if meta.is_empty() {
            Vec::new()
        } else {
            footer_line(0, 2, &meta, state, false, capabilities, palette).spans
        };
        (left_spans, right_spans)
    };
    let left_w: usize = left_spans.iter().map(Span::width).sum();
    let right_w: usize = right_spans.iter().map(Span::width).sum();
    let gap = width.saturating_sub(left_w + right_w);
    let mut spans = Vec::with_capacity(left_spans.len() + right_spans.len() + 1);
    spans.extend(left_spans);
    if !right_spans.is_empty() && gap > 0 {
        spans.push(Span::raw(" ".repeat(gap)));
    }
    spans.extend(right_spans);
    Line::from(spans)
}

pub(super) fn activity_footer_line(
    state: &AppState,
    area: ratatui::layout::Rect,
    palette: &Palette,
    capabilities: Capabilities,
    activity: FooterActivity,
    cache: &mut WrapCache,
) -> Line<'static> {
    const SEPARATOR: &str = " · ";
    let width = usize::from(area.width);
    let mut spans = activity_spans(state, area.width, palette, activity, area.width >= 72);
    let phase_width: usize = spans.iter().map(Span::width).sum();
    let separator_width = UnicodeWidthStr::width(SEPARATOR);
    let room = width.saturating_sub(phase_width + separator_width);
    let fitted = |cache: &mut WrapCache, room: usize| {
        cache
            .footer_lines(
                state,
                room.min(usize::from(u16::MAX)) as u16,
                area.height,
                true,
            )
            .last()
            .cloned()
            .unwrap_or_default()
    };
    let mut controls = if room > 0 {
        fitted(cache, room)
    } else {
        String::new()
    };
    if controls.is_empty() {
        // Not even the shortest control fits beside the phase: keep the
        // control and cut the phase.
        // Leave the indicator and a few cells of the phase.
        controls = fitted(cache, width.saturating_sub(separator_width + 4));
        let control_width = UnicodeWidthStr::width(controls.as_str());
        spans = truncate_spans(spans, width.saturating_sub(control_width + separator_width));
    }
    if !controls.is_empty() {
        spans.push(Span::styled(SEPARATOR, palette.muted));
        spans.extend(footer_line(1, 2, &controls, state, true, capabilities, palette).spans);
    }
    Line::from(spans)
}

/// Style footer values independently from their shortcut descriptions.  The
/// projection already owns width fitting; keeping the separator as its own
/// muted span avoids changing the measured text while making the active mode,
/// metadata, phase, or unread count easy to scan.
pub(super) fn footer_line(
    index: usize,
    rows: u16,
    text: &str,
    state: &AppState,
    activity_visible: bool,
    capabilities: Capabilities,
    palette: &Palette,
) -> Line<'static> {
    let segments = text.split(" · ").collect::<Vec<_>>();
    let segment_count = segments.len();
    let mut spans = Vec::with_capacity(segments.len().saturating_mul(2));
    for (segment_index, segment) in segments.into_iter().enumerate() {
        let unread_value = state.scroll.is_pinned()
            && state.scroll.unseen > 0
            && (segment.contains(" nova")
                || segment.contains(" new")
                || segment.contains('↑'));
        let active = if rows == 1 {
            // A one-row footer has no dedicated metadata row. Keep the first
            // value prominent, except when it is a shortcut-only projection.
            if state.working {
                (!activity_visible && segment_index == 0) || unread_value
            } else if state.scroll.is_pinned() {
                unread_value
            } else {
                segment_index == 0
            }
        } else if rows == 2 {
            if index == 0 {
                // The common two-row projection combines mode and metadata.
                true
            } else {
                (!activity_visible && state.working && segment_index == 0)
                    || (!state.authenticated && segment_index == 0)
                    || unread_value
            }
        } else if index == 0 {
            segment_index == 0
        } else if index == 1 {
            // Three-row callers retain the explicit metadata row.
            true
        } else {
            (!activity_visible && state.working && segment_index == 0)
                || (!state.authenticated && segment_index == 0)
                || unread_value
        };
        spans.push(Span::styled(
            segment.to_owned(),
            footer_segment_style(segment, active, unread_value, state, capabilities, palette),
        ));
        if segment_index + 1 < segment_count {
            spans.push(Span::styled(" · ", palette.muted));
        }
    }
    Line::from(spans)
}

pub(super) fn footer_segment_style(
    segment: &str,
    active: bool,
    unread_value: bool,
    state: &AppState,
    capabilities: Capabilities,
    palette: &Palette,
) -> Style {
    let lower = segment.to_ascii_lowercase();
    // The operating mode names itself by hue: Auto stays neutral, Read-only
    // takes the navigation blue, Plan the reasoning violet and Code the amber
    // of full access exercised through programs. A fresh change still gets the short weight emphasis.
    if segment == mode_name(state.mode) {
        let _ = (active, capabilities, palette);
    }
    if lower.starts_with("execução ") {
        if let Some(execution) = &state.last_execution {
            let outcome_style = match execution.outcome {
                crate::app::RunOutcomeKind::Completed => palette.secondary,
                crate::app::RunOutcomeKind::Interrupted => palette.warning,
                crate::app::RunOutcomeKind::Failed => palette.error,
            };
            return settled(
                outcome_style,
                settle_phase(
                    Some(execution.ended_ms),
                    state.clock.elapsed_ms,
                    capabilities,
                ),
                capabilities.color_depth,
            );
        }
    }
    if lower.contains("erro")
        || lower.contains("failed")
        || lower.contains("falha")
        || lower.contains("falhou")
    {
        return palette.error;
    }
    if lower.contains("retry")
        || lower.contains("tentativa")
        || lower.contains("warning")
        || lower.contains("limite")
    {
        return palette.warning;
    }
    if unread_value {
        return palette.warning;
    }
    if let phase @ Some(_) = confirmed_setting_phase(segment, state, capabilities) {
        return settled(palette.secondary, phase, capabilities.color_depth);
    }
    // Key hints are intentionally quiet even when the footer has only one
    // row.  The mode/model/effort values remain readable in the secondary
    // tone, while context and counts stay neutral.
    if footer_segment_is_shortcut(&lower) {
        return palette.muted;
    }
    if lower.contains("ctx") || lower.contains("context") {
        return palette.muted;
    }
    let _ = active;
    palette.secondary
}

/// Settle step of the footer segment that just confirmed a setting change.
pub(super) fn confirmed_setting_phase(
    segment: &str,
    state: &AppState,
    capabilities: Capabilities,
) -> Option<u8> {
    let (setting, at_ms) = state.confirmed_setting.as_ref()?;
    let phase = settle_phase(Some(*at_ms), state.clock.elapsed_ms, capabilities)?;
    let segment = segment.to_ascii_lowercase();
    let matches = match setting {
        crate::app::ConfirmedSetting::Model => {
            let model = crate::api::ModelAlias::parse(&state.model).map_or_else(
                || state.model.to_ascii_lowercase(),
                |alias| alias.label().to_ascii_lowercase(),
            );
            segment.contains(&model)
        }
        crate::app::ConfirmedSetting::Effort => {
            segment.contains(&format!("({})", state.effort.id().to_ascii_lowercase()))
        }
        crate::app::ConfirmedSetting::Mode => segment == mode_name(state.mode).to_ascii_lowercase(),
    };
    matches.then_some(phase)
}

pub(super) fn footer_segment_is_shortcut(lower: &str) -> bool {
    lower.starts_with('/')
        || [
            "ctrl+", "shift+", "esc", "enter", "space", "pageup", "pagedown", "home", "end", "↑",
            "↓", "←", "→", "f1", "tab",
        ]
        .iter()
        .any(|needle| lower.contains(needle))
}

/// Places a caret inside a painted rectangle while keeping tiny terminal
/// sizes inside the frame.  `offset_x`/`offset_y` are measured in display
/// cells from the rectangle's origin.
pub(super) fn set_cursor_in_rect(
    frame: &mut ratatui::Frame,
    rect: ratatui::layout::Rect,
    offset_x: usize,
    offset_y: usize,
) {
    let rect = rect.intersection(frame.area());
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    let x = rect
        .x
        .saturating_add(u16::try_from(offset_x).unwrap_or(u16::MAX))
        .min(rect.right().saturating_sub(1));
    let y = rect
        .y
        .saturating_add(u16::try_from(offset_y).unwrap_or(u16::MAX))
        .min(rect.bottom().saturating_sub(1));
    frame.set_cursor_position((x, y));
}

pub(super) fn render_search_bar(
    frame: &mut ratatui::Frame,
    scrollback: ratatui::layout::Rect,
    state: &AppState,
    palette: &Palette,
    matches: &[usize],
    cursor_focused: bool,
) {
    let Some(search) = &state.search else {
        return;
    };
    if scrollback.width < 8 || scrollback.height == 0 {
        return;
    }
    let position = if matches.is_empty() {
        "0/0".to_owned()
    } else {
        format!(
            "{}/{}",
            search.selected.min(matches.len() - 1) + 1,
            matches.len()
        )
    };
    let safe_query = crate::markdown::sanitize_terminal_text_cow(&search.query);
    let max_width = scrollback.width.saturating_sub(2).max(6);
    let prefix = " Buscar: ";
    let scope = format!(" [{}] ", search.filter.label());
    let suffixes = [
        format!("{scope} {position} · Enter próxima · Tab filtro · Esc "),
        format!("{scope}{position} · Enter · Esc "),
        format!(" {position} "),
        format!(" {position}"),
    ];
    let prefix_width = UnicodeWidthStr::width(prefix);
    let query_width = UnicodeWidthStr::width(safe_query.as_ref());
    let full_width = prefix_width
        .saturating_add(query_width)
        .saturating_add(UnicodeWidthStr::width(suffixes[0].as_str()))
        .saturating_add(1) as u16;
    let width = full_width.min(max_width).max(6);
    let available = width.saturating_sub(1) as usize;
    let suffix = suffixes
        .iter()
        .find(|suffix| {
            prefix_width
                .saturating_add(query_width)
                .saturating_add(UnicodeWidthStr::width(suffix.as_str()))
                <= available
        })
        .or_else(|| {
            suffixes.iter().rev().find(|suffix| {
                prefix_width.saturating_add(UnicodeWidthStr::width(suffix.as_str())) <= available
            })
        })
        .map(String::as_str)
        .unwrap_or("");
    let query_budget = available
        .saturating_sub(prefix_width)
        .saturating_sub(UnicodeWidthStr::width(suffix));
    let query = if safe_query.is_empty() {
        crate::view_model::truncate_display_width("Digite para buscar", query_budget)
    } else {
        truncate_search_query(safe_query.as_ref(), query_budget)
    };
    let query_cursor_width = if safe_query.is_empty() {
        0
    } else {
        UnicodeWidthStr::width(query.as_str())
    };
    let area = ratatui::layout::Rect {
        x: scrollback.x + 1,
        y: scrollback.y,
        width,
        height: 1,
    };
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(prefix, palette.secondary),
            Span::styled(
                query,
                if safe_query.is_empty() {
                    palette.muted
                } else {
                    palette.text
                },
            ),
            Span::styled(suffix, palette.muted),
        ]))
        .style(palette.surface_alt),
        area,
    );
    if cursor_focused {
        set_cursor_in_rect(
            frame,
            area,
            prefix_width.saturating_add(query_cursor_width),
            0,
        );
    }
}

pub(super) fn truncate_search_query(query: &str, max_width: usize) -> String {
    if UnicodeWidthStr::width(query) <= max_width {
        return query.to_owned();
    }
    if max_width <= 1 {
        return "…".into();
    }
    let mut tail = String::new();
    let mut used = 0usize;
    for grapheme in query.graphemes(true).rev() {
        let width = UnicodeWidthStr::width(grapheme);
        if used.saturating_add(width) > max_width.saturating_sub(1) {
            break;
        }
        tail.insert_str(0, grapheme);
        used = used.saturating_add(width);
    }
    format!("…{tail}")
}


