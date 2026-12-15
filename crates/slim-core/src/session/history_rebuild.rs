//! The provider-visible history of a durable session: its entries with the
//! compaction checkpoints applied.
//!
//! Resume and branch compaction share this rebuild, so a checkpoint is applied
//! the same way wherever the history is needed. A checkpoint is applied when it
//! chains onto the previous applied one, its anchor entry exists and is not a
//! tool result, its summary is within bounds, and the fingerprint of the
//! history before the anchor matches. One that fails any check is skipped, and
//! the entries it would have replaced stay in the history; each skip is
//! reported so it is not silent.

use super::{CompactionCheckpoint, DurableRecord, MAX_COMPACTION_SUMMARY_BYTES};
use crate::context::{
    compaction_prefix_fingerprint, compaction_summary_message, legacy_prefix_fingerprint,
    rewrite_stale_duplicate_pointers, rewrite_stale_duplicate_pointers_after,
};
use crate::provider::ProviderMessage;

/// A checkpoint the rebuild did not apply, and why.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SkippedCheckpoint {
    pub checkpoint_id: String,
    pub reason: &'static str,
}

/// The rebuilt history of a durable session.
#[derive(Clone, Debug)]
pub struct RebuiltHistory {
    /// What the model sees: the latest applied checkpoint's summary message
    /// followed by the entries from its anchor on, or every entry when no
    /// checkpoint applies.
    pub messages: Vec<ProviderMessage>,
    /// The last entry of the session.
    pub parent_entry_id: Option<String>,
    /// The entry behind each message; `None` for a summary message.
    pub entry_ids: Vec<Option<String>>,
    pub applied_checkpoint_id: Option<String>,
    pub skipped_checkpoints: Vec<SkippedCheckpoint>,
}

/// A rebuilt history kept for the next run of the same session, with the
/// records it was rebuilt from identified by their count and last sequence
/// number. A run only appends to its records, so the next snapshot of the same
/// handle starts with exactly those records
/// ([`rebuild_provider_history_from`]).
#[derive(Clone)]
pub struct RebuiltPrefix {
    record_count: usize,
    last_seq: Option<u64>,
    history: std::sync::Arc<RebuiltHistory>,
}

impl RebuiltPrefix {
    /// `history` must be `rebuild_provider_history(records)`.
    pub fn new(records: &[DurableRecord], history: RebuiltHistory) -> Self {
        Self {
            record_count: records.len(),
            last_seq: records.last().map(DurableRecord::seq),
            history: std::sync::Arc::new(history),
        }
    }
}

impl std::fmt::Debug for RebuiltPrefix {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RebuiltPrefix")
            .field("record_count", &self.record_count)
            .field("last_seq", &self.last_seq)
            .finish_non_exhaustive()
    }
}

/// Equality covers the records the history was rebuilt from; the history is
/// derived from them.
impl PartialEq for RebuiltPrefix {
    fn eq(&self, other: &Self) -> bool {
        self.record_count == other.record_count && self.last_seq == other.last_seq
    }
}

impl Eq for RebuiltPrefix {}

/// [`rebuild_provider_history`], extending `prefix` instead of replaying every
/// record when `records` starts with the records it was rebuilt from and the
/// rest adds no compaction checkpoint. The result is the full rebuild's:
/// - the checkpoints are the same and their anchors and prefixes lie in the
///   rebuilt records, so each applies or is skipped as before;
/// - the earlier records decoded with no call left open, entry IDs are unique
///   (the append validator rejects a duplicate) and a presentation fact must
///   target one of the new entries, so the new records decode on their own to
///   the messages the full replay appends;
/// - the new tool results get the duplicate-pointer rewrite of the last
///   applied checkpoint, the only one whose window decides them.
///
/// Anything else, including an error, takes the full rebuild.
pub fn rebuild_provider_history_from(
    records: &[DurableRecord],
    prefix: Option<RebuiltPrefix>,
) -> Result<RebuiltHistory, &'static str> {
    if let Some(history) = prefix.and_then(|prefix| extend_rebuilt_history(records, prefix)) {
        return Ok(history);
    }
    rebuild_provider_history(records)
}

fn extend_rebuilt_history(records: &[DurableRecord], prefix: RebuiltPrefix) -> Option<RebuiltHistory> {
    let RebuiltPrefix {
        record_count,
        last_seq,
        history,
    } = prefix;
    if record_count == 0
        || record_count > records.len()
        || Some(records[record_count - 1].seq()) != last_seq
    {
        return None;
    }
    let tail = &records[record_count..];
    if tail
        .iter()
        .any(|record| matches!(record, DurableRecord::Compaction { .. }))
    {
        return None;
    }
    let tail_messages = super::provider_messages_from_records(tail.iter()).ok()?;
    let tail_ids: Vec<Option<String>> = tail
        .iter()
        .filter_map(|record| match record {
            DurableRecord::Entry { entry, .. } => Some(Some(entry.entry_id.clone())),
            _ => None,
        })
        .collect();
    let mut history = std::sync::Arc::try_unwrap(history).unwrap_or_else(|shared| (*shared).clone());
    if let Some(Some(last)) = tail_ids.last() {
        history.parent_entry_id = Some(last.clone());
    }
    let start = history.messages.len();
    history.messages.extend(tail_messages);
    history.entry_ids.extend(tail_ids);
    if history.applied_checkpoint_id.is_some() {
        // The applied window is everything after the summary message.
        let (seen, new) = history.messages.split_at_mut(start);
        rewrite_stale_duplicate_pointers_after(seen.get(1..).unwrap_or(&[]), new);
    }
    Some(history)
}

/// The history the writer before the Pi port kept after a checkpoint, which
/// its later checkpoints were fingerprinted over: the first user message, a
/// `[Compacted context]` message, optionally the latest later user instruction,
/// then the entries from the anchor on.
struct LegacyView {
    history: Vec<ProviderMessage>,
    ids: Vec<Option<String>>,
}

/// Rebuilds the provider history of `records`.
pub fn rebuild_provider_history(records: &[DurableRecord]) -> Result<RebuiltHistory, &'static str> {
    let raw = super::provider_messages_from_records(records.iter())?;
    let raw_ids: Vec<Option<String>> = records
        .iter()
        .filter_map(|record| match record {
            DurableRecord::Entry { entry, .. } => Some(Some(entry.entry_id.clone())),
            _ => None,
        })
        .collect();
    let parent_entry_id = raw_ids.last().cloned().flatten();
    let mut history = raw;
    let mut entry_ids = raw_ids;
    let mut applied: Option<&CompactionCheckpoint> = None;
    // Candidates for the old writer's view after the applied checkpoints,
    // kept only while the checkpoints so far could be the old writer's.
    let mut legacy: Vec<LegacyView> = Vec::new();
    let mut skipped = Vec::new();
    let checkpoints: Vec<&CompactionCheckpoint> = records
        .iter()
        .filter_map(|record| match record {
            DurableRecord::Compaction { checkpoint, .. } => Some(checkpoint),
            _ => None,
        })
        .collect();
    let total_checkpoints = checkpoints.len();
    for (cp_idx, checkpoint) in checkpoints.into_iter().enumerate() {
        let has_more_checkpoints = cp_idx + 1 < total_checkpoints;
        let mut skip = |reason| {
            skipped.push(SkippedCheckpoint {
                checkpoint_id: checkpoint.checkpoint_id.clone(),
                reason,
            });
        };
        if checkpoint.previous_checkpoint_id.as_deref()
            != applied.map(|previous| previous.checkpoint_id.as_str())
        {
            skip("it does not follow the previous applied checkpoint");
            continue;
        }
        let Some(anchor_index) = entry_ids
            .iter()
            .position(|id| id.as_deref() == Some(checkpoint.first_kept_entry_id.as_str()))
        else {
            skip("its first kept entry is missing");
            continue;
        };
        if history[anchor_index].role == "tool"
            || checkpoint.summary.trim().is_empty()
            || checkpoint.summary.len() > MAX_COMPACTION_SUMMARY_BYTES
        {
            skip("its anchor or summary is invalid");
            continue;
        }
        let in_pi_layout = prefix_fingerprint_matches(&history[..anchor_index], checkpoint);
        // The first checkpoint of a session fingerprints the plain entries,
        // which both writers share; a later one the old writer made
        // fingerprints its own view.
        let legacy_source = if in_pi_layout {
            None
        } else {
            let found = legacy
                .iter()
                .position(|view| legacy_prefix_matches(view, checkpoint));
            let Some(found) = found else {
                skip("the entries before its anchor changed");
                continue;
            };
            Some(legacy.swap_remove(found))
        };
        // Only construct legacy compatibility views when another checkpoint
        // actually follows; avoids 2× deep clones of the entire tail on the final checkpoint.
        let next_legacy = if has_more_checkpoints {
            match (&legacy_source, applied.is_none()) {
                (Some(view), _) => legacy_views_after(&view.history, &view.ids, checkpoint),
                (None, true) => legacy_views_after(&history, &entry_ids, checkpoint),
                (None, false) => Vec::new(),
            }
        } else {
            Vec::new()
        };
        // Rewrite history and entry_ids in place via `drain` (zero deep clones of kept tail).
        if anchor_index > 0 {
            history[anchor_index - 1] = compaction_summary_message(&checkpoint.summary);
            history.drain(..anchor_index - 1);
            entry_ids[anchor_index - 1] = None;
            entry_ids.drain(..anchor_index - 1);
        } else {
            history.insert(0, compaction_summary_message(&checkpoint.summary));
            entry_ids.insert(0, None);
        }
        rewrite_stale_duplicate_pointers(&mut history[1..]);
        legacy = next_legacy;
        applied = Some(checkpoint);
    }
    Ok(RebuiltHistory {
        messages: history,
        parent_entry_id,
        entry_ids,
        applied_checkpoint_id: applied.map(|last| last.checkpoint_id.clone()),
        skipped_checkpoints: skipped,
    })
}

/// Whether the fingerprint of `prefix` is the one `checkpoint` stored: the
/// current form, or the raw-byte form the writer before the Pi port stored.
fn prefix_fingerprint_matches(
    prefix: &[ProviderMessage],
    checkpoint: &CompactionCheckpoint,
) -> bool {
    compaction_prefix_fingerprint(prefix) == checkpoint.prefix_fingerprint
        || legacy_prefix_fingerprint(prefix) == checkpoint.prefix_fingerprint
}

/// Whether `checkpoint` was fingerprinted over this old-writer view.
fn legacy_prefix_matches(view: &LegacyView, checkpoint: &CompactionCheckpoint) -> bool {
    view.ids
        .iter()
        .position(|id| id.as_deref() == Some(checkpoint.first_kept_entry_id.as_str()))
        .is_some_and(|anchor| {
            view.history[anchor].role != "tool"
                && prefix_fingerprint_matches(&view.history[..anchor], checkpoint)
        })
}

/// The old writer's views after applying `checkpoint` to `history`. It pinned
/// the latest user instruction that lay before the anchor when no user message
/// followed it in the history it then held, which a later replay cannot tell
/// apart from the other case, so both views are candidates.
fn legacy_views_after(
    history: &[ProviderMessage],
    ids: &[Option<String>],
    checkpoint: &CompactionCheckpoint,
) -> Vec<LegacyView> {
    let Some(anchor) = ids
        .iter()
        .position(|id| id.as_deref() == Some(checkpoint.first_kept_entry_id.as_str()))
    else {
        return Vec::new();
    };
    let Some(root_index) = history.iter().position(|message| message.role == "user") else {
        return Vec::new();
    };
    let head = || {
        (
            vec![
                history[root_index].clone(),
                ProviderMessage::user(format!(
                    "[Compacted context]\n{}",
                    checkpoint.summary.trim()
                )),
            ],
            vec![ids[root_index].clone(), None],
        )
    };
    let view = |pinned: Option<usize>| {
        let (mut messages, mut view_ids) = head();
        if let Some(index) = pinned {
            messages.push(history[index].clone());
            view_ids.push(ids[index].clone());
        }
        messages.extend(history[anchor..].iter().cloned());
        view_ids.extend(ids[anchor..].iter().cloned());
        LegacyView {
            history: messages,
            ids: view_ids,
        }
    };
    let pinned = (root_index + 1..anchor).rev().find(|&index| {
        history[index].role == "user"
            && !history[index].content.starts_with("[Compacted context]\n")
    });
    let mut views = vec![view(None)];
    if pinned.is_some() {
        views.push(view(pinned));
    }
    views
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ProviderToolCall;
    use crate::session::{DurableEntry, DurableFact};

    struct Stream {
        records: Vec<DurableRecord>,
    }

    impl Stream {
        fn seq(&self) -> u64 {
            self.records.len() as u64
        }

        fn entry(&mut self, id: &str, message: ProviderMessage) {
            let entry =
                DurableEntry::from_provider_message(id.into(), None, "op".into(), message).unwrap();
            let seq = self.seq();
            self.records.push(DurableRecord::Entry { seq, entry });
        }

        fn fact(&mut self, namespace: &str, key: &str, value: serde_json::Value) {
            let seq = self.seq();
            self.records.push(DurableRecord::Fact {
                seq,
                fact: DurableFact {
                    namespace: namespace.into(),
                    key: key.into(),
                    value,
                },
            });
        }

        fn checkpoint(&mut self, id: &str, anchor: &str, fingerprint: String) {
            let seq = self.seq();
            self.records.push(DurableRecord::Compaction {
                seq,
                checkpoint: CompactionCheckpoint {
                    checkpoint_id: id.into(),
                    summary: "## Goal\nKeep going".into(),
                    first_kept_entry_id: anchor.into(),
                    prefix_fingerprint: fingerprint,
                    previous_checkpoint_id: None,
                    tokens_before: 10,
                    tokens_after: 2,
                    input_tokens: None,
                    output_tokens: None,
                    duration_ms: 1,
                    reason: crate::context::CompactionReason::Manual,
                    read_files: Vec::new(),
                    modified_files: Vec::new(),
                },
            });
        }
    }

    fn call(id: &str, name: &str) -> ProviderToolCall {
        ProviderToolCall {
            id: id.into(),
            name: name.into(),
            arguments: "{}".into(),
        }
    }

    const STALE_READ: &str = "[duplicate read result; the identical output is above]";
    const LIVE_GREP: &str = "[duplicate grep result; the identical output is above]";

    /// First records: a turn compacted away (its full `read` output with it)
    /// and a kept turn whose `read` pointer the checkpoint made stale.
    fn first_records(fingerprint_ok: bool) -> Stream {
        let mut stream = Stream {
            records: Vec::new(),
        };
        stream.entry("u1", ProviderMessage::user("inspect"));
        stream.entry("a1", ProviderMessage::assistant("", vec![call("c1", "read")]));
        stream.entry("t1", ProviderMessage::tool("read", "c1", "full contents"));
        stream.entry("u2", ProviderMessage::user("again"));
        stream.entry("a2", ProviderMessage::assistant("", vec![call("c2", "read")]));
        stream.entry("t2", ProviderMessage::tool("read", "c2", STALE_READ));
        let prefix = crate::session::provider_messages_from_records(stream.records.iter()).unwrap();
        let fingerprint = if fingerprint_ok {
            compaction_prefix_fingerprint(&prefix[..3])
        } else {
            "0000".into()
        };
        stream.checkpoint("cp-1", "u2", fingerprint);
        stream
    }

    /// What a later run appends: a stale `read` pointer, a projected `grep`
    /// result, a `grep` pointer that a kept full output still backs, and facts.
    fn append_run(stream: &mut Stream) {
        stream.entry("u3", ProviderMessage::user("continue"));
        stream.entry(
            "a3",
            ProviderMessage::assistant("", vec![call("c3", "read"), call("c4", "grep")]),
        );
        stream.entry("t3", ProviderMessage::tool("read", "c3", STALE_READ));
        stream.entry("t4", ProviderMessage::tool("grep", "c4", "raw grep output"));
        stream.fact(
            "tool.presentation.v1",
            "t4",
            serde_json::json!({"name": "grep", "call_id": "c4", "output": "projected grep"}),
        );
        stream.fact("other.v1", "k", serde_json::json!({"x": 1}));
        stream.entry("u4", ProviderMessage::user("more"));
        stream.entry("a4", ProviderMessage::assistant("", vec![call("c5", "grep")]));
        stream.entry("t5", ProviderMessage::tool("grep", "c5", LIVE_GREP));
        stream.entry("a5", ProviderMessage::assistant("done", Vec::new()));
    }

    fn assert_same(left: &RebuiltHistory, right: &RebuiltHistory) {
        assert_eq!(left.messages, right.messages);
        assert_eq!(left.entry_ids, right.entry_ids);
        assert_eq!(left.parent_entry_id, right.parent_entry_id);
        assert_eq!(left.applied_checkpoint_id, right.applied_checkpoint_id);
        assert_eq!(left.skipped_checkpoints, right.skipped_checkpoints);
    }

    #[test]
    fn extending_a_rebuilt_prefix_equals_the_full_rebuild() {
        for fingerprint_ok in [true, false] {
            let mut stream = first_records(fingerprint_ok);
            let first = stream.records.clone();
            let prefix = RebuiltPrefix::new(&first, rebuild_provider_history(&first).unwrap());
            append_run(&mut stream);
            let full = rebuild_provider_history(&stream.records).unwrap();
            let extended = rebuild_provider_history_from(&stream.records, Some(prefix)).unwrap();
            assert_same(&extended, &full);
            assert_eq!(full.applied_checkpoint_id.is_some(), fingerprint_ok);
            assert_eq!(full.skipped_checkpoints.len(), usize::from(!fingerprint_ok));
            assert_eq!(full.parent_entry_id.as_deref(), Some("a5"));
            if fingerprint_ok {
                let content = |id: &str| {
                    let at = full
                        .entry_ids
                        .iter()
                        .position(|entry| entry.as_deref() == Some(id))
                        .unwrap();
                    full.messages[at].content.clone()
                };
                assert!(!content("t3").starts_with(STALE_READ), "stale pointer rewritten");
                assert_eq!(content("t4"), "projected grep");
                assert_eq!(content("t5"), LIVE_GREP, "backed pointer kept");
            }
            // An empty tail extends to the prefix itself.
            let prefix = RebuiltPrefix::new(&first, rebuild_provider_history(&first).unwrap());
            assert_same(
                &rebuild_provider_history_from(&first, Some(prefix)).unwrap(),
                &rebuild_provider_history(&first).unwrap(),
            );
        }
    }

    /// A prefix carrying a marker shows which path ran: the extension keeps it,
    /// the full rebuild does not.
    fn marked_prefix(records: &[DurableRecord]) -> RebuiltPrefix {
        let mut history = rebuild_provider_history(records).unwrap();
        history.messages.insert(0, ProviderMessage::user("marker"));
        history.entry_ids.insert(0, None);
        RebuiltPrefix::new(records, history)
    }

    fn used_prefix(history: &RebuiltHistory) -> bool {
        history.messages.first().map(|m| m.content.as_str()) == Some("marker")
    }

    #[test]
    fn a_prefix_that_does_not_fit_takes_the_full_rebuild() {
        let mut stream = first_records(true);
        let first = stream.records.clone();
        append_run(&mut stream);
        let records = stream.records.clone();
        assert!(used_prefix(
            &rebuild_provider_history_from(&records, Some(marked_prefix(&first))).unwrap()
        ));

        // Other records than the ones it was rebuilt from.
        let mut other = first.clone();
        other.pop();
        let full = rebuild_provider_history(&records).unwrap();
        for prefix in [marked_prefix(&other), marked_prefix(&records[1..])] {
            let rebuilt = rebuild_provider_history_from(&records, Some(prefix)).unwrap();
            assert!(!used_prefix(&rebuilt));
            assert_same(&rebuilt, &full);
        }
        // More records than the stream holds.
        assert!(!used_prefix(
            &rebuild_provider_history_from(&first, Some(marked_prefix(&records))).unwrap()
        ));

        // A new checkpoint.
        let mut compacted = stream;
        let history = rebuild_provider_history(&compacted.records).unwrap();
        let anchor = history
            .entry_ids
            .iter()
            .position(|id| id.as_deref() == Some("u4"))
            .unwrap();
        let fingerprint = compaction_prefix_fingerprint(&history.messages[..anchor]);
        compacted.checkpoint("cp-2", "u4", fingerprint);
        if let Some(DurableRecord::Compaction { checkpoint, .. }) = compacted.records.last_mut() {
            checkpoint.previous_checkpoint_id = Some("cp-1".into());
        }
        let full = rebuild_provider_history(&compacted.records).unwrap();
        assert_eq!(full.applied_checkpoint_id.as_deref(), Some("cp-2"));
        let rebuilt =
            rebuild_provider_history_from(&compacted.records, Some(marked_prefix(&first))).unwrap();
        assert!(!used_prefix(&rebuilt));
        assert_same(&rebuilt, &full);

        // A presentation fact for an earlier entry: the full rebuild decides.
        let mut late = first_records(true);
        let first = late.records.clone();
        late.fact(
            "tool.presentation.v1",
            "t2",
            serde_json::json!({"name": "read", "call_id": "c2", "output": "projected read"}),
        );
        let full = rebuild_provider_history(&late.records).unwrap();
        let rebuilt =
            rebuild_provider_history_from(&late.records, Some(marked_prefix(&first))).unwrap();
        assert!(!used_prefix(&rebuilt));
        assert_same(&rebuilt, &full);

        // A tail that does not decode reports the full rebuild's error.
        let mut broken = first_records(true);
        let first = broken.records.clone();
        broken.entry("t9", ProviderMessage::tool("read", "missing", "orphan"));
        assert_eq!(
            rebuild_provider_history_from(&broken.records, Some(marked_prefix(&first))).unwrap_err(),
            rebuild_provider_history(&broken.records).unwrap_err()
        );
    }
}
