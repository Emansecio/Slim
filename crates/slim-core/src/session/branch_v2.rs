use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};

use super::jsonl_repo::JsonlRepo;
use super::resume::{preflight_session, PreflightStatus};
use super::schema_v2::{DurableOperationKind, DurableRecord, DurableSessionHeader};
use super::SessionFormat;

/// Copy a confirmed v2 prefix into a new durable child without repairing or
/// changing the parent. The child header records the parent and explicit
/// cutoff, and the first valid append sequence is exactly cutoff+1.
pub fn branch_v2(path: impl AsRef<Path>, child_id: &str, cutoff_seq: u64) -> io::Result<PathBuf> {
    let prepared = prepare_durable_branch(path, child_id, cutoff_seq)?;
    drop(JsonlRepo::create_with_records(
        &prepared.path,
        prepared.header,
        prepared.records,
    )?);
    Ok(prepared.path)
}

struct PreparedBranch {
    path: PathBuf,
    header: DurableSessionHeader,
    records: Vec<DurableRecord>,
}

fn prepare_durable_branch(
    path: impl AsRef<Path>,
    child_id: &str,
    cutoff_seq: u64,
) -> io::Result<PreparedBranch> {
    validate_child_id(child_id)?;
    let report = preflight_session(path)?;
    if report.format != Some(SessionFormat::DurableV2) {
        return Err(invalid_input(
            "v2 branch requires a durable schema-v2 parent",
        ));
    }
    match report.status {
        PreflightStatus::Healthy => {}
        PreflightStatus::TornTail { .. } => {
            return Err(invalid_input(
                "branch requires explicit recovery before copying a torn prefix",
            ));
        }
        PreflightStatus::Invalid { .. } | PreflightStatus::UnsupportedSchema { .. } => {
            return Err(invalid_input("branch source is invalid"));
        }
    }
    if report.needs_separator {
        return Err(invalid_input(
            "branch requires explicit recovery before appending a separator",
        ));
    }
    let parent_id = report
        .session_id
        .clone()
        .ok_or_else(|| invalid_input("durable parent id is missing"))?;
    let first_seq = report.records.first().map(DurableRecord::seq);
    let last_seq = report.last_seq.ok_or_else(|| {
        invalid_input("branch cutoff is out of range for an empty durable session")
    })?;
    cutoff_seq
        .checked_add(1)
        .ok_or_else(|| invalid_input("branch cutoff successor overflowed"))?;
    if cutoff_seq < first_seq.unwrap_or(cutoff_seq) || cutoff_seq > last_seq {
        return Err(invalid_input(
            "branch cutoff is outside the confirmed source range",
        ));
    }
    if !report
        .records
        .iter()
        .any(|record| record.seq() == cutoff_seq)
    {
        return Err(invalid_input(
            "branch cutoff must identify a confirmed source record",
        ));
    }
    let parent_path = report.path;
    let parent_directory = parent_path
        .parent()
        .ok_or_else(|| invalid_input("durable parent has no directory"))?;
    let stem = parent_path
        .file_stem()
        .and_then(|value| value.to_str())
        .ok_or_else(|| invalid_input("durable parent filename is invalid"))?;
    let child_path = parent_directory.join(format!("{stem}-{child_id}.jsonl"));
    if child_path.parent() != Some(parent_directory) {
        return Err(invalid_input(
            "durable child path escaped the parent directory",
        ));
    }

    let header = report
        .header
        .ok_or_else(|| invalid_input("durable parent header is missing"))?;
    let child_header = DurableSessionHeader::new(
        child_id,
        header.timestamp,
        header.cwd,
        Some(parent_id),
        Some(cutoff_seq),
    );
    let (records, trailing): (Vec<_>, Vec<_>) = report
        .records
        .into_iter()
        .partition(|record| record.seq() <= cutoff_seq);
    if has_open_operation(&records) {
        return Err(invalid_input(
            "branch cutoff splits an unfinished operation",
        ));
    }
    let included_entries: Vec<&super::DurableEntry> = records
        .iter()
        .filter_map(|record| match record {
            DurableRecord::Entry { entry, .. } => Some(entry),
            _ => None,
        })
        .collect();
    if super::transcript::has_pending_tool_calls(included_entries.iter().copied())
        .map_err(invalid_input)?
    {
        return Err(invalid_input(
            "branch cutoff splits an incomplete tool-call batch",
        ));
    }
    let included_entry_ids: BTreeSet<&str> = included_entries
        .iter()
        .map(|entry| entry.entry_id.as_str())
        .collect();
    let splits_entry_fact = trailing.iter().any(|record| match record {
        DurableRecord::Fact { fact, .. }
            if matches!(
                fact.namespace.as_str(),
                "tool.presentation.v1" | "thinking.blocks.v1"
            ) =>
        {
            included_entry_ids.contains(fact.key.as_str())
        }
        _ => false,
    });
    if splits_entry_fact {
        return Err(invalid_input(
            "branch cutoff omits trailing metadata facts for an included entry",
        ));
    }
    Ok(PreparedBranch {
        path: child_path,
        header: child_header,
        records,
    })
}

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

pub(crate) fn validate_child_id(child_id: &str) -> io::Result<()> {
    if child_id.is_empty() || child_id == "." || child_id == ".." {
        return Err(invalid_input(
            "child id must be non-empty and non-traversal",
        ));
    }
    if !child_id
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        return Err(invalid_input(
            "child id contains path or unsupported characters",
        ));
    }
    Ok(())
}

fn invalid_input(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
