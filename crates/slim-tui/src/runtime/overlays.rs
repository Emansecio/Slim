use super::*;

pub(super) struct SheetChrome {
    pub(super) rules: bool,
    pub(super) top_spacer: bool,
    pub(super) mid_spacer: bool,
    pub(super) pre_footer_spacer: bool,
    pub(super) detail: bool,
    pub(super) hints: bool,
}

impl SheetChrome {
    pub(super) fn for_height(screen_height: u16, has_detail: bool) -> Self {
        Self {
            rules: screen_height >= 5,
            top_spacer: screen_height >= 28,
            mid_spacer: screen_height >= 16,
            pre_footer_spacer: screen_height >= 20,
            detail: has_detail && screen_height >= 10,
            hints: screen_height >= 6,
        }
    }

    pub(super) fn fixed_rows(&self) -> usize {
        usize::from(self.rules)
            + usize::from(self.top_spacer)
            + 1 // input or title row
            + usize::from(self.mid_spacer)
            + usize::from(self.pre_footer_spacer)
            + usize::from(self.detail)
            + usize::from(self.hints)
    }
}

pub(super) fn picker_sheet_area(
    screen: ratatui::layout::Rect,
    band: ratatui::layout::Rect,
    desired_height: u16,
) -> (ratatui::layout::Rect, ratatui::layout::Rect) {
    let height = desired_height.min(screen.height).max(screen.height.min(1));
    let y = screen.bottom().saturating_sub(height);
    let clear_strip = ratatui::layout::Rect {
        x: screen.x,
        y,
        width: screen.width,
        height,
    };
    let inner = horizontal_inset(ratatui::layout::Rect {
        x: band.x,
        y,
        width: band.width,
        height,
    });
    (clear_strip, inner)
}

fn clear_rect_with_style(
    frame: &mut ratatui::Frame,
    area: ratatui::layout::Rect,
    style: Style,
) {
    let buffer = frame.buffer_mut();
    let area = buffer.area().intersection(area);
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            let cell = &mut buffer[(x, y)];
            cell.reset();
            cell.set_style(style);
        }
    }
}

pub(super) fn render_picker_sheet(
    frame: &mut ratatui::Frame,
    clear_strip: ratatui::layout::Rect,
    inner: ratatui::layout::Rect,
    lines: Vec<Line<'static>>,
    palette: &Palette,
) {
    clear_rect_with_style(frame, clear_strip, palette.sheet_surface);
    frame.render_widget(Paragraph::new(lines).style(palette.sheet_surface), inner);
}

fn sheet_row(
    mut spans: Vec<Span<'static>>,
    selected: bool,
    width: usize,
    palette: &Palette,
) -> Line<'static> {
    if !selected {
        return Line::from(spans);
    }
    let wash = palette.sheet_selected;
    let used: usize = spans.iter().map(Span::width).sum();
    for span in &mut spans {
        span.style = span.style.patch(wash);
    }
    let fill = width.saturating_sub(used);
    if fill > 0 {
        spans.push(Span::styled(" ".repeat(fill), wash));
    }
    Line::from(spans)
}

pub(super) fn pi_marker(
    selected: bool,
    capabilities: Capabilities,
    palette: &Palette,
) -> Span<'static> {
    if selected {
        Span::styled(
            format!("{} ", glyph(capabilities, '→', '>')),
            palette.focus_accent,
        )
    } else {
        Span::raw("  ")
    }
}

fn pi_active_mark(active: bool, capabilities: Capabilities, palette: &Palette) -> Span<'static> {
    if active {
        Span::styled(
            format!("{} ", glyph(capabilities, '✓', '+')),
            palette.success,
        )
    } else {
        Span::raw("  ")
    }
}

fn pi_input_row(
    prefix: &str,
    query: &str,
    placeholder: &str,
    right: &str,
    width: usize,
    palette: &Palette,
) -> (Line<'static>, usize) {
    let safe = sanitize_terminal_text(query);
    let prefix_w = UnicodeWidthStr::width(prefix);
    let right_w = UnicodeWidthStr::width(right);
    let show_right = !right.is_empty() && width >= prefix_w + right_w + 4;
    let right_reserve = if show_right { right_w + 2 } else { 0 };
    let budget = width.saturating_sub(prefix_w + right_reserve);
    let empty = safe.is_empty();
    let (value, style) = if empty {
        (
            crate::view_model::truncate_display_width(placeholder, budget),
            palette.muted,
        )
    } else {
        (
            crate::view_model::truncate_display_width(&safe, budget),
            palette.text,
        )
    };
    let value_w = UnicodeWidthStr::width(value.as_str());
    let caret = if empty {
        prefix_w
    } else {
        prefix_w + value_w
    }
    .min(width.saturating_sub(1));
    let mut spans = vec![
        Span::styled(prefix.to_owned(), palette.accent),
        Span::styled(value, style),
    ];
    if show_right {
        let gap = width.saturating_sub(prefix_w + value_w + right_w).max(1);
        spans.push(Span::styled(" ".repeat(gap), palette.text));
        spans.push(Span::styled(right.to_owned(), palette.muted));
    }
    (Line::from(spans), caret)
}

/// Top hairline of a bottom-docked sheet: crisp accent.
pub(super) fn picker_top_rule(width: usize, palette: &Palette) -> Line<'static> {
    Line::from(Span::styled("─".repeat(width), palette.sheet_top_rule))
}

/// The panel's last row: the keys that act on it, quiet, in the order the
/// picker offers them.
pub(super) fn picker_hints(hints: &[&str], width: usize, palette: &Palette) -> Line<'static> {
    let hint = hints
        .iter()
        .copied()
        .find(|hint| UnicodeWidthStr::width(*hint) <= width)
        .unwrap_or("esc fechar");
    Line::from(Span::styled(hint.to_owned(), palette.muted))
}

/// Cells the level column takes in a picker row: the longest label (`xHigh`)
/// plus its space, so rows without levels keep the column.
pub(super) const LEVEL_CELLS: usize = 6;

/// One row of a picker's detail block: what the focused item is on the left,
/// the numbers that describe it on the right.
pub(super) fn detail_row(
    left: Vec<Span<'static>>,
    right: String,
    width: usize,
    palette: &Palette,
) -> Line<'static> {
    let used: usize = left.iter().map(Span::width).sum();
    let max_right = width.saturating_sub(used.saturating_add(2));
    let shown_right = if UnicodeWidthStr::width(right.as_str()) > max_right {
        truncate_cells(&right, max_right)
    } else {
        right
    };
    let right_width = UnicodeWidthStr::width(shown_right.as_str());
    let gap = width.saturating_sub(used + right_width).max(1);
    let mut spans = left;
    if !shown_right.is_empty() {
        spans.push(Span::styled(" ".repeat(gap), palette.text));
        spans.push(Span::styled(shown_right, palette.muted));
    }
    Line::from(spans)
}

/// Position of the focused row among the choices, headings excluded. Without a
/// choice under the cursor the panel only says how many there are.
pub(super) fn picker_position(choices: usize, focused: Option<usize>, noun: &str, plural: &str) -> String {
    let plural = if choices == 1 { noun } else { plural };
    match focused {
        Some(index) => format!("{}/{choices} {plural}", index.saturating_add(1)),
        None => format!("{choices} {plural}"),
    }
}

/// `/model`: Pi-style bottom-docked selector aligned to the reading stage.
/// Top and bottom hairlines frame the filter prompt, tightly sized list
/// (max 10 visible rows), one quiet detail line, and compact key hints.
#[allow(clippy::too_many_arguments)]
pub(super) fn render_model_overlay(
    frame: &mut ratatui::Frame,
    band: ratatui::layout::Rect,
    overlay: &ModelOverlay,
    active_model: &str,
    active_provider: Option<LoginProvider>,
    active_effort: crate::api::ReasoningEffort,
    catalogs: &ModelCatalogs<'_>,
    rows: &[ModelRow],
    palette: &Palette,
    capabilities: Capabilities,
    cursor_focused: bool,
) {
    let screen = frame.area();
    let inner_width = usize::from(horizontal_inset(band).width);
    let width = inner_width;
    let keys = hint_keys(capabilities);
    let group_size = |group: usize| catalogs.group_size(group);
    let chrome = SheetChrome::for_height(screen.height, true);
    let fixed = chrome.fixed_rows();
    let nominal_cap = if screen.height <= 26 {
        8
    } else {
        PICKER_NOMINAL_CAPACITY
    };
    let max_list_rows = usize::from(screen.height)
        .saturating_sub(fixed)
        .min(nominal_cap);
    let list_capacity = max_list_rows.max(1);
    let overflow = rows.len() > list_capacity;
    let show_scroll = overflow && usize::from(screen.height) >= fixed + 2;
    let list_cap = if show_scroll {
        usize::from(screen.height)
            .saturating_sub(fixed + 1)
            .min(nominal_cap)
            .max(1)
    } else {
        list_capacity
    };
    let window = visible_window(rows.len(), overlay.selected, list_cap, overlay.viewport_start);
    let choices = rows
        .iter()
        .filter(|row| !matches!(row, ModelRow::Header(_)))
        .count();
    let focused = rows.get(overlay.selected);
    let focused_choice = rows
        .get(..overlay.selected.min(rows.len().saturating_sub(1)))
        .map_or(0, |before| {
            before
                .iter()
                .filter(|row| !matches!(row, ModelRow::Header(_)))
                .count()
        });
    let position = picker_position(
        choices,
        focused
            .filter(|row| !matches!(row, ModelRow::Header(_)))
            .map(|_| focused_choice),
        "modelo",
        "modelos",
    );
    let mut lines: Vec<Line> = Vec::new();
    if chrome.rules {
        lines.push(picker_top_rule(width, palette));
    }
    if chrome.top_spacer {
        lines.push(Line::default());
    }
    let input_y = lines.len() as u16;
    let input_prefix = if capabilities.color_depth == ColorDepth::None {
        "> "
    } else {
        "❯ "
    };
    let (input_line, filter_caret) = pi_input_row(
        input_prefix,
        &overlay.filter,
        "filtrar por nome ou provedor",
        &position,
        width,
        palette,
    );
    lines.push(input_line);
    if chrome.mid_spacer {
        lines.push(Line::default());
    }
    if max_list_rows > 0 {
        if rows.is_empty() {
            lines.push(Line::from(Span::styled(
                "  Nenhum modelo corresponde ao filtro",
                palette.muted,
            )));
        } else {
            let flat_filtered = !overlay.filter.is_empty();
            let mut any_active_visible = false;
            let mut max_name_width = 6usize;
            for idx in window.clone() {
                if let Some(choice) = rows[idx].choice(catalogs) {
                    if choice.id == active_model
                        && active_provider
                            .is_none_or(|provider| choice.target.provider() == provider)
                    {
                        any_active_visible = true;
                    }
                    let w = UnicodeWidthStr::width(sanitize_terminal_text(&choice.name).as_str());
                    max_name_width = max_name_width.max(w);
                }
            }
            max_name_width = max_name_width.min(32);
            for index in window {
                let row = &rows[index];
                let selected = index == overlay.selected;
                let spans = if let ModelRow::Header(group) = row {
                    let fold = if overlay.collapsed[*group] {
                        glyph(capabilities, '\u{25b8}', '>')
                    } else {
                        glyph(capabilities, '\u{25be}', 'v')
                    };
                    let title = model_group_title(*group);
                    let count = group_size(*group);
                    let title_style = if selected {
                        palette.accent.add_modifier(Modifier::BOLD)
                    } else {
                        palette.secondary
                    };
                    let fold_style = if selected {
                        palette.accent.add_modifier(Modifier::BOLD)
                    } else {
                        palette.muted
                    };
                    vec![
                        pi_marker(selected, capabilities, palette),
                        Span::styled(format!("{fold} "), fold_style),
                        Span::styled(title.to_owned(), title_style),
                        Span::styled(format!(" ({count})"), palette.muted),
                    ]
                } else {
                    let choice = row.choice(catalogs);
                    let active = choice.as_ref().is_some_and(|choice| {
                        choice.id == active_model
                            && active_provider
                                .is_none_or(|provider| choice.target.provider() == provider)
                    });
                    let name = choice
                        .as_ref()
                        .map_or_else(String::new, |choice| sanitize_terminal_text(&choice.name));
                    let current = choice
                        .as_ref()
                        .filter(|_| selected || active)
                        .map(|choice| overlay.pending_effort(choice, active_effort));
                    let level = current.map_or_else(String::new, |effort| effort.label().to_owned());
                    let speed = selected
                        && choice.as_ref().is_some_and(|choice| {
                            matches!(choice.target, crate::app::EffortTarget::Codex(_))
                        });
                    let speed_label = if overlay.pending_fast {
                        "Rápida"
                    } else {
                        "Normal"
                    };
                    let provider_tag = if flat_filtered && width >= 52 {
                        choice
                            .as_ref()
                            .map(|c| {
                                format!(
                                    "[{}]",
                                    model_group_title(model_group_of(c.target.provider()))
                                )
                            })
                            .unwrap_or_default()
                    } else {
                        String::new()
                    };
                    let mut meta_parts: Vec<&str> = Vec::new();
                    if width >= 52 {
                        if !provider_tag.is_empty() {
                            meta_parts.push(&provider_tag);
                        }
                        if speed {
                            meta_parts.push(speed_label);
                        }
                    }
                    let meta_tail = if meta_parts.is_empty() {
                        String::new()
                    } else if level.is_empty() {
                        meta_parts.join(" · ")
                    } else {
                        format!(" · {}", meta_parts.join(" · "))
                    };
                    let right_total = UnicodeWidthStr::width(level.as_str())
                        + UnicodeWidthStr::width(meta_tail.as_str());
                    let indent = if flat_filtered { "" } else { "  " };
                    let active_w = if any_active_visible { 2 } else { 0 };
                    let prefix_w = 2 + indent.len() + active_w;
                    let name_budget = max_name_width
                        .min(width.saturating_sub(prefix_w + right_total + 2))
                        .max(6);
                    let name = truncate_cells(&name, name_budget);
                    let name_style = if selected {
                        palette.accent.add_modifier(Modifier::BOLD)
                    } else {
                        palette.text
                    };
                    let level_style = if selected {
                        palette.text.add_modifier(Modifier::BOLD)
                    } else if active {
                        palette.secondary
                    } else {
                        palette.muted
                    };
                    let mut spans = vec![
                        pi_marker(selected, capabilities, palette),
                        Span::raw(indent),
                    ];
                    if any_active_visible {
                        spans.push(pi_active_mark(active, capabilities, palette));
                    }
                    let name_w = UnicodeWidthStr::width(name.as_str());
                    spans.push(Span::styled(name, name_style));
                    if right_total > 0 {
                        let gap = width.saturating_sub(prefix_w + name_w + right_total).max(2);
                        spans.push(Span::styled(" ".repeat(gap), palette.text));
                        if !level.is_empty() {
                            spans.push(Span::styled(level, level_style));
                        }
                        if !meta_tail.is_empty() {
                            spans.push(Span::styled(meta_tail, palette.muted));
                        }
                    }
                    spans
                };
                lines.push(sheet_row(spans, selected, width, palette));
            }
            if show_scroll {
                lines.push(Line::from(Span::styled(
                    format!("  ({}/{})", overlay.selected.saturating_add(1), rows.len()),
                    palette.muted,
                )));
            }
        }
    }
    if chrome.pre_footer_spacer {
        lines.push(Line::default());
    }
    if chrome.detail {
        let focused_row = rows.get(overlay.selected);
        let focused = focused_row.and_then(|row| row.choice(catalogs));
        let detail_line = if overlay.selection_lost {
            Line::from(Span::styled(
                truncate_cells("  Catálogo mudou · escolha um modelo novamente", width),
                palette.warning,
            ))
        } else if let Some(choice) = &focused {
            let mut facts = vec![sanitize_terminal_text(&choice.id)];
            if let Some(context) = choice.context_window_tokens {
                facts.push(format!(
                    "contexto {}",
                    crate::view_model::format_token_count(context)
                ));
            }
            if let Some(output) = choice.max_output_tokens {
                facts.push(format!(
                    "saída {}",
                    crate::view_model::format_token_count(output)
                ));
            }
            if choice.accepts_images == Some(true) {
                facts.push("imagens".to_owned());
            }
            Line::from(Span::styled(
                truncate_cells(&format!("  {}", facts.join(" · ")), width),
                palette.muted,
            ))
        } else if let Some(ModelRow::Header(group)) = focused_row {
            let count = group_size(*group);
            let action = if overlay.collapsed[*group] {
                "expande"
            } else {
                "recolhe"
            };
            Line::from(Span::styled(
                truncate_cells(
                    &format!(
                        "  {} · {count} {} · Enter {action} o grupo",
                        model_group_title(*group),
                        if count == 1 { "modelo" } else { "modelos" }
                    ),
                    width,
                ),
                palette.muted,
            ))
        } else {
            Line::default()
        };
        lines.push(detail_line);
    }
    if chrome.hints {
        let speed_hint = rows
            .get(overlay.selected)
            .is_some_and(|row| matches!(row, ModelRow::Codex(_)));
        let effort_hint = rows
            .get(overlay.selected)
            .and_then(|row| row.choice(catalogs))
            .is_some_and(|choice| !choice.levels.is_empty());
        let hints: Vec<String> = if !effort_hint {
            vec![
                format!(
                    "  {} navegar · {} aplicar · {} fechar",
                    keys.up_down, keys.enter, keys.esc
                ),
                format!("  {} aplicar · {} fechar", keys.enter, keys.esc),
            ]
        } else if speed_hint {
            vec![
                format!(
                    "  {} navegar · {} esforço · {} velocidade · {} aplicar · {} fechar",
                    keys.up_down, keys.left_right, keys.tab, keys.enter, keys.esc
                ),
                format!(
                    "  {} esforço · {} velocidade · {} aplicar · {} fechar",
                    keys.left_right, keys.tab, keys.enter, keys.esc
                ),
                format!("  {} aplicar · {} fechar", keys.enter, keys.esc),
            ]
        } else {
            vec![
                format!(
                    "  {} navegar · {} esforço · {} aplicar · {} fechar",
                    keys.up_down, keys.left_right, keys.enter, keys.esc
                ),
                format!(
                    "  {} esforço · {} aplicar · {} fechar",
                    keys.left_right, keys.enter, keys.esc
                ),
                format!("  {} aplicar · {} fechar", keys.enter, keys.esc),
            ]
        };
        let hints: Vec<&str> = hints.iter().map(String::as_str).collect();
        lines.push(picker_hints(&hints, width, palette));
    }
    let (clear_strip, inner) = picker_sheet_area(screen, band, lines.len() as u16);
    render_picker_sheet(frame, clear_strip, inner, lines, palette);
    if cursor_focused && input_y < inner.height {
        set_cursor_in_rect(frame, inner, filter_caret, input_y.into());
    }
}

/// `/resume` and `/rewind` lists as Pi-style bottom-docked panels aligned to
/// the reading stage.
pub(super) fn render_session_picker(
    frame: &mut ratatui::Frame,
    band: ratatui::layout::Rect,
    picker: &crate::session_picker::SessionPicker,
    palette: &Palette,
    capabilities: Capabilities,
    cursor_focused: bool,
) {
    use crate::session_picker::{compact_size, relative_age, PickerKind, PickerRow};
    let screen = frame.area();
    let width = usize::from(horizontal_inset(band).width);
    let keys = hint_keys(capabilities);
    let rewind = picker.kind == PickerKind::Rewind;
    let chrome = SheetChrome::for_height(screen.height, true);
    let fixed = chrome.fixed_rows();
    let nominal_cap = if screen.height <= 26 {
        8
    } else {
        PICKER_NOMINAL_CAPACITY
    };
    let max_list_rows = usize::from(screen.height)
        .saturating_sub(fixed)
        .min(nominal_cap);
    let rows = picker.rows();
    let (shown, total) = picker.counts();
    let list_capacity = max_list_rows.max(1);
    let show_scroll = rows.len() > list_capacity && usize::from(screen.height) >= fixed + 2;
    let list_cap = if show_scroll {
        usize::from(screen.height)
            .saturating_sub(fixed + 1)
            .min(nominal_cap)
            .max(1)
    } else {
        list_capacity
    };
    let window =
        crate::picker::visible_window(rows.len(), picker.selected, list_cap, picker.viewport_start);
    let position = if shown == 0 {
        "0/0".to_owned()
    } else if shown == total {
        format!("{}/{shown}", picker.selected.saturating_add(1))
    } else {
        format!("{}/{shown} de {total}", picker.selected.saturating_add(1))
    };
    let right = format!("{} · {position}", if rewind { "/rewind" } else { "/resume" });
    let mut lines: Vec<Line> = Vec::new();
    if chrome.rules {
        lines.push(picker_top_rule(width, palette));
    }
    if chrome.top_spacer {
        lines.push(Line::default());
    }
    let input_y = lines.len() as u16;
    let input_prefix = if capabilities.color_depth == ColorDepth::None {
        "> "
    } else {
        "❯ "
    };
    let (input_line, filter_caret) = pi_input_row(
        input_prefix,
        &picker.filter,
        "filtrar por nome ou prompt",
        &right,
        width,
        palette,
    );
    lines.push(input_line);
    if chrome.mid_spacer {
        lines.push(Line::default());
    }
    if max_list_rows > 0 {
        let placeholder = if picker.loading {
            Some(("  Carregando…".to_owned(), palette.muted))
        } else if let Some(error) = &picker.error {
            Some((format!("  {}", sanitize_terminal_text(error)), palette.error))
        } else if rows.is_empty() {
            let text = match (picker.kind, total) {
                (_, 0) if rewind => "  Nenhum turno concluído para voltar",
                (_, 0) => "  Nenhuma sessão anterior neste diretório",
                _ => "  Nada corresponde ao filtro",
            };
            Some((text.to_owned(), palette.muted))
        } else {
            None
        };
        if let Some((text, style)) = placeholder {
            lines.push(Line::from(Span::styled(
                truncate_cells(&text, width),
                style,
            )));
        } else {
            for position in window {
                let selected = position == picker.selected;
                let (label, meta, meta_style, is_current) = match rows[position] {
                    PickerRow::Session(session) => {
                        let mut label = match (&session.title, session.first_prompt.is_empty()) {
                            (Some(title), false) => {
                                format!("{title} · {}", session.first_prompt)
                            }
                            (Some(title), true) => title.clone(),
                            (None, false) => session.first_prompt.clone(),
                            (None, true) => session.id.clone(),
                        };
                        label = sanitize_terminal_text(&label);
                        let mut meta = Vec::new();
                        if session.current {
                            meta.push("atual".to_owned());
                        } else if session.in_use {
                            meta.push("em uso".to_owned());
                        }
                        let age = relative_age(picker.now_ms, session.updated_ms);
                        if !age.is_empty() {
                            meta.push(age);
                        }
                        meta.push(compact_size(session.bytes));
                        let meta_style = if session.in_use && !session.current {
                            palette.warning
                        } else {
                            palette.muted
                        };
                        (label, meta.join(" · "), meta_style, session.current)
                    }
                    PickerRow::Turn(turn) => {
                        let removed = picker.turns.len().saturating_sub(turn.index);
                        let suffix = if removed == 1 { "" } else { "s" };
                        let meta = if turn.has_checkpoint {
                            format!("volta {removed} turno{suffix} · [arquivos]")
                        } else {
                            format!("volta {removed} turno{suffix}")
                        };
                        (
                            format!(
                                "#{} {}",
                                turn.index + 1,
                                sanitize_terminal_text(&turn.prompt)
                            ),
                            meta,
                            palette.muted,
                            false,
                        )
                    }
                };
                let meta_width = UnicodeWidthStr::width(meta.as_str());
                let prefix_w = 4; // arrow + active mark
                let label =
                    truncate_cells(&label, width.saturating_sub(meta_width + prefix_w + 2).max(4));
                let used = prefix_w + UnicodeWidthStr::width(label.as_str());
                let gap = width.saturating_sub(used + meta_width).max(1);
                let label_style = if selected {
                    palette.accent.add_modifier(Modifier::BOLD)
                } else {
                    palette.text
                };
                lines.push(sheet_row(
                    vec![
                        pi_marker(selected, capabilities, palette),
                        pi_active_mark(is_current, capabilities, palette),
                        Span::styled(label, label_style),
                        Span::styled(" ".repeat(gap), palette.text),
                        Span::styled(
                            meta,
                            if selected {
                                palette.secondary
                            } else {
                                meta_style
                            },
                        ),
                    ],
                    selected,
                    width,
                    palette,
                ));
            }
            if show_scroll {
                lines.push(Line::from(Span::styled(
                    format!("  ({}/{})", picker.selected.saturating_add(1), rows.len()),
                    palette.muted,
                )));
            }
        }
    }
    if chrome.pre_footer_spacer {
        lines.push(Line::default());
    }
    if chrome.detail {
        let detail = match picker.selected_row() {
            Some(PickerRow::Session(session)) => format!("  {}", session.id),
            Some(PickerRow::Turn(turn)) if turn.has_checkpoint => {
                "  Enter restaura conversa + arquivos · Shift+Enter só conversa".to_owned()
            }
            Some(PickerRow::Turn(_)) => {
                "  Só a conversa volta; arquivos alterados ficam como estão".to_owned()
            }
            None if rewind => {
                "  Só a conversa volta; arquivos alterados ficam como estão".to_owned()
            }
            None => String::new(),
        };
        lines.push(Line::from(Span::styled(
            truncate_cells(&detail, width),
            palette.muted,
        )));
    }
    if chrome.hints {
        let has_selected_checkpoint = matches!(
            picker.selected_row(),
            Some(PickerRow::Turn(turn)) if turn.has_checkpoint
        );
        let action = if rewind { "voltar" } else { "retomar" };
        let hints = if has_selected_checkpoint {
            [
                format!(
                    "  {} navegar · {} {action} · Shift+{} só conversa · {} fechar",
                    keys.up_down, keys.enter, keys.enter, keys.esc
                ),
                format!(
                    "  {} {action} · Shift+{} só conversa · {} fechar",
                    keys.enter, keys.enter, keys.esc
                ),
            ]
        } else {
            [
                format!(
                    "  {} navegar · {} {action} · {} fechar",
                    keys.up_down, keys.enter, keys.esc
                ),
                format!("  {} {action} · {} fechar", keys.enter, keys.esc),
            ]
        };
        let hints: Vec<&str> = hints.iter().map(String::as_str).collect();
        lines.push(picker_hints(&hints, width, palette));
    }
    let (clear_strip, inner) = picker_sheet_area(screen, band, lines.len() as u16);
    render_picker_sheet(frame, clear_strip, inner, lines, palette);
    if cursor_focused && input_y < inner.height {
        set_cursor_in_rect(frame, inner, filter_caret, input_y.into());
    }
}

pub(super) fn render_jobs_overlay(
    frame: &mut ratatui::Frame,
    band: ratatui::layout::Rect,
    state: &AppState,
    palette: &Palette,
    capabilities: Capabilities,
) {
    let screen = frame.area();
    let width = usize::from(horizontal_inset(band).width);
    let budget = width.saturating_sub(2).max(1);
    let chrome = SheetChrome::for_height(screen.height, false);
    let footer = if width < 60 {
        "Enter saída · i/x · c ID · Esc"
    } else {
        "Enter saída · i interromper · x cancelar · c copiar ID · Esc voltar"
    };
    let footer_rows = wrap_words(footer, budget);
    let mut lines = Vec::<Line>::new();
    if chrome.rules {
        lines.push(picker_top_rule(width, palette));
    }
    if chrome.top_spacer {
        lines.push(Line::default());
    }
    if state.job_exit_confirm.is_some() {
        let title = match &state.job_exit_confirm {
            Some(UiCommand::Shutdown) => "  Sair do Slim",
            Some(UiCommand::NewSession) => "  Nova sessão",
            Some(UiCommand::ResumeSession { .. } | UiCommand::ResumePrevious) => "  Retomar sessão",
            Some(UiCommand::Logout) => "  Desconectar",
            _ => "  Encerrar jobs",
        };
        if screen.height >= 4 {
            lines.push(Line::from(Span::styled(
                truncate_cells(title, width),
                palette.warning.add_modifier(Modifier::BOLD),
            )));
            if chrome.mid_spacer {
                lines.push(Line::default());
            }
        }
        let running = state.running_jobs();
        let consequence = if running == 1 {
            "1 job será encerrado".to_owned()
        } else {
            format!("{running} jobs serão encerrados")
        };
        lines.extend(
            wrap_words(
                &format!("{consequence}. Enter prossegue · Esc mantém a sessão"),
                budget,
            )
            .into_iter()
            .map(|s| Line::from(Span::styled(format!("  {s}"), palette.warning))),
        );
    } else if let Some(overlay) = &state.jobs_overlay {
        let fixed_chrome = usize::from(chrome.rules) * 2
            + usize::from(chrome.top_spacer)
            + usize::from(screen.height >= 4)
            + usize::from(chrome.mid_spacer)
            + usize::from(chrome.pre_footer_spacer)
            + usize::from(chrome.hints) * footer_rows.len();
        if overlay.detail {
            let title = if let Some(job) = state.jobs.get(overlay.selected) {
                format!("  {} · {}", job.id, job_outcome_label(job))
            } else {
                "  Saída do job".to_owned()
            };
            if screen.height >= 4 {
                lines.push(Line::from(Span::styled(
                    truncate_cells(&title, width),
                    palette.text.add_modifier(Modifier::BOLD),
                )));
                if chrome.mid_spacer {
                    lines.push(Line::default());
                }
            }
            let detail_cap = usize::from(screen.height)
                .saturating_sub(fixed_chrome + 4)
                .clamp(1, 18);
            let rows = render_plain(&sanitize_terminal_text(&overlay.output), budget as u16);
            if overlay.output.is_empty() {
                lines.push(Line::from(Span::styled(
                    "  Sem saída ainda",
                    palette.muted,
                )));
            } else {
                let start = overlay.scroll.start(rows.len(), detail_cap);
                lines.extend(
                    rows.into_iter()
                        .skip(start)
                        .take(detail_cap)
                        .map(Line::from),
                );
            }
        } else {
            let pos = if state.jobs.is_empty() {
                String::new()
            } else {
                format!("{}/{}", overlay.selected.saturating_add(1), state.jobs.len())
            };
            if screen.height >= 4 {
                let label = "  Jobs da sessão";
                let label_w = UnicodeWidthStr::width(label);
                let pos_w = UnicodeWidthStr::width(pos.as_str());
                let mut title_spans = vec![Span::styled(
                    truncate_cells(label, width),
                    palette.text.add_modifier(Modifier::BOLD),
                )];
                if !pos.is_empty() && width >= label_w + pos_w + 2 {
                    let gap = width.saturating_sub(label_w + pos_w).max(1);
                    title_spans.push(Span::styled(" ".repeat(gap), palette.text));
                    title_spans.push(Span::styled(pos, palette.muted));
                }
                lines.push(Line::from(title_spans));
                if chrome.mid_spacer {
                    lines.push(Line::default());
                }
            }
            if state.jobs.is_empty() {
                lines.push(Line::from(Span::styled(
                    "  Nenhum job nesta sessão",
                    palette.muted,
                )));
            } else {
                let nominal_cap = if screen.height <= 26 {
                    8
                } else {
                    PICKER_NOMINAL_CAPACITY
                };
                let capacity = usize::from(screen.height)
                    .saturating_sub(fixed_chrome)
                    .min(nominal_cap)
                    .max(1);
                let start = overlay.selected.saturating_sub(capacity.saturating_sub(1));
                for (index, job) in state.jobs.iter().enumerate().skip(start).take(capacity) {
                    let selected = index == overlay.selected;
                    let elapsed = format!("{}s", job.elapsed_ms / 1000);
                    let cmd = sanitize_terminal_text(&job.command);
                    let label_style = if selected {
                        palette.accent.add_modifier(Modifier::BOLD)
                    } else {
                        palette.text
                    };
                    let spans = if budget < 52 {
                        let tail = format!(" · {elapsed}");
                        let tail_w = UnicodeWidthStr::width(tail.as_str());
                        let cmd_room = budget.saturating_sub(2 + tail_w);
                        vec![
                            pi_marker(selected, capabilities, palette),
                            Span::styled(truncate_cells(&cmd, cmd_room), label_style),
                            Span::styled(tail, palette.muted),
                        ]
                    } else {
                        let meta = format!(
                            "{} · {} · {}",
                            job_outcome_label(job),
                            elapsed,
                            job.id
                        );
                        let meta_w = UnicodeWidthStr::width(meta.as_str());
                        let cmd_room = budget.saturating_sub(2 + meta_w + 2).max(6);
                        let cmd_text = truncate_cells(&cmd, cmd_room);
                        let cmd_w = UnicodeWidthStr::width(cmd_text.as_str());
                        let gap = budget.saturating_sub(2 + cmd_w + meta_w).max(2);
                        vec![
                            pi_marker(selected, capabilities, palette),
                            Span::styled(cmd_text, label_style),
                            Span::styled(" ".repeat(gap), palette.text),
                            Span::styled(meta, palette.muted),
                        ]
                    };
                    lines.push(sheet_row(spans, selected, budget, palette));
                }
            }
        }
        if chrome.pre_footer_spacer {
            lines.push(Line::default());
        }
        if chrome.hints {
            lines.extend(
                footer_rows
                    .into_iter()
                    .map(|s| Line::from(Span::styled(format!("  {s}"), palette.muted))),
            );
        }
    }
    let (clear_strip, inner) = picker_sheet_area(screen, band, lines.len() as u16);
    render_picker_sheet(frame, clear_strip, inner, lines, palette);
}

/// State of a job as one phrase; the exit code joins it only when it says
/// something the state does not (a clean exit is already `concluído`).
pub(super) fn job_outcome_label(job: &slim_core::runtime::ShellJobInfo) -> String {
    let label = job_state_label(&job.state);
    match job.exit_code {
        Some(code) if code != 0 => format!("{label} · exit {code}"),
        _ => label.to_owned(),
    }
}

pub(super) fn job_state_label(state: &str) -> &str {
    match state {
        "running" => "rodando",
        "interrupting" => "interrompendo",
        "cancelling" => "cancelando",
        "completed" => "concluído",
        "failed" => "falhou",
        "cancelled" => "cancelado",
        "interrupted" => "interrompido",
        "lost" => "perdido",
        other => other,
    }
}

pub(super) fn render_effort_overlay(
    frame: &mut ratatui::Frame,
    band: ratatui::layout::Rect,
    overlay: &EffortOverlay,
    active: crate::api::ReasoningEffort,
    active_model: &str,
    palette: &Palette,
    capabilities: Capabilities,
) {
    let screen = frame.area();
    let width = usize::from(horizontal_inset(band).width);
    let keys = hint_keys(capabilities);
    let levels = overlay.levels();
    let speed = overlay.speed_toggle();
    let chrome = SheetChrome::for_height(screen.height, true);
    let fixed = chrome.fixed_rows();
    let max_list_rows = usize::from(screen.height)
        .saturating_sub(fixed)
        .min(PICKER_NOMINAL_CAPACITY);
    let filled = glyph(capabilities, '\u{25b0}', '#');
    let empty = glyph(capabilities, '\u{25b1}', '-');
    let mut lines: Vec<Line> = Vec::new();
    if chrome.rules {
        lines.push(picker_top_rule(width, palette));
    }
    if chrome.top_spacer {
        lines.push(Line::default());
    }
    lines.push(Line::from(vec![
        Span::styled("  Esforço", palette.text.add_modifier(Modifier::BOLD)),
        Span::styled(
            truncate_cells(&format!(" · {active_model}"), width.saturating_sub(9)),
            palette.muted,
        ),
    ]));
    if chrome.mid_spacer {
        lines.push(Line::default());
    }
    if max_list_rows > 0 {
        let effort_window = visible_window(levels.len(), overlay.selected, max_list_rows.max(1), 0);
        for index in effort_window {
            let effort = &levels[index];
            let selected = index == overlay.selected;
            let in_use = *effort == active;
            let meter: String = levels
                .iter()
                .enumerate()
                .map(|(step, _)| if step <= index { filled } else { empty })
                .collect();
            let label_style = if selected {
                palette.accent.add_modifier(Modifier::BOLD)
            } else {
                palette.text
            };
            lines.push(sheet_row(
                vec![
                    pi_marker(selected, capabilities, palette),
                    pi_active_mark(in_use, capabilities, palette),
                    Span::styled(pad_cells(effort.label(), LEVEL_CELLS + 2), label_style),
                    Span::styled(
                        meter,
                        if selected {
                            palette.accent
                        } else {
                            palette.muted
                        },
                    ),
                    Span::styled("   ".to_owned(), palette.text),
                    Span::styled(effort.description().to_owned(), palette.muted),
                ],
                selected,
                width,
                palette,
            ));
        }
    }
    if chrome.pre_footer_spacer {
        lines.push(Line::default());
    }
    if chrome.detail {
        let right = if speed {
            format!(
                "velocidade {} ({} alterna)",
                if overlay.fast { "Rápida" } else { "Normal" },
                keys.tab
            )
        } else {
            String::new()
        };
        lines.push(detail_row(
            vec![Span::styled(
                "  esforço e velocidade valem só nesta sessão".to_owned(),
                palette.muted,
            )],
            right,
            width,
            palette,
        ));
    }
    if chrome.hints {
        let hints = [
            format!(
                "  {} navegar · {} ajustar · {} velocidade · {} aplicar · {} fechar",
                keys.up_down, keys.left_right, keys.tab, keys.enter, keys.esc
            ),
            format!(
                "  {} navegar · {} ajustar · {} aplicar · {} fechar",
                keys.up_down, keys.left_right, keys.enter, keys.esc
            ),
            format!(
                "  {} ajustar · {} aplicar · {} fechar",
                keys.left_right, keys.enter, keys.esc
            ),
            format!("  {} aplicar · {} fechar", keys.enter, keys.esc),
        ];
        let hints: Vec<&str> = hints.iter().map(String::as_str).collect();
        lines.push(picker_hints(&hints, width, palette));
    }
    let (clear_strip, inner) = picker_sheet_area(screen, band, lines.len() as u16);
    render_picker_sheet(frame, clear_strip, inner, lines, palette);
}

pub(super) fn masked_api_key(key: &crate::api::SensitiveText, budget: usize) -> String {
    let length = key.char_len();
    if length == 0 || budget == 0 {
        return String::new();
    }
    let mask_length = length.max(4);
    let visible = mask_length.min(budget);
    if visible == mask_length {
        return "•".repeat(visible);
    }
    if visible == 1 {
        return "•".into();
    }
    format!("…{}", "•".repeat(visible - 1))
}

pub(super) fn render_login_overlay(
    frame: &mut ratatui::Frame,
    band: ratatui::layout::Rect,
    overlay: &LoginOverlay,
    palette: &Palette,
    capabilities: Capabilities,
    cursor_focused: bool,
) {
    let screen = frame.area();
    let width = usize::from(horizontal_inset(band).width);
    if let LoginStage::ManualCode(code) = &overlay.stage {
        let title = "Antigravity CLI — cole o código ou URL de callback";
        let show_rules = screen.height >= 5;
        let show_title = screen.height >= 5;
        let show_spacers = screen.height >= 12;
        let show_hints = screen.height >= 6;
        let mask_budget = width.saturating_sub(2);
        let mask = masked_api_key(code, mask_budget);
        let field = if mask.is_empty() {
            "Cole o código de autorização ou a URL do navegador…".to_owned()
        } else {
            mask.clone()
        };
        let status = if overlay.in_progress {
            "Concluindo login…".to_owned()
        } else {
            overlay
                .progress
                .as_ref()
                .map(|progress| sanitize_terminal_text(progress))
                .unwrap_or_default()
        };
        let status = truncate_cells(&status, width.saturating_sub(2));
        let field = truncate_cells(&field, mask_budget);
        let mut lines = Vec::<Line>::new();
        if show_rules {
            lines.push(picker_top_rule(width, palette));
        }
        if show_spacers {
            lines.push(Line::default());
        }
        if show_title {
            lines.push(Line::from(Span::styled(
                truncate_cells(&format!("  {title}"), width),
                palette.text.add_modifier(Modifier::BOLD),
            )));
            if show_spacers {
                lines.push(Line::default());
            }
        }
        if screen.height >= 7 {
            if let Some(url) = &overlay.auth_url {
                let url_line = truncate_cells(
                    &format!("  URL: {}", sanitize_terminal_text(url.expose())),
                    width,
                );
                lines.push(Line::from(Span::styled(url_line, palette.muted)));
            }
        }
        let input_y = lines.len() as u16;
        lines.push(Line::from(vec![
            Span::styled("> ", palette.accent),
            Span::styled(
                field.clone(),
                if mask.is_empty() {
                    palette.muted
                } else {
                    palette.text
                },
            ),
        ]));
        if !status.is_empty() {
            lines.push(Line::from(Span::styled(
                format!("  {status}"),
                if overlay.in_progress {
                    palette.warning
                } else {
                    palette.muted
                },
            )));
        }
        if show_spacers {
            lines.push(Line::default());
        }
        if show_hints {
            lines.push(Line::from(Span::styled(
                if overlay.in_progress {
                    "  Esc cancelar · Ctrl+C cancelar"
                } else {
                    "  Enter enviar · Esc cancelar"
                },
                palette.muted,
            )));
        }
        let (clear_strip, inner) = picker_sheet_area(screen, band, lines.len() as u16);
        render_picker_sheet(frame, clear_strip, inner, lines, palette);
        if cursor_focused && !overlay.in_progress && input_y < inner.height {
            let caret = 2usize
                .saturating_add(if mask.is_empty() {
                    0
                } else {
                    UnicodeWidthStr::width(field.as_str())
                })
                .min(width.saturating_sub(1));
            set_cursor_in_rect(frame, inner, caret, input_y.into());
        }
        return;
    }
    if let LoginStage::ApiKey(key) = &overlay.stage {
        let title = match overlay.provider() {
            LoginProvider::OpenCodeGo => "OpenCode Go API key",
            LoginProvider::OpenCodeZen => "OpenCode Zen API key",
            LoginProvider::ClinePass => "ClinePass API key",
            LoginProvider::CommandCode => "Command Code API key",
            LoginProvider::Anthropic => "Anthropic API key",
            LoginProvider::OpenAiCodex => "OpenAI Codex API key",
            LoginProvider::Xai => "xAI API key",
            LoginProvider::OpenDesign => "Open Design API key",
            LoginProvider::Devin => "Devin API key",
            LoginProvider::AntigravityCli => "Antigravity CLI code",
            LoginProvider::QoderCli => "Qoder CLI token",
            LoginProvider::GoogleVertex => "Google Vertex AI — API key ou Enter vazio para ADC",
        };
        let show_rules = screen.height >= 5;
        let show_title = screen.height >= 5;
        let show_spacers = screen.height >= 12;
        let show_hints = screen.height >= 6;
        let mask_budget = width.saturating_sub(2);
        let mask = masked_api_key(key, mask_budget);
        let field = if mask.is_empty() {
            if overlay.provider() == LoginProvider::GoogleVertex {
                "API key, adc:projeto:região ou Enter vazio para gcloud ADC…".to_owned()
            } else {
                "Cole sua API key…".to_owned()
            }
        } else {
            mask.clone()
        };
        let status = if overlay.in_progress {
            "Salvando…".to_owned()
        } else {
            overlay
                .progress
                .as_ref()
                .map(|progress| sanitize_terminal_text(progress))
                .unwrap_or_default()
        };
        let status = truncate_cells(&status, width.saturating_sub(2));
        let field = truncate_cells(&field, mask_budget);
        let mut lines = Vec::<Line>::new();
        if show_rules {
            lines.push(picker_top_rule(width, palette));
        }
        if show_spacers {
            lines.push(Line::default());
        }
        if show_title {
            lines.push(Line::from(Span::styled(
                truncate_cells(&format!("  {title}"), width),
                palette.text.add_modifier(Modifier::BOLD),
            )));
            if show_spacers {
                lines.push(Line::default());
            }
        }
        let input_y = lines.len() as u16;
        lines.push(Line::from(vec![
            Span::styled("> ", palette.accent),
            Span::styled(
                field.clone(),
                if mask.is_empty() {
                    palette.muted
                } else {
                    palette.text
                },
            ),
        ]));
        if !status.is_empty() {
            lines.push(Line::from(Span::styled(
                format!("  {status}"),
                if overlay.in_progress {
                    palette.warning
                } else {
                    palette.error
                },
            )));
        }
        if show_spacers {
            lines.push(Line::default());
        }
        if show_hints {
            lines.push(Line::from(Span::styled(
                if overlay.in_progress {
                    "  Esc cancelar · Ctrl+C cancelar"
                } else {
                    "  Enter salvar · Esc voltar"
                },
                palette.muted,
            )));
        }
        let (clear_strip, inner) = picker_sheet_area(screen, band, lines.len() as u16);
        render_picker_sheet(frame, clear_strip, inner, lines, palette);
        if cursor_focused && !overlay.in_progress && input_y < inner.height {
            let caret = 2usize
                .saturating_add(if mask.is_empty() {
                    0
                } else {
                    UnicodeWidthStr::width(field.as_str())
                })
                .min(width.saturating_sub(1));
            set_cursor_in_rect(frame, inner, caret, input_y.into());
        }
        return;
    }
    let providers = [
        LoginProvider::Anthropic,
        LoginProvider::OpenAiCodex,
        LoginProvider::OpenCodeGo,
        LoginProvider::ClinePass,
        LoginProvider::CommandCode,
        LoginProvider::Xai,
        LoginProvider::OpenCodeZen,
        LoginProvider::OpenDesign,
        LoginProvider::Devin,
        LoginProvider::AntigravityCli,
        LoginProvider::QoderCli,
        LoginProvider::GoogleVertex,
    ];
    let status = if let Some(code) = &overlay.user_code {
        Some(format!("  Code: {}", sanitize_terminal_text(code.expose())))
    } else if let Some(progress) = &overlay.progress {
        Some(format!("  {}", sanitize_terminal_text(progress)))
    } else {
        overlay
            .auth_url
            .as_ref()
            .map(|url| format!("  Open: {}", sanitize_terminal_text(url.expose())))
    };
    let hint = if overlay.in_progress || status.is_some() {
        "  Esc cancelar · Ctrl+C cancelar"
    } else {
        "  Enter conectar · Esc fechar"
    };
    let chrome = SheetChrome::for_height(screen.height, false);
    let status_rows = usize::from(status.is_some());
    let fixed = usize::from(chrome.rules) * 2
        + usize::from(chrome.top_spacer)
        + usize::from(screen.height >= 4)
        + usize::from(chrome.mid_spacer)
        + status_rows
        + usize::from(chrome.pre_footer_spacer)
        + usize::from(chrome.hints);
    let provider_capacity = usize::from(screen.height)
        .saturating_sub(fixed)
        .min(PICKER_NOMINAL_CAPACITY)
        .max(1);
    let selected = overlay.selected.min(providers.len().saturating_sub(1));
    let window = visible_window(providers.len(), selected, provider_capacity, 0);
    let mut lines: Vec<Line> = Vec::new();
    if chrome.rules {
        lines.push(picker_top_rule(width, palette));
    }
    if chrome.top_spacer {
        lines.push(Line::default());
    }
    if screen.height >= 4 {
        let title = "  Conectar provedor";
        let pos = format!("{}/{}", selected.saturating_add(1), providers.len());
        let label_w = UnicodeWidthStr::width(title);
        let pos_w = UnicodeWidthStr::width(pos.as_str());
        let mut title_spans = vec![Span::styled(
            truncate_cells(title, width),
            palette.text.add_modifier(Modifier::BOLD),
        )];
        if width >= label_w + pos_w + 2 {
            let gap = width.saturating_sub(label_w + pos_w).max(1);
            title_spans.push(Span::styled(" ".repeat(gap), palette.text));
            title_spans.push(Span::styled(pos, palette.muted));
        }
        lines.push(Line::from(title_spans));
        if chrome.mid_spacer {
            lines.push(Line::default());
        }
    }
    for (offset, provider) in providers[window.clone()].iter().enumerate() {
        let index = window.start + offset;
        let selected_here = index == selected;
        let full = provider.label();
        let mut spans = vec![pi_marker(selected_here, capabilities, palette)];
        if let Some((name, detail)) = full.split_once(" — ") {
            if selected_here {
                spans.push(Span::styled(
                    truncate_cells(name, width.saturating_sub(2)),
                    palette.accent.add_modifier(Modifier::BOLD),
                ));
                let rem = width.saturating_sub(2 + UnicodeWidthStr::width(name));
                if rem > 3 {
                    spans.push(Span::styled(
                        truncate_cells(&format!(" — {detail}"), rem),
                        palette.muted,
                    ));
                }
            } else {
                spans.push(Span::styled(
                    truncate_cells(name, width.saturating_sub(2)),
                    palette.text,
                ));
                let rem = width.saturating_sub(2 + UnicodeWidthStr::width(name));
                if rem > 3 {
                    spans.push(Span::styled(
                        truncate_cells(&format!(" — {detail}"), rem),
                        palette.muted,
                    ));
                }
            }
        } else {
            let style = if selected_here {
                palette.accent.add_modifier(Modifier::BOLD)
            } else {
                palette.text
            };
            spans.push(Span::styled(
                truncate_cells(full, width.saturating_sub(2)),
                style,
            ));
        }
        lines.push(sheet_row(spans, selected_here, width, palette));
    }
    if let Some(status) = status {
        lines.push(Line::from(Span::styled(
            truncate_cells(&status, width),
            palette.muted,
        )));
    }
    if chrome.pre_footer_spacer {
        lines.push(Line::default());
    }
    if chrome.hints {
        lines.push(Line::from(Span::styled(
            truncate_cells(hint, width),
            palette.muted,
        )));
    }
    let (clear_strip, inner) = picker_sheet_area(screen, band, lines.len() as u16);
    render_picker_sheet(frame, clear_strip, inner, lines, palette);
}

/// Key hint pinned to the bottom of the slash popup (§17.2): the same
/// vocabulary the model overlay and search bar already use.
pub(super) const SLASH_POPUP_HINT: &str = "Tab completar · Enter executar · Esc";

pub(super) fn render_slash_popup(
    frame: &mut ratatui::Frame,
    composer_area: ratatui::layout::Rect,
    suggestions: &SlashSuggestions,
    matches: &[String],
    capabilities: Capabilities,
    palette: &Palette,
) {
    if matches.is_empty() || composer_area.y < 3 || composer_area.width < 4 {
        return;
    }
    // The list rests on the composer's top border at the composer's width,
    // so it reads as a dropdown of the input. One row holds the key hint.
    let capacity =
        usize::from(composer_area.y.saturating_sub(2).max(1)).min(PICKER_NOMINAL_CAPACITY);
    let inner_width = usize::from(composer_area.width);
    let commands = matches.iter().map(String::as_str).collect::<Vec<_>>();
    let rows = grouped_command_lines(
        &commands,
        Some(suggestions.selected),
        inner_width.saturating_sub(2),
        capabilities,
        palette,
    );
    let selected_row = rows
        .iter()
        .position(|row| row.command_index == Some(suggestions.selected))
        .unwrap_or(0);
    let visible = visible_window(rows.len(), selected_row, capacity, 0);
    render_dropdown(
        frame,
        composer_area,
        rows[visible].iter().map(|row| row.line.clone()).collect(),
        SLASH_POPUP_HINT,
        inner_width,
        palette,
    );
}

/// Clears `area` for an overlay, along with the sliver an overlay that nearly
/// spans the screen would leave beside it: a cell or two of the transcript's
/// rail or scrollbar against a border reads as a broken frame.
pub(super) fn clear_overlay(
    frame: &mut ratatui::Frame,
    area: ratatui::layout::Rect,
    bg: Style,
) {
    const SLIVER: u16 = 2;
    let screen = frame.area();
    let left = if area.x.saturating_sub(screen.x) <= SLIVER {
        screen.x
    } else {
        area.x
    };
    let right = if screen.right().saturating_sub(area.right()) <= SLIVER {
        screen.right()
    } else {
        area.right()
    };
    let cleared = ratatui::layout::Rect {
        x: left,
        y: area.y,
        width: right.saturating_sub(left),
        height: area.height,
    };
    clear_rect_with_style(frame, cleared, bg);
}

/// Draws `rows` plus a key-hint row as an open `fx`-style sheet resting on
/// the composer's top hairline (shared by the `/` and `@` popups).
pub(super) fn render_dropdown(
    frame: &mut ratatui::Frame,
    composer_area: ratatui::layout::Rect,
    mut rows: Vec<Line<'static>>,
    hint: &str,
    inner_width: usize,
    palette: &Palette,
) {
    // The hint aligns with the row labels, past the selection marker.
    rows.push(Line::from(Span::styled(
        format!("  {}", truncate_cells(hint, inner_width.saturating_sub(2))),
        palette.muted,
    )));
    let max_height = composer_area.y;
    if max_height == 0 || composer_area.width == 0 {
        return;
    }
    let show_top_rule = max_height >= 2;
    let content_budget = usize::from(max_height.saturating_sub(u16::from(show_top_rule)));
    if rows.len() > content_budget {
        rows.truncate(content_budget);
    }
    let mut sheet = Vec::with_capacity(rows.len() + usize::from(show_top_rule));
    if show_top_rule {
        sheet.push(picker_top_rule(inner_width, palette));
    }
    sheet.extend(rows);
    let height = sheet.len() as u16;
    let area = ratatui::layout::Rect {
        x: composer_area.x,
        y: composer_area.y - height,
        width: composer_area.width,
        height,
    };
    clear_overlay(frame, area, palette.sheet_surface);
    frame.render_widget(Paragraph::new(sheet).style(palette.sheet_surface), area);
}

pub(super) const MENTION_POPUP_HINT: &str = "Tab/Enter completar · Esc";

pub(super) fn render_mention_popup(
    frame: &mut ratatui::Frame,
    composer_area: ratatui::layout::Rect,
    suggestions: &crate::app::MentionSuggestions,
    state: &AppState,
    capabilities: Capabilities,
    palette: &Palette,
) {
    if composer_area.y < 3 || composer_area.width < 4 {
        return;
    }
    let capacity =
        usize::from(composer_area.y.saturating_sub(2).max(1)).min(PICKER_NOMINAL_CAPACITY);
    let inner_width = usize::from(composer_area.width);
    let mut rows: Vec<Line<'static>> = Vec::new();
    if suggestions.matches.is_empty() {
        let text = if state.workspace_files_loaded {
            "Nenhum arquivo"
        } else {
            "Buscando arquivos…"
        };
        rows.push(Line::from(Span::styled(format!("  {text}"), palette.muted)));
    } else {
        let visible = visible_window(suggestions.matches.len(), suggestions.selected, capacity, 0);
        for position in visible {
            let Some(path) = state.workspace_files.get(suggestions.matches[position]) else {
                continue;
            };
            let selected = position == suggestions.selected;
            let (directory, name) = crate::mention::split_path(path);
            let budget = inner_width.saturating_sub(2);
            let name_cells = UnicodeWidthStr::width(name);
            let directory_budget = budget.saturating_sub(name_cells + 2);
            let directory = if directory_budget > 3 && !directory.is_empty() {
                truncate_cells(directory.trim_end_matches('/'), directory_budget)
            } else {
                String::new()
            };
            let name_style = if selected {
                palette.accent.add_modifier(Modifier::BOLD)
            } else {
                palette.text
            };
            let mut spans = vec![
                pi_marker(selected, capabilities, palette),
                Span::styled(truncate_cells(name, budget), name_style),
            ];
            if !directory.is_empty() {
                spans.push(Span::styled(format!("  {directory}"), palette.muted));
            }
            rows.push(sheet_row(spans, selected, inner_width, palette));
        }
    }
    render_dropdown(
        frame,
        composer_area,
        rows,
        MENTION_POPUP_HINT,
        inner_width,
        palette,
    );
}

/// `/` or `Ctrl+P`: the command palette as a Pi-style bottom-docked panel.
#[allow(clippy::too_many_arguments)]
pub(super) fn render_palette(
    frame: &mut ratatui::Frame,
    band: ratatui::layout::Rect,
    query: &str,
    selected: usize,
    viewport_start: usize,
    palette: &Palette,
    capabilities: Capabilities,
    cache: &mut WrapCache,
    cursor_focused: bool,
) {
    let matches = cache.palette_matches(query);
    let screen = frame.area();
    let width = usize::from(horizontal_inset(band).width);
    let keys = hint_keys(capabilities);
    let chrome = SheetChrome::for_height(screen.height, false);
    let fixed = chrome.fixed_rows();
    let nominal_cap = if screen.height <= 26 {
        8
    } else {
        PICKER_NOMINAL_CAPACITY
    };
    let max_list_rows = usize::from(screen.height)
        .saturating_sub(fixed)
        .min(nominal_cap);
    let rows = grouped_command_lines(&matches, Some(selected), width, capabilities, palette);
    let list_capacity = max_list_rows.max(1);
    let list_cap = list_capacity;
    let selected_row = rows
        .iter()
        .position(|row| row.command_index == Some(selected));
    let preferred_row = if viewport_start == 0 {
        0
    } else {
        rows.iter()
            .position(|row| row.command_index == Some(viewport_start))
            .unwrap_or(0)
    };
    let start = ensure_visible_start(
        preferred_row,
        selected_row.unwrap_or(preferred_row),
        rows.len(),
        list_cap,
    );
    let end = start.saturating_add(list_cap).min(rows.len());
    let position = if matches.is_empty() {
        "0/0".to_owned()
    } else {
        format!("{}/{}", selected.saturating_add(1), matches.len())
    };
    let mut lines: Vec<Line> = Vec::new();
    if chrome.rules {
        lines.push(picker_top_rule(width, palette));
    }
    if chrome.top_spacer {
        lines.push(Line::default());
    }
    let input_y = lines.len() as u16;
    let input_prefix = if capabilities.color_depth == ColorDepth::None {
        "> /"
    } else {
        "❯ /"
    };
    let (header, caret) = pi_input_row(input_prefix, query, "digite um comando", &position, width, palette);
    lines.push(header);
    if chrome.mid_spacer {
        lines.push(Line::default());
    }
    if max_list_rows > 0 {
        if rows.is_empty() {
            lines.push(Line::from(Span::styled(
                "  Nenhum comando encontrado",
                palette.muted,
            )));
        } else {
            lines.extend(rows[start..end].iter().map(|row| row.line.clone()));
        }
    }
    if chrome.pre_footer_spacer {
        lines.push(Line::default());
    }
    if chrome.hints {
        let hints = [
            format!(
                "  {} navegar · {} executar · {} fechar",
                keys.up_down, keys.enter, keys.esc
            ),
            format!("  {} executar · {} fechar", keys.enter, keys.esc),
        ];
        let hints: Vec<&str> = hints.iter().map(String::as_str).collect();
        lines.push(picker_hints(&hints, width, palette));
    }
    let (clear_strip, inner) = picker_sheet_area(screen, band, lines.len() as u16);
    render_picker_sheet(frame, clear_strip, inner, lines, palette);
    if cursor_focused && input_y < inner.height {
        set_cursor_in_rect(frame, inner, caret, input_y.into());
    }
}


/// Shortcut a command already has outside the palette, if any.
pub(super) fn palette_command_hint(command: &str) -> &'static str {
    match command {
        "/model" => "Ctrl+L",
        "/diff" => "Ctrl+D",
        "/activity" => "Ctrl+J",
        "/session" => "Ctrl+R",
        "/diagnostics" => "Ctrl+G",
        _ => "",
    }
}

/// Cells a command name takes before its description: wide enough for the
/// longest command, narrow enough to leave the description a reading measure.
pub(super) const PALETTE_HEAD_CELLS: usize = 24;
/// Cells a description needs before it is worth showing; below that the name
/// keeps the whole width instead of trailing a stub.
pub(super) const PALETTE_DESCRIPTION_CELLS: usize = 12;

/// One command, one row, focused or not: the description keeps its column, so
/// moving the focus never shifts the rows under it.
pub(super) fn palette_command_line(
    command: &str,
    selected_here: bool,
    width: usize,
    capabilities: Capabilities,
    palette: &Palette,
) -> Line<'static> {
    let detail = crate::reducer::palette_description(command);
    let head_width = PALETTE_HEAD_CELLS.min(width);
    let hint = palette_command_hint(command);
    let hint_width = UnicodeWidthStr::width(hint);
    let name_style = if selected_here {
        palette.accent.add_modifier(Modifier::BOLD)
    } else {
        palette.text
    };
    let mut spans = vec![
        pi_marker(selected_here, capabilities, palette),
        Span::styled(
            pad_cells(&truncate_cells(command, head_width), head_width),
            name_style,
        ),
    ];
    if !detail.is_empty() {
        let room = width.saturating_sub(2 + head_width + hint_width + 2);
        if room >= PALETTE_DESCRIPTION_CELLS {
            spans.push(Span::styled(truncate_cells(detail, room), palette.muted));
        }
    }
    if !hint.is_empty() {
        let used: usize = spans.iter().map(Span::width).sum();
        let gap = width.saturating_sub(used + hint_width).max(1);
        spans.push(Span::styled(" ".repeat(gap), palette.text));
        spans.push(Span::styled(hint.to_owned(), palette.muted));
    }
    sheet_row(spans, selected_here, width, palette)
}

pub(super) struct PaletteRow {
    command_index: Option<usize>,
    line: Line<'static>,
}

pub(super) fn grouped_command_lines(
    commands: &[&str],
    selected: Option<usize>,
    width: usize,
    capabilities: Capabilities,
    palette: &Palette,
) -> Vec<PaletteRow> {
    if commands.len() <= 5 {
        return commands
            .iter()
            .enumerate()
            .map(|(index, command)| PaletteRow {
                command_index: Some(index),
                line: palette_command_line(
                    command,
                    selected == Some(index),
                    width,
                    capabilities,
                    palette,
                ),
            })
            .collect();
    }
    let mut lines = Vec::new();
    for (group, members) in crate::reducer::COMMAND_GROUPS {
        let visible: Vec<(usize, &str)> = commands
            .iter()
            .enumerate()
            .filter_map(|(index, command)| members.contains(command).then_some((index, *command)))
            .collect();
        if visible.is_empty() {
            continue;
        }
        let name = match *group {
            "help" => "ajuda",
            "conversation" => "conversa",
            "runtime" => "execução",
            "account" => "conta e integrações",
            "inspect" => "detalhes",
            other => other,
        };
        lines.push(palette_heading(name, palette));
        for (index, command) in visible {
            lines.push(PaletteRow {
                command_index: Some(index),
                line: palette_command_line(
                    command,
                    selected == Some(index),
                    width,
                    capabilities,
                    palette,
                ),
            });
        }
    }
    let ungrouped = commands
        .iter()
        .enumerate()
        .map(|(index, command)| (index, *command))
        .filter(|(_, command)| {
            !crate::reducer::COMMAND_GROUPS
                .iter()
                .any(|(_, members)| members.contains(command))
        })
        .collect::<Vec<_>>();
    if !ungrouped.is_empty() {
        lines.push(palette_heading("habilidades", palette));
        for (index, command) in ungrouped {
            lines.push(PaletteRow {
                command_index: Some(index),
                line: palette_command_line(
                    command,
                    selected == Some(index),
                    width,
                    capabilities,
                    palette,
                ),
            });
        }
    }
    lines
}

/// Group heading: quiet muted label without horizontal dashed noise.
pub(super) fn palette_heading(name: &str, palette: &Palette) -> PaletteRow {
    PaletteRow {
        command_index: None,
        line: Line::from(Span::styled(format!("  {name}"), palette.muted)),
    }
}


