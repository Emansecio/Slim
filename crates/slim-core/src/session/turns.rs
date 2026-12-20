//! User-prompt turns of a durable v2 session: listing, rewinding into a new
//! child session, and a cheap head-only peek for session pickers.
//!
//! A turn is one user `Entry` that a `Started` operation names as its input
//! (the shape written by `persist_manual_prefix`: one TUI prompt is one
//! operation). The source file is only ever read.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use super::branch_v2::validate_child_id;
use super::jsonl_repo::JsonlRepo;
use super::resume::{preflight_session, PreflightStatus, SessionPreflight};
use super::schema_v2::{DurableEntryRole, DurableOperationKind, DurableRecord};
use super::{DurableSessionHeader, SessionFormat};

const PROMPT_PREVIEW_CHARS: usize = 200;

/// One user prompt of a durable session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TurnInfo {
    /// Zero-based position among the session's turns.
    pub index: usize,
    /// Sequence of the turn's user entry (its first record).
    pub first_seq: u64,
    /// First non-empty line of the prompt as stored (already redacted),
    /// at most 200 characters.
    pub prompt: String,
    /// The turn's operation reached `Finished` or `Aborted`. Only terminal
    /// turns are valid rewind targets.
    pub terminal: bool,
    /// Disk checkpoint captured just before this turn started, if available.
    pub checkpoint: Option<crate::checkpoint::TurnCheckpoint>,
}

#[derive(Debug)]
pub enum TurnError {
    Io(io::Error),
    /// The source is not a durable schema-v2 session (legacy v1 is not migrated).
    UnsupportedSchema,
    /// Torn tail, missing separator, sequence overflow or invalid content;
    /// explicit recovery is required before the session can be used.
    NotHealthy(String),
    InvalidChildId(String),
    TurnOutOfRange {
        index: usize,
        turns: usize,
    },
    /// The requested turn has not reached a terminal record.
    TurnNotTerminal {
        index: usize,
    },
    /// An operation before the requested turn is not terminal, so the cutoff
    /// would not land on a turn boundary.
    OpenWorkBeforeTurn {
        index: usize,
    },
}

impl fmt::Display for TurnError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "session io error: {error}"),
            Self::UnsupportedSchema => {
                formatter.write_str("turns require a durable schema-v2 session")
            }
            Self::NotHealthy(reason) => {
                write!(formatter, "session needs explicit recovery: {reason}")
            }
            Self::InvalidChildId(reason) => write!(formatter, "invalid child id: {reason}"),
            Self::TurnOutOfRange { index, turns } => {
                write!(formatter, "turn {index} is out of range ({turns} turns)")
            }
            Self::TurnNotTerminal { index } => {
                write!(formatter, "turn {index} has not finished")
            }
            Self::OpenWorkBeforeTurn { index } => write!(
                formatter,
                "an operation before turn {index} is not terminal; the cutoff is not a turn boundary"
            ),
        }
    }
}

impl std::error::Error for TurnError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for TurnError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Enumerate the user-prompt turns of an already-loaded healthy durable v2 preflight
/// without re-reading the session JSONL from disk.
pub fn list_turns_from_preflight(preflight: &SessionPreflight) -> Result<Vec<TurnInfo>, TurnError> {
    validate_healthy_v2(preflight)?;
    Ok(scan_turns(&preflight.records))
}

/// Enumerate the user-prompt turns of a healthy durable v2 session in order.
/// Reads the file through `preflight_session`, so the 64 MiB cap applies.
pub fn list_turns(path: &Path) -> Result<Vec<TurnInfo>, TurnError> {
    let report = healthy_v2(path)?;
    Ok(scan_turns(&report.records))
}

/// Forks from an already-loaded healthy durable v2 preflight before `turn_index`
/// and returns both the new child path and its in-memory [`SessionPreflight`] so
/// callers never need to re-parse the parent or the newly written child JSONL.
pub fn fork_session_before_turn_from_preflight(
    report: &SessionPreflight,
    turn_index: usize,
    child_id: &str,
) -> Result<(PathBuf, SessionPreflight), TurnError> {
    validate_child_id(child_id).map_err(|error| TurnError::InvalidChildId(error.to_string()))?;
    validate_healthy_v2(report)?;
    let turns = scan_turns(&report.records);
    let turn = turns.get(turn_index).ok_or(TurnError::TurnOutOfRange {
        index: turn_index,
        turns: turns.len(),
    })?;
    if !turn.terminal {
        return Err(TurnError::TurnNotTerminal { index: turn_index });
    }
    let prefix: Vec<DurableRecord> = report
        .records
        .iter()
        .filter(|record| record.seq() < turn.first_seq)
        .cloned()
        .collect();
    if has_open_operation(&prefix) {
        return Err(TurnError::OpenWorkBeforeTurn { index: turn_index });
    }

    let header = report
        .header
        .as_ref()
        .ok_or_else(|| TurnError::NotHealthy("durable session header is missing".into()))?;
    let parent_id = report
        .session_id
        .clone()
        .ok_or_else(|| TurnError::NotHealthy("durable session id is missing".into()))?;
    let directory = report
        .path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "session has no directory"))?;
    let child_path = directory.join(format!("{child_id}.jsonl"));
    let created = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let child_header = DurableSessionHeader::new(
        child_id,
        created.to_string(),
        header.cwd.clone(),
        Some(parent_id),
        prefix.last().map(DurableRecord::seq),
    );
    let repo = JsonlRepo::create_with_records(&child_path, child_header, prefix)?;
    let child_preflight = SessionPreflight::from_open_repo(&repo);
    drop(repo);
    Ok((child_path, child_preflight))
}

/// Create a new session whose history is everything before turn `turn_index`
/// and return its path (`<sessions dir>/<child_id>.jsonl`, so the file stem
/// equals the header id as `tui-` session discovery requires).
///
/// The child header records the source as `parent_id` and the last copied
/// sequence as `cutoff_seq`. The source is not modified. Refused when the
/// source is not healthy v2, the turn does not exist or has not finished, or
/// an earlier operation is still open. Turn 0 yields a header-only child
/// (`cutoff_seq` is `None`, or the last pre-prompt record when facts precede
/// the first prompt); that is a valid resumable empty session.
pub fn fork_session_before_turn(
    path: &Path,
    turn_index: usize,
    child_id: &str,
) -> Result<PathBuf, TurnError> {
    let report = healthy_v2(path)?;
    let (child_path, _) = fork_session_before_turn_from_preflight(&report, turn_index, child_id)?;
    Ok(child_path)
}

/// Forks a healthy settled session after all completed turns into a fresh child
/// journal so a swarm worker or branched session inherits the exact history
/// and prompt cache prefix without mutating the source.
pub fn fork_session_completed(path: &Path, child_id: &str) -> Result<PathBuf, TurnError> {
    validate_child_id(child_id).map_err(|error| TurnError::InvalidChildId(error.to_string()))?;
    let report = healthy_v2(path)?;
    let turns = scan_turns(&report.records);
    if let Some(last) = turns.last() {
        if !last.terminal {
            return Err(TurnError::TurnNotTerminal {
                index: turns.len() - 1,
            });
        }
    }
    if has_open_operation(&report.records) {
        return Err(TurnError::OpenWorkBeforeTurn { index: turns.len() });
    }

    let header = report
        .header
        .as_ref()
        .ok_or_else(|| TurnError::NotHealthy("durable session header is missing".into()))?;
    let parent_id = report
        .session_id
        .clone()
        .ok_or_else(|| TurnError::NotHealthy("durable session id is missing".into()))?;
    let directory = report
        .path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "session has no directory"))?;
    let child_path = directory.join(format!("{child_id}.jsonl"));
    let created = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let child_header = DurableSessionHeader::new(
        child_id,
        created.to_string(),
        header.cwd.clone(),
        Some(parent_id),
        report.records.last().map(DurableRecord::seq),
    );
    drop(JsonlRepo::create_with_records(
        &child_path,
        child_header,
        report.records,
    )?);
    Ok(child_path)
}

/// What a session picker needs without opening the whole file.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SessionPeek {
    /// First non-empty line of the first user prompt found in the head,
    /// at most 200 characters.
    pub first_prompt: Option<String>,
    /// Reserved: never computed, since counting turns needs the whole file.
    pub turns_hint: Option<usize>,
}

/// Read only the first `max_head_bytes` of a session file, parse the complete
/// JSON lines in that window and return the first user prompt. A line cut by
/// the window is ignored; the rest of the file is never read.
pub fn peek_session(path: &Path, max_head_bytes: usize) -> io::Result<SessionPeek> {
    let file = File::open(path)?;
    let file_len = file.metadata()?.len();
    let mut reader = BufReader::new(file.take(max_head_bytes as u64));
    let mut line = Vec::new();
    let mut total_read = 0usize;
    let mut first_prompt = None;

    while total_read < max_head_bytes {
        line.clear();
        let read = reader.read_until(b'\n', &mut line)?;
        if read == 0 {
            break;
        }
        total_read += read;
        let cut_by_window = !line.ends_with(b"\n") && (total_read as u64) < file_len;
        // Pre-filter before building a full `serde_json::Value`: most lines in
        // a journal are header, operation, or tool/assistant records.
        if !line.windows(6).any(|window| window == b"\"user\"") {
            continue;
        }
        if cut_by_window {
            first_prompt = extract_truncated_user_prompt(&line);
            break;
        }
        if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&line) {
            if value.get("type").and_then(serde_json::Value::as_str) == Some("entry") {
                if let Some(entry) = value.get("entry") {
                    if entry.get("role").and_then(serde_json::Value::as_str) == Some("user") {
                        if let Some(content) =
                            entry.get("content").and_then(serde_json::Value::as_str)
                        {
                            first_prompt = prompt_preview(content);
                            if first_prompt.is_some() {
                                break;
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(SessionPeek {
        first_prompt,
        turns_hint: None,
    })
}

fn validate_healthy_v2(report: &SessionPreflight) -> Result<(), TurnError> {
    if report.format != Some(SessionFormat::DurableV2) {
        return Err(match &report.status {
            PreflightStatus::Invalid { message } => TurnError::NotHealthy(message.clone()),
            _ => TurnError::UnsupportedSchema,
        });
    }
    if report.status != PreflightStatus::Healthy
        || report.needs_separator
        || report.sequence_overflow
    {
        return Err(TurnError::NotHealthy(format!("{:?}", report.status)));
    }
    Ok(())
}

fn healthy_v2(path: &Path) -> Result<SessionPreflight, TurnError> {
    let report = preflight_session(path)?;
    validate_healthy_v2(&report)?;
    Ok(report)
}

fn scan_turns(records: &[DurableRecord]) -> Vec<TurnInfo> {
    let mut input_of = BTreeMap::<&str, &str>::new();
    let mut terminal = BTreeSet::<&str>::new();
    let mut checkpoints = BTreeMap::<u64, crate::checkpoint::TurnCheckpoint>::new();
    for record in records {
        match record {
            DurableRecord::Operation { operation, .. } => match &operation.kind {
                DurableOperationKind::Started { input_entry_id } => {
                    input_of.insert(&operation.operation_id, input_entry_id);
                }
                DurableOperationKind::Finished { .. } | DurableOperationKind::Aborted => {
                    terminal.insert(&operation.operation_id);
                }
                _ => {}
            },
            DurableRecord::Fact { fact, .. }
                if fact.namespace == crate::checkpoint::TURN_CHECKPOINT_NAMESPACE =>
            {
                if let (Ok(turn_seq), Ok(cp)) = (
                    fact.key.parse::<u64>(),
                    serde_json::from_value::<crate::checkpoint::TurnCheckpoint>(fact.value.clone()),
                ) {
                    checkpoints.insert(turn_seq, cp);
                }
            }
            _ => {}
        }
    }
    let mut turns = Vec::new();
    for record in records {
        let DurableRecord::Entry { seq, entry } = record else {
            continue;
        };
        if entry.role != DurableEntryRole::User
            || input_of.get(entry.operation_id.as_str()) != Some(&entry.entry_id.as_str())
        {
            continue;
        }
        turns.push(TurnInfo {
            index: turns.len(),
            first_seq: *seq,
            prompt: prompt_preview(&entry.content).unwrap_or_default(),
            terminal: terminal.contains(entry.operation_id.as_str()),
            checkpoint: checkpoints.get(seq).cloned(),
        });
    }
    turns
}

/// True when some operation seen in `records` has no terminal record in them.
fn has_open_operation(records: &[DurableRecord]) -> bool {
    let mut open = BTreeSet::<&str>::new();
    for record in records {
        let DurableRecord::Operation { operation, .. } = record else {
            continue;
        };
        match operation.kind {
            DurableOperationKind::Finished { .. } | DurableOperationKind::Aborted => {
                open.remove(operation.operation_id.as_str());
            }
            _ => {
                open.insert(&operation.operation_id);
            }
        }
    }
    !open.is_empty()
}

fn prompt_preview(content: &str) -> Option<String> {
    let line = content
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    if line.chars().count() <= PROMPT_PREVIEW_CHARS {
        return Some(line.to_owned());
    }
    let mut preview: String = line.chars().take(PROMPT_PREVIEW_CHARS - 1).collect();
    preview.push('…');
    Some(preview)
}

/// Safely extracts the first user prompt from a truncated JSONL line prefix
/// when the record exceeds `max_head_bytes` (for example, due to a large
/// `content_blocks` image payload or a long prompt).
fn extract_truncated_user_prompt(prefix: &[u8]) -> Option<String> {
    let mut cursor = JsonPrefixCursor::new(prefix);
    cursor.skip_ws();
    if !cursor.consume_byte(b'{') {
        return None;
    }

    let mut is_entry: Option<bool> = None;
    let mut is_user: Option<bool> = None;
    let mut content_candidate: Option<String> = None;

    loop {
        cursor.skip_ws();
        if cursor.peek() == Some(b'}') {
            break;
        }
        let key = cursor.read_json_string_full()?;
        cursor.skip_ws();
        if !cursor.consume_byte(b':') {
            return None;
        }
        cursor.skip_ws();
        match key.as_str() {
            "type" => {
                let record_type = cursor.read_json_string_full()?;
                if record_type != "entry" {
                    return None;
                }
                is_entry = Some(true);
            }
            "entry" => {
                if !cursor.consume_byte(b'{') {
                    return None;
                }
                loop {
                    cursor.skip_ws();
                    if cursor.peek() == Some(b'}') {
                        cursor.consume_byte(b'}');
                        break;
                    }
                    let entry_key = cursor.read_json_string_full()?;
                    cursor.skip_ws();
                    if !cursor.consume_byte(b':') {
                        return None;
                    }
                    cursor.skip_ws();
                    match entry_key.as_str() {
                        "role" => {
                            let role = cursor.read_json_string_full()?;
                            if role != "user" {
                                return None;
                            }
                            is_user = Some(true);
                        }
                        "content" => {
                            let can_stop_early = is_entry == Some(true) && is_user == Some(true);
                            let (preview, closed) = cursor.read_content_preview(can_stop_early)?;
                            content_candidate = preview;
                            if can_stop_early {
                                return content_candidate;
                            }
                            if !closed {
                                return None;
                            }
                        }
                        _ => {
                            if !cursor.skip_json_value() {
                                break;
                            }
                        }
                    }
                    cursor.skip_ws();
                    if cursor.consume_byte(b',') {
                        continue;
                    }
                    if cursor.consume_byte(b'}') {
                        break;
                    }
                    return None;
                }
            }
            _ => {
                if !cursor.skip_json_value() {
                    break;
                }
            }
        }
        cursor.skip_ws();
        if cursor.consume_byte(b',') {
            continue;
        }
        if cursor.consume_byte(b'}') {
            break;
        }
        break;
    }

    if is_entry == Some(true) && is_user == Some(true) {
        content_candidate
    } else {
        None
    }
}

struct JsonPrefixCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonPrefixCursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn next_byte(&mut self) -> Option<u8> {
        let byte = self.bytes.get(self.pos).copied()?;
        self.pos += 1;
        Some(byte)
    }

    fn consume_byte(&mut self, expected: u8) -> bool {
        if self.peek() == Some(expected) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.pos += 1;
        }
    }

    fn next_json_string_char(&mut self) -> Result<Option<char>, ()> {
        let Some(byte) = self.next_byte() else {
            return Err(());
        };
        match byte {
            b'"' => Ok(None),
            b'\\' => {
                let Some(esc) = self.next_byte() else {
                    return Err(());
                };
                match esc {
                    b'"' => Ok(Some('"')),
                    b'\\' => Ok(Some('\\')),
                    b'/' => Ok(Some('/')),
                    b'b' => Ok(Some('\u{0008}')),
                    b'f' => Ok(Some('\u{000C}')),
                    b'n' => Ok(Some('\n')),
                    b'r' => Ok(Some('\r')),
                    b't' => Ok(Some('\t')),
                    b'u' => {
                        let code = self.read_hex4()?;
                        if (0xD800..=0xDBFF).contains(&code) {
                            if !self.consume_byte(b'\\') || !self.consume_byte(b'u') {
                                return Err(());
                            }
                            let low = self.read_hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return Err(());
                            }
                            let combined = 0x10000
                                + ((u32::from(code) - 0xD800) << 10)
                                + (u32::from(low) - 0xDC00);
                            char::from_u32(combined).map(Some).ok_or(())
                        } else if (0xDC00..=0xDFFF).contains(&code) {
                            Err(())
                        } else {
                            char::from_u32(u32::from(code)).map(Some).ok_or(())
                        }
                    }
                    _ => Err(()),
                }
            }
            0x00..=0x1F => Err(()),
            0x20..=0x7F => Ok(Some(byte as char)),
            lead => {
                let width = if lead & 0b1110_0000 == 0b1100_0000 {
                    2
                } else if lead & 0b1111_0000 == 0b1110_0000 {
                    3
                } else if lead & 0b1111_1000 == 0b1111_0000 {
                    4
                } else {
                    return Err(());
                };
                let start = self.pos - 1;
                let end = start + width;
                if end > self.bytes.len() {
                    return Err(());
                }
                let s = std::str::from_utf8(&self.bytes[start..end]).map_err(|_| ())?;
                self.pos = end;
                s.chars().next().map(Some).ok_or(())
            }
        }
    }

    fn read_hex4(&mut self) -> Result<u16, ()> {
        let mut val = 0u16;
        for _ in 0..4 {
            let Some(byte) = self.next_byte() else {
                return Err(());
            };
            let digit = match byte {
                b'0'..=b'9' => u16::from(byte - b'0'),
                b'a'..=b'f' => u16::from(byte - b'a' + 10),
                b'A'..=b'F' => u16::from(byte - b'A' + 10),
                _ => return Err(()),
            };
            val = (val << 4) | digit;
        }
        Ok(val)
    }

    fn read_json_string_full(&mut self) -> Option<String> {
        if !self.consume_byte(b'"') {
            return None;
        }
        let mut out = String::new();
        loop {
            match self.next_json_string_char() {
                Ok(Some(ch)) => out.push(ch),
                Ok(None) => return Some(out),
                Err(()) => return None,
            }
        }
    }

    /// Reads the `"content"` string and returns `(prompt_preview, closed)`.
    /// Returns `None` if `"content"` was not a valid JSON string or was cut
    /// mid-line before `PROMPT_PREVIEW_CHARS` decoded characters.
    fn read_content_preview(&mut self, can_stop_early: bool) -> Option<(Option<String>, bool)> {
        if !self.consume_byte(b'"') {
            return None;
        }
        let mut current_line = String::new();
        let mut current_line_chars = 0usize;
        let mut last_non_ws_chars = 0usize;
        let mut has_non_ws = false;
        let mut saw_newline_after_non_ws = false;
        let mut total_decoded = 0usize;

        loop {
            match self.next_json_string_char() {
                Ok(Some(ch)) => {
                    total_decoded += 1;
                    if saw_newline_after_non_ws || last_non_ws_chars > PROMPT_PREVIEW_CHARS {
                        continue;
                    }
                    if ch == '\n' || ch == '\r' {
                        if has_non_ws {
                            saw_newline_after_non_ws = true;
                            if can_stop_early {
                                return Some((prompt_preview(&current_line), false));
                            }
                        } else {
                            current_line.clear();
                            current_line_chars = 0;
                        }
                    } else if !has_non_ws {
                        if !ch.is_whitespace() {
                            has_non_ws = true;
                            current_line.push(ch);
                            current_line_chars = 1;
                            last_non_ws_chars = 1;
                        }
                    } else {
                        current_line.push(ch);
                        current_line_chars += 1;
                        if !ch.is_whitespace() {
                            last_non_ws_chars = current_line_chars;
                            if can_stop_early && last_non_ws_chars > PROMPT_PREVIEW_CHARS {
                                return Some((prompt_preview(&current_line), false));
                            }
                        }
                    }
                }
                Ok(None) => {
                    return Some((
                        has_non_ws.then(|| prompt_preview(&current_line)).flatten(),
                        true,
                    ));
                }
                Err(()) => {
                    if has_non_ws
                        && (saw_newline_after_non_ws || total_decoded >= PROMPT_PREVIEW_CHARS)
                    {
                        return Some((prompt_preview(&current_line), false));
                    }
                    return None;
                }
            }
        }
    }

    fn skip_json_string(&mut self) -> bool {
        if !self.consume_byte(b'"') {
            return false;
        }
        loop {
            match self.next_json_string_char() {
                Ok(Some(_)) => {}
                Ok(None) => return true,
                Err(()) => return false,
            }
        }
    }

    fn skip_json_value(&mut self) -> bool {
        self.skip_ws();
        let Some(first) = self.peek() else {
            return false;
        };
        match first {
            b'"' => self.skip_json_string(),
            b'{' | b'[' => {
                let mut depth = 0usize;
                while let Some(byte) = self.peek() {
                    match byte {
                        b'"' => {
                            if !self.skip_json_string() {
                                return false;
                            }
                        }
                        b'{' | b'[' => {
                            depth += 1;
                            self.pos += 1;
                        }
                        b'}' | b']' => {
                            depth = depth.saturating_sub(1);
                            self.pos += 1;
                            if depth == 0 {
                                return true;
                            }
                        }
                        _ => {
                            self.pos += 1;
                        }
                    }
                }
                false
            }
            b't' => self.consume_literal(b"true"),
            b'f' => self.consume_literal(b"false"),
            b'n' => self.consume_literal(b"null"),
            b'-' | b'0'..=b'9' => {
                let start = self.pos;
                while matches!(
                    self.peek(),
                    Some(b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E')
                ) {
                    self.pos += 1;
                }
                self.pos > start
            }
            _ => false,
        }
    }

    fn consume_literal(&mut self, literal: &[u8]) -> bool {
        if self.bytes.get(self.pos..self.pos + literal.len()) == Some(literal) {
            self.pos += literal.len();
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ProviderContentBlock;
    use crate::session::schema_v2::{DurableEntry, DurableOperation};
    use crate::session::DurableRepo;
    use std::fs;

    fn temp_dir(label: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "slim-turns-unit-{label}-{}-{stamp}",
            std::process::id()
        ));
        fs::create_dir(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn peek_extracts_first_prompt_when_content_blocks_exceed_head_window() {
        let dir = temp_dir("5c4-image");
        let path = dir.join("session.jsonl");
        let header = DurableSessionHeader::new("s-5c4", "now", "/tmp", None, None);
        let mut repo = JsonlRepo::create(&path, header).expect("create session");
        let image_data = "A".repeat(90 * 1024);
        repo.append_batch(vec![
            DurableRecord::Entry {
                seq: 0,
                entry: DurableEntry {
                    entry_id: "entry-0".into(),
                    role: DurableEntryRole::User,
                    content: "check screenshot".into(),
                    parent_entry_id: None,
                    operation_id: "op-0".into(),
                    tool_call_id: None,
                    tool_calls: Vec::new(),
                    content_blocks: vec![ProviderContentBlock::image("image/png", image_data)],
                },
            },
            DurableRecord::Operation {
                seq: 1,
                operation: DurableOperation {
                    operation_id: "op-0".into(),
                    kind: DurableOperationKind::Started {
                        input_entry_id: "entry-0".into(),
                    },
                },
            },
        ])
        .expect("append user entry");
        drop(repo);

        let peek = peek_session(&path, 64 * 1024).expect("peek");
        assert_eq!(peek.first_prompt.as_deref(), Some("check screenshot"));

        // Whitespace-only content with large content_blocks stays None.
        let ws_path = dir.join("ws.jsonl");
        let ws_header = DurableSessionHeader::new("s-5c4-ws", "now", "/tmp", None, None);
        let mut ws_repo = JsonlRepo::create(&ws_path, ws_header).expect("create ws session");
        ws_repo
            .append(DurableRecord::Entry {
                seq: 0,
                entry: DurableEntry {
                    entry_id: "entry-0".into(),
                    role: DurableEntryRole::User,
                    content: "   \n\t ".into(),
                    parent_entry_id: None,
                    operation_id: "op-0".into(),
                    tool_call_id: None,
                    tool_calls: Vec::new(),
                    content_blocks: vec![ProviderContentBlock::image(
                        "image/png",
                        "B".repeat(90 * 1024),
                    )],
                },
            })
            .expect("append ws entry");
        drop(ws_repo);
        assert_eq!(
            peek_session(&ws_path, 64 * 1024)
                .expect("ws peek")
                .first_prompt,
            None
        );

        // Escapes and >64 KiB prompt content itself also produce a bounded preview.
        let long_path = dir.join("long.jsonl");
        let long_header = DurableSessionHeader::new("s-5c4-long", "now", "/tmp", None, None);
        let mut long_repo =
            JsonlRepo::create(&long_path, long_header).expect("create long session");
        long_repo
            .append(DurableRecord::Entry {
                seq: 0,
                entry: DurableEntry {
                    entry_id: "entry-0".into(),
                    role: DurableEntryRole::User,
                    content: "x".repeat(70 * 1024),
                    parent_entry_id: None,
                    operation_id: "op-0".into(),
                    tool_call_id: None,
                    tool_calls: Vec::new(),
                    content_blocks: Vec::new(),
                },
            })
            .expect("append long entry");
        drop(long_repo);
        let expected_long = format!("{}…", "x".repeat(PROMPT_PREVIEW_CHARS - 1));
        assert_eq!(
            peek_session(&long_path, 64 * 1024)
                .expect("long peek")
                .first_prompt
                .as_deref(),
            Some(expected_long.as_str())
        );

        fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn peek_session_stops_on_first_user_prompt_and_skips_non_user_lines() {
        let dir = std::env::temp_dir().join(format!(
            "slim-peek-stream-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        fs::create_dir_all(&dir).expect("create dir");
        let path = dir.join("stream.jsonl");
        let header = DurableSessionHeader::new("s-stream", "now", "/tmp", None, None);
        let mut repo = JsonlRepo::create(&path, header).expect("create repo");
        repo.append(DurableRecord::Entry {
            seq: 0,
            entry: DurableEntry {
                entry_id: "e-0".into(),
                role: DurableEntryRole::Assistant,
                content: "assistant preamble".into(),
                parent_entry_id: None,
                operation_id: "op-0".into(),
                tool_call_id: None,
                tool_calls: Vec::new(),
                content_blocks: Vec::new(),
            },
        })
        .expect("append assistant");
        repo.append(DurableRecord::Entry {
            seq: 1,
            entry: DurableEntry {
                entry_id: "e-1".into(),
                role: DurableEntryRole::User,
                content: "first user prompt".into(),
                parent_entry_id: None,
                operation_id: "op-1".into(),
                tool_call_id: None,
                tool_calls: Vec::new(),
                content_blocks: Vec::new(),
            },
        })
        .expect("append user 1");
        repo.append(DurableRecord::Entry {
            seq: 2,
            entry: DurableEntry {
                entry_id: "e-2".into(),
                role: DurableEntryRole::User,
                content: "second user prompt".into(),
                parent_entry_id: None,
                operation_id: "op-2".into(),
                tool_call_id: None,
                tool_calls: Vec::new(),
                content_blocks: Vec::new(),
            },
        })
        .expect("append user 2");
        drop(repo);
        // Append invalid JSON after the first user prompt: streaming peek stops before reaching it.
        use std::io::Write;
        let mut raw = fs::OpenOptions::new().append(true).open(&path).expect("open");
        writeln!(raw, "{{not valid json").expect("append bad line");
        drop(raw);

        assert_eq!(
            peek_session(&path, 64 * 1024)
                .expect("stream peek")
                .first_prompt
                .as_deref(),
            Some("first user prompt")
        );
        fs::remove_dir_all(dir).expect("cleanup");
    }
}
