use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt::{self, Write as _};
use std::fs::{File, Metadata};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ignore::overrides::{Override, OverrideBuilder};
use ignore::WalkBuilder;
use sha2::{Digest, Sha256};

use super::execution::{hex_digest, utf8_ceil_boundary, utf8_floor_boundary};
use super::{
    check_cancellation, lock_mutex, new_snapshot_id, parse_cursor, DependencyKind,
    DependencyObservation, FastStamp, ToolError, ToolExecutionError,
};
use crate::runtime::CancellationToken;

pub const DEFAULT_MAX_HITS: usize = 30;
pub const MAX_HITS_CAP: usize = 500;
pub const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
pub(crate) const MAX_CONTEXT_LINES: usize = 3;
const MAX_CONTEXT_TEXT_BYTES: usize = 512;
const MAX_HIT_TEXT_BYTES: usize = 1024;
const TRUNCATION_MARKER_RESERVE_BYTES: usize = 64;
pub(crate) const MAX_SEARCH_PATTERNS: usize = 32;
const MAX_SEARCH_SNAPSHOT_HITS: usize = MAX_HITS_CAP;
// A multi-pattern search may continue past the result cap while it checks
// patterns that have not produced a retained hit yet. Keep that recovery pass
// bounded independently from the per-file and retained-hit limits.
const MAX_SEARCH_SCAN_BYTES: u64 = 64 * 1024 * 1024;
const MAX_SEARCH_SCAN_FILES: usize = 4096;
const MAX_SEARCH_SNAPSHOTS: usize = 8;
const SEARCH_SNAPSHOT_TTL: Duration = Duration::from_secs(120);
const MAX_SEARCH_IO_EXAMPLES: usize = 3;
const MAX_SEARCH_IO_EXAMPLE_BYTES: usize = 96;
/// Scans are sequential line reads of whole files; the 8 KiB default means
/// many more syscalls per file.
const SEARCH_READ_BUFFER_BYTES: usize = 64 * 1024;

pub(crate) const SKIP_DIR_NAMES: &[&str] = &[
    "node_modules",
    "target",
    "dist",
    ".git",
    ".slim",
    ".pi",
    ".venv",
];
// `.gitignore` is honored only inside a git repository; `.ignore` anywhere.
const SEARCH_SKIP_FOOTER: &str = "[skipped ignored/vendor/lockfiles; use read/list/shell]";
const CASE_VARIANT_NOTE_CHARS: usize = 80;
const HIT_WINDOW_CONTEXT_BYTES: usize = 256;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SearchHit {
    pub path: PathBuf,
    pub line: usize,
    pub text: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SearchOptions {
    pub query: String,
    pub root: PathBuf,
    pub offset: usize,
    pub max_hits: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SearchPage {
    pub hits: Vec<SearchHit>,
    pub total_seen: usize,
    pub truncated: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct MatchedSearchHit {
    pub hit: SearchHit,
    pub pattern_index: usize,
    pub context: Vec<Arc<(usize, String)>>,
}

#[derive(Clone, Debug)]
pub(crate) struct SearchScan {
    pub hits: Vec<MatchedSearchHit>,
    pub capped: bool,
    pub scan_complete: bool,
    pub work_limited: bool,
    /// Binary, oversized or invalid UTF-8 files whose text was not (fully)
    /// searched; absence claims must not cover them.
    pub unsearched_files: usize,
    pub coverage: Vec<SearchPatternCoverage>,
    pub io_failures: SearchIoSummary,
    pub dependency: DependencyObservation,
    pub bytes_read: u64,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct SearchPatternCoverage {
    /// Matching lines observed by the shared scan, including lines omitted
    /// after the retained-hit budget was reached.
    pub observed: usize,
    /// Matching lines retained in the snapshot for pagination.
    pub retained: usize,
    /// Matching lines observed but omitted by the retained-hit budget.
    pub omitted: usize,
    /// Only for a pattern a complete scan never matched: a spelling that
    /// differs in letter case and does occur.
    pub case_variant: Option<CaseVariant>,
}

#[derive(Clone, Debug)]
pub(crate) struct CaseVariant {
    pub path: PathBuf,
    pub line: usize,
    pub spelling: String,
    pub raw_spelling: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SearchIoFailureKind {
    Walk,
    Open,
    Metadata,
    Read,
}

impl SearchIoFailureKind {
    const fn index(self) -> usize {
        match self {
            Self::Walk => 0,
            Self::Open => 1,
            Self::Metadata => 2,
            Self::Read => 3,
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Walk => "walk",
            Self::Open => "open",
            Self::Metadata => "metadata",
            Self::Read => "read",
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct SearchIoSummary {
    counts: [u16; 4],
    examples: Vec<String>,
}

impl SearchIoSummary {
    fn record(&mut self, kind: SearchIoFailureKind, root: &Path, path: &Path) {
        let count = &mut self.counts[kind.index()];
        *count = (*count).saturating_add(1);
        if self.examples.len() == MAX_SEARCH_IO_EXAMPLES {
            return;
        }
        let example = bounded_search_error_path(root, path);
        if !self.examples.contains(&example) {
            self.examples.push(example);
        }
    }

    fn has_failures(&self) -> bool {
        self.counts.iter().any(|count| *count > 0)
    }

    fn total(&self) -> u32 {
        self.counts
            .iter()
            .fold(0u32, |total, count| total.saturating_add(u32::from(*count)))
    }

    fn category_counts(&self) -> String {
        [
            SearchIoFailureKind::Walk,
            SearchIoFailureKind::Open,
            SearchIoFailureKind::Metadata,
            SearchIoFailureKind::Read,
        ]
        .into_iter()
        .filter_map(|kind| {
            let count = self.counts[kind.index()];
            (count > 0).then(|| format!("{} {count}", kind.label()))
        })
        .collect::<Vec<_>>()
        .join(", ")
    }
}

#[derive(Clone, Debug)]
pub(crate) struct SearchBatchPage {
    pub hits: Vec<MatchedSearchHit>,
    pub patterns: Arc<Vec<String>>,
    pub context_lines: usize,
    pub files_only: bool,
    pub suppressed_per_file: HashMap<PathBuf, usize>,
    pub first: usize,
    pub total: usize,
    pub capped: bool,
    pub scan_complete: bool,
    pub work_limited: bool,
    pub unsearched_files: usize,
    pub coverage: Arc<Vec<SearchPatternCoverage>>,
    pub io_failures: Arc<SearchIoSummary>,
    pub next_cursor: Option<String>,
    pub(crate) snapshot_id: String,
    pub dependency: DependencyObservation,
    pub bytes_read: u64,
}

impl SearchBatchPage {
    pub(crate) fn present(&self, max_bytes: usize, display_root: &Path) -> super::ToolPresentation {
        let full = format_search_batch_page(self, display_root);
        if full.len() <= max_bytes {
            return super::ToolPresentation {
                text: full,
                delivered_records: self.hits.len(),
                complete: true,
                oversized_record: false,
            };
        }
        // Slice snapshot records, not rendered lines: several pattern matches
        // can share one line, and each hit owns its surrounding context.
        // Grouped files, shared context and the pattern legend keep the
        // rendering from being a sum of per-hit sizes, so each probe renders;
        // it borrows the hit prefix instead of cloning the whole page.
        let render = |count: usize| {
            let next = self.first.saturating_add(count);
            let next_cursor =
                (next <= self.total).then(|| format!("{}:{next:x}", self.snapshot_id));
            format_search_batch_hits(
                self,
                &self.hits[..count],
                next_cursor.as_deref(),
                display_root,
            )
        };
        let low = super::execution::fit_count(self.hits.len(), |count| {
            measure_search_batch_hits_len(self, count, display_root) <= max_bytes
        });
        let mut text = render(low);
        if low == 0 {
            let omitted_hit = "[hit with context and continuation exceeds presentation budget; no hit delivered; narrow the query or use the continuation; not safe for patch.expected]\n";
            if self.io_failures.has_failures() || self.work_limited || !self.scan_complete {
                let minimal = format_minimal_search_presentation(self);
                if minimal.len() < text.len() {
                    text = minimal;
                }
            }
            // A clean, complete scan always explains the omission; otherwise
            // only when it fits the budget.
            let clean_scan =
                !self.io_failures.has_failures() && !self.work_limited && self.scan_complete;
            if text.len().saturating_add(omitted_hit.len()) <= max_bytes || clean_scan {
                text.insert_str(0, omitted_hit);
            }
        }
        super::ToolPresentation {
            text,
            delivered_records: low,
            complete: false,
            oversized_record: low == 0,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct SearchPageOptions {
    pub offset: usize,
    pub max_hits: usize,
    pub context_lines: usize,
    pub files_only: bool,
    pub max_per_file: Option<usize>,
}

#[derive(Clone, Debug)]
pub(crate) struct SearchService {
    snapshots: Arc<Mutex<SearchSnapshotCache>>,
}

#[derive(Debug, Default)]
struct SearchSnapshotCache {
    snapshots: HashMap<String, SearchSnapshot>,
}

#[derive(Clone, Debug)]
struct SearchSnapshot {
    context_lines: usize,
    files_only: bool,
    max_per_file: Option<usize>,
    glob: Option<String>,
    root: PathBuf,
    patterns: Arc<Vec<String>>,
    hits: Arc<Vec<MatchedSearchHit>>,
    suppressed_per_file: Arc<HashMap<PathBuf, usize>>,
    capped: bool,
    scan_complete: bool,
    work_limited: bool,
    unsearched_files: usize,
    coverage: Arc<Vec<SearchPatternCoverage>>,
    io_failures: Arc<SearchIoSummary>,
    dependency: DependencyObservation,
    expires_at: Instant,
    last_used: Instant,
}

pub(crate) struct SearchEvidence {
    root: PathBuf,
    hasher: Sha256,
    bytes_read: u64,
    observed_files: usize,
}

impl SearchEvidence {
    pub(crate) fn new(root: &Path, patterns: &[String]) -> Self {
        let mut evidence = Self {
            root: root.to_path_buf(),
            hasher: Sha256::new(),
            bytes_read: 0,
            observed_files: 0,
        };
        evidence.record_field(b"slim-search-observation-v1");
        evidence.record_field(root.to_string_lossy().as_bytes());
        for pattern in patterns {
            evidence.record_field(pattern.as_bytes());
        }
        evidence
    }

    pub(crate) fn record_file(&mut self, path: &Path, file: &File, metadata: &Metadata) {
        self.observed_files = self.observed_files.saturating_add(1);
        self.record_field(path.to_string_lossy().as_bytes());
        let stamp = FastStamp::from_file(DependencyKind::File, file, metadata, None);
        self.record_field(stamp.digest().as_bytes());
    }

    pub(crate) fn record_file_metadata(&mut self, path: &Path, metadata: &Metadata) -> bool {
        let Some(stamp) = FastStamp::from_metadata(DependencyKind::File, metadata, None) else {
            return false;
        };
        self.observed_files = self.observed_files.saturating_add(1);
        self.record_field(path.to_string_lossy().as_bytes());
        self.record_field(stamp.digest().as_bytes());
        true
    }

    pub(crate) fn record_bytes(&mut self, bytes: &[u8]) {
        self.bytes_read = self
            .bytes_read
            .saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
    }

    pub(crate) fn error(&self, error: ToolError) -> ToolExecutionError {
        ToolExecutionError::observed(error, vec![self.dependency()], self.bytes_read)
    }

    pub(crate) fn finish(self) -> (DependencyObservation, u64) {
        (self.dependency(), self.bytes_read)
    }

    fn dependency(&self) -> DependencyObservation {
        DependencyObservation {
            path: self.root.clone(),
            stamp: FastStamp::observed_directory(
                self.observed_files,
                hex_digest(self.hasher.clone().finalize()),
            ),
        }
    }

    fn record_field(&mut self, field: &[u8]) {
        self.hasher
            .update(u64::try_from(field.len()).unwrap_or(u64::MAX).to_le_bytes());
        self.hasher.update(field);
    }
}

impl Default for SearchService {
    fn default() -> Self {
        Self {
            snapshots: Arc::new(Mutex::new(SearchSnapshotCache::default())),
        }
    }
}

impl SearchService {
    pub(crate) fn has_live_snapshot(&self, snapshot_id: &str) -> bool {
        let now = Instant::now();
        let mut cache = lock_mutex(&self.snapshots);
        remove_expired(&mut cache, now);
        cache.snapshots.contains_key(snapshot_id)
    }

    pub(crate) fn page(
        &self,
        root: &Path,
        patterns: Vec<String>,
        options: SearchPageOptions,
        cursor: Option<&str>,
        cancellation: Option<&CancellationToken>,
    ) -> Result<SearchBatchPage, ToolExecutionError> {
        self.page_in(root, patterns, options, cursor, cancellation, None)
    }

    /// [`Self::page`] over the files `glob` keeps.
    pub(crate) fn page_in(
        &self,
        root: &Path,
        patterns: Vec<String>,
        options: SearchPageOptions,
        cursor: Option<&str>,
        cancellation: Option<&CancellationToken>,
        glob: Option<&str>,
    ) -> Result<SearchBatchPage, ToolExecutionError> {
        let SearchPageOptions {
            offset,
            max_hits,
            context_lines,
            files_only,
            max_per_file,
        } = options;
        validate_patterns(&patterns)?;
        if context_lines > MAX_CONTEXT_LINES {
            return Err(ToolError::InvalidInput {
                message: format!("search context_lines must be 0..={MAX_CONTEXT_LINES}"),
            }
            .into());
        }
        if max_hits == 0 || max_hits > MAX_HITS_CAP {
            return Err(ToolError::InvalidInput {
                message: format!("search max_hits must be 1..={MAX_HITS_CAP}"),
            }
            .into());
        }
        if offset == 0 {
            return Err(ToolError::InvalidInput {
                message: "search offset must be at least 1".into(),
            }
            .into());
        }
        if let Some(cursor) = cursor {
            return self.page_from_cursor(root, &patterns, options, cursor, cancellation, glob);
        }
        check_cancellation(cancellation)?;
        // Offset pagination without a cursor reuses the live snapshot for the
        // same (root, patterns, context_lines, glob, files_only, max_per_file) instead of rescanning the workspace. Fresh
        // searches (offset == 1) always rescan so the governor still observes
        // external workspace changes between turns; a revision-only guard
        // would miss edits made outside Slim.
        if offset > 1 {
            if let Some((id, snapshot)) =
                self.reuse_snapshot(root, &patterns, context_lines, glob, files_only, max_per_file)
            {
                return Ok(snapshot.page(&id, offset, max_hits, 0));
            }
        }

        let canonical = root.to_path_buf();
        let filter = glob.map(|glob| compile_glob(&canonical, glob)).transpose()?;
        let mut scan = search_with_index_or_walker(
            &canonical,
            &patterns,
            MAX_SEARCH_SNAPSHOT_HITS,
            context_lines,
            cancellation,
            filter.as_ref(),
        )?;
        note_case_variants(
            &canonical,
            &patterns,
            &mut scan,
            cancellation,
            filter.as_ref(),
        )?;
        // A single pattern missed only by letter case: answer with the hits of
        // the spelling that occurs instead of asking for a second call. The
        // snapshot stays under the pattern asked for, so its cursor still works.
        if patterns.len() == 1 && scan.hits.is_empty() {
            if let Some(variant) = scan.coverage[0].case_variant.clone() {
                let initial_bytes_read = scan.bytes_read;
                scan = search_with_index_or_walker(
                    &canonical,
                    std::slice::from_ref(&variant.raw_spelling),
                    MAX_SEARCH_SNAPSHOT_HITS,
                    context_lines,
                    cancellation,
                    filter.as_ref(),
                )?;
                scan.bytes_read = scan.bytes_read.saturating_add(initial_bytes_read);
                scan.coverage[0].case_variant = Some(variant);
            }
        }
        Ok(self.cache_scan(canonical, patterns, options, scan, glob.map(str::to_owned)))
    }

    fn cache_scan(
        &self,
        root: PathBuf,
        patterns: Vec<String>,
        options: SearchPageOptions,
        scan: SearchScan,
        glob: Option<String>,
    ) -> SearchBatchPage {
        let SearchPageOptions {
            offset,
            max_hits,
            context_lines,
            files_only,
            max_per_file,
        } = options;
        let id = new_snapshot_id("search");
        let patterns = Arc::new(patterns);
        let (filtered_hits, suppressed_per_file) = if files_only {
            let mut counts: HashMap<PathBuf, usize> = HashMap::new();
            let mut first_per_file = Vec::new();
            for hit in scan.hits {
                let entry = counts.entry(hit.hit.path.clone()).or_insert(0);
                *entry += 1;
                if *entry == 1 {
                    first_per_file.push(hit);
                }
            }
            (first_per_file, counts)
        } else if let Some(cap) = max_per_file {
            let mut seen: HashMap<PathBuf, usize> = HashMap::new();
            let mut suppressed: HashMap<PathBuf, usize> = HashMap::new();
            let mut kept = Vec::new();
            for hit in scan.hits {
                let entry = seen.entry(hit.hit.path.clone()).or_insert(0);
                if *entry < cap {
                    *entry += 1;
                    kept.push(hit);
                } else {
                    *suppressed.entry(hit.hit.path.clone()).or_insert(0) += 1;
                }
            }
            (kept, suppressed)
        } else {
            (scan.hits, HashMap::new())
        };
        let hits = Arc::new(filtered_hits);
        let suppressed_per_file = Arc::new(suppressed_per_file);
        let coverage = Arc::new(scan.coverage);
        let io_failures = Arc::new(scan.io_failures);
        let now = Instant::now();
        let snapshot = SearchSnapshot {
            context_lines,
            files_only,
            max_per_file,
            glob,
            root,
            patterns: Arc::clone(&patterns),
            hits: Arc::clone(&hits),
            suppressed_per_file: Arc::clone(&suppressed_per_file),
            capped: scan.capped,
            scan_complete: scan.scan_complete,
            work_limited: scan.work_limited,
            unsearched_files: scan.unsearched_files,
            coverage: Arc::clone(&coverage),
            io_failures,
            dependency: scan.dependency,
            expires_at: now + SEARCH_SNAPSHOT_TTL,
            last_used: now,
        };
        {
            let mut cache = lock_mutex(&self.snapshots);
            remove_expired(&mut cache, now);
            cache.snapshots.insert(id.clone(), snapshot.clone());
            evict_old_snapshots(&mut cache);
        }
        snapshot.page(&id, offset, max_hits, scan.bytes_read)
    }

    fn page_from_cursor(
        &self,
        root: &Path,
        patterns: &[String],
        options: SearchPageOptions,
        cursor: &str,
        cancellation: Option<&CancellationToken>,
        glob: Option<&str>,
    ) -> Result<SearchBatchPage, ToolExecutionError> {
        let SearchPageOptions {
            max_hits,
            context_lines,
            files_only,
            max_per_file,
            ..
        } = options;
        check_cancellation(cancellation)?;
        let (id, offset) = parse_cursor(cursor).ok_or_else(expired_cursor_error)?;
        if !id.starts_with("search-") {
            return Err(expired_cursor_error().into());
        }
        let canonical = root.to_path_buf();
        let now = Instant::now();
        let snapshot = {
            let mut cache = lock_mutex(&self.snapshots);
            remove_expired(&mut cache, now);
            let Some(snapshot) = cache.snapshots.get_mut(id) else {
                return Err(expired_cursor_error().into());
            };
            if snapshot.root != canonical
                || snapshot.patterns.as_ref() != patterns
                || snapshot.context_lines != context_lines
                || snapshot.files_only != files_only
                || snapshot.max_per_file != max_per_file
                || snapshot.glob.as_deref() != glob
            {
                return Err(ToolError::InvalidInput {
                    message: "search cursor does not match this path/query/context_lines/glob".into(),
                }
                .into());
            }
            snapshot.last_used = now;
            snapshot.clone()
        };
        Ok(snapshot.page(id, offset, max_hits, 0))
    }

    /// Latest live snapshot for the same (root, patterns, context_lines, glob, files_only, max_per_file). No I/O,
    /// TTL-bounded, same match contract as the cursor path.
    fn reuse_snapshot(
        &self,
        root: &Path,
        patterns: &[String],
        context_lines: usize,
        glob: Option<&str>,
        files_only: bool,
        max_per_file: Option<usize>,
    ) -> Option<(String, SearchSnapshot)> {
        let canonical = root.to_path_buf();
        let now = Instant::now();
        let mut cache = lock_mutex(&self.snapshots);
        remove_expired(&mut cache, now);
        let id = cache
            .snapshots
            .iter()
            .filter(|(_, snapshot)| {
                snapshot.root == canonical
                    && snapshot.patterns.as_ref() == patterns
                    && snapshot.context_lines == context_lines
                    && snapshot.files_only == files_only
                    && snapshot.max_per_file == max_per_file
                    && snapshot.glob.as_deref() == glob
            })
            .max_by_key(|(_, snapshot)| snapshot.last_used)
            .map(|(id, _)| id.clone())?;
        let snapshot = cache.snapshots.get_mut(&id)?;
        snapshot.last_used = now;
        Some((id, snapshot.clone()))
    }
}

impl SearchSnapshot {
    fn page(&self, id: &str, offset: usize, max_hits: usize, bytes_read: u64) -> SearchBatchPage {
        let first_index = offset.saturating_sub(1).min(self.hits.len());
        let page_hits = self
            .hits
            .iter()
            .skip(first_index)
            .take(max_hits)
            .cloned()
            .collect::<Vec<_>>();
        let next_index = first_index.saturating_add(page_hits.len());
        let next_cursor = (next_index < self.hits.len())
            .then(|| format!("{id}:{:x}", next_index.saturating_add(1)));
        SearchBatchPage {
            context_lines: self.context_lines,
            files_only: self.files_only,
            suppressed_per_file: (*self.suppressed_per_file).clone(),
            hits: page_hits,
            patterns: Arc::clone(&self.patterns),
            first: first_index.saturating_add(1),
            total: self.hits.len(),
            capped: self.capped,
            scan_complete: self.scan_complete,
            work_limited: self.work_limited,
            unsearched_files: self.unsearched_files,
            coverage: Arc::clone(&self.coverage),
            io_failures: Arc::clone(&self.io_failures),
            next_cursor,
            snapshot_id: id.to_owned(),
            dependency: self.dependency.clone(),
            bytes_read,
        }
    }
}

pub fn search_bounded(opts: SearchOptions) -> Result<SearchPage, ToolError> {
    validate_search_options(&opts)?;
    let page = SearchService::default()
        .page(
            &opts.root,
            vec![opts.query],
            SearchPageOptions {
                offset: opts.offset,
                max_hits: opts.max_hits,
                context_lines: 0,
                files_only: false,
                max_per_file: None,
            },
            None,
            None,
        )
        .map_err(|failure| failure.error)?;
    let total_seen = page.first.saturating_sub(1).saturating_add(page.hits.len());
    Ok(SearchPage {
        hits: page.hits.into_iter().map(|hit| hit.hit).collect(),
        total_seen,
        truncated: page.next_cursor.is_some() || page.capped || page.work_limited,
    })
}

pub fn search_literal(root: impl AsRef<Path>, query: &str) -> Result<Vec<SearchHit>, ToolError> {
    let page = search_bounded(SearchOptions {
        query: query.into(),
        root: root.as_ref().to_path_buf(),
        offset: 1,
        max_hits: DEFAULT_MAX_HITS,
    })?;
    Ok(page.hits)
}

pub fn format_search_page(page: &SearchPage, display_root: &Path) -> String {
    let mut output = page
        .hits
        .iter()
        .map(|hit| format_search_hit(hit, display_root))
        .collect::<Vec<_>>()
        .join("\n");

    if page.truncated {
        let first = page.page_start();
        let last = first.saturating_add(page.hits.len()).saturating_sub(1);
        if !output.is_empty() {
            output.push('\n');
        }
        output.push_str(&format!(
            "\n[showing hits {first}-{last} of {}+; pass \"offset\": {} for the next page]",
            page.total_seen,
            last.saturating_add(1)
        ));
    }
    if page.hits.is_empty() {
        append_skip_footer(&mut output);
    }
    output
}

pub(crate) fn format_search_batch_page(page: &SearchBatchPage, display_root: &Path) -> String {
    format_search_batch_hits(page, &page.hits, page.next_cursor.as_deref(), display_root)
}

struct CountWriter(usize);

impl fmt::Write for CountWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.0 = self.0.saturating_add(s.len());
        Ok(())
    }
}

/// [`format_search_batch_page`] for `page` with `hits` and `next_cursor` in
/// place of its own, so presentation probes render a prefix of the hits
/// without cloning the page.
fn format_search_batch_hits(
    page: &SearchBatchPage,
    hits: &[MatchedSearchHit],
    next_cursor: Option<&str>,
    display_root: &Path,
) -> String {
    let mut output = String::new();
    write_search_batch_hits(&mut output, page, hits, next_cursor, display_root)
        .expect("writing to String cannot fail");
    output
}

fn measure_search_batch_hits_len(
    page: &SearchBatchPage,
    count: usize,
    display_root: &Path,
) -> usize {
    let next = page.first.saturating_add(count);
    let next_cursor = (next <= page.total).then(|| format!("{}:{next:x}", page.snapshot_id));
    let mut counter = CountWriter(0);
    write_search_batch_hits(
        &mut counter,
        page,
        &page.hits[..count],
        next_cursor.as_deref(),
        display_root,
    )
    .expect("counting formatted bytes cannot fail");
    counter.0
}

fn write_search_batch_hits(
    w: &mut impl fmt::Write,
    page: &SearchBatchPage,
    hits: &[MatchedSearchHit],
    next_cursor: Option<&str>,
    display_root: &Path,
) -> fmt::Result {
    let multiple = page.patterns.len() > 1;
    // Hits arrive contiguous per file in scan order: emit each file run as one
    // merged, line-ordered block so the path and shared context lines appear
    // once instead of per hit. `N:` marks a hit line, `N-` marks context —
    // the copy contract for patch.expected stays identical.
    let mut merged = Vec::<(usize, BTreeMap<usize, (&str, Vec<usize>)>)>::new();
    {
        let mut start = 0usize;
        while start < hits.len() {
            let mut end = start + 1;
            while end < hits.len() && hits[end].hit.path == hits[start].hit.path {
                end += 1;
            }
            let mut lines = BTreeMap::new();
            for matched in &hits[start..end] {
                lines
                    .entry(matched.hit.line)
                    .and_modify(|entry: &mut (&str, Vec<usize>)| {
                        // The line may already exist as a context row from an
                        // earlier hit: context caps at 1 KiB while hit text
                        // keeps 8 KiB, so upgrade to the fuller rendering.
                        entry.0 = matched.hit.text.as_str();
                        if !entry.1.contains(&matched.pattern_index) {
                            entry.1.push(matched.pattern_index);
                        }
                    })
                    .or_insert((matched.hit.text.as_str(), vec![matched.pattern_index]));
                for line in &matched.context {
                    lines.entry(line.0).or_insert((line.1.as_str(), Vec::new()));
                }
            }
            merged.push((start, lines));
            start = end;
        }
    }
    // Keep the mapping in this page, so interpreting a hit never needs a
    // previous tool result. Small pages retain the cheaper inline labels.
    let mut legend_order = [0usize; MAX_SEARCH_PATTERNS];
    let mut legend_order_len = 0usize;
    let mut use_legend = false;
    if multiple && !page.files_only {
        let mut seen = [false; MAX_SEARCH_PATTERNS];
        let mut repeated_bytes = 0usize;
        let mut legend_len = 0usize;
        for (_, lines) in &merged {
            for (_, patterns) in lines.values() {
                for &index in patterns {
                    let pattern = &page.patterns[index];
                    repeated_bytes = repeated_bytes.saturating_add(pattern.len() + 2);
                    if !seen[index] {
                        let mut counter = CountWriter(0);
                        writeln!(counter, "[pattern {}: {pattern}]", index + 1)?;
                        legend_len = legend_len.saturating_add(counter.0);
                        seen[index] = true;
                        legend_order[legend_order_len] = index;
                        legend_order_len += 1;
                    }
                }
            }
        }
        use_legend = legend_len > 0 && legend_len < repeated_bytes;
    }

    // Multi-pattern absence is reported per pattern by the coverage notice;
    // incomplete scans carry their own notices below.
    let mut has_content = false;
    if page.total == 0
        && page.patterns.len() == 1
        && page.scan_complete
        && !page.work_limited
        && !page.io_failures.has_failures()
    {
        match page.unsearched_files {
            0 => w.write_str("[no matches after full scan]")?,
            count => write!(
                w,
                "[no matches in searched text ({})]",
                unsearched_notice(count)
            )?,
        }
        w.write_str(regex_note(&page.patterns[0]))?;
        w.write_str(&case_variant_note(page.coverage.first(), display_root))?;
        has_content = true;
    } else {
        if let Some(variant) = page
            .coverage
            .first()
            .and_then(|coverage| coverage.case_variant.as_ref())
            .filter(|_| page.total > 0 && !multiple)
        {
            writeln!(
                w,
                "[`{}` not found; showing `{}`, which differs only in letter case]",
                page.patterns[0], variant.spelling
            )?;
            has_content = true;
        }
        if use_legend {
            for &index in &legend_order[..legend_order_len] {
                writeln!(w, "[pattern {}: {}]", index + 1, page.patterns[index])?;
            }
            has_content = true;
        }
        if page.files_only {
            for (idx, hit) in hits.iter().enumerate() {
                if idx > 0 {
                    w.write_char('\n')?;
                }
                let count = page
                    .suppressed_per_file
                    .get(&hit.hit.path)
                    .copied()
                    .unwrap_or(1);
                let noun = if count == 1 { "hit" } else { "hits" };
                write!(
                    w,
                    "{} ({count} {noun})",
                    display_path(display_root, &hit.hit.path).display()
                )?;
                has_content = true;
            }
        } else {
            let mut wrote_file = false;
            for (first, lines) in &merged {
                if wrote_file {
                    w.write_str("\n\n")?;
                }
                let file_path = &hits[*first].hit.path;
                write!(w, "[{}]", display_path(display_root, file_path).display())?;
                // Partition sorted line numbers into maximal contiguous runs:
                // isolated hits keep compact `N: text`; runs of 2+ lines use a
                // shared `@@N` header so line numbers are not repeated.
                let ordered: Vec<(usize, &(&str, Vec<usize>))> =
                    lines.iter().map(|(&n, v)| (n, v)).collect();
                let mut pos = 0usize;
                while pos < ordered.len() {
                    let run_start = pos;
                    while pos + 1 < ordered.len() && ordered[pos + 1].0 == ordered[pos].0 + 1 {
                        pos += 1;
                    }
                    let run = &ordered[run_start..=pos];
                    if run.len() == 1 {
                        let (number, (text, patterns)) = run[0];
                        w.write_char('\n')?;
                        if patterns.is_empty() {
                            write!(w, "{number}- {text}")?;
                        } else {
                            if use_legend {
                                w.write_str("[pattern ")?;
                                for (p, &index) in patterns.iter().enumerate() {
                                    if p > 0 {
                                        w.write_char('|')?;
                                    }
                                    write!(w, "{}", index + 1)?;
                                }
                                w.write_str("] ")?;
                            } else if multiple {
                                w.write_char('[')?;
                                for (p, &index) in patterns.iter().enumerate() {
                                    if p > 0 {
                                        w.write_str(" | ")?;
                                    }
                                    write!(w, "pattern {}: {}", index + 1, page.patterns[index])?;
                                }
                                w.write_str("] ")?;
                            }
                            write!(w, "{number}: {text}")?;
                        }
                    } else {
                        write!(w, "\n@@{}", run[0].0)?;
                        for &(number, (text, patterns)) in run {
                            let _ = number;
                            w.write_char('\n')?;
                            if patterns.is_empty() {
                                write!(w, "  {text}")?;
                            } else {
                                if use_legend {
                                    w.write_str("[pattern ")?;
                                    for (p, &index) in patterns.iter().enumerate() {
                                        if p > 0 {
                                            w.write_char('|')?;
                                        }
                                        write!(w, "{}", index + 1)?;
                                    }
                                    w.write_str("] ")?;
                                } else if multiple {
                                    w.write_char('[')?;
                                    for (p, &index) in patterns.iter().enumerate() {
                                        if p > 0 {
                                            w.write_str(" | ")?;
                                        }
                                        write!(w, "pattern {}: {}", index + 1, page.patterns[index])?;
                                    }
                                    w.write_str("] ")?;
                                }
                                write!(w, ": {text}")?;
                            }
                        }
                    }
                    pos += 1;
                }
                if let Some(&suppressed) = page
                    .suppressed_per_file
                    .get(file_path)
                    .filter(|&&n| n > 0)
                {
                    write!(w, "\n[+{suppressed} more hits in file]")?;
                }
                wrote_file = true;
                has_content = true;
            }
        }
    }

    if let Some(cursor) = next_cursor {
        let last = page.first.saturating_add(hits.len()).saturating_sub(1);
        if has_content {
            w.write_char('\n')?;
        }
        let capped = if page.capped { "+" } else { "" };
        write!(
            w,
            "\n[showing hits {}-{last} of {}{capped}; pass \"cursor\": \"{cursor}\" for the next page]",
            page.first, page.total
        )?;
        has_content = true;
    } else if page.capped {
        if has_content {
            w.write_char('\n')?;
        }
        write!(
            w,
            "\n[search snapshot capped at {MAX_SEARCH_SNAPSHOT_HITS} hits; narrow the path or pattern]"
        )?;
        has_content = true;
    }
    if page.work_limited {
        if has_content {
            w.write_char('\n')?;
        }
        write!(
            w,
            "\n[search scan work budget exhausted at {MAX_SEARCH_SCAN_BYTES} bytes or {MAX_SEARCH_SCAN_FILES} files; uncovered patterns are not confirmed absent]"
        )?;
        has_content = true;
    }
    if page.io_failures.has_failures() {
        if has_content {
            w.write_char('\n')?;
        }
        w.write_str(&format_search_io_notice(&page.io_failures))?;
        has_content = true;
    }
    if let Some(coverage) = format_search_coverage(page, display_root) {
        if has_content {
            w.write_char('\n')?;
        }
        w.write_str(&coverage)?;
        has_content = true;
    }
    if page.context_lines > 0 {
        let context_truncated = hits
            .iter()
            .any(|m| m.context.iter().any(|c| c.1.contains("\n[truncated ")));
        if next_cursor.is_some() && context_truncated {
            w.write_str("\n[context truncated at 512B; Snapshot, not a current-file guarantee; keep context_lines with cursor]")?;
            has_content = true;
        } else if next_cursor.is_some() {
            w.write_str("\n[Snapshot, not a current-file guarantee; keep context_lines with cursor]")?;
            has_content = true;
        } else if context_truncated {
            w.write_str("\n[context truncated at 512B]")?;
            has_content = true;
        }
    }
    if page.total == 0 {
        if has_content {
            w.write_char('\n')?;
        }
        w.write_str(SEARCH_SKIP_FOOTER)?;
    }
    Ok(())
}

/// Matching is literal, so a pattern written as a regular expression finds
/// nothing and that absence proves nothing. A note for the not-found case
/// only, never a rejection: the text may be meant literally.
fn regex_note(pattern: &str) -> &'static str {
    const REGEX_ONLY: &[&str] = &[".*", ".+", "\\w", "\\s", "\\d", "\\b", "\\.", "\\("];
    let alternation = pattern.replace("||", "").contains('|');
    if alternation
        || pattern.starts_with('^')
        || pattern.ends_with('$')
        || REGEX_ONLY.iter().any(|token| pattern.contains(token))
    {
        " [note: search is literal, not regex, and this pattern looks like one; retry with plain text, one alternative per `patterns` entry]"
    } else {
        ""
    }
}

/// Matching is case-sensitive, so a pattern with the wrong letter case finds
/// nothing and that absence proves little. Names one spelling that does occur.
fn case_variant_note(coverage: Option<&SearchPatternCoverage>, display_root: &Path) -> String {
    let Some(variant) = coverage.and_then(|coverage| coverage.case_variant.as_ref()) else {
        return String::new();
    };
    format!(
        " [note: search is case-sensitive; `{}` occurs at {}:{} — retry with that spelling if it is what you meant]",
        variant.spelling,
        display_path(display_root, &variant.path).display(),
        variant.line
    )
}

fn unsearched_notice(count: usize) -> String {
    format!(
        "{count} file(s) not searched: binary, over {} MiB or invalid UTF-8",
        MAX_FILE_BYTES / (1024 * 1024)
    )
}

fn format_search_coverage(page: &SearchBatchPage, display_root: &Path) -> Option<String> {
    if page.patterns.len() <= 1 && !page.io_failures.has_failures() {
        return None;
    }
    let needs_summary = page.capped
        || page.work_limited
        || page.io_failures.has_failures()
        || page.coverage.iter().any(|coverage| coverage.observed == 0);
    if !needs_summary {
        return None;
    }
    let mut notices = Vec::new();
    for (index, pattern) in page.patterns.iter().enumerate() {
        let coverage = page.coverage.get(index).cloned().unwrap_or_default();
        let notice = if coverage.observed == 0 {
            if page.scan_complete && !page.io_failures.has_failures() {
                match page.unsearched_files {
                    0 => format!(
                        "pattern {} `{pattern}`: not found after full scan{}{}",
                        index + 1,
                        regex_note(pattern),
                        case_variant_note(Some(&coverage), display_root)
                    ),
                    count => format!(
                        "pattern {} `{pattern}`: not found in searched text ({}){}{}",
                        index + 1,
                        unsearched_notice(count),
                        regex_note(pattern),
                        case_variant_note(Some(&coverage), display_root)
                    ),
                }
            } else if page.io_failures.has_failures() {
                format!(
                    "pattern {}: not confirmed absent; I/O errors left part of the scan unread",
                    index + 1
                )
            } else if page.work_limited {
                format!(
                    "pattern {} `{pattern}`: not covered; search work budget exhausted",
                    index + 1
                )
            } else {
                format!(
                    "pattern {} `{pattern}`: not covered; result budget ended before this pattern was reached",
                    index + 1
                )
            }
        } else if coverage.retained == 0 {
            format!(
                "pattern {} `{pattern}`: {} matches observed but none retained; result budget ended",
                index + 1,
                coverage.observed
            )
        } else if coverage.omitted > 0 {
            format!(
                "pattern {} `{pattern}`: {} retained, {} additional matches omitted by the result budget",
                index + 1,
                coverage.retained,
                coverage.omitted
            )
        } else if page.scan_complete && !page.io_failures.has_failures() {
            match page.unsearched_files {
                0 => format!(
                    "pattern {} `{pattern}`: {} retained; full coverage",
                    index + 1,
                    coverage.retained
                ),
                count => format!(
                    "pattern {} `{pattern}`: {} retained ({})",
                    index + 1,
                    coverage.retained,
                    unsearched_notice(count)
                ),
            }
        } else {
            format!(
                "pattern {} `{pattern}`: {} retained; scan incomplete",
                index + 1,
                coverage.retained
            )
        };
        notices.push(notice);
    }
    (!notices.is_empty()).then(|| format!("[search coverage: {}]", notices.join("; ")))
}

fn format_search_io_notice(failures: &SearchIoSummary) -> String {
    let mut notice = format!(
        "[search incomplete: {} I/O failure(s) ({}); coverage is partial and unmatched patterns are not confirmed absent",
        failures.total(),
        failures.category_counts()
    );
    if !failures.examples.is_empty() {
        notice.push_str("; example paths: ");
        notice.push_str(&failures.examples.join(", "));
    }
    notice.push(']');
    notice
}

fn format_minimal_search_presentation(page: &SearchBatchPage) -> String {
    let mut causes = Vec::new();
    if page.io_failures.has_failures() {
        causes.push("I/O errors");
    }
    if page.work_limited {
        causes.push("search work budget exhausted");
    }
    if page.capped {
        causes.push("result cap reached");
    }
    if causes.is_empty() {
        causes.push("scan stopped early");
    }
    let mut output = format!(
        "[search incomplete: {}; unmatched patterns are not confirmed absent]\n[no hit record delivered within presentation budget]",
        causes.join("; ")
    );
    let next = page.first;
    if next <= page.total {
        let cursor = format!("{}:{next:x}", page.snapshot_id);
        output.push_str(&format!(
            "\n[pass \"cursor\": \"{cursor}\" for the next page]"
        ));
    }
    output
}

fn bounded_search_error_path(root: &Path, path: &Path) -> String {
    let relative = path
        .strip_prefix(root)
        .unwrap_or_else(|_| Path::new("<outside-root>"));
    let display = relative.to_string_lossy();
    let display = if display.is_empty() {
        "."
    } else {
        display.as_ref()
    };
    let mut output = String::with_capacity(MAX_SEARCH_IO_EXAMPLE_BYTES);
    let mut truncated = false;
    let prefix_limit = MAX_SEARCH_IO_EXAMPLE_BYTES.saturating_sub(3);
    for character in display.chars() {
        let character = if character.is_control() {
            '?'
        } else {
            character
        };
        if output.len().saturating_add(character.len_utf8()) > prefix_limit {
            truncated = true;
            break;
        }
        output.push(character);
    }
    if truncated {
        output.push_str("...");
    }
    output
}

impl SearchPage {
    pub fn page_start(&self) -> usize {
        self.total_seen
            .saturating_sub(self.hits.len())
            .saturating_add(1)
    }
}

fn validate_search_options(opts: &SearchOptions) -> Result<(), ToolError> {
    validate_patterns(std::slice::from_ref(&opts.query))?;
    if opts.offset == 0 {
        return Err(ToolError::InvalidInput {
            message: "search offset must be at least 1".into(),
        });
    }
    if opts.max_hits == 0 || opts.max_hits > MAX_HITS_CAP {
        return Err(ToolError::InvalidInput {
            message: format!("search max_hits must be 1..={MAX_HITS_CAP}"),
        });
    }
    Ok(())
}

pub(super) fn validate_patterns(patterns: &[String]) -> Result<(), ToolError> {
    if patterns.is_empty() || patterns.len() > MAX_SEARCH_PATTERNS {
        return Err(ToolError::InvalidInput {
            message: format!("search patterns must contain 1..={MAX_SEARCH_PATTERNS} strings"),
        });
    }
    if patterns.iter().any(String::is_empty) {
        return Err(ToolError::InvalidInput {
            message: "search query/patterns cannot contain an empty string".into(),
        });
    }
    // Matching is per line: such a pattern can never match, and the scan would
    // still report "no matches".
    if patterns
        .iter()
        .any(|pattern| pattern.contains(['\n', '\r']))
    {
        return Err(ToolError::InvalidInput {
            message: "search matches single lines, so a pattern cannot contain a line break (\\n or \\r); search one line of the text".into(),
        });
    }
    Ok(())
}

#[derive(Debug)]
struct SearchWalkEntry {
    path: PathBuf,
    is_dir: bool,
}

#[derive(Debug)]
struct SearchOpenedFile<R> {
    reader: R,
    len: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SearchOpenFailure {
    Open,
    Metadata,
}

impl SearchOpenFailure {
    const fn io_kind(self) -> SearchIoFailureKind {
        match self {
            Self::Open => SearchIoFailureKind::Open,
            Self::Metadata => SearchIoFailureKind::Metadata,
        }
    }
}

fn map_search_walk_entry(
    entry: Result<ignore::DirEntry, ignore::Error>,
    root: &Path,
) -> Result<SearchWalkEntry, PathBuf> {
    let entry =
        entry.map_err(|error| search_walk_error_path(&error).unwrap_or(root).to_path_buf())?;
    Ok(SearchWalkEntry {
        path: entry.path().to_path_buf(),
        is_dir: entry.file_type().is_some_and(|kind| kind.is_dir()),
    })
}

fn search_walk_error_path(error: &ignore::Error) -> Option<&Path> {
    match error {
        ignore::Error::WithPath { path, .. } => Some(path),
        ignore::Error::WithDepth { err, .. } | ignore::Error::WithLineNumber { err, .. } => {
            search_walk_error_path(err)
        }
        ignore::Error::Partial(errors) => errors.iter().find_map(search_walk_error_path),
        ignore::Error::Loop { child, .. } => Some(child),
        _ => None,
    }
}

/// The `glob` of one search, relative to its root. It only narrows the walk:
/// ignore rules and skipped directories still apply.
pub(super) fn compile_glob(root: &Path, glob: &str) -> Result<Override, ToolError> {
    let mut builder = OverrideBuilder::new(root);
    builder
        .add(glob)
        .and_then(|builder| builder.build())
        .map_err(|error| ToolError::InvalidInput {
            message: format!("search glob `{glob}` is invalid: {error}"),
        })
}

fn walk_search_entries<'a>(
    root: &'a Path,
    glob: Option<&'a Override>,
) -> impl Iterator<Item = Result<SearchWalkEntry, PathBuf>> + 'a {
    let mut walker = WalkBuilder::new(root);
    walker
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .hidden(false)
        .follow_links(false);
    // Links are neither followed nor opened: a file symlink would expose a
    // target outside the workspace that `read` rejects. On Windows std also
    // reports junctions as symlinks. Only directories and regular files pass:
    // opening a FIFO with no writer blocks forever, and sockets/devices hold
    // no searchable text.
    walker.filter_entry(|entry| {
        !should_skip_entry(entry.path())
            && entry
                .file_type()
                .is_some_and(|kind| !kind.is_symlink() && (kind.is_dir() || kind.is_file()))
    });
    walker
        .build()
        .map(move |entry| map_search_walk_entry(entry, root))
        .filter(move |entry| match (glob, entry) {
            (Some(glob), Ok(entry)) if !entry.is_dir => {
                !glob.matched(&entry.path, false).is_ignore()
            }
            _ => true,
        })
}

/// In-memory `BufRead` over an `Arc<str>` from [`crate::project_index::ProjectIndexDaemon`]'s slab.
struct SlabBytesReader {
    text: Arc<str>,
    pos: usize,
}

impl std::io::Read for SlabBytesReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let rem = &self.text.as_bytes()[self.pos..];
        let n = rem.len().min(buf.len());
        buf[..n].copy_from_slice(&rem[..n]);
        self.pos += n;
        Ok(n)
    }
}

impl BufRead for SlabBytesReader {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        Ok(&self.text.as_bytes()[self.pos..])
    }

    fn consume(&mut self, amt: usize) {
        self.pos = (self.pos + amt).min(self.text.len());
    }
}

enum IndexedOrFileReader {
    Slab(SlabBytesReader),
    File(BufReader<File>),
}

impl std::io::Read for IndexedOrFileReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Slab(r) => r.read(buf),
            Self::File(r) => r.read(buf),
        }
    }
}

impl BufRead for IndexedOrFileReader {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        match self {
            Self::Slab(r) => r.fill_buf(),
            Self::File(r) => r.fill_buf(),
        }
    }

    fn consume(&mut self, amt: usize) {
        match self {
            Self::Slab(r) => r.consume(amt),
            Self::File(r) => r.consume(amt),
        }
    }
}

fn canonical_lookup_path<'a>(
    path: &'a Path,
    root: &Path,
    canonical_root: &Path,
) -> std::borrow::Cow<'a, Path> {
    if canonical_root == root {
        std::borrow::Cow::Borrowed(path)
    } else if let Ok(rel) = path.strip_prefix(root) {
        std::borrow::Cow::Owned(canonical_root.join(rel))
    } else {
        std::borrow::Cow::Borrowed(path)
    }
}

fn root_display_path(
    canonical_path: PathBuf,
    root: &Path,
    canonical_root: &Path,
) -> PathBuf {
    if canonical_root == root {
        canonical_path
    } else if let Ok(rel) = canonical_path.strip_prefix(canonical_root) {
        root.join(rel)
    } else {
        canonical_path
    }
}

fn resolve_indexed_search_root(
    root: &Path,
) -> Option<(Arc<crate::project_index::ProjectIndexDaemon>, PathBuf)> {
    // Fast path: when `root` is already canonical (matches the workspace root
    // or a clean indexed directory), skip `fs::canonicalize(root)`.
    if let Some(daemon) = crate::project_index::existing_for_path(root) {
        if daemon.has_clean_dir(root) || (root == daemon.canonical_root() && root.is_dir()) {
            return Some((daemon, root.to_path_buf()));
        }
    }
    if !root.is_dir() {
        return None;
    }
    let canonical_root = std::fs::canonicalize(root).ok()?;
    let daemon = crate::project_index::existing_for_path(&canonical_root)?;
    Some((daemon, canonical_root))
}

fn search_with_index_or_walker(
    root: &Path,
    patterns: &[String],
    hit_limit: usize,
    context_lines: usize,
    cancellation: Option<&CancellationToken>,
    glob: Option<&Override>,
) -> Result<SearchScan, ToolExecutionError> {
    // The enclosing workspace daemon (or `root`'s own, when registered) indexes
    // every file under `root`; the walk below keeps only `root`'s subtree. A
    // search root never spawns a daemon: one per subdirectory would warm and
    // watch the same files again, and local writes would update only the
    // deepest daemon, leaving the workspace index stale.
    let daemon = if !patterns.is_empty() && patterns.iter().all(|p| p.len() >= 3) {
        resolve_indexed_search_root(root)
    } else {
        None
    };
    if let Some((daemon, canonical_root)) = daemon {
        // Fast path: when watcher is active, tree is clean & non-truncated, and
        // trigram index is ready, scan only trigram candidates + fallback files
        // directly in memory without walking the filesystem at all.
        if let Some(fast_paths) = daemon.search_candidates_fast(&canonical_root, patterns) {
            let binary_unsearched = daemon
                .binary_paths_under(&canonical_root)
                .into_iter()
                .filter(|canon_path| {
                    let path = root_display_path(canon_path.clone(), root, &canonical_root);
                    if should_skip_entry(&path) || should_skip_file(&path, root) {
                        return false;
                    }
                    if let Some(glob) = glob {
                        if glob.matched(&path, false).is_ignore() {
                            return false;
                        }
                    }
                    true
                })
                .count();
            let entries = fast_paths.into_iter().filter_map(|canon_path| {
                let path = root_display_path(canon_path, root, &canonical_root);
                if should_skip_entry(&path) {
                    return None;
                }
                if let Some(glob) = glob {
                    if glob.matched(&path, false).is_ignore() {
                        return None;
                    }
                }
                Some(Ok(SearchWalkEntry {
                    path,
                    is_dir: false,
                }))
            });
            let daemon_read = &daemon;
            let canon_read = &canonical_root;
            let mut scan = search_with_entries(
                root,
                patterns,
                hit_limit,
                context_lines,
                cancellation,
                entries,
                move |path, evidence| {
                    if let Ok(meta) = std::fs::symlink_metadata(path) {
                        if !meta.file_type().is_symlink() && meta.is_file() {
                            let lookup = canonical_lookup_path(path, root, canon_read);
                            if let Ok(Some(cached)) =
                                daemon_read.read_file_cached_with_meta(lookup.as_ref(), &meta)
                            {
                                if evidence.record_file_metadata(path, &meta) {
                                    let len = cached.text.len() as u64;
                                    return Ok(SearchOpenedFile {
                                        reader: IndexedOrFileReader::Slab(SlabBytesReader {
                                            text: Arc::clone(&cached.text),
                                            pos: 0,
                                        }),
                                        len,
                                    });
                                }
                            }
                        }
                    }
                    let opened = open_search_file(path, evidence)?;
                    Ok(SearchOpenedFile {
                        reader: IndexedOrFileReader::File(opened.reader),
                        len: opened.len,
                    })
                },
            )?;
            scan.unsearched_files = scan.unsearched_files.saturating_add(binary_unsearched);
            return Ok(scan);
        }
        let mut union_candidates: Option<std::collections::HashSet<PathBuf>> =
            Some(std::collections::HashSet::new());
        for pattern in patterns {
            match daemon.search_candidates(pattern) {
                Some(paths) => {
                    if let Some(set) = union_candidates.as_mut() {
                        set.extend(paths);
                    }
                }
                None => {
                    union_candidates = None;
                    break;
                }
            }
        }
        if let Some(candidates) = union_candidates {
            let daemon_prune = Arc::clone(&daemon);
            let canon_prune = canonical_root.clone();
            let entries = walk_search_entries(root, glob).filter(move |entry| match entry {
                Ok(entry) if !entry.is_dir => {
                    let lookup = canonical_lookup_path(&entry.path, root, &canon_prune);
                    candidates.contains(lookup.as_ref())
                        || !daemon_prune.trigram_tracks_clean_file(lookup.as_ref())
                }
                _ => true,
            });
            let daemon_read = &daemon;
            let canon_read = &canonical_root;
            return search_with_entries(
                root,
                patterns,
                hit_limit,
                context_lines,
                cancellation,
                entries,
                move |path, evidence| {
                    if let Ok(meta) = std::fs::symlink_metadata(path) {
                        if !meta.file_type().is_symlink() && meta.is_file() {
                            let lookup = canonical_lookup_path(path, root, canon_read);
                            if let Ok(Some(cached)) =
                                daemon_read.read_file_cached_with_meta(lookup.as_ref(), &meta)
                            {
                                if evidence.record_file_metadata(path, &meta) {
                                    let len = cached.text.len() as u64;
                                    return Ok(SearchOpenedFile {
                                        reader: IndexedOrFileReader::Slab(SlabBytesReader {
                                            text: Arc::clone(&cached.text),
                                            pos: 0,
                                        }),
                                        len,
                                    });
                                }
                            }
                        }
                    }
                    let opened = open_search_file(path, evidence)?;
                    Ok(SearchOpenedFile {
                        reader: IndexedOrFileReader::File(opened.reader),
                        len: opened.len,
                    })
                },
            );
        }
    }
    search_with_walker(root, patterns, hit_limit, context_lines, cancellation, glob)
}

fn search_with_walker(
    root: &Path,
    patterns: &[String],
    hit_limit: usize,
    context_lines: usize,
    cancellation: Option<&CancellationToken>,
    glob: Option<&Override>,
) -> Result<SearchScan, ToolExecutionError> {
    search_with_entries(
        root,
        patterns,
        hit_limit,
        context_lines,
        cancellation,
        walk_search_entries(root, glob),
        open_search_file,
    )
}

fn open_verified_regular_file(path: &Path) -> Result<(File, Metadata), SearchOpenFailure> {
    let link_meta = std::fs::symlink_metadata(path).map_err(|_| SearchOpenFailure::Open)?;
    if link_meta.file_type().is_symlink() || !link_meta.is_file() {
        return Err(SearchOpenFailure::Open);
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x00200000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let file = options.open(path).map_err(|_| SearchOpenFailure::Open)?;
    let metadata = file.metadata().map_err(|_| SearchOpenFailure::Metadata)?;
    if !metadata.is_file() {
        return Err(SearchOpenFailure::Metadata);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if link_meta.dev() != metadata.dev() || link_meta.ino() != metadata.ino() {
            return Err(SearchOpenFailure::Metadata);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return Err(SearchOpenFailure::Metadata);
        }
    }
    Ok((file, metadata))
}

fn open_search_file(
    path: &Path,
    evidence: &mut SearchEvidence,
) -> Result<SearchOpenedFile<BufReader<File>>, SearchOpenFailure> {
    let (file, metadata) = open_verified_regular_file(path)?;
    evidence.record_file(path, &file, &metadata);
    Ok(SearchOpenedFile {
        reader: BufReader::with_capacity(SEARCH_READ_BUFFER_BYTES, file),
        len: metadata.len(),
    })
}

enum LinePrefilter<'a> {
    Single(memchr::memmem::Finder<'a>),
    Multi(aho_corasick::AhoCorasick),
    Fallback(Vec<&'a [u8]>),
}

impl<'a> LinePrefilter<'a> {
    fn new(patterns: &'a [String]) -> Self {
        if patterns.len() == 1 {
            Self::Single(memchr::memmem::Finder::new(patterns[0].as_bytes()))
        } else if let Ok(ac) = aho_corasick::AhoCorasick::new(patterns) {
            Self::Multi(ac)
        } else {
            Self::Fallback(patterns.iter().map(String::as_bytes).collect())
        }
    }

    #[inline]
    fn is_match(&self, haystack: &[u8]) -> bool {
        match self {
            Self::Single(finder) => finder.find(haystack).is_some(),
            Self::Multi(ac) => ac.is_match(haystack),
            Self::Fallback(needles) => needles.iter().any(|n| bytes_contains(haystack, n)),
        }
    }
}

fn search_with_entries<I, F, R>(
    root: &Path,
    patterns: &[String],
    hit_limit: usize,
    context_lines: usize,
    cancellation: Option<&CancellationToken>,
    entries: I,
    mut open_file: F,
) -> Result<SearchScan, ToolExecutionError>
where
    I: IntoIterator<Item = Result<SearchWalkEntry, PathBuf>>,
    F: FnMut(&Path, &mut SearchEvidence) -> Result<SearchOpenedFile<R>, SearchOpenFailure>,
    R: BufRead,
{
    let mut hits: Vec<MatchedSearchHit> = Vec::new();
    let mut capped = false;
    let mut scan_complete = true;
    let mut work_limited = false;
    let mut unsearched_files = 0usize;
    let mut io_failures = SearchIoSummary::default();
    let mut coverage = vec![SearchPatternCoverage::default(); patterns.len()];
    let mut scanned_files = 0usize;
    let mut evidence = SearchEvidence::new(root, patterns);
    // Guard a misconfigured root: per-entry errors below are skipped, so a
    // nonexistent root must fail here instead of returning an empty success.
    // File roots stay searchable as before.
    if !root.is_dir() && !root.is_file() {
        return Err(evidence.error(ToolError::Io {
            message: format!(
                "search root is not a readable directory: {}",
                root.display()
            ),
        }));
    }
    let prefilter = LinePrefilter::new(patterns);
    'walk: for entry in entries {
        if let Err(error) = check_cancellation(cancellation) {
            return Err(evidence.error(error));
        }
        // Per-entry walk errors (permission, transient lock) skip the entry
        // instead of failing the whole search; the root itself is guarded
        // above.
        let entry = match entry {
            Ok(entry) => entry,
            Err(path) => {
                scan_complete = false;
                io_failures.record(SearchIoFailureKind::Walk, root, &path);
                continue;
            }
        };
        let path = entry.path;
        if entry.is_dir || should_skip_file(&path, root) {
            continue;
        }
        if scanned_files >= MAX_SEARCH_SCAN_FILES {
            scan_complete = false;
            work_limited = true;
            break 'walk;
        }
        scanned_files = scanned_files.saturating_add(1);
        // Unreadable files are recorded and skipped: one bad file must not
        // invalidate hits already collected.
        let opened = match open_file(&path, &mut evidence) {
            Ok(opened) => opened,
            Err(failure) => {
                scan_complete = false;
                io_failures.record(failure.io_kind(), root, &path);
                continue;
            }
        };
        if opened.len > MAX_FILE_BYTES {
            unsearched_files = unsearched_files.saturating_add(1);
            continue;
        }
        let mut reader = opened.reader;
        let sample = match reader.fill_buf() {
            Ok(sample) => sample,
            Err(_) => {
                scan_complete = false;
                io_failures.record(SearchIoFailureKind::Read, root, &path);
                continue;
            }
        };
        if memchr::memchr(0, sample).is_some() {
            if !record_search_bytes(&mut evidence, sample) {
                scan_complete = false;
                work_limited = true;
                break 'walk;
            }
            unsearched_files = unsearched_files.saturating_add(1);
            continue;
        }

        let mut line_bytes = Vec::new();
        let mut line_number = 0usize;
        let file_hits_start = hits.len();
        struct PendingContextLine {
            line_number: usize,
            bytes: Vec<u8>,
            decoded: Option<Arc<(usize, String)>>,
        }
        let mut preceding: VecDeque<PendingContextLine> = VecDeque::new();
        let mut last_hit_line: Option<usize> = None;
        let decode_context = |ln: usize, raw: &[u8]| -> Arc<(usize, String)> {
            let text = match std::str::from_utf8(raw) {
                Ok(text) => bound_text(
                    strip_line_ending_str(text).to_owned(),
                    MAX_CONTEXT_TEXT_BYTES,
                ),
                Err(_) => "[context unavailable: invalid UTF-8]".into(),
            };
            Arc::new((ln, text))
        };
        loop {
            if let Err(error) = check_cancellation(cancellation) {
                return Err(evidence.error(error));
            }
            line_bytes.clear();
            match reader.read_until(b'\n', &mut line_bytes) {
                Ok(0) => break,
                Ok(_) => {
                    if !record_search_bytes(&mut evidence, &line_bytes) {
                        scan_complete = false;
                        work_limited = true;
                        break 'walk;
                    }
                }
                Err(_) => {
                    // An unreadable chunk ends this file, not the search. The
                    // partially accumulated line is not a complete hit.
                    scan_complete = false;
                    io_failures.record(SearchIoFailureKind::Read, root, &path);
                    if !record_search_bytes(&mut evidence, &line_bytes) {
                        work_limited = true;
                        break 'walk;
                    }
                    break;
                }
            }
            line_number = line_number.saturating_add(1);
            let is_trailing_context = context_lines > 0
                && last_hit_line
                    .is_some_and(|hit_ln| line_number.saturating_sub(hit_ln) <= context_lines);
            let trailing_ctx = is_trailing_context.then(|| {
                let ctx = decode_context(line_number, &line_bytes);
                for hit in hits[file_hits_start..].iter_mut().rev() {
                    if line_number.saturating_sub(hit.hit.line) > context_lines {
                        break;
                    }
                    hit.context.push(Arc::clone(&ctx));
                }
                ctx
            });
            if capped
                && hits.len() >= hit_limit
                && coverage.iter().all(|pattern| pattern.retained > 0)
            {
                let context_drained = context_lines == 0
                    || hits.last().is_none_or(|hit| {
                        line_number >= hit.hit.line.saturating_add(context_lines)
                    });
                if context_drained {
                    // The retained snapshot is full and every pattern has a
                    // representative hit. Context for the final hit was
                    // drained above; no further scan can improve coverage.
                    scan_complete = false;
                    break 'walk;
                }
                if context_lines > 0 {
                    preceding.push_back(PendingContextLine {
                        line_number,
                        bytes: std::mem::take(&mut line_bytes),
                        decoded: trailing_ctx,
                    });
                    if preceding.len() > context_lines {
                        if let Some(recycled) = preceding.pop_front() {
                            line_bytes = recycled.bytes;
                        }
                    }
                }
                continue;
            }
            // Byte prefilter: skip UTF-8 conversion cost on lines no pattern
            // can match. Patterns are non-empty (see validate_patterns) and
            // valid UTF-8, so a byte-substring miss implies a str miss on the
            // stripped line below; candidates are re-checked as str.
            let mut content_bytes = line_bytes.as_slice();
            if content_bytes.ends_with(b"\n") {
                content_bytes = &content_bytes[..content_bytes.len() - 1];
                if content_bytes.ends_with(b"\r") {
                    content_bytes = &content_bytes[..content_bytes.len() - 1];
                }
            }
            if !prefilter.is_match(content_bytes) {
                if context_lines > 0 {
                    preceding.push_back(PendingContextLine {
                        line_number,
                        bytes: std::mem::take(&mut line_bytes),
                        decoded: trailing_ctx,
                    });
                    if preceding.len() > context_lines {
                        if let Some(recycled) = preceding.pop_front() {
                            line_bytes = recycled.bytes;
                        }
                    }
                }
                continue;
            }
            // Invalid UTF-8 skips the rest of this file (like binary
            // files above) instead of failing the whole search: one bad
            // file must not invalidate hits already collected.
            let Ok(line_str) = std::str::from_utf8(&line_bytes) else {
                unsearched_files = unsearched_files.saturating_add(1);
                break;
            };
            let line = strip_line_ending_str(line_str);
            let mut matched = patterns
                .iter()
                .enumerate()
                .filter_map(|(pattern_index, pattern)| {
                    line.contains(pattern).then_some(pattern_index)
                })
                .collect::<Vec<_>>();
            if matched.is_empty() {
                if context_lines > 0 {
                    preceding.push_back(PendingContextLine {
                        line_number,
                        bytes: std::mem::take(&mut line_bytes),
                        decoded: trailing_ctx,
                    });
                    if preceding.len() > context_lines {
                        if let Some(recycled) = preceding.pop_front() {
                            line_bytes = recycled.bytes;
                        }
                    }
                }
                continue;
            }
            for &pattern_index in &matched {
                coverage[pattern_index].observed =
                    coverage[pattern_index].observed.saturating_add(1);
            }
            // Give patterns without a retained representative first choice of
            // the shared result budget. Covered patterns then use only slots
            // left after one slot per uncovered pattern is reserved.
            matched.sort_by_key(|&pattern_index| coverage[pattern_index].retained > 0);
            let mut hit_text = None;
            let mut before_context: Option<Vec<Arc<(usize, String)>>> = None;
            for pattern_index in matched.iter().copied() {
                let uncovered = coverage
                    .iter()
                    .filter(|pattern| pattern.retained == 0)
                    .count();
                let remaining = hit_limit.saturating_sub(hits.len());
                let retain = if coverage[pattern_index].retained == 0 {
                    remaining > 0
                } else {
                    remaining > uncovered
                };
                if !retain {
                    coverage[pattern_index].omitted =
                        coverage[pattern_index].omitted.saturating_add(1);
                    capped = true;
                    if context_lines == 0 && coverage.iter().all(|pattern| pattern.retained > 0) {
                        scan_complete = false;
                        break 'walk;
                    }
                    continue;
                }
                last_hit_line = Some(line_number);
                let ctx_vec = if context_lines > 0 {
                    before_context
                        .get_or_insert_with(|| {
                            preceding
                                .iter_mut()
                                .filter(|entry| entry.line_number < line_number)
                                .map(|entry| {
                                    let ln = entry.line_number;
                                    let raw = &entry.bytes;
                                    Arc::clone(
                                        entry.decoded.get_or_insert_with(|| decode_context(ln, raw)),
                                    )
                                })
                                .collect()
                        })
                        .clone()
                } else {
                    Vec::new()
                };
                hits.push(MatchedSearchHit {
                    hit: SearchHit {
                        path: path.to_path_buf(),
                        line: line_number,
                        // A line that fits is shared by its hits; a longer
                        // one is windowed around the pattern of each hit, so
                        // the excerpt always contains its own match.
                        text: if line.len() <= MAX_HIT_TEXT_BYTES {
                            hit_text
                                .get_or_insert_with(|| bound_hit_text(line, patterns, &matched))
                                .clone()
                        } else {
                            bound_hit_text(line, patterns, &[pattern_index])
                        },
                    },
                    pattern_index,
                    context: ctx_vec,
                });
                coverage[pattern_index].retained =
                    coverage[pattern_index].retained.saturating_add(1);
            }
            if context_lines > 0 {
                let current_ctx = if last_hit_line == Some(line_number) {
                    Some(Arc::new((
                        line_number,
                        bound_text(line.to_owned(), MAX_CONTEXT_TEXT_BYTES),
                    )))
                } else {
                    trailing_ctx
                };
                preceding.push_back(PendingContextLine {
                    line_number,
                    bytes: std::mem::take(&mut line_bytes),
                    decoded: current_ctx,
                });
                if preceding.len() > context_lines {
                    if let Some(recycled) = preceding.pop_front() {
                        line_bytes = recycled.bytes;
                    }
                }
            }
        }
        if capped && hits.len() >= hit_limit && coverage.iter().all(|pattern| pattern.retained > 0)
        {
            scan_complete = false;
            break;
        }
    }
    let (dependency, bytes_read) = evidence.finish();
    Ok(SearchScan {
        hits,
        capped,
        scan_complete,
        work_limited,
        unsearched_files,
        coverage,
        io_failures,
        dependency,
        bytes_read,
    })
}

/// Wall-clock allowance for the whole case-insensitive recheck. It exists to
/// explain a miss; it must not turn a fast search into a slow one.
const CASE_RECHECK_BUDGET: Duration = Duration::from_millis(250);
/// Lines between looks at the clock and the cancellation token.
const CASE_RECHECK_CHECK_INTERVAL: usize = 256;

/// After a complete scan, looks once more, ignoring letter case, for the
/// patterns that matched nothing. The recheck re-reads the same files under the
/// same work budgets and a wall-clock budget; when it cannot finish inside them
/// it adds nothing.
fn note_case_variants(
    root: &Path,
    patterns: &[String],
    scan: &mut SearchScan,
    cancellation: Option<&CancellationToken>,
    glob: Option<&Override>,
) -> Result<(), ToolExecutionError> {
    if !scan.scan_complete || scan.work_limited || scan.io_failures.has_failures() {
        return Ok(());
    }
    let missing = scan
        .coverage
        .iter()
        .enumerate()
        .filter(|(_, coverage)| coverage.observed == 0)
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    if missing.is_empty() {
        return Ok(());
    }
    for (index, variant) in find_case_variants(
        root,
        patterns,
        &missing,
        cancellation,
        CASE_RECHECK_BUDGET,
        glob,
    )? {
        scan.coverage[index].case_variant = Some(variant);
    }
    Ok(())
}

/// A pattern lowercased once, with its ASCII form when it has one: an ASCII
/// pattern is matched on bytes, so a line that does not hold it costs one pass.
struct CaseNeedle {
    index: usize,
    lowered: Vec<char>,
    ascii: Option<Vec<u8>>,
}

impl CaseNeedle {
    fn new(index: usize, pattern: &str) -> Self {
        Self {
            index,
            lowered: pattern.chars().flat_map(char::to_lowercase).collect(),
            ascii: pattern
                .is_ascii()
                .then(|| pattern.to_ascii_lowercase().into_bytes()),
        }
    }

    /// The text of `line` that equals the pattern ignoring case.
    fn find_in<'a>(&self, line: &'a str) -> Option<&'a str> {
        match &self.ascii {
            Some(ascii) => find_ascii_ignoring_case(line, ascii),
            None => find_ignoring_case(line, &self.lowered),
        }
    }
}

fn find_case_variants(
    root: &Path,
    patterns: &[String],
    missing: &[usize],
    cancellation: Option<&CancellationToken>,
    budget: Duration,
    glob: Option<&Override>,
) -> Result<Vec<(usize, CaseVariant)>, ToolExecutionError> {
    let mut needles = missing
        .iter()
        .filter(|&&index| patterns[index].chars().any(char::is_alphabetic))
        .map(|&index| CaseNeedle::new(index, &patterns[index]))
        .collect::<Vec<_>>();
    if needles.is_empty() {
        return Ok(Vec::new());
    }
    let started = Instant::now();
    let mut found = Vec::new();
    let mut scanned_files = 0usize;
    let mut scanned_bytes = 0u64;
    let mut lines_until_check = 0usize;
    let mut line_bytes = Vec::new();

    // Trigram fast path: trigrams are normalized to ASCII lowercase, so for
    // ASCII patterns of length >= 3 an indexed workspace can skip all files
    // that cannot match any case variant (usually 0 files on a true miss!).
    let all_ascii_trigram = needles
        .iter()
        .all(|n| n.ascii.is_some() && patterns[n.index].len() >= 3);
    let fast_candidates = if all_ascii_trigram {
        resolve_indexed_search_root(root).and_then(|(daemon, canonical_root)| {
            let missing_patterns: Vec<String> =
                needles.iter().map(|n| patterns[n.index].clone()).collect();
            let paths = daemon.search_candidates_fast(&canonical_root, &missing_patterns)?;
            Some((daemon, canonical_root, paths))
        })
    } else {
        None
    };

    let candidate_entries: Box<dyn Iterator<Item = Result<SearchWalkEntry, PathBuf>>> =
        if let Some((_, canonical_root, paths)) = &fast_candidates {
            Box::new(paths.iter().filter_map(move |canon_path| {
                let path = root_display_path(canon_path.clone(), root, canonical_root);
                if should_skip_entry(&path) {
                    return None;
                }
                if let Some(glob) = glob {
                    if glob.matched(&path, false).is_ignore() {
                        return None;
                    }
                }
                Some(Ok(SearchWalkEntry {
                    path,
                    is_dir: false,
                }))
            }))
        } else {
            Box::new(walk_search_entries(root, glob))
        };

    for entry in candidate_entries {
        check_cancellation(cancellation)?;
        let Ok(entry) = entry else {
            continue;
        };
        if entry.is_dir || should_skip_file(&entry.path, root) {
            continue;
        }
        scanned_files = scanned_files.saturating_add(1);
        if scanned_files > MAX_SEARCH_SCAN_FILES {
            return Ok(Vec::new());
        }
        let mut reader: IndexedOrFileReader = if let Some((daemon, canonical_root, _)) =
            &fast_candidates
        {
            let lookup = canonical_lookup_path(&entry.path, root, canonical_root);
            if let Ok(meta) = std::fs::symlink_metadata(&entry.path) {
                if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_FILE_BYTES
                {
                    continue;
                }
                if let Ok(Some(cached)) = daemon.read_file_cached_with_meta(lookup.as_ref(), &meta)
                {
                    IndexedOrFileReader::Slab(SlabBytesReader {
                        text: Arc::clone(&cached.text),
                        pos: 0,
                    })
                } else {
                    let Ok((file, _)) = open_verified_regular_file(&entry.path) else {
                        continue;
                    };
                    IndexedOrFileReader::File(BufReader::with_capacity(
                        SEARCH_READ_BUFFER_BYTES,
                        file,
                    ))
                }
            } else {
                continue;
            }
        } else {
            let Ok((file, metadata)) = open_verified_regular_file(&entry.path) else {
                continue;
            };
            if metadata.len() > MAX_FILE_BYTES {
                continue;
            }
            IndexedOrFileReader::File(BufReader::with_capacity(SEARCH_READ_BUFFER_BYTES, file))
        };
        match reader.fill_buf() {
            Ok(sample) if memchr::memchr(0, sample).is_some() => continue,
            Ok(_) => {}
            Err(_) => continue,
        }
        let mut line_number = 0usize;
        loop {
            if lines_until_check == 0 {
                check_cancellation(cancellation)?;
                if started.elapsed() >= budget {
                    return Ok(Vec::new());
                }
                lines_until_check = CASE_RECHECK_CHECK_INTERVAL;
            }
            lines_until_check -= 1;
            line_bytes.clear();
            match reader.read_until(b'\n', &mut line_bytes) {
                Ok(0) => break,
                Ok(read) => {
                    scanned_bytes = scanned_bytes.saturating_add(read as u64);
                    if scanned_bytes > MAX_SEARCH_SCAN_BYTES {
                        return Ok(Vec::new());
                    }
                }
                Err(_) => break,
            }
            line_number = line_number.saturating_add(1);
            // Invalid UTF-8 ends the file, as in the scan itself.
            let Ok(text) = std::str::from_utf8(&line_bytes) else {
                break;
            };
            let line = strip_line_ending_str(text);
            needles.retain(|needle| {
                let Some(spelling) = needle
                    .find_in(line)
                    .filter(|found| *found != patterns[needle.index])
                else {
                    return true;
                };
                found.push((
                    needle.index,
                    CaseVariant {
                        path: entry.path.clone(),
                        line: line_number,
                        spelling: spelling
                            .chars()
                            .take(CASE_VARIANT_NOTE_CHARS)
                            .map(|character| {
                                if character.is_control() {
                                    '?'
                                } else {
                                    character
                                }
                            })
                            .collect(),
                        raw_spelling: spelling.to_owned(),
                    },
                ));
                false
            });
            if needles.is_empty() {
                return Ok(found);
            }
        }
    }
    Ok(found)
}

/// `needle` (ASCII, lowercase) in `line` ignoring ASCII case, on bytes. A match
/// is all ASCII, so its ends are character boundaries.
fn find_ascii_ignoring_case<'a>(line: &'a str, needle: &[u8]) -> Option<&'a str> {
    let bytes = line.as_bytes();
    let first = *needle.first()?;
    let first_upper = first.to_ascii_uppercase();
    let mut from = 0;
    while from + needle.len() <= bytes.len() {
        let search_slice = &bytes[from..=bytes.len() - needle.len()];
        let offset = if first == first_upper {
            memchr::memchr(first, search_slice)?
        } else {
            memchr::memchr2(first, first_upper, search_slice)?
        };
        let start = from + offset;
        if bytes[start..start + needle.len()].eq_ignore_ascii_case(needle) {
            return Some(&line[start..start + needle.len()]);
        }
        from = start + 1;
    }
    None
}

/// The text of `line` that equals `needle` (already lowercased) ignoring case.
fn find_ignoring_case<'a>(line: &'a str, needle: &[char]) -> Option<&'a str> {
    let first = *needle.first()?;
    for (start, character) in line.char_indices() {
        if character.to_lowercase().next() != Some(first) {
            continue;
        }
        let mut matched = 0;
        'candidate: for (offset, character) in line[start..].char_indices() {
            for lowered in character.to_lowercase() {
                // The needle can end inside one character's lowercase
                // expansion (`İ` is `i` + U+0307): that character matched.
                if matched == needle.len() {
                    break;
                }
                if needle[matched] != lowered {
                    break 'candidate;
                }
                matched += 1;
            }
            if matched == needle.len() {
                return Some(&line[start..start + offset + character.len_utf8()]);
            }
        }
    }
    None
}

/// Record only the portion of a read that fits inside the aggregate search
/// work budget. Returning false tells the caller that the scan must stop
/// without claiming that remaining patterns are absent.
fn record_search_bytes(evidence: &mut SearchEvidence, bytes: &[u8]) -> bool {
    let remaining = MAX_SEARCH_SCAN_BYTES.saturating_sub(evidence.bytes_read);
    let keep = bytes
        .len()
        .min(usize::try_from(remaining).unwrap_or(usize::MAX));
    evidence.record_bytes(&bytes[..keep]);
    keep == bytes.len()
}

/// A hit line as the model sees it. A line over the limit is windowed around
/// the earliest match of `matched`, so the match is always in view; what is cut
/// is marked as truncated, and such text is not safe for patch.expected.
fn bound_hit_text(line: &str, patterns: &[String], matched: &[usize]) -> String {
    if line.len() <= MAX_HIT_TEXT_BYTES {
        return line.to_owned();
    }
    let anchor = matched
        .iter()
        .filter_map(|&index| {
            let pattern = patterns[index].as_str();
            line.find(pattern).map(|start| start..start + pattern.len())
        })
        .min_by_key(|range| range.start)
        .unwrap_or(0..0);
    let start = utf8_ceil_boundary(line, anchor.start.saturating_sub(HIT_WINDOW_CONTEXT_BYTES));
    let end = utf8_floor_boundary(
        line,
        anchor
            .end
            .saturating_add(HIT_WINDOW_CONTEXT_BYTES)
            .min(line.len())
            .min(start + MAX_HIT_TEXT_BYTES - 2 * TRUNCATION_MARKER_RESERVE_BYTES),
    );
    let mut text = String::with_capacity(end - start + 2 * TRUNCATION_MARKER_RESERVE_BYTES);
    if start > 0 {
        text.push_str(&format!("[truncated {start} bytes] "));
    }
    text.push_str(&line[start..end]);
    if end < line.len() {
        text.push_str(&format!("\n[truncated {} bytes]", line.len() - end));
    }
    text
}

fn bound_text(text: String, limit: usize) -> String {
    if text.len() <= limit {
        return text;
    }
    let end = utf8_floor_boundary(&text, limit - TRUNCATION_MARKER_RESERVE_BYTES);
    let discarded = text.len() - end;
    format!("{}\n[truncated {discarded} bytes]", &text[..end])
}

fn format_search_hit(hit: &SearchHit, display_root: &Path) -> String {
    let path = display_path(display_root, &hit.path);
    format!("{}:{}: {}", path.display(), hit.line, hit.text)
}

fn append_skip_footer(output: &mut String) {
    if !output.is_empty() {
        output.push('\n');
    }
    output.push_str(SEARCH_SKIP_FOOTER);
}

fn should_skip_entry(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| SKIP_DIR_NAMES.contains(&name))
}

/// Generated and lock files are skipped in directory scans; a file named as
/// the search root was asked for explicitly and is always searched.
fn should_skip_file(path: &Path, root: &Path) -> bool {
    if path == root {
        return false;
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    matches!(
        path.extension().and_then(|extension| extension.to_str()),
        Some("map" | "lock")
    ) || name.ends_with(".min.js")
        || is_macos_metadata_file(name)
}

/// Finder and AppleDouble litter (`.DS_Store`, `._*`): never searchable text.
pub(crate) fn is_macos_metadata_file(name: &str) -> bool {
    name == ".DS_Store" || name.starts_with("._")
}

fn strip_line_ending_str(line: &str) -> &str {
    match line.strip_suffix('\n') {
        Some(line) => line.strip_suffix('\r').unwrap_or(line),
        None => line,
    }
}

fn bytes_contains(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || haystack.len() < needle.len() {
        return false;
    }
    let first = needle[0];
    let rest = &needle[1..];
    let mut offset = 0;
    while let Some(pos) = haystack[offset..].iter().position(|&b| b == first) {
        let start = offset + pos;
        if start + needle.len() > haystack.len() {
            return false;
        }
        if &haystack[start + 1..start + needle.len()] == rest {
            return true;
        }
        offset = start + 1;
    }
    false
}

fn expired_cursor_error() -> ToolError {
    ToolError::InvalidInput {
        message: "search cursor expired or was invalidated; start a new search".into(),
    }
}

fn remove_expired(cache: &mut SearchSnapshotCache, now: Instant) {
    cache
        .snapshots
        .retain(|_, snapshot| snapshot.expires_at > now);
}

fn evict_old_snapshots(cache: &mut SearchSnapshotCache) {
    while cache.snapshots.len() > MAX_SEARCH_SNAPSHOTS {
        let Some(oldest) = cache
            .snapshots
            .iter()
            .min_by_key(|(_, snapshot)| snapshot.last_used)
            .map(|(id, _)| id.clone())
        else {
            break;
        };
        cache.snapshots.remove(&oldest);
    }
}

pub(crate) fn display_path(display_root: &Path, path: &Path) -> PathBuf {
    path.strip_prefix(display_root)
        .map(|relative| relative.to_path_buf())
        .unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::{self, BufRead, Cursor, Read};

    #[test]
    fn a_needle_ending_inside_a_lowercase_expansion_still_matches() {
        // `İ` lowercases to `i` + U+0307; the needle `xi` ends on the `i`.
        assert_eq!(find_ignoring_case("aXİb", &['x', 'i']), Some("Xİ"));
        assert_eq!(find_ignoring_case("aXYb", &['x', 'i']), None);
        assert_eq!(find_ignoring_case("Straße", &['s', 't', 'r']), Some("Str"));
    }

    #[test]
    fn presentation_pages_preserve_multipattern_records_context_and_final_cursor() {
        let root = temp_root("presentation-records");
        fs::create_dir_all(&root).unwrap();
        let content = (0..20)
            .map(|n| format!("COMMON RARE row{n:03} {}\n", "界".repeat(80)))
            .collect::<String>();
        fs::write(root.join("data.txt"), content).unwrap();
        let service = SearchService::default();
        let patterns = vec!["COMMON".into(), "RARE".into()];
        let options = SearchPageOptions {
            offset: 1,
            max_hits: 500,
            context_lines: 1,
            files_only: false,
            max_per_file: None,
        };
        let mut page = service
            .page(&root, patterns.clone(), options, None, None)
            .unwrap();
        assert_eq!(page.total, 40);
        assert!(page.next_cursor.is_none());
        let zero = page.present(1, &root);
        assert_eq!(zero.delivered_records, 0);
        assert!(zero.text.contains(&format!("{}:1", page.snapshot_id)));
        let mut seen = 0;
        loop {
            let projection = page.present(2200, &root);
            assert!(projection.text.len() <= 2200);
            assert!(projection.delivered_records > 0);
            for hit in &page.hits[..projection.delivered_records] {
                assert!(projection.text.contains(&hit.hit.text));
                for line in &hit.context {
                    assert!(projection.text.contains(&line.1));
                }
            }
            seen += projection.delivered_records;
            if seen == 40 {
                break;
            }
            let next = page.first + projection.delivered_records;
            let cursor = format!("{}:{next:x}", page.snapshot_id);
            assert!(projection.text.contains(&cursor));
            page = service
                .page(&root, patterns.clone(), options, Some(&cursor), None)
                .unwrap();
            assert_eq!(page.first, next);
            assert!(seen < 40);
        }
        assert_eq!(seen, 40);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn observed_pattern_is_not_complete_when_snapshot_stops_early() {
        let root = temp_root("partial-coverage");
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("data.txt"),
            format!("RARE\n{}RARE\n", "COMMON\n".repeat(600)),
        )
        .unwrap();
        let page = SearchService::default()
            .page(
                &root,
                vec!["COMMON".into(), "RARE".into()],
                SearchPageOptions {
                    offset: 1,
                    max_hits: 500,
                    context_lines: 0,
                    files_only: false,
                    max_per_file: None,
                },
                None,
                None,
            )
            .unwrap();
        assert!(!page.scan_complete);
        let output = format_search_batch_page(&page, &root);
        assert!(output.contains("`RARE`: 1 retained; scan incomplete"));
        assert!(!output.contains("full coverage"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn expired_search_snapshot_does_not_reapply_its_offset_to_new_hits() {
        let root = temp_root("expired-cursor");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("data.txt"), "needle A\nneedle B\nneedle C\n").unwrap();
        let service = SearchService::default();
        let first = service
            .page(
                &root,
                vec!["needle".into()],
                SearchPageOptions {
                    offset: 1,
                    max_hits: 1,
                    context_lines: 0,
                    files_only: false,
                    max_per_file: None,
                },
                None,
                None,
            )
            .unwrap();
        let cursor = first.next_cursor.as_deref().expect("cursor");
        let (id, _) = parse_cursor(cursor).unwrap();
        service
            .snapshots
            .lock()
            .unwrap()
            .snapshots
            .get_mut(id)
            .unwrap()
            .expires_at = Instant::now();
        fs::write(root.join("data.txt"), "needle B\nneedle C\n").unwrap();
        let error = service
            .page(
                &root,
                vec!["needle".into()],
                SearchPageOptions {
                    offset: 1,
                    max_hits: 1,
                    context_lines: 0,
                    files_only: false,
                    max_per_file: None,
                },
                Some(cursor),
                None,
            )
            .unwrap_err();
        assert!(
            matches!(error.error, ToolError::InvalidInput { message } if message.contains("start a new search"))
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn context_snapshot_is_bounded_historical_and_option_specific() {
        let root = temp_root("context-snapshot");
        fs::create_dir_all(&root).unwrap();
        let path = root.join("data.txt");
        fs::write(&path, "ação\r\nneedle A\r\nafter\r\nneedle B\r\nend").unwrap();
        let service = SearchService::default();
        let first = service
            .page(
                &root,
                vec!["needle".into()],
                SearchPageOptions {
                    offset: 1,
                    max_hits: 1,
                    context_lines: 1,
                    files_only: false,
                    max_per_file: None,
                },
                None,
                None,
            )
            .unwrap();
        assert_eq!(
            first.hits[0]
                .context
                .iter()
                .map(|x| (x.0, x.1.as_str()))
                .collect::<Vec<_>>(),
            vec![(1, "ação"), (3, "after")]
        );
        let cursor = first.next_cursor.as_deref().unwrap();
        let plain_offset = service
            .page(
                &root,
                vec!["needle".into()],
                SearchPageOptions {
                    offset: 2,
                    max_hits: 1,
                    context_lines: 0,
                    files_only: false,
                    max_per_file: None,
                },
                None,
                None,
            )
            .unwrap();
        assert!(
            plain_offset.bytes_read > 0,
            "different context must not reuse the snapshot"
        );
        assert!(plain_offset.hits[0].context.is_empty());
        let historical_offset = service
            .page(
                &root,
                vec!["needle".into()],
                SearchPageOptions {
                    offset: 2,
                    max_hits: 1,
                    context_lines: 1,
                    files_only: false,
                    max_per_file: None,
                },
                None,
                None,
            )
            .unwrap();
        assert_eq!(historical_offset.bytes_read, 0);
        assert!(!historical_offset.hits[0].context.is_empty());
        fs::write(&path, "changed\nneedle fresh\n").unwrap();
        let historical = service
            .page(
                &root,
                vec!["needle".into()],
                SearchPageOptions {
                    offset: 1,
                    max_hits: 1,
                    context_lines: 1,
                    files_only: false,
                    max_per_file: None,
                },
                Some(cursor),
                None,
            )
            .unwrap();
        assert_eq!(historical.bytes_read, 0);
        assert_eq!(historical.hits[0].hit.text, "needle B");
        assert_eq!(historical.hits[0].context[1].1, "end");
        assert!(service
            .page(
                &root,
                vec!["needle".into()],
                SearchPageOptions {
                    offset: 1,
                    max_hits: 1,
                    context_lines: 0,
                    files_only: false,
                    max_per_file: None,
                },
                Some(cursor),
                None
            )
            .is_err());
        let fresh = service
            .page(
                &root,
                vec!["needle".into()],
                SearchPageOptions {
                    offset: 1,
                    max_hits: 1,
                    context_lines: 1,
                    files_only: false,
                    max_per_file: None,
                },
                None,
                None,
            )
            .unwrap();
        assert_eq!(fresh.hits[0].context[0].1, "changed");
        let token = CancellationToken::default();
        token.cancel();
        assert!(service
            .page(
                &root,
                vec!["needle".into()],
                SearchPageOptions {
                    offset: 1,
                    max_hits: 1,
                    context_lines: 1,
                    files_only: false,
                    max_per_file: None,
                },
                Some(cursor),
                Some(&token)
            )
            .is_err());
        service.snapshots.lock().unwrap().snapshots.clear();
        assert!(service
            .page(
                &root,
                vec!["needle".into()],
                SearchPageOptions {
                    offset: 1,
                    max_hits: 1,
                    context_lines: 1,
                    files_only: false,
                    max_per_file: None,
                },
                Some(cursor),
                None
            )
            .is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn context_preserves_matches_caps_encoding_and_ignore_rules() {
        let root = temp_root("context-limits");
        fs::create_dir_all(root.join("target")).unwrap();
        fs::write(root.join("target/skip.txt"), "needle ignored").unwrap();
        let text = format!(
            "{}\n{}tail\n",
            "needle\n".repeat(MAX_SEARCH_SNAPSHOT_HITS + 1),
            "é".repeat(2048)
        );
        fs::write(root.join("data.txt"), &text).unwrap();
        let plain =
            search_with_walker(&root, &["needle".into()], MAX_SEARCH_SNAPSHOT_HITS, 0, None, None)
                .unwrap();
        let context =
            search_with_walker(&root, &["needle".into()], MAX_SEARCH_SNAPSHOT_HITS, 3, None, None)
                .unwrap();
        assert!(plain.capped && context.capped);
        assert_eq!(
            plain.hits.iter().map(|h| &h.hit).collect::<Vec<_>>(),
            context.hits.iter().map(|h| &h.hit).collect::<Vec<_>>()
        );
        assert!(context.hits.iter().all(|h| h.context.len() <= 6
            && h.context
                .iter()
                .all(|line| line.1.len() <= MAX_CONTEXT_TEXT_BYTES)));
        assert!(context
            .hits
            .last()
            .unwrap()
            .context
            .iter()
            .any(|line| line.1.contains("truncated")));
        assert!(context.bytes_read >= plain.bytes_read);
        fs::write(root.join("data.txt"), b"before\xff\nneedle\nafter\n").unwrap();
        let context = search_with_walker(&root, &["needle".into()], 500, 1, None, None).unwrap();
        assert_eq!(context.hits.len(), 1);
        assert!(context.hits[0].context[0].1.contains("unavailable"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn context_edges_overlap_unicode_and_snapshot_storage() {
        let root = temp_root("context-edges");
        fs::create_dir_all(&root).unwrap();
        let path = root.join("data.txt");
        fs::write(&path, "needle first\nshared\nneedle last").unwrap();
        let service = SearchService::default();
        let options = SearchPageOptions {
            offset: 1,
            max_hits: 500,
            context_lines: 3,
            files_only: false,
            max_per_file: None,
        };
        let page = service
            .page(&root, vec!["needle".into()], options, None, None)
            .unwrap();
        assert_eq!(
            page.hits[0]
                .context
                .iter()
                .map(|line| line.0)
                .collect::<Vec<_>>(),
            vec![2, 3]
        );
        assert_eq!(
            page.hits[1]
                .context
                .iter()
                .map(|line| line.0)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert!(Arc::ptr_eq(
            &page.hits[0].context[0],
            &page.hits[1].context[1]
        ));
        let rendered = format_search_batch_page(&page, &root);
        assert!(
            rendered.starts_with("[data.txt]\n@@1\n: needle first\n  shared\n: needle last"),
            "{rendered}"
        );
        // Shared context lines render once, not once per overlapping hit.
        assert_eq!(rendered.matches("  shared").count(), 1, "{rendered}");
        // A line can be context for one hit and a match in its own record.
        let multi = service
            .page(
                &root,
                vec!["needle".into(), "first".into()],
                options,
                None,
                None,
            )
            .unwrap();
        assert_eq!(
            multi
                .hits
                .iter()
                .map(|h| (h.hit.line, h.pattern_index))
                .collect::<Vec<_>>(),
            vec![(1, 0), (1, 1), (3, 0)]
        );
        assert!(multi
            .hits
            .iter()
            .all(|hit| hit.context.iter().all(|line| line.0 != hit.hit.line)));
        let unicode = format!(
            "{}🦀tail",
            "a".repeat(MAX_CONTEXT_TEXT_BYTES - TRUNCATION_MARKER_RESERVE_BYTES - 1)
        );
        let bounded = bound_text(unicode.repeat(2), MAX_CONTEXT_TEXT_BYTES);
        assert!(bounded.len() <= MAX_CONTEXT_TEXT_BYTES);
        assert!(bounded.contains("[truncated "));
        assert!(!bounded.contains('�'));
        for _ in 0..=MAX_SEARCH_SNAPSHOTS {
            service
                .page(&root, vec!["needle".into()], options, None, None)
                .unwrap();
        }
        let cache = service.snapshots.lock().unwrap();
        assert_eq!(cache.snapshots.len(), MAX_SEARCH_SNAPSHOTS);
        assert!(cache.snapshots.values().all(|snapshot| snapshot.hits.len()
            <= MAX_SEARCH_SNAPSHOT_HITS
            && snapshot
                .hits
                .iter()
                .all(|hit| hit.hit.text.len() <= MAX_HIT_TEXT_BYTES
                    && hit.context.len() <= 2 * MAX_CONTEXT_LINES
                    && hit
                        .context
                        .iter()
                        .all(|line| line.1.len() <= MAX_CONTEXT_TEXT_BYTES))));
        drop(cache);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn context_zero_preserves_literal_trailing_carriage_return() {
        let root = temp_root("context-zero-cr");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("data.txt"), "needle\r").unwrap();
        for context in [0, 3] {
            let scan = search_with_walker(&root, &["needle\r".into()], 500, context, None, None).unwrap();
            assert_eq!(scan.hits.len(), 1);
            assert_eq!(scan.hits[0].hit.text, "needle\r");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn context_native_contract_and_patch_preconditions() {
        use crate::{tools::ToolRegistry, OperatingMode};
        let root = temp_root("context-contract");
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("data.txt"),
            "fn limit() {\n// needle\nreturn 10;\n}\n",
        )
        .unwrap();
        let registry = ToolRegistry::default();
        let run = |name, args: serde_json::Value| {
            registry.execute(OperatingMode::Auto, &root, name, &args.to_string())
        };
        let result = run(
            "search",
            serde_json::json!({"query":"needle", "context_lines":1}),
        );
        assert!(result.success);
        assert!(
            result
                .output
                .contains("[data.txt]\n@@1\n  fn limit() {\n: // needle\n  return 10;"),
            "{}",
            result.output
        );
        let saturated = run(
            "search",
            serde_json::json!({"query":"needle", "context_lines":4}),
        );
        let bounded = run(
            "search",
            serde_json::json!({"query":"needle", "context_lines":3}),
        );
        assert!(saturated.success && bounded.success);
        assert_eq!(
            saturated
                .output
                .strip_prefix("[admission: context_lines 4 -> 3; maximum]\n"),
            Some(bounded.output.as_str())
        );
        for value in [
            serde_json::json!(-1),
            serde_json::json!(1.5),
            serde_json::json!(null),
            serde_json::json!(true),
        ] {
            assert!(
                !run(
                    "search",
                    serde_json::json!({"query":"needle", "context_lines":value})
                )
                .success
            );
        }
        // An integer-valued string is a number for admission.
        assert!(
            run(
                "search",
                serde_json::json!({"query":"needle", "context_lines":"1"})
            )
            .success
        );
        assert!(
            !run(
                "search",
                serde_json::json!({"path":"../outside", "query":"needle", "context_lines":1})
            )
            .success
        );
        assert!(
            !run(
                "write",
                serde_json::json!({"path":"data.txt", "content":"replace"})
            )
            .success
        );
        fs::write(
            root.join("data.txt"),
            "fn limit() {\n// needle\nreturn 20;\n}\n",
        )
        .unwrap();
        assert!(!run("patch", serde_json::json!({"path":"data.txt", "edits":[{"expected":"// needle\nreturn 10;", "replacement":"// needle\nreturn 30;"}]})).success);
        assert!(fs::read_to_string(root.join("data.txt"))
            .unwrap()
            .contains("return 20;"));
        // Three lines need not make the expected excerpt unique.
        fs::write(
            root.join("data.txt"),
            "needle\nreturn 20;\nneedle\nreturn 20;\n",
        )
        .unwrap();
        assert!(
            run(
                "search",
                serde_json::json!({"query":"needle", "context_lines":3})
            )
            .success
        );
        assert!(!run("patch", serde_json::json!({"path":"data.txt", "edits":[{"expected":"needle\nreturn 20;", "replacement":"changed"}]})).success);
        assert_eq!(
            fs::read_to_string(root.join("data.txt")).unwrap(),
            "needle\nreturn 20;\nneedle\nreturn 20;\n"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn grep_formatted_search_hit_is_not_a_valid_patch_expected() {
        use crate::{tools::ToolRegistry, OperatingMode};
        let root = temp_root("grep-handoff");
        fs::create_dir_all(&root).unwrap();
        let body = "fn limit() {\n    let needle = 1;\n    return needle;\n}\n";
        fs::write(root.join("data.txt"), body).unwrap();
        let registry = ToolRegistry::default();
        let run = |name, args: serde_json::Value| {
            registry.execute(OperatingMode::Auto, &root, name, &args.to_string())
        };
        let located = run(
            "search",
            serde_json::json!({"query":"needle", "context_lines":1}),
        );
        assert!(located.success, "{}", located.output);
        assert!(
            located.output.contains("[data.txt]\n@@1\n  fn limit() {"),
            "{}",
            located.output
        );
        assert!(
            located
                .output
                .contains(":     let needle = 1;\n:     return needle;\n  }"),
            "{}",
            located.output
        );

        let prefixed = run(
            "patch",
            serde_json::json!({"path":"data.txt","edits":[{"expected":"data.txt:2:     let needle = 1;","replacement":"    let needle = 2;"}]}),
        );
        assert!(!prefixed.success, "{}", prefixed.output);
        assert!(prefixed.output.contains("got 0"), "{}", prefixed.output);
        assert_eq!(fs::read_to_string(root.join("data.txt")).unwrap(), body);

        let block = run(
            "patch",
            serde_json::json!({"path":"data.txt","edits":[{"expected":"data.txt-1- fn limit() {\ndata.txt:2:     let needle = 1;","replacement":"changed"}]}),
        );
        assert!(!block.success, "{}", block.output);
        assert!(block.output.contains("got 0"), "{}", block.output);

        let raw = run(
            "patch",
            serde_json::json!({"path":"data.txt","edits":[{"expected":"    let needle = 1;","replacement":"    let needle = 2;"}]}),
        );
        assert!(raw.success, "{}", raw.output);
        assert_eq!(
            fs::read_to_string(root.join("data.txt")).unwrap(),
            "fn limit() {\n    let needle = 2;\n    return needle;\n}\n"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unique_default_search_line_is_enough_for_patch() {
        use crate::{tools::ToolRegistry, OperatingMode};
        let root = temp_root("zero-context-handoff");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("data.txt"), "alpha\nunique needle here\nomega\n").unwrap();
        let registry = ToolRegistry::default();
        let run = |name, args: serde_json::Value| {
            registry.execute(OperatingMode::Auto, &root, name, &args.to_string())
        };
        let located = run("search", serde_json::json!({"query":"needle"}));
        assert!(located.success, "{}", located.output);
        assert!(
            located.output.contains("[data.txt]\n2: unique needle here"),
            "{}",
            located.output
        );
        assert!(!located.output.contains("1- alpha"), "{}", located.output);
        let patched = run(
            "patch",
            serde_json::json!({"path":"data.txt","edits":[{"expected":"unique needle here","replacement":"unique needle gone"}]}),
        );
        assert!(patched.success, "{}", patched.output);
        assert_eq!(
            fs::read_to_string(root.join("data.txt")).unwrap(),
            "alpha\nunique needle gone\nomega\n"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn truncated_search_hit_text_is_not_a_valid_patch_expected() {
        use crate::{tools::ToolRegistry, OperatingMode};
        let root = temp_root("truncated-hit-handoff");
        fs::create_dir_all(&root).unwrap();
        let long = format!("{}needle{}", "A".repeat(9000), "B".repeat(200));
        fs::write(root.join("data.txt"), format!("{long}\n")).unwrap();
        let registry = ToolRegistry::default();
        let run = |name, args: serde_json::Value| {
            registry.execute(OperatingMode::Auto, &root, name, &args.to_string())
        };
        let located = run("search", serde_json::json!({"query":"needle"}));
        assert!(located.success, "{}", located.output);
        assert!(located.output.contains("[truncated "), "{}", located.output);
        let marker_start = located.output.find("\n1: ").expect("hit");
        let after_prefix = &located.output[marker_start + "\n1: ".len()..];
        // A window cut only before the match has its marker inline and no
        // second line.
        let rendered = after_prefix
            .split_once('\n')
            .map(|(head, rest)| {
                if rest.starts_with("[truncated ") {
                    format!("{head}\n{}", rest.lines().next().unwrap_or(""))
                } else {
                    head.to_owned()
                }
            })
            .unwrap_or_else(|| after_prefix.to_owned());
        assert!(rendered.contains("[truncated "), "{rendered}");
        let copied = run(
            "patch",
            serde_json::json!({"path":"data.txt","edits":[{"expected":rendered,"replacement":"x"}]}),
        );
        assert!(!copied.success, "{}", copied.output);
        assert!(copied.output.contains("got 0"), "{}", copied.output);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn grep_hit_text_after_colon_space_is_the_patch_expected() {
        use crate::{tools::ToolRegistry, OperatingMode};
        let root = temp_root("copy-after-prefix");
        fs::create_dir_all(&root).unwrap();
        let body = "fn limit() {\n    let needle = 1;\n    return needle;\n}\n";
        fs::write(root.join("data.txt"), body).unwrap();
        let registry = ToolRegistry::default();
        let run = |name, args: serde_json::Value| {
            registry.execute(OperatingMode::Auto, &root, name, &args.to_string())
        };
        let located = run(
            "search",
            serde_json::json!({"query":"let needle", "context_lines":1}),
        );
        assert!(located.success, "{}", located.output);
        let prefix = "\n: ";
        let excerpt = located
            .output
            .split_once(prefix)
            .map(|(_, rest)| rest.lines().next().unwrap_or(""))
            .expect("hit line");
        assert_eq!(excerpt, "    let needle = 1;");
        let patched = run(
            "patch",
            serde_json::json!({"path":"data.txt","edits":[{"expected":excerpt,"replacement":"    let needle = 2;"}]}),
        );
        assert!(patched.success, "{}", patched.output);
        assert_eq!(
            fs::read_to_string(root.join("data.txt")).unwrap(),
            "fn limit() {\n    let needle = 2;\n    return needle;\n}\n"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn first_page_context_footer_does_not_steer_a_read() {
        use crate::{tools::ToolRegistry, OperatingMode};
        let root = temp_root("first-page-footer");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("data.txt"), "alpha\nunique needle here\nomega\n").unwrap();
        let located = ToolRegistry::default().execute(
            OperatingMode::Auto,
            &root,
            "search",
            &serde_json::json!({"query":"needle", "context_lines":1}).to_string(),
        );
        assert!(located.success, "{}", located.output);
        assert!(
            !located.output.contains("[context: up to"),
            "{}",
            located.output
        );
        assert!(
            !located.output.contains("Use read for more"),
            "{}",
            located.output
        );
        assert!(
            !located
                .output
                .contains("Snapshot, not a current-file guarantee"),
            "{}",
            located.output
        );
        // Truncated context line emits concise truncation notice.
        let long_ctx = format!("{}\nunique needle here\nomega\n", "x".repeat(700));
        fs::write(root.join("long.txt"), long_ctx).unwrap();
        let truncated = ToolRegistry::default().execute(
            OperatingMode::Auto,
            &root,
            "search",
            &serde_json::json!({"query":"needle", "path":"long.txt", "context_lines":1}).to_string(),
        );
        assert!(truncated.success, "{}", truncated.output);
        assert!(
            truncated.output.contains("[context truncated at 512B]"),
            "{}",
            truncated.output
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cursor_page_keeps_snapshot_warning() {
        use crate::{tools::ToolRegistry, OperatingMode};
        let root = temp_root("cursor-page-footer");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("data.txt"), "needle A\nneedle B\nneedle C\n").unwrap();
        let first = ToolRegistry::default().execute(
            OperatingMode::Auto,
            &root,
            "search",
            &serde_json::json!({"query":"needle", "context_lines":1, "max_hits":1}).to_string(),
        );
        assert!(first.success, "{}", first.output);
        assert!(first.output.contains("pass \"cursor\""), "{}", first.output);
        assert!(
            first
                .output
                .contains("Snapshot, not a current-file guarantee"),
            "{}",
            first.output
        );
        assert!(
            !first.output.contains("Use read for more"),
            "{}",
            first.output
        );
        fs::remove_dir_all(root).unwrap();
    }

    fn temp_root(name: &str) -> PathBuf {
        let unique = format!(
            "slim-search-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        );
        std::env::temp_dir().join(unique).join(name)
    }

    fn formatted_search(root: &Path, patterns: &[&str]) -> String {
        let canonical = root.canonicalize().expect("canonical");
        let page = SearchService::default()
            .page(
                &canonical,
                patterns
                    .iter()
                    .map(|pattern| (*pattern).to_owned())
                    .collect(),
                SearchPageOptions {
                    offset: 1,
                    max_hits: DEFAULT_MAX_HITS,
                    context_lines: 0,
                    files_only: false,
                    max_per_file: None,
                },
                None,
                None,
            )
            .expect("search");
        format_search_batch_page(&page, &canonical)
    }

    #[test]
    fn absent_regex_looking_patterns_carry_a_literal_search_note() {
        let root = temp_root("regex-note");
        fs::create_dir_all(&root).expect("root");
        fs::write(root.join("a.rs"), "fn handle_error() {}\nif a || b {}\n").expect("text");
        for pattern in ["handle.*error", "fn \\w+", "foo|bar", "^fn x", "x {}$"] {
            let single = formatted_search(&root, &[pattern]);
            assert!(single.contains("search is literal, not regex"), "{single}");
        }
        for pattern in ["missing", "c || d", "v[0]", "a.b"] {
            let single = formatted_search(&root, &[pattern]);
            assert!(!single.contains("not regex"), "{single}");
        }
        // A hit carries no note, and the note names only the absent pattern.
        assert!(!formatted_search(&root, &["a || b"]).contains("not regex"));
        let multiple = formatted_search(&root, &["handle_error", "handle.*error"]);
        assert_eq!(multiple.matches("not regex").count(), 1, "{multiple}");
        assert!(
            multiple.contains("`handle.*error`: not found after full scan [note:"),
            "{multiple}"
        );
        let _ = fs::remove_dir_all(root.parent().expect("parent"));
    }

    #[test]
    fn empty_search_states_absence_only_when_every_file_was_searched() {
        let root = temp_root("absence");
        fs::create_dir_all(&root).expect("root");
        fs::write(root.join("a.txt"), "nothing here\n").expect("text");
        let clean = formatted_search(&root, &["marker"]);
        assert!(
            clean.starts_with("[no matches after full scan]\n"),
            "{clean}"
        );

        fs::write(root.join("blob.bin"), b"marker\0binary").expect("binary");
        fs::write(root.join("bad.txt"), b"\xff marker\n").expect("invalid utf-8");
        let partial = formatted_search(&root, &["marker"]);
        assert!(
            partial.starts_with(
                "[no matches in searched text (2 file(s) not searched: binary, over 10 MiB or invalid UTF-8)]\n"
            ),
            "{partial}"
        );
        let multiple = formatted_search(&root, &["marker", "nothing"]);
        assert!(!multiple.contains("full scan"), "{multiple}");
        assert!(!multiple.contains("full coverage"), "{multiple}");
        assert!(
            multiple
                .contains("pattern 1 `marker`: not found in searched text (2 file(s) not searched"),
            "{multiple}"
        );
        let _ = fs::remove_dir_all(root.parent().expect("parent"));
    }

    /// Links inside the workspace are not searched: a file symlink would
    /// expose a target outside the workspace that `read` rejects.
    #[test]
    fn search_does_not_follow_links_out_of_the_workspace() {
        let base = temp_root("links");
        let root = base.join("workspace");
        let outside = base.join("outside");
        fs::create_dir_all(&root).expect("root");
        fs::create_dir_all(&outside).expect("outside");
        fs::write(root.join("inside.txt"), "marker inside\n").expect("inside");
        fs::write(outside.join("secret.txt"), "marker outside\n").expect("secret");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.join("secret.txt"), root.join("file-link.txt"))
                .expect("file symlink");
            std::os::unix::fs::symlink(&outside, root.join("dir-link")).expect("dir symlink");
        }
        #[cfg(windows)]
        {
            match std::os::windows::fs::symlink_file(
                outside.join("secret.txt"),
                root.join("file-link.txt"),
            ) {
                Ok(()) => {}
                Err(error) if error.raw_os_error() == Some(1314) => {
                    use std::io::Write as _;
                    let _ = writeln!(
                        io::stderr().lock(),
                        "SKIPPED file symlink case: requires Developer Mode or \
                         SeCreateSymbolicLinkPrivilege ({error})"
                    );
                }
                Err(error) => panic!("file symlink: {error}"),
            }
            // Junctions need no privilege; std reports them as symlinks.
            let junction = std::process::Command::new("cmd")
                .arg("/C")
                .arg("mklink")
                .arg("/J")
                .arg(root.join("dir-link"))
                .arg(&outside)
                .output()
                .expect("mklink");
            assert!(junction.status.success(), "{junction:?}");
        }
        let canonical = root.canonicalize().expect("canonical");
        let page = SearchService::default()
            .page(
                &canonical,
                vec!["marker".into()],
                SearchPageOptions {
                    offset: 1,
                    max_hits: DEFAULT_MAX_HITS,
                    context_lines: 0,
                    files_only: false,
                    max_per_file: None,
                },
                None,
                None,
            )
            .expect("search");
        let paths = page
            .hits
            .iter()
            .map(|hit| hit.hit.path.display().to_string())
            .collect::<Vec<_>>();
        assert_eq!(paths.len(), 1, "{paths:?}");
        assert!(paths[0].ends_with("inside.txt"), "{paths:?}");
        assert!(!page.io_failures.has_failures(), "{:?}", page.io_failures);
        let _ = fs::remove_dir_all(base);
    }

    #[cfg(unix)]
    #[test]
    fn trigram_fast_path_and_case_variants_reject_symlinks() {
        let base = temp_root("trigram-symlinks");
        let root = base.join("workspace");
        let outside = base.join("outside");
        fs::create_dir_all(&root).expect("root");
        fs::create_dir_all(&outside).expect("outside");
        fs::write(root.join("inside.txt"), "inside_marker\nInsideCase\n").expect("inside");
        fs::write(outside.join("secret.txt"), "outside_marker\nOutsideCase\n").expect("secret");
        let replaced = root.join("replaced.txt");
        fs::write(&replaced, "outside_marker\nOutsideCase\n").expect("replaced");
        std::os::unix::fs::symlink(outside.join("secret.txt"), root.join("file-link.txt"))
            .expect("file symlink");

        let canonical = root.canonicalize().expect("canonical");
        let daemon = crate::project_index::for_workspace(&canonical).expect("daemon");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !daemon.stats().trigram_ready {
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(daemon.stats().trigram_ready, "trigram index should warm");
        let _ = daemon.read_file_cached(&canonical.join("replaced.txt"));

        // Replace an indexed regular file with a symlink while the trigram index
        // still lists `replaced.txt` as a candidate.
        fs::remove_file(&replaced).expect("remove regular file");
        std::os::unix::fs::symlink(outside.join("secret.txt"), &replaced).expect("symlink swap");

        let service = SearchService::default();
        let outside_page = service
            .page(
                &canonical,
                vec!["outside_marker".into()],
                SearchPageOptions {
                    offset: 1,
                    max_hits: DEFAULT_MAX_HITS,
                    context_lines: 0,
                    files_only: false,
                    max_per_file: None,
                },
                None,
                None,
            )
            .expect("search");
        assert!(
            outside_page.hits.is_empty(),
            "symlinks must not return hits via trigram fast path or slab: {:?}",
            outside_page.hits
        );

        let variants = find_case_variants(
            &canonical,
            &["outsidecase".into()],
            &[0],
            None,
            Duration::from_secs(5),
            None,
        )
        .expect("find_case_variants");
        assert!(
            variants.is_empty(),
            "find_case_variants must reject symlinks on trigram fast path: {variants:?}"
        );

        let inside_variants = find_case_variants(
            &canonical,
            &["insidecase".into()],
            &[0],
            None,
            Duration::from_secs(5),
            None,
        )
        .expect("find_case_variants inside");
        assert_eq!(inside_variants.len(), 1);
        assert_eq!(inside_variants[0].1.spelling, "InsideCase");

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn glob_filters_files_without_overriding_gitignore() {
        let root = temp_root("glob");
        fs::create_dir_all(root.join("src/deep")).expect("src");
        fs::write(root.join(".gitignore"), "ignored.rs\n").expect("gitignore");
        fs::write(root.join("src/deep/a.rs"), "needle rust").expect("a");
        fs::write(root.join("src/b.ts"), "needle ts").expect("b");
        fs::write(root.join("ignored.rs"), "needle hidden").expect("ignored");
        std::process::Command::new("git")
            .args(["init"])
            .current_dir(&root)
            .output()
            .expect("git init");
        let canonical = root.canonicalize().expect("canonical");
        let paths = |glob: &str| {
            let options = SearchPageOptions {
                offset: 1,
                max_hits: DEFAULT_MAX_HITS,
                context_lines: 0,
                files_only: false,
                max_per_file: None,
            };
            let mut paths = SearchService::default()
                .page_in(&canonical, vec!["needle".into()], options, None, None, Some(glob))
                .expect("search")
                .hits
                .iter()
                .map(|hit| display_path(&canonical, &hit.hit.path).display().to_string())
                .collect::<Vec<_>>();
            paths.sort();
            paths
        };
        // The glob narrows the walk; the ignored file stays out even when it matches.
        assert_eq!(paths("*.rs"), ["src/deep/a.rs"]);
        assert_eq!(paths("!*.rs"), ["src/b.ts"]);
        assert_eq!(paths("src/*.ts"), ["src/b.ts"]);
        assert!(compile_glob(&canonical, "src/{a").is_err());
        let _ = fs::remove_dir_all(root.parent().expect("parent"));
    }

    #[test]
    fn search_respects_gitignore_and_skip_dirs() {
        let root = temp_root("ignore");
        fs::create_dir_all(root.join("src")).expect("src");
        fs::create_dir_all(root.join("dist")).expect("dist");
        fs::create_dir_all(root.join("node_modules/pkg")).expect("node_modules");
        fs::write(root.join(".gitignore"), "ignored.txt\n").expect("gitignore");
        fs::write(root.join("src/onboarding.ts"), "onboarding flow").expect("src");
        fs::write(root.join("dist/bundle.js"), "onboarding noise").expect("dist");
        fs::write(root.join("node_modules/pkg/index.js"), "onboarding noise").expect("node");
        fs::write(root.join("ignored.txt"), "onboarding hidden").expect("ignored");
        std::process::Command::new("git")
            .args(["init"])
            .current_dir(&root)
            .output()
            .expect("git init");

        let page = search_bounded(SearchOptions {
            query: "onboarding".into(),
            root: root.clone(),
            offset: 1,
            max_hits: DEFAULT_MAX_HITS,
        })
        .expect("search");

        assert_eq!(page.hits.len(), 1);
        assert!(page.hits[0].path.ends_with("src/onboarding.ts"));
        let _ = fs::remove_dir_all(root.parent().expect("parent"));
    }

    #[test]
    fn invalid_utf8_skips_file_instead_of_failing_search() {
        let root = temp_root("invalid-utf8");
        fs::create_dir_all(&root).expect("root");
        // Invalid UTF-8 line containing the pattern must not fail the search.
        fs::write(root.join("bad.txt"), b"needle \xff\xfe\n").expect("bad");
        fs::write(root.join("good.txt"), "needle here\n").expect("good");

        let page = search_bounded(SearchOptions {
            query: "needle".into(),
            root: root.clone(),
            offset: 1,
            max_hits: DEFAULT_MAX_HITS,
        })
        .expect("search succeeds despite invalid UTF-8 file");

        assert_eq!(page.hits.len(), 1);
        assert!(page.hits[0].path.ends_with("good.txt"));
        let _ = fs::remove_dir_all(root.parent().expect("parent"));
    }

    #[test]
    fn missing_root_still_fails_instead_of_empty_success() {
        let root = temp_root("missing").join("does-not-exist");
        let result = search_bounded(SearchOptions {
            query: "needle".into(),
            root,
            offset: 1,
            max_hits: DEFAULT_MAX_HITS,
        });
        assert!(result.is_err());
    }

    #[test]
    fn empty_search_page_still_explains_skip_dirs() {
        let formatted = format_search_page(
            &SearchPage {
                hits: Vec::new(),
                total_seen: 0,
                truncated: false,
            },
            Path::new("."),
        );
        assert!(formatted.contains(SEARCH_SKIP_FOOTER));
        assert!(formatted.contains("use read/list/shell"));
    }

    #[test]
    fn offset_without_cursor_reuses_snapshot_without_rescan() {
        let root = temp_root("offset-reuse");
        fs::create_dir_all(&root).expect("root");
        for index in 1..=3 {
            fs::write(root.join(format!("hit{index}.txt")), "needle here\n").expect("hit");
        }
        let service = SearchService::default();
        let patterns = vec!["needle".to_owned()];
        let first = service
            .page(
                &root,
                patterns.clone(),
                SearchPageOptions {
                    offset: 1,
                    max_hits: 2,
                    context_lines: 0,
                    files_only: false,
                    max_per_file: None,
                },
                None,
                None,
            )
            .expect("first page");
        assert!(first.bytes_read > 0);
        assert_eq!(first.hits.len(), 2);
        let second = service
            .page(
                &root,
                patterns,
                SearchPageOptions {
                    offset: 3,
                    max_hits: 2,
                    context_lines: 0,
                    files_only: false,
                    max_per_file: None,
                },
                None,
                None,
            )
            .expect("offset page");
        assert_eq!(second.bytes_read, 0);
        assert_eq!(second.hits.len(), 1);
        assert_eq!(second.total, first.total);
        let _ = fs::remove_dir_all(root.parent().expect("parent"));
    }

    fn synthetic_entry(root: &Path, name: &str) -> Result<SearchWalkEntry, PathBuf> {
        Ok(SearchWalkEntry {
            path: root.join(name),
            is_dir: false,
        })
    }

    #[test]
    fn synthetic_walker_open_and_metadata_failures_keep_hits_and_mark_absence_unknown() {
        let root = temp_root("synthetic-walk-open-metadata");
        fs::create_dir_all(&root).unwrap();
        let patterns = vec!["needle".to_owned(), "missing".to_owned()];
        let scan = search_with_entries(
            &root,
            &patterns,
            10,
            0,
            None,
            vec![
                synthetic_entry(&root, "hit.txt"),
                Err(root.join("walk-denied.txt")),
                synthetic_entry(&root, "denied.txt"),
                synthetic_entry(&root, "metadata.txt"),
            ],
            |path, _| match path.file_name().and_then(|name| name.to_str()) {
                Some("denied.txt") => Err(SearchOpenFailure::Open),
                Some("metadata.txt") => Err(SearchOpenFailure::Metadata),
                _ => Ok(SearchOpenedFile {
                    reader: Cursor::new(b"needle retained\n".as_slice()),
                    len: 16,
                }),
            },
        )
        .unwrap();

        assert_eq!(scan.hits.len(), 1);
        assert_eq!(scan.hits[0].hit.text, "needle retained");
        assert!(!scan.scan_complete);
        assert_eq!(
            scan.io_failures.counts[SearchIoFailureKind::Walk.index()],
            1
        );
        assert_eq!(
            scan.io_failures.counts[SearchIoFailureKind::Open.index()],
            1
        );
        assert_eq!(
            scan.io_failures.counts[SearchIoFailureKind::Metadata.index()],
            1
        );
        assert_eq!(
            scan.io_failures.counts[SearchIoFailureKind::Read.index()],
            0
        );
        assert!(scan
            .io_failures
            .examples
            .iter()
            .any(|example| example == "walk-denied.txt"));

        let page = SearchService::default().cache_scan(
            root.clone(),
            patterns,
            SearchPageOptions {
                offset: 1,
                max_hits: 10,
                context_lines: 0,
                files_only: false,
                max_per_file: None,
            },
            scan,
            None,
        );
        let output = format_search_batch_page(&page, &root);
        assert!(output.contains("search incomplete"), "{output}");
        assert!(output.contains("not confirmed absent"), "{output}");
        assert!(!output.contains("not found after full scan"), "{output}");
        let _ = fs::remove_dir_all(root.parent().expect("parent"));
    }

    #[test]
    fn single_pattern_with_io_failure_does_not_confirm_zero_hit_absence() {
        let root = temp_root("single-pattern-partial-absence");
        fs::create_dir_all(&root).unwrap();
        let patterns = vec!["needle".to_owned()];
        let scan = search_with_entries(
            &root,
            &patterns,
            10,
            0,
            None,
            vec![synthetic_entry(&root, "unreadable.txt")],
            |_path, _| -> Result<SearchOpenedFile<Cursor<&'static [u8]>>, SearchOpenFailure> {
                Err(SearchOpenFailure::Open)
            },
        )
        .unwrap();
        assert!(scan.hits.is_empty());
        assert!(!scan.scan_complete);

        let page = SearchService::default().cache_scan(
            root.clone(),
            patterns,
            SearchPageOptions {
                offset: 1,
                max_hits: 10,
                context_lines: 0,
                files_only: false,
                max_per_file: None,
            },
            scan,
            None,
        );
        let output = format_search_batch_page(&page, &root);
        assert!(output.contains("search incomplete"), "{output}");
        assert!(output.contains("not confirmed absent"), "{output}");
        assert!(!output.contains("not found after full scan"), "{output}");
        let _ = fs::remove_dir_all(root.parent().expect("parent"));
    }

    struct FillBufFailure;

    impl Read for FillBufFailure {
        fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "synthetic read failure",
            ))
        }
    }

    impl BufRead for FillBufFailure {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "synthetic fill_buf failure",
            ))
        }

        fn consume(&mut self, _amount: usize) {}
    }

    struct FailAfterBytes {
        bytes: &'static [u8],
        position: usize,
    }

    impl Read for FailAfterBytes {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            if self.position == self.bytes.len() {
                return Err(io::Error::other("synthetic mid-read failure"));
            }
            let count = buffer.len().min(self.bytes.len() - self.position);
            buffer[..count].copy_from_slice(&self.bytes[self.position..self.position + count]);
            self.position += count;
            Ok(count)
        }
    }

    #[test]
    fn fill_buf_and_mid_read_errors_are_partial_and_discard_incomplete_line() {
        let root = temp_root("synthetic-read-errors");
        fs::create_dir_all(&root).unwrap();
        let fill_scan = search_with_entries(
            &root,
            &["needle".to_owned()],
            10,
            0,
            None,
            vec![synthetic_entry(&root, "fill.txt")],
            |_path, _| {
                Ok(SearchOpenedFile {
                    reader: FillBufFailure,
                    len: 8,
                })
            },
        )
        .unwrap();
        assert!(!fill_scan.scan_complete);
        assert_eq!(
            fill_scan.io_failures.counts[SearchIoFailureKind::Read.index()],
            1
        );
        assert!(fill_scan.hits.is_empty());

        let partial = b"needle complete\npartial needle";
        let mid_read_scan = search_with_entries(
            &root,
            &["needle".to_owned()],
            10,
            0,
            None,
            vec![
                synthetic_entry(&root, "partial.txt"),
                synthetic_entry(&root, "later.txt"),
            ],
            |path, _| -> Result<SearchOpenedFile<Box<dyn BufRead>>, SearchOpenFailure> {
                match path.file_name().and_then(|name| name.to_str()) {
                    Some("partial.txt") => Ok(SearchOpenedFile {
                        reader: Box::new(BufReader::new(FailAfterBytes {
                            bytes: partial,
                            position: 0,
                        })),
                        len: partial.len() as u64,
                    }),
                    _ => Ok(SearchOpenedFile {
                        reader: Box::new(Cursor::new(b"needle after error\n".as_slice())),
                        len: 19,
                    }),
                }
            },
        )
        .unwrap();
        assert!(!mid_read_scan.scan_complete);
        assert_eq!(
            mid_read_scan.io_failures.counts[SearchIoFailureKind::Read.index()],
            1
        );
        assert_eq!(mid_read_scan.hits.len(), 2);
        assert_eq!(mid_read_scan.hits[0].hit.text, "needle complete");
        assert_eq!(mid_read_scan.hits[1].hit.text, "needle after error");
        assert!(!mid_read_scan
            .hits
            .iter()
            .any(|hit| hit.hit.text == "partial needle"));
        let _ = fs::remove_dir_all(root.parent().expect("parent"));
    }

    #[test]
    fn partial_snapshot_cursor_and_tiny_presentation_keep_incomplete_notice() {
        let root = temp_root("partial-snapshot-presentation");
        fs::create_dir_all(&root).unwrap();
        let patterns = vec!["needle".to_owned(), "missing".to_owned()];
        let scan = search_with_entries(
            &root,
            &patterns,
            10,
            0,
            None,
            vec![
                synthetic_entry(&root, "one.txt"),
                synthetic_entry(&root, "two.txt"),
                synthetic_entry(&root, "unreadable.txt"),
            ],
            |path, _| match path.file_name().and_then(|name| name.to_str()) {
                Some("unreadable.txt") => Err(SearchOpenFailure::Open),
                Some("one.txt") => Ok(SearchOpenedFile {
                    reader: Cursor::new(b"needle first\n".as_slice()),
                    len: 13,
                }),
                _ => Ok(SearchOpenedFile {
                    reader: Cursor::new(b"needle second\n".as_slice()),
                    len: 14,
                }),
            },
        )
        .unwrap();
        let service = SearchService::default();
        let options = SearchPageOptions {
            offset: 1,
            max_hits: 1,
            context_lines: 0,
            files_only: false,
            max_per_file: None,
        };
        let first = service.cache_scan(root.clone(), patterns.clone(), options, scan, None);
        assert_eq!(first.total, 2);
        assert!(first.next_cursor.is_some());
        assert!(!first.scan_complete);

        let formatted = format_search_batch_page(&first, &root);
        assert!(formatted.contains("search incomplete"), "{formatted}");
        assert!(formatted.contains("not confirmed absent"), "{formatted}");
        assert!(
            !formatted.contains("not found after full scan"),
            "{formatted}"
        );

        let intermediate_budget = format_minimal_search_presentation(&first).len();
        let intermediate = first.present(intermediate_budget, &root);
        assert_eq!(intermediate.delivered_records, 0);
        assert!(intermediate.text.len() <= intermediate_budget);
        assert!(!intermediate.complete);
        assert!(intermediate.oversized_record);
        assert!(intermediate.text.contains("search incomplete"));
        assert!(intermediate.text.contains("pass \"cursor\""));
        assert!(std::str::from_utf8(intermediate.text.as_bytes()).is_ok());

        let tiny = first.present(1, &root);
        assert_eq!(tiny.delivered_records, 0);
        assert!(!tiny.complete);
        assert!(tiny.oversized_record);
        assert!(
            tiny.text.len() > 1,
            "mandatory warning/cursor markers may overrun the budget"
        );
        assert!(std::str::from_utf8(tiny.text.as_bytes()).is_ok());
        assert!(tiny.text.contains("search incomplete"), "{}", tiny.text);
        assert!(tiny.text.contains("pass \"cursor\""), "{}", tiny.text);
        assert!(
            !tiny.text.contains("not found after full scan"),
            "{}",
            tiny.text
        );

        let cursor = first.next_cursor.as_deref().unwrap();
        let second = service
            .page(&root, patterns, options, Some(cursor), None)
            .unwrap();
        assert_eq!(second.first, 2);
        assert_eq!(second.hits[0].hit.text, "needle second");
        assert!(second.next_cursor.is_none());
        let second_text = format_search_batch_page(&second, &root);
        assert!(second_text.contains("search incomplete"), "{second_text}");
        assert!(
            !second_text.contains("not found after full scan"),
            "{second_text}"
        );
        let _ = fs::remove_dir_all(root.parent().expect("parent"));
    }

    #[test]
    fn partial_zero_hit_snapshot_present_keeps_incomplete_notice() {
        let root = temp_root("partial-zero-hit-presentation");
        fs::create_dir_all(&root).unwrap();
        let patterns = vec!["needle".to_owned()];
        let scan = search_with_entries(
            &root,
            &patterns,
            10,
            0,
            None,
            vec![synthetic_entry(&root, "unreadable.txt")],
            |_path, _| -> Result<SearchOpenedFile<Cursor<&'static [u8]>>, SearchOpenFailure> {
                Err(SearchOpenFailure::Open)
            },
        )
        .unwrap();
        let page = SearchService::default().cache_scan(
            root.clone(),
            patterns,
            SearchPageOptions {
                offset: 1,
                max_hits: 10,
                context_lines: 0,
                files_only: false,
                max_per_file: None,
            },
            scan,
            None,
        );
        assert_eq!(page.total, 0);
        let presented = page.present(1, &root);
        assert!(!presented.complete);
        assert!(presented.oversized_record);
        assert!(presented.text.contains("search incomplete"));
        assert!(presented.text.contains("not confirmed absent"));
        assert!(!presented.text.contains("not found after full scan"));
        assert!(std::str::from_utf8(presented.text.as_bytes()).is_ok());
        let _ = fs::remove_dir_all(root.parent().expect("parent"));
    }

    #[test]
    fn tool_registry_presents_an_injected_partial_search_snapshot() {
        use crate::tools::{PresentationBudget, ToolRegistry};
        use crate::OperatingMode;

        let root = temp_root("tool-registry-partial-search");
        fs::create_dir_all(&root).unwrap();
        let canonical_root = fs::canonicalize(&root).unwrap();
        let patterns = vec!["needle".to_owned(), "missing".to_owned()];
        let scan = search_with_entries(
            &canonical_root,
            &patterns,
            10,
            0,
            None,
            vec![
                synthetic_entry(&canonical_root, "one.txt"),
                synthetic_entry(&canonical_root, "two.txt"),
                synthetic_entry(&canonical_root, "three.txt"),
                synthetic_entry(&canonical_root, "unreadable.txt"),
            ],
            |path, _| match path.file_name().and_then(|name| name.to_str()) {
                Some("unreadable.txt") => Err(SearchOpenFailure::Open),
                Some("one.txt") => Ok(SearchOpenedFile {
                    reader: Cursor::new(b"needle one\n".as_slice()),
                    len: 11,
                }),
                Some("two.txt") => Ok(SearchOpenedFile {
                    reader: Cursor::new(b"needle two\n".as_slice()),
                    len: 11,
                }),
                _ => Ok(SearchOpenedFile {
                    reader: Cursor::new(b"needle three\n".as_slice()),
                    len: 13,
                }),
            },
        )
        .unwrap();

        let mut registry = ToolRegistry::default();
        let first = Arc::get_mut(&mut registry.services)
            .expect("registry has a unique service bundle")
            .search
            .cache_scan(
                canonical_root,
                patterns.clone(),
                SearchPageOptions {
                    offset: 1,
                    max_hits: 1,
                    context_lines: 0,
                    files_only: false,
                    max_per_file: None,
                },
                scan,
                None,
            );
        let cursor = first.next_cursor.expect("first page has continuation");
        let arguments = serde_json::json!({
            "path": ".",
            "patterns": patterns,
            "max_hits": 1,
            "cursor": cursor,
        })
        .to_string();
        let prepared =
            registry.prepare_invocation(OperatingMode::Auto, &root, "search", &arguments);
        let outcome =
            registry.execute_prepared_with_cancellation_and_progress(&prepared, None, |_| {});
        assert!(outcome.result.success, "{}", outcome.result.output);
        assert!(
            outcome.result.output.contains("search incomplete"),
            "{}",
            outcome.result.output
        );
        assert!(
            outcome.result.output.contains("not confirmed absent"),
            "{}",
            outcome.result.output
        );

        let presentation = outcome
            .receipt
            .presentation
            .as_ref()
            .expect("search provides its structured presentation")
            .present(PresentationBudget { max_bytes: 1 });
        assert_eq!(presentation.delivered_records, 0);
        assert!(presentation.oversized_record);
        assert!(presentation.text.contains("search incomplete"));
        assert!(presentation.text.contains("pass \"cursor\""));
        assert!(!presentation.text.contains("not found after full scan"));
        let _ = fs::remove_dir_all(root.parent().expect("parent"));
    }

    #[test]
    fn work_limit_hit_cap_and_io_failure_are_reported_together() {
        let root = temp_root("combined-search-limits");
        fs::create_dir_all(&root).unwrap();
        let entries = (0..=MAX_SEARCH_SCAN_FILES)
            .map(|index| synthetic_entry(&root, &format!("file-{index:04}.txt")))
            .collect::<Vec<_>>();
        let scan = search_with_entries(
            &root,
            &["common".to_owned(), "rare".to_owned()],
            1,
            0,
            None,
            entries,
            |path, _| match path.file_name().and_then(|name| name.to_str()) {
                Some("file-0000.txt" | "file-0001.txt") => Ok(SearchOpenedFile {
                    reader: Cursor::new(b"common\n".to_vec()),
                    len: 7,
                }),
                Some("file-0002.txt") => Err(SearchOpenFailure::Open),
                _ => Ok(SearchOpenedFile {
                    reader: Cursor::new(Vec::<u8>::new()),
                    len: 0,
                }),
            },
        )
        .unwrap();

        assert!(scan.capped);
        assert!(scan.work_limited);
        assert!(!scan.scan_complete);
        assert_eq!(scan.hits.len(), 1);
        assert_eq!(scan.coverage[0].omitted, 1);
        assert_eq!(
            scan.io_failures.counts[SearchIoFailureKind::Open.index()],
            1
        );

        let page = SearchService::default().cache_scan(
            root.clone(),
            vec!["common".to_owned(), "rare".to_owned()],
            SearchPageOptions {
                offset: 1,
                max_hits: 1,
                context_lines: 0,
                files_only: false,
                max_per_file: None,
            },
            scan,
            None,
        );
        let output = format_search_batch_page(&page, &root);
        assert!(output.contains("work budget exhausted"), "{output}");
        assert!(output.contains("I/O failure"), "{output}");
        assert!(output.contains("1 additional matches omitted"), "{output}");
        assert_eq!(
            page.total, 1,
            "I/O failures must not rewrite the retained hit count"
        );
        let _ = fs::remove_dir_all(root.parent().expect("parent"));
    }

    #[test]
    fn io_failure_counts_saturate_and_example_paths_stay_bounded() {
        let root = temp_root("bounded-io-summary");
        let mut summary = SearchIoSummary::default();
        let long_path = root.join(format!("{}\nfile.txt", "界".repeat(100)));
        for index in 0..(usize::from(u16::MAX) + 10) {
            let path = if index == 0 {
                long_path.clone()
            } else {
                root.join(format!("failure-{index}.txt"))
            };
            summary.record(SearchIoFailureKind::Open, &root, &path);
        }

        assert_eq!(summary.counts[SearchIoFailureKind::Open.index()], u16::MAX);
        assert_eq!(summary.total(), u32::from(u16::MAX));
        assert_eq!(summary.examples.len(), MAX_SEARCH_IO_EXAMPLES);
        assert!(summary
            .examples
            .iter()
            .all(|example| example.len() <= MAX_SEARCH_IO_EXAMPLE_BYTES));
        assert!(!summary.examples[0].contains('\n'));
        assert!(summary.category_counts().contains("open 65535"));
    }

    #[test]
    fn cancelled_fresh_scan_still_returns_cancelled() {
        let root = temp_root("cancelled-fresh-search");
        fs::create_dir_all(&root).unwrap();
        let cancellation = CancellationToken::default();
        cancellation.cancel();
        let error = SearchService::default()
            .page(
                &root,
                vec!["needle".to_owned()],
                SearchPageOptions {
                    offset: 1,
                    max_hits: 10,
                    context_lines: 0,
                    files_only: false,
                    max_per_file: None,
                },
                None,
                Some(&cancellation),
            )
            .unwrap_err();

        assert!(matches!(error.error, ToolError::Cancelled));
        let _ = fs::remove_dir_all(root.parent().expect("parent"));
    }

    #[test]
    fn ignore_walk_adapter_preserves_nested_error_path_in_relative_sample() {
        let root = temp_root("nested-walker-error-path");
        fs::create_dir_all(&root).unwrap();
        let denied_path = root.join("nested").join("blocked.txt");
        let error = ignore::Error::WithDepth {
            depth: 2,
            err: Box::new(ignore::Error::WithPath {
                path: denied_path,
                err: Box::new(ignore::Error::Io(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "synthetic walker failure",
                ))),
            }),
        };
        let walker_event = map_search_walk_entry(Err(error), &root);
        let scan = search_with_entries(
            &root,
            &["needle".to_owned()],
            10,
            0,
            None,
            vec![walker_event],
            |_path, _| -> Result<SearchOpenedFile<Cursor<&'static [u8]>>, SearchOpenFailure> {
                unreachable!("walker failure does not open a file")
            },
        )
        .unwrap();

        assert!(!scan.scan_complete);
        assert_eq!(
            scan.io_failures.counts[SearchIoFailureKind::Walk.index()],
            1
        );
        let expected_example = Path::new("nested")
            .join("blocked.txt")
            .to_string_lossy()
            .into_owned();
        assert!(scan
            .io_failures
            .examples
            .iter()
            .any(|example| example == &expected_example));
        let _ = fs::remove_dir_all(root.parent().expect("parent"));
    }

    #[test]
    fn a_pattern_with_a_line_break_is_rejected_instead_of_never_matching() {
        for pattern in ["one\ntwo", "one\r\ntwo", "one\rtwo"] {
            let error = validate_patterns(&[pattern.to_owned()]).unwrap_err();
            assert!(
                matches!(&error, ToolError::InvalidInput { message }
                    if message.contains("single lines") && message.contains("one line")),
                "{error:?}"
            );
        }
        assert!(validate_patterns(&["one two".to_owned()]).is_ok());
    }

    #[test]
    fn an_explicit_file_root_is_searched_even_when_directory_scans_skip_its_kind() {
        let root = temp_root("explicit-root-file");
        fs::create_dir_all(&root).expect("root");
        for name in ["Cargo.lock", "app.js.map", "app.min.js"] {
            fs::write(root.join(name), "needle here\n").expect("fixture");
        }
        let directory = formatted_search(&root, &["needle"]);
        assert!(
            directory.contains("no matches after full scan"),
            "{directory}"
        );
        for name in ["Cargo.lock", "app.js.map", "app.min.js"] {
            let file = formatted_search(&root.join(name), &["needle"]);
            assert!(file.contains("1: needle here"), "{name}: {file}");
        }
        let _ = fs::remove_dir_all(root.parent().expect("parent"));
    }

    #[test]
    fn the_skip_footer_is_only_on_results_without_hits() {
        let root = temp_root("skip-footer");
        fs::create_dir_all(&root).expect("root");
        fs::write(root.join("a.txt"), "needle\n").expect("fixture");
        let hit = formatted_search(&root, &["needle"]);
        assert!(!hit.contains("[skipped"), "{hit}");
        let miss = formatted_search(&root, &["absent"]);
        assert!(miss.contains(SEARCH_SKIP_FOOTER), "{miss}");
        let page = SearchPage {
            hits: vec![SearchHit {
                path: root.join("a.txt"),
                line: 1,
                text: "needle".into(),
            }],
            total_seen: 1,
            truncated: false,
        };
        assert!(!format_search_page(&page, &root).contains("[skipped"));
        let _ = fs::remove_dir_all(root.parent().expect("parent"));
    }

    /// The footer names `.gitignore` only inside a git repository because that
    /// is the only place the walker honors it.
    #[test]
    fn the_footer_claims_gitignore_only_where_the_walker_honors_it() {
        let root = temp_root("footer-gitignore");
        fs::create_dir_all(&root).expect("root");
        fs::write(root.join(".gitignore"), "ignored.txt\n").expect("gitignore");
        fs::write(root.join("ignored.txt"), "needle\n").expect("ignored");
        fs::write(root.join("hidden-by-ignore.txt"), "needle\n").expect("ignore-file");
        fs::write(root.join(".ignore"), "hidden-by-ignore.txt\n").expect("ignore");
        // Not a repository: `.gitignore` is not honored, `.ignore` is.
        let outside = formatted_search(&root, &["needle"]);
        assert!(outside.contains("ignored.txt"), "{outside}");
        assert!(!outside.contains("hidden-by-ignore.txt"), "{outside}");
        fs::create_dir_all(root.join(".git")).expect("git");
        let inside = formatted_search(&root, &["needle"]);
        assert!(!inside.contains("ignored.txt"), "{inside}");
        let miss = formatted_search(&root, &["absent"]);
        assert!(miss.contains(SEARCH_SKIP_FOOTER), "{miss}");
        let _ = fs::remove_dir_all(root.parent().expect("parent"));
    }

    #[test]
    fn a_miss_names_a_spelling_that_differs_only_in_case() {
        let root = temp_root("case-variant");
        fs::create_dir_all(&root).expect("root");
        fs::write(root.join("a.rs"), "// intro\nstruct SearchService;\nação\n").expect("fixture");
        // A single pattern gets the hits of the spelling that occurs.
        let single = formatted_search(&root, &["searchservice"]);
        assert!(
            single.starts_with("[`searchservice` not found; showing `SearchService`"),
            "{single}"
        );
        assert!(single.contains("2: struct SearchService;"), "{single}");
        let unicode = formatted_search(&root, &["AÇÃO"]);
        assert!(unicode.contains("showing `ação`"), "{unicode}");
        assert!(unicode.contains("3: ação"), "{unicode}");
        // Per absent pattern, and nothing for a pattern that is truly absent
        // or that has hits.
        let multiple = formatted_search(&root, &["SEARCHSERVICE", "intro", "nothing"]);
        assert_eq!(multiple.matches("case-sensitive").count(), 1, "{multiple}");
        assert!(
            multiple.contains("pattern 1 `SEARCHSERVICE`: not found after full scan [note:"),
            "{multiple}"
        );
        assert!(!formatted_search(&root, &["nothing"]).contains("case-sensitive"));
        assert!(!formatted_search(&root, &["12345"]).contains("case-sensitive"));
        let _ = fs::remove_dir_all(root.parent().expect("parent"));
    }

    #[test]
    fn the_case_recheck_adds_nothing_when_the_scan_was_not_complete() {
        let root = temp_root("case-variant-incomplete");
        fs::create_dir_all(&root).expect("root");
        fs::write(root.join("a.txt"), "Needle\n").expect("fixture");
        let patterns = vec!["needle".to_owned()];
        let mut scan = search_with_walker(&root, &patterns, 10, 0, None, None).expect("scan");
        scan.work_limited = true;
        note_case_variants(&root, &patterns, &mut scan, None, None).expect("recheck");
        assert!(scan.coverage[0].case_variant.is_none());
        scan.work_limited = false;
        note_case_variants(&root, &patterns, &mut scan, None, None).expect("recheck");
        assert!(scan.coverage[0].case_variant.is_some());
        let _ = fs::remove_dir_all(root.parent().expect("parent"));
    }

    #[test]
    fn case_recheck_respects_glob_filter() {
        let root = temp_root("case-variant-glob");
        fs::create_dir_all(&root).expect("root");
        fs::write(root.join("notes.txt"), "Needle\n").expect("txt fixture");
        fs::write(root.join("code.rs"), "other\n").expect("rs fixture");
        let filter = compile_glob(&root, "*.rs").expect("glob");
        let patterns = vec!["needle".to_owned()];
        let variants = find_case_variants(
            &root,
            &patterns,
            &[0],
            None,
            Duration::from_secs(10),
            Some(&filter),
        )
        .expect("recheck");
        assert!(
            variants.is_empty(),
            "case recheck must ignore hits outside the active glob filter: {variants:?}"
        );
        let all = find_case_variants(&root, &patterns, &[0], None, Duration::from_secs(10), None)
            .expect("unfiltered");
        assert_eq!(all.len(), 1);
        let _ = fs::remove_dir_all(root.parent().expect("parent"));
    }

    #[test]
    fn the_case_recheck_is_bounded_by_a_wall_clock_budget_and_by_cancellation() {
        let root = temp_root("case-variant-budget");
        fs::create_dir_all(&root).expect("root");
        fs::write(root.join("a.txt"), "Needle\n").expect("fixture");
        let patterns = vec!["needle".to_owned()];
        let run = |budget, cancellation: Option<&CancellationToken>| {
            find_case_variants(&root, &patterns, &[0], cancellation, budget, None)
        };
        assert_eq!(run(Duration::from_secs(10), None).unwrap().len(), 1);
        // Out of time: nothing, not a partial answer.
        assert!(run(Duration::ZERO, None).unwrap().is_empty());
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(matches!(
            run(Duration::from_secs(10), Some(&cancelled)),
            Err(ToolExecutionError {
                error: ToolError::Cancelled,
                ..
            })
        ));
        // Repetitive lines that nearly match cost about one pass, not a
        // quadratic one.
        fs::write(
            root.join("a.txt"),
            format!("{}\n", "aaaaaaaaab".repeat(200_000)),
        )
        .expect("long");
        let nearly = vec!["aaaaaaaaac".to_owned()];
        let started = Instant::now();
        let none =
            find_case_variants(&root, &nearly, &[0], None, Duration::from_secs(30), None).unwrap();
        assert!(none.is_empty());
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        let _ = fs::remove_dir_all(root.parent().expect("parent"));
    }

    #[test]
    fn ascii_and_unicode_case_matching_agree_and_return_the_spelling_found() {
        for (line, pattern, expected) in [
            (
                "let SearchService = 1;",
                "searchservice",
                Some("SearchService"),
            ),
            ("xxNEEDLE", "needle", Some("NEEDLE")),
            ("needl", "needle", None),
            ("ação AÇÃO", "açÃo", Some("ação")),
            ("é ÉÉ", "éé", Some("ÉÉ")),
            ("aaab", "aaac", None),
        ] {
            let needle = CaseNeedle::new(0, pattern);
            assert_eq!(needle.find_in(line), expected, "{line} / {pattern}");
        }
    }

    #[test]
    fn a_hit_on_a_very_long_line_is_windowed_around_the_match() {
        let root = temp_root("long-line-window");
        fs::create_dir_all(&root).expect("root");
        let line = format!("{}needle{}", "a".repeat(20_000), "b".repeat(20_000));
        fs::write(root.join("min.txt"), format!("{line}\nshort needle\n")).expect("fixture");
        let output = formatted_search(&root, &["needle"]);
        assert!(output.contains(&format!("{}needle{}", "a".repeat(256), "b".repeat(256))));
        assert!(!output.contains(&"a".repeat(257)), "window must stay small");
        assert!(output.contains("[truncated 19744 bytes] "), "{output}");
        assert!(output.contains("\n[truncated 19744 bytes]\n"), "{output}");
        assert!(output.contains(": short needle"), "{output}");
        assert!(output.len() < 2048, "{}", output.len());
        // A line under the limit is never windowed.
        let patterns = vec!["needle".to_owned()];
        let short = "x".repeat(MAX_HIT_TEXT_BYTES - 6) + "needle";
        assert_eq!(bound_hit_text(&short, &patterns, &[0]), short);
        let _ = fs::remove_dir_all(root.parent().expect("parent"));
    }

    #[test]
    fn case_variant_retry_uses_raw_spelling_over_80_chars_and_tabs_preserving_bytes_read() {
        let root = temp_root("raw-case-variant");
        fs::create_dir_all(&root).expect("root");
        let long_mixed = format!("Prefix\t{}", "AaBbCcDdEeFfGgHhIiJj".repeat(5));
        fs::write(root.join("code.txt"), format!("{long_mixed}\n")).expect("write");
        let query = long_mixed.to_ascii_lowercase();
        let page = SearchService::default()
            .page(
                &root,
                vec![query],
                SearchPageOptions {
                    offset: 1,
                    max_hits: 10,
                    context_lines: 0,
                    files_only: false,
                    max_per_file: None,
                },
                None,
                None,
            )
            .expect("auto-retry should match unsanitized >80-char spelling");
        assert_eq!(page.hits.len(), 1);
        assert!(page.bytes_read > long_mixed.len() as u64, "{}", page.bytes_read);
        let _ = fs::remove_dir_all(root.parent().expect("parent"));
    }

    #[test]
    fn measure_search_batch_hits_len_matches_format_exactly_across_all_prefixes() {
        let root = temp_root("measure-prefix-parity");
        fs::create_dir_all(&root).expect("root");
        let f1 = root.join("a.rs");
        let f2 = root.join("b.rs");
        let mk_ctx = |ln: usize| vec![Arc::new((ln.saturating_sub(1), "ctx before".to_owned()))];
        let hits = vec![
            MatchedSearchHit {
                hit: SearchHit {
                    path: f1.clone(),
                    line: 2,
                    text: "match one alpha".into(),
                },
                pattern_index: 0,
                context: mk_ctx(2),
            },
            MatchedSearchHit {
                hit: SearchHit {
                    path: f1,
                    line: 5,
                    text: "match two beta and alpha".into(),
                },
                pattern_index: 1,
                context: mk_ctx(5),
            },
            MatchedSearchHit {
                hit: SearchHit {
                    path: f2,
                    line: 10,
                    text: "match three alpha".into(),
                },
                pattern_index: 0,
                context: mk_ctx(10),
            },
        ];
        let page = SearchBatchPage {
            context_lines: 1,
            files_only: false,
            suppressed_per_file: HashMap::new(),
            hits,
            patterns: Arc::new(vec!["alpha".into(), "beta".into()]),
            first: 1,
            total: 5,
            capped: true,
            scan_complete: true,
            work_limited: false,
            unsearched_files: 0,
            coverage: Arc::new(vec![
                SearchPatternCoverage {
                    observed: 2,
                    retained: 2,
                    omitted: 0,
                    case_variant: None,
                },
                SearchPatternCoverage {
                    observed: 1,
                    retained: 1,
                    omitted: 0,
                    case_variant: None,
                },
            ]),
            io_failures: Arc::new(SearchIoSummary::default()),
            next_cursor: Some("search-1:4".into()),
            snapshot_id: "search-1".into(),
            dependency: DependencyObservation {
                path: root.clone(),
                stamp: FastStamp {
                    kind: DependencyKind::Directory,
                    len: 0,
                    modified_nanos: None,
                    file_id: None,
                    operation_digest: None,
                },
            },
            bytes_read: 100,
        };
        for count in 0..=page.hits.len() {
            let next = page.first.saturating_add(count);
            let next_cursor =
                (next <= page.total).then(|| format!("{}:{next:x}", page.snapshot_id));
            let formatted = format_search_batch_hits(
                &page,
                &page.hits[..count],
                next_cursor.as_deref(),
                &root,
            );
            let measured = measure_search_batch_hits_len(&page, count, &root);
            assert_eq!(measured, formatted.len(), "count={count}\n{formatted}");
        }

        // Legend-active multi-pattern page including the exact `legend_len == repeated_bytes - 1`
        // boundary (`legend_len` = (13+1+11) + (13+1+10) = 49, `repeated_bytes` = 2*(11+2) + 2*(10+2) = 50).
        let p0 = "aaaaaaaaaaa";
        let p1 = "bbbbbbbbbb";
        let legend_hits = vec![
            MatchedSearchHit {
                hit: SearchHit {
                    path: root.join("c.rs"),
                    line: 1,
                    text: format!("one {p0}"),
                },
                pattern_index: 0,
                context: Vec::new(),
            },
            MatchedSearchHit {
                hit: SearchHit {
                    path: root.join("c.rs"),
                    line: 2,
                    text: format!("two {p0}"),
                },
                pattern_index: 0,
                context: Vec::new(),
            },
            MatchedSearchHit {
                hit: SearchHit {
                    path: root.join("c.rs"),
                    line: 3,
                    text: format!("three {p1}"),
                },
                pattern_index: 1,
                context: Vec::new(),
            },
            MatchedSearchHit {
                hit: SearchHit {
                    path: root.join("c.rs"),
                    line: 4,
                    text: format!("four {p1}"),
                },
                pattern_index: 1,
                context: Vec::new(),
            },
        ];
        let legend_page = SearchBatchPage {
            context_lines: 0,
            files_only: false,
            suppressed_per_file: HashMap::new(),
            hits: legend_hits,
            patterns: Arc::new(vec![p0.into(), p1.into()]),
            first: 1,
            total: 4,
            capped: false,
            scan_complete: true,
            work_limited: false,
            unsearched_files: 0,
            coverage: Arc::new(vec![
                SearchPatternCoverage {
                    observed: 2,
                    retained: 2,
                    omitted: 0,
                    case_variant: None,
                },
                SearchPatternCoverage {
                    observed: 2,
                    retained: 2,
                    omitted: 0,
                    case_variant: None,
                },
            ]),
            io_failures: Arc::new(SearchIoSummary::default()),
            next_cursor: None,
            snapshot_id: "search-2".into(),
            dependency: page.dependency.clone(),
            bytes_read: 100,
        };
        for count in 0..=legend_page.hits.len() {
            let next = legend_page.first.saturating_add(count);
            let next_cursor = (next <= legend_page.total)
                .then(|| format!("{}:{next:x}", legend_page.snapshot_id));
            let formatted = format_search_batch_hits(
                &legend_page,
                &legend_page.hits[..count],
                next_cursor.as_deref(),
                &root,
            );
            let measured = measure_search_batch_hits_len(&legend_page, count, &root);
            assert_eq!(
                measured,
                formatted.len(),
                "legend count={count}\n{formatted}"
            );
        }

        // Single-pattern `case_variant` page.
        let variant_page = SearchBatchPage {
            context_lines: 0,
            files_only: false,
            suppressed_per_file: HashMap::new(),
            hits: vec![MatchedSearchHit {
                hit: SearchHit {
                    path: root.join("d.rs"),
                    line: 7,
                    text: "struct Alpha;".into(),
                },
                pattern_index: 0,
                context: Vec::new(),
            }],
            patterns: Arc::new(vec!["alpha".into()]),
            first: 1,
            total: 1,
            capped: false,
            scan_complete: true,
            work_limited: false,
            unsearched_files: 0,
            coverage: Arc::new(vec![SearchPatternCoverage {
                observed: 0,
                retained: 1,
                omitted: 0,
                case_variant: Some(CaseVariant {
                    path: root.join("d.rs"),
                    line: 7,
                    spelling: "Alpha".into(),
                    raw_spelling: "Alpha".into(),
                }),
            }]),
            io_failures: Arc::new(SearchIoSummary::default()),
            next_cursor: None,
            snapshot_id: "search-3".into(),
            dependency: page.dependency,
            bytes_read: 50,
        };
        for count in 0..=variant_page.hits.len() {
            let next = variant_page.first.saturating_add(count);
            let next_cursor = (next <= variant_page.total)
                .then(|| format!("{}:{next:x}", variant_page.snapshot_id));
            let formatted = format_search_batch_hits(
                &variant_page,
                &variant_page.hits[..count],
                next_cursor.as_deref(),
                &root,
            );
            let measured = measure_search_batch_hits_len(&variant_page, count, &root);
            assert_eq!(
                measured,
                formatted.len(),
                "variant count={count}\n{formatted}"
            );
        }

        let _ = fs::remove_dir_all(root.parent().expect("parent"));
    }

    #[test]
    fn wave_b_files_only_max_per_file_and_isolated_vs_block_format() {
        let root = temp_root("wave-b-search");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("a.rs"), "needle 1\nmiddle\nneedle 2\nother\nneedle 3\n").unwrap();
        fs::write(root.join("b.rs"), "needle solo\n").unwrap();
        let service = SearchService::default();

        // Isolated hits stay compact `N: text`.
        let isolated = service
            .page(
                &root,
                vec!["needle".into()],
                SearchPageOptions {
                    offset: 1,
                    max_hits: 20,
                    context_lines: 0,
                    files_only: false,
                    max_per_file: None,
                },
                None,
                None,
            )
            .unwrap();
        let iso_text = format_search_batch_page(&isolated, &root);
        assert!(iso_text.contains("1: needle 1\n3: needle 2\n5: needle 3"), "{iso_text}");
        assert!(iso_text.contains("1: needle solo"), "{iso_text}");

        // files_only returns one line per matching file with hit counts.
        let files = service
            .page(
                &root,
                vec!["needle".into(), "other".into()],
                SearchPageOptions {
                    offset: 1,
                    max_hits: 20,
                    context_lines: 0,
                    files_only: true,
                    max_per_file: None,
                },
                None,
                None,
            )
            .unwrap();
        let files_text = format_search_batch_page(&files, &root);
        assert!(!files_text.contains("[pattern "), "files_only must omit pattern legend: {files_text}");
        assert!(files_text.contains("a.rs (4 hits)"), "{files_text}");
        assert!(files_text.contains("b.rs (1 hit)"), "{files_text}");

        // max_per_file caps hits per file and reports suppressed count.
        let capped = service
            .page(
                &root,
                vec!["needle".into()],
                SearchPageOptions {
                    offset: 1,
                    max_hits: 20,
                    context_lines: 0,
                    files_only: false,
                    max_per_file: Some(1),
                },
                None,
                None,
            )
            .unwrap();
        let capped_text = format_search_batch_page(&capped, &root);
        assert!(capped_text.contains("1: needle 1"), "{capped_text}");
        assert!(capped_text.contains("[+2 more hits in file]"), "{capped_text}");
        assert!(!capped_text.contains("needle 2"), "{capped_text}");
        assert!(capped_text.contains("1: needle solo"), "{capped_text}");

        let _ = fs::remove_dir_all(root.parent().expect("parent"));
    }
}
