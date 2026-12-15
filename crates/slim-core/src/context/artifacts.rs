use std::collections::VecDeque;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt as UnixMetadataExt, OpenOptionsExt};
#[cfg(windows)]
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

use crate::tools::digest_bytes;

pub(crate) const MAX_ARTIFACT_READ_BYTES: usize = 64 * 1024 * 1024;
const MAX_VERIFIED_CACHE_ENTRIES: usize = 8;
const MAX_VERIFIED_CACHE_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArtifactHandle {
    pub id: String,
    pub path: PathBuf,
    pub size: u64,
}

#[derive(Clone, Debug)]
pub struct ArtifactStore {
    root: PathBuf,
}

pub(crate) struct StagedArtifact {
    handle: ArtifactHandle,
    temp_path: Option<PathBuf>,
}

impl Drop for StagedArtifact {
    fn drop(&mut self) {
        if let Some(temp_path) = self.temp_path.take() {
            let _ = fs::remove_file(temp_path);
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ArtifactStamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    dev_ino_ctime: (u64, u64, i64, i64),
}

impl ArtifactStamp {
    fn of(metadata: &fs::Metadata) -> Self {
        Self {
            len: metadata.len(),
            modified: metadata.modified().ok(),
            #[cfg(unix)]
            dev_ino_ctime: (
                metadata.dev(),
                metadata.ino(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            ),
        }
    }
}

#[derive(Debug)]
pub(crate) struct VerifiedArtifact {
    pub(crate) bytes: Vec<u8>,
    pub(crate) is_utf8: bool,
}

impl VerifiedArtifact {
    pub(crate) fn as_str(&self) -> Option<&str> {
        if self.is_utf8 {
            // SAFETY: `is_utf8` was verified with `std::str::from_utf8` when cached.
            Some(unsafe { std::str::from_utf8_unchecked(&self.bytes) })
        } else {
            None
        }
    }
}

struct CachedVerifiedArtifact {
    path: PathBuf,
    stamp: ArtifactStamp,
    artifact: Arc<VerifiedArtifact>,
}

#[derive(Default)]
struct VerifiedArtifactCache {
    entries: VecDeque<CachedVerifiedArtifact>,
    total_bytes: usize,
}

fn verified_artifact_cache() -> &'static Mutex<VerifiedArtifactCache> {
    static CACHE: OnceLock<Mutex<VerifiedArtifactCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(VerifiedArtifactCache::default()))
}

static STAGE_SEQUENCE: AtomicU64 = AtomicU64::new(1);

impl ArtifactStore {
    pub fn new(root: impl AsRef<Path>) -> io::Result<Self> {
        let root = root.as_ref().to_path_buf();
        // Validate an existing destination, but do not populate the workspace
        // with runtime state until an output actually needs externalization.
        if root.try_exists()? {
            fs::create_dir_all(&root)?;
        }
        Ok(Self { root })
    }

    /// Stores `content` under a content-addressed id (`{label}-{sha256}`).
    /// Byte-identical repeats (e.g. the same >16 KiB tool output produced on
    /// consecutive turns) reuse the existing file instead of writing another
    /// timestamped duplicate: the write is skipped only when the existing
    /// regular file holds the same bytes.
    pub fn put(&self, label: &str, content: &[u8]) -> io::Result<ArtifactHandle> {
        let staged = self.stage(label, content)?;
        self.commit_staged(staged)
    }

    pub(crate) fn stage(&self, label: &str, content: &[u8]) -> io::Result<StagedArtifact> {
        let handle = self.preview(label, content);
        match open_regular_artifact_nofollow(&handle.path) {
            Ok(mut file) => {
                let metadata = file.metadata()?;
                if metadata.len() != handle.size {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "artifact content does not match id",
                    ));
                }
                if metadata.len() > MAX_ARTIFACT_READ_BYTES as u64 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "artifact exceeds maximum readable size",
                    ));
                }
                let existing = read_bounded_artifact(&mut file, metadata.len())?;
                if existing == content {
                    return Ok(StagedArtifact {
                        handle,
                        temp_path: None,
                    });
                }
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "artifact content does not match id",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        fs::create_dir_all(&self.root)?;
        let temp_path = loop {
            let sequence = STAGE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let candidate = self.root.join(format!(
                ".slim-artifact-stage-{}-{sequence}",
                std::process::id()
            ));
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            options.mode(0o600);
            match options.open(&candidate) {
                Ok(mut file) => {
                    if let Err(error) = file.write_all(content) {
                        drop(file);
                        let _ = fs::remove_file(&candidate);
                        return Err(error);
                    }
                    break candidate;
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        };
        Ok(StagedArtifact {
            handle,
            temp_path: Some(temp_path),
        })
    }

    pub(crate) fn commit_staged(&self, staged: StagedArtifact) -> io::Result<ArtifactHandle> {
        self.commit_staged_with_linker(staged, |src, dst| fs::hard_link(src, dst))
    }

    fn commit_staged_with_linker<F>(
        &self,
        staged: StagedArtifact,
        linker: F,
    ) -> io::Result<ArtifactHandle>
    where
        F: FnOnce(&Path, &Path) -> io::Result<()>,
    {
        let Some(ref temp_path) = staged.temp_path else {
            return Ok(staged.handle.clone());
        };
        match self.read(&staged.handle) {
            Ok(_) => {
                return Ok(staged.handle.clone());
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error);
            }
        }
        // Create the final name only if absent; rename would replace a file
        // another process published between the read above and this step.
        match linker(temp_path, &staged.handle.path) {
            Ok(()) => Ok(staged.handle.clone()),
            Err(error) => match self.read(&staged.handle) {
                Ok(_) => Ok(staged.handle.clone()),
                Err(read_error) if read_error.kind() == io::ErrorKind::NotFound => {
                    if is_hard_link_fallback_error(&error) {
                        self.copy_staged_create_new(temp_path, &staged.handle)
                    } else {
                        Err(error)
                    }
                }
                Err(read_error) => Err(read_error),
            },
        }
    }

    fn copy_staged_create_new(
        &self,
        temp_path: &Path,
        handle: &ArtifactHandle,
    ) -> io::Result<ArtifactHandle> {
        let mut src = fs::File::open(temp_path)?;
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        match options.open(&handle.path) {
            Ok(mut dst) => {
                if let Err(copy_err) = io::copy(&mut src, &mut dst) {
                    drop(dst);
                    let _ = fs::remove_file(&handle.path);
                    return Err(copy_err);
                }
                if let Err(sync_err) = dst.flush() {
                    drop(dst);
                    let _ = fs::remove_file(&handle.path);
                    return Err(sync_err);
                }
                Ok(handle.clone())
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                self.read(handle)?;
                Ok(handle.clone())
            }
            Err(error) => Err(error),
        }
    }

    /// Computes the stable content-addressed identity without touching disk.
    /// Callers can validate references and budgets before committing a file.
    pub(crate) fn preview(&self, label: &str, content: &[u8]) -> ArtifactHandle {
        let safe_label: String = label
            .chars()
            .map(|character| {
                if character.is_ascii_alphanumeric() {
                    character
                } else {
                    '-'
                }
            })
            .collect();
        let id = format!(
            "{}-{}",
            safe_label,
            digest_bytes(b"slim-artifact-v1", content)
        );
        let path = self.root.join(&id);
        ArtifactHandle {
            id,
            path,
            size: content.len() as u64,
        }
    }

    /// Append-only redacted process log; cursor reads are owned by the job manager.
    pub(crate) fn create_job_log(&self) -> io::Result<(fs::File, PathBuf)> {
        self.prune_stale_job_logs();
        fs::create_dir_all(&self.root)?;
        loop {
            let id = STAGE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let path = self.root.join(format!(
                "shell-job-{}-{}-{id}.log",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ));
            let mut options = fs::OpenOptions::new();
            options.create_new(true).read(true).write(true);
            #[cfg(unix)]
            options.mode(0o600);
            match options.open(&path) {
                Ok(file) => return Ok((file, path)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
    }

    /// Removes orphaned `shell-job-<pid>-*.log` spool files whose creating process is gone.
    pub(crate) fn prune_stale_job_logs(&self) {
        let Ok(entries) = fs::read_dir(&self.root) else {
            return;
        };
        let current_pid = std::process::id();
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            let Some(rest) = name.strip_prefix("shell-job-") else {
                continue;
            };
            let Some(stem) = rest.strip_suffix(".log") else {
                continue;
            };
            let Some((pid_str, _)) = stem.split_once('-') else {
                continue;
            };
            let Ok(pid) = pid_str.parse::<u32>() else {
                continue;
            };
            if pid == 0 || pid == current_pid {
                continue;
            }
            if is_process_definitely_gone(pid) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    pub fn read(&self, handle: &ArtifactHandle) -> io::Result<Vec<u8>> {
        let (label, expected_digest) = handle
            .id
            .rsplit_once('-')
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid artifact id"))?;
        if !label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            || expected_digest.len() != 64
            || !expected_digest
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
            || handle.path != self.root.join(&handle.id)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid artifact handle",
            ));
        }

        let mut file = open_regular_artifact_nofollow(&handle.path)?;
        let metadata = file.metadata()?;
        if metadata.len() != handle.size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "artifact size differs from handle",
            ));
        }
        if metadata.len() > MAX_ARTIFACT_READ_BYTES as u64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "artifact exceeds maximum readable size",
            ));
        }
        let content = read_bounded_artifact(&mut file, handle.size)?;
        if content.len() as u64 != handle.size
            || digest_bytes(b"slim-artifact-v1", &content) != expected_digest
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "artifact content differs from id",
            ));
        }
        Ok(content)
    }

    /// Resolve an opaque id within this store, reusing a verified entry when the
    /// underlying regular file stamp has not changed.
    pub(crate) fn read_id_verified(&self, id: &str) -> io::Result<Arc<VerifiedArtifact>> {
        let expected_digest = validate_artifact_id(id)?;
        let path = self.root.join(id);
        let mut file = open_regular_artifact_nofollow(&path)?;
        let metadata = file.metadata()?;
        let size = metadata.len();
        if size > MAX_ARTIFACT_READ_BYTES as u64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "artifact exceeds maximum readable size",
            ));
        }
        let stamp = ArtifactStamp::of(&metadata);
        if let Ok(mut guard) = verified_artifact_cache().lock() {
            if let Some(pos) = guard
                .entries
                .iter()
                .position(|entry| entry.path == path && entry.stamp == stamp)
            {
                if let Some(hit) = guard.entries.remove(pos) {
                    let artifact = Arc::clone(&hit.artifact);
                    guard.entries.push_back(hit);
                    return Ok(artifact);
                }
            }
        }
        let bytes = read_bounded_artifact(&mut file, size)?;
        if bytes.len() as u64 != size
            || digest_bytes(b"slim-artifact-v1", &bytes) != expected_digest
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "artifact content differs from id",
            ));
        }
        let is_utf8 = std::str::from_utf8(&bytes).is_ok();
        let artifact = Arc::new(VerifiedArtifact { bytes, is_utf8 });
        if artifact.bytes.len() <= MAX_VERIFIED_CACHE_BYTES {
            if let Ok(mut guard) = verified_artifact_cache().lock() {
                guard.entries.retain(|entry| entry.path != path);
                guard.total_bytes = guard
                    .entries
                    .iter()
                    .map(|entry| entry.artifact.bytes.len())
                    .sum();
                let item_len = artifact.bytes.len();
                while !guard.entries.is_empty()
                    && (guard.entries.len() >= MAX_VERIFIED_CACHE_ENTRIES
                        || guard.total_bytes.saturating_add(item_len) > MAX_VERIFIED_CACHE_BYTES)
                {
                    if let Some(evicted) = guard.entries.pop_front() {
                        guard.total_bytes = guard
                            .total_bytes
                            .saturating_sub(evicted.artifact.bytes.len());
                    }
                }
                guard.total_bytes = guard.total_bytes.saturating_add(item_len);
                guard.entries.push_back(CachedVerifiedArtifact {
                    path,
                    stamp,
                    artifact: Arc::clone(&artifact),
                });
            }
        }
        Ok(artifact)
    }
}

fn validate_artifact_id(id: &str) -> io::Result<&str> {
    let (label, digest) = id
        .rsplit_once('-')
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid artifact id"))?;
    if label.is_empty()
        || !label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        || digest.len() != 64
        || !digest
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid artifact id",
        ));
    }
    Ok(digest)
}

fn open_regular_artifact_nofollow(path: &Path) -> io::Result<fs::File> {
    let metadata = fs::symlink_metadata(path)?;
    if !regular_artifact(&metadata) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "artifact is not a regular file",
        ));
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW);
    #[cfg(windows)]
    options.custom_flags(0x00200000); // FILE_FLAG_OPEN_REPARSE_POINT
    let file = options.open(path)?;
    let opened_meta = file.metadata()?;
    if !regular_artifact(&opened_meta) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "artifact is not a regular file",
        ));
    }
    Ok(file)
}

fn read_bounded_artifact(file: &mut fs::File, expected_len: u64) -> io::Result<Vec<u8>> {
    let cap = usize::try_from(expected_len.min(MAX_ARTIFACT_READ_BYTES as u64)).unwrap_or(0);
    let mut content = Vec::with_capacity(cap);
    file.take(MAX_ARTIFACT_READ_BYTES as u64 + 1)
        .read_to_end(&mut content)?;
    if content.len() > MAX_ARTIFACT_READ_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "artifact exceeds maximum readable size",
        ));
    }
    Ok(content)
}

fn is_hard_link_fallback_error(error: &io::Error) -> bool {
    if matches!(
        error.kind(),
        io::ErrorKind::Unsupported | io::ErrorKind::CrossesDevices
    ) {
        return true;
    }
    #[cfg(unix)]
    if error.raw_os_error() == Some(libc::EXDEV) {
        return true;
    }
    #[cfg(windows)]
    if error.raw_os_error() == Some(17) {
        return true;
    }
    false
}

#[cfg(unix)]
fn is_process_definitely_gone(pid: u32) -> bool {
    let Ok(pid_i32) = i32::try_from(pid) else {
        return false;
    };
    // SAFETY: kill(pid, 0) tests PID existence without sending a signal.
    unsafe {
        if libc::kill(pid_i32, 0) == 0 {
            return false;
        }
    }
    io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

#[cfg(not(unix))]
fn is_process_definitely_gone(_pid: u32) -> bool {
    false
}

fn regular_artifact(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        metadata.is_file() && metadata.file_attributes() & 0x400 == 0 // FILE_ATTRIBUTE_REPARSE_POINT
    }
    #[cfg(not(windows))]
    {
        metadata.is_file() && !metadata.file_type().is_symlink()
    }
}

#[cfg(test)]
mod tests {
    use super::ArtifactStore;

    #[test]
    fn identical_content_reuses_the_same_artifact_file() {
        let root = std::env::temp_dir().join(format!(
            "slim-artifact-dedup-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let store = ArtifactStore::new(&root).expect("store");
        assert!(
            !root.exists(),
            "unused artifact stores must not create workspace entries"
        );
        let first = store.put("tool-read", b"repeated output").expect("put");
        let second = store.put("tool-read", b"repeated output").expect("put");
        let other = store.put("tool-read", b"different output").expect("put");
        assert_eq!(first.id, second.id);
        assert_eq!(first.path, second.path);
        assert_ne!(first.id, other.id);
        assert_eq!(store.read(&second).expect("read"), b"repeated output");
        assert_eq!(
            std::fs::read_dir(&root).expect("readdir").count(),
            2,
            "identical content must not write a second file"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn same_size_corruption_is_not_read_or_reused() {
        let root = std::env::temp_dir().join(format!(
            "slim-artifact-corrupt-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = ArtifactStore::new(&root).unwrap();
        let handle = store.put("output", b"original").unwrap();
        std::fs::write(&handle.path, b"corrupt!").unwrap();

        assert_eq!(
            store.read(&handle).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        assert_eq!(
            store.put("output", b"original").unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        assert_eq!(std::fs::read(&handle.path).unwrap(), b"corrupt!");

        std::fs::remove_file(&handle.path).unwrap();
        let staged = store.stage("output", b"original").unwrap();
        std::fs::write(&handle.path, b"corrupt!").unwrap();
        assert_eq!(
            store.commit_staged(staged).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        assert_eq!(std::fs::read(&handle.path).unwrap(), b"corrupt!");
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn symlink_with_valid_content_is_not_an_artifact() {
        let root = std::env::temp_dir().join(format!(
            "slim-artifact-symlink-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = ArtifactStore::new(&root).unwrap();
        std::fs::create_dir(&root).unwrap();
        let handle = store.preview("output", b"original");
        let target = root.join("target");
        std::fs::write(&target, b"original").unwrap();
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&target, &handle.path);
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&target, &handle.path);
        if let Err(error) = linked {
            std::fs::remove_dir_all(root).unwrap();
            if error.kind() == std::io::ErrorKind::PermissionDenied
                || cfg!(windows) && error.raw_os_error() == Some(1314)
            {
                return; // Symlink creation can require elevated privileges on Windows.
            }
            panic!("symlink creation failed: {error}");
        }

        assert_eq!(
            store.read(&handle).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        assert_eq!(
            store.put("output", b"original").unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"original");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn conflicting_artifact_destination_is_an_error_at_initialization_or_first_write() {
        let root = std::env::temp_dir().join(format!(
            "slim-artifact-conflict-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&root, b"preserve").unwrap();
        assert!(ArtifactStore::new(&root).is_err());
        std::fs::remove_file(&root).unwrap();
        let store = ArtifactStore::new(&root).unwrap();
        std::fs::write(&root, b"preserve").unwrap();
        assert!(store.put("output", b"payload").is_err());
        assert_eq!(std::fs::read(&root).unwrap(), b"preserve");
        std::fs::remove_file(&root).unwrap();
    }

    #[test]
    fn staged_artifact_drops_temp_file_and_falls_back_when_hard_link_unsupported() {
        let root = std::env::temp_dir().join(format!(
            "slim-artifact-stage-fallback-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = ArtifactStore::new(&root).unwrap();
        let staged = store.stage("stage-drop", b"drop me").unwrap();
        drop(staged);
        assert_eq!(
            std::fs::read_dir(&root).unwrap().count(),
            0,
            "dropping an uncommitted StagedArtifact must clean up its temp file"
        );

        let staged = store.stage("fallback-copy", b"copy payload").unwrap();
        let handle = store
            .commit_staged_with_linker(staged, |_, _| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "hard links unsupported",
                ))
            })
            .expect("create_new copy fallback should succeed");
        assert_eq!(store.read(&handle).unwrap(), b"copy payload");
        assert_eq!(
            std::fs::read_dir(&root).unwrap().count(),
            1,
            "only final artifact file should remain after commit"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn read_id_verified_caches_unchanged_artifact_and_rejects_corruption() {
        let root = std::env::temp_dir().join(format!(
            "slim-artifact-verified-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = ArtifactStore::new(&root).unwrap();
        let handle = store.put("cache-check", b"valid utf8 body").unwrap();
        let first = store.read_id_verified(&handle.id).unwrap();
        let second = store.read_id_verified(&handle.id).unwrap();
        assert!(std::sync::Arc::ptr_eq(&first, &second));
        assert_eq!(first.as_str(), Some("valid utf8 body"));

        std::fs::write(&handle.path, b"corrupt utf8 body!!").unwrap();
        assert_eq!(
            store.read_id_verified(&handle.id).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
