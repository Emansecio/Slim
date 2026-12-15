use std::borrow::Cow;
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, TryLockError};
use std::time::Duration;

use crate::runtime::CancellationToken;
use sha2::{Digest, Sha256};

use super::{
    check_cancellation, digest_bytes, lock_mutex, DependencyKind, DependencyObservation, FastStamp,
    ToolError, ToolExecutionError,
};

pub const MAX_MUTATING_FILE_BYTES: usize = 10 * 1024 * 1024;
pub(super) const UTF8_BOM: char = '\u{feff}';
static PATH_LOCKS: LazyLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static TEMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FilePrecondition {
    ExactText(String),
    /// SHA-256 of the bytes observed by a complete read, before display formatting.
    ObservedDigest([u8; 32]),
}

pub(crate) struct WriteReceipt {
    pub(crate) recovery_note: Option<String>,
    pub(crate) syntax_diagnostic: Option<String>,
    pub(crate) before: Option<String>,
    /// Content digest matching `after.operation_digest` when content is unchanged,
    /// computed once without re-hashing `before` in `tools/mod.rs`.
    pub(crate) before_content_digest: Option<String>,
    pub(crate) dependency: Option<DependencyObservation>,
    pub(crate) after: FastStamp,
    pub(crate) bytes_read: u64,
    pub(crate) written_digest: [u8; 32],
    pub(crate) written_sha256_12: String,
    /// Set only when CRLF/BOM preservation modified the caller's input bytes
    /// before writing; `None` means the caller's original content was written verbatim.
    pub(crate) written_content: Option<String>,
}

pub(super) struct ObservedText {
    pub(super) content: String,
    pub(super) dependency: DependencyObservation,
    pub(super) bytes_read: u64,
    _guard: File,
}

pub fn write_file(
    path: impl AsRef<Path>,
    content: &str,
    precondition: Option<FilePrecondition>,
) -> Result<(), ToolError> {
    let path = resolved_public_path(path.as_ref())?;
    write_file_with_receipt(path, content, precondition, None, &mut || {})
        .map(|_| ())
        .map_err(|failure| failure.error)
}

pub(crate) fn write_file_with_receipt(
    path: impl AsRef<Path>,
    content: &str,
    precondition: Option<FilePrecondition>,
    cancellation: Option<&CancellationToken>,
    on_lock_wait: &mut impl FnMut(),
) -> Result<WriteReceipt, ToolExecutionError> {
    write_file_with_receipt_in_workspace(
        path,
        None,
        content,
        precondition,
        cancellation,
        on_lock_wait,
    )
}

pub(crate) fn write_file_with_receipt_in_workspace(
    path: impl AsRef<Path>,
    canonical_workspace: Option<&Path>,
    content: &str,
    precondition: Option<FilePrecondition>,
    cancellation: Option<&CancellationToken>,
    on_lock_wait: &mut impl FnMut(),
) -> Result<WriteReceipt, ToolExecutionError> {
    let path = path.as_ref();
    let slot = mutation_lock_slot(path);
    let _mutation_guard = lock_mutations(&slot, cancellation)?;
    ensure_mutation_size(content.len())?;
    let mut content = Cow::Borrowed(content);
    let exists = path.exists();
    if exists && precondition.is_none() {
        let observed = read_existing_file_observed(path, cancellation, on_lock_wait)?;
        let mut failure = ToolExecutionError::observed(
            ToolError::PreconditionRequired {
                path: path.display().to_string(),
            },
            vec![observed.dependency],
            observed.bytes_read,
        );
        failure.context = Some(current_file_recovery_context(&observed.content));
        return Err(failure);
    }
    let mut precomputed_before_sha256: Option<[u8; 32]> = None;
    let observed = if let Some(precondition) = precondition {
        if fs::metadata(path).is_err_and(|error| error.kind() == io::ErrorKind::NotFound) {
            return Err(ToolError::InvalidInput {
                message: format!(
                    "{}: file does not exist; expected checks an EXISTING file (even when empty). To create it, retry write with the same path/content and omit expected or set it to null. No file was written.",
                    path.display()
                ),
            }
            .into());
        }
        let observed = read_existing_file_observed(path, cancellation, on_lock_wait)?;
        let uniform_crlf = super::patch::has_only_crlf_newlines(&observed.content);
        let (matches, preserve_crlf) = match precondition {
            FilePrecondition::ExactText(expected) => {
                // A BOM is invisible in what a read shows: `expected` need not
                // spell it.
                let current = if expected.starts_with(UTF8_BOM) {
                    observed.content.as_str()
                } else {
                    observed
                        .content
                        .strip_prefix(UTF8_BOM)
                        .unwrap_or(&observed.content)
                };
                let normalized = current != expected
                    && uniform_crlf
                    && !expected.contains('\r')
                    && current.replace("\r\n", "\n") == expected;
                (current == expected || normalized, normalized)
            }
            FilePrecondition::ObservedDigest(expected) => {
                let actual = content_sha256(observed.content.as_bytes());
                precomputed_before_sha256 = Some(actual);
                (actual == expected, uniform_crlf)
            }
        };
        if !matches {
            let mut failure = ToolExecutionError::observed(
                ToolError::StaleRead {
                    path: path.display().to_string(),
                },
                vec![observed.dependency],
                observed.bytes_read,
            );
            failure.context = Some(current_file_recovery_context(&observed.content));
            return Err(failure);
        }
        if preserve_crlf {
            content = Cow::Owned(with_crlf_line_endings(&content));
        }
        if observed.content.starts_with(UTF8_BOM) && !content.starts_with(UTF8_BOM) {
            content = Cow::Owned(format!("{UTF8_BOM}{content}"));
        }
        Some(observed)
    } else {
        None
    };
    if let Some(observed) = observed {
        let mut receipt = replace_observed_file_with_options(
            path,
            observed,
            &content,
            precomputed_before_sha256,
            false,
            cancellation,
            publish_replacing,
        )?;
        if let Cow::Owned(transformed) = content {
            receipt.written_content = Some(transformed);
        }
        return Ok(receipt);
    }

    create_missing_file_under_lock(path, canonical_workspace, &content, cancellation)
}

pub(super) fn create_missing_file_under_lock(
    path: &Path,
    canonical_workspace: Option<&Path>,
    content: &str,
    cancellation: Option<&CancellationToken>,
) -> Result<WriteReceipt, ToolExecutionError> {
    if let Some(parent) = path.parent() {
        check_cancellation(cancellation)?;
        if let Some(workspace_root) = canonical_workspace {
            ensure_new_parent_contained_before_create(parent, workspace_root)?;
        }
        fs::create_dir_all(parent)?;
        if let Some(workspace_root) = canonical_workspace {
            ensure_parent_contained_after_create(parent, workspace_root)?;
        }
    }
    let (temp, file, after, written_digest) = prepare_replacement(path, content, None, None)?;
    drop(file);
    if let Err(error) = check_cancellation(cancellation) {
        let _ = fs::remove_file(&temp);
        return Err(error.into());
    }
    if let Err(error) = publish_new(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(error.into());
    }
    let syntax_diagnostic = json_syntax_diagnostic(path, None, content);
    Ok(WriteReceipt {
        recovery_note: None,
        syntax_diagnostic,
        before: None,
        before_content_digest: None,
        dependency: None,
        after,
        bytes_read: 0,
        written_digest,
        written_sha256_12: sha256_prefix(&written_digest),
        written_content: None,
    })
}

pub(super) fn mutation_lock_key(path: &Path) -> String {
    let raw_id = super::path_identity(path);
    #[cfg(any(windows, target_os = "macos"))]
    {
        raw_id.to_ascii_lowercase()
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        raw_id
    }
}

pub(super) fn mutation_lock_slot(path: &Path) -> Arc<Mutex<()>> {
    let key = mutation_lock_key(path);
    let mut locks = lock_mutex(&PATH_LOCKS);
    if locks.len() > 64 {
        locks.retain(|_, slot| Arc::strong_count(slot) > 1);
    }
    locks
        .entry(key)
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

pub(super) fn lock_mutations<'a>(
    slot: &'a Arc<Mutex<()>>,
    cancellation: Option<&CancellationToken>,
) -> Result<MutexGuard<'a, ()>, ToolError> {
    let wait_started = std::time::Instant::now();
    let mut backoff_ms = 1u64;
    loop {
        check_cancellation(cancellation)?;
        match slot.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(TryLockError::Poisoned(error)) => return Ok(error.into_inner()),
            Err(TryLockError::WouldBlock) => {
                if wait_started.elapsed() >= LOCK_WAIT_LIMIT {
                    return Err(ToolError::Io {
                        message: format!(
                            "another mutation of the same file held its lock for over {} s; nothing was changed, retry later",
                            LOCK_WAIT_LIMIT.as_secs()
                        ),
                    });
                }
                std::thread::sleep(Duration::from_millis(backoff_ms));
                backoff_ms = (backoff_ms * 2).min(10);
            }
        }
    }
}

/// `text` with every line ending as CRLF, in one pass: existing CRLF pairs
/// are kept and a lone LF gains its CR.
pub(super) fn with_crlf_line_endings(text: &str) -> String {
    let mut output = String::with_capacity(text.len() + text.len() / 32);
    let mut previous = '\0';
    for character in text.chars() {
        if character == '\n' && previous != '\r' {
            output.push('\r');
        }
        output.push(character);
        previous = character;
    }
    output
}

/// How long a mutation waits for a lock another writer holds. A stuck holder
/// must end the wait with an error instead of holding the tool until the
/// user cancels the run.
const LOCK_WAIT_LIMIT: Duration = Duration::from_secs(60);

fn lock_wait_expired(path: &Path) -> ToolError {
    ToolError::Io {
        message: format!(
            "{} stayed locked by another process for over {} s; nothing was changed, retry later",
            path.display(),
            LOCK_WAIT_LIMIT.as_secs()
        ),
    }
}

pub(super) fn replace_observed_file(
    path: &Path,
    observed: ObservedText,
    content: &str,
    cancellation: Option<&CancellationToken>,
) -> Result<WriteReceipt, ToolExecutionError> {
    replace_observed_file_with_options(
        path,
        observed,
        content,
        None,
        true,
        cancellation,
        publish_replacing,
    )
}

#[cfg(test)]
fn replace_observed_file_with_publisher(
    path: &Path,
    observed: ObservedText,
    content: &str,
    cancellation: Option<&CancellationToken>,
    publish: impl FnOnce(&Path, &Path, &Path) -> io::Result<()>,
) -> Result<WriteReceipt, ToolExecutionError> {
    replace_observed_file_with_options(path, observed, content, None, false, cancellation, publish)
}

fn replace_observed_file_with_options(
    path: &Path,
    observed: ObservedText,
    content: &str,
    precomputed_before_sha256: Option<[u8; 32]>,
    compat_patch_digest: bool,
    cancellation: Option<&CancellationToken>,
    publish: impl FnOnce(&Path, &Path, &Path) -> io::Result<()>,
) -> Result<WriteReceipt, ToolExecutionError> {
    let dependency = observed.dependency.clone();
    let bytes_read = observed.bytes_read;
    let observed_failure = |error: ToolError| {
        ToolExecutionError::observed(error, vec![dependency.clone()], bytes_read)
    };
    ensure_mutation_size(content.len()).map_err(observed_failure)?;
    // Windows refuses replacing a readonly target; reject before preparing a
    // replacement so this known pre-commit failure creates no recovery files.
    #[cfg(windows)]
    if observed
        ._guard
        .metadata()
        .map_err(|error| observed_failure(error.into()))?
        .permissions()
        .readonly()
    {
        return Err(observed_failure(
            io::Error::new(io::ErrorKind::PermissionDenied, "target is readonly").into(),
        ));
    }
    let unchanged_content = observed.content == content;
    let op_digest_override = if compat_patch_digest && unchanged_content {
        // `patch.rs` hashes `before` with `slim-written-content-v1`; keep no-op
        // patches matching that exact digest without adding a second SHA-256 on
        // the normal changed path.
        Some(digest_bytes(b"slim-written-content-v1", content.as_bytes()))
    } else {
        None
    };
    let (temp, file, mut after, written_digest) =
        prepare_replacement(path, content, op_digest_override, Some(0o600))
            .map_err(|failure| observed_failure(failure.error))?;
    if compat_patch_digest && !unchanged_content {
        // Distinct from bare-hex `digest_bytes` so changed patches always
        // differ from `patch.rs`'s `before_digest` without a second SHA-256.
        after.operation_digest = Some(format!("sha256:{}", sha256_hex(&written_digest)));
    }
    // Publication swaps in a new inode, so the replacement must carry the mode
    // (for example the executable bit) of the file it displaces.
    #[cfg(unix)]
    if let Err(error) = observed
        ._guard
        .metadata()
        .and_then(|metadata| file.set_permissions(metadata.permissions()))
    {
        let _ = fs::remove_file(&temp);
        return Err(observed_failure(error.into()));
    }
    let current_matches = current_file_matches(&observed._guard, &observed.dependency)
        .map_err(|error| observed_failure(error.into()))?;
    if !current_matches {
        let _ = fs::remove_file(&temp);
        drop(file);
        drop(observed);
        return Err(stale_read_after_stamp_mismatch(path, cancellation));
    }
    let ObservedText {
        content: before,
        dependency,
        bytes_read,
        _guard,
    } = observed;
    _guard
        .unlock()
        .map_err(|error| observed_failure(error.into()))?;
    drop(_guard);
    drop(file);
    if let Err(error) = check_cancellation(cancellation) {
        let _ = fs::remove_file(&temp);
        return Err(observed_failure(error));
    }
    let backup = temp.with_extension("displaced");
    if let Err(error) = publish(&temp, path, &backup) {
        // Failed publication can already have moved the original pathname.
        // Never delete recovery data, retry, or roll back over a third edit.
        let message = format!(
            "publication state unresolved (os_code={:?}): {error}; target={}; replacement={}; displaced={}; existing recovery files were preserved; inspect before retrying",
            error.raw_os_error(), path.display(), temp.display(), backup.display());
        let mut failure =
            ToolExecutionError::observed(ToolError::Io { message }, vec![dependency], bytes_read);
        failure.effects_uncertain = true;
        return Err(failure);
    }
    let (recovery_note, verification_bytes) =
        cleanup_displaced_if_unchanged(&backup, &before, &dependency);
    let syntax_diagnostic = json_syntax_diagnostic(path, Some(&before), content);
    let before_content_digest = if recovery_note.is_some() || compat_patch_digest {
        None
    } else if unchanged_content {
        after.operation_digest.clone()
    } else {
        let before_sha =
            precomputed_before_sha256.unwrap_or_else(|| content_sha256(before.as_bytes()));
        Some(sha256_hex(&before_sha))
    };
    Ok(WriteReceipt {
        recovery_note,
        syntax_diagnostic,
        before: Some(before),
        before_content_digest,
        dependency: Some(dependency),
        after,
        bytes_read: bytes_read.saturating_add(verification_bytes),
        written_digest,
        written_sha256_12: sha256_prefix(&written_digest),
        written_content: None,
    })
}

// Advisory on the exact committed revision, never a write failure or evidence
// of task completion. Existing non-JSON templates are left to their own parser.
// IgnoredAny validates syntax without allocating values or restricting JSON
// numbers to the machine's floating-point range. Bound work even on large files.
fn json_syntax_diagnostic(path: &Path, before: Option<&str>, after: &str) -> Option<String> {
    const MAX_DIAGNOSTIC_BYTES: usize = 1024 * 1024;
    if !path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        || after.len() > MAX_DIAGNOSTIC_BYTES
        || before.is_some_and(|text| text.len() > MAX_DIAGNOSTIC_BYTES || text == after)
    {
        return None;
    }
    let check = |text: &str| {
        let mut parser = serde_json::Deserializer::from_str(text);
        <serde::de::IgnoredAny as serde::Deserialize>::deserialize(&mut parser)
            .and_then(|_| parser.end())
    };
    let error = check(after).err()?;
    if before.is_some_and(|text| check(text).is_err()) {
        return None;
    }
    let detail: String = error.to_string().chars().take(200).collect();
    Some(format!("JSON syntax diagnostic for written content: {detail}. Writing succeeded; this is not task validation."))
}

fn prepare_replacement(
    path: &Path,
    content: &str,
    op_digest_override: Option<String>,
    initial_mode: Option<u32>,
) -> Result<(PathBuf, File, FastStamp, [u8; 32]), ToolExecutionError> {
    const MAX_TEMP_ATTEMPTS: usize = 8;
    let mut attempt = 0usize;
    #[cfg(not(unix))]
    let _ = initial_mode;
    let (temp, mut file) = loop {
        attempt += 1;
        let candidate = temp_path(path);
        let mut options = OpenOptions::new();
        options.create_new(true).read(true).write(true);
        #[cfg(unix)]
        if let Some(mode) = initial_mode {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(mode);
        }
        match options.open(&candidate) {
            Ok(file) => break (candidate, file),
            Err(error)
                if error.kind() == io::ErrorKind::AlreadyExists && attempt < MAX_TEMP_ATTEMPTS =>
            {
                continue;
            }
            Err(error) => return Err(error.into()),
        }
    };
    let write_res = file.write_all(content.as_bytes()).and_then(|()| {
        if std::env::var_os("SLIM_WRITE_FSYNC").is_some_and(|v| v == "1") {
            file.sync_data()
        } else {
            Ok(())
        }
    });
    if let Err(error) = write_res {
        let _ = fs::remove_file(&temp);
        return Err(error.into());
    }
    let metadata = match file.metadata() {
        Ok(metadata) => metadata,
        Err(error) => {
            let _ = fs::remove_file(&temp);
            return Err(error.into());
        }
    };
    let bytes = content.as_bytes();
    let written_digest = content_sha256(bytes);
    let op_digest = op_digest_override.unwrap_or_else(|| sha256_hex(&written_digest));
    let stamp = FastStamp::from_file(DependencyKind::File, &file, &metadata, Some(op_digest));
    Ok((temp, file, stamp, written_digest))
}

fn current_file_matches(file: &File, expected: &DependencyObservation) -> io::Result<bool> {
    let metadata = file.metadata()?;
    let current = FastStamp::from_file(DependencyKind::File, file, &metadata, None);
    Ok(current.comparison_digest().is_some()
        && current.comparison_digest() == expected.stamp.comparison_digest())
}

pub(super) fn resolved_public_path(path: &Path) -> Result<PathBuf, ToolError> {
    if path.exists() {
        return Ok(fs::canonicalize(path)?);
    }
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()?.join(path))
    }
}

pub(super) fn read_existing_file_observed(
    path: &Path,
    cancellation: Option<&CancellationToken>,
    on_lock_wait: &mut impl FnMut(),
) -> Result<ObservedText, ToolExecutionError> {
    if path.is_dir() {
        return Err(ToolError::InvalidInput {
            message: super::read::DIRECTORY_PATH_MESSAGE.into(),
        }
        .into());
    }
    super::read::ensure_not_special_file(path)?;
    let mut file = open_precondition_file(path)?;
    let mut reported_wait = false;
    let wait_started = std::time::Instant::now();
    let mut backoff_ms = 1u64;
    loop {
        check_cancellation(cancellation)?;
        match file.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) => {
                if !reported_wait {
                    on_lock_wait();
                    reported_wait = true;
                }
                if wait_started.elapsed() >= LOCK_WAIT_LIMIT {
                    return Err(lock_wait_expired(path).into());
                }
                std::thread::sleep(Duration::from_millis(backoff_ms));
                backoff_ms = (backoff_ms * 2).min(10);
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        }
    }
    let metadata = file.metadata()?;
    let dependency = DependencyObservation {
        path: path.to_path_buf(),
        stamp: FastStamp::from_file(DependencyKind::File, &file, &metadata, None),
    };
    if metadata.len() > MAX_MUTATING_FILE_BYTES as u64 {
        return Err(ToolExecutionError::observed(
            ToolError::InvalidInput {
                message: format!(
                    "file exceeds the {MAX_MUTATING_FILE_BYTES}-byte mutation safety limit"
                ),
            },
            vec![dependency],
            0,
        ));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(metadata.len()).unwrap_or(0));
    // The size was checked above, but the file can grow before it is read
    // (a job appending to it): the read itself stops one byte past the limit.
    let limit = MAX_MUTATING_FILE_BYTES as u64 + 1;
    let read = (&mut file).take(limit).read_to_end(&mut bytes);
    if read.is_ok() && bytes.len() > MAX_MUTATING_FILE_BYTES {
        return Err(ToolExecutionError::observed(
            ToolError::InvalidInput {
                message: format!(
                    "file exceeds the {MAX_MUTATING_FILE_BYTES}-byte mutation safety limit"
                ),
            },
            vec![dependency],
            u64::try_from(bytes.len()).unwrap_or(u64::MAX),
        ));
    }
    if let Err(error) = read {
        return Err(ToolExecutionError::observed(
            error.into(),
            vec![dependency],
            u64::try_from(bytes.len()).unwrap_or(u64::MAX),
        ));
    }
    let bytes_read = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    let content = String::from_utf8(bytes).map_err(|error| {
        let message = super::read::non_utf8_message(
            path,
            error.as_bytes(),
            error.utf8_error().valid_up_to(),
            1,
        );
        ToolExecutionError::observed(
            ToolError::InvalidInput { message },
            vec![dependency.clone()],
            bytes_read,
        )
    })?;
    Ok(ObservedText {
        bytes_read,
        content,
        dependency,
        _guard: file,
    })
}

/// Recovery text must reach the model whole. Both bounds leave room under the
/// default 16 KiB per-result allowance (`AgentLoopConfig::max_result_bytes`)
/// for the failure header, an admission prefix and an artifact reference.
pub(super) const CURRENT_FILE_RECOVERY_BYTES: usize = 12 * 1024;
const RECOVERY_EDGE_BYTES: usize = 8 * 1024;

const WRITE_COMPLETE_RECOVERY_GUIDANCE: &str =
    "Use full text as expected, or patch a unique excerpt. Do not read again.";
const WRITE_PARTIAL_RECOVERY_GUIDANCE: &str =
    "Patch a unique excerpt, or read the complete file before write. Do not use these edges as expected or pass offset.";
const PATCH_COMPLETE_RECOVERY_GUIDANCE: &str =
    "Retry patch with one unique exact excerpt; preserve whitespace and line endings. Do not read again.";
const PATCH_PARTIAL_RECOVERY_GUIDANCE: &str =
    "Search or read a unique excerpt, then patch. No edges as expected; no offset.";

pub(super) fn current_file_recovery_context(content: &str) -> String {
    if content.len() <= CURRENT_FILE_RECOVERY_BYTES {
        format!("Current file is below; {WRITE_COMPLETE_RECOVERY_GUIDANCE}\n{content}")
    } else {
        format!(
            "Current file edges are below; middle omitted. {WRITE_PARTIAL_RECOVERY_GUIDANCE}\n{}",
            recovery_head_tail(content, RECOVERY_EDGE_BYTES)
        )
    }
}

pub(super) fn patch_file_recovery_context(content: &str) -> String {
    if content.len() <= CURRENT_FILE_RECOVERY_BYTES {
        format!("Current file is below; {PATCH_COMPLETE_RECOVERY_GUIDANCE}\n{content}")
    } else {
        format!(
            "Current file edges are below; middle omitted. {PATCH_PARTIAL_RECOVERY_GUIDANCE}\n{}",
            recovery_head_tail(content, RECOVERY_EDGE_BYTES)
        )
    }
}

fn stale_read_after_stamp_mismatch(
    path: &Path,
    cancellation: Option<&CancellationToken>,
) -> ToolExecutionError {
    match read_existing_file_observed(path, cancellation, &mut || {}) {
        Ok(observed) => {
            let mut failure = ToolExecutionError::observed(
                ToolError::StaleRead {
                    path: path.display().to_string(),
                },
                vec![observed.dependency],
                observed.bytes_read,
            );
            failure.context = Some(current_file_recovery_context(&observed.content));
            failure
        }
        Err(failure) => failure,
    }
}

fn recovery_head_tail(content: &str, keep: usize) -> String {
    if content.len() <= keep {
        return content.to_owned();
    }
    let mut head_end = keep / 2;
    let tail_len = keep - head_end;
    let mut tail_start = content.len() - tail_len;
    while !content.is_char_boundary(head_end) {
        head_end -= 1;
    }
    while !content.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    let omitted = content
        .len()
        .saturating_sub(head_end)
        .saturating_sub(content.len() - tail_start);
    format!(
        "{}\n[truncated {omitted} bytes by result limit; model sees first {head_end} and last {} bytes]\n{}",
        &content[..head_end],
        content.len() - tail_start,
        &content[tail_start..]
    )
}

pub(super) fn content_sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn sha256_hex(digest: &[u8; 32]) -> String {
    let mut output = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write;
        write!(output, "{byte:02x}").expect("writing to String cannot fail");
    }
    output
}

pub(super) fn sha256_prefix(digest: &[u8; 32]) -> String {
    let mut output = String::with_capacity(12);
    for byte in &digest[..6] {
        use std::fmt::Write;
        write!(output, "{byte:02x}").expect("writing to String cannot fail");
    }
    output
}

pub(super) fn ensure_mutation_size(bytes: usize) -> Result<(), ToolError> {
    if bytes > MAX_MUTATING_FILE_BYTES {
        return Err(ToolError::InvalidInput {
            message: format!(
                "file exceeds the {MAX_MUTATING_FILE_BYTES}-byte mutation safety limit"
            ),
        });
    }
    Ok(())
}

fn cleanup_displaced_if_unchanged(
    backup: &Path,
    before: &str,
    expected_dep: &DependencyObservation,
) -> (Option<String>, u64) {
    // Deny concurrent writers while comparing/deleting on Windows. If an
    // external writer still holds the displaced object, preserve it too.
    let mut bytes_read = 0;
    let disposable = (|| -> io::Result<bool> {
        let mut file = open_precondition_file(backup)?;
        // Fast path on Unix: when the displaced file's metadata stamp
        // (dev/ino/size/mtime/ctime) still matches the verified `before`
        // observation, no external writer mutated it, so skip re-reading
        // the entire original file from disk.
        #[cfg(unix)]
        if current_file_matches(&file, expected_dep).unwrap_or(false) {
            fs::remove_file(backup)?;
            return Ok(true);
        }
        #[cfg(not(unix))]
        let _ = expected_dep;
        let mut bytes = Vec::new();
        let read_result = (&mut file)
            .take(MAX_MUTATING_FILE_BYTES as u64 + 1)
            .read_to_end(&mut bytes);
        bytes_read = bytes.len() as u64;
        read_result?;
        if bytes != before.as_bytes() {
            return Ok(false);
        }
        fs::remove_file(backup)?;
        Ok(true)
    })();
    if matches!(disposable, Ok(true)) {
        (None, bytes_read)
    } else {
        (Some(format!("displaced version preserved at {}; publication uses best-effort preconditions, not compare-and-swap", backup.display())), bytes_read)
    }
}

/// Publishes `temp` at a `target` that did not exist when the write began.
/// The hard link fails, rather than overwrites, if a third writer created it.
fn publish_new(temp: &Path, target: &Path) -> io::Result<()> {
    link_or_rename_into_gap(temp, target)
}

/// Gives `temp` the name `target`, which must be free. A hard link refuses an
/// occupied name atomically. Filesystems without hard links (exFAT, FAT32,
/// some network and FUSE mounts) get a rename guarded by a check that the
/// name is still free: not atomic against a third writer, but the only way
/// to publish there at all.
pub(crate) fn link_or_rename_into_gap(temp: &Path, target: &Path) -> io::Result<()> {
    match fs::hard_link(temp, target) {
        Ok(()) => {
            let _ = fs::remove_file(temp);
            Ok(())
        }
        Err(error) if hard_links_unsupported(&error) => {
            if fs::symlink_metadata(target).is_ok() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "publication target appeared while it was being written",
                ));
            }
            fs::rename(temp, target)
        }
        Err(error) => Err(error),
    }
}

fn hard_links_unsupported(error: &io::Error) -> bool {
    if error.kind() == io::ErrorKind::Unsupported {
        return true;
    }
    #[cfg(unix)]
    {
        matches!(
            error.raw_os_error(),
            Some(code) if code == libc::ENOTSUP
                || code == libc::EOPNOTSUPP
                || code == libc::ENOSYS
                || code == libc::EPERM
        )
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Publishes `temp` over the existing `target`, leaving the displaced object
/// at `backup`.
fn publish_replacing(temp: &Path, target: &Path, backup: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        use std::os::windows::ffi::OsStrExt;

        extern "system" {
            fn ReplaceFileW(
                replaced_file: *const u16,
                replacement_file: *const u16,
                backup_file: *const u16,
                flags: u32,
                exclude: *mut c_void,
                reserved: *mut c_void,
            ) -> i32;
        }

        let replaced = target
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>();
        let replacement = temp
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>();
        let backup = backup
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>();
        let result = unsafe {
            ReplaceFileW(
                replaced.as_ptr(),
                replacement.as_ptr(),
                backup.as_ptr(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if result == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    #[cfg(not(windows))]
    {
        // Hard-link the existing inode to `backup` while `target` remains live,
        // then swap atomically with `rename(temp, target)` so there is zero
        // ENOENT / SIGKILL disappearance window.
        match fs::hard_link(target, backup) {
            Ok(()) => {
                if let Err(error) = fs::rename(temp, target) {
                    let _ = fs::remove_file(backup);
                    return Err(error);
                }
                Ok(())
            }
            Err(error) if hard_links_unsupported(&error) => {
                fs::rename(target, backup)?;
                link_or_rename_into_gap(temp, target)
            }
            Err(error) => Err(error),
        }
    }
}

#[cfg(windows)]
fn open_precondition_file(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;

    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_DELETE: u32 = 0x0000_0004;
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
        .open(path)?;
    super::execution::verify_opened_path(&file, path)?;
    Ok(file)
}

#[cfg(not(windows))]
fn open_precondition_file(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new().read(true).open(path)?;
    super::execution::verify_opened_path(&file, path)?;
    Ok(file)
}

fn temp_path(path: &Path) -> PathBuf {
    let seq = TEMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let suffix = format!(
        ".slim-{}-{}-{seq}.tmp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos())
    );
    path.with_file_name(format!(
        "{}{}",
        path.file_name().unwrap_or_default().to_string_lossy(),
        suffix
    ))
}

fn ensure_new_parent_contained_before_create(
    parent: &Path,
    canonical_workspace: &Path,
) -> Result<(), ToolExecutionError> {
    let mut ancestor = parent;
    loop {
        match fs::symlink_metadata(ancestor) {
            Ok(_) => {
                let resolved = fs::canonicalize(ancestor)?;
                if !resolved.starts_with(canonical_workspace) {
                    return Err(ToolError::InvalidInput {
                        message: "path escapes the workspace".into(),
                    }
                    .into());
                }
                return Ok(());
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                ancestor = ancestor.parent().ok_or_else(|| ToolError::InvalidInput {
                    message: "path escapes the workspace".into(),
                })?;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

fn ensure_parent_contained_after_create(
    parent: &Path,
    canonical_workspace: &Path,
) -> Result<(), ToolExecutionError> {
    let resolved = fs::canonicalize(parent)?;
    if !resolved.starts_with(canonical_workspace) {
        return Err(ToolError::InvalidInput {
            message: "path escapes the workspace".into(),
        }
        .into());
    }
    Ok(())
}

#[cfg(test)]
mod lock_tests {
    use super::*;

    #[test]
    fn crlf_normalization_in_one_pass_matches_the_two_replacements() {
        for text in [
            "",
            "a",
            "a\nb",
            "a\r\nb",
            "\n",
            "\r\n",
            "a\r\r\nb\n\n",
            "\r",
            "a\rb\n",
            "é\n\r\n",
        ] {
            assert_eq!(
                with_crlf_line_endings(text),
                text.replace("\r\n", "\n").replace('\n', "\r\n"),
                "{text:?}"
            );
        }
    }

    #[test]
    fn json_diagnostics_are_bounded_and_do_not_reinterpret_other_formats() {
        let json_path = Path::new("data.JSON");
        for invalid in ["{\"x\":1,}", "{} trailing", "[1 2]", "\"bad\\q\""] {
            assert!(json_syntax_diagnostic(json_path, Some("{}"), invalid).is_some());
        }
        for valid in [
            "{\"x\":1e9999}",
            "[true,null,123456789012345678901234567890]",
        ] {
            assert!(json_syntax_diagnostic(json_path, None, valid).is_none());
        }
        let too_large = format!("{}{{", " ".repeat(1024 * 1024));
        assert!(json_syntax_diagnostic(json_path, None, &too_large).is_none());
        assert!(json_syntax_diagnostic(json_path, Some("{{template}}"), "{{other}}").is_none());
        assert!(
            json_syntax_diagnostic(Path::new("data.jsonc"), Some("{}"), "{//comment\n}").is_none()
        );
        assert!(json_syntax_diagnostic(json_path, Some("{"), "{").is_none());
    }

    fn publication_workspace() -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "slim-publication-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        fs::canonicalize(root).unwrap()
    }

    #[test]
    fn publication_failures_preserve_recoverable_layouts() {
        for code in [1175, 1176, 1177, 5] {
            let root = publication_workspace();
            let path = root.join("data.txt");
            fs::write(&path, "before").unwrap();
            let observed = read_existing_file_observed(&path, None, &mut || {}).unwrap();
            let mut recovery = None;
            let failure = replace_observed_file_with_publisher(
                &path,
                observed,
                "after",
                None,
                |temp, target, backup| {
                    recovery = Some((temp.to_owned(), backup.to_owned()));
                    match code {
                        // Include the original no-backup 1176 layout to prove
                        // the only surviving replacement is never cleaned up.
                        1176 => fs::remove_file(target).unwrap(),
                        1177 => fs::rename(target, backup).unwrap(),
                        _ => {}
                    }
                    Err(io::Error::from_raw_os_error(code))
                },
            )
            .err()
            .expect("publication failed");
            let (temp, backup) = recovery.unwrap();
            assert_eq!(fs::read_to_string(&temp).unwrap(), "after");
            if code == 1177 {
                assert_eq!(fs::read_to_string(&backup).unwrap(), "before");
            }
            if code == 1175 || code == 5 {
                assert_eq!(fs::read_to_string(&path).unwrap(), "before");
            }
            assert!(failure.effects_uncertain);
            assert!(failure.mutations.is_empty());
            assert!(format!("{:?}", failure.error).contains("publication state unresolved"));
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_publication_preserves_external_edit_after_guard_release() {
        for rename in [false, true] {
            let root = publication_workspace();
            let path = root.join("data.txt");
            fs::write(&path, "before").unwrap();
            let observed = read_existing_file_observed(&path, None, &mut || {}).unwrap();
            let mut displaced = None;
            let written = replace_observed_file_with_publisher(
                &path,
                observed,
                "agent",
                None,
                |temp, target, backup| {
                    if rename {
                        let external = root.join("external.txt");
                        fs::write(&external, "external edit").unwrap();
                        fs::rename(&external, target).unwrap();
                    } else {
                        fs::write(target, "external edit").unwrap();
                    }
                    displaced = Some(backup.to_owned());
                    publish_replacing(temp, target, backup)
                },
            )
            .unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), "agent");
            assert_eq!(
                fs::read_to_string(displaced.unwrap()).unwrap(),
                "external edit"
            );
            assert!(written
                .recovery_note
                .unwrap()
                .contains("displaced version preserved"));
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn replacing_a_file_keeps_its_unix_mode() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o7777;
        for original in [0o755, 0o640] {
            let root = publication_workspace();
            let path = root.join("run.sh");
            fs::write(&path, "echo before\n").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(original)).unwrap();

            super::super::patch::apply_exact_patch(&path, "before", "patched").unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), "echo patched\n");
            assert_eq!(mode(&path), original, "patch");

            write_file(
                &path,
                "echo written\n",
                Some(FilePrecondition::ExactText("echo patched\n".into())),
            )
            .unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), "echo written\n");
            assert_eq!(mode(&path), original, "write");
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn prepare_replacement_uses_initial_mode_and_overwrite_preserves_0600() {
        use std::os::unix::fs::PermissionsExt;

        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o7777;
        let root = publication_workspace();
        let path = root.join("secret.env");
        let (temp, file, _, _) =
            prepare_replacement(&path, "API_KEY=secret\n", None, Some(0o600)).unwrap();
        drop(file);
        assert_eq!(mode(&temp), 0o600);
        fs::remove_file(&temp).unwrap();

        fs::write(&path, "API_KEY=old\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        write_file(
            &path,
            "API_KEY=new\n",
            Some(FilePrecondition::ExactText("API_KEY=old\n".into())),
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "API_KEY=new\n");
        assert_eq!(mode(&path), 0o600);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn mutation_locks_are_per_path_identity() {
        let a = mutation_lock_slot(Path::new("C:/ws/a.rs"));
        let b = mutation_lock_slot(Path::new("C:/ws/b.rs"));
        let a_slash = mutation_lock_slot(Path::new(r"C:\ws\a.rs"));
        assert!(Arc::ptr_eq(&a, &a_slash));
        assert!(!Arc::ptr_eq(&a, &b));
    }

    #[test]
    fn write_receipt_deduplicates_before_and_after_digests_and_detects_noop() {
        let root = publication_workspace();
        let path = root.join("dedup.txt");
        fs::write(&path, "alpha\n").unwrap();
        let orig_sha = content_sha256(b"alpha\n");

        // No-op write via ObservedDigest must report unchanged (before_content_digest == after.operation_digest).
        let noop = write_file_with_receipt(
            &path,
            "alpha\n",
            Some(FilePrecondition::ObservedDigest(orig_sha)),
            None,
            &mut || {},
        )
        .unwrap();
        assert_eq!(noop.before_content_digest, noop.after.operation_digest);

        // Real edit via ObservedDigest must report changed.
        let edited = write_file_with_receipt(
            &path,
            "bravo\n",
            Some(FilePrecondition::ObservedDigest(orig_sha)),
            None,
            &mut || {},
        )
        .unwrap();
        assert!(edited.before_content_digest.is_some());
        assert_ne!(edited.before_content_digest, edited.after.operation_digest);

        // ExactText edit must also compute matching single-pass digests.
        let edited2 = write_file_with_receipt(
            &path,
            "charlie\n",
            Some(FilePrecondition::ExactText("bravo\n".into())),
            None,
            &mut || {},
        )
        .unwrap();
        assert!(edited2.before_content_digest.is_some());
        assert_ne!(
            edited2.before_content_digest,
            edited2.after.operation_digest
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn unix_replacement_has_no_not_found_gap_and_preserves_external_pre_publish_edit() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let root = publication_workspace();
        let path = root.join("live.txt");
        fs::write(&path, "v0\n").unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let reader_stop = Arc::clone(&stop);
        let reader_path = path.clone();
        let reader = std::thread::spawn(move || {
            let mut reads = 0usize;
            while !reader_stop.load(Ordering::Relaxed) {
                match fs::read_to_string(&reader_path) {
                    Ok(content) => {
                        assert!(
                            !content.is_empty(),
                            "reader saw empty file during atomic rename"
                        );
                        reads += 1;
                    }
                    Err(err) => {
                        panic!("concurrent read_to_string failed during replace_observed_file: {err:?}");
                    }
                }
            }
            reads
        });

        for i in 1..=64 {
            let observed = read_existing_file_observed(&path, None, &mut || {}).unwrap();
            replace_observed_file(&path, observed, &format!("v{i}\n"), None).unwrap();
        }
        stop.store(true, Ordering::Relaxed);
        let reads = reader.join().expect("reader thread");
        assert!(reads > 0 || fs::read_to_string(&path).is_ok());

        for rename in [false, true] {
            let target_path = root.join(format!("ext_{rename}.txt"));
            fs::write(&target_path, "before").unwrap();
            let observed = read_existing_file_observed(&target_path, None, &mut || {}).unwrap();
            let mut displaced = None;
            let written = replace_observed_file_with_publisher(
                &target_path,
                observed,
                "agent",
                None,
                |temp, target, backup| {
                    if rename {
                        let external = root.join("external.txt");
                        fs::write(&external, "external edit").unwrap();
                        fs::rename(&external, target).unwrap();
                    } else {
                        fs::write(target, "external edit").unwrap();
                    }
                    displaced = Some(backup.to_owned());
                    publish_replacing(temp, target, backup)
                },
            )
            .unwrap();
            assert_eq!(fs::read_to_string(&target_path).unwrap(), "agent");
            assert_eq!(
                fs::read_to_string(displaced.unwrap()).unwrap(),
                "external edit"
            );
            assert!(written
                .recovery_note
                .unwrap()
                .contains("displaced version preserved"));
        }

        let _ = fs::remove_dir_all(&root);
    }
}
