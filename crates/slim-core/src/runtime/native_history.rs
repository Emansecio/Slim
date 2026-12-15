use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

#[cfg(unix)]
use std::os::unix::fs::MetadataExt as UnixMetadataExt;

use super::*;
use crate::session::{DurableEntryRole, DurableRecord, PreflightStatus};

const DEFAULT_RECALL_LIMIT: usize = 6;
const MAX_RECALL_LIMIT: usize = 20;
const MAX_RECALL_OUTPUT_BYTES: usize = 8 * 1024;
const MAX_SNIPPET_CHARS: usize = 1200;
const MAX_HISTORY_ARCHIVE_CACHE: usize = 4;

#[derive(Clone, Debug, Eq, PartialEq)]
struct ArchiveCacheStamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    dev_ino_ctime: (u64, u64, i64, i64),
}

impl ArchiveCacheStamp {
    fn of(path: &Path) -> std::io::Result<Self> {
        let meta = std::fs::metadata(path)?;
        Ok(Self {
            len: meta.len(),
            modified: meta.modified().ok(),
            #[cfg(unix)]
            dev_ino_ctime: (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()),
        })
    }
}

struct CachedRecallEntry {
    role: DurableEntryRole,
    content: String,
}

struct CachedArchive {
    canonical_path: PathBuf,
    stamp: ArchiveCacheStamp,
    entries: Arc<Vec<CachedRecallEntry>>,
}

fn history_archive_cache() -> &'static Mutex<VecDeque<CachedArchive>> {
    static CACHE: OnceLock<Mutex<VecDeque<CachedArchive>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(VecDeque::with_capacity(MAX_HISTORY_ARCHIVE_CACHE)))
}

static HISTORY_ARCHIVE_PARSES: AtomicU64 = AtomicU64::new(0);

fn load_recall_entries(archive_path: &Path) -> Result<Arc<Vec<CachedRecallEntry>>, String> {
    let canonical = std::fs::canonicalize(archive_path)
        .map_err(|error| format!("history_recall could not read session archive: {error}"))?;
    let stamp = ArchiveCacheStamp::of(&canonical)
        .map_err(|error| format!("history_recall could not read session archive: {error}"))?;
    if let Ok(mut guard) = history_archive_cache().lock() {
        if let Some(pos) = guard
            .iter()
            .position(|entry| entry.canonical_path == canonical && entry.stamp == stamp)
        {
            if let Some(hit) = guard.remove(pos) {
                let entries = Arc::clone(&hit.entries);
                guard.push_back(hit);
                return Ok(entries);
            }
        }
    }

    let preflight = crate::session::preflight_session(&canonical)
        .map_err(|error| format!("history_recall could not read session archive: {error}"))?;
    match &preflight.status {
        PreflightStatus::Healthy | PreflightStatus::TornTail { .. } => {}
        PreflightStatus::Invalid { message } => {
            return Err(format!(
                "history_recall cannot read session archive: {message}"
            ));
        }
        PreflightStatus::UnsupportedSchema { schema_version } => {
            return Err(format!(
                "history_recall does not support session schema version {schema_version}"
            ));
        }
    }
    HISTORY_ARCHIVE_PARSES.fetch_add(1, Ordering::Relaxed);
    let entries: Arc<Vec<CachedRecallEntry>> = Arc::new(
        preflight
            .records
            .into_iter()
            .filter_map(|record| match record {
                DurableRecord::Entry { entry, .. } => Some(CachedRecallEntry {
                    role: entry.role,
                    content: entry.content,
                }),
                _ => None,
            })
            .collect(),
    );
    if let Ok(after_stamp) = ArchiveCacheStamp::of(&canonical) {
        if after_stamp == stamp {
            if let Ok(mut guard) = history_archive_cache().lock() {
                guard.retain(|entry| entry.canonical_path != canonical);
                if guard.len() >= MAX_HISTORY_ARCHIVE_CACHE {
                    guard.pop_front();
                }
                guard.push_back(CachedArchive {
                    canonical_path: canonical,
                    stamp,
                    entries: Arc::clone(&entries),
                });
            }
        }
    }
    Ok(entries)
}

pub(super) fn history_recall_definition() -> Value {
    serde_json::json!({
        "name": "history_recall",
        "description": "Search (query, AND words) or read (from_entry) earlier pre-compaction/pruned messages from the session archive.",
        "input_schema": {
            "type": "object",
            "properties": {
                "query": {"type": "string"},
                "from_entry": {"type": "integer", "minimum": 0},
                "limit": {"type": "integer", "minimum": 1, "maximum": 20, "default": 6}
            },
            "additionalProperties": false
        }
    })
}

pub(super) fn run_history_recall_from_archive(
    archive_path: Option<&Path>,
    arguments: &str,
) -> Result<String, String> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Arguments {
        #[serde(default)]
        query: Option<String>,
        #[serde(default)]
        from_entry: Option<usize>,
        #[serde(default = "default_recall_limit")]
        limit: usize,
    }
    fn default_recall_limit() -> usize {
        DEFAULT_RECALL_LIMIT
    }

    let args: Arguments = serde_json::from_str(arguments)
        .map_err(|_| "history_recall expects optional query, from_entry, and limit".to_owned())?;
    let limit = args.limit.clamp(1, MAX_RECALL_LIMIT);
    let archive_path = archive_path
        .ok_or_else(|| "history_recall archive is unavailable in this session".to_owned())?;
    let entries = load_recall_entries(archive_path)?;
    let total = entries.len();
    let start = args.from_entry.unwrap_or(0).min(total);
    let terms: Vec<String> = args
        .query
        .as_deref()
        .map(|q| {
            q.split_whitespace()
                .filter(|term| !term.is_empty())
                .map(str::to_lowercase)
                .collect()
        })
        .unwrap_or_default();
    let terms_all_ascii = terms.iter().all(|term| term.is_ascii());
    let mut matches = Vec::new();
    let mut total_bytes = 0usize;
    for (idx, entry) in entries.iter().enumerate().skip(start) {
        let content = entry.content.as_str();
        let role = &entry.role;
        if !terms.is_empty() {
            if terms_all_ascii {
                if !terms
                    .iter()
                    .all(|term| contains_ascii_case_insensitive(content, term.as_bytes()))
                {
                    continue;
                }
            } else {
                let lowered = content.to_lowercase();
                if !terms.iter().all(|term| lowered.contains(term.as_str())) {
                    continue;
                }
            }
        }
        let snippet = truncate_snippet(content, MAX_SNIPPET_CHARS);
        let role_label = match role {
            DurableEntryRole::User => "user",
            DurableEntryRole::Assistant => "assistant",
            DurableEntryRole::Tool => "tool",
        };
        let entry_json = serde_json::json!({
            "entry": idx,
            "role": role_label,
            "content": snippet,
        });
        let est = entry_json.to_string().len();
        if !matches.is_empty() && total_bytes.saturating_add(est) > MAX_RECALL_OUTPUT_BYTES {
            break;
        }
        total_bytes = total_bytes.saturating_add(est);
        matches.push(entry_json);
        if matches.len() >= limit {
            break;
        }
    }
    let payload = serde_json::json!({
        "total_entries": total,
        "returned": matches.len(),
        "entries": matches,
    });
    serde_json::to_string(&payload).map_err(|error| error.to_string())
}

fn contains_ascii_case_insensitive(haystack: &str, needle_lower: &[u8]) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    let hay = haystack.as_bytes();
    if needle_lower.len() > hay.len() {
        return false;
    }
    let first = needle_lower[0];
    let rest = &needle_lower[1..];
    let limit = hay.len() - needle_lower.len();
    for i in 0..=limit {
        if hay[i].to_ascii_lowercase() == first
            && hay[i + 1..i + needle_lower.len()]
                .iter()
                .zip(rest.iter())
                .all(|(h, n)| h.to_ascii_lowercase() == *n)
        {
            return true;
        }
    }
    false
}

impl Runtime {
    pub fn set_session_history_archive(&mut self, path: Option<PathBuf>) {
        self.session_history_archive = path;
    }

    pub(super) fn execute_history_recall(
        &mut self,
        invocation: ToolInvocation<'_>,
        mut seq: u64,
    ) -> Result<(ToolResult, u64), ProviderError> {
        let started_at = self.begin_tool(invocation, &mut seq)?;
        let archive_path = self.session_history_archive.as_deref();
        let outcome = super::events::journal_io(|| {
            run_history_recall_from_archive(archive_path, invocation.arguments)
        });
        let mut result = match outcome {
            Ok(output) => ToolResult::ok(invocation.name, output),
            Err(error) => ToolResult::fail(invocation.name, error),
        };
        self.finish_tool(invocation, &mut result, started_at, &mut seq, None)?;
        Ok((result, seq))
    }
}

fn truncate_snippet(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}… [truncated]")
    } else {
        head
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{DurableEntry, DurableRepo, DurableSessionHeader, JsonlRepo};

    #[test]
    fn history_recall_searches_and_pages_durable_session_entries() {
        let dir = crate::runtime::temp_root::TempRoot::new("history-recall");
        let path = dir.join("session.jsonl");
        let header = DurableSessionHeader::new(
            "sess-recall",
            dir.to_string_lossy().into_owned(),
            "2026-11-20T00:00:00Z",
            None,
            None,
        );
        let mut repo = JsonlRepo::create(&path, header).unwrap();
        repo.append(DurableRecord::Entry {
            seq: 1,
            entry: DurableEntry::from_provider_message(
                "e1".into(),
                None,
                "op1".into(),
                ProviderMessage::user("We decided to use PostgreSQL with pgvector."),
            )
            .unwrap(),
        })
        .unwrap();
        repo.append(DurableRecord::Entry {
            seq: 2,
            entry: DurableEntry::from_provider_message(
                "e2".into(),
                Some("e1".into()),
                "op1".into(),
                ProviderMessage::assistant("Noted: PostgreSQL + pgvector chosen.", Vec::new()),
            )
            .unwrap(),
        })
        .unwrap();
        repo.append(DurableRecord::Entry {
            seq: 3,
            entry: DurableEntry::from_provider_message(
                "e3".into(),
                Some("e2".into()),
                "op2".into(),
                ProviderMessage::user("Now let's work on the CSS grid layout."),
            )
            .unwrap(),
        })
        .unwrap();

        let mut runtime = Runtime::new();
        runtime.set_session_history_archive(Some(path));
        let (result, _) = runtime
            .execute_tool(
                crate::OperatingMode::Auto,
                &dir,
                "history_recall",
                r#"{"query":"postgresql pgvector","limit":5}"#,
                1,
            )
            .unwrap();
        assert!(result.success, "{}", result.output);
        let parsed: Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(parsed["total_entries"], 3);
        assert_eq!(parsed["returned"], 2);
        assert_eq!(parsed["entries"][0]["entry"], 0);
        assert_eq!(parsed["entries"][1]["entry"], 1);

        let standalone = run_history_recall_from_archive(
            runtime.session_history_archive.as_deref(),
            r#"{"query":"css grid","limit":5}"#,
        )
        .unwrap();
        let parsed_standalone: Value = serde_json::from_str(&standalone).unwrap();
        assert_eq!(parsed_standalone["returned"], 1);
        assert_eq!(parsed_standalone["entries"][0]["entry"], 2);
    }

    #[test]
    fn history_recall_errors_on_corrupt_archive_and_caches_unchanged_archive() {
        let dir = crate::runtime::temp_root::TempRoot::new("history-cache-status");
        let corrupt_path = dir.join("corrupt.jsonl");
        std::fs::write(&corrupt_path, b"not valid jsonl\n").unwrap();
        let err = run_history_recall_from_archive(Some(&corrupt_path), r#"{}"#)
            .expect_err("corrupt archive must fail instead of returning 0 entries");
        assert!(err.contains("cannot read session archive"), "{err}");

        let path = dir.join("valid.jsonl");
        let header = DurableSessionHeader::new(
            "sess-cache",
            dir.to_string_lossy().into_owned(),
            "2026-11-20T00:00:00Z",
            None,
            None,
        );
        let mut repo = JsonlRepo::create(&path, header).unwrap();
        repo.append(DurableRecord::Entry {
            seq: 1,
            entry: DurableEntry::from_provider_message(
                "e1".into(),
                None,
                "op1".into(),
                ProviderMessage::user("first archive fact alpha"),
            )
            .unwrap(),
        })
        .unwrap();

        let parses_before = HISTORY_ARCHIVE_PARSES.load(Ordering::Relaxed);
        let first = run_history_recall_from_archive(Some(&path), r#"{"query":"alpha"}"#).unwrap();
        let after_first = HISTORY_ARCHIVE_PARSES.load(Ordering::Relaxed);
        let second = run_history_recall_from_archive(Some(&path), r#"{"query":"alpha"}"#).unwrap();
        let after_second = HISTORY_ARCHIVE_PARSES.load(Ordering::Relaxed);
        assert_eq!(first, second);
        assert_eq!(after_first, parses_before + 1);
        assert_eq!(after_second, after_first, "second recall should hit cache");

        repo.append(DurableRecord::Entry {
            seq: 2,
            entry: DurableEntry::from_provider_message(
                "e2".into(),
                Some("e1".into()),
                "op1".into(),
                ProviderMessage::assistant("second archive fact beta", Vec::new()),
            )
            .unwrap(),
        })
        .unwrap();
        let third = run_history_recall_from_archive(Some(&path), r#"{"query":"beta"}"#).unwrap();
        let parsed_third: Value = serde_json::from_str(&third).unwrap();
        assert_eq!(parsed_third["total_entries"], 2);
        assert_eq!(parsed_third["returned"], 1);
    }
}
