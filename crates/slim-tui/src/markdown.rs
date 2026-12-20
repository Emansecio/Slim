use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy)]
pub(crate) struct MarkdownStyles {
    pub text: Style,
    pub h1: Style,
    pub h2: Style,
    pub h3: Style,
    pub link: Style,
    pub code: Style,
    pub code_block: Style,
    pub code_rail: Style,
    pub show_code_rail: bool,
    /// The language tag above a fenced block: quiet, and still apart from
    /// the code where color is missing.
    pub code_label: Style,
    pub diff_add: Style,
    pub diff_remove: Style,
    pub diff_add_bg: Style,
    pub diff_remove_bg: Style,
    pub quote: Style,
}

#[derive(Clone, Copy)]
enum Tone {
    Text,
    H1,
    H2,
    H3,
    Link,
    Code,
    CodeBlock,
    /// The language tag of a fenced block, in the quiet tone of its rail.
    CodeLabel,
    Quote,
}

/// Rail of quoted prose: dashed, so a quote never reads as code (solid `│`)
/// where color or the raised background is not available.
const QUOTE_RAIL: &str = "┆ ";
/// Cells a language label may take on its row.
const CODE_LABEL_CELLS: usize = 24;

#[derive(Clone)]
struct Piece {
    text: String,
    tone: Tone,
    modifiers: Modifier,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum LineKind {
    #[default]
    Text,
    /// Quoted prose: wrapped inside a two-cell rail drawn on every row.
    Quote,
    Code,
    /// The row that names the language of a fenced block.
    CodeLabel,
    DiffAdd,
    DiffRemove,
    DiffHeader,
    DiffContext,
    /// A thematic break (`---`): one dashed row, apart from the solid rule
    /// that closes a turn's header.
    Rule,
}

impl LineKind {
    fn is_code(self) -> bool {
        !matches!(self, Self::Text | Self::Quote | Self::Rule)
    }

    /// Cells taken by the rail that precedes every row of this kind.
    fn rail_width(self) -> usize {
        if matches!(self, Self::Text | Self::Rule) {
            0
        } else {
            2
        }
    }
}

/// The glyph of a thematic break: dashed, like the quote rail, so it never
/// reads as the solid rule under `● Slim`.
const RULE_GLYPH: &str = "┄";

#[derive(Clone, Default)]
pub(crate) struct LogicalLine {
    pieces: Vec<Piece>,
    kind: LineKind,
    /// Cells left blank before the first row (a paragraph inside a list
    /// item, under its marker).
    indent: usize,
    /// Cells left blank before every row after the first: a wrapped list
    /// item continues under its text, not under its marker.
    hang: usize,
    /// Whether this logical line belongs to an open list (`!list_stack.is_empty()`).
    in_list: bool,
}

/// Cells of a row of a logical line: the first row and the ones after it
/// may have different room, under an indent or a hanging marker.
#[derive(Clone, Copy)]
struct RowWidth {
    first: usize,
    rest: usize,
}

impl RowWidth {
    fn of(line: &LogicalLine, width: usize) -> Self {
        Self {
            first: width.saturating_sub(line.indent).max(1),
            rest: width.saturating_sub(line.hang).max(1),
        }
    }

    fn at(self, row: usize) -> usize {
        if row == 0 {
            self.first
        } else {
            self.rest
        }
    }
}

impl LogicalLine {
    fn push(&mut self, text: impl AsRef<str>, tone: Tone, modifiers: Modifier) {
        let text = text.as_ref();
        if text.is_empty() {
            return;
        }
        if let Some(last) = self.pieces.last_mut() {
            if std::mem::discriminant(&last.tone) == std::mem::discriminant(&tone)
                && last.modifiers == modifiers
            {
                last.text.push_str(text);
                return;
            }
        }
        self.pieces.push(Piece {
            text: text.to_owned(),
            tone,
            modifiers,
        });
    }

    fn is_empty(&self) -> bool {
        self.pieces.is_empty()
    }
}

#[derive(Clone, Copy)]
enum BlockTone {
    Text,
    Heading(HeadingLevel),
    Quote,
    Code { diff: bool },
}

struct Projection {
    lines: Vec<LogicalLine>,
    current: LogicalLine,
    block_tone: BlockTone,
    strong_depth: usize,
    emphasis_depth: usize,
    strike_depth: usize,
    link_depth: usize,
    code_depth: usize,
    list_stack: Vec<Option<u64>>,
    /// One entry per open list item: the cells its text starts at, past its
    /// indent and marker, which its later rows, paragraphs and code hang under.
    item_hangs: Vec<usize>,
    /// Open block quotes, and whether the innermost one already holds text.
    quote_depth: usize,
    quote_has_text: bool,
    /// Source offset of the open root paragraph.
    paragraph_start: usize,
    /// The root paragraph just closed: its source offset and the line count
    /// it left, so a list that follows it with no blank line can tell.
    root_paragraph: Option<(usize, usize)>,
    just_ended_heading: bool,
    width: usize,
    table: Option<TableBuilder>,
}

#[derive(Default)]
struct TableBuilder {
    rows: Vec<Vec<String>>,
    current_row: Vec<String>,
    current_cell: String,
}

impl Default for Projection {
    fn default() -> Self {
        Self {
            lines: Vec::new(),
            current: LogicalLine::default(),
            block_tone: BlockTone::Text,
            strong_depth: 0,
            emphasis_depth: 0,
            strike_depth: 0,
            link_depth: 0,
            code_depth: 0,
            list_stack: Vec::new(),
            item_hangs: Vec::new(),
            quote_depth: 0,
            quote_has_text: false,
            paragraph_start: 0,
            root_paragraph: None,
            just_ended_heading: false,
            width: 1,
            table: None,
        }
    }
}

impl Projection {
    fn tone(&self) -> Tone {
        if self.code_depth > 0 {
            Tone::Code
        } else if self.link_depth > 0 {
            Tone::Link
        } else {
            match self.block_tone {
                BlockTone::Heading(HeadingLevel::H1) => Tone::H1,
                BlockTone::Heading(HeadingLevel::H2) => Tone::H2,
                // Levels below the third keep the third's weight: a deeper
                // heading is never heavier than the one above it.
                BlockTone::Heading(_) => Tone::H3,
                BlockTone::Quote => Tone::Quote,
                BlockTone::Code { .. } => Tone::CodeBlock,
                BlockTone::Text => Tone::Text,
            }
        }
    }

    fn modifiers(&self) -> Modifier {
        let mut modifiers = Modifier::empty();
        if self.strong_depth > 0 {
            modifiers.insert(Modifier::BOLD);
        }
        if self.emphasis_depth > 0 {
            modifiers.insert(Modifier::ITALIC);
        }
        if self.strike_depth > 0 {
            modifiers.insert(Modifier::CROSSED_OUT);
        }
        modifiers
    }

    fn push_text(&mut self, text: &str) {
        let tone = self.tone();
        let modifiers = self.modifiers();
        let mut parts = text.split('\n').peekable();
        while let Some(part) = parts.next() {
            self.current.push(part, tone, modifiers);
            if parts.peek().is_some() {
                self.finish_line(true);
            }
        }
    }

    fn finish_line(&mut self, keep_empty: bool) {
        if keep_empty || !self.current.is_empty() {
            // Code inside a list item hangs under the item's text.
            if let (BlockTone::Code { .. }, Some(&hang)) = (self.block_tone, self.item_hangs.last())
            {
                self.current.indent = hang;
                self.current.hang = hang;
            }
            self.current.in_list = !self.list_stack.is_empty();
            self.current.kind = match self.block_tone {
                BlockTone::Code { diff: false } => LineKind::Code,
                BlockTone::Code { diff: true } => classify_diff_line(&self.current),
                BlockTone::Quote => LineKind::Quote,
                BlockTone::Text | BlockTone::Heading(_) => LineKind::Text,
            };
            self.lines.push(std::mem::take(&mut self.current));
        }
    }

    fn start_item(&mut self) {
        let indent = "  ".repeat(self.list_stack.len().saturating_sub(1));
        let marker = self
            .list_stack
            .last_mut()
            .and_then(Option::as_mut)
            .map_or_else(
                || "• ".to_owned(),
                |next| {
                    let marker = format!("{next}. ");
                    *next = next.saturating_add(1);
                    marker
                },
            );
        let lead = format!("{indent}{marker}");
        let hang = UnicodeWidthStr::width(lead.as_str());
        self.item_hangs.push(hang);
        self.current.hang = hang;
        self.current.push(lead, Tone::Quote, Modifier::empty());
    }

    /// A row of the open list item that does not carry its marker (a later
    /// paragraph, a line after a hard break) starts under the item's text.
    fn continue_item(&mut self) {
        if let Some(&hang) = self.item_hangs.last() {
            if self.current.is_empty() {
                self.current.indent = hang;
                self.current.hang = hang;
            }
        }
    }

    fn at_root(&self) -> bool {
        self.item_hangs.is_empty() && self.list_stack.is_empty()
    }

    fn gap_before_block(&mut self) {
        if !self.at_root() {
            return;
        }
        self.finish_line(false);
        if self.lines.last().is_some_and(|line| !is_gap(line)) {
            self.lines.push(LogicalLine::default());
        }
    }

    /// Whether a list starting at `list_start` follows the root paragraph
    /// just closed with no blank line between them in the source, as in
    /// `**O que mudou**\n- item`: the list then reads under its label.
    fn list_follows_label(&mut self, source: &str, list_start: usize) -> bool {
        let Some((start, lines)) = self.root_paragraph.take() else {
            return false;
        };
        if lines != self.lines.len() || !self.current.is_empty() {
            return false;
        }
        // Up to the line the list starts on: its own indent is not a blank.
        let Some(between) = source.get(start..list_start) else {
            return false;
        };
        let between = &between[..between.rfind('\n').map_or(0, |end| end + 1)];
        !between.lines().any(|line| line.trim().is_empty())
    }

    fn push_in_scope(&mut self, text: &str) {
        if let Some(table) = &mut self.table {
            table.current_cell.push_str(text);
            return;
        }
        self.push_text(text);
    }

    fn flush_table_cell(&mut self) {
        if let Some(table) = &mut self.table {
            table
                .current_row
                .push(std::mem::take(&mut table.current_cell));
        }
    }

    fn flush_table_row(&mut self) {
        let Some(table) = self.table.as_mut() else {
            return;
        };
        if !table.current_cell.is_empty() {
            table
                .current_row
                .push(std::mem::take(&mut table.current_cell));
        }
        if !table.current_row.is_empty() {
            table.rows.push(std::mem::take(&mut table.current_row));
        }
    }

    fn emit_table(&mut self) {
        self.flush_table_row();
        let Some(table) = self.table.take() else {
            return;
        };
        let rows = table.rows;
        if rows.is_empty() {
            return;
        }
        let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
        if cols == 0 {
            return;
        }
        let mut widths = vec![0usize; cols];
        for row in &rows {
            for (index, cell) in row.iter().enumerate() {
                widths[index] = widths[index].max(UnicodeWidthStr::width(cell.as_str()));
            }
        }
        let separator = 2usize;
        let total = widths.iter().sum::<usize>() + separator.saturating_mul(cols.saturating_sub(1));
        if total > self.width {
            self.emit_table_fallback(&rows, cols);
            return;
        }
        for (row_index, row) in rows.iter().enumerate() {
            let mut line = String::new();
            for (index, width) in widths.iter().enumerate() {
                if index > 0 {
                    line.push_str("  ");
                }
                let cell = row.get(index).map(String::as_str).unwrap_or("");
                line.push_str(&pad_cells(cell, *width));
            }
            // The header row is the table's title: the text tone, in weight.
            let modifiers = if row_index == 0 {
                Modifier::BOLD
            } else {
                Modifier::empty()
            };
            self.current.push(line, Tone::Text, modifiers);
            self.finish_line(false);
            if row_index == 0 {
                let mut rule = String::new();
                for (index, width) in widths.iter().enumerate() {
                    if index > 0 {
                        rule.push_str("  ");
                    }
                    rule.push_str(&"─".repeat((*width).max(1)));
                }
                self.current.push(rule, Tone::Quote, Modifier::empty());
                self.finish_line(false);
            }
        }
    }

    fn emit_table_fallback(&mut self, rows: &[Vec<String>], cols: usize) {
        let headers = rows.first();
        let labels = (0..cols)
            .map(|index| {
                headers
                    .and_then(|row| row.get(index))
                    .filter(|header| !header.is_empty())
                    .cloned()
                    .unwrap_or_else(|| format!("Column {}", index + 1))
            })
            .collect::<Vec<_>>();

        let body_rows = rows.iter().skip(1);
        if body_rows.clone().next().is_none() {
            for label in &labels {
                self.push_table_field(label, "");
            }
            return;
        }

        for (row_index, row) in body_rows.enumerate() {
            if row_index > 0 {
                self.finish_line(true);
            }
            for (index, label) in labels.iter().enumerate() {
                let value = row.get(index).map(String::as_str).unwrap_or("");
                self.push_table_field(label, value);
            }
        }
    }

    fn push_table_field(&mut self, header: &str, value: &str) {
        self.current
            .push(format!("{header}: "), Tone::Text, Modifier::BOLD);
        self.current.push(value, Tone::Text, Modifier::empty());
        self.finish_line(false);
    }
}

pub(crate) fn pad_cells(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for grapheme in text.graphemes(true) {
        let cells = UnicodeWidthStr::width(grapheme);
        if used.saturating_add(cells) > width {
            break;
        }
        out.push_str(grapheme);
        used = used.saturating_add(cells);
    }
    if used < width {
        out.push_str(&" ".repeat(width - used));
    }
    out
}

#[cfg(test)]
pub(crate) fn render_markdown(
    source: &str,
    width: u16,
    styles: MarkdownStyles,
) -> Vec<Line<'static>> {
    let width = width.max(1) as usize;
    wrap(&project(source, width), width, styles)
}

/// Projects markdown into logical lines without styling so the same parse can
/// feed both row counting and rendering (§12.2/§12.4 shared derivation).
pub(crate) fn project_markdown(source: &str, width: u16) -> Vec<LogicalLine> {
    project(source, width.max(1) as usize)
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum StableListState {
    None,
    Unordered(u8),
    Ordered,
}

fn is_ordered_list_item(line: &str) -> bool {
    let trimmed = line.trim_start_matches(' ');
    if line.len() - trimmed.len() > 3 {
        return false;
    }
    let digits = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if !(1..=9).contains(&digits) {
        return false;
    }
    let after = &trimmed.as_bytes()[digits..];
    matches!(after.first(), Some(b'.' | b')'))
        && matches!(after.get(1), None | Some(b' ' | b'\t' | b'\r' | b'\n'))
}

/// Byte length of the longest prefix of `source` a streaming body can keep
/// projected while its tail grows: it ends at a blank line outside any
/// fenced code block, and the line after it opens a block that parses the
/// same on its own (it starts in column 0 with a letter, a `#` heading or a
/// fence). Projecting such a prefix and the rest separately gives the
/// projection of the whole, except for reference links and HTML blocks that
/// span blank lines; the full projection of the complete body restores those.
pub(crate) fn stable_prefix_len(source: &str) -> usize {
    let mut fence: Option<(u8, usize)> = None;
    let mut stable = 0;
    let mut previous_blank = false;
    let mut list_state = StableListState::None;
    let mut offset = 0;
    for line in source.split_inclusive('\n') {
        let indented = line.starts_with([' ', '\t']);
        let leading_spaces = line.bytes().take_while(|byte| *byte == b' ').count();
        let fence_indent_ok = !line.starts_with('\t') && leading_spaces <= 3;
        let trimmed = &line[leading_spaces..];
        let run = if fence_indent_ok {
            trimmed
                .bytes()
                .next()
                .filter(|byte| matches!(byte, b'`' | b'~'))
                .map(|byte| (byte, trimmed.bytes().take_while(|b| *b == byte).count()))
                .filter(|(_, length)| *length >= 3)
        } else {
            None
        };
        let opening_run =
            run.filter(|&(byte, count)| byte != b'`' || !trimmed[count..].contains('`'));
        let list_marker = if fence.is_none() {
            unordered_list_item_marker(line)
        } else {
            None
        };
        let ordered_item = fence.is_none() && list_marker.is_none() && is_ordered_list_item(line);
        if fence.is_none() && previous_blank {
            let opens_root_fence =
                opening_run.is_some() && !(list_state != StableListState::None && indented);
            let opens_block = opens_root_fence
                || line
                    .chars()
                    .next()
                    .is_some_and(|first| first.is_alphabetic() || first == '#')
                || matches!(
                    (list_marker, list_state),
                    (Some(marker), StableListState::Unordered(open)) if marker == open
                )
                || (ordered_item && !indented && list_state == StableListState::Ordered);
            if opens_block {
                stable = offset;
            }
        }
        match (fence, run, opening_run) {
            (Some((open, length)), Some((byte, count)), _)
                if byte == open && count >= length && trimmed[count..].trim().is_empty() =>
            {
                fence = None;
                if !indented {
                    list_state = StableListState::None;
                }
            }
            (None, _, Some(opened)) => {
                fence = Some(opened);
                if !indented {
                    list_state = StableListState::None;
                }
            }
            (None, _, None) => {
                if let Some(marker) = list_marker {
                    list_state = StableListState::Unordered(marker);
                } else if ordered_item && !indented {
                    list_state = StableListState::Ordered;
                } else if !line.trim().is_empty() && !indented {
                    list_state = StableListState::None;
                }
            }
            _ => {}
        }
        previous_blank = fence.is_none() && line.trim().is_empty();
        offset += line.len();
    }
    stable
}

fn unordered_list_item_marker(line: &str) -> Option<u8> {
    let bytes = line.as_bytes();
    let marker = *bytes.first()?;
    if !matches!(marker, b'-' | b'*' | b'+') || !matches!(bytes.get(1), Some(b' ' | b'\t')) {
        return None;
    }
    if marker != b'+' {
        let rest = line.trim_end_matches(['\r', '\n']);
        let same_count = rest
            .bytes()
            .filter(|byte| !matches!(byte, b' ' | b'\t'))
            .take_while(|byte| *byte == marker)
            .count();
        if same_count >= 3
            && rest
                .bytes()
                .all(|byte| byte == marker || matches!(byte, b' ' | b'\t'))
        {
            return None;
        }
    }
    Some(marker)
}

pub(crate) struct OpenFenceStart {
    pub header_len: usize,
    pub marker: (u8, usize),
    pub indent: usize,
    pub diff: bool,
    pub label: Option<String>,
}

pub(crate) fn parse_open_fence_start(tail: &str) -> Option<OpenFenceStart> {
    let newline = tail.find('\n')?;
    let header_len = newline + 1;
    let line = tail[..newline]
        .strip_suffix('\r')
        .unwrap_or(&tail[..newline]);
    let spaces = line.bytes().take_while(|&byte| byte == b' ').count();
    if spaces > 3 {
        return None;
    }
    let trimmed = &line[spaces..];
    let byte = *trimmed.as_bytes().first()?;
    if !matches!(byte, b'`' | b'~') {
        return None;
    }
    let count = trimmed.bytes().take_while(|&b| b == byte).count();
    if count < 3 {
        return None;
    }
    let info = &trimmed[count..];
    if byte == b'`' && info.contains('`') {
        return None;
    }
    let safe_info = sanitize_terminal_text_cow(info);
    let diff = matches!(
        safe_info.trim().to_ascii_lowercase().as_str(),
        "diff" | "patch"
    );
    let label = code_label(&safe_info);
    Some(OpenFenceStart {
        header_len,
        marker: (byte, count),
        indent: spaces,
        diff,
        label,
    })
}

pub(crate) fn is_closing_fence_line(line: &str, marker: (u8, usize)) -> bool {
    let line = line
        .strip_suffix('\n')
        .unwrap_or(line)
        .strip_suffix('\r')
        .unwrap_or(line.strip_suffix('\n').unwrap_or(line));
    let spaces = line.bytes().take_while(|&byte| byte == b' ').count();
    if spaces > 3 {
        return false;
    }
    let trimmed = &line[spaces..];
    let count = trimmed.bytes().take_while(|&b| b == marker.0).count();
    count >= marker.1 && trimmed[count..].trim().is_empty()
}

pub(crate) fn code_label_line(label: &str) -> LogicalLine {
    let mut line = LogicalLine {
        kind: LineKind::CodeLabel,
        ..LogicalLine::default()
    };
    line.push(label, Tone::CodeLabel, Modifier::empty());
    line
}

pub(crate) fn project_open_fence_line(raw_line: &str, indent: usize, diff: bool) -> LogicalLine {
    let trimmed = raw_line.strip_suffix('\n').unwrap_or(raw_line);
    let safe = sanitize_terminal_text_cow(trimmed);
    let strip = safe
        .bytes()
        .take(indent)
        .take_while(|&byte| byte == b' ')
        .count();
    let mut line = LogicalLine::default();
    line.push(&safe[strip..], Tone::CodeBlock, Modifier::empty());
    line.kind = if diff {
        classify_diff_line(&line)
    } else {
        LineKind::Code
    };
    line
}

pub(crate) fn is_potential_closing_fence_prefix(tail: &str, _marker: (u8, usize)) -> bool {
    let trimmed = tail.strip_suffix('\r').unwrap_or(tail);
    trimmed.len() <= 3 && trimmed.bytes().all(|byte| byte == b' ')
}

pub(crate) fn project_open_fence_tail(
    tail: &str,
    indent: usize,
    diff: bool,
    marker: (u8, usize),
) -> Vec<LogicalLine> {
    if tail.is_empty() || is_potential_closing_fence_prefix(tail, marker) {
        return Vec::new();
    }
    tail.split_inclusive('\n')
        .map(|segment| project_open_fence_line(segment, indent, diff))
        .collect()
}

/// Appends `tail`, projected on its own, after `lines` the way the whole
/// projection would: a gap row separates distinct root blocks.
pub(crate) fn append_projection(lines: &mut Vec<LogicalLine>, tail: Vec<LogicalLine>) {
    if needs_gap_between(lines, &tail) {
        lines.push(LogicalLine::default());
    }
    lines.extend(tail);
}

pub(crate) fn needs_gap_between(prefix: &[LogicalLine], tail: &[LogicalLine]) -> bool {
    let Some(last) = prefix.last() else {
        return false;
    };
    let Some(first) = tail.first() else {
        return false;
    };
    if is_gap(last) || is_gap(first) {
        return false;
    }
    // A heading stays attached to the block that immediately follows it.
    let last_is_heading = last
        .pieces
        .iter()
        .any(|piece| matches!(piece.tone, Tone::H1 | Tone::H2 | Tone::H3));
    let first_is_heading = first
        .pieces
        .iter()
        .any(|piece| matches!(piece.tone, Tone::H1 | Tone::H2 | Tone::H3));
    if last_is_heading && !first_is_heading && first.kind != LineKind::Rule {
        return false;
    }
    let prefix_in_list = last.in_list;
    let tail_starts_unordered_item = first.in_list
        && first.indent == 0
        && first.hang == 2
        && first
            .pieces
            .first()
            .is_some_and(|piece| piece.text.starts_with("• "));
    !(prefix_in_list && tail_starts_unordered_item)
}

pub(crate) fn projected_row_count(lines: &[LogicalLine], width: u16) -> usize {
    projected_rows_sum(lines, width).max(1)
}

/// Rows the lines wrap into, without the one-row floor of an empty body, so
/// the counts of two halves of a body add up to the count of the whole.
pub(crate) fn projected_rows_sum(lines: &[LogicalLine], width: u16) -> usize {
    let width = width.max(1) as usize;
    lines
        .iter()
        .map(|line| wrapped_line_count(line, width))
        .sum::<usize>()
}

/// Whether `append_projection` would put a gap row after these lines.
pub(crate) fn projection_ends_with_text(lines: &[LogicalLine]) -> bool {
    lines.last().is_some_and(|line| !is_gap(line))
}

/// A blank row between blocks. A rule or an empty line of code has no text
/// either, but is content: the next block still keeps its distance from it.
fn is_gap(line: &LogicalLine) -> bool {
    line.kind == LineKind::Text && line.is_empty()
}

pub(crate) fn render_projected(
    lines: &[LogicalLine],
    width: u16,
    styles: MarkdownStyles,
) -> Vec<Line<'static>> {
    wrap(lines, width.max(1) as usize, styles)
}

#[cfg(test)]
pub(crate) fn markdown_row_count(source: &str, width: u16) -> usize {
    projected_row_count(&project(source, width.max(1) as usize), width)
}

pub(crate) fn render_plain(source: &str, width: u16) -> Vec<String> {
    let width = width.max(1) as usize;
    let safe = sanitize_terminal_text_cow(source);
    let mut rows = Vec::new();
    for line in safe.split('\n') {
        let mut row = String::new();
        let mut used = 0usize;
        for grapheme in line.graphemes(true) {
            let (display, cells) = normalized_grapheme(grapheme, width);
            if starts_new_row(used, cells, width) {
                rows.push(std::mem::take(&mut row));
                used = 0;
            }
            row.push_str(display);
            used = used.saturating_add(cells);
        }
        rows.push(row);
    }
    rows
}

/// Greedy word wrap of one sanitized line into byte ranges. A row breaks at
/// the last space that fits and drops that space; a word wider than the row
/// breaks between graphemes. Rows depend only on where the previous row
/// ended, so wrapping from any row start reproduces the rest of the line.
/// The flag reports whether a grapheme wider than the row was measured as
/// its one-cell replacement, so display text needs `prose_row_text`.
pub(crate) fn prose_line_ranges(line: &str, width: usize) -> (Vec<std::ops::Range<usize>>, bool) {
    let width = width.max(1);
    let mut rows = Vec::new();
    let mut replaced = false;
    let mut start = 0usize;
    let mut used = 0usize;
    // Last space in the current row: (byte offset, cells before it).
    let mut space: Option<(usize, usize)> = None;
    for (offset, grapheme) in line.grapheme_indices(true) {
        let (display, cells) = normalized_grapheme(grapheme, width);
        replaced |= display.len() != grapheme.len();
        let is_space = grapheme == " ";
        if starts_new_row(used, cells, width) {
            if is_space {
                rows.push(start..offset);
                start = offset + 1;
                used = 0;
                space = None;
                continue;
            }
            if let Some((at, before)) = space.take().filter(|&(_, before)| before > 0) {
                rows.push(start..at);
                start = at + 1;
                used -= before + 1;
                if starts_new_row(used, cells, width) {
                    rows.push(start..offset);
                    start = offset;
                    used = 0;
                }
            } else {
                rows.push(start..offset);
                start = offset;
                used = 0;
            }
        }
        if is_space {
            space = Some((offset, used));
        }
        used += cells;
    }
    rows.push(start..line.len());
    (rows, replaced)
}

/// Prose (thinking, user prompts) wrapped at word boundaries.
pub(crate) fn render_prose(source: &str, width: u16) -> Vec<String> {
    let width = width.max(1) as usize;
    let safe = sanitize_terminal_text_cow(source);
    let mut rows = Vec::new();
    for line in safe.split('\n') {
        let (ranges, replaced) = prose_line_ranges(line, width);
        for range in ranges {
            rows.push(prose_row_text(&line[range], width, replaced));
        }
    }
    rows
}

/// Row text as displayed: a plain copy unless the line had graphemes wider
/// than the row, which take the replacement of `normalized_grapheme`.
pub(crate) fn prose_row_text(row: &str, width: usize, replaced: bool) -> String {
    if !replaced {
        return row.to_owned();
    }
    row.graphemes(true)
        .map(|grapheme| normalized_grapheme(grapheme, width).0)
        .collect()
}

fn prose_line_count(line: &str, width: usize) -> usize {
    let width = width.max(1);
    let mut rows = 1usize;
    let mut used = 0usize;
    let mut space: Option<usize> = None;
    for grapheme in line.graphemes(true) {
        let (_, cells) = normalized_grapheme(grapheme, width);
        let is_space = grapheme == " ";
        if starts_new_row(used, cells, width) {
            if is_space {
                rows += 1;
                used = 0;
                space = None;
                continue;
            }
            if let Some(before) = space.take().filter(|&before| before > 0) {
                rows += 1;
                used -= before + 1;
                if starts_new_row(used, cells, width) {
                    rows += 1;
                    used = 0;
                }
            } else {
                rows += 1;
                used = 0;
            }
        }
        if is_space {
            space = Some(used);
        }
        used += cells;
    }
    rows
}

pub(crate) fn prose_row_count(source: &str, width: u16) -> usize {
    let width = width.max(1) as usize;
    sanitize_terminal_text_cow(source)
        .split('\n')
        .map(|line| prose_line_count(line, width))
        .sum::<usize>()
        .max(1)
}

pub(crate) fn plain_row_count(source: &str, width: u16) -> usize {
    let width = width.max(1) as usize;
    if is_safe_ascii(source) {
        return source
            .split('\n')
            .map(|line| line.len().div_ceil(width).max(1))
            .sum();
    }
    let safe = sanitize_terminal_text_cow(source);
    safe.split('\n')
        .map(|line| {
            let mut rows = 1usize;
            let mut used = 0usize;
            for grapheme in line.graphemes(true) {
                let (_, cells) = normalized_grapheme(grapheme, width);
                if starts_new_row(used, cells, width) {
                    rows += 1;
                    used = 0;
                }
                used = used.saturating_add(cells);
            }
            rows
        })
        .sum::<usize>()
        .max(1)
}

/// The language of a fence's info string (`rust` in ```` ```rust,ignore ````):
/// its first word, kept to the characters a language name uses.
fn code_label(info: &str) -> Option<String> {
    // `{.python}` and `{.python .numberLines}` name the language by class.
    let word = info
        .trim_start_matches(|character: char| character == '{' || character.is_whitespace())
        .trim_start_matches('.')
        .split(|character: char| character.is_whitespace() || matches!(character, ',' | '{' | '}'))
        .next()?;
    let mut label = String::new();
    let mut cells = 0;
    for character in word.chars().filter(|character| {
        character.is_alphanumeric() || matches!(character, '+' | '-' | '#' | '.' | '_')
    }) {
        let width = unicode_width::UnicodeWidthChar::width(character).unwrap_or(0);
        if cells + width > CODE_LABEL_CELLS {
            break;
        }
        cells += width;
        label.push(character);
    }
    (!label.trim_matches(['-', '.']).is_empty()).then_some(label)
}

fn project(source: &str, width: usize) -> Vec<LogicalLine> {
    let safe = sanitize_terminal_text_cow(source);
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TASKLISTS);
    let mut projection = Projection {
        width: width.max(1),
        ..Projection::default()
    };
    for (event, range) in Parser::new_ext(&safe, options).into_offset_iter() {
        match event {
            Event::Start(Tag::Heading { level, .. }) => {
                projection.just_ended_heading = false;
                projection.gap_before_block();
                projection.block_tone = BlockTone::Heading(level);
            }
            Event::End(TagEnd::Heading(_)) => {
                projection.finish_line(false);
                projection.block_tone = BlockTone::Text;
                projection.just_ended_heading = true;
            }
            Event::Start(Tag::Paragraph) if projection.quote_depth > 0 => {
                projection.just_ended_heading = false;
                // Paragraphs of one quote share its rail; a rail-only row
                // separates them instead of a gap that would break the rail.
                projection.finish_line(false);
                if projection.quote_has_text {
                    projection.lines.push(LogicalLine {
                        kind: LineKind::Quote,
                        in_list: !projection.list_stack.is_empty(),
                        ..LogicalLine::default()
                    });
                }
            }
            Event::Start(Tag::Paragraph) => {
                if projection.just_ended_heading {
                    projection.just_ended_heading = false;
                } else {
                    projection.gap_before_block();
                }
                projection.continue_item();
                projection.paragraph_start = range.start;
            }
            Event::End(TagEnd::Paragraph) => {
                projection.finish_line(false);
                if projection.quote_depth > 0 {
                    projection.quote_has_text = true;
                } else if projection.at_root() {
                    projection.root_paragraph =
                        Some((projection.paragraph_start, projection.lines.len()));
                }
            }
            Event::Start(Tag::BlockQuote(_)) => {
                if projection.just_ended_heading {
                    projection.just_ended_heading = false;
                } else if projection.quote_depth == 0 {
                    projection.gap_before_block();
                }
                projection.quote_depth += 1;
                projection.quote_has_text = false;
                projection.block_tone = BlockTone::Quote;
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                projection.finish_line(false);
                projection.quote_depth = projection.quote_depth.saturating_sub(1);
                if projection.quote_depth == 0 {
                    projection.block_tone = BlockTone::Text;
                }
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                // Inside a list item the code starts on a row of its own,
                // apart from the item's text.
                projection.finish_line(false);
                if projection.just_ended_heading {
                    projection.just_ended_heading = false;
                } else {
                    projection.gap_before_block();
                }
                let diff = matches!(
                    kind,
                    CodeBlockKind::Fenced(ref label)
                        if matches!(label.trim().to_ascii_lowercase().as_str(), "diff" | "patch")
                );
                projection.block_tone = BlockTone::Code { diff };
                // Only a block at the root gets the language row; inside a
                // list item the code hangs under the item's text.
                if projection.at_root() {
                    if let CodeBlockKind::Fenced(info) = &kind {
                        if let Some(label) = code_label(info) {
                            projection.finish_line(false);
                            let mut line = LogicalLine {
                                kind: LineKind::CodeLabel,
                                ..LogicalLine::default()
                            };
                            line.push(label, Tone::CodeLabel, Modifier::empty());
                            projection.lines.push(line);
                        }
                    }
                }
            }
            Event::End(TagEnd::CodeBlock) => {
                projection.finish_line(false);
                projection.block_tone = BlockTone::Text;
            }
            Event::Start(Tag::List(start)) => {
                let attached_to_heading = projection.just_ended_heading;
                projection.just_ended_heading = false;
                if attached_to_heading
                    || !projection.item_hangs.is_empty()
                    || (projection.at_root() && projection.list_follows_label(&safe, range.start))
                {
                    projection.finish_line(false);
                } else {
                    projection.gap_before_block();
                }
                projection.list_stack.push(start);
            }
            Event::End(TagEnd::List(_)) => {
                projection.list_stack.pop();
            }
            Event::Start(Tag::Item) => projection.start_item(),
            Event::End(TagEnd::Item) => {
                projection.finish_line(false);
                projection.item_hangs.pop();
            }
            Event::Start(Tag::Table(_)) => {
                if projection.just_ended_heading {
                    projection.just_ended_heading = false;
                } else {
                    projection.gap_before_block();
                }
                projection.table = Some(TableBuilder::default());
            }
            Event::End(TagEnd::Table) => projection.emit_table(),
            Event::Start(Tag::TableHead | Tag::TableRow | Tag::TableCell) => {}
            Event::End(TagEnd::TableCell) => projection.flush_table_cell(),
            Event::End(TagEnd::TableRow | TagEnd::TableHead) => projection.flush_table_row(),
            Event::Start(Tag::Strong) => projection.strong_depth += 1,
            Event::End(TagEnd::Strong) => {
                projection.strong_depth = projection.strong_depth.saturating_sub(1);
            }
            Event::Start(Tag::Strikethrough) => projection.strike_depth += 1,
            Event::End(TagEnd::Strikethrough) => {
                projection.strike_depth = projection.strike_depth.saturating_sub(1);
            }
            // An image cannot be shown; its alternative text is, marked as
            // what it stands for.
            Event::Start(Tag::Image { .. }) => projection.push_in_scope("[imagem: "),
            Event::End(TagEnd::Image) => projection.push_in_scope("]"),
            Event::Start(Tag::Emphasis) => projection.emphasis_depth += 1,
            Event::End(TagEnd::Emphasis) => {
                projection.emphasis_depth = projection.emphasis_depth.saturating_sub(1);
            }
            Event::Start(Tag::Link { .. }) => projection.link_depth += 1,
            Event::End(TagEnd::Link) => {
                projection.link_depth = projection.link_depth.saturating_sub(1);
            }
            Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => {
                projection.push_in_scope(&text);
            }
            Event::Code(text) => {
                if projection.table.is_some() {
                    projection.push_in_scope(&text);
                } else {
                    projection.code_depth += 1;
                    projection.push_text(&text);
                    projection.code_depth = projection.code_depth.saturating_sub(1);
                }
            }
            Event::SoftBreak => projection.push_in_scope(" "),
            Event::HardBreak => {
                if projection.table.is_some() {
                    projection.push_in_scope(" ");
                } else {
                    projection.finish_line(true);
                    projection.continue_item();
                }
            }
            Event::Rule => {
                projection.just_ended_heading = false;
                projection.gap_before_block();
                projection.lines.push(LogicalLine {
                    kind: LineKind::Rule,
                    in_list: !projection.list_stack.is_empty(),
                    ..LogicalLine::default()
                });
            }
            Event::TaskListMarker(checked) => projection.current.push(
                if checked { "[✓] " } else { "[ ] " },
                Tone::Quote,
                Modifier::empty(),
            ),
            Event::InlineMath(text) | Event::DisplayMath(text) => projection.push_in_scope(&text),
            Event::Start(_) | Event::End(_) | Event::FootnoteReference(_) => {}
        }
    }
    projection.finish_line(false);
    projection.lines
}

fn effective_line_width(kind: LineKind, width: usize) -> usize {
    let rail = kind.rail_width();
    let content = if rail == 0 {
        width
    } else {
        width.saturating_sub(rail).max(1)
    };
    if matches!(kind, LineKind::Text | LineKind::Quote) {
        content
            .min(usize::from(crate::render::PROSE_MAX_WIDTH))
            .max(1)
    } else {
        content
    }
}

fn wrapped_line_count(line: &LogicalLine, width: usize) -> usize {
    if is_horizontal_rule(line) {
        return 1;
    }
    let width = effective_line_width(line.kind, width);
    let widths = RowWidth::of(line, width);
    let count = if line.kind.is_code() {
        count_hard_wrapped(&line.pieces, widths)
    } else {
        count_prose_lines(&line.pieces, widths)
    };
    #[cfg(test)]
    {
        let reference = wrap_pieces(line, width).len();
        assert_eq!(
            count, reference,
            "wrapped_line_count mismatch: count={count} reference={reference}, width={width}"
        );
    }
    count
}

struct WrapToken<T> {
    items: Vec<T>,
    width: usize,
    whitespace: bool,
}

enum WrapStep<'a, T> {
    NewRow,
    Token(&'a [T]),
}

fn tokenize_pieces<T>(
    pieces: &[Piece],
    width: usize,
    mut push: impl FnMut(&mut Vec<T>, &str, usize, &Piece),
) -> Vec<WrapToken<T>> {
    let mut tokens: Vec<WrapToken<T>> = Vec::new();
    for piece in pieces {
        for grapheme in piece.text.graphemes(true) {
            let (display, cells) = normalized_grapheme(grapheme, width);
            let whitespace = display.chars().all(char::is_whitespace);
            if tokens
                .last()
                .is_none_or(|token| token.whitespace != whitespace)
            {
                tokens.push(WrapToken {
                    items: Vec::new(),
                    width: 0,
                    whitespace,
                });
            }
            let token = tokens.last_mut().expect("token was inserted");
            push(&mut token.items, display, cells, piece);
            token.width = token.width.saturating_add(cells);
        }
    }
    tokens
}

fn layout_prose_tokens<T>(
    tokens: &[WrapToken<T>],
    widths: RowWidth,
    mut emit: impl FnMut(WrapStep<'_, T>, &mut usize, &mut usize),
) {
    let mut row_index = 0usize;
    let mut used = 0usize;
    let mut row_has_word = false;
    let mut pending_space: Option<&WrapToken<T>> = None;

    for token in tokens {
        if token.whitespace {
            if used == 0 && row_index == 0 && !row_has_word {
                emit(WrapStep::Token(&token.items), &mut row_index, &mut used);
            } else {
                pending_space = Some(token);
            }
            continue;
        }

        let pending_width = pending_space.map_or(0, |space| space.width);
        if row_has_word
            && used
                .saturating_add(pending_width)
                .saturating_add(token.width)
                > widths.at(row_index)
        {
            emit(WrapStep::NewRow, &mut row_index, &mut used);
            pending_space = None;
        }

        if let Some(space) = pending_space.take() {
            emit(WrapStep::Token(&space.items), &mut row_index, &mut used);
        }
        emit(WrapStep::Token(&token.items), &mut row_index, &mut used);
        row_has_word = true;
    }
}

fn count_hard_wrapped(pieces: &[Piece], widths: RowWidth) -> usize {
    let mut rows = 1usize;
    let mut used = 0usize;
    for piece in pieces {
        for grapheme in piece.text.graphemes(true) {
            let width = widths.at(rows - 1);
            let (_, cells) = normalized_grapheme(grapheme, width);
            if starts_new_row(used, cells, width) {
                rows += 1;
                used = 0;
            }
            used = used.saturating_add(cells);
        }
    }
    rows
}

fn count_prose_lines(pieces: &[Piece], widths: RowWidth) -> usize {
    #[derive(Clone, Copy)]
    struct TokenSpan {
        start_piece: usize,
        start_byte: usize,
        end_piece: usize,
        end_byte: usize,
        width: usize,
        whitespace: bool,
    }

    let emit_span = |span: TokenSpan, rows: &mut usize, used: &mut usize, narrowest: usize| {
        for piece_idx in span.start_piece..=span.end_piece {
            let text = pieces[piece_idx].text.as_str();
            let lo = if piece_idx == span.start_piece {
                span.start_byte
            } else {
                0
            };
            let hi = if piece_idx == span.end_piece {
                span.end_byte
            } else {
                text.len()
            };
            if lo >= hi {
                continue;
            }
            for grapheme in text[lo..hi].graphemes(true) {
                let (_, cell_width) = normalized_grapheme(grapheme, narrowest);
                if starts_new_row(*used, cell_width, widths.at(*rows - 1)) {
                    *rows += 1;
                    *used = 0;
                }
                *used = used.saturating_add(cell_width);
            }
        }
    };

    // Tokens are measured at the narrowest row: a grapheme wider than any
    // row is replaced the same way `wrap_pieces` replaces it.
    let narrowest = widths.first.min(widths.rest);
    let mut rows = 1usize;
    let mut used = 0usize;
    let mut row_has_word = false;
    let mut pending_space: Option<TokenSpan> = None;
    let mut current: Option<TokenSpan> = None;
    let mut saw_any = false;

    let flush_token = |token: TokenSpan,
                       rows: &mut usize,
                       used: &mut usize,
                       row_has_word: &mut bool,
                       pending_space: &mut Option<TokenSpan>| {
        if token.whitespace {
            if *used == 0 && *rows == 1 && !*row_has_word {
                emit_span(token, rows, used, narrowest);
            } else {
                *pending_space = Some(token);
            }
            return;
        }
        let pending_width = pending_space.map_or(0, |space| space.width);
        if *row_has_word
            && used
                .saturating_add(pending_width)
                .saturating_add(token.width)
                > widths.at(*rows - 1)
        {
            *rows += 1;
            *used = 0;
            *pending_space = None;
        }
        if let Some(space) = pending_space.take() {
            emit_span(space, rows, used, narrowest);
        }
        emit_span(token, rows, used, narrowest);
        *row_has_word = true;
    };

    for (piece_idx, piece) in pieces.iter().enumerate() {
        for (byte_offset, grapheme) in piece.text.grapheme_indices(true) {
            saw_any = true;
            let (display, cells) = normalized_grapheme(grapheme, narrowest);
            let whitespace = display.chars().all(char::is_whitespace);
            let end_byte = byte_offset + grapheme.len();
            match current.as_mut() {
                Some(token) if token.whitespace == whitespace => {
                    token.end_piece = piece_idx;
                    token.end_byte = end_byte;
                    token.width = token.width.saturating_add(cells);
                }
                Some(_) => {
                    let done = current.take().expect("current token");
                    flush_token(
                        done,
                        &mut rows,
                        &mut used,
                        &mut row_has_word,
                        &mut pending_space,
                    );
                    current = Some(TokenSpan {
                        start_piece: piece_idx,
                        start_byte: byte_offset,
                        end_piece: piece_idx,
                        end_byte,
                        width: cells,
                        whitespace,
                    });
                }
                None => {
                    current = Some(TokenSpan {
                        start_piece: piece_idx,
                        start_byte: byte_offset,
                        end_piece: piece_idx,
                        end_byte,
                        width: cells,
                        whitespace,
                    });
                }
            }
        }
    }
    if !saw_any {
        return 1;
    }
    if let Some(done) = current.take() {
        flush_token(
            done,
            &mut rows,
            &mut used,
            &mut row_has_word,
            &mut pending_space,
        );
    }
    rows
}

fn wrap(logical: &[LogicalLine], width: usize, styles: MarkdownStyles) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for line in logical {
        if is_horizontal_rule(line) {
            lines.push(Line::from(Span::styled(
                RULE_GLYPH.repeat(width.max(1)),
                styles.quote,
            )));
            continue;
        }
        let kind = line.kind;
        let content_width = effective_line_width(kind, width);
        for (index, row) in wrap_pieces(line, content_width).into_iter().enumerate() {
            let mut spans = Vec::new();
            if kind == LineKind::Quote {
                spans.push(Span::styled(QUOTE_RAIL, styles.quote));
            }
            let lead = if index == 0 { line.indent } else { line.hang };
            // Code puts its lead before the rail, outside its surface.
            if lead > 0 && !kind.is_code() {
                spans.push(Span::styled(" ".repeat(lead), styles.text));
            }
            for piece in row {
                let style = style_for(piece.tone, piece.modifiers, styles);
                push_span(&mut spans, &piece.text, style);
            }
            lines.push(decorate_code_row(spans, kind, width, lead, styles));
        }
    }
    if lines.is_empty() {
        lines.push(Line::default());
    }
    lines
}

fn wrap_pieces(line: &LogicalLine, width: usize) -> Vec<Vec<Piece>> {
    let widths = RowWidth::of(line, width);
    if line.kind.is_code() {
        return hard_wrap_pieces(&line.pieces, widths);
    }
    let tokens = tokenize_pieces(
        &line.pieces,
        widths.first.min(widths.rest),
        |items, display, _, piece| push_piece(items, display, piece.tone, piece.modifiers),
    );
    if tokens.is_empty() {
        return vec![Vec::new()];
    }
    let mut rows = Vec::new();
    let mut row = Vec::new();
    layout_prose_tokens(&tokens, widths, |step, row_index, used| match step {
        WrapStep::NewRow => {
            rows.push(std::mem::take(&mut row));
            *row_index = rows.len();
            *used = 0;
        }
        WrapStep::Token(items) => {
            append_hard_wrapped(items, widths, &mut rows, &mut row, used);
            *row_index = rows.len();
        }
    });
    rows.push(row);
    rows
}

fn hard_wrap_pieces(pieces: &[Piece], widths: RowWidth) -> Vec<Vec<Piece>> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut used = 0usize;
    append_hard_wrapped(pieces, widths, &mut rows, &mut row, &mut used);
    rows.push(row);
    rows
}

fn append_hard_wrapped(
    pieces: &[Piece],
    widths: RowWidth,
    rows: &mut Vec<Vec<Piece>>,
    row: &mut Vec<Piece>,
    used: &mut usize,
) {
    for piece in pieces {
        for grapheme in piece.text.graphemes(true) {
            let width = widths.at(rows.len());
            let (display, cells) = normalized_grapheme(grapheme, width);
            if starts_new_row(*used, cells, width) {
                rows.push(std::mem::take(row));
                *used = 0;
            }
            push_piece(row, display, piece.tone, piece.modifiers);
            *used = used.saturating_add(cells);
        }
    }
}

fn push_piece(pieces: &mut Vec<Piece>, text: &str, tone: Tone, modifiers: Modifier) {
    if let Some(last) = pieces.last_mut() {
        if std::mem::discriminant(&last.tone) == std::mem::discriminant(&tone)
            && last.modifiers == modifiers
        {
            last.text.push_str(text);
            return;
        }
    }
    pieces.push(Piece {
        text: text.to_owned(),
        tone,
        modifiers,
    });
}

fn is_horizontal_rule(line: &LogicalLine) -> bool {
    line.kind == LineKind::Rule
}

pub(crate) fn normalized_grapheme(grapheme: &str, width: usize) -> (&str, usize) {
    let cells = grapheme.width();
    if cells > width {
        ("�", 1)
    } else {
        (grapheme, cells)
    }
}

fn starts_new_row(used: usize, cells: usize, width: usize) -> bool {
    used > 0 && used.saturating_add(cells) > width
}

fn push_span(spans: &mut Vec<Span<'static>>, text: &str, style: Style) {
    if let Some(last) = spans.last_mut() {
        if last.style == style {
            last.content.to_mut().push_str(text);
            return;
        }
    }
    spans.push(Span::styled(text.to_owned(), style));
}

fn style_for(tone: Tone, modifiers: Modifier, styles: MarkdownStyles) -> Style {
    let style = match tone {
        Tone::Text => styles.text,
        Tone::H1 => styles.h1,
        Tone::H2 => styles.h2,
        Tone::H3 => styles.h3,
        Tone::Link => styles.link,
        Tone::Code => styles.code,
        Tone::CodeBlock => styles.code_block,
        Tone::CodeLabel => styles.code_label,
        Tone::Quote => styles.quote,
    };
    style.add_modifier(modifiers)
}

fn classify_diff_line(line: &LogicalLine) -> LineKind {
    let mut chars = line.pieces.iter().flat_map(|piece| piece.text.chars());
    let c0 = chars.next();
    let c1 = chars.next();
    let c2 = chars.next();
    let c3 = chars.next();
    match (c0, c1, c2, c3) {
        (Some('+'), Some('+'), Some('+'), Some(' '))
        | (Some('-'), Some('-'), Some('-'), Some(' '))
        | (Some('@'), _, _, _) => LineKind::DiffHeader,
        (Some('+'), _, _, _) => LineKind::DiffAdd,
        (Some('-'), _, _, _) => LineKind::DiffRemove,
        _ => LineKind::DiffContext,
    }
}

fn decorate_code_row(
    mut spans: Vec<Span<'static>>,
    kind: LineKind,
    width: usize,
    lead: usize,
    styles: MarkdownStyles,
) -> Line<'static> {
    if !kind.is_code() {
        return Line::from(spans);
    }
    let background = match kind {
        LineKind::DiffAdd => styles.diff_add_bg,
        LineKind::DiffRemove => styles.diff_remove_bg,
        LineKind::Code | LineKind::CodeLabel | LineKind::DiffHeader | LineKind::DiffContext => {
            styles.code_block
        }
        LineKind::Text | LineKind::Quote | LineKind::Rule => Style::default(),
    };
    for span in &mut spans {
        span.style = if kind == LineKind::CodeLabel {
            // The tag keeps the rail's quiet color on the block's surface.
            styles.code_label.patch(Style {
                bg: background.bg,
                ..Style::default()
            })
        } else {
            span.style.patch(background)
        };
    }
    if matches!(kind, LineKind::DiffAdd | LineKind::DiffRemove) {
        style_diff_marker(
            &mut spans,
            if kind == LineKind::DiffAdd {
                styles.diff_add.patch(background)
            } else {
                styles.diff_remove.patch(background)
            },
        );
    }
    let used = spans
        .iter()
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
        .sum::<usize>();
    let mut decorated = Vec::with_capacity(spans.len() + 3);
    if lead > 0 {
        decorated.push(Span::styled(" ".repeat(lead), styles.text));
    }
    if styles.show_code_rail {
        decorated.push(Span::styled("│ ", styles.code_rail.patch(background)));
    } else {
        // Pure spaces on the code surface keep native copy/paste and tmux selection
        // free of decorative rail glyphs while keeping the two-cell left gutter.
        decorated.push(Span::styled("  ", background));
    }
    decorated.extend(spans);
    decorated.push(Span::styled(
        " ".repeat(width.saturating_sub(lead + 2).saturating_sub(used)),
        background,
    ));
    Line::from(decorated)
}

fn style_diff_marker(spans: &mut Vec<Span<'static>>, marker_style: Style) {
    let Some(first) = spans.first_mut() else {
        return;
    };
    let Some(marker) = first.content.chars().next() else {
        return;
    };
    if !matches!(marker, '+' | '-') {
        return;
    }
    let remainder = first.content[marker.len_utf8()..].to_owned();
    let remainder_style = first.style;
    first.content = marker.to_string().into();
    first.style = marker_style;
    if !remainder.is_empty() {
        spans.insert(1, Span::styled(remainder, remainder_style));
    }
}

fn is_safe_ascii(source: &str) -> bool {
    source
        .bytes()
        .all(|byte| byte == b'\n' || (b' '..=b'~').contains(&byte))
}

pub(crate) fn sanitize_terminal_text_cow(source: &str) -> std::borrow::Cow<'_, str> {
    if is_safe_ascii(source) {
        return std::borrow::Cow::Borrowed(source);
    }
    std::borrow::Cow::Owned(sanitize_terminal_text(source))
}

pub(crate) fn sanitize_terminal_text(source: &str) -> String {
    sanitize_terminal_text_with_offsets(source, &[]).0
}

/// Sanitizes terminal text while translating raw UTF-8 byte boundaries into
/// offsets in the visible projection. Offsets need not be sorted and are
/// clamped to the source length. The parser is shared with
/// [`sanitize_terminal_text`], so control stripping and tab expansion cannot
/// diverge between the composer and the rest of the TUI.
pub(crate) fn sanitize_terminal_text_with_offsets(
    source: &str,
    offsets: &[usize],
) -> (String, Vec<usize>) {
    if is_safe_ascii(source) {
        return (
            source.to_owned(),
            offsets
                .iter()
                .map(|offset| (*offset).min(source.len()))
                .collect(),
        );
    }

    #[derive(Clone, Copy)]
    enum State {
        Ground,
        Escape,
        Csi,
        Osc,
        OscEscape,
    }

    let mut state = State::Ground;
    let mut stripped = String::with_capacity(source.len());
    let mut has_tab = false;
    let mut stripped_offsets = vec![0; offsets.len()];
    let ordered_offsets = offset_order(offsets);
    let mut next_offset = 0usize;
    for (byte, character) in source.char_indices() {
        while next_offset < ordered_offsets.len()
            && offsets[ordered_offsets[next_offset]].min(source.len()) <= byte
        {
            stripped_offsets[ordered_offsets[next_offset]] = stripped.len();
            next_offset += 1;
        }
        state = match state {
            State::Ground => match character {
                '\u{1b}' => State::Escape,
                '\u{9b}' => State::Csi,
                '\u{9d}' => State::Osc,
                '\n' => {
                    stripped.push(character);
                    State::Ground
                }
                '\t' => {
                    stripped.push(character);
                    has_tab = true;
                    State::Ground
                }
                _ if character.is_control() => State::Ground,
                _ => {
                    stripped.push(character);
                    State::Ground
                }
            },
            State::Escape => match character {
                '[' => State::Csi,
                ']' => State::Osc,
                _ => State::Ground,
            },
            State::Csi => {
                if ('@'..='~').contains(&character) {
                    State::Ground
                } else {
                    State::Csi
                }
            }
            State::Osc => match character {
                '\u{7}' | '\u{9c}' => State::Ground,
                '\u{1b}' => State::OscEscape,
                _ => State::Osc,
            },
            State::OscEscape => {
                if character == '\\' {
                    State::Ground
                } else {
                    State::Osc
                }
            }
        };
    }

    while next_offset < ordered_offsets.len() {
        stripped_offsets[ordered_offsets[next_offset]] = stripped.len();
        next_offset += 1;
    }

    if !has_tab {
        return (stripped, stripped_offsets);
    }

    let mut safe = String::with_capacity(stripped.len());
    let mut column = 0usize;
    let mut safe_offsets = vec![0; stripped_offsets.len()];
    let ordered_offsets = offset_order(&stripped_offsets);
    let mut next_offset = 0usize;
    for (byte, grapheme) in stripped.grapheme_indices(true) {
        while next_offset < ordered_offsets.len()
            && stripped_offsets[ordered_offsets[next_offset]] <= byte
        {
            safe_offsets[ordered_offsets[next_offset]] = safe.len();
            next_offset += 1;
        }
        match grapheme {
            "\n" => {
                safe.push('\n');
                column = 0;
            }
            "\t" => {
                let spaces = 4 - column % 4;
                safe.extend(std::iter::repeat_n(' ', spaces));
                column += spaces;
            }
            _ => {
                safe.push_str(grapheme);
                column += grapheme.width();
            }
        }
    }

    while next_offset < ordered_offsets.len() {
        safe_offsets[ordered_offsets[next_offset]] = safe.len();
        next_offset += 1;
    }
    (safe, safe_offsets)
}

fn offset_order(offsets: &[usize]) -> Vec<usize> {
    let mut order = (0..offsets.len()).collect::<Vec<_>>();
    order.sort_unstable_by_key(|index| offsets[*index]);
    order
}

#[cfg(test)]
mod tests {
    use ratatui::style::Style;
    use ratatui::text::Line;

    use super::{
        markdown_row_count, plain_row_count, prose_row_count, render_markdown, render_plain,
        render_prose, sanitize_terminal_text, sanitize_terminal_text_with_offsets, MarkdownStyles,
    };
    use unicode_width::UnicodeWidthStr;

    const STREAMED_SAMPLE: &str = "# Title\n\nFirst paragraph with `code` and **bold**.\n\n- item one\n- item two\n\n  continued item\n\n```rust\nfn main() {\n\n    println!(\"hi\");\n}\n```\n\n> quoted\n> more\n\nSecond paragraph.\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n1. one\n2. two\n\nÚltimo parágrafo acentuado.\n\n~~~\nplain\n\nfence\n~~~\n\n---\n- after a rule\n\n**Label**\n- under its label\n\n1. Run:\n   ```bash\n   cargo test\n   ```\n2. Then check.\n\n- loose a\n\n- loose b\n\n- loose c\n\n- item\n\n  ```rust\n  code\n  ```\n\n- a\n\n  ---\n\n- b\n\n- c\n\n  # heading\n\n- d\n\nPara\n\n  ```rust\n  code\n  ```\n\n  ```diff\n  +added\n  -removed\n  ```\n\n ```rust\n one\n ```\n\n   ~~~\n   three\n   ~~~\n\n  ```rust\n\tcode\n  ```\n\n   ```rust\n \tcode\n   ```\n\n  ```rust\n  \tcode\n  ```\n\n  ```rust\n  code\tmore\n  ```\n\n  ```diff\n\t+added\n  ```\n\nTail text";

    #[test]
    fn stable_prefix_ends_at_a_blank_line_before_a_root_block_outside_fences() {
        use super::stable_prefix_len;
        assert_eq!(stable_prefix_len(""), 0);
        assert_eq!(stable_prefix_len("para\n\n"), 0);
        assert_eq!(stable_prefix_len("para\n\nnext"), 6);
        assert_eq!(stable_prefix_len("para\n\n# head"), 6);
        assert_eq!(stable_prefix_len("para\n\n```\ncode"), 6);
        // Blank-line-separated unordered top-level list items advance once the
        // list is already open with the same bullet marker.
        assert_eq!(stable_prefix_len("- a\n\n- b"), 5);
        assert_eq!(stable_prefix_len("- a\n\n- b\n\n- c"), 10);
        assert_eq!(stable_prefix_len("* a\n\n* b"), 5);
        assert_eq!(stable_prefix_len("- a\n\n* b"), 0);
        assert_eq!(stable_prefix_len("- a\n\n- - -"), 0);
        // Indented fences or continuations inside a list item do not split at root.
        assert_eq!(stable_prefix_len("- item\n\n  ```rust\n  code\n  ```"), 0);
        assert_eq!(
            stable_prefix_len("1. item\n\n   ```rust\n   code\n   ```"),
            0
        );
        // A list item's continuation, a quote, a table row or a marker after
        // prose do not open a block on their own.
        assert_eq!(stable_prefix_len("- a\n\n  b"), 0);
        assert_eq!(stable_prefix_len("para\n\n> q"), 0);
        assert_eq!(stable_prefix_len("para\n\n| a |"), 0);
        assert_eq!(stable_prefix_len("para\n\n- b"), 0);
        assert_eq!(stable_prefix_len("para\n\n2. b"), 0);
        // Blank lines inside a fence are not boundaries; its close is.
        assert_eq!(stable_prefix_len("```\na\n\nb\n```\n\nafter"), 14);
        assert_eq!(stable_prefix_len("  ```\na\n\nb\n  ```\n\nafter"), 18);
        assert_eq!(stable_prefix_len("```\na\n\nb"), 0);
        assert_eq!(stable_prefix_len("a\n\nb\n\nc"), 6);
    }

    #[test]
    fn indented_blocks_inside_list_items_stream_identically_to_whole_projection() {
        use super::{append_projection, project_markdown, render_projected, stable_prefix_len};
        let sample = "- item\n\n  ```rust\n  code\n  ```\n\n- a\n\n  ---\n\n- b\n\n- c\n\n  # heading\n\n- d\n\n- e\n\n  > quote\n\n- f\n\n- g\n\n  | h |\n  |---|\n  | 1 |\n\n- h";
        let width = 40;
        for end in (0..=sample.len()).filter(|end| sample.is_char_boundary(*end)) {
            let text = &sample[..end];
            let split = stable_prefix_len(text);
            let mut split_projection = project_markdown(&text[..split], width);
            append_projection(
                &mut split_projection,
                project_markdown(&text[split..], width),
            );
            assert_eq!(
                render_projected(&split_projection, width, styles()),
                render_projected(&project_markdown(text, width), width, styles()),
                "prefix of {end} bytes split at {split}"
            );
        }
    }

    #[test]
    fn a_streamed_body_projects_like_the_whole_at_every_length() {
        use super::{append_projection, project_markdown, render_projected, stable_prefix_len};
        let width = 24;
        for end in (0..=STREAMED_SAMPLE.len()).filter(|end| STREAMED_SAMPLE.is_char_boundary(*end))
        {
            let text = &STREAMED_SAMPLE[..end];
            let split = stable_prefix_len(text);
            let mut split_projection = project_markdown(&text[..split], width);
            append_projection(
                &mut split_projection,
                project_markdown(&text[split..], width),
            );
            // A block just opened and still empty (a bare fence line) leaves
            // the whole projection a trailing gap the split one has not; the
            // next bytes settle it either way.
            let settled = |mut lines: Vec<Line<'static>>| {
                while lines.last().is_some_and(|line| line.spans.is_empty()) {
                    lines.pop();
                }
                lines
            };
            assert_eq!(
                settled(render_projected(&split_projection, width, styles())),
                settled(render_projected(
                    &project_markdown(text, width),
                    width,
                    styles()
                )),
                "prefix of {end} bytes split at {split}"
            );
        }
    }

    fn line_text(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    fn styles() -> MarkdownStyles {
        MarkdownStyles {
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
        }
    }

    #[test]
    fn osc_clipboard_payload_is_removed() {
        assert_eq!(
            sanitize_terminal_text("safe\u{1b}]52;c2VjcmV0\u{7}tail"),
            "safetail"
        );
    }

    #[test]
    fn csi_style_sequence_is_removed() {
        assert_eq!(sanitize_terminal_text("a\u{1b}[31mred\u{1b}[0mz"), "aredz");
    }

    #[test]
    fn greedy_wrap_and_measure_agree_at_wide_boundary() {
        let rendered = render_markdown("abc界abc", 4, styles());
        assert_eq!(markdown_row_count("abc界abc", 4), rendered.len());
    }

    #[test]
    fn prose_wraps_at_a_word_boundary_without_leading_space() {
        let rendered = render_markdown("alpha beta gamma", 10, styles());
        let lines = rendered.iter().map(line_text).collect::<Vec<_>>();
        assert_eq!(lines, ["alpha beta", "gamma"]);
        assert_eq!(markdown_row_count("alpha beta gamma", 10), lines.len());
    }

    #[test]
    fn soft_breaks_join_prose_and_wrap_at_the_viewport_width() {
        let source = "alpha\nbeta gamma";
        for (width, expected) in [
            (40, vec!["alpha beta gamma"]),
            (10, vec!["alpha beta", "gamma"]),
        ] {
            let rendered = render_markdown(source, width, styles());
            assert_eq!(rendered.iter().map(line_text).collect::<Vec<_>>(), expected);
            assert_eq!(markdown_row_count(source, width), rendered.len());
        }
    }

    #[test]
    fn explicit_breaks_and_paragraph_boundaries_remain_distinct() {
        for (source, expected) in [
            ("alpha  \nbeta", vec!["alpha", "beta"]),
            ("alpha\\\nbeta", vec!["alpha", "beta"]),
            ("alpha\n\nbeta", vec!["alpha", "", "beta"]),
        ] {
            let rendered = render_markdown(source, 40, styles());
            assert_eq!(rendered.iter().map(line_text).collect::<Vec<_>>(), expected);
            assert_eq!(markdown_row_count(source, 40), rendered.len());
        }
    }

    #[test]
    fn code_line_breaks_and_indentation_survive_prose_soft_breaks() {
        let source = "before\ncode\n\n```rust\nfn main() {\n    run();\n}\n```";
        let rendered = render_markdown(source, 40, styles());
        let lines = rendered.iter().map(line_text).collect::<Vec<_>>();
        assert_eq!(lines[0], "before code");
        let first = lines
            .iter()
            .position(|line| line.contains("fn main() {"))
            .unwrap();
        assert_eq!(lines[first].trim_end(), "  fn main() {");
        assert_eq!(lines[first + 1].trim_end(), "      run();");
        assert_eq!(lines[first + 2].trim_end(), "  }");
        assert_eq!(markdown_row_count(source, 40), rendered.len());
    }

    #[test]
    fn long_unbreakable_token_still_hard_wraps() {
        let rendered = render_markdown("abcdefghijkl", 5, styles());
        let lines = rendered.iter().map(line_text).collect::<Vec<_>>();
        assert_eq!(lines, ["abcde", "fghij", "kl"]);
        assert_eq!(markdown_row_count("abcdefghijkl", 5), lines.len());
    }

    #[test]
    fn glyph_wider_than_viewport_degrades_without_overrun() {
        let rendered = render_markdown("界", 1, styles());
        assert!(rendered.iter().all(|line| line.width() <= 1));
    }

    #[test]
    fn marker_only_heading_does_not_restore_source_markers() {
        let rendered = render_markdown("###", 20, styles());
        assert!(rendered.iter().all(|line| !line_text(line).contains('#')));
    }

    #[test]
    fn loose_list_paragraphs_keep_a_line_boundary() {
        let rendered = render_markdown("- first\n\n  second", 40, styles());
        let text = rendered
            .iter()
            .map(line_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!text.contains("firstsecond"));
        assert!(rendered.len() >= 2);
    }

    #[test]
    fn root_blocks_insert_a_blank_gap() {
        let rendered = render_markdown("# Title\n\nBody paragraph.", 40, styles());
        let lines = rendered.iter().map(line_text).collect::<Vec<_>>();
        let title = lines.iter().position(|line| line.contains("Title"));
        let body = lines.iter().position(|line| line.contains("Body"));
        assert_eq!(title, Some(0));
        assert_eq!(body, Some(1));
        assert_eq!(markdown_row_count("# Title\n\nBody paragraph.", 40), 2);
        // Non-heading blocks keep their blank gap.
        let paras = render_markdown("First.\n\nSecond.", 40, styles());
        let plines = paras.iter().map(line_text).collect::<Vec<_>>();
        assert!(plines[1].trim().is_empty());
        assert_eq!(markdown_row_count("First.\n\nSecond.", 40), 3);
    }

    /// Rendered rows without trailing padding, after checking that the
    /// measured height matches them and no row overflows.
    fn rendered_rows(source: &str, width: u16) -> Vec<String> {
        let rendered = render_markdown(source, width, styles());
        assert_eq!(
            markdown_row_count(source, width),
            rendered.len(),
            "{source:?}"
        );
        assert!(rendered.iter().all(|line| line.width() <= width as usize));
        rendered
            .iter()
            .map(|line| line_text(line).trim_end().to_owned())
            .collect()
    }

    #[test]
    fn code_in_a_list_item_starts_its_own_row_under_the_item_text() {
        assert_eq!(
            rendered_rows(
                "1. Rode:\n   ```bash\n   cargo test\n   ```\n2. Depois confira.",
                40
            ),
            ["1. Rode:", "     cargo test", "2. Depois confira."]
        );
        // The code of an outer item hangs under that item, not under the
        // nested list that closed before it.
        assert_eq!(
            rendered_rows("- a\n  - b\n\n  ```\n  x\n  ```", 40),
            ["• a", "  • b", "    x"]
        );
        // An item that opens with code keeps its marker on a row of its own.
        assert_eq!(rendered_rows("- ```\n  x\n  ```", 40), ["•", "    x"]);
        // A long code row wraps under the item, inside the width.
        assert_eq!(
            rendered_rows("- a\n  ```\n  0123456789\n  ```", 10),
            ["• a", "    012345", "    6789"]
        );
    }

    #[test]
    fn a_rule_or_a_trailing_blank_code_row_keeps_the_gap_before_the_next_block() {
        assert_eq!(
            rendered_rows("texto\n\n---\n- item", 12),
            ["texto", "", "┄".repeat(12).as_str(), "", "• item"]
        );
        assert_eq!(
            rendered_rows("```\nx\n\n```\ntexto", 12),
            ["  x", "", "", "texto"]
        );
    }

    #[test]
    fn a_list_with_no_blank_line_after_its_label_reads_under_it() {
        assert_eq!(
            rendered_rows(
                "**O que mudou**\n- a\n- b\n\nVerificação:\n\n- c\n\nTexto\n1. d",
                40
            ),
            [
                "O que mudou",
                "• a",
                "• b",
                "",
                "Verificação:",
                "",
                "• c",
                "",
                "Texto",
                "1. d"
            ]
        );
        // A label that wraps over source lines is still one paragraph.
        assert_eq!(
            rendered_rows("Antes de\ncomeçar:\n  - a", 40),
            ["Antes de começar:", "• a"]
        );
        // A heading attaches directly to the list that immediately follows it.
        assert_eq!(rendered_rows("## Seção\n- a", 40), ["Seção", "• a"]);
        assert_eq!(rendered_rows("## Código\n```\nx\n```", 40), ["Código", "  x"]);
        assert_eq!(rendered_rows("## Citação\n> nota", 40), ["Citação", "┆ nota"]);
        assert_eq!(
            rendered_rows("## Tabela\n| a | b |\n| - | - |\n| 1 | 2 |", 40),
            ["Tabela", "a  b", "─  ─", "1  2"]
        );
        // Ansi16/None code blocks keep the solid rail fallback.
        let mut rail_styles = styles();
        rail_styles.show_code_rail = true;
        assert_eq!(
            render_markdown("```\nx\n```", 40, rail_styles)
                .iter()
                .map(|line| line_text(line).trim_end().to_owned())
                .collect::<Vec<_>>(),
            ["│ x"]
        );
        // A paragraph that is not the block right before the list is not one.
        assert_eq!(
            rendered_rows("Texto\n\n```\nx\n```\n- a", 40),
            ["Texto", "", "  x", "", "• a"]
        );
    }

    #[test]
    fn gfm_table_aligns_columns_without_pipe_markers() {
        let markdown = "| Pasta | Tamanho |\n| --- | --- |\n| target | 55 GB |\n| .git | 80 MB |";
        let rendered = render_markdown(markdown, 40, styles());
        let lines = rendered.iter().map(line_text).collect::<Vec<_>>();
        let joined = lines.join("\n");
        assert!(!joined.contains('|'), "{joined}");
        let header = lines
            .iter()
            .find(|line| line.contains("Pasta"))
            .expect("header");
        let row = lines
            .iter()
            .find(|line| line.contains("target"))
            .expect("body");
        assert_eq!(header.find("Pasta"), row.find("target"));
        assert_eq!(header.find("Tamanho"), row.find("55 GB"));
        assert_eq!(markdown_row_count(markdown, 40), rendered.len());
    }

    #[test]
    fn narrow_table_fallback_keeps_cell_tails_and_row_count() {
        let markdown = "| Field | Value |\n| --- | --- |\n| alpha | first value with tail-alpha |\n| beta | second value with tail-beta |";
        let rendered = render_markdown(markdown, 18, styles());
        let lines = rendered.iter().map(line_text).collect::<Vec<_>>();
        let joined = lines.join("\n");
        assert!(joined.contains("Field: alpha"), "{joined}");
        assert!(joined.contains("Field: beta"), "{joined}");
        assert!(joined.contains("tail-alpha"), "{joined}");
        assert!(joined.contains("tail-beta"), "{joined}");
        assert!(rendered.iter().all(|line| line.width() <= 18));
        assert_eq!(markdown_row_count(markdown, 18), rendered.len());
    }

    #[test]
    fn tabs_expand_before_materialization() {
        let rendered = render_markdown("`a\tb`", 20, styles());
        assert!(rendered.iter().all(|line| !line_text(line).contains('\t')));
    }

    #[test]
    fn prose_wraps_at_word_boundaries_and_shares_its_measure() {
        let source = "O cache atual conta entradas, não bytes. Preciso ver quem chama insert";
        let rows = render_prose(source, 30);
        assert_eq!(
            rows,
            [
                "O cache atual conta entradas,",
                "não bytes. Preciso ver quem",
                "chama insert",
            ]
        );
        let mixed = "palavra-muito-longa-sem-espaco curto 界界 👨‍👩‍👧‍👦 fim\n\nsegunda  linha";
        for width in 1..=24u16 {
            for text in [source, mixed] {
                let rows = render_prose(text, width);
                assert_eq!(rows.len(), prose_row_count(text, width), "width {width}");
                assert!(
                    rows.iter().all(|row| row.width() <= usize::from(width)),
                    "width {width}: {rows:?}"
                );
                // Only the dropped break spaces are lost; content order stays.
                // Width 1 replaces wide graphemes by design.
                if width >= 2 {
                    let kept: String = rows.concat().split_whitespace().collect();
                    let expected: String =
                        sanitize_terminal_text(text).split_whitespace().collect();
                    assert_eq!(kept, expected, "width {width}");
                }
            }
        }
    }

    #[test]
    fn plain_wrap_and_measure_share_physical_rows() {
        let source = "ab界c👨‍👩‍👧‍👦def\nsecond";
        for width in 1..=8 {
            assert_eq!(
                render_plain(source, width).len(),
                plain_row_count(source, width)
            );
        }
    }

    #[test]
    fn tab_stop_uses_displayed_grapheme_width() {
        let family = "👨‍👩‍👧‍👦";
        assert_eq!(unicode_width::UnicodeWidthStr::width(family), 2);
        assert_eq!(
            sanitize_terminal_text(&format!("{family}\tX")),
            format!("{family}  X")
        );
    }

    #[test]
    fn c1_string_terminator_ends_osc() {
        assert_eq!(
            sanitize_terminal_text("safe\u{9d}52;secret\u{9c}tail"),
            "safetail"
        );
    }

    #[test]
    fn open_fence_strips_up_to_opening_indent_spaces() {
        use super::{
            parse_open_fence_start, project_open_fence_line, project_open_fence_tail, LineKind,
        };
        let two_sp = parse_open_fence_start("  ```diff\n  +added\n").expect("open diff fence");
        assert_eq!(two_sp.indent, 2);
        assert!(two_sp.diff);
        let added = project_open_fence_line("  +added\n", two_sp.indent, two_sp.diff);
        assert_eq!(added.kind, LineKind::DiffAdd);
        assert_eq!(added.pieces[0].text, "+added");

        let partial = project_open_fence_tail("  -rem", two_sp.indent, two_sp.diff, two_sp.marker);
        assert_eq!(partial.len(), 1);
        assert_eq!(partial[0].kind, LineKind::DiffRemove);
        assert_eq!(partial[0].pieces[0].text, "-rem");

        // Expand tabs at 4-column stops before stripping up to `indent` spaces
        // (matching `project()` / CommonMark §2.2).
        let tabbed = project_open_fence_line("\tindented\n", 3, false);
        assert_eq!(tabbed.pieces[0].text, " indented");
        let space_then_tab = project_open_fence_line(" \tindented\n", 3, false);
        assert_eq!(space_then_tab.pieces[0].text, " indented");
        let two_spaces_then_tab_3 = project_open_fence_line("  \tindented\n", 3, false);
        assert_eq!(two_spaces_then_tab_3.pieces[0].text, " indented");
        let two_spaces_then_tab_2 = project_open_fence_line("  \tindented\n", 2, false);
        assert_eq!(two_spaces_then_tab_2.pieces[0].text, "  indented");
        let mid_tab = project_open_fence_line("  code\tmore\n", 2, false);
        assert_eq!(mid_tab.pieces[0].text, "code  more");
        let diff_tab = project_open_fence_line("\t+added\n", 2, true);
        assert_eq!(diff_tab.kind, LineKind::DiffContext);
        assert_eq!(diff_tab.pieces[0].text, "  +added");
        let extra = project_open_fence_line("   three\n", 1, false);
        assert_eq!(extra.pieces[0].text, "  three");
    }

    #[test]
    fn sanitized_offsets_follow_tabs_and_removed_controls() {
        let source = "a\tb\u{1b}[31mcd";
        let offsets = [source.len(), 0, 2];
        let (safe, mapped) = sanitize_terminal_text_with_offsets(source, &offsets);
        assert_eq!(safe, "a   bcd");
        assert_eq!(mapped[0], safe.len());
        assert_eq!(mapped[1], 0);
        assert_eq!(&safe[..mapped[2]], "a   ");
    }

    #[test]
    fn prose_line_ranges_rechecks_width_after_space_backtrack() {
        let line = "a bb\u{17D8}";
        assert_eq!(unicode_width::UnicodeWidthStr::width("\u{17D8}"), 3);
        let (ranges, replaced) = super::prose_line_ranges(line, 4);
        assert!(!replaced);
        let rows: Vec<&str> = ranges.into_iter().map(|r| &line[r]).collect();
        for row in &rows {
            assert!(
                unicode_width::UnicodeWidthStr::width(*row) <= 4,
                "row {row:?} exceeds width 4"
            );
        }
        assert_eq!(rows, vec!["a", "bb", "\u{17D8}"]);
    }

    #[test]
    fn stable_prefix_obeys_commonmark_fence_indent_and_info_rules() {
        use super::{append_projection, project_markdown, render_projected, stable_prefix_len};

        let samples = [
            // Four-space and tab-indented closers must not close an open fence.
            "```rust\n    ```\n\nstill code\n",
            "```rust\n\t```\n\nstill code\n",
            "```rust\n   \t```\n\nstill code\n",
            // Inline triple-backtick span must not open a fence.
            "```inline```\n\nafter\n\ntail\n",
            // Four-space and tab-indented lines must not open a fence.
            "    ```rust\n\npara\n\nnext\n",
            "\t```rust\n\npara\n\nnext\n",
            // Three-space closing fence closes per CommonMark §4.5.
            "```rust\ncode\n   ```\n\nafter\n",
        ];

        assert_eq!(stable_prefix_len(samples[0]), 0);
        assert_eq!(stable_prefix_len(samples[1]), 0);
        assert_eq!(stable_prefix_len(samples[2]), 0);
        assert!(stable_prefix_len(samples[3]) > 0);
        assert!(stable_prefix_len(samples[6]) > 0);

        let width = 40;
        for sample in samples {
            for end in (0..=sample.len()).filter(|end| sample.is_char_boundary(*end)) {
                let text = &sample[..end];
                let split = stable_prefix_len(text);
                let mut split_projection = project_markdown(&text[..split], width);
                append_projection(
                    &mut split_projection,
                    project_markdown(&text[split..], width),
                );
                assert_eq!(
                    render_projected(&split_projection, width, styles()),
                    render_projected(&project_markdown(text, width), width, styles()),
                    "sample={sample:?} prefix={end} split={split}"
                );
            }
        }
    }

    #[test]
    fn ordered_list_stable_prefix_advances_across_blank_lines() {
        let source = "1. one\n\n2. two\n\n3. three";
        let split = super::stable_prefix_len(source);
        assert!(
            split > 0 && source[split..].starts_with("3. three"),
            "unexpected split={split} tail={:?}",
            &source[split..]
        );
        let prefix = super::project_markdown(&source[..split], 40);
        let tail = super::project_markdown(&source[split..], 40);
        let whole = super::project_markdown(source, 40);
        let mut combined = prefix;
        combined.extend(tail);
        let texts = |lines: &[super::LogicalLine]| -> Vec<Vec<String>> {
            lines
                .iter()
                .map(|line| line.pieces.iter().map(|piece| piece.text.clone()).collect())
                .collect()
        };
        assert_eq!(texts(&combined), texts(&whole));
    }

    #[test]
    fn prose_row_count_matches_ranges_and_count_prose_lines_matches_wrap() {
        use super::{LineKind, LogicalLine, Modifier, Piece, Tone};
        let samples = [
            "",
            "hello world",
            "   leading   and   trailing   ",
            "line one\nline two wraps carefully here\n",
            "ação 日本語 👩‍💻 width\u{17D8}check",
            "supercalifragilisticexpialidocious end",
        ];
        for sample in samples {
            for width in [1u16, 2, 4, 8, 20, 80] {
                let expected = super::sanitize_terminal_text_cow(sample)
                    .split('\n')
                    .map(|line| super::prose_line_ranges(line, width as usize).0.len())
                    .sum::<usize>()
                    .max(1);
                assert_eq!(
                    super::prose_row_count(sample, width),
                    expected,
                    "prose_row_count mismatch for width={width} sample={sample:?}"
                );
            }
        }
        let multi_piece = LogicalLine {
            kind: LineKind::Text,
            indent: 0,
            hang: 0,
            in_list: false,
            pieces: vec![
                Piece {
                    text: "   lead ".into(),
                    tone: Tone::Text,
                    modifiers: Modifier::empty(),
                },
                Piece {
                    text: "super".into(),
                    tone: Tone::Text,
                    modifiers: Modifier::BOLD,
                },
                Piece {
                    text: "word 日本語 tail   ".into(),
                    tone: Tone::Text,
                    modifiers: Modifier::empty(),
                },
            ],
        };
        for width in [1usize, 3, 5, 8, 12, 40] {
            // `wrapped_line_count` asserts exact parity with `wrap_pieces` in tests.
            let _ = super::wrapped_line_count(&multi_piece, width);
        }
    }
}
