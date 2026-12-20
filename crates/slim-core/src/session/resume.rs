use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::attempts::{AttemptLedger, AttemptLedgerError};
use super::jsonl_repo::{parse_bytes, FileStamp, ParsedJsonl, ResidentSession};
use super::queue::{DurableQueue, DurableQueueError, QueueItem};
use super::reducer::{restore_records, DurableState, EntryIndex, ReduceError};
use super::repository::{DurableAppendValidator, DurableRepo};
use super::schema_v2::{
    DurableOperationKind, DurableRecord, DurableSessionHeader, MAX_DURABLE_SESSION_BYTES,
};
use super::tool_phases::{ReplayItem, ToolPhaseError, ToolPhaseLedger};
use super::{JsonlRepo, SessionFormat, SessionHeader};

#[cfg(test)]
thread_local! {
    static RESTORE_RECORDS_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn take_restore_records_calls() -> usize {
    RESTORE_RECORDS_CALLS.with(|count| count.replace(0))
}

fn counted_restore_records(records: &[DurableRecord]) -> Result<DurableState, ReduceError> {
    #[cfg(test)]
    RESTORE_RECORDS_CALLS.with(|count| count.set(count.get().saturating_add(1)));
    restore_records(records)
}

/// Read-only result of inspecting one durable session file.
///
/// A preflight never opens a writable handle, quarantines a tail, inserts a
/// separator, or truncates bytes. Callers must choose `recover_durable_v2`
/// explicitly before asking a repository to repair a torn tail.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionPreflight {
    pub path: PathBuf,
    pub format: Option<SessionFormat>,
    pub session_id: Option<String>,
    pub header: Option<DurableSessionHeader>,
    pub status: PreflightStatus,
    pub last_seq: Option<u64>,
    pub next_seq: Option<u64>,
    pub sequence_overflow: bool,
    pub needs_separator: bool,
    pub summary: SessionSummary,
    pub records: Vec<DurableRecord>,
    /// Set when this snapshot came from an open repository
    /// ([`Self::from_open_repo`]): what that handle had written, so reopening
    /// an unchanged file skips the full parse. Read-only preflights leave it
    /// `None`.
    pub resident: Option<ResidentSession>,
    /// The provider history this process rebuilt from the first records of
    /// this snapshot, so the next run extends it
    /// ([`super::rebuild_provider_history_from`]) instead of replaying the
    /// whole session. Only a run's own end-of-run snapshot carries one.
    pub rebuilt: Option<super::RebuiltPrefix>,
}

impl SessionPreflight {
    /// Snapshot a repo that is already open and healthy. Callers that just
    /// appended can hand this back instead of re-reading the file.
    pub fn from_open_repo(repo: &JsonlRepo) -> Self {
        let last_seq = repo.records().last().map(DurableRecord::seq);
        let sequence_overflow = last_seq == Some(u64::MAX);
        Self {
            path: repo.path().to_path_buf(),
            format: Some(SessionFormat::DurableV2),
            session_id: Some(repo.header().id.clone()),
            header: Some(repo.header().clone()),
            status: PreflightStatus::Healthy,
            last_seq,
            next_seq: last_seq
                .and_then(|seq| seq.checked_add(1))
                .or_else(|| last_seq.is_none().then_some(0)),
            sequence_overflow,
            needs_separator: false,
            summary: summarize(repo.records()),
            records: repo.records().to_vec(),
            resident: repo.resident(),
            rebuilt: None,
        }
    }

    /// Reopen the session for appending and require that it still holds
    /// exactly this snapshot's header and records
    /// ([`JsonlRepo::open_no_repair_expected`]). When the snapshot carries the
    /// resident state of the handle that wrote it and the file is unchanged
    /// since, the records and validator are reused without parsing the file.
    pub fn open_expected(&self) -> io::Result<JsonlRepo> {
        let header = self.header.as_ref().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "missing durable session header")
        })?;
        JsonlRepo::open_no_repair_expected_resident(
            &self.path,
            header,
            &self.records,
            self.resident.as_ref(),
        )
    }

    /// Reopen the session for appending without repair, accepting whatever
    /// healthy content it now holds ([`JsonlRepo::open_no_repair`]). An
    /// unchanged file is reused from this snapshot instead of parsed.
    pub fn reopen_no_repair(&self) -> io::Result<JsonlRepo> {
        match self.header.as_ref() {
            Some(header) => JsonlRepo::open_no_repair_hinted(
                &self.path,
                header,
                &self.records,
                self.resident.as_ref(),
            ),
            None => JsonlRepo::open_no_repair(&self.path),
        }
    }

    pub fn can_resume_v2(&self) -> bool {
        self.format == Some(SessionFormat::DurableV2)
            && self.status == PreflightStatus::Healthy
            && !self.needs_separator
            && !self.sequence_overflow
    }
}

/// The file has either a confirmed healthy prefix or an explicit condition
/// that requires a caller decision. Invalid content is never silently treated
/// as a recoverable tail.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PreflightStatus {
    Healthy,
    TornTail {
        valid_offset: u64,
        tail_bytes: usize,
    },
    Invalid {
        message: String,
    },
    UnsupportedSchema {
        schema_version: u32,
    },
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SessionSummary {
    pub terminal_operation_ids: Vec<String>,
    pub claimed_operation_ids: Vec<String>,
    pub suspended_operation_ids: Vec<String>,
    pub pending_operation_ids: Vec<String>,
}

impl SessionSummary {
    pub fn terminal_count(&self) -> usize {
        self.terminal_operation_ids.len()
    }

    pub fn claimed_count(&self) -> usize {
        self.claimed_operation_ids.len()
    }

    pub fn suspended_count(&self) -> usize {
        self.suspended_operation_ids.len()
    }

    pub fn pending_count(&self) -> usize {
        self.pending_operation_ids.len()
    }
}

/// Pure preflight for a session path. Filesystem failures are returned as IO
/// errors; malformed or unsupported session content is represented in the
/// returned status so the caller can report it without mutating the file.
pub fn preflight_session(path: impl AsRef<Path>) -> io::Result<SessionPreflight> {
    let path = fs::canonicalize(path.as_ref())?;
    let mut file = File::open(&path)?;
    let stamp_before_read = FileStamp::of(&file).ok();
    let file_len = file.metadata()?.len();
    if file_len > MAX_DURABLE_SESSION_BYTES {
        return Ok(invalid_report(
            path,
            PreflightStatus::Invalid {
                message: "durable session file exceeds the 64 MiB limit".into(),
            },
        ));
    }
    let mut bytes = Vec::with_capacity(file_len as usize);
    (&mut file)
        .take(MAX_DURABLE_SESSION_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_DURABLE_SESSION_BYTES {
        return Ok(invalid_report(
            path,
            PreflightStatus::Invalid {
                message: "durable session file exceeds the 64 MiB limit".into(),
            },
        ));
    }
    let first_line = bytes
        .split_inclusive(|byte| *byte == b'\n')
        .next()
        .unwrap_or(&[]);
    if first_line.is_empty() {
        return Ok(invalid_report(
            path,
            PreflightStatus::Invalid {
                message: "session file is empty".into(),
            },
        ));
    }
    let first_value: Value = match serde_json::from_slice(first_line) {
        Ok(value) => value,
        Err(error) => {
            return Ok(invalid_report(
                path,
                PreflightStatus::Invalid {
                    message: error.to_string(),
                },
            ));
        }
    };
    let object = match first_value.as_object() {
        Some(object) => object,
        None => {
            return Ok(invalid_report(
                path,
                PreflightStatus::Invalid {
                    message: "session header must be an object".into(),
                },
            ));
        }
    };
    if object.get("type").and_then(Value::as_str) != Some("session") {
        return Ok(invalid_report(
            path,
            PreflightStatus::Invalid {
                message: "session header type must be session".into(),
            },
        ));
    }
    let Some(schema_version) = object.get("schema_version").and_then(Value::as_u64) else {
        return Ok(invalid_report(
            path,
            PreflightStatus::Invalid {
                message: "session header schema_version is invalid".into(),
            },
        ));
    };
    let schema_version = match u32::try_from(schema_version) {
        Ok(version) => version,
        Err(_) => {
            return Ok(invalid_report(
                path,
                PreflightStatus::UnsupportedSchema {
                    schema_version: u32::MAX,
                },
            ));
        }
    };

    if schema_version == super::CURRENT_SCHEMA_VERSION {
        let header = match serde_json::from_value::<SessionHeader>(first_value) {
            Ok(header) => header,
            Err(error) => {
                return Ok(invalid_report(
                    path,
                    PreflightStatus::Invalid {
                        message: error.to_string(),
                    },
                ));
            }
        };
        return Ok(SessionPreflight {
            path,
            format: Some(SessionFormat::LegacyV1),
            session_id: Some(header.id),
            header: None,
            status: PreflightStatus::UnsupportedSchema { schema_version },
            last_seq: None,
            next_seq: None,
            sequence_overflow: false,
            needs_separator: false,
            summary: SessionSummary::default(),
            records: Vec::new(),
            resident: None,
            rebuilt: None,
        });
    }
    if schema_version != super::schema_v2::DURABLE_SCHEMA_VERSION {
        return Ok(invalid_report(
            path,
            PreflightStatus::UnsupportedSchema { schema_version },
        ));
    }

    let parsed = match parse_bytes(bytes) {
        Ok(parsed) => parsed,
        Err(error) => {
            return Ok(invalid_report(
                path,
                PreflightStatus::Invalid {
                    message: error.to_string(),
                },
            ));
        }
    };
    let header = match parsed.header.clone() {
        Some(header) => header,
        None => {
            return Ok(invalid_report(
                path,
                PreflightStatus::Invalid {
                    message: "missing durable session header".into(),
                },
            ));
        }
    };
    let validator = match DurableAppendValidator::from_records(&parsed.records) {
        Ok(validator) => validator,
        Err(error) => {
            let status = PreflightStatus::Invalid {
                message: error.to_string(),
            };
            return Ok(v2_report(path, header, status, parsed));
        }
    };

    let status = parsed
        .torn_tail
        .as_ref()
        .map(|tail| PreflightStatus::TornTail {
            valid_offset: parsed.valid_offset as u64,
            tail_bytes: tail.len(),
        })
        .unwrap_or(PreflightStatus::Healthy);
    let empty = parsed.records.is_empty();
    // A healthy prefix read while the file did not change can be reopened for
    // appending without parsing it again (see `ResidentSession`).
    let resident = match (stamp_before_read, FileStamp::of(&file).ok()) {
        (Some(before), Some(after))
            if status == PreflightStatus::Healthy && !parsed.needs_separator =>
        {
            ResidentSession::observed(before, after, &header, &parsed.records, validator)
        }
        _ => None,
    };
    let mut report = v2_report(path, header, status, parsed);
    report.resident = resident;
    if empty {
        report.next_seq = Some(0);
    }
    Ok(report)
}

/// Shared shape of every v2 report. An empty prefix has no `next_seq` here;
/// the healthy path sets it to 0.
fn v2_report(
    path: PathBuf,
    header: DurableSessionHeader,
    status: PreflightStatus,
    parsed: ParsedJsonl,
) -> SessionPreflight {
    let last_seq = parsed.records.last().map(DurableRecord::seq);
    SessionPreflight {
        path,
        format: Some(SessionFormat::DurableV2),
        session_id: Some(header.id.clone()),
        header: Some(header),
        status,
        last_seq,
        next_seq: last_seq.and_then(|seq| seq.checked_add(1)),
        sequence_overflow: last_seq == Some(u64::MAX),
        needs_separator: parsed.needs_separator,
        summary: summarize(&parsed.records),
        records: parsed.records,
        resident: None,
        rebuilt: None,
    }
}

/// Perform the only mutating recovery action for v2 JSONL. This delegates to
/// the existing repository repair after a read-only preflight has established
/// that the path is v2 and not semantically invalid.
pub fn recover_durable_v2(path: impl AsRef<Path>) -> io::Result<JsonlRepo> {
    // JsonlRepo::open pins the data handle, derives the canonical path from
    // that handle, acquires the lock, validates the same parsed prefix, and
    // only then performs the explicit repair. Avoiding a separate preflight
    // here closes the preflight->open TOCTOU window.
    JsonlRepo::open(path)
}

#[derive(Debug)]
pub enum ResumePlanError {
    UnsupportedSchema { schema_version: Option<u32> },
    PreflightNotHealthy { status: PreflightStatus },
    SequenceOverflow,
    Repository(io::Error),
    Reducer(ReduceError),
    Attempts(AttemptLedgerError),
    Tools(ToolPhaseError),
    Queue(DurableQueueError),
}

impl fmt::Display for ResumePlanError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedSchema { schema_version } => {
                write!(
                    formatter,
                    "resume requires durable schema v2, got {schema_version:?}"
                )
            }
            Self::PreflightNotHealthy { status } => {
                write!(formatter, "resume requires explicit recovery: {status:?}")
            }
            Self::SequenceOverflow => formatter.write_str("durable session sequence overflowed"),
            Self::Repository(error) => {
                write!(formatter, "resume repository handoff failed: {error}")
            }
            Self::Reducer(error) => write!(formatter, "resume reducer failed: {error}"),
            Self::Attempts(error) => write!(formatter, "resume attempt ledger failed: {error}"),
            Self::Tools(error) => write!(formatter, "resume tool ledger failed: {error}"),
            Self::Queue(error) => write!(formatter, "resume queue failed: {error}"),
        }
    }
}

impl std::error::Error for ResumePlanError {}

/// Pure reconstruction of all durable state needed by a headless resume.
/// The plan contains data only; no executor, provider, tool, or queue worker
/// is retained and no effect is invoked while constructing it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResumePlan {
    state: DurableState,
    attempts: AttemptLedger,
    tools: ToolPhaseLedger,
    queue: DurableQueue,
    tool_replays: Vec<ReplayItem>,
    pending_queue: Vec<QueueItem>,
}

impl ResumePlan {
    pub fn from_records(records: &[DurableRecord]) -> Result<Self, ResumePlanError> {
        let state = counted_restore_records(records).map_err(ResumePlanError::Reducer)?;
        let attempts =
            AttemptLedger::from_validated_records(records).map_err(ResumePlanError::Attempts)?;
        let tools =
            ToolPhaseLedger::from_validated_records(records).map_err(ResumePlanError::Tools)?;
        let queue = DurableQueue::from_records(records.len().max(1), records)
            .map_err(ResumePlanError::Queue)?;
        let tool_replays = super::tool_phases::ReplayPlan::from_ledger(&tools)
            .pending()
            .into_iter()
            .cloned()
            .collect();
        let pending_queue = queue.pending();
        Ok(Self {
            state,
            attempts,
            tools,
            queue,
            tool_replays,
            pending_queue,
        })
    }

    pub fn state(&self) -> &DurableState {
        &self.state
    }

    pub fn attempts(&self) -> &AttemptLedger {
        &self.attempts
    }

    pub fn tools(&self) -> &ToolPhaseLedger {
        &self.tools
    }

    pub fn queue(&self) -> &DurableQueue {
        &self.queue
    }

    /// Only explicitly safe, unfinished tool calls are exposed. Never-policy
    /// and already-finished calls are intentionally absent.
    pub fn tool_replays(&self) -> &[ReplayItem] {
        &self.tool_replays
    }

    pub fn pending_queue(&self) -> &[QueueItem] {
        &self.pending_queue
    }
}

fn check_resume_preflight(preflight: &SessionPreflight) -> Result<(), ResumePlanError> {
    if preflight.format != Some(SessionFormat::DurableV2) {
        return Err(ResumePlanError::UnsupportedSchema {
            schema_version: preflight
                .format
                .and_then(|format| (format == SessionFormat::LegacyV1).then_some(1)),
        });
    }
    if preflight.status != PreflightStatus::Healthy || preflight.needs_separator {
        return Err(ResumePlanError::PreflightNotHealthy {
            status: preflight.status.clone(),
        });
    }
    if preflight.sequence_overflow {
        return Err(ResumePlanError::SequenceOverflow);
    }
    Ok(())
}

/// Validates all [`ResumePlan`] invariants (entry index, attempts, tool phases
/// including legacy tool phase rejection, and queue lifecycle) for an
/// already-loaded preflight without cloning [`DurableState`] via
/// `restore_records` or copying `records`.
pub fn validate_resume_plan_from_preflight(
    preflight: &SessionPreflight,
) -> Result<(), ResumePlanError> {
    check_resume_preflight(preflight)?;
    let records = &preflight.records;
    let mut entry_index = EntryIndex::default();
    for record in records {
        entry_index
            .apply(record)
            .map_err(ResumePlanError::Reducer)?;
    }
    AttemptLedger::from_validated_records(records).map_err(ResumePlanError::Attempts)?;
    ToolPhaseLedger::validate_after_attempts(records).map_err(ResumePlanError::Tools)?;
    DurableQueue::from_records(records.len().max(1), records).map_err(ResumePlanError::Queue)?;
    Ok(())
}

pub fn resume_plan_from_preflight(
    preflight: &SessionPreflight,
) -> Result<ResumePlan, ResumePlanError> {
    check_resume_preflight(preflight)?;
    ResumePlan::from_records(&preflight.records)
}

/// Pin and reopen the exact healthy prefix that was observed by a read-only
/// preflight, then build the plan from that same repository handle. A healthy
/// replacement at the path is rejected before any append can occur.
pub fn open_resume_v2(
    preflight: &SessionPreflight,
) -> Result<(JsonlRepo, ResumePlan), ResumePlanError> {
    check_resume_preflight(preflight)?;
    let repo = preflight
        .open_expected()
        .map_err(ResumePlanError::Repository)?;
    let plan = ResumePlan::from_records(repo.records())?;
    Ok((repo, plan))
}

pub fn resume_plan_from_path(path: impl AsRef<Path>) -> Result<ResumePlan, ResumePlanError> {
    let report = preflight_session(path).map_err(|error| ResumePlanError::PreflightNotHealthy {
        status: PreflightStatus::Invalid {
            message: error.to_string(),
        },
    })?;
    resume_plan_from_preflight(&report)
}

fn summarize(records: &[DurableRecord]) -> SessionSummary {
    #[derive(Clone, Copy, Eq, PartialEq)]
    enum State {
        Pending,
        Claimed,
        Suspended,
        Terminal,
    }

    let mut states = BTreeMap::<String, State>::new();
    for record in records {
        let DurableRecord::Operation { operation, .. } = record else {
            continue;
        };
        let state = states
            .entry(operation.operation_id.clone())
            .or_insert(State::Pending);
        *state = match operation.kind {
            DurableOperationKind::QueueIntent { .. }
            | DurableOperationKind::Started { .. }
            | DurableOperationKind::ProviderAttemptStarted { .. }
            | DurableOperationKind::ProviderAttemptFinished { .. }
            | DurableOperationKind::ProviderAttemptFailed { .. }
            | DurableOperationKind::RetryConfigured { .. }
            | DurableOperationKind::ToolIntent { .. }
            | DurableOperationKind::ToolFinished { .. }
            | DurableOperationKind::ToolPhaseIntent { .. }
            | DurableOperationKind::ToolPhaseStarted { .. }
            | DurableOperationKind::ToolPhaseOutput { .. }
            | DurableOperationKind::ToolPhaseFinished { .. } => *state,
            DurableOperationKind::Claimed => State::Claimed,
            DurableOperationKind::Suspended { .. } => State::Suspended,
            DurableOperationKind::Finished { .. } | DurableOperationKind::Aborted => {
                State::Terminal
            }
        };
    }

    let mut summary = SessionSummary::default();
    for (operation_id, state) in states {
        match state {
            State::Terminal => summary.terminal_operation_ids.push(operation_id),
            State::Claimed => summary.claimed_operation_ids.push(operation_id),
            State::Suspended => summary.suspended_operation_ids.push(operation_id),
            State::Pending => summary.pending_operation_ids.push(operation_id),
        }
    }
    summary
}

fn invalid_report(path: PathBuf, status: PreflightStatus) -> SessionPreflight {
    SessionPreflight {
        path,
        format: None,
        session_id: None,
        header: None,
        status,
        last_seq: None,
        next_seq: None,
        sequence_overflow: false,
        needs_separator: false,
        summary: SessionSummary::default(),
        records: Vec::new(),
        resident: None,
        rebuilt: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::schema_v2::{
        DurableEntry, DurableEntryRole, DurableOperation, DurableOutcome, ReplayPolicy,
    };
    use std::time::{SystemTime, UNIX_EPOCH};

    fn test_dir(label: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "slim-resume-unit-{label}-{}-{stamp}",
            std::process::id()
        ));
        fs::create_dir(&dir).expect("create temp dir");
        dir
    }

    fn user_entry(seq: u64, operation_id: &str, entry_id: &str) -> DurableRecord {
        DurableRecord::Entry {
            seq,
            entry: DurableEntry {
                entry_id: entry_id.into(),
                role: DurableEntryRole::User,
                content: "hello".into(),
                parent_entry_id: None,
                operation_id: operation_id.into(),
                tool_call_id: None,
                tool_calls: Vec::new(),
                content_blocks: Vec::new(),
            },
        }
    }

    fn op(seq: u64, operation_id: &str, kind: DurableOperationKind) -> DurableRecord {
        DurableRecord::Operation {
            seq,
            operation: DurableOperation {
                operation_id: operation_id.into(),
                kind,
            },
        }
    }

    #[test]
    fn preflight_and_validate_resume_plan_avoid_restore_records_while_resume_plan_restores_once() {
        let dir = test_dir("5c6-counts");
        let path = dir.join("session.jsonl");
        let mut repo = JsonlRepo::create(
            &path,
            DurableSessionHeader::new("resume-5c6", "now", "/tmp", None, None),
        )
        .expect("create repo");
        repo.append_batch(vec![
            user_entry(0, "op-1", "entry-0"),
            op(
                1,
                "op-1",
                DurableOperationKind::Started {
                    input_entry_id: "entry-0".into(),
                },
            ),
            op(
                2,
                "op-1",
                DurableOperationKind::ToolPhaseIntent {
                    batch_id: "b-1".into(),
                    batch_index: 0,
                    batch_limit: 1,
                    tool_call_id: "call-1".into(),
                    tool_name: "read".into(),
                    replay_policy: ReplayPolicy::Safe,
                    input_redacted: "{}".into(),
                },
            ),
            op(
                3,
                "op-2",
                DurableOperationKind::QueueIntent {
                    input_entry_id: None,
                },
            ),
        ])
        .expect("append records");
        drop(repo);

        take_restore_records_calls();
        let preflight = preflight_session(&path).expect("preflight");
        validate_resume_plan_from_preflight(&preflight).expect("validate resume plan");
        assert_eq!(
            take_restore_records_calls(),
            0,
            "preflight_session + validate_resume_plan_from_preflight must not call restore_records"
        );

        let plan = ResumePlan::from_records(&preflight.records).expect("build resume plan");
        assert_eq!(
            take_restore_records_calls(),
            1,
            "ResumePlan::from_records must call restore_records exactly once"
        );
        assert_eq!(plan.tool_replays().len(), 1);
        assert_eq!(plan.pending_queue().len(), 1);

        fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn validate_resume_plan_from_preflight_enforces_all_resume_invariants() {
        let base_preflight = |records: Vec<DurableRecord>| SessionPreflight {
            path: PathBuf::from("session.jsonl"),
            format: Some(SessionFormat::DurableV2),
            session_id: Some("s-1".into()),
            header: Some(DurableSessionHeader::new("s-1", "now", "/tmp", None, None)),
            status: PreflightStatus::Healthy,
            last_seq: records.last().map(DurableRecord::seq),
            next_seq: Some(records.last().map_or(0, |r| r.seq() + 1)),
            sequence_overflow: false,
            needs_separator: false,
            summary: SessionSummary::default(),
            records,
            resident: None,
            rebuilt: None,
        };

        // Legacy tool phase must be rejected.
        let legacy_tool = base_preflight(vec![
            user_entry(0, "op-1", "entry-0"),
            op(
                1,
                "op-1",
                DurableOperationKind::Started {
                    input_entry_id: "entry-0".into(),
                },
            ),
            op(
                2,
                "op-1",
                DurableOperationKind::ToolIntent {
                    tool_call_id: "legacy-call".into(),
                    tool_name: "read".into(),
                    replay_policy: ReplayPolicy::Safe,
                },
            ),
        ]);
        assert!(matches!(
            validate_resume_plan_from_preflight(&legacy_tool),
            Err(ResumePlanError::Tools(ToolPhaseError::LegacyToolPhase))
        ));

        // Queue invariant (Claimed without QueueIntent) must be rejected.
        let orphan_claimed = base_preflight(vec![
            user_entry(0, "op-1", "entry-0"),
            op(
                1,
                "op-1",
                DurableOperationKind::Started {
                    input_entry_id: "entry-0".into(),
                },
            ),
            op(2, "op-1", DurableOperationKind::Claimed),
        ]);
        assert!(matches!(
            validate_resume_plan_from_preflight(&orphan_claimed),
            Err(ResumePlanError::Queue(_))
        ));

        // Reducer invariant (missing input entry) must be rejected.
        let missing_input = base_preflight(vec![op(
            0,
            "op-1",
            DurableOperationKind::Started {
                input_entry_id: "missing".into(),
            },
        )]);
        assert!(matches!(
            validate_resume_plan_from_preflight(&missing_input),
            Err(ResumePlanError::Reducer(
                ReduceError::MissingInputEntry { .. }
            ))
        ));

        // Attempt invariant (finish attempt without start) must be rejected.
        let bad_attempt = base_preflight(vec![
            user_entry(0, "op-1", "entry-0"),
            op(
                1,
                "op-1",
                DurableOperationKind::Started {
                    input_entry_id: "entry-0".into(),
                },
            ),
            op(
                2,
                "op-1",
                DurableOperationKind::ProviderAttemptFinished {
                    attempt_id: "a-1".into(),
                    outcome: DurableOutcome::Success,
                },
            ),
        ]);
        assert!(matches!(
            validate_resume_plan_from_preflight(&bad_attempt),
            Err(ResumePlanError::Attempts(_))
        ));
    }

    #[test]
    fn preflight_session_single_read_handles_empty_v1_healthy_and_torn_tail() {
        let dir = std::env::temp_dir().join(format!(
            "slim-preflight-single-read-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        fs::create_dir_all(&dir).expect("create dir");

        let empty = dir.join("empty.jsonl");
        fs::write(&empty, b"").expect("write empty");
        assert!(matches!(
            preflight_session(&empty).expect("empty preflight").status,
            PreflightStatus::Invalid { .. }
        ));

        let v1 = dir.join("v1.jsonl");
        fs::write(
            &v1,
            r#"{"type":"session","schema_version":1,"id":"s1","timestamp":"0","cwd":"/tmp"}"#,
        )
        .expect("write v1");
        let v1_report = preflight_session(&v1).expect("v1 preflight");
        assert_eq!(v1_report.format, Some(SessionFormat::LegacyV1));
        assert!(matches!(
            v1_report.status,
            PreflightStatus::UnsupportedSchema { schema_version: 1 }
        ));

        let healthy = dir.join("healthy.jsonl");
        let header = DurableSessionHeader::new("s-healthy", "10", "/tmp", None, None);
        let mut repo = super::super::jsonl_repo::JsonlRepo::create(&healthy, header)
            .expect("create healthy");
        repo.append(user_entry(0, "op-1", "entry-0"))
            .expect("append entry");
        drop(repo);
        let healthy_report = preflight_session(&healthy).expect("healthy preflight");
        assert_eq!(healthy_report.status, PreflightStatus::Healthy);
        assert!(healthy_report.resident.is_some());
        assert_eq!(healthy_report.records.len(), 1);

        let torn = dir.join("torn.jsonl");
        let mut raw = fs::read(&healthy).expect("read healthy");
        raw.extend_from_slice(br#"{"type":"entry","seq":1"#);
        fs::write(&torn, &raw).expect("write torn");
        assert!(matches!(
            preflight_session(&torn).expect("torn preflight").status,
            PreflightStatus::TornTail { .. }
        ));

        fs::remove_dir_all(dir).expect("cleanup");
    }
}
