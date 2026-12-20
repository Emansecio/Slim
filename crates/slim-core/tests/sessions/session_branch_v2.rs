use slim_core::session::{
    branch_v2, DurableEntry, DurableEntryRole, DurableRecord, DurableRepo, DurableSessionHeader,
    JsonlRepo,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static NEXT_TEST_DIRECTORY: AtomicU64 = AtomicU64::new(0);

fn path(label: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let nonce = NEXT_TEST_DIRECTORY.fetch_add(1, Ordering::Relaxed);
    let directory = std::env::temp_dir().join(format!(
        "slim-stage8-branch-{}-{stamp}-{nonce}",
        std::process::id()
    ));
    fs::create_dir(&directory).expect("test directory");
    directory.join(label)
}

fn cleanup(path: &Path) {
    fs::remove_dir_all(path.parent().expect("test directory")).expect("cleanup");
}

fn record(seq: u64) -> DurableRecord {
    DurableRecord::Entry {
        seq,
        entry: DurableEntry {
            entry_id: format!("entry-{seq}"),
            role: DurableEntryRole::User,
            content: format!("content-{seq}"),
            parent_entry_id: None,
            operation_id: format!("operation-{seq}"),
            tool_call_id: None,
            tool_calls: Vec::new(),
            content_blocks: Vec::new(),
        },
    }
}

fn parent(label: &str) -> PathBuf {
    let path = path(label);
    let mut repo = JsonlRepo::create(
        &path,
        DurableSessionHeader::new("parent", "now", "D:\\Slim", None, None),
    )
    .expect("create");
    repo.append(record(10)).expect("append");
    repo.append(record(11)).expect("append");
    drop(repo);
    path
}

#[test]
fn branch_rejects_traversal_empty_and_out_of_range_cutoffs() {
    let path = parent("parent.jsonl");
    for child in ["", "..", ".", "../escape", "nested/child", "nested\\child"] {
        assert!(branch_v2(&path, child, 10).is_err(), "child={child:?}");
    }
    assert!(branch_v2(&path, "too-late", 12).is_err());
    assert!(branch_v2(&path, "too-early", 9).is_err());
    cleanup(&path);
}

#[test]
fn branch_rejects_cutoff_successor_overflow() {
    let path = path("max.jsonl");
    let header = DurableSessionHeader::new("max", "now", "D:\\Slim", None, None);
    let bytes = format!(
        "{}\n{}\n",
        serde_json::to_string(&header).expect("header"),
        serde_json::to_string(&record(u64::MAX)).expect("record")
    );
    fs::write(&path, bytes).expect("fixture");
    assert!(branch_v2(&path, "child", u64::MAX).is_err());
    cleanup(&path);
}

#[test]
fn branch_rejects_a_cutoff_that_is_only_a_sequence_gap() {
    let path = path("gap.jsonl");
    let header = DurableSessionHeader::new("gap", "now", "D:\\Slim", None, None);
    let bytes = format!(
        "{}\n{}\n{}\n",
        serde_json::to_string(&header).expect("header"),
        serde_json::to_string(&record(0)).expect("record"),
        serde_json::to_string(&record(2)).expect("record")
    );
    fs::write(&path, bytes).expect("fixture");
    assert!(branch_v2(&path, "child", 1).is_err());
    cleanup(&path);
}

#[test]
fn lote4_branch_v2_rejects_broken_cutoffs() {
    use slim_core::session::{DurableFact, DurableOperation, DurableOperationKind};

    // P7: cutoff splitting an open operation, pending tool call, or trailing fact is rejected.
    let path_p7 = path("branch-guards.jsonl");
    let mut repo = JsonlRepo::create(
        &path_p7,
        DurableSessionHeader::new("parent-guards", "now", "/tmp", None, None),
    )
    .expect("create");
    repo.append(DurableRecord::Entry {
        seq: 0,
        entry: DurableEntry {
            entry_id: "entry-0".into(),
            role: DurableEntryRole::User,
            content: "go".into(),
            parent_entry_id: None,
            operation_id: "op-1".into(),
            tool_call_id: None,
            tool_calls: Vec::new(),
            content_blocks: Vec::new(),
        },
    })
    .expect("user");
    repo.append(DurableRecord::Operation {
        seq: 1,
        operation: DurableOperation {
            operation_id: "op-1".into(),
            kind: DurableOperationKind::Started {
                input_entry_id: "entry-0".into(),
            },
        },
    })
    .expect("started");
    repo.append(DurableRecord::Entry {
        seq: 2,
        entry: DurableEntry {
            entry_id: "entry-1".into(),
            role: DurableEntryRole::Assistant,
            content: String::new(),
            parent_entry_id: None,
            operation_id: "op-1".into(),
            tool_call_id: None,
            tool_calls: vec![slim_core::provider::ProviderToolCall {
                id: "call-1".into(),
                name: "read".into(),
                arguments: "{}".into(),
            }],
            content_blocks: Vec::new(),
        },
    })
    .expect("tool call");
    repo.append(DurableRecord::Entry {
        seq: 3,
        entry: DurableEntry {
            entry_id: "entry-2".into(),
            role: DurableEntryRole::Tool,
            content: "raw".into(),
            parent_entry_id: None,
            operation_id: "op-1".into(),
            tool_call_id: Some("call-1".into()),
            tool_calls: Vec::new(),
            content_blocks: Vec::new(),
        },
    })
    .expect("tool result");
    repo.append(DurableRecord::Operation {
        seq: 4,
        operation: DurableOperation {
            operation_id: "op-1".into(),
            kind: DurableOperationKind::Finished {
                outcome: slim_core::session::DurableOutcome::Success,
            },
        },
    })
    .expect("finished");
    repo.append(DurableRecord::Fact {
        seq: 5,
        fact: DurableFact {
            namespace: "tool.presentation.v1".into(),
            key: "entry-2".into(),
            value: serde_json::json!({"name": "read", "call_id": "call-1", "output": "shown"}),
        },
    })
    .expect("fact");
    drop(repo);

    assert!(branch_v2(&path_p7, "open-op", 2).is_err());
    assert!(branch_v2(&path_p7, "missing-fact", 4).is_err());
    assert!(branch_v2(&path_p7, "clean", 5).is_ok());
    cleanup(&path_p7);
}
