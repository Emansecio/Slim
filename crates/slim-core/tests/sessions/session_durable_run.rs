use slim_core::session::{
    restore_records, AttemptErrorClass, AttemptLedger, DurableEntryRole, DurableOperationKind,
    DurableOutcome, DurableRecord, DurableRepo, DurableSessionHeader, DurableUsage, JsonlRepo,
    ManualRunJournal, ManualRunSpec, ProviderResponse,
};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static PATH_COUNTER: AtomicU64 = AtomicU64::new(0);

fn fixture_path(label: &str) -> PathBuf {
    let id = PATH_COUNTER.fetch_add(1, Ordering::Relaxed);
    let directory = std::env::temp_dir().join(format!(
        "slim-session-durable-{label}-{}-{id}",
        std::process::id()
    ));
    fs::create_dir_all(&directory).expect("create fixture directory");
    directory.join("session.jsonl")
}

fn cleanup(path: &PathBuf) {
    fs::remove_dir_all(path.parent().expect("fixture parent")).expect("cleanup");
}

fn header(id: &str) -> DurableSessionHeader {
    DurableSessionHeader::new(id, "2026-08-22T00:00:00Z", "D:\\Slim", None, None)
}

fn spec() -> ManualRunSpec {
    ManualRunSpec::new(
        "op-1",
        "attempt-1",
        "entry-user",
        "entry-assistant",
        "hello",
        1,
    )
}

#[test]
fn journal_persists_prefix_finish_and_reopens_identically() {
    let path = fixture_path("reopen");
    let repo = JsonlRepo::create(&path, header("jsonl")).expect("create repo");
    let mut journal = ManualRunJournal::start(repo, spec()).expect("start journal");
    assert_eq!(journal.repo().records().len(), 3);
    journal
        .finish(ProviderResponse::new("deterministic answer", None))
        .expect("finish journal");

    let expected_state = restore_records(journal.repo().records()).expect("restore before reopen");
    assert_eq!(expected_state.last_seq(), Some(6));
    assert_eq!(journal.repo().records().len(), 6);
    assert!(matches!(
        &journal.repo().records()[0],
        DurableRecord::Entry { seq: 1, entry }
            if entry.entry_id == "entry-user" && entry.role == DurableEntryRole::User
    ));
    assert!(matches!(
        &journal.repo().records()[1],
        DurableRecord::Operation { seq: 2, operation }
            if operation.operation_id == "op-1"
                && matches!(operation.kind, DurableOperationKind::Started { ref input_entry_id } if input_entry_id == "entry-user")
    ));
    assert!(matches!(
        &journal.repo().records()[2],
        DurableRecord::Operation { seq: 3, operation }
            if operation.operation_id == "op-1"
                && matches!(operation.kind, DurableOperationKind::ProviderAttemptStarted { ref attempt_id, .. } if attempt_id == "attempt-1")
    ));
    assert!(matches!(
        &journal.repo().records()[3],
        DurableRecord::Entry { seq: 4, entry }
            if entry.role == DurableEntryRole::Assistant && entry.content == "deterministic answer"
    ));
    assert!(matches!(
        &journal.repo().records()[4],
        DurableRecord::Operation { seq: 5, operation }
            if matches!(operation.kind, DurableOperationKind::ProviderAttemptFinished { ref attempt_id, .. } if attempt_id == "attempt-1")
    ));
    assert!(matches!(
        &journal.repo().records()[5],
        DurableRecord::Operation { seq: 6, operation }
            if matches!(operation.kind, DurableOperationKind::Finished { .. })
    ));

    let before = fs::read(&path).expect("read before reopen");
    drop(journal);
    let reopened = JsonlRepo::open(&path).expect("reopen repo");
    assert_eq!(fs::read(&path).expect("read after reopen"), before);
    assert_eq!(
        restore_records(reopened.records()).expect("restore reopened"),
        expected_state
    );
    drop(reopened);
    cleanup(&path);
}

#[test]
fn journal_start_preflight_rejects_missing_parent_equal_ids_and_conflicts() {
    let path = fixture_path("preflight");
    let repo = JsonlRepo::create(&path, header("preflight")).expect("create repo");
    assert!(ManualRunJournal::start(repo, spec().with_parent_entry_id("missing-entry")).is_err());

    let repo = JsonlRepo::open(&path).expect("reopen empty");
    assert!(repo.records().is_empty());
    let equal_entries = ManualRunSpec::new(
        "op-equal",
        "attempt-equal",
        "same-entry",
        "same-entry",
        "hello",
        1,
    );
    assert!(ManualRunJournal::start(repo, equal_entries).is_err());

    let repo = JsonlRepo::open(&path).expect("reopen empty");
    let near_end = ManualRunSpec::new(
        "op-overflow",
        "attempt-overflow",
        "entry-overflow",
        "assistant-overflow",
        "hello",
        u64::MAX - 5,
    );
    assert!(ManualRunJournal::start(repo, near_end).is_err());

    let repo = JsonlRepo::open(&path).expect("reopen empty");
    let mut journal = ManualRunJournal::start(repo, spec()).expect("seed run");
    journal
        .finish(ProviderResponse::new("done", None))
        .expect("finish seed");
    drop(journal);

    let before = fs::read(&path).expect("read before repeat");
    let reopened = JsonlRepo::open(&path).expect("reopen seeded");
    assert!(ManualRunJournal::start(reopened, spec()).is_err());
    assert_eq!(fs::read(&path).expect("read after repeat"), before);

    let repeated_attempt = ManualRunSpec::new(
        "op-2",
        "attempt-1",
        "entry-user-2",
        "entry-assistant-2",
        "second",
        7,
    );
    let reopened = JsonlRepo::open(&path).expect("reopen for attempt conflict");
    assert!(ManualRunJournal::start(reopened, repeated_attempt).is_err());
    assert_eq!(fs::read(&path).expect("read after attempt conflict"), before);
    cleanup(&path);
}

#[test]
fn journal_fail_attempt_persists_classified_failure() {
    let path = fixture_path("failure");
    let repo = JsonlRepo::create(&path, header("transport-failure")).expect("create repo");
    let mut journal = ManualRunJournal::start(repo, spec()).expect("start journal");
    journal
        .fail_attempt(AttemptErrorClass::Transport {
            safe_to_retry: true,
        })
        .expect("fail attempt");

    assert!(matches!(
        &journal.repo().records()[3],
        DurableRecord::Operation { seq: 4, operation }
            if matches!(
                operation.kind,
                DurableOperationKind::ProviderAttemptFailed {
                    ref attempt_id,
                    error: AttemptErrorClass::Transport { safe_to_retry: true }
                } if attempt_id == "attempt-1"
            )
    ));
    AttemptLedger::from_records(journal.repo().records()).expect("failed attempt remains causal");
    drop(journal);
    cleanup(&path);
}

#[test]
fn non_success_provider_response_never_persists_success_terminal() {
    let path = fixture_path("failed-response");
    let repo = JsonlRepo::create(&path, header("failed-response")).expect("create repo");
    let mut journal = ManualRunJournal::start(repo, spec()).expect("start journal");
    journal
        .finish(ProviderResponse::with_outcome(
            "truncated output",
            None,
            DurableOutcome::Failed,
        ))
        .expect("finish failed");

    assert!(matches!(
        &journal.repo().records()[4],
        DurableRecord::Operation { operation, .. }
            if matches!(
                operation.kind,
                DurableOperationKind::ProviderAttemptFinished {
                    outcome: DurableOutcome::Failed,
                    ..
                }
            )
    ));
    assert!(matches!(
        &journal.repo().records()[5],
        DurableRecord::Operation { operation, .. }
            if matches!(
                operation.kind,
                DurableOperationKind::Finished {
                    outcome: DurableOutcome::Failed
                }
            )
    ));
    drop(journal);
    cleanup(&path);
}

#[test]
fn uncertain_manual_turn_aborts_instead_of_suspending() {
    let path = fixture_path("uncertain-response");
    let repo = JsonlRepo::create(&path, header("uncertain-response")).expect("create repo");
    let mut journal = ManualRunJournal::start(repo, spec()).expect("start journal");
    journal
        .finish(ProviderResponse::with_outcome(
            "uncertain tool effect",
            None,
            DurableOutcome::Unknown,
        ))
        .expect("finish uncertain");

    assert!(matches!(
        &journal.repo().records()[4],
        DurableRecord::Operation { operation, .. }
            if matches!(
                operation.kind,
                DurableOperationKind::ProviderAttemptFinished {
                    outcome: DurableOutcome::Unknown,
                    ..
                }
            )
    ));
    assert!(
        matches!(
            &journal.repo().records()[5],
            DurableRecord::Operation { operation, .. }
                if matches!(operation.kind, DurableOperationKind::Aborted)
        ),
        "uncertain manual terminal must be Aborted, got {:?}",
        journal.repo().records()[5]
    );
    drop(journal);
    cleanup(&path);
}

#[test]
fn unknown_usage_is_optional_and_keeps_operation_attempt_correlation() {
    let path = fixture_path("unknown-usage");
    let repo = JsonlRepo::create(&path, header("unknown-usage")).expect("create repo");
    let mut journal = ManualRunJournal::start(repo, spec()).expect("start journal");
    journal
        .finish(ProviderResponse::new(
            "answer with unknown usage",
            Some(DurableUsage {
                operation_id: "executor-value-is-rebound".into(),
                attempt_id: "executor-value-is-rebound".into(),
                input_tokens: None,
                output_tokens: None,
            }),
        ))
        .expect("finish with usage");

    assert_eq!(journal.repo().records().len(), 7);
    assert!(matches!(
        &journal.repo().records()[4],
        DurableRecord::Usage { seq: 5, usage }
            if usage.operation_id == "op-1"
                && usage.attempt_id == "attempt-1"
                && usage.input_tokens.is_none()
                && usage.output_tokens.is_none()
    ));
    assert!(matches!(
        &journal.repo().records()[5],
        DurableRecord::Operation { seq: 6, operation }
            if matches!(operation.kind, DurableOperationKind::ProviderAttemptFinished { ref attempt_id, .. } if attempt_id == "attempt-1")
    ));
    drop(journal);
    cleanup(&path);
}
