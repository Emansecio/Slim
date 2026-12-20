use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime};

use ignore::WalkBuilder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{
    ensure_no_symlink_parent_components, ensure_no_symlink_parent_components_allowing_removed,
    ensure_safe_write_target, is_safe_workspace_rel_path, now_ms, project_hash,
    remove_file_and_empty_parents, sanitize_ref_component, slim_data_root, CheckpointPayload,
    RestoreSummary, TurnCheckpoint, CHECKPOINT_VERSION,
};
use crate::tools::SKIP_DIR_NAMES;

const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_TOTAL_BACKUP_BYTES: u64 = 32 * 1024 * 1024;
const MAX_WALK_ENTRIES: usize = 20_000;
const MAX_WALK_DURATION: Duration = Duration::from_millis(1_500);
static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
struct FileEntryMeta {
    sha256: String,
    size: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, Eq, PartialEq)]
struct BackupManifest {
    files: BTreeMap<String, FileEntryMeta>,
    #[serde(default)]
    modes: BTreeMap<String, u32>,
    #[serde(default)]
    skipped_files: BTreeSet<String>,
}

/// Content hash of each file the previous capture of a project read, with the
/// size and mtime it had then, so the next capture re-reads only what changed.
struct PreviousScan {
    /// When that capture started walking: a file modified within the mtime
    /// granularity before it may have changed again without a new mtime.
    started: SystemTime,
    files: HashMap<String, (u64, SystemTime, String, Option<u32>)>,
}

/// Keyed by the project's backup root (which also scopes the blob store).
static PREVIOUS_SCANS: LazyLock<Mutex<HashMap<PathBuf, PreviousScan>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// A file whose mtime is this close to the previous capture's start is
/// re-hashed even when size and mtime match (coarse-timestamp filesystems).
const MTIME_SAFETY_MARGIN: Duration = Duration::from_secs(2);
/// Grace period before `prune` deletes stale temp files or unreferenced orphan blobs.
const ORPHAN_BLOB_GRACE_PERIOD: Duration = Duration::from_secs(60);

/// Per-project in-process mutex paired with `.checkpoint.lock` for
/// cross-process serialization of `capture_with_manifest` and `prune`.
static PROJECT_LOCKS: LazyLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn with_project_lock<T>(
    proj_dir: &Path,
    f: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let lock = {
        let mut map = PROJECT_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            map.entry(proj_dir.to_path_buf())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    };
    let _in_process = lock.lock().unwrap_or_else(|e| e.into_inner());
    std::fs::create_dir_all(proj_dir)
        .map_err(|e| format!("failed to create checkpoint dir: {e}"))?;
    let lock_path = proj_dir.join(".checkpoint.lock");
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(&lock_path)
        .map_err(|e| format!("failed to open checkpoint lock {}: {e}", lock_path.display()))?;
    file.lock()
        .map_err(|e| format!("failed to lock checkpoint {}: {e}", lock_path.display()))?;
    let res = f();
    let _ = file.unlock();
    drop(file);
    res
}

fn is_older_than_grace(entry: &std::fs::DirEntry, grace: Duration) -> bool {
    entry
        .metadata()
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age > grace)
}

struct WorkspaceFile {
    rel: String,
    full: PathBuf,
    size: u64,
    mtime: Option<SystemTime>,
    mode: Option<u32>,
}

struct WorkspaceWalk {
    files: Vec<WorkspaceFile>,
    skipped_oversized: Vec<String>,
}

fn write_atomic(target: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write as _;

    let parent = target
        .parent()
        .ok_or_else(|| format!("missing parent dir for {}", target.display()))?;
    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".slim-tmp-{}-{seq}", std::process::id()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(|e| format!("failed to create temp file for {}: {e}", target.display()))?;
    let write_res = (|| -> std::io::Result<()> {
        file.write_all(bytes)?;
        file.sync_data()?;
        Ok(())
    })();
    drop(file);
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("failed to write {}: {e}", target.display()));
    }
    if let Err(e) = std::fs::rename(&tmp, target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("failed to rename {}: {e}", target.display()));
    }
    Ok(())
}

fn metadata_mode(meta: &std::fs::Metadata) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Some(meta.permissions().mode())
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        None
    }
}

fn apply_mode(path: &Path, mode: Option<u32>) -> Result<(), String> {
    #[cfg(unix)]
    if let Some(m) = mode {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(m))
            .map_err(|e| format!("failed to restore permissions on {}: {e}", path.display()))?;
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn project_backup_root(cwd: &Path) -> Result<PathBuf, String> {
    let data = slim_data_root().ok_or_else(|| "cannot resolve HOME or SLIM_HOME".to_owned())?;
    let canon = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    Ok(data.join("checkpoints").join(project_hash(&canon)))
}

fn walk_workspace_files(cwd: &Path) -> Result<WorkspaceWalk, String> {
    let mut builder = WalkBuilder::new(cwd);
    builder
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .follow_links(false)
        .filter_entry(|entry| {
            let name = entry.file_name().to_string_lossy();
            if name == ".git" || name == ".slim" {
                return false;
            }
            if entry.file_type().is_some_and(|ft| ft.is_dir()) {
                return !SKIP_DIR_NAMES.contains(&name.as_ref());
            }
            true
        });

    let started = std::time::Instant::now();
    let mut visited = 0usize;
    let mut files = Vec::new();
    let mut skipped_oversized = Vec::new();
    for entry in builder.build().flatten() {
        visited += 1;
        if visited > MAX_WALK_ENTRIES
            || (visited % 256 == 0 && started.elapsed() > MAX_WALK_DURATION)
        {
            return Err("workspace too large for file backup checkpoint".to_owned());
        }
        let Ok(ft) = entry.file_type().ok_or(()) else {
            continue;
        };
        if !ft.is_file() || ft.is_symlink() {
            continue;
        }
        let Ok(rel_path) = entry.path().strip_prefix(cwd) else {
            continue;
        };
        let rel = rel_path.to_string_lossy().replace('\\', "/");
        if !is_safe_workspace_rel_path(&rel) {
            continue;
        }
        let metadata = entry.metadata().ok();
        let size = metadata.as_ref().map_or(u64::MAX, |m| m.len());
        if size <= MAX_FILE_BYTES {
            files.push(WorkspaceFile {
                rel,
                full: entry.path().to_path_buf(),
                size,
                mtime: metadata.as_ref().and_then(|m| m.modified().ok()),
                mode: metadata.as_ref().and_then(metadata_mode),
            });
        } else {
            skipped_oversized.push(rel);
        }
    }
    Ok(WorkspaceWalk {
        files,
        skipped_oversized,
    })
}

pub(super) fn capture(cwd: &Path, session_id: &str, first_seq: u64) -> Result<CheckpointPayload, String> {
    let (payload, _) = capture_with_manifest(
        cwd,
        &format!("{}-{}", sanitize_ref_component(session_id), first_seq),
    )?;
    Ok(payload)
}

fn capture_with_manifest(
    cwd: &Path,
    slot_name: &str,
) -> Result<(CheckpointPayload, BackupManifest), String> {
    let proj_dir = project_backup_root(cwd)?;
    let blobs_dir = proj_dir.join("blobs");
    let snap_dir = proj_dir.join("snaps").join(slot_name);
    with_project_lock(&proj_dir, || {
        std::fs::create_dir_all(&blobs_dir)
            .map_err(|e| format!("failed to create checkpoint blobs dir: {e}"))?;
        std::fs::create_dir_all(&snap_dir)
            .map_err(|e| format!("failed to create checkpoint snap dir: {e}"))?;

        let started = SystemTime::now();
        let previous = PREVIOUS_SCANS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&proj_dir);
        let mut scan = PreviousScan {
            started,
            files: HashMap::new(),
        };
        let mut manifest = BackupManifest::default();
        let walk = walk_workspace_files(cwd)?;
        for rel in walk.skipped_oversized {
            manifest.skipped_files.insert(rel);
        }
        let mut total_bytes = 0u64;
        for file in walk.files {
            if total_bytes.saturating_add(file.size) > MAX_TOTAL_BACKUP_BYTES {
                manifest.skipped_files.insert(file.rel);
                continue;
            }
            // Same size and mtime as in the previous capture, modified safely
            // before it started, and its blob is still stored with matching size: reuse the hash.
            let reused = previous.as_ref().zip(file.mtime).and_then(|(prev, mtime)| {
                let (size, seen_mtime, hash, _) = prev.files.get(&file.rel)?;
                let settled = mtime
                    .checked_add(MTIME_SAFETY_MARGIN)
                    .is_some_and(|limit| limit < prev.started);
                let blob_ok = std::fs::metadata(blobs_dir.join(hash))
                    .ok()
                    .is_some_and(|m| m.is_file() && m.len() == file.size);
                (*size == file.size && *seen_mtime == mtime && settled && blob_ok)
                    .then(|| hash.clone())
            });
            let (hash, size, mode) = match reused {
                Some(hash) => (hash, file.size, file.mode),
                None => {
                    let Ok(bytes) = std::fs::read(&file.full) else {
                        manifest.skipped_files.insert(file.rel);
                        continue;
                    };
                    let hash = sha256_hex(&bytes);
                    let blob_path = blobs_dir.join(&hash);
                    let blob_valid = std::fs::metadata(&blob_path)
                        .ok()
                        .is_some_and(|m| m.is_file() && m.len() == bytes.len() as u64);
                    if !blob_valid {
                        write_atomic(&blob_path, &bytes)?;
                    }
                    (hash, bytes.len() as u64, file.mode)
                }
            };
            total_bytes = total_bytes.saturating_add(size);
            if let Some(mtime) = file.mtime.filter(|_| size == file.size) {
                scan.files
                    .insert(file.rel.clone(), (size, mtime, hash.clone(), mode));
            }
            if let Some(m) = mode {
                manifest.modes.insert(file.rel.clone(), m);
            }
            manifest
                .files
                .insert(file.rel, FileEntryMeta { sha256: hash, size });
        }
        let mut scans = PREVIOUS_SCANS.lock().unwrap_or_else(|e| e.into_inner());
        if scans.len() >= 32 {
            scans.clear();
        }
        scans.insert(proj_dir.clone(), scan);
        drop(scans);

        let manifest_path = snap_dir.join("manifest.json");
        let encoded = serde_json::to_vec(&manifest)
            .map_err(|e| format!("failed to serialize checkpoint manifest: {e}"))?;
        write_atomic(&manifest_path, &encoded)?;

        Ok((
            CheckpointPayload::FileBackup {
                backup_dir: snap_dir.display().to_string(),
                file_count: manifest.files.len(),
            },
            manifest,
        ))
    })
}

fn load_manifest(backup_dir: &Path) -> Result<(BackupManifest, PathBuf), String> {
    let manifest_path = backup_dir.join("manifest.json");
    let data = std::fs::read(&manifest_path)
        .map_err(|e| format!("failed to read checkpoint manifest: {e}"))?;
    let manifest: BackupManifest = serde_json::from_slice(&data)
        .map_err(|e| format!("corrupt checkpoint manifest: {e}"))?;
    let blobs_dir = backup_dir
        .parent()
        .and_then(|snaps| snaps.parent())
        .map(|proj| proj.join("blobs"))
        .ok_or_else(|| "invalid checkpoint backup path layout".to_owned())?;
    Ok((manifest, blobs_dir))
}

fn compute_diff(cwd: &Path, manifest: &BackupManifest) -> Result<(Vec<String>, Vec<String>), String> {
    let mut cur_map = BTreeMap::new();
    let walk = walk_workspace_files(cwd)?;
    for file in walk.files {
        cur_map.insert(file.rel, (file.full, file.size, file.mode));
    }
    let mut restored_files = Vec::new();
    let mut removed_files = Vec::new();

    for rel in cur_map.keys() {
        if !manifest.files.contains_key(rel) && !manifest.skipped_files.contains(rel) {
            removed_files.push(rel.clone());
        }
    }
    for (rel, meta) in &manifest.files {
        let target_mode = manifest.modes.get(rel).copied();
        match cur_map.get(rel) {
            None => restored_files.push(rel.clone()),
            Some((full, size, mode)) => {
                let unchanged = *size == meta.size
                    && (target_mode.is_none() || *mode == target_mode)
                    && std::fs::read(full)
                        .map(|bytes| sha256_hex(&bytes) == meta.sha256)
                        .unwrap_or(false);
                if !unchanged {
                    restored_files.push(rel.clone());
                }
            }
        }
    }
    Ok((restored_files, removed_files))
}

fn compute_diff_manifests(
    current: &BackupManifest,
    target: &BackupManifest,
) -> (Vec<String>, Vec<String>) {
    let mut restored_files = Vec::new();
    let mut removed_files = Vec::new();
    for rel in current.files.keys() {
        if !target.files.contains_key(rel) && !target.skipped_files.contains(rel) {
            removed_files.push(rel.clone());
        }
    }
    for (rel, target_meta) in &target.files {
        let target_mode = target.modes.get(rel).copied();
        let cur_mode = current.modes.get(rel).copied();
        let unchanged = current.files.get(rel).is_some_and(|cur_meta| {
            cur_meta.size == target_meta.size
                && cur_meta.sha256 == target_meta.sha256
                && (target_mode.is_none() || cur_mode == target_mode)
        });
        if !unchanged {
            restored_files.push(rel.clone());
        }
    }
    (restored_files, removed_files)
}

pub(super) fn preview(cwd: &Path, backup_dir: &Path) -> Result<RestoreSummary, String> {
    let (manifest, _) = load_manifest(backup_dir)?;
    let (restored_files, removed_files) = compute_diff(cwd, &manifest)?;
    Ok(RestoreSummary {
        restored_files,
        removed_files,
        undo_checkpoint: None,
    })
}

pub(super) fn restore(
    cwd: &Path,
    session_id: &str,
    undo_seq: u64,
    backup_dir: &Path,
) -> Result<RestoreSummary, String> {
    let canonical_root = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let (manifest, blobs_dir) = load_manifest(backup_dir)?;
    let undo_slot = format!("{}-undo-{}", sanitize_ref_component(session_id), undo_seq);
    let (undo_payload, undo_manifest) = capture_with_manifest(&canonical_root, &undo_slot)?;
    let undo_backup_dir = match &undo_payload {
        CheckpointPayload::FileBackup { backup_dir, .. } => backup_dir.clone(),
        CheckpointPayload::GitShadow { .. } => String::new(),
    };
    let undo_checkpoint = TurnCheckpoint {
        version: CHECKPOINT_VERSION,
        first_seq: undo_seq,
        created_at_ms: now_ms(),
        cwd: canonical_root.display().to_string(),
        payload: undo_payload,
    };

    let (restored_files, removed_files) = compute_diff_manifests(&undo_manifest, &manifest);

    // Pre-validate every path and verify every blob hash/size BEFORE mutating disk (`CP-2`, `CP-4`).
    let removed_set: HashSet<&str> = removed_files.iter().map(String::as_str).collect();
    for rel in &removed_files {
        let _ = ensure_no_symlink_parent_components(&canonical_root, rel)?;
    }
    let mut staged_restores: Vec<(String, Vec<u8>, Option<u32>)> =
        Vec::with_capacity(restored_files.len());
    for rel in &restored_files {
        if !is_safe_workspace_rel_path(rel) {
            return Err(format!("unsafe checkpoint relative path: {rel}"));
        }
        let _ = ensure_no_symlink_parent_components_allowing_removed(
            &canonical_root,
            rel,
            &removed_set,
        )?;
        let Some(meta) = manifest.files.get(rel) else {
            continue;
        };
        let blob_path = blobs_dir.join(&meta.sha256);
        let bytes = std::fs::read(&blob_path)
            .map_err(|e| format!("missing checkpoint blob for {rel}: {e}"))?;
        if bytes.len() as u64 != meta.size || sha256_hex(&bytes) != meta.sha256 {
            return Err(format!("corrupt checkpoint blob integrity mismatch for {rel}"));
        }
        staged_restores.push((rel.clone(), bytes, manifest.modes.get(rel).copied()));
    }

    for rel in &removed_files {
        if let Err(err) = remove_file_and_empty_parents(&canonical_root, rel) {
            return Err(format!(
                "{err} (pre-restore undo checkpoint saved at {undo_backup_dir})"
            ));
        }
    }
    for (rel, bytes, mode) in staged_restores {
        let write_res = (|| -> Result<(), String> {
            let dest = ensure_safe_write_target(&canonical_root, &rel)?;
            // `write_atomic` replaces a leaf symlink atomically inside verified
            // `canonical_parent` without ever following the symlink (`CP-2`).
            write_atomic(&dest, &bytes)?;
            apply_mode(&dest, mode)?;
            Ok(())
        })();
        if let Err(err) = write_res {
            return Err(format!(
                "failed to restore {rel}: {err} (pre-restore undo checkpoint saved at {undo_backup_dir})"
            ));
        }
    }

    Ok(RestoreSummary {
        restored_files,
        removed_files,
        undo_checkpoint: Some(undo_checkpoint),
    })
}

pub(super) fn prune(cwd: &Path, keep_latest: usize, max_age_days: u64) {
    let Ok(proj_dir) = project_backup_root(cwd) else {
        return;
    };
    if !proj_dir.join("snaps").is_dir() && !proj_dir.join("blobs").is_dir() {
        return;
    }
    let _ = with_project_lock(&proj_dir, || {
        let snaps_dir = proj_dir.join("snaps");
        let Ok(entries) = std::fs::read_dir(&snaps_dir) else {
            return Ok(());
        };
        let cutoff = SystemTime::now()
            .checked_sub(Duration::from_secs(max_age_days.saturating_mul(86_400)))
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let mut dirs: Vec<(SystemTime, PathBuf)> = entries
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|ft| ft.is_dir()))
            .map(|e| {
                let mtime = e
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                (mtime, e.path())
            })
            .collect();
        dirs.sort_by(|a, b| b.0.cmp(&a.0));
        let mut kept_dirs = Vec::new();
        let mut pruned_dirs = Vec::new();
        for (idx, (mtime, path)) in dirs.into_iter().enumerate() {
            if idx >= keep_latest || mtime < cutoff {
                pruned_dirs.push(path);
            } else {
                kept_dirs.push(path);
            }
        }

        // Record blobs referenced by snapshots deleted under this exclusive lock so they
        // can be reclaimed immediately, while any other unreferenced blob waits out
        // `ORPHAN_BLOB_GRACE_PERIOD`.
        let mut pruned_blobs: HashSet<String> = HashSet::new();
        for snap_dir in pruned_dirs {
            if let Ok(data) = std::fs::read(snap_dir.join("manifest.json")) {
                if let Ok(manifest) = serde_json::from_slice::<BackupManifest>(&data) {
                    for meta in manifest.files.values() {
                        pruned_blobs.insert(meta.sha256.clone());
                    }
                }
            }
            let _ = std::fs::remove_dir_all(snap_dir);
        }

        // Garbage-collect unreferenced blobs when every surviving manifest parses cleanly (`CP-10`).
        let mut referenced_blobs: HashSet<String> = HashSet::new();
        for snap_dir in kept_dirs {
            let Ok(data) = std::fs::read(snap_dir.join("manifest.json")) else {
                return Ok(());
            };
            let Ok(manifest) = serde_json::from_slice::<BackupManifest>(&data) else {
                return Ok(());
            };
            for meta in manifest.files.values() {
                referenced_blobs.insert(meta.sha256.clone());
            }
        }
        let blobs_dir = proj_dir.join("blobs");
        if let Ok(blob_entries) = std::fs::read_dir(&blobs_dir) {
            for entry in blob_entries.flatten() {
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if name_str.starts_with(".slim-tmp-") {
                    if is_older_than_grace(&entry, ORPHAN_BLOB_GRACE_PERIOD) {
                        let _ = std::fs::remove_file(entry.path());
                    }
                    continue;
                }
                if !referenced_blobs.contains(name_str.as_ref()) {
                    let removable = pruned_blobs.contains(name_str.as_ref())
                        || is_older_than_grace(&entry, ORPHAN_BLOB_GRACE_PERIOD);
                    if removable {
                        let _ = std::fs::remove_file(entry.path());
                    }
                }
            }
        }
        Ok(())
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestHomeGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        root: PathBuf,
    }

    impl Drop for TestHomeGuard {
        fn drop(&mut self) {
            std::env::remove_var("SLIM_HOME");
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn setup_test_workspace(tag: &str) -> (TestHomeGuard, PathBuf) {
        let lock = crate::checkpoint::tests::SLIM_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "slim-fb-{tag}-{}-{nanos}",
            std::process::id()
        ));
        let slim_home = root.join(".slim-home");
        let work = root.join("workspace");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&work).expect("create workspace");
        std::env::set_var("SLIM_HOME", &slim_home);
        (TestHomeGuard { _lock: lock, root }, work)
    }

    #[test]
    fn capture_heals_truncated_blob() {
        let (_guard, work) = setup_test_workspace("heal");
        let payload = b"hello world checkpoint payload";
        std::fs::write(work.join("data.txt"), payload).expect("write data");

        let (_, manifest1) = capture_with_manifest(&work, "s1").expect("capture s1");
        let meta = manifest1.files.get("data.txt").expect("data.txt entry");
        let proj_dir = project_backup_root(&work).expect("project root");
        let blob_path = proj_dir.join("blobs").join(&meta.sha256);
        assert_eq!(std::fs::read(&blob_path).expect("read blob"), payload);

        // Corrupt the stored blob by truncating it to a shorter size.
        std::fs::write(&blob_path, b"hel").expect("truncate blob");
        assert_eq!(std::fs::metadata(&blob_path).expect("meta").len(), 3);

        // Next capture detects the size mismatch and atomically heals the blob.
        let (_, manifest2) = capture_with_manifest(&work, "s2").expect("capture s2");
        assert_eq!(manifest2.files.get("data.txt"), Some(meta));
        assert_eq!(std::fs::read(&blob_path).expect("healed blob"), payload);
    }

    #[test]
    fn concurrent_capture_and_prune_preserve_surviving_blobs_and_grace_period() {
        let (_guard, work) = setup_test_workspace("concurrent");
        std::fs::write(work.join("item.txt"), "seed").expect("write seed");
        capture_with_manifest(&work, "seed").expect("seed capture");

        let proj_dir = project_backup_root(&work).expect("project root");
        let blobs_dir = proj_dir.join("blobs");
        let orphan_path = blobs_dir.join("deadbeef_fresh_orphan");
        std::fs::write(&orphan_path, b"orphan-in-flight").expect("write orphan");

        let work_cap = work.clone();
        let work_prune = work.clone();
        let cap_handle = std::thread::spawn(move || {
            for i in 0..12u64 {
                std::fs::write(work_cap.join("item.txt"), format!("version-{i}"))
                    .expect("write version");
                capture_with_manifest(&work_cap, &format!("cap-{i}")).expect("capture");
            }
        });
        let prune_handle = std::thread::spawn(move || {
            for _ in 0..12u64 {
                prune(&work_prune, 2, 30);
                std::thread::yield_now();
            }
        });
        cap_handle.join().expect("capture thread");
        prune_handle.join().expect("prune thread");

        assert!(
            orphan_path.exists(),
            "fresh unreferenced orphan blob must survive grace period"
        );
        let snaps_dir = proj_dir.join("snaps");
        for entry in std::fs::read_dir(&snaps_dir).expect("read snaps").flatten() {
            let manifest_bytes =
                std::fs::read(entry.path().join("manifest.json")).expect("read manifest");
            let manifest: BackupManifest =
                serde_json::from_slice(&manifest_bytes).expect("parse manifest");
            for (rel, meta) in &manifest.files {
                let blob_bytes =
                    std::fs::read(blobs_dir.join(&meta.sha256)).expect("surviving blob");
                assert_eq!(blob_bytes.len() as u64, meta.size, "size mismatch for {rel}");
                assert_eq!(sha256_hex(&blob_bytes), meta.sha256, "sha256 mismatch for {rel}");
            }
        }
        for entry in std::fs::read_dir(&blobs_dir).expect("read blobs").flatten() {
            assert!(
                !entry.file_name().to_string_lossy().starts_with(".slim-tmp-"),
                "stale temp file left behind: {:?}",
                entry.file_name()
            );
        }
    }
}
