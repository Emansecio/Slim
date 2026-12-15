use super::*;

pub(super) fn push_runtime_event(
    app: &mut AppHandle,
    next_seq: &mut u64,
    kind: crate::EventKind,
) -> Result<(), ProviderError> {
    let persistence = if crate::session::ManualRunJournal::event_persists_to_journal(&kind) {
        if let Some(journal) = &app.run_journal {
            // Only hand the worker thread over via `block_in_place` when this
            // event will actually sync to disk (or write an artifact); unsynced
            // journal appends and deferred read-only/wave outputs stay inline.
            if on_multi_thread_runtime()
                && crate::session::ManualRunJournal::event_reaches_disk(&kind)
            {
                let mut guard = lock_journal(journal)?;
                if guard.will_sync_event(&kind) {
                    tokio::task::block_in_place(|| {
                        guard.record_event(&kind).map_err(journal_error)
                    })
                } else {
                    guard.record_event(&kind).map_err(journal_error)
                }
            } else {
                lock_journal(journal)
                    .and_then(|mut guard| guard.record_event(&kind).map_err(journal_error))
            }
        } else {
            Ok(())
        }
    } else {
        Ok(())
    };
    // An event the journal refused is not shown either: the UI and the
    // durable record must agree on what happened when the session resumes.
    persistence?;
    app.push_event(crate::SessionEvent::new(*next_seq, kind))
        .map_err(event_rejected)?;
    *next_seq = checked_next_seq(*next_seq)?;
    Ok(())
}

/// Runs a journal append that syncs to disk. On a multi-thread runtime the
/// worker hands its other tasks over for the duration of the fsync, as
/// `push_runtime_event` does for events.
pub(super) fn journal_io<T>(append: impl FnOnce() -> T) -> T {
    if on_multi_thread_runtime() {
        tokio::task::block_in_place(append)
    } else {
        append()
    }
}

/// Runs CPU-bound work (encoding a large request) off the worker's task
/// queue: on a multi-thread runtime the worker hands its other tasks over for
/// the duration, as [`journal_io`] does for an fsync.
pub(super) fn cpu_bound<T>(work: impl FnOnce() -> T) -> T {
    if on_multi_thread_runtime() {
        tokio::task::block_in_place(work)
    } else {
        work()
    }
}

/// Whether blocking here would block other tasks of a multi-thread Tokio
/// runtime; `block_in_place` panics on a current-thread one (tests).
fn on_multi_thread_runtime() -> bool {
    tokio::runtime::Handle::try_current()
        .is_ok_and(|handle| handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
}

pub(super) fn push_tool_started_notice(
    app: &mut AppHandle,
    next_seq: &mut u64,
    batch_id: &str,
    calls: &[ProviderToolCall],
    notice: ToolStartedNotice,
) -> Result<(), ProviderError> {
    let Some(call) = calls.get(notice.index) else {
        return Err(ProviderError::InvalidResponse {
            message: format!("tool start notice index {} is out of range", notice.index),
        });
    };
    push_runtime_event(
        app,
        next_seq,
        crate::EventKind::ToolStarted {
            batch_id: batch_id.to_owned(),
            call_id: call.id.clone(),
            name: call.name.clone(),
            arguments: notice.arguments,
        },
    )
}

pub(super) fn drain_tool_started_notices(
    app: &mut AppHandle,
    next_seq: &mut u64,
    batch_id: &str,
    calls: &[ProviderToolCall],
    started_rx: &mut tokio::sync::mpsc::Receiver<ToolStartedNotice>,
) -> Result<(), ProviderError> {
    while let Ok(notice) = started_rx.try_recv() {
        push_tool_started_notice(app, next_seq, batch_id, calls, notice)?;
    }
    Ok(())
}

/// Structured facts that follow a call's `ToolOutput`: the backing process
/// and, for a successful patch, its display diff (already redacted).
pub(super) fn push_tool_result_facts(
    app: &mut AppHandle,
    next_seq: &mut u64,
    batch_id: &str,
    call_id: &str,
    name: &str,
    process: Option<&crate::process::ProcessExecutionFacts>,
    edit_diff: Option<crate::ToolEditDiff>,
) -> Result<(), ProviderError> {
    if let Some(process) = process {
        push_runtime_event(
            app,
            next_seq,
            crate::EventKind::ToolProcessFinished {
                batch_id: batch_id.to_owned(),
                call_id: call_id.to_owned(),
                name: name.to_owned(),
                process: process.clone(),
            },
        )?;
    }
    if let Some(diff) = edit_diff {
        push_runtime_event(
            app,
            next_seq,
            crate::EventKind::ToolEditApplied {
                batch_id: batch_id.to_owned(),
                call_id: call_id.to_owned(),
                name: name.to_owned(),
                diff,
            },
        )?;
    }
    Ok(())
}

/// Replace only the exact admission prefix generated for a known prepared
/// invocation. This lets an in-batch evidence alias carry the current call's
/// notes without treating arbitrary tool output as a marker.
pub(super) fn replace_admission_prefix(output: &mut String, from: &[String], to: &[String]) {
    if let Some(prefix) = crate::tools::admission_output_prefix(from) {
        if output.starts_with(&prefix) {
            output.drain(..prefix.len());
        }
    }
    if let Some(prefix) = crate::tools::admission_output_prefix(to) {
        output.insert_str(0, &prefix);
    }
}

pub(super) fn journal_error(error: impl std::fmt::Display) -> ProviderError {
    ProviderError::InvalidResponse {
        message: error.to_string(),
    }
}

/// The durable run journal, or the error of a poisoned lock.
pub(super) fn lock_journal(
    journal: &Mutex<crate::session::ManualRunJournal>,
) -> Result<std::sync::MutexGuard<'_, crate::session::ManualRunJournal>, ProviderError> {
    journal
        .lock()
        .map_err(|_| journal_error("durable run lock poisoned"))
}

/// A session event the app refused (`push_event`'s static reason).
pub(super) fn event_rejected(message: &'static str) -> ProviderError {
    ProviderError::InvalidResponse {
        message: message.into(),
    }
}

pub(crate) fn persist_provider_call(
    journal: &Option<Arc<Mutex<crate::session::ManualRunJournal>>>,
    telemetry: ProviderCallTelemetry,
) -> Result<Option<String>, ProviderError> {
    let Some(journal) = journal else {
        return Ok(None);
    };
    journal_io(|| {
        lock_journal(journal)?
            .record_provider_call(&telemetry)
            .map(Some)
            .map_err(journal_error)
    })
}

pub(crate) fn persist_tool_batch(
    journal: &Option<Arc<Mutex<crate::session::ManualRunJournal>>>,
    batch_id: &str,
    calls: &[crate::provider::ProviderToolCall],
    wall_ms: u64,
) -> Result<(), ProviderError> {
    let Some(journal) = journal else {
        return Ok(());
    };
    let call_ids: Vec<&str> = calls.iter().map(|call| call.id.as_str()).collect();
    journal_io(|| {
        lock_journal(journal)?
            .record_tool_batch(batch_id, &call_ids, wall_ms)
            .map_err(journal_error)
    })
}

pub(crate) fn persist_provider_validation_failure(
    journal: &Option<Arc<Mutex<crate::session::ManualRunJournal>>>,
    provider_call_id: Option<&str>,
    error: &ProviderError,
) -> Result<(), ProviderError> {
    let (Some(journal), Some(provider_call_id)) = (journal, provider_call_id) else {
        return Ok(());
    };
    journal_io(|| {
        lock_journal(journal)?
            .record_provider_validation_failure(provider_call_id, error)
            .map_err(journal_error)
    })
}

pub(super) fn push_runtime_transient_event(
    app: &mut AppHandle,
    next_seq: &mut u64,
    kind: crate::EventKind,
) -> Result<(), ProviderError> {
    app.push_transient_event(crate::SessionEvent::new(*next_seq, kind))
        .map_err(event_rejected)?;
    *next_seq = checked_next_seq(*next_seq)?;
    Ok(())
}

/// One transient `ToolProgress` event for a running call, `preview` redacted
/// with `sensitive_values`. A failed push is returned: the caller decides
/// whether it also cancels the call.
pub(super) fn push_tool_progress(
    app: &mut AppHandle,
    next_seq: &mut u64,
    sensitive_values: &[String],
    invocation: ToolInvocation<'_>,
    preview: &str,
) -> Result<(), ProviderError> {
    push_runtime_transient_event(
        app,
        next_seq,
        crate::EventKind::ToolProgress {
            batch_id: invocation.batch_id.into(),
            call_id: invocation.call_id.into(),
            name: invocation.name.into(),
            preview: redact_values(sensitive_values, preview),
        },
    )
}

pub(super) fn checked_next_seq(seq: u64) -> Result<u64, ProviderError> {
    seq.checked_add(1)
        .ok_or_else(|| ProviderError::InvalidResponse {
            message: "event sequence overflow".into(),
        })
}

pub(super) fn usage_since(app: &AppHandle, start: usize) -> UsageTotals {
    UsageTotals::from_events(app.events().get(start..).unwrap_or_default(), false)
}

pub(super) fn duration_millis(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

pub(super) fn elapsed_millis(started: Instant) -> u64 {
    duration_millis(started.elapsed())
}

pub(super) fn elapsed_micros(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX)
}

pub(super) fn assistant_text_since(app: &AppHandle, event_start: usize) -> String {
    app.events()
        .get(event_start..)
        .unwrap_or_default()
        .iter()
        .filter_map(|event| match &event.kind {
            crate::EventKind::AssistantTextDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

pub(super) fn tool_calls_since(app: &AppHandle, event_start: usize) -> Vec<ProviderToolCall> {
    app.events()
        .get(event_start..)
        .unwrap_or_default()
        .iter()
        .filter_map(|event| match &event.kind {
            crate::EventKind::ProviderToolCall {
                id,
                name,
                arguments,
            } => Some(ProviderToolCall {
                id: id.clone(),
                name: name.clone(),
                arguments: arguments.clone(),
            }),
            crate::EventKind::ToolCall { name, arguments } => Some(ProviderToolCall {
                id: String::new(),
                name: name.clone(),
                arguments: arguments.clone(),
            }),
            _ => None,
        })
        .collect()
}
