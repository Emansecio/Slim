use super::{
    code_intel::parse_prepared_code_intel_request, code_intel::CodeIntelRequest,
    resolve_workspace_path_from_root, workspace_relative_spelling, PresentationBudget,
    ToolCacheability, ToolDependencyScope, ToolEffectClass, ToolError, ToolOperationalSpec,
    ToolPresentation, ToolReplayPolicy, ToolResult, ToolVolatility, DEFAULT_MAX_ENTRIES,
    DEFAULT_MAX_HITS, MAX_ENTRIES_CAP, MAX_HITS_CAP, MAX_MUTATING_FILE_BYTES, MAX_READ_LINES_CAP,
};
use crate::codeintel::DEFAULT_CODE_INTEL_LIMIT;
use crate::OperatingMode;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{File, Metadata};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

const MAX_SHELL_YIELD_MS: u64 = 10_000;
pub(crate) const DEFAULT_SHELL_YIELD_MS: u64 = 1000;

#[derive(Clone, Debug)]
pub(crate) enum ToolPresentationSource {
    Read {
        prefix: String,
        full: String,
        first: usize,
        records: Vec<String>,
        next_offset: Option<usize>,
    },
    List {
        prefix: String,
        full_len: usize,
        page: super::list::ListPage,
        display_root: PathBuf,
    },
    Search {
        prefix: String,
        full: String,
        page: super::search::SearchBatchPage,
        display_root: PathBuf,
    },
    CodeIntel {
        prefix: String,
        presentation: CodeIntelPresentation,
    },
}

/// One semantic code-intelligence result. The complete text and every
/// budgeted projection render the same records through
/// [`CodeIntelPresentation::render`], so they cannot diverge.
#[derive(Clone, Debug)]
pub(crate) struct CodeIntelPresentation {
    /// `render(records.len())`, cached.
    pub(crate) full: String,
    pub(crate) header: String,
    /// Lines always kept right after the header.
    pub(crate) notes: Vec<String>,
    pub(crate) records: Vec<CodeIntelRecord>,
    /// Lines always kept after the delivered records.
    pub(crate) trailer: Vec<String>,
    pub(crate) header_kind: CodeIntelHeaderKind,
    pub(crate) continuation: Option<CodeIntelContinuation>,
    pub(crate) meta: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CodeIntelRecord {
    /// Printed once before a run of records sharing it (e.g. a file name).
    pub(crate) group: Option<String>,
    pub(crate) text: String,
}

impl CodeIntelRecord {
    pub(crate) fn line(text: impl Into<String>) -> Self {
        Self {
            group: None,
            text: text.into(),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum CodeIntelHeaderKind {
    Static,
    References {
        symbol: Option<String>,
        total: usize,
        file_count: usize,
        completeness: String,
    },
    Symbols {
        document: bool,
        query: Option<String>,
        total: Option<usize>,
    },
    Diagnostics {
        published: bool,
        total: Option<usize>,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct CodeIntelContinuation {
    /// Starting result offset echoed by the semantic backend. It lets a
    /// budgeted final page derive a continuation when the backend omits
    /// `next_offset` but still binds the page to a revision.
    pub(crate) offset: Option<usize>,
    pub(crate) next_offset: Option<usize>,
    pub(crate) revision: Option<u64>,
    pub(crate) scan_notice: Option<String>,
    /// The backend reported results beyond this page.
    pub(crate) has_more: bool,
}

impl ToolPresentationSource {
    /// Bytes the unconstrained projection needs. Can exceed the redacted
    /// `result.output` length when raw records carry sensitive values, so
    /// the presentation planner must size its allowance by this, not by the
    /// post-redaction output.
    pub(crate) fn full_len(&self) -> usize {
        match self {
            Self::Read { full, .. } => full.len(),
            Self::List { full_len, .. } => *full_len,
            Self::Search { full, .. } => full.len(),
            Self::CodeIntel { presentation, .. } => presentation.full.len(),
        }
    }

    pub(crate) fn present(&self, budget: PresentationBudget) -> ToolPresentation {
        match self {
            Self::Read {
                prefix,
                full,
                first,
                records,
                next_offset,
            } => present_prefixed(prefix, budget, |remaining| {
                if full.len() <= remaining.max_bytes {
                    ToolPresentation::complete(full.clone())
                } else {
                    present_read_records(*first, records, *next_offset, remaining)
                }
            }),
            Self::List {
                prefix,
                page,
                display_root,
                ..
            } => present_prefixed(prefix, budget, |remaining| {
                page.present(remaining.max_bytes, display_root)
            }),
            Self::Search {
                prefix,
                full,
                page,
                display_root,
            } => present_prefixed(prefix, budget, |remaining| {
                if full.len() <= remaining.max_bytes {
                    ToolPresentation::complete(full.clone())
                } else {
                    page.present(remaining.max_bytes, display_root)
                }
            }),
            Self::CodeIntel {
                prefix,
                presentation,
            } => present_prefixed(prefix, budget, |remaining| presentation.present(remaining)),
        }
    }

    pub(crate) fn with_prefix(mut self, prefix: String) -> Self {
        if prefix.is_empty() {
            return self;
        }
        match &mut self {
            Self::Read {
                prefix: current, ..
            }
            | Self::List {
                prefix: current, ..
            }
            | Self::Search {
                prefix: current, ..
            }
            | Self::CodeIntel {
                prefix: current, ..
            } => current.push_str(&prefix),
        }
        self
    }

    pub(crate) fn replace_prefix(mut self, from: String, to: String) -> Self {
        match &mut self {
            Self::Read { prefix, .. }
            | Self::List { prefix, .. }
            | Self::Search { prefix, .. }
            | Self::CodeIntel { prefix, .. } => {
                if !from.is_empty() && prefix.starts_with(&from) {
                    prefix.drain(..from.len());
                }
                if !to.is_empty() {
                    prefix.insert_str(0, &to);
                }
            }
        }
        self
    }
}

fn present_prefixed(
    prefix: &str,
    budget: PresentationBudget,
    present: impl FnOnce(PresentationBudget) -> ToolPresentation,
) -> ToolPresentation {
    let remaining = PresentationBudget {
        max_bytes: budget.max_bytes.saturating_sub(prefix.len()),
    };
    let mut result = present(remaining);
    if !prefix.is_empty() {
        result.text.insert_str(0, prefix);
    }
    result
}

/// Largest count in `0..=len` whose projection `fits`, by binary search: a
/// longer prefix never renders shorter than a shorter one. Zero when none does.
pub(super) fn fit_count(len: usize, fits: impl Fn(usize) -> bool) -> usize {
    let mut low = 0;
    let mut high = len;
    while low < high {
        let count = low + (high - low).div_ceil(2);
        if fits(count) {
            low = count;
        } else {
            high = count - 1;
        }
    }
    low
}

fn present_read_records(
    first: usize,
    records: &[String],
    next_offset: Option<usize>,
    budget: PresentationBudget,
) -> ToolPresentation {
    let render = |count: usize| {
        let mut text = records[..count].concat();
        let needs_continuation = count < records.len() || next_offset.is_some();
        if needs_continuation {
            let cursor = first.saturating_add(count);
            let last = cursor.saturating_sub(1);
            if !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&format!(
                "[showing lines {first}-{last}; more content available; pass \"offset\": {cursor} for the next page]"
            ));
            if let Some(next) = next_offset {
                debug_assert_eq!(next, first.saturating_add(records.len()));
            }
        }
        text
    };
    let total_raw: usize = records.iter().map(String::len).sum();
    if total_raw <= budget.max_bytes {
        let full = render(records.len());
        if full.len() <= budget.max_bytes {
            return ToolPresentation {
                text: full,
                delivered_records: records.len(),
                complete: next_offset.is_none(),
                oversized_record: false,
            };
        }
    }
    // The probes need only the length a prefix would render to: record bytes
    // are summed once and the notice is formatted alone, instead of building
    // the whole prefix again for every step of the search.
    let mut prefix_bytes = Vec::with_capacity(records.len() + 1);
    prefix_bytes.push(0usize);
    for record in records {
        prefix_bytes.push(prefix_bytes[prefix_bytes.len() - 1] + record.len());
    }
    let rendered_len = |count: usize| {
        let mut length = prefix_bytes[count];
        if count < records.len() || next_offset.is_some() {
            let cursor = first.saturating_add(count);
            let last = cursor.saturating_sub(1);
            let ends_with_newline = records[..count]
                .iter()
                .rev()
                .find(|record| !record.is_empty())
                .is_some_and(|record| record.ends_with('\n'));
            length += usize::from(!ends_with_newline);
            length += format!(
                "[showing lines {first}-{last}; more content available; pass \"offset\": {cursor} for the next page]"
            )
            .len();
        }
        length
    };
    let low = fit_count(records.len(), |count| {
        rendered_len(count) <= budget.max_bytes
    });
    let mut text = render(low);
    debug_assert_eq!(text.len(), rendered_len(low));
    if low == 0 {
        text.push_str(&format!(
            "\n[line and continuation exceed presentation budget; no line delivered; pass \"offset\": {first} or request a narrower page; a line this long is reached by searching for a distinctive substring of it, or by slicing it with shell; not safe for patch.expected]"
        ));
    }
    ToolPresentation {
        text,
        delivered_records: low,
        complete: false,
        oversized_record: low == 0,
    }
}

impl CodeIntelPresentation {
    /// Seals the presentation: the complete text is the rendering of every
    /// record, so no second renderer can drift from the budgeted one.
    pub(crate) fn sealed(mut self) -> Self {
        self.full = self.render(self.records.len());
        self
    }

    /// Text for the first `count` records: header, notes, records (group
    /// lines once per run), trailer, continuation or omission notice, meta.
    pub(crate) fn render(&self, count: usize) -> String {
        let mut lines = vec![self.header_for_count(count)];
        lines.extend(self.notes.iter().cloned());
        let mut group = None;
        for record in &self.records[..count] {
            if record.group.is_some() && record.group != group {
                lines.extend(record.group.clone());
            }
            group.clone_from(&record.group);
            lines.push(record.text.clone());
        }
        lines.extend(self.trailer.iter().cloned());
        if let Some(continuation) = self.continuation_for_count(count) {
            lines.push(continuation);
        }
        if count < self.records.len() && self.continuation.is_none() {
            lines.push(if count == 0 {
                "[semantic item and metadata exceed presentation budget; no item delivered; request a narrower page; not safe for patch.expected]".into()
            } else {
                "[semantic items omitted by presentation budget; request a narrower page; not safe for patch.expected]".into()
            });
        }
        if !self.meta.is_empty() {
            lines.push(self.meta.clone());
        }
        lines.retain(|line| !line.is_empty());
        lines.join("\n")
    }

    fn present(&self, budget: PresentationBudget) -> ToolPresentation {
        if self.full.len() <= budget.max_bytes {
            return ToolPresentation::complete(self.full.clone());
        }
        // `full` is `render(records.len())` (see `sealed`) and did not fit above.
        let rendered_len = self.rendered_len_fn();
        let low = fit_count(self.records.len(), |count| {
            rendered_len(count) <= budget.max_bytes
        });
        let mut text = self.render(low);
        debug_assert_eq!(text.len(), rendered_len(low));
        if low == 0 && self.records.is_empty() {
            text.push_str("\n[semantic item and metadata exceed presentation budget; no item delivered; request a narrower page; not safe for patch.expected]");
        }
        ToolPresentation {
            text,
            delivered_records: low,
            complete: false,
            oversized_record: low == 0,
        }
    }

    /// `|count| render(count).len()` without building the text: the record
    /// lines (with their group lines, as `render` emits them) are summed once,
    /// and each probe formats only the count-dependent header, continuation
    /// and omission lines.
    fn rendered_len_fn(&self) -> impl Fn(usize) -> usize + '_ {
        // (bytes, lines) of the non-empty lines `render` keeps.
        fn add(total: &mut (usize, usize), line: &str) {
            if !line.is_empty() {
                total.0 += line.len();
                total.1 += 1;
            }
        }
        let mut records = Vec::with_capacity(self.records.len() + 1);
        records.push((0usize, 0usize));
        let mut group: Option<&String> = None;
        for record in &self.records {
            let mut total = records[records.len() - 1];
            if record.group.is_some() && record.group.as_ref() != group {
                add(&mut total, record.group.as_deref().unwrap_or_default());
            }
            group = record.group.as_ref();
            add(&mut total, &record.text);
            records.push(total);
        }
        let mut fixed = (0usize, 0usize);
        for line in self.notes.iter().chain(&self.trailer) {
            add(&mut fixed, line);
        }
        add(&mut fixed, &self.meta);
        move |count| {
            let mut total = (records[count].0 + fixed.0, records[count].1 + fixed.1);
            add(&mut total, &self.header_for_count(count));
            if let Some(continuation) = self.continuation_for_count(count) {
                add(&mut total, &continuation);
            }
            if count < self.records.len() && self.continuation.is_none() {
                add(
                    &mut total,
                    if count == 0 {
                        "[semantic item and metadata exceed presentation budget; no item delivered; request a narrower page; not safe for patch.expected]"
                    } else {
                        "[semantic items omitted by presentation budget; request a narrower page; not safe for patch.expected]"
                    },
                );
            }
            total.0 + total.1.saturating_sub(1)
        }
    }

    fn header_for_count(&self, count: usize) -> String {
        match &self.header_kind {
            CodeIntelHeaderKind::Static => self.header.clone(),
            CodeIntelHeaderKind::References {
                symbol,
                total,
                file_count,
                completeness,
            } => match symbol {
                Some(symbol) => format!(
                    "code_intel references: {symbol} - {count} of {total} across {file_count} file(s) | {completeness}"
                ),
                None => format!(
                    "code_intel references: {count} of {total} across {file_count} file(s) | {completeness}"
                ),
            },
            CodeIntelHeaderKind::Symbols {
                document,
                query,
                total,
            } => match (document, total) {
                (true, Some(total)) => format!(
                    "code_intel action=symbol (document): {} of {} shown",
                    count, total
                ),
                (true, None) => format!("code_intel action=symbol (document): {count} shown"),
                (false, Some(total)) => format!(
                    "code_intel action=symbol (workspace): {} - {} of {} shown",
                    query.as_deref().unwrap_or(""), count, total
                ),
                (false, None) => format!(
                    "code_intel action=symbol (workspace): {} - {count} shown",
                    query.as_deref().unwrap_or("")
                ),
            },
            CodeIntelHeaderKind::Diagnostics { published, total } => {
                let counts = match total {
                    Some(total) => format!("{count} shown of {total}"),
                    None => format!("{count} shown; total unknown"),
                };
                if *published {
                    format!("code_intel diagnostics (published cache): {counts}")
                } else {
                    format!("code_intel diagnostics: {counts}")
                }
            }
        }
    }

    fn continuation_for_count(&self, count: usize) -> Option<String> {
        let continuation = self.continuation.as_ref()?;
        let trimmed = count < self.records.len();
        let next = match continuation.next_offset {
            Some(offset) => Some(
                offset
                    .saturating_sub(self.records.len())
                    .saturating_add(count),
            ),
            None if trimmed => continuation
                .offset
                .map(|offset| offset.saturating_add(count)),
            None => None,
        };
        let mut parts = Vec::new();
        if let Some(next) = next {
            parts.push(match continuation.revision {
                Some(revision) => format!(
                    "more results; pass \"offset\": {next}, \"revision\": {revision} for the next page"
                ),
                None => format!("more results; pass \"offset\": {next} for the next page"),
            });
        } else if (trimmed || continuation.has_more) && continuation.scan_notice.is_none() {
            parts.push("more results omitted".into());
        }
        if let Some(notice) = &continuation.scan_notice {
            parts.push(notice.clone());
        }
        (!parts.is_empty()).then(|| parts.join("\n"))
    }
}

pub(crate) fn present_unstructured(
    name: &str,
    output: &str,
    budget: PresentationBudget,
) -> ToolPresentation {
    if output.len() <= budget.max_bytes {
        return ToolPresentation::complete(output);
    }
    if budget.max_bytes == 0 {
        return ToolPresentation::omitted(
            "[tool result omitted by aggregate presentation budget; raw result retained separately]",
        );
    }
    if matches!(name, "shell" | "codemode" | "batch_code") {
        // Account for the truncation marker bytes up front so the presented
        // output never exceeds `budget.max_bytes`.
        let max_marker_len = format!(
            "\n[truncated {} bytes by result limit; model sees first {} and last {} bytes]\n",
            output.len(),
            budget.max_bytes,
            budget.max_bytes
        )
        .len();
        let content_budget = budget.max_bytes.saturating_sub(max_marker_len);
        if content_budget == 0 {
            const SHORT_NOTICE: &str = "[truncated by result limit]";
            if SHORT_NOTICE.len() <= budget.max_bytes || output.len() <= SHORT_NOTICE.len() {
                return ToolPresentation::bounded(SHORT_NOTICE.to_owned(), 0, false);
            }
            let mut end = budget.max_bytes.min(output.len());
            while end > 0 && !output.is_char_boundary(end) {
                end -= 1;
            }
            return ToolPresentation::bounded(output[..end].to_owned(), 0, false);
        }
        let head_target = content_budget / 2 + content_budget % 2;
        let tail_target = content_budget.saturating_sub(head_target);
        let mut head_end = head_target.min(output.len());
        while head_end > 0 && !output.is_char_boundary(head_end) {
            head_end -= 1;
        }
        let mut tail_start = output.len().saturating_sub(tail_target);
        while tail_start < output.len() && !output.is_char_boundary(tail_start) {
            tail_start += 1;
        }
        let tail_bytes = output.len().saturating_sub(tail_start);
        let discarded_bytes = output
            .len()
            .saturating_sub(head_end.saturating_add(tail_bytes));
        let text = format!(
            "{}\n[truncated {discarded_bytes} bytes by result limit; model sees first {head_end} and last {tail_bytes} bytes]\n{}",
            &output[..head_end],
            &output[tail_start..]
        );
        return ToolPresentation::bounded(text, 0, false);
    }
    let marker = "\n[tool result truncated by aggregate presentation budget; omitted content is not a complete record]";
    let mut end = budget
        .max_bytes
        .saturating_sub(marker.len())
        .min(output.len());
    while end > 0 && !output.is_char_boundary(end) {
        end -= 1;
    }
    ToolPresentation::bounded(format!("{}{marker}", &output[..end]), 0, false)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DependencyKind {
    File,
    Directory,
}

impl DependencyKind {
    pub(crate) const fn as_debug_bytes(self) -> &'static [u8] {
        match self {
            Self::File => b"File",
            Self::Directory => b"Directory",
        }
    }
}

fn fmt_u64_stack(mut value: u64, buf: &mut [u8; 20]) -> &[u8] {
    let mut idx = buf.len();
    loop {
        idx -= 1;
        buf[idx] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    &buf[idx..]
}

fn fmt_u128_stack(mut value: u128, buf: &mut [u8; 39]) -> &[u8] {
    let mut idx = buf.len();
    loop {
        idx -= 1;
        buf[idx] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    &buf[idx..]
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct FastStamp {
    pub(crate) kind: DependencyKind,
    pub(crate) len: u64,
    pub(crate) modified_nanos: Option<u128>,
    pub(crate) file_id: Option<String>,
    pub(crate) operation_digest: Option<String>,
}

impl FastStamp {
    pub(crate) fn from_file(
        kind: DependencyKind,
        file: &File,
        metadata: &Metadata,
        operation_digest: Option<String>,
    ) -> Self {
        Self {
            kind,
            len: metadata.len(),
            modified_nanos: metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|duration| duration.as_nanos()),
            file_id: file_identity(file, metadata),
            operation_digest,
        }
    }

    pub(crate) fn from_metadata(
        kind: DependencyKind,
        metadata: &Metadata,
        operation_digest: Option<String>,
    ) -> Option<Self> {
        let file_id = metadata_file_identity(metadata)?;
        Some(Self {
            kind,
            len: metadata.len(),
            modified_nanos: metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|duration| duration.as_nanos()),
            file_id: Some(file_id),
            operation_digest,
        })
    }

    pub(crate) fn from_cached_version(version: &crate::project_index::CachedFileVersion) -> Self {
        Self {
            kind: DependencyKind::File,
            len: version.len,
            modified_nanos: version
                .modified
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|duration| duration.as_nanos()),
            file_id: version.fast_stamp_file_id(),
            operation_digest: None,
        }
    }

    pub(crate) fn observed_directory(entry_count: usize, digest: String) -> Self {
        Self {
            kind: DependencyKind::Directory,
            len: u64::try_from(entry_count).unwrap_or(u64::MAX),
            modified_nanos: None,
            file_id: None,
            operation_digest: Some(digest),
        }
    }

    pub(crate) fn digest(&self) -> String {
        let mut len_buf = [0u8; 20];
        let mut mod_buf = [0u8; 39];
        hash_fields(&[
            b"slim-fast-stamp-v1",
            self.kind.as_debug_bytes(),
            fmt_u64_stack(self.len, &mut len_buf),
            fmt_u128_stack(self.modified_nanos.unwrap_or_default(), &mut mod_buf),
            self.file_id.as_deref().unwrap_or("").as_bytes(),
            self.operation_digest.as_deref().unwrap_or("").as_bytes(),
        ])
    }

    pub(crate) fn comparison_digest(&self) -> Option<String> {
        if self.kind == DependencyKind::Directory {
            return Some(self.digest());
        }
        if self.modified_nanos.is_none() && self.file_id.is_none() {
            return None;
        }
        let mut len_buf = [0u8; 20];
        let mut mod_buf = [0u8; 39];
        Some(hash_fields(&[
            b"slim-fast-file-identity-v1",
            fmt_u64_stack(self.len, &mut len_buf),
            fmt_u128_stack(self.modified_nanos.unwrap_or_default(), &mut mod_buf),
            self.file_id.as_deref().unwrap_or("").as_bytes(),
        ]))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DependencyObservation {
    pub(crate) path: PathBuf,
    pub(crate) stamp: FastStamp,
}

/// Identity of an observed dependency: kind plus normalized path.
pub(crate) fn dependency_key(kind: DependencyKind, path: &Path) -> String {
    let kind = match kind {
        DependencyKind::File => "file",
        DependencyKind::Directory => "directory",
    };
    format!("{kind}:{}", path_identity(path))
}

impl DependencyObservation {
    pub(crate) fn key(&self) -> String {
        dependency_key(self.stamp.kind, &self.path)
    }

    pub(crate) fn stamp_matches_fast(&self) -> bool {
        if self.stamp.kind == DependencyKind::File {
            let Ok(metadata) = std::fs::metadata(&self.path) else {
                return false;
            };
            let Some(expected_file_id) = self.stamp.file_id.as_deref() else {
                return false;
            };
            let Some(expected_modified) = self.stamp.modified_nanos else {
                return false;
            };
            if metadata.len() != self.stamp.len {
                return false;
            }
            let modified_nanos = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|duration| duration.as_nanos());
            if modified_nanos != Some(expected_modified) {
                return false;
            }
            if let Some(matches) = metadata_matches_file_id(&metadata, expected_file_id) {
                return matches;
            }
            return self.stamp_matches();
        }
        let Ok(metadata) = std::fs::metadata(&self.path) else {
            return false;
        };
        let modified_nanos = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_nanos());
        modified_nanos == self.stamp.modified_nanos && self.stamp.modified_nanos.is_some()
    }

    pub(crate) fn stamp_matches(&self) -> bool {
        if self.stamp.kind == DependencyKind::File {
            let Ok(file) = File::open(&self.path) else {
                return false;
            };
            if verify_opened_path(&file, &self.path).is_err() {
                return false;
            }
            let Ok(metadata) = file.metadata() else {
                return false;
            };
            let current = FastStamp::from_file(DependencyKind::File, &file, &metadata, None);
            return self.stamp.file_id.is_some()
                && self.stamp.modified_nanos.is_some()
                && current.file_id == self.stamp.file_id
                && current.len == self.stamp.len
                && current.modified_nanos == self.stamp.modified_nanos;
        }
        let Ok(metadata) = std::fs::metadata(&self.path) else {
            return false;
        };
        let modified_nanos = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_nanos());
        modified_nanos == self.stamp.modified_nanos && self.stamp.modified_nanos.is_some()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct MutationObservation {
    pub(crate) path: PathBuf,
    pub(crate) before_content_digest: Option<String>,
    pub(crate) after: FastStamp,
}

impl MutationObservation {
    pub(crate) fn changed(&self) -> bool {
        self.before_content_digest.as_deref() != self.after.operation_digest.as_deref()
    }
}

#[derive(Clone, Debug)]
pub(crate) enum PreparedToolArguments {
    Read {
        offset: usize,
        /// `None` when the model omitted the limit: the default first page may
        /// widen to a full-file read. `Some` is always honored literally.
        max_lines: Option<usize>,
        outline: bool,
        raw: bool,
        ranges: Vec<(usize, usize)>,
        symbols: Vec<String>,
    },
    List {
        offset: usize,
        max_entries: usize,
        cursor: Option<String>,
    },
    Search {
        patterns: Vec<String>,
        context_lines: usize,
        offset: usize,
        max_hits: usize,
        cursor: Option<String>,
        glob: Option<String>,
    },
    Write {
        content: String,
        expected: Option<String>,
        then_run: Option<Box<PreparedToolInvocation>>,
    },
    Patch {
        edits: Vec<super::patch::Edit>,
        extra_files: Vec<(PathBuf, Vec<super::patch::Edit>)>,
        rollback_on_check_fail: bool,
        then_run: Option<Box<PreparedToolInvocation>>,
    },
    Shell {
        command: String,
        args: Option<Vec<String>>,
        timeout_ms: u64,
        yield_ms: u64,
        stdin: bool,
        no_cache: bool,
    },
    CodeIntel(CodeIntelRequest),
    External,
}

impl PreparedToolArguments {
    pub(crate) fn is_diagnostics(&self) -> bool {
        matches!(self, Self::CodeIntel(CodeIntelRequest::Diagnostics(_)))
    }
}

#[derive(Clone, Debug)]
pub(crate) struct PreparedToolInvocation {
    pub(crate) mode: OperatingMode,
    pub(crate) name: String,
    pub(crate) arguments: PreparedToolArguments,
    /// Short, non-sensitive notes about compatibility transforms applied while
    /// admitting the call (for example an alias or a bounded context value).
    pub(crate) admission_notes: Vec<String>,
    pub(crate) canonical_workspace: PathBuf,
    pub(crate) target_paths: Vec<PathBuf>,
    pub(crate) spec: Option<ToolOperationalSpec>,
    pub(crate) canonical_fingerprint: String,
    pub(crate) error: Option<String>,
    /// The call was rejected by deterministic argument admission before any
    /// executor could run. Workspace/path resolution failures intentionally do
    /// not set this bit because their effects remain unclassified.
    pub(crate) structural_rejection: bool,
}

impl PreparedToolInvocation {
    pub(crate) fn reusable_evidence(&self) -> bool {
        self.error.is_none()
            && self.spec.is_some_and(|spec| {
                spec.cacheability == ToolCacheability::Evidence
                    && spec.replay_policy == ToolReplayPolicy::EquivalentEvidence
                    && spec.effect_class == ToolEffectClass::SnapshotRead
            })
    }

    /// A patch whose every edit only retunes numeric literals or hex colours.
    pub(crate) fn is_tuning_patch(&self) -> bool {
        match &self.arguments {
            PreparedToolArguments::Patch {
                edits,
                extra_files,
                ..
            } => {
                let mut has_any = false;
                let all_tuning = edits
                    .iter()
                    .chain(extra_files.iter().flat_map(|(_, file_edits)| file_edits.iter()))
                    .all(|(expected, replacement, _)| {
                        has_any = true;
                        super::patch::tuning_only_edit(expected, replacement)
                    });
                has_any && all_tuning
            }
            _ => false,
        }
    }

    /// Refuses the call before any executor runs, as argument admission does.
    pub(crate) fn reject(&mut self, message: &str) {
        self.error = Some(message.to_owned());
        self.structural_rejection = self.spec.is_some();
    }

    #[cfg(test)]
    pub(crate) fn new(
        mode: OperatingMode,
        cwd: &Path,
        name: &str,
        raw_arguments: &str,
        native_spec: Option<ToolOperationalSpec>,
    ) -> Self {
        let workspace = canonical_workspace(cwd);
        Self::from_workspace(mode, cwd, &workspace, name, raw_arguments, native_spec)
    }

    pub(crate) fn from_workspace(
        mode: OperatingMode,
        cwd: &Path,
        workspace: &Result<PathBuf, String>,
        name: &str,
        raw_arguments: &str,
        native_spec: Option<ToolOperationalSpec>,
    ) -> Self {
        Self::from_workspace_with_mcp_images(
            mode,
            cwd,
            workspace,
            name,
            raw_arguments,
            native_spec,
            None,
        )
    }

    pub(crate) fn from_workspace_with_mcp_images(
        mode: OperatingMode,
        cwd: &Path,
        workspace: &Result<PathBuf, String>,
        name: &str,
        raw_arguments: &str,
        native_spec: Option<ToolOperationalSpec>,
        allowed_mcp_images: Option<&Mutex<HashSet<PathBuf>>>,
    ) -> Self {
        let parsed_arguments = serde_json::from_str::<Value>(raw_arguments)
            .map_err(|error| format!("invalid tool arguments: {error}"));
        Self::from_workspace_value_with_mcp_images(
            mode,
            cwd,
            workspace,
            name,
            parsed_arguments,
            native_spec,
            allowed_mcp_images,
        )
    }

    pub(crate) fn from_workspace_value_with_mcp_images(
        mode: OperatingMode,
        cwd: &Path,
        workspace: &Result<PathBuf, String>,
        name: &str,
        parsed_arguments: Result<Value, String>,
        native_spec: Option<ToolOperationalSpec>,
        allowed_mcp_images: Option<&Mutex<HashSet<PathBuf>>>,
    ) -> Self {
        let (canonical_workspace, workspace_error) = match workspace {
            Ok(workspace) => (workspace.clone(), None),
            Err(message) => (absolute_fallback(cwd), Some(message.clone())),
        };
        let (mut arguments, mut error) = match parsed_arguments {
            Ok(arguments) => (arguments, None),
            Err(message) => (Value::Null, Some(message)),
        };
        let mut structural_rejection = error.is_some();
        if error.is_none() {
            error = workspace_error;
        }
        let mut target_paths = Vec::new();
        let mut admission_notes = Vec::new();
        if error.is_none() {
            if let Err(message) = materialize_defaults_and_paths(
                name,
                &canonical_workspace,
                &mut arguments,
                &mut target_paths,
                &mut admission_notes,
                allowed_mcp_images,
            ) {
                error = Some(message);
                structural_rejection =
                    !is_unclassifiable_preparation_error(error.as_deref().unwrap_or_default());
            }
        }
        let typed_arguments = if error.is_none() {
            match typed_arguments(
                mode,
                name,
                &mut arguments,
                &canonical_workspace,
                &target_paths,
                &mut admission_notes,
            ) {
                Ok(arguments) => arguments,
                Err(message) => {
                    error = Some(message);
                    structural_rejection = true;
                    PreparedToolArguments::External
                }
            }
        } else {
            PreparedToolArguments::External
        };
        // Identity and operational classification are derived only after the
        // admission/typing pass.  This keeps clamped, filtered and aliased
        // values aligned across execution, scheduling and fingerprints.
        let spec = effective_spec(native_spec, name, &arguments);
        let canonical_fingerprint = hash_prepared_call(name, &arguments, spec);
        // Only calls with a known operational contract can be classified as a
        // deterministic rejection. Unknown/external envelopes retain the
        // existing unclassifiable path even when their JSON is malformed.
        structural_rejection &= spec.is_some();
        Self {
            mode,
            name: name.to_owned(),
            arguments: typed_arguments,
            admission_notes,
            canonical_workspace,
            target_paths,
            spec,
            canonical_fingerprint,
            error,
            structural_rejection,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ToolExecutionReceipt {
    pub(crate) effects_uncertain: bool,
    pub(crate) dependencies: Vec<DependencyObservation>,
    pub(crate) mutations: Vec<MutationObservation>,
    pub(crate) modified_paths: Vec<PathBuf>,
    pub(crate) revision_before: u64,
    pub(crate) revision_after: u64,
    // Measured evidence read by tests and the performance harness only.
    #[cfg_attr(not(test), expect(dead_code))]
    pub(crate) bytes_read: u64,
    pub(crate) execution_us: u64,
    pub(crate) finalization_us: u64,
    pub(crate) synced_text: Option<crate::codeintel::CodeIntelFileUpdate>,
    /// Display diff of a successful patch; emitted as `ToolEditApplied`.
    pub(crate) edit_diff: Option<crate::ToolEditDiff>,
    pub(crate) process: Option<crate::process::ProcessExecutionFacts>,
    pub(crate) fused_shell: Option<Box<(PreparedToolInvocation, ToolResult)>>,
    pub(crate) presentation: Option<ToolPresentationSource>,
}

impl ToolExecutionReceipt {
    pub(crate) fn unobserved(revision_before: u64, revision_after: u64, execution_us: u64) -> Self {
        Self {
            dependencies: Vec::new(),
            mutations: Vec::new(),
            modified_paths: Vec::new(),
            effects_uncertain: false,
            revision_before,
            revision_after,
            bytes_read: 0,
            execution_us,
            finalization_us: 0,
            synced_text: None,
            edit_diff: None,
            process: None,
            fused_shell: None,
            presentation: None,
        }
    }
}

#[derive(Debug)]
pub(crate) struct ToolExecutionError {
    pub(crate) effects_uncertain: bool,
    pub(crate) error: ToolError,
    pub(crate) context: Option<String>,
    pub(crate) dependencies: Vec<DependencyObservation>,
    pub(crate) mutations: Vec<MutationObservation>,
    pub(crate) bytes_read: u64,
}

impl ToolExecutionError {
    pub(crate) fn observed(
        error: ToolError,
        dependencies: Vec<DependencyObservation>,
        bytes_read: u64,
    ) -> Self {
        Self {
            error,
            effects_uncertain: false,
            context: None,
            dependencies,
            mutations: Vec::new(),
            bytes_read,
        }
    }
}

impl From<ToolError> for ToolExecutionError {
    fn from(error: ToolError) -> Self {
        Self::observed(error, Vec::new(), 0)
    }
}

impl From<std::io::Error> for ToolExecutionError {
    fn from(error: std::io::Error) -> Self {
        ToolError::from(error).into()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ToolExecutionOutcome {
    pub(crate) result: ToolResult,
    pub(crate) receipt: ToolExecutionReceipt,
}

pub(crate) fn digest_bytes(domain: &[u8], bytes: &[u8]) -> String {
    hash_fields(&[domain, bytes])
}

pub(crate) fn hash_fields(fields: &[&[u8]]) -> String {
    let mut hasher = Sha256::new();
    for field in fields {
        hash_field(&mut hasher, field);
    }
    hex_digest(hasher.finalize())
}

fn hash_field(hasher: &mut Sha256, field: &[u8]) {
    hasher.update(u64::try_from(field.len()).unwrap_or(u64::MAX).to_be_bytes());
    hasher.update(field);
}

pub(crate) fn hex_digest(bytes: impl AsRef<[u8]>) -> String {
    let bytes = bytes.as_ref();
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(char::from(HEX[usize::from(byte >> 4)]));
        output.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    output
}

pub(crate) fn canonical_workspace(cwd: &Path) -> Result<PathBuf, String> {
    use std::collections::HashMap;
    use std::sync::{LazyLock, RwLock};
    const MAX_ENTRIES: usize = 64;
    static CACHE: LazyLock<RwLock<HashMap<PathBuf, PathBuf>>> =
        LazyLock::new(|| RwLock::new(HashMap::new()));
    let key = if cwd.is_absolute() {
        cwd.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(root) => root.join(cwd),
            Err(_) => {
                return cwd
                    .canonicalize()
                    .map_err(|error| format!("workspace root cannot be resolved: {error}"));
            }
        }
    };
    if let Ok(guard) = CACHE.read() {
        if let Some(hit) = guard.get(&key) {
            return Ok(hit.clone());
        }
    }
    let resolved = key
        .canonicalize()
        .map_err(|error| format!("workspace root cannot be resolved: {error}"))?;
    if let Ok(mut guard) = CACHE.write() {
        if guard.len() >= MAX_ENTRIES {
            guard.clear();
        }
        guard.insert(key, resolved.clone());
    }
    Ok(resolved)
}

fn absolute_fallback(cwd: &Path) -> PathBuf {
    if cwd.is_absolute() {
        cwd.to_path_buf()
    } else {
        std::env::current_dir().map_or_else(|_| cwd.to_path_buf(), |root| root.join(cwd))
    }
}

fn is_unclassifiable_preparation_error(message: &str) -> bool {
    message.starts_with("workspace root cannot be resolved:")
        || message.starts_with("path cannot be resolved:")
        || message == "path escapes the workspace"
}

fn resolve_allowed_mcp_image_path(
    path: &str,
    allowed_mcp_images: Option<&Mutex<HashSet<PathBuf>>>,
) -> Option<PathBuf> {
    let allowlist = allowed_mcp_images?;
    let raw = Path::new(path);
    if !raw.is_absolute() {
        return None;
    }
    let canonical = std::fs::canonicalize(raw).ok()?;
    super::lock_mutex(allowlist)
        .contains(&canonical)
        .then_some(canonical)
}

fn materialize_defaults_and_paths(
    tool_name: &str,
    cwd: &Path,
    arguments: &mut Value,
    target_paths: &mut Vec<PathBuf>,
    admission_notes: &mut Vec<String>,
    allowed_mcp_images: Option<&Mutex<HashSet<PathBuf>>>,
) -> Result<(), String> {
    let object = arguments
        .as_object_mut()
        .ok_or_else(|| "tool arguments must be a JSON object".to_owned())?;
    normalize_argument_aliases(tool_name, object, admission_notes)?;
    decode_json_string_fields(tool_name, object, admission_notes);
    coerce_integer_fields(tool_name, object, admission_notes);
    if tool_name == "patch" {
        if let Some(edits) = object.get_mut("edits").filter(|edits| edits.is_object()) {
            let edit = edits.take();
            *edits = Value::Array(vec![edit]);
            admission_notes.push("patch single edit normalized to edits array".into());
        }
        if let Some(files) = object.get_mut("files").and_then(Value::as_array_mut) {
            for entry in files {
                if let Some(edits) = entry
                    .as_object_mut()
                    .and_then(|map| map.get_mut("edits"))
                    .filter(|edits| edits.is_object())
                {
                    let edit = edits.take();
                    *edits = Value::Array(vec![edit]);
                }
            }
        }
    }
    reject_unknown_native_fields(tool_name, object)?;
    match tool_name {
        "read" => {
            insert_default(object, "offset", Value::from(1));
            normalize_read_lines_alias(object, admission_notes)?;
            // `max_lines` is deliberately not materialized: an absent limit and
            // an explicit DEFAULT_MAX_READ_LINES request are different calls.
        }
        "list" => {
            insert_default_path(object, ".")?;
            insert_default(object, "offset", Value::from(1));
            insert_default(
                object,
                "max_entries",
                Value::from(u64::try_from(DEFAULT_MAX_ENTRIES).unwrap_or(u64::MAX)),
            );
            normalize_cursor(object, "list", admission_notes)?;
        }
        "search" => {
            normalize_search_limit_alias(object, admission_notes)?;
            insert_default(object, "context_lines", Value::from(0));
            insert_default_path(object, ".")?;
            insert_default(object, "offset", Value::from(1));
            insert_default(
                object,
                "max_hits",
                Value::from(u64::try_from(DEFAULT_MAX_HITS).unwrap_or(u64::MAX)),
            );
            // A present field with the wrong type is rejected rather than
            // silently treated as omitted; so is the ambiguous pair.
            if object
                .get("query")
                .is_some_and(|value| !value.is_null() && value.as_str().is_none())
            {
                return Err("search query must be a string".into());
            }
            if object
                .get("patterns")
                .is_some_and(|value| !value.is_null() && value.as_array().is_none())
            {
                return Err("search patterns must be an array of strings".into());
            }
            match (has_search_query(object), has_search_patterns(object)) {
                (false, false) => {
                    return Err("search requires exactly one of query or patterns".into());
                }
                (true, true) => {
                    let Some(query) = object["query"].as_str().map(str::to_owned) else {
                        return Err("search requires exactly one of query or patterns".into());
                    };
                    // Collapse only a literal duplicate spelling of the same
                    // term; any other combination would silently drop terms.
                    let duplicate = object["patterns"].as_array().is_some_and(|patterns| {
                        !patterns.is_empty()
                            && patterns
                                .iter()
                                .all(|value| value.as_str() == Some(query.as_str()))
                    });
                    if !duplicate {
                        return Err("search requires exactly one of query or patterns".into());
                    }
                    object.remove("query");
                    object.remove("patterns");
                    object.insert("patterns".into(), Value::Array(vec![Value::from(query)]));
                }
                (true, false) => {
                    let Some(query) = object.remove("query") else {
                        return Err("search requires exactly one of query or patterns".into());
                    };
                    object.remove("patterns");
                    object.insert("patterns".into(), Value::Array(vec![query]));
                }
                (false, true) => {
                    object.remove("query");
                }
            }
            normalize_cursor(object, "search", admission_notes)?;
        }
        "code_intel" => {
            insert_default(object, "include_info", Value::Bool(false));
            insert_default(
                object,
                "max_results",
                Value::from(u64::try_from(DEFAULT_CODE_INTEL_LIMIT).unwrap_or(u64::MAX)),
            );
        }
        "shell" => {
            insert_default(
                object,
                "timeout_ms",
                Value::from(super::DEFAULT_SHELL_TIMEOUT_MS),
            );
            insert_default(object, "yield_ms", Value::from(DEFAULT_SHELL_YIELD_MS));
            insert_default(object, "background", Value::from(false));
            insert_default(object, "stdin", Value::from(false));
            if object.get("args").is_some_and(Value::is_null) {
                object.remove("args");
            }
        }
        "write" if object.get("expected").is_some_and(Value::is_null) => {
            // `null` is the documented create/observed-precondition spelling;
            // it has the same effective meaning as an omitted expected value.
            object.remove("expected");
        }
        "patch"
            if object.get("path").is_none()
                && object.get("edits").is_none()
                && object.get("expected").is_none()
                && object.get("replacement").is_none() =>
        {
            if let Some(files) = object.get_mut("files") {
                let array = files
                    .as_array_mut()
                    .ok_or("patch files must be an array of {path, edits} objects")?;
                if array.is_empty() || array.len() > 16 {
                    return Err("patch files must contain 1..=16 entries".into());
                }
                let first = array.remove(0);
                let mut first_obj = first
                    .as_object()
                    .cloned()
                    .ok_or("each patch files entry must be an object with path and edits")?;
                let first_path = first_obj
                    .remove("path")
                    .ok_or("each patch files entry needs string field `path`")?;
                let first_edits = first_obj
                    .remove("edits")
                    .ok_or("each patch files entry needs `edits`")?;
                if array.is_empty() {
                    object.remove("files");
                }
                object.insert("path".into(), first_path);
                object.insert("edits".into(), first_edits);
                admission_notes
                    .push("patch standalone files promoted first entry to path/edits".into());
            }
        }
        _ => {}
    }
    let required_path = matches!(tool_name, "read" | "list" | "search" | "write" | "patch");
    let optional_code_intel_path = tool_name == "code_intel"
        && object
            .get("path")
            .and_then(Value::as_str)
            .is_some_and(|path| !path.is_empty());
    if required_path || optional_code_intel_path {
        let path = object
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| "missing required string field `path`".to_owned())?;
        if path.is_empty() {
            return Err("path must not be empty".to_owned());
        }
        let spelled = workspace_relative_spelling(cwd, path);
        if spelled.is_some() {
            admission_notes.push(
                "absolute path inside the workspace; used as a workspace-relative path".into(),
            );
        }
        let normalized = match resolve_workspace_path_from_root(cwd, spelled.as_deref().unwrap_or(path))
        {
            Ok(normalized) => normalized,
            Err(workspace_err) => {
                if tool_name == "read" {
                    if let Some(canonical) =
                        resolve_allowed_mcp_image_path(path, allowed_mcp_images)
                    {
                        canonical
                    } else {
                        return Err(workspace_err);
                    }
                } else {
                    return Err(workspace_err);
                }
            }
        };
        target_paths.push(normalized.clone());
        object.insert("path".into(), Value::String(path_identity(&normalized)));
    }
    if tool_name == "patch" {
        if let Some(files) = object.get_mut("files") {
            let entries = files
                .as_array_mut()
                .ok_or("patch files must be an array of {path, edits} objects")?;
            if entries.is_empty() || entries.len() > 16 {
                return Err("patch files must contain 1..=16 entries".into());
            }
            let mut seen_identities: std::collections::HashSet<String> = target_paths
                .iter()
                .map(|path| path_identity(path))
                .collect();
            for entry in entries.iter_mut() {
                let entry_obj = entry
                    .as_object_mut()
                    .ok_or("each patch files entry must be an object with path and edits")?;
                let file_path = entry_obj
                    .get("path")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or("each patch files entry needs non-empty string field `path`")?
                    .to_owned();
                let spelled = workspace_relative_spelling(cwd, &file_path);
                if spelled.is_some() {
                    admission_notes.push(
                        "absolute path inside the workspace; used as a workspace-relative path"
                            .into(),
                    );
                }
                let normalized =
                    resolve_workspace_path_from_root(cwd, spelled.as_deref().unwrap_or(&file_path))?;
                let id = path_identity(&normalized);
                if !seen_identities.insert(id.clone()) {
                    return Err(format!("duplicate target path in patch files: {file_path}"));
                }
                entry_obj.insert("path".into(), Value::String(id));
                target_paths.push(normalized);
            }
        }
    }
    Ok(())
}

fn native_argument_keys(tool_name: &str) -> Option<&'static [&'static str]> {
    match tool_name {
        "read" => Some(&[
            "path",
            "offset",
            "max_lines",
            "lines",
            "outline",
            "ranges",
            "symbols",
            "raw",
        ]),
        "list" => Some(&["path", "offset", "max_entries", "cursor"]),
        "search" => Some(&[
            "path",
            "query",
            "patterns",
            "glob",
            "context_lines",
            "max_hits",
            "max_entries",
            "offset",
            "cursor",
        ]),
        "write" => Some(&["path", "content", "expected", "then_run"]),
        "patch" => Some(&[
            "path",
            "edits",
            "expected",
            "replacement",
            "files",
            "rollback_on_check_fail",
            "then_run",
        ]),
        "shell" => Some(&[
            "command",
            "args",
            "timeout_ms",
            "yield_ms",
            "background",
            "stdin",
            "no_cache",
        ]),
        "code_intel" => Some(&[
            "action",
            "path",
            "server",
            "line",
            "column",
            "symbol",
            "query",
            "include_info",
            "max_results",
            "offset",
            "revision",
        ]),
        _ => None,
    }
}

fn reject_unknown_native_fields(
    tool_name: &str,
    object: &serde_json::Map<String, Value>,
) -> Result<(), String> {
    let Some(allowed) = native_argument_keys(tool_name) else {
        // MCP/capability payloads are owned by their external provider.  Do
        // not impose a native-tool whitelist on those envelopes.
        return Ok(());
    };
    if let Some(key) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
        // A near spelling of one valid field gets that field alone: a direct
        // correction sticks better than the whole list.
        if let Some(field) = nearest_native_field(key, allowed) {
            return Err(format!(
                "{tool_name} has unknown argument `{key}`; use `{field}`"
            ));
        }
        return Err(format!(
            "{tool_name} has unknown argument `{key}`; valid fields: {}",
            allowed.join(", ")
        ));
    }
    if tool_name == "patch" {
        if let Some(edits) = object.get("edits").and_then(Value::as_array) {
            for (index, edit) in edits.iter().enumerate() {
                let Some(edit) = edit.as_object() else {
                    continue;
                };
                if let Some(key) = edit
                    .keys()
                    .find(|key| !matches!(key.as_str(), "expected" | "replacement" | "replace_all"))
                {
                    return Err(format!(
                        "patch edit {index} has unknown argument `{key}`; valid fields: expected, replacement, replace_all"
                    ));
                }
            }
        }
        if let Some(files) = object.get("files").and_then(Value::as_array) {
            for (f_idx, entry) in files.iter().enumerate() {
                let Some(entry_obj) = entry.as_object() else {
                    continue;
                };
                if let Some(key) = entry_obj
                    .keys()
                    .find(|key| !matches!(key.as_str(), "path" | "edits"))
                {
                    return Err(format!(
                        "patch files[{f_idx}] has unknown argument `{key}`; valid fields: path, edits"
                    ));
                }
                if let Some(edits) = entry_obj.get("edits").and_then(Value::as_array) {
                    for (e_idx, edit) in edits.iter().enumerate() {
                        let Some(edit) = edit.as_object() else {
                            continue;
                        };
                        if let Some(key) = edit
                            .keys()
                            .find(|key| !matches!(key.as_str(), "expected" | "replacement" | "replace_all"))
                        {
                            return Err(format!(
                                "patch files[{f_idx}] edit {e_idx} has unknown argument `{key}`; valid fields: expected, replacement, replace_all"
                            ));
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// The one valid field an unknown key most likely meant: same leading word
/// with words added or dropped (`yield_time_ms` → `yield_ms`, `timeout` →
/// `timeout_ms`), or at most two typed characters away (`max_line`). None when
/// nothing or more than one field qualifies.
fn nearest_native_field(key: &str, allowed: &[&'static str]) -> Option<&'static str> {
    let key = key.to_ascii_lowercase().replace('-', "_");
    let words = |text: &str| -> Vec<String> {
        text.split('_')
            .filter(|word| !word.is_empty())
            .map(str::to_owned)
            .collect()
    };
    let key_words = words(&key);
    let mut matches = allowed.iter().copied().filter(|field| {
        let field_words = words(field);
        let same_lead = !key_words.is_empty() && key_words.first() == field_words.first();
        let nested = key_words.iter().all(|word| field_words.contains(word))
            || field_words.iter().all(|word| key_words.contains(word));
        (same_lead && nested) || (key.len() >= 4 && edit_distance(&key, field) <= 2)
    });
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

fn edit_distance(left: &str, right: &str) -> usize {
    let right: Vec<char> = right.chars().collect();
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    for (row, left_char) in left.chars().enumerate() {
        let mut current = vec![row + 1; right.len() + 1];
        for (column, right_char) in right.iter().enumerate() {
            let substitution = previous[column] + usize::from(left_char != *right_char);
            current[column + 1] = substitution
                .min(previous[column + 1] + 1)
                .min(current[column] + 1);
        }
        previous = current;
    }
    previous[right.len()]
}

/// Model spellings of a native argument that name an existing one. Each is
/// admitted with a note; a value that contradicts the canonical field is not.
fn normalize_argument_aliases(
    tool_name: &str,
    object: &mut serde_json::Map<String, Value>,
    admission_notes: &mut Vec<String>,
) -> Result<(), String> {
    let Some(allowed) = native_argument_keys(tool_name) else {
        return Ok(());
    };
    if allowed.contains(&"path") {
        for alias in ["file_path", "filepath", "file"] {
            rename_argument(object, alias, "path", admission_notes)?;
        }
    }
    match tool_name {
        "read" => rename_argument(object, "limit", "max_lines", admission_notes)?,
        "search" => {
            for alias in ["pattern", "regex"] {
                rename_argument(object, alias, "query", admission_notes)?;
            }
        }
        "shell" => {
            // A free-text label that never changes what runs.
            object.remove("description");
            // Codex `exec_command` spellings of the same fields.
            rename_argument(object, "cmd", "command", admission_notes)?;
            rename_argument(object, "yield_time_ms", "yield_ms", admission_notes)?;
        }
        _ => {}
    }
    Ok(())
}

fn rename_argument(
    object: &mut serde_json::Map<String, Value>,
    alias: &str,
    canonical: &str,
    admission_notes: &mut Vec<String>,
) -> Result<(), String> {
    // `null` is an absent value, as it is for the canonical field.
    let Some(value) = object.remove(alias).filter(|value| !value.is_null()) else {
        return Ok(());
    };
    match object.get(canonical).filter(|existing| !existing.is_null()) {
        None => {
            object.insert(canonical.into(), value);
        }
        Some(existing) if *existing == value => {}
        Some(_) => {
            return Err(format!(
                "`{alias}` conflicts with `{canonical}`; pass only `{canonical}`"
            ));
        }
    }
    admission_notes.push(format!("{alias} -> {canonical}"));
    Ok(())
}

/// `edits` and `patterns` arrive JSON-encoded as a string often enough to
/// decode that one layer, as `shell.args` does. Anything else is left for the
/// ordinary type check to report.
fn decode_json_string_fields(
    tool_name: &str,
    object: &mut serde_json::Map<String, Value>,
    admission_notes: &mut Vec<String>,
) {
    let field = match tool_name {
        "patch" => "edits",
        "search" => "patterns",
        _ => return,
    };
    let Some(Value::String(encoded)) = object.get(field) else {
        return;
    };
    let Ok(decoded) = serde_json::from_str::<Value>(encoded) else {
        return;
    };
    if decoded.is_array() || (field == "edits" && decoded.is_object()) {
        object.insert(field.into(), decoded);
        admission_notes.push(format!("{field} JSON string decoded once"));
    }
}

/// Integer fields written as an integer-valued string (`"200"`) or float
/// (`200.0`). Anything else keeps its type and fails the integer check.
fn coerce_integer_fields(
    tool_name: &str,
    object: &mut serde_json::Map<String, Value>,
    admission_notes: &mut Vec<String>,
) {
    let fields: &[&str] = match tool_name {
        "read" => &["offset", "max_lines"],
        "list" => &["offset", "max_entries"],
        "search" => &["offset", "max_hits", "max_entries", "context_lines"],
        "shell" => &["timeout_ms", "yield_ms"],
        _ => return,
    };
    for field in fields {
        let Some(value) = object.get_mut(*field) else {
            continue;
        };
        let coerced = match value {
            Value::String(text) => text.trim().parse::<u64>().ok(),
            Value::Number(number) if number.as_u64().is_none() => number
                .as_f64()
                .filter(|float| float.fract() == 0.0 && (0.0..=9.0e15).contains(float))
                .map(|float| float as u64),
            _ => None,
        };
        if let Some(coerced) = coerced {
            *value = Value::from(coerced);
            admission_notes.push(format!("{field} coerced to integer {coerced}"));
        }
    }
}

fn normalize_search_limit_alias(
    object: &mut serde_json::Map<String, Value>,
    admission_notes: &mut Vec<String>,
) -> Result<(), String> {
    let Some(value) = object.get("max_entries") else {
        return Ok(());
    };
    let requested = integer_value(Some(value), "max_entries")?;
    if requested == 0 {
        return Err(format!("search max_entries must be 1..={MAX_HITS_CAP}"));
    }
    let limit = requested.min(MAX_HITS_CAP);
    if let Some(value) = object.get("max_hits") {
        if integer_value(Some(value), "max_hits")?.min(MAX_HITS_CAP) != limit {
            return Err("search max_entries conflicts with max_hits".into());
        }
    } else {
        object.insert("max_hits".into(), Value::from(limit));
    }
    object.remove("max_entries");
    admission_notes.push(format!(
        "max_entries -> max_hits; limit {limit}{}",
        if limit == requested { "" } else { " (maximum)" }
    ));
    Ok(())
}

fn normalize_read_lines_alias(
    object: &mut serde_json::Map<String, Value>,
    admission_notes: &mut Vec<String>,
) -> Result<(), String> {
    let Some(lines_value) = object.get("lines").cloned() else {
        return Ok(());
    };
    let lines = integer_value(Some(&lines_value), "lines")?;
    if !(1..=MAX_READ_LINES_CAP).contains(&lines) {
        return Err(format!("read lines must be 1..={MAX_READ_LINES_CAP}"));
    }
    if let Some(max_lines_value) = object.get("max_lines") {
        let max_lines = integer_value(Some(max_lines_value), "max_lines")?;
        if !(1..=MAX_READ_LINES_CAP).contains(&max_lines) {
            return Err(format!("read max_lines must be 1..={MAX_READ_LINES_CAP}"));
        }
        if max_lines != lines {
            return Err("read lines conflicts with max_lines".into());
        }
    } else {
        object.insert("max_lines".into(), Value::from(lines));
    }
    object.remove("lines");
    admission_notes.push(format!("lines -> max_lines; limit {lines}"));
    Ok(())
}

fn normalize_cursor(
    object: &mut serde_json::Map<String, Value>,
    tool_name: &str,
    admission_notes: &mut Vec<String>,
) -> Result<(), String> {
    let Some(cursor_value) = object.get("cursor").cloned() else {
        return Ok(());
    };
    let cursor = cursor_value
        .as_str()
        .ok_or_else(|| "argument `cursor` must be a string".to_owned())?;
    let trimmed = cursor.trim();
    if trimmed.is_empty() {
        object.remove("cursor");
        admission_notes.push(format!("{tool_name} cursor blank omitted"));
    } else if trimmed != cursor {
        object.insert("cursor".into(), Value::String(trimmed.to_owned()));
        admission_notes.push(format!("{tool_name} cursor trimmed"));
    }
    Ok(())
}

fn canonicalize_code_intel_arguments(
    arguments: &mut Value,
    request: &CodeIntelRequest,
    admission_notes: &mut Vec<String>,
) {
    let Some(object) = arguments.as_object_mut() else {
        return;
    };
    // Existing parsing treats an empty query/path as absent.  Remove those
    // spellings before canonicalization so they cannot split identities.
    if object
        .get("query")
        .and_then(Value::as_str)
        .is_some_and(|query| query.trim().is_empty())
    {
        object.remove("query");
        admission_notes.push("code_intel query blank omitted".into());
    }
    if object
        .get("path")
        .and_then(Value::as_str)
        .is_some_and(|path| path.is_empty())
    {
        object.remove("path");
        admission_notes.push("code_intel path blank omitted".into());
    }
    if object.get("path").is_some_and(Value::is_null) {
        object.remove("path");
        admission_notes.push("code_intel path null omitted".into());
    }
    if object.get("revision").is_some_and(Value::is_null) {
        object.remove("revision");
    }

    const STATUS_KEYS: &[&str] = &["action"];
    const POSITION_KEYS: &[&str] = &[
        "action",
        "path",
        "line",
        "column",
        "symbol",
        "max_results",
        "offset",
        "revision",
    ];
    const SYMBOL_KEYS: &[&str] = &[
        "action",
        "path",
        "server",
        "query",
        "max_results",
        "offset",
        "revision",
    ];
    const DIAGNOSTIC_KEYS: &[&str] = &["action", "path", "server", "include_info", "max_results"];
    let (allowed, effective_limit, offset, revision) = match request {
        CodeIntelRequest::Status { .. } => (STATUS_KEYS, None, None, None),
        CodeIntelRequest::Definition(query)
        | CodeIntelRequest::References(query)
        | CodeIntelRequest::Hover(query) => (
            POSITION_KEYS,
            Some(query.max_results),
            Some(query.offset),
            query.revision,
        ),
        CodeIntelRequest::Symbols(query) => (
            SYMBOL_KEYS,
            Some(query.max_results),
            Some(query.offset),
            query.revision,
        ),
        CodeIntelRequest::Diagnostics(query) => {
            (DIAGNOSTIC_KEYS, Some(query.max_results), None, None)
        }
    };
    if let Some(effective_limit) = effective_limit {
        let raw_limit = object.get("max_results").and_then(Value::as_u64);
        match raw_limit {
            None => admission_notes.push(format!(
                "code_intel max_results defaulted to {effective_limit}"
            )),
            Some(raw) => {
                let raw_usize = usize::try_from(raw).unwrap_or(usize::MAX);
                if raw_usize != effective_limit {
                    admission_notes.push(format!(
                        "code_intel max_results {raw_usize} -> {effective_limit}"
                    ));
                }
            }
        }
        object.insert("max_results".into(), Value::from(effective_limit));
    }
    if let Some(offset) = offset {
        object.insert("offset".into(), Value::from(offset));
    } else {
        object.remove("offset");
    }
    match revision {
        Some(revision) => {
            object.insert("revision".into(), Value::from(revision));
        }
        None => {
            object.remove("revision");
        }
    }
    if let CodeIntelRequest::Definition(query)
    | CodeIntelRequest::References(query)
    | CodeIntelRequest::Hover(query) = request
    {
        object.insert("line".into(), Value::from(query.line));
        object.insert("column".into(), Value::from(query.column));
        match query.symbol.as_deref() {
            Some(symbol) => {
                object.insert("symbol".into(), Value::String(symbol.to_owned()));
            }
            None => {
                object.remove("symbol");
            }
        }
    }
    if let CodeIntelRequest::Diagnostics(query) = request {
        object.insert("include_info".into(), Value::Bool(query.include_info));
    }
    object.retain(|key, _| allowed.contains(&key.as_str()));
}

fn typed_arguments(
    mode: OperatingMode,
    tool_name: &str,
    arguments: &mut Value,
    canonical_workspace: &Path,
    target_paths: &[PathBuf],
    admission_notes: &mut Vec<String>,
) -> Result<PreparedToolArguments, String> {
    let string_argument = |name: &str| {
        arguments
            .get(name)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| format!("missing string argument: {name}"))
    };
    let nonempty_string_argument = |name: &str| {
        string_argument(name).and_then(|value| {
            if value.is_empty() {
                Err(format!("missing string argument: {name}"))
            } else {
                Ok(value)
            }
        })
    };
    match tool_name {
        "read" => {
            let max_lines = if arguments.get("max_lines").is_some() {
                Some(integer_argument(arguments, "max_lines")?)
            } else {
                None
            };
            let offset = integer_argument(arguments, "offset")?;
            if max_lines == Some(0) {
                return Err(format!("read max_lines must be 1..={MAX_READ_LINES_CAP}"));
            }
            if offset == 0 {
                return Err("read offset must be at least 1".into());
            }
            let max_lines = max_lines.map(|requested| {
                clamp_limit(
                    arguments,
                    "max_lines",
                    requested,
                    MAX_READ_LINES_CAP,
                    admission_notes,
                )
            });
            let outline = optional_bool_argument(arguments, "outline")?.unwrap_or(false);
            let raw = optional_bool_argument(arguments, "raw")?.unwrap_or(false);
            let ranges = parse_read_ranges(arguments)?;
            let symbols = parse_read_symbols(arguments)?;
            if outline && (!ranges.is_empty() || !symbols.is_empty()) {
                return Err("read `outline: true` cannot be combined with `ranges` or `symbols`".into());
            }
            let out_of_workspace = target_paths
                .first()
                .is_some_and(|target| !target.starts_with(canonical_workspace));
            if out_of_workspace
                && (offset != 1
                    || max_lines.is_some()
                    || outline
                    || raw
                    || !ranges.is_empty()
                    || !symbols.is_empty())
            {
                return Err(
                    "out-of-workspace MCP image files only support direct image reads without offset, max_lines, outline, raw, ranges, or symbols"
                        .into(),
                );
            }
            Ok(PreparedToolArguments::Read {
                offset,
                max_lines,
                outline,
                raw,
                ranges,
                symbols,
            })
        }
        "list" => {
            let offset = integer_argument(arguments, "offset")?;
            let max_entries = integer_argument(arguments, "max_entries")?;
            if offset == 0 {
                return Err("list offset must be at least 1".into());
            }
            if max_entries == 0 {
                return Err(format!("list max_entries must be 1..={MAX_ENTRIES_CAP}"));
            }
            let max_entries = clamp_limit(
                arguments,
                "max_entries",
                max_entries,
                MAX_ENTRIES_CAP,
                admission_notes,
            );
            Ok(PreparedToolArguments::List {
                offset,
                max_entries,
                cursor: optional_nonempty_string_argument(arguments, "cursor")?,
            })
        }
        "search" => {
            let patterns = arguments
                .get("patterns")
                .and_then(Value::as_array)
                .ok_or_else(|| "search patterns must be an array of strings".to_owned())?
                .iter()
                .map(|pattern| {
                    pattern
                        .as_str()
                        .filter(|pattern| !pattern.is_empty())
                        .map(str::to_owned)
                        .ok_or_else(|| "search patterns must contain non-empty strings".to_owned())
                })
                .collect::<Result<Vec<_>, _>>()?;
            super::search::validate_patterns(&patterns).map_err(super::tool_error_message)?;
            let offset = integer_argument(arguments, "offset")?;
            let max_hits = integer_argument(arguments, "max_hits")?;
            if offset == 0 {
                return Err("search offset must be at least 1".into());
            }
            if max_hits == 0 {
                return Err(format!("search max_hits must be 1..={MAX_HITS_CAP}"));
            }
            let max_hits = clamp_limit(
                arguments,
                "max_hits",
                max_hits,
                MAX_HITS_CAP,
                admission_notes,
            );
            let requested_context_lines = integer_argument(arguments, "context_lines")?;
            let context_lines = requested_context_lines.min(super::search::MAX_CONTEXT_LINES);
            if context_lines != requested_context_lines {
                admission_notes.push(format!(
                    "context_lines {requested_context_lines} -> {context_lines}; maximum"
                ));
                arguments["context_lines"] = Value::from(context_lines);
            }
            let glob = optional_nonempty_string_argument(arguments, "glob")?;
            if let Some(glob) = &glob {
                super::search::compile_glob(Path::new("."), glob)
                    .map_err(super::tool_error_message)?;
            }
            Ok(PreparedToolArguments::Search {
                glob,
                context_lines,
                patterns,
                offset,
                max_hits,
                cursor: optional_nonempty_string_argument(arguments, "cursor")?,
            })
        }
        "write" => {
            let expected = if arguments.get("expected").is_some_and(Value::is_null) {
                None
            } else {
                optional_string_argument(arguments, "expected")?
            };
            if expected
                .as_ref()
                .is_some_and(|text| text.len() > MAX_MUTATING_FILE_BYTES)
            {
                return Err(format!(
                    "write expected exceeds the {MAX_MUTATING_FILE_BYTES}-byte mutation safety limit; use patch for a local edit, or write after a complete read without expected"
                ));
            }
            let content = string_argument("content")?;
            Ok(PreparedToolArguments::Write {
                content,
                expected,
                then_run: prepare_then_run(mode, arguments, canonical_workspace, admission_notes)?,
            })
        }
        "patch" => {
            let parse_edits_list = |raw_edits: &Value| -> Result<Vec<super::patch::Edit>, String> {
                let edits = raw_edits
                    .as_array()
                    .ok_or("patch edits must be an array or a single edit object")?;
                if edits.is_empty() || edits.len() > super::patch::MAX_PATCH_EDITS {
                    return Err(format!(
                        "patch edits must contain 1..={} entries",
                        super::patch::MAX_PATCH_EDITS
                    ));
                }
                edits
                    .iter()
                    .map(|edit| {
                        let expected = edit
                            .get("expected")
                            .and_then(Value::as_str)
                            .filter(|text| !text.is_empty())
                            .ok_or("each edit needs a nonempty expected string")?;
                        let replacement = edit
                            .get("replacement")
                            .and_then(Value::as_str)
                            .ok_or("each edit needs a replacement string")?;
                        let replace_all = edit.get("replace_all").map_or(Ok(false), |value| {
                            value.as_bool().ok_or("each edit's replace_all must be boolean")
                        })?;
                        Ok((expected.to_owned(), replacement.to_owned(), replace_all))
                    })
                    .collect()
            };
            let edits = if let Some(edits) = arguments.get("edits") {
                if arguments.get("expected").is_some() || arguments.get("replacement").is_some() {
                    return Err("patch accepts edits or expected/replacement, not both".into());
                }
                parse_edits_list(edits)?
            } else {
                vec![(
                    nonempty_string_argument("expected")?,
                    string_argument("replacement")?,
                    false,
                )]
            };
            let mut extra_files = Vec::new();
            let mut total_edits = edits.len();
            if let Some(files) = arguments.get("files").and_then(Value::as_array) {
                for (index, entry) in files.iter().enumerate() {
                    let target_path = target_paths
                        .get(1 + index)
                        .cloned()
                        .ok_or("patch files path resolution mismatch")?;
                    let raw_edits = entry
                        .get("edits")
                        .ok_or("each patch files entry needs `edits`")?;
                    let file_edits = parse_edits_list(raw_edits)?;
                    total_edits = total_edits.saturating_add(file_edits.len());
                    if total_edits > super::patch::MAX_PATCH_EDITS {
                        return Err(format!(
                            "patch total edits across all files must not exceed {}",
                            super::patch::MAX_PATCH_EDITS
                        ));
                    }
                    extra_files.push((target_path, file_edits));
                }
            }
            let rollback_on_check_fail = match arguments.get("rollback_on_check_fail") {
                None => false,
                Some(Value::Bool(flag)) => *flag,
                Some(_) => return Err("patch rollback_on_check_fail must be boolean".into()),
            };
            // Legacy `expected`/`replacement` and the batch form have the same
            // effective operation.  Store one canonical shape for identity,
            // while continuing to accept the legacy spelling at the boundary.
            let canonical_edits = edits
                .iter()
                .map(|(expected, replacement, replace_all)| {
                    let mut edit = serde_json::Map::new();
                    edit.insert("expected".into(), Value::String(expected.clone()));
                    edit.insert("replacement".into(), Value::String(replacement.clone()));
                    // Only when set, so the identity of plain edits is unchanged.
                    if *replace_all {
                        edit.insert("replace_all".into(), Value::Bool(true));
                    }
                    Value::Object(edit)
                })
                .collect();
            if let Some(object) = arguments.as_object_mut() {
                let legacy = object.get("edits").is_none();
                object.remove("expected");
                object.remove("replacement");
                object.insert("edits".into(), Value::Array(canonical_edits));
                if legacy {
                    admission_notes.push("patch legacy fields normalized to edits".into());
                }
            }
            Ok(PreparedToolArguments::Patch {
                edits,
                extra_files,
                rollback_on_check_fail,
                then_run: prepare_then_run(mode, arguments, canonical_workspace, admission_notes)?,
            })
        }
        "shell" => {
            let timeout_ms = u64_argument(arguments, "timeout_ms")?;
            if !(1..=super::MAX_SHELL_TIMEOUT_MS).contains(&timeout_ms) {
                return Err(format!(
                    "shell timeout_ms must be 1..={}",
                    super::MAX_SHELL_TIMEOUT_MS
                ));
            }
            let background = arguments
                .get("background")
                .and_then(Value::as_bool)
                .ok_or("shell background must be boolean")?;
            let command = nonempty_string_argument("command")?;
            let mut requested_yield = u64_argument(arguments, "yield_ms")?;
            if requested_yield > MAX_SHELL_YIELD_MS {
                admission_notes.push(format!(
                    "yield_ms {requested_yield} -> {MAX_SHELL_YIELD_MS}; maximum"
                ));
                requested_yield = MAX_SHELL_YIELD_MS;
                arguments["yield_ms"] = Value::from(requested_yield);
            }
            let yield_ms = if background { 0 } else { requested_yield };
            // Decode exactly one JSON layer; never split a command line or
            // reinterpret the contents of an individual argument.
            if let Some(encoded) = arguments.get("args").and_then(Value::as_str) {
                if encoded.len() > 64 * 1024 {
                    return Err("shell JSON-encoded args exceeds 64 KiB".into());
                }
                let decoded: Vec<String> = serde_json::from_str(encoded).map_err(|_| {
                    "shell args must be an array of strings; only one JSON array layer can be decoded, never a command line".to_owned()
                })?;
                arguments["args"] = serde_json::json!(decoded);
                admission_notes.push(
                    "shell args JSON array decoded once; argument boundaries preserved".into(),
                );
            }
            let args = arguments
                .get("args")
                .map(|value| {
                    value
                        .as_array()
                        .ok_or("shell args must be an array of strings")?
                        .iter()
                        .map(|value| {
                            value
                                .as_str()
                                .map(str::to_owned)
                                .ok_or_else(|| "shell args must contain only strings".to_owned())
                        })
                        .collect::<Result<Vec<_>, String>>()
                })
                .transpose()?;
            let args = if args
                .as_deref()
                .is_some_and(|args| args_repeat_command_line(&command, args))
            {
                // A bare multi-word `command` can never name an executable;
                // `args` that restate its words mean the model wrote the whole
                // command line twice. Run the line instead of failing.
                if let Some(object) = arguments.as_object_mut() {
                    object.remove("args");
                }
                admission_notes.push(
                    "shell args repeated the words of `command`; ran `command` as the full command line"
                        .into(),
                );
                None
            } else {
                args
            };
            admit_shell_command(&command, args.as_deref(), admission_notes)?;
            let stdin = match arguments.get("stdin").filter(|v| !v.is_null()) {
                None => false,
                Some(Value::Bool(v)) => *v,
                Some(_) => return Err("shell argument `stdin` must be a boolean".into()),
            };
            let no_cache = match arguments.get("no_cache").filter(|v| !v.is_null()) {
                None => false,
                Some(Value::Bool(v)) => *v,
                Some(_) => return Err("shell argument `no_cache` must be a boolean".into()),
            };
            Ok(PreparedToolArguments::Shell {
                command,
                args,
                timeout_ms,
                yield_ms,
                stdin,
                no_cache,
            })
        }
        "code_intel" => {
            let request = parse_prepared_code_intel_request(
                canonical_workspace,
                arguments,
                target_paths.first().map(PathBuf::as_path),
            )?;
            canonicalize_code_intel_arguments(arguments, &request, admission_notes);
            Ok(PreparedToolArguments::CodeIntel(request))
        }
        _ => Ok(PreparedToolArguments::External),
    }
}

/// An over-limit page size is served at the limit, with a note, as
/// `context_lines` is; zero and non-integers still fail.
fn clamp_limit(
    arguments: &mut Value,
    name: &str,
    requested: usize,
    maximum: usize,
    admission_notes: &mut Vec<String>,
) -> usize {
    if requested <= maximum {
        return requested;
    }
    admission_notes.push(format!("{name} {requested} -> {maximum}; maximum"));
    arguments[name] = Value::from(maximum);
    maximum
}

fn prepare_then_run(
    mode: OperatingMode,
    arguments: &mut Value,
    workspace: &Path,
    admission_notes: &mut Vec<String>,
) -> Result<Option<Box<PreparedToolInvocation>>, String> {
    let raw = match arguments.get("then_run") {
        None => return Ok(None),
        Some(value) => {
            let object = value
                .as_object()
                .ok_or("then_run must be a shell argument object")?;
            if object.contains_key("yield_ms") {
                return Err("then_run waits for completion; yield_ms is not allowed".into());
            }
            if object.contains_key("background") {
                return Err("then_run waits for completion; background is not allowed".into());
            }
            // `final` is the run's closing answer, read by the agent loop
            // (`then_run_final_answer`); the shell call itself never sees it.
            let final_answer = match object.get("final") {
                None => None,
                Some(Value::String(text)) if !text.trim().is_empty() => Some(text.clone()),
                Some(_) => return Err("then_run.final must be a non-empty string".into()),
            };
            let mut shell = object.clone();
            shell.remove("final");
            (Value::Object(shell).to_string(), final_answer)
        }
    };
    let (raw, final_answer) = raw;
    let canonical_workspace = Ok(workspace.to_path_buf());
    let prepared = PreparedToolInvocation::from_workspace(
        mode,
        workspace,
        &canonical_workspace,
        "shell",
        &raw,
        Some(ToolOperationalSpec {
            effect_class: ToolEffectClass::PotentiallyVolatile,
            cacheability: ToolCacheability::None,
            volatility: ToolVolatility::Volatile,
            dependency_scope: ToolDependencyScope::Unknown,
            replay_policy: ToolReplayPolicy::Never,
        }),
    );
    if let Some(error) = &prepared.error {
        return Err(format!("then_run: {error}"));
    }
    let PreparedToolArguments::Shell {
        command,
        args,
        timeout_ms,
        stdin,
        no_cache,
        ..
    } = &prepared.arguments
    else {
        return Err("then_run must be a shell argument object".into());
    };
    let mut normalized_then_run = serde_json::json!({
        "command": command,
        "args": args,
        "timeout_ms": timeout_ms,
    });
    if *stdin {
        normalized_then_run["stdin"] = Value::Bool(true);
    }
    if *no_cache {
        normalized_then_run["no_cache"] = Value::Bool(true);
    }
    if let Some(final_answer) = final_answer {
        normalized_then_run["final"] = Value::String(final_answer);
    }
    arguments["then_run"] = normalized_then_run;
    admission_notes.extend(
        prepared
            .admission_notes
            .iter()
            .map(|note| format!("then_run {note}")),
    );
    Ok(Some(Box::new(prepared)))
}

/// `command` is several words led by a bare name (no path or quote) and
/// `args` starts with that same name: the command line was sent as both.
fn args_repeat_command_line(command: &str, args: &[String]) -> bool {
    let mut words = command.split_whitespace();
    let first = words.next().unwrap_or("");
    !first.contains(['\\', '/', '"', '\''])
        && words.next().is_some()
        && args.first().is_some_and(|arg| arg == first)
}

/// Shell command admission for common model slips. A serialized tool-call
/// payload in `command` is rejected outright; possible bash/PowerShell
/// compatibility issues in the script form, a multi-word `command` with
/// `args` supplied, and possible inline `-c`/`-e` quoting risks are reported as
/// admission notes attached to the call's output.
fn admit_shell_command(
    command: &str,
    args: Option<&[String]>,
    admission_notes: &mut Vec<String>,
) -> Result<(), String> {
    let trimmed = command.trim_start();
    if trimmed.starts_with('{') {
        if let Ok(Value::Object(payload)) = serde_json::from_str::<Value>(trimmed) {
            let tool_payload = ["command", "args", "timeout_ms", "path", "content", "edits"]
                .iter()
                .any(|key| payload.contains_key(*key));
            if tool_payload {
                return Err(
                    "shell command must be a command line, not a JSON tool payload; pass the command text in `command`"
                        .into(),
                );
            }
        }
    }
    if let Some(args) = args {
        let mut words = command.split_whitespace();
        let first = words.next().unwrap_or("");
        let bare_name = !first.contains(['\\', '/', '"', '\'']);
        if bare_name && words.next().is_some() {
            admission_notes.push(
                "with `args` supplied, `command` is the executable name alone; for a full command line omit `args`"
                    .into(),
            );
        }
        // The script handed to PowerShell as `-Command <script>` is parsed by
        // PowerShell exactly like a bare command line would be.
        let program = Path::new(first.trim_matches(['"', '\'']))
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if matches!(program.as_str(), "powershell" | "pwsh") {
            let script = args
                .iter()
                .position(|arg| matches!(arg.to_ascii_lowercase().as_str(), "-command" | "-c"))
                .and_then(|index| args.get(index + 1));
            if let Some(script) = script {
                note_bash_syntax(script, admission_notes);
            }
        }
        return Ok(());
    }
    // Outside Windows the script form is bash, so bash syntax is the norm.
    if cfg!(windows) {
        note_bash_syntax(command, admission_notes);
    }
    if command.contains('\n') && has_inline_eval(command) {
        admission_notes.push(
            "possible quoting risk: this multiline script uses inline `-c`/`-e` eval; if parsing fails, consider a script file"
                .into(),
        );
    }
    Ok(())
}

/// Flags tokens that are bash-only (or parse differently) in a PowerShell
/// script. A note, never a rejection: the script may be intentional.
fn note_bash_syntax(script: &str, admission_notes: &mut Vec<String>) {
    const BASH_ONLY: &[&str] = &[
        "<<",
        "head -",
        "tail -",
        "ls -",
        "export ",
        "which ",
        "chmod ",
        "sed -i",
        "awk ",
        "xargs",
        "/dev/null",
        "source ",
        "rm -rf",
        "rm -r",
        "cp -r",
        "touch ",
        "curl -",
    ];
    // A token counts where a command or argument can start, not inside a word
    // (`tools -`, `--source `).
    let starts_word = |token: &str| {
        script.match_indices(token).any(|(index, _)| {
            script[..index].chars().next_back().is_none_or(|before| {
                before.is_whitespace() || matches!(before, ';' | '|' | '(' | '&' | '>' | '\'' | '"')
            })
        })
    };
    let found = BASH_ONLY
        .iter()
        .filter(|token| starts_word(token))
        .take(2)
        .map(|token| token.trim_end().to_owned())
        .collect::<Vec<_>>();
    if !found.is_empty() {
        admission_notes.push(format!(
            "possible bash syntax in PowerShell: `{}` may parse differently; verify compatibility/quoting",
            found.join("`, `")
        ));
    }
}

/// `python -c "..."`-style inline eval can carry a quoting risk when the
/// generated argument contains raw newlines. This intentionally remains a
/// lightweight heuristic rather than trying to parse either shell language.
fn has_inline_eval(command: &str) -> bool {
    const EVAL_FORMS: &[&str] = &[
        "python -c",
        "python3 -c",
        "py -c",
        "node -e",
        "deno eval",
        "perl -e",
        "ruby -e",
        "php -r",
    ];
    let command = command.to_ascii_lowercase();
    EVAL_FORMS.iter().any(|form| {
        command.match_indices(form).any(|(index, _)| {
            command[..index]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_ascii_alphanumeric())
        })
    })
}

fn integer_argument(arguments: &Value, name: &str) -> Result<usize, String> {
    integer_value(arguments.get(name), name)
}

fn integer_value(value: Option<&Value>, name: &str) -> Result<usize, String> {
    let value = value
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("argument `{name}` must be an unsigned integer"))?;
    usize::try_from(value).map_err(|_| format!("argument `{name}` is too large"))
}

fn u64_argument(arguments: &Value, name: &str) -> Result<u64, String> {
    arguments
        .get(name)
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("argument `{name}` must be an unsigned integer"))
}

fn optional_string_argument(arguments: &Value, name: &str) -> Result<Option<String>, String> {
    arguments
        .get(name)
        .map(|value| {
            value
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| format!("argument `{name}` must be a string"))
        })
        .transpose()
}

fn optional_bool_argument(arguments: &Value, name: &str) -> Result<Option<bool>, String> {
    arguments
        .get(name)
        .map(|value| {
            value
                .as_bool()
                .ok_or_else(|| format!("argument `{name}` must be a boolean"))
        })
        .transpose()
}

fn parse_read_ranges(arguments: &Value) -> Result<Vec<(usize, usize)>, String> {
    let Some(value) = arguments.get("ranges") else {
        return Ok(Vec::new());
    };
    let array = value
        .as_array()
        .ok_or_else(|| "argument `ranges` must be an array of [start, end] pairs".to_owned())?;
    if array.len() > 8 {
        return Err("read `ranges` accepts at most 8 ranges per call".into());
    }
    let mut parsed = Vec::with_capacity(array.len());
    for (idx, item) in array.iter().enumerate() {
        let pair = item
            .as_array()
            .filter(|pair| pair.len() == 2)
            .ok_or_else(|| format!("read ranges[{idx}] must be a [start, end] pair"))?;
        let start = pair[0]
            .as_u64()
            .and_then(|v| usize::try_from(v).ok())
            .filter(|&v| v >= 1)
            .ok_or_else(|| format!("read ranges[{idx}][0] must be an integer >= 1"))?;
        let end = pair[1]
            .as_u64()
            .and_then(|v| usize::try_from(v).ok())
            .filter(|&v| v >= start)
            .ok_or_else(|| format!("read ranges[{idx}][1] must be an integer >= start"))?;
        parsed.push((start, end));
    }
    Ok(super::outline::merge_line_ranges(parsed))
}

fn parse_read_symbols(arguments: &Value) -> Result<Vec<String>, String> {
    let Some(value) = arguments.get("symbols") else {
        return Ok(Vec::new());
    };
    let array = value
        .as_array()
        .ok_or_else(|| "argument `symbols` must be an array of strings".to_owned())?;
    if array.len() > 8 {
        return Err("read `symbols` accepts at most 8 symbol names per call".into());
    }
    let mut out = Vec::with_capacity(array.len());
    for (idx, item) in array.iter().enumerate() {
        let s = item
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("read symbols[{idx}] must be a non-empty string"))?;
        out.push(s.to_owned());
    }
    Ok(out)
}

fn optional_nonempty_string_argument(
    arguments: &Value,
    name: &str,
) -> Result<Option<String>, String> {
    Ok(
        optional_string_argument(arguments, name)?.and_then(|value| {
            let trimmed = value.trim();
            (!trimmed.is_empty()).then_some(trimmed.to_owned())
        }),
    )
}

fn insert_default(object: &mut serde_json::Map<String, Value>, key: &str, value: Value) {
    if !object.contains_key(key) {
        object.insert(key.into(), value);
    }
}

fn insert_default_path(
    object: &mut serde_json::Map<String, Value>,
    default: &str,
) -> Result<(), String> {
    match object.get("path") {
        // Present with an incompatible type: reject instead of widening the
        // operation to the workspace root.
        Some(value) if !value.is_null() && value.as_str().is_none() => {
            Err("argument `path` must be a string".into())
        }
        Some(value) if value.as_str().is_some_and(|path| !path.trim().is_empty()) => Ok(()),
        _ => {
            object.insert("path".into(), Value::from(default));
            Ok(())
        }
    }
}

fn has_search_query(object: &serde_json::Map<String, Value>) -> bool {
    object
        .get("query")
        .and_then(Value::as_str)
        .is_some_and(|query| !query.is_empty())
}

fn has_search_patterns(object: &serde_json::Map<String, Value>) -> bool {
    object
        .get("patterns")
        .and_then(Value::as_array)
        .is_some_and(|patterns| {
            !patterns.is_empty()
                && patterns
                    .iter()
                    .any(|pattern| pattern.as_str().is_some_and(|text| !text.is_empty()))
        })
}

fn effective_spec(
    native_spec: Option<ToolOperationalSpec>,
    tool_name: &str,
    arguments: &Value,
) -> Option<ToolOperationalSpec> {
    if tool_name == "shell" && allowlisted_validation(arguments) {
        return Some(ToolOperationalSpec {
            effect_class: ToolEffectClass::Validation,
            cacheability: ToolCacheability::None,
            volatility: ToolVolatility::Volatile,
            dependency_scope: ToolDependencyScope::Unknown,
            replay_policy: ToolReplayPolicy::Never,
        });
    }
    native_spec.or(match tool_name {
        "ask_question" => Some(ToolOperationalSpec {
            effect_class: ToolEffectClass::Interaction,
            cacheability: ToolCacheability::None,
            volatility: ToolVolatility::ExternalInput,
            dependency_scope: ToolDependencyScope::Interaction,
            replay_policy: ToolReplayPolicy::Never,
        }),
        "todo" => Some(ToolOperationalSpec {
            effect_class: ToolEffectClass::InternalState,
            cacheability: ToolCacheability::None,
            volatility: ToolVolatility::Internal,
            dependency_scope: ToolDependencyScope::Internal,
            replay_policy: ToolReplayPolicy::Never,
        }),
        "skill" | "shell_job" | "codemode" | "batch_code" => Some(ToolOperationalSpec {
            effect_class: ToolEffectClass::PotentiallyVolatile,
            cacheability: ToolCacheability::None,
            volatility: ToolVolatility::Volatile,
            dependency_scope: ToolDependencyScope::Unknown,
            replay_policy: ToolReplayPolicy::Never,
        }),
        _ => None,
    })
}

fn allowlisted_validation(arguments: &Value) -> bool {
    let Some(command) = arguments.get("command").and_then(Value::as_str) else {
        return false;
    };
    let args: Option<Vec<&str>> = match arguments.get("args").filter(|value| !value.is_null()) {
        Some(value) => {
            let Some(arr) = value.as_array() else {
                return false;
            };
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(s) = item.as_str() else {
                    return false;
                };
                out.push(s);
            }
            Some(out)
        }
        None => None,
    };
    super::validation_cache::normalized_cacheable_validation_strs(command, args.as_deref())
        .is_some()
}

/// Streams canonicalized JSON arguments directly into SHA-256 without
/// allocating or JSON-escaping large `write`/`patch` string bodies.
fn hash_prepared_call(
    name: &str,
    arguments: &Value,
    spec: Option<ToolOperationalSpec>,
) -> String {
    let mut hasher = Sha256::new();
    hash_field(&mut hasher, b"slim-prepared-call-v2");
    hash_field(&mut hasher, name.as_bytes());
    hash_canonical_value(&mut hasher, arguments);
    if let Some(spec) = spec {
        hash_field(&mut hasher, spec.effect_class.as_debug_bytes());
        hash_field(&mut hasher, spec.cacheability.as_debug_bytes());
        hash_field(&mut hasher, spec.volatility.as_debug_bytes());
        hash_field(&mut hasher, spec.dependency_scope.as_debug_bytes());
        hash_field(&mut hasher, spec.replay_policy.as_debug_bytes());
    }
    hex_digest(hasher.finalize())
}

fn hash_canonical_value(hasher: &mut Sha256, value: &Value) {
    match value {
        Value::Null => hasher.update([0u8]),
        Value::Bool(false) => hasher.update([1u8]),
        Value::Bool(true) => hasher.update([2u8]),
        Value::Number(num) => {
            hasher.update([3u8]);
            if let Some(v) = num.as_u64() {
                let mut buf = [0u8; 20];
                hash_field(hasher, fmt_u64_stack(v, &mut buf));
            } else {
                let s = num.to_string();
                hash_field(hasher, s.as_bytes());
            }
        }
        Value::String(text) => {
            hasher.update([4u8]);
            hash_field(hasher, text.as_bytes());
        }
        Value::Array(values) => {
            hasher.update([5u8]);
            hasher.update(u64::try_from(values.len()).unwrap_or(u64::MAX).to_be_bytes());
            for item in values {
                hash_canonical_value(hasher, item);
            }
        }
        Value::Object(object) => {
            hasher.update([6u8]);
            hasher.update(u64::try_from(object.len()).unwrap_or(u64::MAX).to_be_bytes());
            let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
            keys.sort_unstable();
            for key in keys {
                hash_field(hasher, key.as_bytes());
                hash_canonical_value(hasher, &object[key]);
            }
        }
    }
}

pub(crate) fn path_identity(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

#[cfg(windows)]
pub(crate) fn verify_opened_path(file: &File, expected: &Path) -> std::io::Result<()> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::AsRawHandle;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetFinalPathNameByHandleW(
            file: *mut c_void,
            path: *mut u16,
            path_len: u32,
            flags: u32,
        ) -> u32;
    }

    let mut buffer = vec![0u16; 260];
    loop {
        // SAFETY: the handle belongs to a live File and buffer is writable for its
        // advertised length. Windows returns the number of UTF-16 code units.
        let length = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle().cast(),
                buffer.as_mut_ptr(),
                u32::try_from(buffer.len()).unwrap_or(u32::MAX),
                0,
            )
        };
        if length == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let length = length as usize;
        if length < buffer.len() {
            buffer.truncate(length);
            break;
        }
        buffer.resize(length.saturating_add(1), 0);
    }
    let actual = std::ffi::OsString::from_wide(&buffer);
    let actual = actual.to_string_lossy();
    let expected = expected.to_string_lossy();
    if actual.eq_ignore_ascii_case(&expected) {
        Ok(())
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "opened path no longer matches the validated workspace path",
        ))
    }
}

#[cfg(any(target_os = "android", target_os = "linux"))]
pub(crate) fn verify_opened_path(file: &File, expected: &Path) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;

    let actual = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
    if actual == expected {
        Ok(())
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "opened path no longer matches the validated workspace path",
        ))
    }
}

/// Without `/proc`, the open descriptor is compared with what the validated
/// path names now: the same device and inode, through a path that is still
/// canonical. A component swapped for a symlink while the file was opened
/// leaves the descriptor on another object even if it is swapped back. The
/// identity is used instead of `F_GETPATH` because that names one arbitrary
/// link of a hard-linked file.
#[cfg(all(unix, not(any(target_os = "android", target_os = "linux"))))]
pub(crate) fn verify_opened_path(file: &File, expected: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;

    let opened = file.metadata()?;
    let named = std::fs::metadata(expected)?;
    if std::fs::canonicalize(expected)? == expected
        && opened.dev() == named.dev()
        && opened.ino() == named.ino()
    {
        Ok(())
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "opened path no longer matches the validated workspace path",
        ))
    }
}

#[cfg(not(any(windows, unix)))]
pub(crate) fn verify_opened_path(_file: &File, _expected: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(windows)]
fn file_identity(file: &File, _metadata: &Metadata) -> Option<String> {
    use std::ffi::c_void;
    use std::mem::MaybeUninit;
    use std::os::windows::io::AsRawHandle;

    #[repr(C)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    #[repr(C)]
    struct ByHandleFileInformation {
        file_attributes: u32,
        creation_time: FileTime,
        last_access_time: FileTime,
        last_write_time: FileTime,
        volume_serial_number: u32,
        file_size_high: u32,
        file_size_low: u32,
        number_of_links: u32,
        file_index_high: u32,
        file_index_low: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileInformationByHandle(
            file: *mut c_void,
            information: *mut ByHandleFileInformation,
        ) -> i32;
    }

    let mut information = MaybeUninit::<ByHandleFileInformation>::uninit();
    // SAFETY: the handle belongs to a live File and Windows initializes the
    // complete output structure only when the call reports success.
    let succeeded = unsafe {
        GetFileInformationByHandle(file.as_raw_handle().cast(), information.as_mut_ptr())
    };
    if succeeded == 0 {
        return None;
    }
    // SAFETY: a successful GetFileInformationByHandle call initialized it.
    let information = unsafe { information.assume_init() };
    let file_index =
        (u64::from(information.file_index_high) << 32) | u64::from(information.file_index_low);
    Some(format!("{}:{file_index}", information.volume_serial_number))
}

#[cfg(unix)]
fn metadata_file_identity(metadata: &Metadata) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    Some(format!("{}:{}", metadata.dev(), metadata.ino()))
}

#[cfg(unix)]
fn metadata_matches_file_id(metadata: &Metadata, expected: &str) -> Option<bool> {
    use std::os::unix::fs::MetadataExt;
    let mut dev_buf = [0u8; 20];
    let mut ino_buf = [0u8; 20];
    let dev = fmt_u64_stack(metadata.dev(), &mut dev_buf);
    let ino = fmt_u64_stack(metadata.ino(), &mut ino_buf);
    let expected = expected.as_bytes();
    Some(
        expected.len() == dev.len() + 1 + ino.len()
            && expected[..dev.len()] == *dev
            && expected[dev.len()] == b':'
            && expected[dev.len() + 1..] == *ino,
    )
}

#[cfg(unix)]
fn file_identity(_file: &File, metadata: &Metadata) -> Option<String> {
    metadata_file_identity(metadata)
}

#[cfg(windows)]
fn metadata_file_identity(_metadata: &Metadata) -> Option<String> {
    None
}

#[cfg(not(unix))]
fn metadata_matches_file_id(_metadata: &Metadata, _expected: &str) -> Option<bool> {
    None
}

#[cfg(not(any(windows, unix)))]
fn metadata_file_identity(_metadata: &Metadata) -> Option<String> {
    None
}

#[cfg(not(any(windows, unix)))]
fn file_identity(_file: &File, _metadata: &Metadata) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::code_intel;
    use serde_json::json;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// The digest is part of persisted causal identities: pin the algorithm
    /// (SHA-256 over big-endian u64 length prefix + bytes, per field).
    #[test]
    fn hash_fields_keeps_its_length_prefixed_sha256_encoding() {
        let cases: [(&[&[u8]], &str); 5] = [
            (
                &[],
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            ),
            (
                &[b""],
                "af5570f5a1810b7af78caf4bc70a660f0df51e42baf91d4de5b2328de0e83dfc",
            ),
            (
                &[b"slim-causal-call-v2", b"abc", b"", b"7"],
                "2324521127883dac5dd8adc5646d4add686bd2c133f44773cbfce5c4124d55fc",
            ),
            (
                &[b"ab", b"c"],
                "601d5476e2ccfe2c87a2bba7a322659734a05749d5b5aa781f513e4912db0d5f",
            ),
            (
                &["olá\0\n".as_bytes(), &[0xff, 0x00, 0x7f]],
                "71c8c02ff5d9b0c701d74a5236c5834d03089a6b4749e9805402fc8ab746830f",
            ),
        ];
        for (fields, expected) in cases {
            assert_eq!(hash_fields(fields), expected);
        }
        assert_ne!(hash_fields(&[b"ab", b"c"]), hash_fields(&[b"a", b"bc"]));
    }

    #[test]
    fn read_presentation_caps_preserve_source_and_continuation() {
        let source = include_str!("../runtime/mod.rs");
        let records = source
            .split_inclusive('\n')
            .map(str::to_owned)
            .collect::<Vec<_>>();
        for cap in [16, 24, 32, 64].map(|kib| kib * 1024) {
            let (mut offset, mut pages, mut bytes) = (0, 0, 0);
            let mut recovered = String::new();
            let mut first_bytes = 0;
            while offset < records.len() {
                let end = (offset + MAX_READ_LINES_CAP).min(records.len());
                let presentation = present_read_records(
                    offset + 1,
                    &records[offset..end],
                    (end < records.len()).then_some(end + 1),
                    PresentationBudget { max_bytes: cap },
                );
                assert!(presentation.delivered_records > 0);
                assert!(presentation.text.len() <= cap);
                let delivered = records[offset..offset + presentation.delivered_records].concat();
                assert!(presentation.text.starts_with(&delivered));
                recovered.push_str(&delivered);
                offset += presentation.delivered_records;
                if !presentation.complete {
                    assert!(presentation
                        .text
                        .contains(&format!("\"offset\": {}", offset + 1)));
                }
                if pages == 0 {
                    first_bytes = presentation.text.len();
                }
                pages += 1;
                bytes += presentation.text.len();
            }
            assert_eq!(recovered, source);
            eprintln!("read cap={cap} first_bytes={first_bytes} pages={pages} delivered_bytes={bytes} source_bytes={}", source.len());
        }
    }

    fn workspace(label: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let path = std::env::temp_dir().join(format!("slim-admission-{label}-{stamp}"));
        fs::create_dir_all(&path).expect("workspace");
        path
    }

    fn prepare(root: &Path, name: &str, arguments: Value) -> PreparedToolInvocation {
        PreparedToolInvocation::new(
            OperatingMode::Auto,
            root,
            name,
            &arguments.to_string(),
            None,
        )
    }

    #[test]
    fn read_projection_preserves_crlf_and_reports_oversized_records() {
        let records = (0..5)
            .map(|index| format!("line-{index}{}\r\n", "x".repeat(24)))
            .collect::<Vec<_>>();
        let source = ToolPresentationSource::Read {
            prefix: String::new(),
            full: records.concat(),
            first: 7,
            records: records.clone(),
            next_offset: None,
        };
        let limited = source.present(PresentationBudget { max_bytes: 120 });
        assert!(limited.delivered_records > 0 && limited.delivered_records < records.len());
        assert!(limited.text.starts_with(&records[0]));
        assert!(limited.text.contains("\r\n"));
        assert!(limited.text.contains("\"offset\": 8"), "{}", limited.text);
        assert!(!limited.oversized_record);

        let oversized = ToolPresentationSource::Read {
            prefix: String::new(),
            full: "é".repeat(128),
            first: 42,
            records: vec!["é".repeat(128)],
            next_offset: None,
        }
        .present(PresentationBudget { max_bytes: 24 });
        assert_eq!(oversized.delivered_records, 0);
        assert!(oversized.oversized_record);
        assert!(oversized.text.contains("\"offset\": 42"));
        assert!(oversized.text.contains("request a narrower page"));
        assert!(oversized
            .text
            .contains("searching for a distinctive substring"));
    }

    #[test]
    fn code_intel_projection_keeps_grouped_reference_cursor_and_revision() {
        let outcome = crate::codeintel::CodeIntelOutcome {
            meta: crate::codeintel::CodeIntelMeta {
                server: "fixture".into(),
                state: crate::codeintel::CodeIntelServerState::Ready,
                completeness: crate::codeintel::CodeIntelCompleteness::Complete,
                document_version: Some(4),
                stale: false,
                elapsed_ms: 2,
            },
            payload: json!({
                "offset": 4,
                "total": 7,
                "shown": 3,
                "has_more": true,
                "next_offset": 8,
                "revision": 19,
                "files": [
                    {"file":"src/a.rs", "count":2, "results":[
                        {"line":10,"column":2,"context":"first"},
                        {"line":20,"column":4,"context":"second"}
                    ]},
                    {"file":"src/b.rs", "count":1, "results":[
                        {"line":30,"column":6,"context":"third"}
                    ]}
                ],
                "symbol":"target"
            }),
        };
        let full = code_intel::render_code_intel("references", &outcome);
        let presentation = code_intel::presentation_for_code_intel("references", &outcome);
        assert_eq!(presentation.full, full);
        assert_eq!(presentation.records.len(), 3);
        assert_eq!(
            presentation.header_for_count(2),
            "code_intel references: target - 2 of 7 across 2 file(s) | complete"
        );
        assert_eq!(
            presentation.continuation_for_count(1).as_deref(),
            Some("more results; pass \"offset\": 6, \"revision\": 19 for the next page")
        );
    }

    fn ready_outcome(payload: Value) -> crate::codeintel::CodeIntelOutcome {
        crate::codeintel::CodeIntelOutcome {
            meta: crate::codeintel::CodeIntelMeta {
                server: "fixture".into(),
                state: crate::codeintel::CodeIntelServerState::Ready,
                completeness: crate::codeintel::CodeIntelCompleteness::Complete,
                document_version: Some(1),
                stale: false,
                elapsed_ms: 1,
            },
            payload,
        }
    }

    /// The budgeted projection is built from the same records as the full
    /// text: trimming drops whole records, never the details of kept ones.
    #[test]
    fn code_intel_budgeted_text_keeps_the_details_of_the_full_text() {
        let long_detail = "d".repeat(400);
        let symbols = (0..8)
            .map(|index| {
                json!({"name": format!("item{index}"), "kind": "function", "file": "src/lib.rs",
                    "line": index + 1, "column": 1, "detail": long_detail})
            })
            .collect::<Vec<_>>();
        for (action, payload, detail) in [
            (
                "diagnostics",
                json!({"total": 2, "files": [{"file": "src/lib.rs", "count": 2, "diagnostics": [
                    {"severity": "error", "line": 3, "column": 5, "code": "E0308",
                        "source": "rustc", "message": "mismatched types"},
                    {"severity": "warning", "line": 9, "column": 1, "code": "unused",
                        "source": "rustc", "message": format!("unused variable {}", "x".repeat(300))}
                ]}]}),
                "[E0308] (rustc): mismatched types",
            ),
            (
                "definition",
                json!({"found": true, "file": "src/lib.rs", "line": 2, "column": 4,
                    "preview": format!("fn target() {{ {} }}", "y".repeat(300)), "locations_received": 3,
                    "locations_out_of_scope": 0}),
                "(3 in-scope locations; showing the first)",
            ),
            (
                "symbol",
                json!({"kind": "document", "symbols": symbols}),
                "symbol details truncated",
            ),
        ] {
            let outcome = ready_outcome(payload);
            let full = code_intel::render_code_intel(action, &outcome);
            assert!(full.contains(detail), "{action} full: {full}");
            let presentation = code_intel::presentation_for_code_intel(action, &outcome);
            let one_record = presentation.render(1).len();
            assert!(one_record < full.len(), "{action}");
            let source = ToolPresentationSource::CodeIntel {
                prefix: String::new(),
                presentation,
            };
            let limited = source.present(PresentationBudget {
                max_bytes: one_record,
            });
            assert_eq!(limited.delivered_records, 1, "{action}: {}", limited.text);
            assert!(limited.text.contains(detail), "{action}: {}", limited.text);
            let complete = source.present(PresentationBudget {
                max_bytes: usize::MAX,
            });
            assert_eq!(complete.text, full, "{action}");
        }
    }

    #[test]
    fn code_intel_final_symbol_page_keeps_validity_when_budget_omits_rows() {
        let outcome = crate::codeintel::CodeIntelOutcome {
            meta: crate::codeintel::CodeIntelMeta {
                server: "fixture".into(),
                state: crate::codeintel::CodeIntelServerState::Ready,
                completeness: crate::codeintel::CodeIntelCompleteness::Complete,
                document_version: Some(9),
                stale: false,
                elapsed_ms: 1,
            },
            payload: json!({
                "kind":"document",
                "offset":3,
                "revision":23,
                "has_more":false,
                "symbols":[
                    {"name":"alpha","kind":"function","file":"src/lib.rs","line":1,"column":1},
                    {"name":"beta","kind":"function","file":"src/lib.rs","line":2,"column":1}
                ]
            }),
        };
        let presentation = code_intel::presentation_for_code_intel("symbol", &outcome);
        let continuation = presentation
            .continuation
            .as_ref()
            .expect("offset/revision preserve page validity");
        assert_eq!(continuation.next_offset, None);
        assert_eq!(continuation.offset, Some(3));
        let source = ToolPresentationSource::CodeIntel {
            prefix: String::new(),
            presentation,
        };
        let limited = source.present(PresentationBudget { max_bytes: 96 });
        assert!(limited.delivered_records < 2, "{}", limited.text);
        assert!(limited.text.contains("document_version: 9"));
        assert!(limited.text.contains("offset\": 3"), "{}", limited.text);
        assert!(limited.text.contains("revision\": 23"), "{}", limited.text);

        let empty_outcome = crate::codeintel::CodeIntelOutcome {
            meta: crate::codeintel::CodeIntelMeta {
                server: "fixture".into(),
                state: crate::codeintel::CodeIntelServerState::Ready,
                completeness: crate::codeintel::CodeIntelCompleteness::Complete,
                document_version: Some(10),
                stale: false,
                elapsed_ms: 1,
            },
            payload: json!({"kind":"document", "offset":3, "revision":24, "has_more":false, "symbols":[]}),
        };
        let empty = code_intel::presentation_for_code_intel("symbol", &empty_outcome);
        let empty_source = ToolPresentationSource::CodeIntel {
            prefix: String::new(),
            presentation: empty,
        };
        let empty_limited = empty_source.present(PresentationBudget { max_bytes: 0 });
        assert_eq!(empty_limited.delivered_records, 0);
        assert!(empty_limited.text.contains("code_intel action=symbol"));
        assert!(empty_limited.text.contains("document_version: 10"));
    }

    #[test]
    fn search_max_entries_alias_is_bounded_and_conflict_checked() {
        let root = workspace("search-limit-alias");
        let canonical = prepare(&root, "search", json!({"query":"needle", "max_hits":2}));
        for args in [
            json!({"query":"needle", "max_entries":2}),
            json!({"query":"needle", "max_entries":2, "max_hits":2}),
        ] {
            let alias = prepare(&root, "search", args);
            assert!(alias.error.is_none(), "{:?}", alias.error);
            assert_eq!(alias.canonical_fingerprint, canonical.canonical_fingerprint);
            assert!(alias
                .admission_notes
                .iter()
                .any(|note| note.contains("max_entries -> max_hits")));
        }
        for value in [json!(0), json!(-1), json!(null)] {
            assert!(prepare(
                &root,
                "search",
                json!({"query":"needle", "max_entries":value})
            )
            .error
            .is_some());
        }
        // Over the cap is clamped and a numeric string is a number (see the
        // admission tests below); neither is an error any more.
        let capped = prepare(
            &root,
            "search",
            json!({"query":"needle", "max_hits":MAX_HITS_CAP}),
        );
        for value in [json!(MAX_HITS_CAP + 1), json!(MAX_HITS_CAP.to_string())] {
            let alias = prepare(
                &root,
                "search",
                json!({"query":"needle", "max_entries":value}),
            );
            assert!(alias.error.is_none(), "{:?}", alias.error);
            assert_eq!(alias.canonical_fingerprint, capped.canonical_fingerprint);
        }
        assert!(prepare(
            &root,
            "search",
            json!({"query":"needle", "max_entries":2, "max_hits":3})
        )
        .error
        .is_some());
        assert!(prepare(
            &root,
            "search",
            json!({"query":"needle", "invented_limit":2})
        )
        .error
        .is_some());
    }

    #[test]
    fn read_lines_alias_is_bounded_conflict_checked_and_identity_stable() {
        let root = workspace("read-lines");
        fs::write(root.join("text.txt"), "one\ntwo\n").expect("fixture");

        let alias = prepare(&root, "read", json!({"path":"text.txt", "lines":2}));
        let canonical = prepare(&root, "read", json!({"path":"text.txt", "max_lines":2}));
        assert!(alias.error.is_none(), "{:?}", alias.error);
        assert_eq!(alias.canonical_fingerprint, canonical.canonical_fingerprint);
        assert!(alias
            .admission_notes
            .iter()
            .any(|note| note.contains("lines") && note.contains("max_lines")));

        let equal = prepare(
            &root,
            "read",
            json!({"path":"text.txt", "lines":2, "max_lines":2}),
        );
        assert_eq!(equal.canonical_fingerprint, canonical.canonical_fingerprint);
        for lines in [json!(0), json!(MAX_READ_LINES_CAP + 1), json!("2")] {
            let rejected = prepare(&root, "read", json!({"path":"text.txt", "lines":lines}));
            assert!(rejected.error.is_some(), "accepted invalid lines: {lines}");
        }
        let conflict = prepare(
            &root,
            "read",
            json!({"path":"text.txt", "lines":1, "max_lines":2}),
        );
        assert!(conflict.error.is_some());

        let omitted = prepare(&root, "read", json!({"path":"text.txt"}));
        let explicit = prepare(
            &root,
            "read",
            json!({"path":"text.txt", "max_lines":MAX_READ_LINES_CAP}),
        );
        assert_ne!(
            omitted.canonical_fingerprint,
            explicit.canonical_fingerprint
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn native_unknown_fields_are_rejected_without_restricting_mcp_payloads() {
        let root = workspace("unknown-fields");
        fs::write(root.join("text.txt"), "one\n").expect("fixture");
        let read = prepare(&root, "read", json!({"path":"text.txt", "extra":true}));
        assert!(read.error.is_some());
        let patch = prepare(
            &root,
            "patch",
            json!({"path":"text.txt", "edits":[{"expected":"one", "replacement":"two", "extra":true}]}),
        );
        assert!(patch.error.is_some());
        let legacy = prepare(
            &root,
            "patch",
            json!({"path":"text.txt", "expected":"one", "replacement":"two"}),
        );
        let batch = prepare(
            &root,
            "patch",
            json!({"path":"text.txt", "edits":[{"expected":"one", "replacement":"two"}]}),
        );
        assert!(legacy.error.is_none(), "{:?}", legacy.error);
        assert_eq!(legacy.canonical_fingerprint, batch.canonical_fingerprint);
        let single = prepare(
            &root,
            "patch",
            json!({"path":"text.txt", "edits":{"expected":"one", "replacement":"two"}}),
        );
        assert!(single.error.is_none(), "{:?}", single.error);
        assert_eq!(single.canonical_fingerprint, batch.canonical_fingerprint);
        let mcp = prepare(&root, "mcp", json!({"server":"fixture", "extra":true}));
        assert!(
            mcp.error.is_none(),
            "MCP payload was filtered: {:?}",
            mcp.error
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn context_cursor_timeout_and_code_intel_use_effective_identity() {
        let root = workspace("effective-values");
        fs::write(root.join("text.txt"), "needle\ncontext\n").expect("fixture");

        let capped = prepare(
            &root,
            "search",
            json!({"path":"text.txt", "query":"needle", "context_lines":10}),
        );
        let explicit_cap = prepare(
            &root,
            "search",
            json!({"path":"text.txt", "query":"needle", "context_lines":3}),
        );
        assert!(capped.error.is_none(), "{:?}", capped.error);
        assert_eq!(
            capped.canonical_fingerprint,
            explicit_cap.canonical_fingerprint
        );
        assert!(capped
            .admission_notes
            .iter()
            .any(|note| note.contains("context_lines") && note.contains("10")));
        let negative = prepare(
            &root,
            "search",
            json!({"path":"text.txt", "query":"needle", "context_lines":-1}),
        );
        assert!(negative.error.is_some());

        let blank_cursor = prepare(&root, "list", json!({"path":".", "cursor":"  "}));
        let no_cursor = prepare(&root, "list", json!({"path":"."}));
        assert_eq!(
            blank_cursor.canonical_fingerprint,
            no_cursor.canonical_fingerprint
        );
        let trimmed_cursor = prepare(
            &root,
            "search",
            json!({"path":"text.txt", "query":"needle", "cursor":"  token  "}),
        );
        let canonical_cursor = prepare(
            &root,
            "search",
            json!({"path":"text.txt", "query":"needle", "cursor":"token"}),
        );
        assert_eq!(
            trimmed_cursor.canonical_fingerprint,
            canonical_cursor.canonical_fingerprint
        );

        for timeout in [json!(0), json!(super::super::MAX_SHELL_TIMEOUT_MS + 1)] {
            let rejected = prepare(
                &root,
                "shell",
                json!({"command":"echo", "timeout_ms":timeout}),
            );
            assert!(
                rejected.error.is_some(),
                "accepted invalid timeout: {timeout}"
            );
        }

        fs::write(root.join("lib.rs"), "fn target() {}\n").expect("code fixture");
        let max_zero = prepare(
            &root,
            "code_intel",
            json!({"action":"symbol", "path":"lib.rs", "max_results":0}),
        );
        let max_one = prepare(
            &root,
            "code_intel",
            json!({"action":"symbol", "path":"lib.rs", "max_results":1}),
        );
        assert!(max_zero.error.is_none(), "{:?}", max_zero.error);
        assert_eq!(
            max_zero.canonical_fingerprint,
            max_one.canonical_fingerprint
        );
        let max_default = prepare(
            &root,
            "code_intel",
            json!({"action":"symbol", "path":"lib.rs"}),
        );
        let max_twenty = prepare(
            &root,
            "code_intel",
            json!({"action":"symbol", "path":"lib.rs", "max_results":20}),
        );
        assert_eq!(
            max_default.canonical_fingerprint,
            max_twenty.canonical_fingerprint
        );
        let symbol_query = prepare(
            &root,
            "code_intel",
            json!({"action":"symbol", "query":"target"}),
        );
        let symbol_query_null_path = prepare(
            &root,
            "code_intel",
            json!({"action":"symbol", "path":null, "query":"target"}),
        );
        assert_eq!(
            symbol_query.canonical_fingerprint,
            symbol_query_null_path.canonical_fingerprint
        );
        let status = prepare(&root, "code_intel", json!({"action":"status"}));
        let status_with_ignored = prepare(
            &root,
            "code_intel",
            json!({"action":"status", "max_results":20, "include_info":false, "query":"ignored"}),
        );
        assert_eq!(
            status.canonical_fingerprint,
            status_with_ignored.canonical_fingerprint
        );
        let diagnostics = prepare(
            &root,
            "code_intel",
            json!({"action":"diagnostics", "path":"lib.rs", "offset":0, "revision":null}),
        );
        let diagnostics_canonical = prepare(
            &root,
            "code_intel",
            json!({"action":"diagnostics", "path":"lib.rs"}),
        );
        assert_eq!(
            diagnostics.canonical_fingerprint,
            diagnostics_canonical.canonical_fingerprint
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn code_intel_server_survives_admission_and_separates_request_identity() {
        let root = workspace("intel-server");
        fs::write(root.join("app.ts"), "export const target = 1;\n").expect("fixture");
        for action in ["symbol", "diagnostics"] {
            for path in [None, Some("app.ts")] {
                let mut args = json!({"action": action, "query": "target", "server": "typescript-language-server"});
                if let Some(path) = path {
                    args["path"] = json!(path);
                }
                let prepared = prepare(&root, "code_intel", args.clone());
                assert!(prepared.error.is_none(), "{:?}", prepared.error);
                let server = match &prepared.arguments {
                    PreparedToolArguments::CodeIntel(CodeIntelRequest::Symbols(query)) => {
                        assert_eq!(query.path.is_some(), path.is_some());
                        query.server.as_deref()
                    }
                    PreparedToolArguments::CodeIntel(CodeIntelRequest::Diagnostics(query)) => {
                        assert_eq!(query.path.is_some(), path.is_some());
                        query.server.as_deref()
                    }
                    other => panic!("server filter lost before execution: {other:?}"),
                };
                assert_eq!(server, Some("typescript-language-server"));
                args["server"] = json!("rust-analyzer");
                let different = prepare(&root, "code_intel", args.clone());
                assert!(different.error.is_none(), "{:?}", different.error);
                assert_ne!(
                    prepared.canonical_fingerprint,
                    different.canonical_fingerprint
                );
                args.as_object_mut().unwrap().remove("server");
                let inferred = prepare(&root, "code_intel", args);
                assert!(inferred.error.is_none(), "{:?}", inferred.error);
                assert_ne!(
                    prepared.canonical_fingerprint,
                    inferred.canonical_fingerprint
                );
            }
        }
        let status = crate::tools::ToolRegistry::default().prepare_invocation(
            OperatingMode::Auto,
            &root,
            "code_intel",
            r#"{"action":"status","server":"rust-analyzer"}"#,
        );
        assert!(status.structural_rejection);
        assert_eq!(
            status.error.as_deref(),
            Some("server is supported only for symbol and diagnostics")
        );
        assert!(matches!(status.arguments, PreparedToolArguments::External));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn shell_double_encoded_args_preserve_identity_and_never_split_commands() {
        let root = workspace("shell-json-args");
        let values = vec!["check.py", "two words", "a;b", "$(literal)", ""];
        let canonical = prepare(&root, "shell", json!({"command":"python", "args":values}));
        let encoded = prepare(
            &root,
            "shell",
            json!({"command":"python", "args":serde_json::to_string(&values).unwrap()}),
        );
        assert!(encoded.error.is_none(), "{:?}", encoded.error);
        assert_eq!(
            canonical.canonical_fingerprint,
            encoded.canonical_fingerprint
        );
        match &encoded.arguments {
            PreparedToolArguments::Shell { command, args, .. } => {
                assert_eq!(command, "python");
                assert_eq!(
                    args.as_deref(),
                    Some(
                        values
                            .iter()
                            .map(|v| v.to_string())
                            .collect::<Vec<_>>()
                            .as_slice()
                    )
                );
            }
            _ => panic!("expected a typed shell invocation"),
        }
        assert!(encoded
            .admission_notes
            .iter()
            .any(|note| note.contains("decoded once")));
        for invalid in [
            "check.py --flag",
            "[1]",
            "[true]",
            r#"[["check.py"]]"#,
            r#"{"0":"check.py"}"#,
            r#""[\"check.py\"]""#,
            "null",
        ] {
            let call = prepare(&root, "shell", json!({"command":"python", "args":invalid}));
            assert!(call.error.is_some(), "{invalid}");
            assert!(matches!(call.arguments, PreparedToolArguments::External));
        }
        let too_large = serde_json::to_string(&vec!["x".repeat(65536)]).unwrap();
        assert!(prepare(
            &root,
            "shell",
            json!({"command":"python", "args":too_large})
        )
        .error
        .is_some());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn absolute_paths_inside_the_workspace_are_accepted_and_outside_stay_blocked() {
        let root = workspace("absolute-path");
        fs::write(root.join("inside.txt"), "x").unwrap();
        let outside = workspace("absolute-path-outside");
        fs::write(outside.join("secret.txt"), "x").unwrap();

        let inside = root.join("inside.txt");
        let call = prepare(&root, "read", json!({"path": inside.to_str().unwrap()}));
        assert!(call.error.is_none(), "{:?}", call.error);
        assert!(call
            .admission_notes
            .iter()
            .any(|note| note.contains("absolute path inside the workspace")));
        assert_eq!(
            call.target_paths,
            [fs::canonicalize(root.join("inside.txt")).unwrap()]
        );

        // A file that does not exist yet stays reachable for `write`.
        let created = root.join("new").join("file.txt");
        let call = prepare(
            &root,
            "write",
            json!({"path": created.to_str().unwrap(), "content": "x"}),
        );
        assert!(call.error.is_none(), "{:?}", call.error);

        for escape in [
            outside.join("secret.txt").to_str().unwrap().to_owned(),
            root.join("..")
                .join("elsewhere.txt")
                .to_str()
                .unwrap()
                .to_owned(),
        ] {
            let call = prepare(&root, "read", json!({"path": escape}));
            assert!(call.error.is_some(), "{escape} must stay blocked");
        }
        let _ = fs::remove_dir_all(root);
        let _ = fs::remove_dir_all(outside);
    }

    #[test]
    fn powershell_command_scripts_are_checked_for_bash_syntax() {
        let root = workspace("ps-script");
        let heredoc = prepare(
            &root,
            "shell",
            json!({
                "command": "powershell",
                "args": ["-NoProfile", "-Command", "python - <<'PY'\nprint(1)\nPY"]
            }),
        );
        assert!(heredoc.error.is_none(), "{:?}", heredoc.error);
        assert!(heredoc
            .admission_notes
            .iter()
            .any(|note| note.contains("possible bash syntax")));
        let clean = prepare(
            &root,
            "shell",
            json!({
                "command": "powershell",
                "args": ["-NoProfile", "-Command", "Get-ChildItem -Force"]
            }),
        );
        assert!(
            clean.admission_notes.is_empty(),
            "{:?}",
            clean.admission_notes
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn shell_admission_guides_common_model_slips() {
        let root = workspace("shell-admission");

        let payload = prepare(
            &root,
            "shell",
            json!({"command":"{\"args\":[\"-NoProfile\",\"-Command\",\"echo hi\"],\"timeout_ms\":15000}"}),
        );
        assert_eq!(
            payload.error.as_deref(),
            Some(
                "shell command must be a command line, not a JSON tool payload; pass the command text in `command`"
            )
        );

        let program_line = prepare(
            &root,
            "shell",
            json!({"command":"python check.py", "args":[]}),
        );
        assert!(program_line.error.is_none(), "{:?}", program_line.error);
        assert!(program_line
            .admission_notes
            .iter()
            .any(|note| note.contains("executable name alone")));
        let repeated = prepare(
            &root,
            "shell",
            json!({
                "command":"Get-ChildItem -Path 'D:/x y' -Recurse",
                "args":["Get-ChildItem", "-Path", "'D:/x y'", "-Recurse"]
            }),
        );
        assert!(repeated.error.is_none(), "{:?}", repeated.error);
        assert!(matches!(
            &repeated.arguments,
            PreparedToolArguments::Shell { args: None, .. }
        ));
        assert!(repeated
            .admission_notes
            .iter()
            .any(|note| note.contains("repeated the words")));
        let program_path = prepare(
            &root,
            "shell",
            json!({"command":"C:\\Program Files\\tool\\run.exe", "args":["-v"]}),
        );
        assert!(
            program_path.admission_notes.is_empty(),
            "{:?}",
            program_path.admission_notes
        );

        // Outside Windows the script form is bash: bash syntax gets no note.
        let bash = prepare(&root, "shell", json!({"command":"ls -la | head -5"}));
        assert!(bash.error.is_none(), "{:?}", bash.error);
        assert_eq!(
            bash.admission_notes
                .iter()
                .any(|note| note.contains("bash syntax")),
            cfg!(windows)
        );
        let powershell = prepare(
            &root,
            "shell",
            json!({"command":"Get-ChildItem | Select-Object -First 5"}),
        );
        assert!(powershell.error.is_none());
        assert!(powershell.admission_notes.is_empty());
        let script_block = prepare(&root, "shell", json!({"command":"{ echo hi }"}));
        assert!(script_block.error.is_none(), "{:?}", script_block.error);
        let bash_literal = prepare(&root, "shell", json!({"command":"Write-Output 'head -5'"}));
        assert!(bash_literal.error.is_none(), "{:?}", bash_literal.error);
        assert_eq!(
            bash_literal
                .admission_notes
                .iter()
                .any(|note| note.contains("possible") && note.contains("compatibility/quoting")),
            cfg!(windows),
            "{:?}",
            bash_literal.admission_notes
        );

        let inline_eval = prepare(
            &root,
            "shell",
            json!({"command":"python -c \"import sys\nprint(sys.argv)\""}),
        );
        assert!(inline_eval.error.is_none(), "{:?}", inline_eval.error);
        assert!(
            inline_eval
                .admission_notes
                .iter()
                .any(|note| note.contains("possible quoting risk")
                    && note.contains("if parsing fails")),
            "{:?}",
            inline_eval.admission_notes
        );
        assert!(
            inline_eval
                .admission_notes
                .iter()
                .all(|note| !note.contains("breaks quoting")),
            "{:?}",
            inline_eval.admission_notes
        );
        let single_line_eval = prepare(&root, "shell", json!({"command":"python -c \"print(1)\""}));
        assert!(single_line_eval.admission_notes.is_empty());
        let multiline_script =
            prepare(&root, "shell", json!({"command":"$x = 1\nWrite-Output $x"}));
        assert!(multiline_script.admission_notes.is_empty());
        let multiline_non_eval = prepare(
            &root,
            "shell",
            json!({"command":"Write-Output 'head -5'\nWrite-Output done"}),
        );
        assert!(
            multiline_non_eval.error.is_none(),
            "{:?}",
            multiline_non_eval.error
        );
        assert!(
            multiline_non_eval
                .admission_notes
                .iter()
                .all(|note| !note.contains("quoting risk")),
            "{:?}",
            multiline_non_eval.admission_notes
        );
        let eval_program_form = prepare(
            &root,
            "shell",
            json!({"command":"python", "args":["-c", "import sys\nprint(sys.argv)"]}),
        );
        assert!(eval_program_form.admission_notes.is_empty());

        // Bash-only forms that PowerShell parses differently are named too.
        for script in [
            "rm -rf build",
            "rm -r build",
            "cp -r a b",
            "touch x.txt",
            "curl -s https://example.test",
        ] {
            let bash = prepare(&root, "shell", json!({"command": script}));
            assert_eq!(
                bash.admission_notes
                    .iter()
                    .any(|note| note.contains("bash syntax")),
                cfg!(windows),
                "{script}: {:?}",
                bash.admission_notes
            );
        }
        assert!(prepare(
            &root,
            "shell",
            json!({"command":"Remove-Item -Recurse build"})
        )
        .admission_notes
        .is_empty());
        // Inside a word is not a command: `tools -`, `--source`.
        for script in [
            "Write-Output 'cargo run --bin tools -- x'",
            "winget install --source winget",
            "Get-Item xyz-ls -Force",
            "Write-Output pre-touch x",
        ] {
            let call = prepare(&root, "shell", json!({"command": script}));
            assert!(
                call.admission_notes.is_empty(),
                "{script}: {:?}",
                call.admission_notes
            );
        }
        // Where a command or argument starts, it still counts.
        for script in [
            "Get-Item x; ls -la",
            "Get-Item x | head -5",
            "(ls -la)",
            "cmd & touch y",
            "foo 2>/dev/null",
            "Write-Output 'head -5'",
        ] {
            let call = prepare(&root, "shell", json!({"command": script}));
            assert_eq!(!call.admission_notes.is_empty(), cfg!(windows), "{script}");
        }

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn unknown_arguments_list_the_valid_fields_of_the_tool() {
        let root = workspace("unknown-lists-fields");
        fs::write(root.join("a.txt"), "one\n").expect("fixture");
        for (tool, arguments, fields) in [
            (
                "read",
                json!({"path":"a.txt", "extra":1}),
                "path, offset, max_lines, lines",
            ),
            (
                "write",
                json!({"path":"a.txt", "content":"x", "extra":1}),
                "path, content, expected, then_run",
            ),
            (
                "shell",
                json!({"command":"echo", "extra":1}),
                "command, args, timeout_ms, yield_ms, background, stdin",
            ),
        ] {
            let error = prepare(&root, tool, arguments).error.expect("rejected");
            assert!(
                error.contains("`extra`") && error.contains(&format!("valid fields: {fields}")),
                "{error}"
            );
        }
        let error = prepare(
            &root,
            "patch",
            json!({"path":"a.txt", "edits":[{"expected":"one", "replacement":"two", "extra":1}]}),
        )
        .error
        .expect("rejected");
        assert!(
            error.ends_with("valid fields: expected, replacement, replace_all"),
            "{error}"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_near_spelling_of_one_field_names_that_field() {
        let root = workspace("unknown-near-field");
        fs::write(root.join("a.txt"), "one\n").expect("fixture");
        for (tool, arguments, expected) in [
            (
                "shell",
                json!({"command":"echo", "timeout":5}),
                "shell has unknown argument `timeout`; use `timeout_ms`",
            ),
            (
                "shell",
                json!({"command":"echo", "yield_wait_ms":5}),
                "shell has unknown argument `yield_wait_ms`; use `yield_ms`",
            ),
            (
                "read",
                json!({"path":"a.txt", "offsets":1}),
                "read has unknown argument `offsets`; use `offset`",
            ),
        ] {
            let error = prepare(&root, tool, arguments).error.expect("rejected");
            assert_eq!(error, expected);
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn nearest_native_field_requires_one_unambiguous_match() {
        let shell = native_argument_keys("shell").expect("shell keys");
        assert_eq!(nearest_native_field("YIELD-TIME-MS", shell), Some("yield_ms"));
        assert_eq!(nearest_native_field("extra", shell), None);
        assert_eq!(nearest_native_field("", shell), None);
        // `max` leads both read limits: no single answer.
        assert_eq!(
            nearest_native_field("max", &["max_lines", "max_entries"]),
            None
        );
        assert_eq!(edit_distance("max_line", "max_lines"), 1);
        assert_eq!(edit_distance("", "abc"), 3);
    }

    #[test]
    fn common_argument_spellings_are_admitted_with_a_note() {
        let root = workspace("argument-aliases");
        fs::write(root.join("a.txt"), "one\n").expect("fixture");
        let note = |call: &PreparedToolInvocation, text: &str| {
            assert!(call.error.is_none(), "{:?}", call.error);
            assert!(
                call.admission_notes.iter().any(|note| note.contains(text)),
                "{text}: {:?}",
                call.admission_notes
            );
        };
        let canonical = prepare(&root, "read", json!({"path":"a.txt", "max_lines":2}));
        for path in ["file_path", "filepath", "file"] {
            let call = prepare(&root, "read", json!({path:"a.txt", "max_lines":2}));
            note(&call, &format!("{path} -> path"));
            assert_eq!(call.canonical_fingerprint, canonical.canonical_fingerprint);
        }
        let limit = prepare(&root, "read", json!({"path":"a.txt", "limit":2}));
        note(&limit, "limit -> max_lines");
        assert_eq!(limit.canonical_fingerprint, canonical.canonical_fingerprint);
        let query = prepare(&root, "search", json!({"query":"one"}));
        for alias in ["pattern", "regex"] {
            let call = prepare(&root, "search", json!({alias:"one"}));
            note(&call, &format!("{alias} -> query"));
            assert_eq!(call.canonical_fingerprint, query.canonical_fingerprint);
        }
        // A description on shell is a label: ignored, and not part of identity.
        let plain = prepare(&root, "shell", json!({"command":"echo hi"}));
        let described = prepare(
            &root,
            "shell",
            json!({"command":"echo hi", "description":"say hi"}),
        );
        assert!(described.error.is_none(), "{:?}", described.error);
        assert_eq!(described.canonical_fingerprint, plain.canonical_fingerprint);
        // Codex `exec_command` spellings name the same shell fields.
        let yielded = prepare(&root, "shell", json!({"command":"echo hi", "yield_ms":500}));
        let codex = prepare(
            &root,
            "shell",
            json!({"cmd":"echo hi", "yield_time_ms":500}),
        );
        note(&codex, "cmd -> command");
        note(&codex, "yield_time_ms -> yield_ms");
        assert_eq!(codex.canonical_fingerprint, yielded.canonical_fingerprint);
        let clash = prepare(
            &root,
            "shell",
            json!({"command":"echo hi", "yield_ms":500, "yield_time_ms":900}),
        );
        assert!(
            clash
                .error
                .as_deref()
                .is_some_and(|error| error.contains("`yield_time_ms` conflicts with `yield_ms`")),
            "{:?}",
            clash.error
        );
        // The same value spelled twice is fine; a contradiction is not.
        let same = prepare(&root, "read", json!({"path":"a.txt", "file_path":"a.txt"}));
        assert!(same.error.is_none(), "{:?}", same.error);
        let contradiction = prepare(&root, "read", json!({"path":"a.txt", "file_path":"b.txt"}));
        assert!(
            contradiction
                .error
                .as_deref()
                .is_some_and(|error| error.contains("`file_path` conflicts with `path`")),
            "{:?}",
            contradiction.error
        );
        // `null` is an absent alias, as it is for the canonical field.
        for (tool, arguments) in [
            ("read", json!({"path":"a.txt", "file_path":null})),
            (
                "read",
                json!({"path":"a.txt", "filepath":null, "file":null}),
            ),
            ("read", json!({"path":"a.txt", "limit":null})),
            (
                "search",
                json!({"query":"one", "pattern":null, "regex":null}),
            ),
        ] {
            let call = prepare(&root, tool, arguments.clone());
            assert!(call.error.is_none(), "{arguments}: {:?}", call.error);
            assert!(
                call.admission_notes.is_empty(),
                "{:?}",
                call.admission_notes
            );
        }
        let only_alias = prepare(&root, "read", json!({"path":null, "file_path":"a.txt"}));
        assert!(only_alias.error.is_none(), "{:?}", only_alias.error);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn over_limit_sizes_are_clamped_with_a_note_but_timeout_stays_strict() {
        let root = workspace("clamped-limits");
        fs::write(root.join("a.txt"), "one\n").expect("fixture");
        let clamped = |tool: &str, arguments: Value, text: &str| {
            let call = prepare(&root, tool, arguments);
            assert!(call.error.is_none(), "{tool}: {:?}", call.error);
            assert!(
                call.admission_notes.iter().any(|note| note.contains(text)),
                "{text}: {:?}",
                call.admission_notes
            );
            call
        };
        let read = clamped(
            "read",
            json!({"path":"a.txt", "max_lines":MAX_READ_LINES_CAP + 1}),
            &format!(
                "max_lines {} -> {MAX_READ_LINES_CAP}",
                MAX_READ_LINES_CAP + 1
            ),
        );
        assert!(matches!(
            read.arguments,
            PreparedToolArguments::Read { max_lines: Some(max), .. } if max == MAX_READ_LINES_CAP
        ));
        let at_cap = prepare(
            &root,
            "read",
            json!({"path":"a.txt", "max_lines":MAX_READ_LINES_CAP}),
        );
        assert_eq!(read.canonical_fingerprint, at_cap.canonical_fingerprint);
        let list = clamped(
            "list",
            json!({"path":".", "max_entries":MAX_ENTRIES_CAP + 1}),
            "max_entries",
        );
        assert!(matches!(
            list.arguments,
            PreparedToolArguments::List { max_entries, .. } if max_entries == MAX_ENTRIES_CAP
        ));
        let search = clamped(
            "search",
            json!({"query":"one", "max_hits":MAX_HITS_CAP + 1}),
            "max_hits",
        );
        assert!(matches!(
            search.arguments,
            PreparedToolArguments::Search { max_hits, .. } if max_hits == MAX_HITS_CAP
        ));
        let alias = clamped(
            "search",
            json!({"query":"one", "max_entries":MAX_HITS_CAP + 1}),
            "max_entries -> max_hits",
        );
        assert_eq!(alias.canonical_fingerprint, search.canonical_fingerprint);
        let shell = clamped(
            "shell",
            json!({"command":"echo", "yield_ms":60_000}),
            "yield_ms 60000 -> 10000",
        );
        assert!(matches!(
            shell.arguments,
            PreparedToolArguments::Shell {
                yield_ms: 10_000,
                ..
            }
        ));
        // Zero and an excessive timeout are still mistakes, not limits.
        for (tool, arguments) in [
            ("read", json!({"path":"a.txt", "max_lines":0})),
            ("list", json!({"max_entries":0})),
            ("search", json!({"query":"one", "max_hits":0})),
            ("shell", json!({"command":"echo", "timeout_ms":u64::MAX})),
        ] {
            assert!(prepare(&root, tool, arguments).error.is_some(), "{tool}");
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn integer_fields_accept_integer_valued_strings_and_floats() {
        let root = workspace("integer-coercion");
        fs::write(root.join("a.txt"), "one\n").expect("fixture");
        let canonical = prepare(
            &root,
            "read",
            json!({"path":"a.txt", "max_lines":200, "offset":2}),
        );
        for (lines, offset) in [
            (json!("200"), json!(2)),
            (json!(200.0), json!("2")),
            (json!(" 200 "), json!(2.0)),
        ] {
            let call = prepare(
                &root,
                "read",
                json!({"path":"a.txt", "max_lines":lines, "offset":offset}),
            );
            assert!(call.error.is_none(), "{:?}", call.error);
            assert_eq!(call.canonical_fingerprint, canonical.canonical_fingerprint);
            assert!(call
                .admission_notes
                .iter()
                .any(|note| note.contains("coerced to integer")));
        }
        let shell = prepare(
            &root,
            "shell",
            json!({"command":"echo", "timeout_ms":"30000", "yield_ms":"500"}),
        );
        assert!(matches!(
            shell.arguments,
            PreparedToolArguments::Shell {
                timeout_ms: 30_000,
                yield_ms: 500,
                ..
            }
        ));
        // Anything that is not a whole non-negative number keeps failing.
        for value in [
            json!("2.5"),
            json!(2.5),
            json!("abc"),
            json!("-1"),
            json!(-1.0),
            json!(true),
        ] {
            let call = prepare(&root, "read", json!({"path":"a.txt", "max_lines":value}));
            assert!(call.error.is_some(), "accepted {value}");
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn edits_and_patterns_sent_as_a_json_string_are_decoded_once() {
        let root = workspace("json-string-fields");
        fs::write(root.join("a.txt"), "one\n").expect("fixture");
        let edits = json!([{"expected":"one", "replacement":"two"}]);
        let canonical = prepare(&root, "patch", json!({"path":"a.txt", "edits":edits}));
        for encoded in [edits.to_string(), edits[0].to_string()] {
            let call = prepare(&root, "patch", json!({"path":"a.txt", "edits":encoded}));
            assert!(call.error.is_none(), "{:?}", call.error);
            assert_eq!(call.canonical_fingerprint, canonical.canonical_fingerprint);
            assert!(call
                .admission_notes
                .iter()
                .any(|note| note.contains("edits JSON string decoded once")));
        }
        let search = prepare(&root, "search", json!({"patterns":["a", "b"]}));
        let encoded = prepare(&root, "search", json!({"patterns":"[\"a\", \"b\"]"}));
        assert!(encoded.error.is_none(), "{:?}", encoded.error);
        assert_eq!(encoded.canonical_fingerprint, search.canonical_fingerprint);
        // Not JSON, wrong JSON, or a second layer: the ordinary type errors.
        for (tool, arguments) in [
            ("search", json!({"patterns":"plain text"})),
            ("search", json!({"patterns":"{\"a\":1}"})),
            ("search", json!({"patterns":"\"[\\\"a\\\"]\""})),
            ("patch", json!({"path":"a.txt", "edits":"not json"})),
            ("patch", json!({"path":"a.txt", "edits":"3"})),
        ] {
            assert!(
                prepare(&root, tool, arguments.clone()).error.is_some(),
                "{arguments}"
            );
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_search_pattern_with_a_line_break_is_rejected_at_admission() {
        let root = workspace("pattern-line-break");
        for arguments in [
            json!({"query":"one\ntwo"}),
            json!({"patterns":["fine", "one\r\ntwo"]}),
        ] {
            let call = crate::tools::ToolRegistry::default().prepare_invocation(
                OperatingMode::Auto,
                &root,
                "search",
                &arguments.to_string(),
            );
            assert!(call.structural_rejection);
            assert!(
                call.error
                    .as_deref()
                    .is_some_and(|error| error.contains("single lines")),
                "{:?}",
                call.error
            );
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn zero_alloc_hash_fields_match_debug_formatting_exactly() {
        for kind in [DependencyKind::File, DependencyKind::Directory] {
            assert_eq!(kind.as_debug_bytes(), format!("{kind:?}").as_bytes());
        }
        for v in [
            ToolEffectClass::SnapshotRead,
            ToolEffectClass::WorkspaceMutation,
            ToolEffectClass::Validation,
            ToolEffectClass::Interaction,
            ToolEffectClass::InternalState,
            ToolEffectClass::PotentiallyVolatile,
        ] {
            assert_eq!(v.as_debug_bytes(), format!("{v:?}").as_bytes());
        }
        for v in [ToolCacheability::None, ToolCacheability::Evidence] {
            assert_eq!(v.as_debug_bytes(), format!("{v:?}").as_bytes());
        }
        for v in [
            ToolVolatility::Stable,
            ToolVolatility::ObservedWorkspace,
            ToolVolatility::ExternalInput,
            ToolVolatility::Internal,
            ToolVolatility::Volatile,
        ] {
            assert_eq!(v.as_debug_bytes(), format!("{v:?}").as_bytes());
        }
        for v in [
            ToolDependencyScope::TargetFile,
            ToolDependencyScope::ImmediateDirectory,
            ToolDependencyScope::ObservedWorkspace,
            ToolDependencyScope::Interaction,
            ToolDependencyScope::Internal,
            ToolDependencyScope::Unknown,
        ] {
            assert_eq!(v.as_debug_bytes(), format!("{v:?}").as_bytes());
        }
        for v in [ToolReplayPolicy::Never, ToolReplayPolicy::EquivalentEvidence] {
            assert_eq!(v.as_debug_bytes(), format!("{v:?}").as_bytes());
        }

        for (len, modified_nanos) in [
            (0u64, None),
            (42u64, Some(0u128)),
            (u64::MAX, Some(u128::MAX)),
            (123_456_789, Some(1_700_000_000_123_456_789)),
        ] {
            let stamp = FastStamp {
                kind: DependencyKind::File,
                len,
                modified_nanos,
                file_id: Some("7:99".into()),
                operation_digest: Some("deadbeef".into()),
            };
            let expected_digest = hash_fields(&[
                b"slim-fast-stamp-v1",
                format!("{:?}", stamp.kind).as_bytes(),
                stamp.len.to_string().as_bytes(),
                stamp.modified_nanos.unwrap_or_default().to_string().as_bytes(),
                stamp.file_id.as_deref().unwrap_or("").as_bytes(),
                stamp.operation_digest.as_deref().unwrap_or("").as_bytes(),
            ]);
            assert_eq!(stamp.digest(), expected_digest);
            let expected_cmp = hash_fields(&[
                b"slim-fast-file-identity-v1",
                stamp.len.to_string().as_bytes(),
                stamp.modified_nanos.unwrap_or_default().to_string().as_bytes(),
                stamp.file_id.as_deref().unwrap_or("").as_bytes(),
            ]);
            assert_eq!(stamp.comparison_digest().as_deref(), Some(expected_cmp.as_str()));
        }
    }

    #[test]
    fn streaming_prepared_fingerprint_is_canonical_for_large_write_and_fast_stamp_matches() {
        let nanos = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "slim-exec-stream-fp-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("large.txt");
        let body = "line with \"quotes\" and \\backslashes\\\n".repeat(4_000);
        std::fs::write(&file, &body).unwrap();

        let registry = crate::tools::ToolRegistry::default();
        let args_a = serde_json::json!({ "path": "large.txt", "content": body }).to_string();
        let args_b = format!(
            "{{\"content\":{},\"path\":\"large.txt\"}}",
            serde_json::to_string(&body).unwrap()
        );
        let args_c =
            serde_json::json!({ "path": "large.txt", "content": format!("{body}!") }).to_string();
        let prep_a = registry.prepare_invocation(OperatingMode::Auto, &root, "write", &args_a);
        let prep_b = registry.prepare_invocation(OperatingMode::Auto, &root, "write", &args_b);
        let prep_c = registry.prepare_invocation(OperatingMode::Auto, &root, "write", &args_c);
        assert_eq!(prep_a.canonical_fingerprint, prep_b.canonical_fingerprint);
        assert_ne!(prep_a.canonical_fingerprint, prep_c.canonical_fingerprint);

        // Verify fast stamp check matches unchanged file and detects synchronous overwrite.
        let opened = File::open(&file).unwrap();
        let meta = opened.metadata().unwrap();
        let dep = DependencyObservation {
            path: file.clone(),
            stamp: FastStamp::from_file(DependencyKind::File, &opened, &meta, None),
        };
        drop(opened);
        assert!(dep.stamp_matches_fast());
        std::fs::write(&file, "short\n").unwrap();
        assert!(!dep.stamp_matches_fast());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn unstructured_budget_shell_bool_validation_then_run_and_whitespace_patterns() {
        // NT-13: shell/codemode truncation must stay strictly within budget.max_bytes.
        let big = "line of output\n".repeat(400);
        for max_bytes in [10usize, 20, 32, 80, 140, 500] {
            let p = present_unstructured("shell", &big, PresentationBudget { max_bytes });
            assert!(
                p.text.len() <= max_bytes,
                "max_bytes={max_bytes} exceeded with len={}: {}",
                p.text.len(),
                p.text
            );
            assert!(
                p.text.len() < big.len(),
                "max_bytes={max_bytes} must stay shorter than input"
            );
        }

        // NT-14: shell rejects non-bool stdin/no_cache; then_run rejects background and preserves stdin/no_cache.
        let canon = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        let registry = crate::tools::ToolRegistry::default();
        let bad_stdin = registry.prepare_invocation(
            OperatingMode::Auto,
            &canon,
            "shell",
            r#"{"command":"echo hi","stdin":"yes"}"#,
        );
        assert!(bad_stdin.error.is_some());
        let bad_then_run = registry.prepare_invocation(
            OperatingMode::Auto,
            &canon,
            "write",
            r#"{"path":"x.txt","content":"hi","then_run":{"command":"echo hi","background":true}}"#,
        );
        assert!(bad_then_run.error.is_some());

        // NT-15: whitespace-only search query & patterns accepted consistently.
        let p_ws_q = registry.prepare_invocation(
            OperatingMode::Auto,
            &canon,
            "search",
            r#"{"query":"    "}"#,
        );
        assert!(p_ws_q.error.is_none(), "{:?}", p_ws_q.error);
        let p_ws_p = registry.prepare_invocation(
            OperatingMode::Auto,
            &canon,
            "search",
            r#"{"patterns":["\t"]}"#,
        );
        assert!(p_ws_p.error.is_none(), "{:?}", p_ws_p.error);
    }
}
