//! Automatic per-turn workspace checkpoints and reversible disk rewind.
//!
//! Uses an isolated shadow Git index (`GIT_INDEX_FILE` + `git write-tree` +
//! `refs/slim/checkpoints/*`) inside Git repositories so user `index`, `stash`,
//! and commit history remain untouched. Falls back to content-addressed file
//! snapshots under `~/.slim/checkpoints/` outside Git repositories.

mod file_backup;
mod git_shadow;
#[cfg(test)]
pub(crate) mod tests;

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const TURN_CHECKPOINT_NAMESPACE: &str = "turn.checkpoint.v1";
const CHECKPOINT_VERSION: u8 = 1;
pub const DEFAULT_KEEP_LATEST: usize = 200;
pub const DEFAULT_MAX_AGE_DAYS: u64 = 30;

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(tag = "backend", rename_all = "snake_case")]
pub enum CheckpointPayload {
    GitShadow {
        repo_root: String,
        tree_sha: String,
        ref_name: String,
    },
    FileBackup {
        backup_dir: String,
        file_count: usize,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct TurnCheckpoint {
    pub version: u8,
    pub first_seq: u64,
    pub created_at_ms: u64,
    pub cwd: String,
    pub payload: CheckpointPayload,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RestoreSummary {
    pub restored_files: Vec<String>,
    pub removed_files: Vec<String>,
    pub undo_checkpoint: Option<TurnCheckpoint>,
}

impl RestoreSummary {
    pub fn total_touched(&self) -> usize {
        self.restored_files.len() + self.removed_files.len()
    }
}

pub(crate) fn is_unsafe_workspace_root(canonical_cwd: &Path) -> bool {
    if canonical_cwd.parent().is_none() {
        return true;
    }
    #[cfg(unix)]
    if canonical_cwd == Path::new("/Users") || canonical_cwd == Path::new("/home") {
        return true;
    }
    for var in ["HOME", "USERPROFILE"] {
        if let Some(home) = std::env::var_os(var).filter(|v| !v.is_empty()) {
            let home_path = PathBuf::from(home);
            let canonical_home = std::fs::canonicalize(&home_path).unwrap_or(home_path);
            if canonical_cwd == canonical_home {
                return true;
            }
        }
    }
    false
}

fn is_unsafe_file_backup_root(canonical_cwd: &Path) -> bool {
    is_unsafe_workspace_root(canonical_cwd)
}

/// Captures a reversible workspace checkpoint prior to executing a turn.
pub fn capture_turn_checkpoint(
    cwd: &Path,
    session_id: &str,
    first_seq: u64,
) -> Result<TurnCheckpoint, String> {
    let created_at_ms = now_ms();
    let canonical_cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    // Only use Git shadow indexing when the workspace itself is the repository root;
    // otherwise an ancestor `.git` (e.g. ~/Documents/.git) would run `git add -A`
    // across unrelated sibling folders. Subdirectories fall back to scoped file_backup.
    if let Some(repo_root) =
        git_shadow::cached_repo_root(&canonical_cwd).filter(|root| *root == canonical_cwd)
    {
        let payload = git_shadow::capture(&repo_root, session_id, first_seq)?;
        return Ok(TurnCheckpoint {
            version: CHECKPOINT_VERSION,
            first_seq,
            created_at_ms,
            cwd: canonical_cwd.display().to_string(),
            payload,
        });
    }
    if is_unsafe_file_backup_root(&canonical_cwd) {
        return Err("skipping file backup checkpoint for home or root directory".to_owned());
    }
    let payload = file_backup::capture(&canonical_cwd, session_id, first_seq)?;
    Ok(TurnCheckpoint {
        version: CHECKPOINT_VERSION,
        first_seq,
        created_at_ms,
        cwd: canonical_cwd.display().to_string(),
        payload,
    })
}

/// Computes which files would be restored or removed without mutating disk.
pub fn preview_restore(cwd: &Path, checkpoint: &TurnCheckpoint) -> Result<RestoreSummary, String> {
    match &checkpoint.payload {
        CheckpointPayload::GitShadow {
            repo_root,
            tree_sha,
            ..
        } => {
            let root = resolve_git_root(cwd, repo_root);
            git_shadow::preview(&root, tree_sha)
        }
        CheckpointPayload::FileBackup { backup_dir, .. } => {
            let target_dir = resolve_backup_cwd(cwd, &checkpoint.cwd);
            file_backup::preview(&target_dir, Path::new(backup_dir))
        }
    }
}

/// Restores disk state to `checkpoint` after capturing an `undo_checkpoint` of
/// the current workspace so the rewind itself can always be undone.
pub fn restore_turn_checkpoint(
    cwd: &Path,
    session_id: &str,
    checkpoint: &TurnCheckpoint,
) -> Result<RestoreSummary, String> {
    let undo_seq = now_ms();
    match &checkpoint.payload {
        CheckpointPayload::GitShadow {
            repo_root,
            tree_sha,
            ..
        } => {
            let root = resolve_git_root(cwd, repo_root);
            git_shadow::restore(&root, session_id, undo_seq, tree_sha)
        }
        CheckpointPayload::FileBackup { backup_dir, .. } => {
            let target_dir = resolve_backup_cwd(cwd, &checkpoint.cwd);
            file_backup::restore(&target_dir, session_id, undo_seq, Path::new(backup_dir))
        }
    }
}

/// Best-effort cleanup of stale checkpoints beyond retention bounds.
pub fn prune_old_checkpoints(cwd: &Path, keep_latest: usize, max_age_days: u64) {
    let canonical_cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    if let Some(repo_root) =
        git_shadow::cached_repo_root(&canonical_cwd).filter(|root| *root == canonical_cwd)
    {
        git_shadow::prune(&repo_root, keep_latest, max_age_days);
    } else {
        file_backup::prune(&canonical_cwd, keep_latest, max_age_days);
    }
}

fn resolve_git_root(cwd: &Path, stored_root: &str) -> PathBuf {
    let stored = PathBuf::from(stored_root);
    if stored.exists() {
        return std::fs::canonicalize(&stored).unwrap_or(stored);
    }
    git_shadow::git_repo_root(cwd).unwrap_or_else(|| cwd.to_path_buf())
}

fn resolve_backup_cwd(cwd: &Path, stored_cwd: &str) -> PathBuf {
    let cur = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    if cur.is_dir() {
        cur
    } else {
        PathBuf::from(stored_cwd)
    }
}

pub(crate) fn slim_data_root() -> Option<PathBuf> {
    if let Some(overridden) = std::env::var_os("SLIM_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(overridden));
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())?;
    Some(PathBuf::from(home).join(".slim"))
}

pub(crate) fn project_hash(canonical_root: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(canonical_root.to_string_lossy().as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(16);
    for b in digest.iter().take(8) {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

pub(crate) fn now_ms() -> u64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    u64::try_from(elapsed).unwrap_or(u64::MAX)
}

fn sanitize_ref_component(raw: &str) -> String {
    let mut cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .collect();
    while cleaned.contains("--") {
        cleaned = cleaned.replace("--", "-");
    }
    let trimmed = cleaned.trim_matches('-');
    if trimmed.is_empty() {
        "session".to_owned()
    } else {
        trimmed.chars().take(64).collect()
    }
}

fn is_safe_workspace_rel_path(rel: &str) -> bool {
    if rel.is_empty() || rel == ".slim" || rel.starts_with(".slim/") || rel == ".git" || rel.starts_with(".git/") {
        return false;
    }
    let path = Path::new(rel);
    !path.components().any(|c| {
        matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    })
}

fn ensure_no_symlink_parent_components(canonical_root: &Path, rel: &str) -> Result<PathBuf, String> {
    ensure_no_symlink_parent_components_inner(canonical_root, rel, None)
}

fn ensure_no_symlink_parent_components_allowing_removed(
    canonical_root: &Path,
    rel: &str,
    scheduled_removals: &HashSet<&str>,
) -> Result<PathBuf, String> {
    ensure_no_symlink_parent_components_inner(canonical_root, rel, Some(scheduled_removals))
}

fn ensure_no_symlink_parent_components_inner(
    canonical_root: &Path,
    rel: &str,
    scheduled_removals: Option<&HashSet<&str>>,
) -> Result<PathBuf, String> {
    if !is_safe_workspace_rel_path(rel) {
        return Err(format!("unsafe checkpoint relative path: {rel}"));
    }
    let rel_path = Path::new(rel);
    let mut cur = canonical_root.to_path_buf();
    let mut cur_rel = String::new();
    let comps: Vec<_> = rel_path.components().collect();
    for (idx, comp) in comps.iter().enumerate() {
        let Component::Normal(part) = comp else {
            return Err(format!("unsafe checkpoint path component in {rel}"));
        };
        cur.push(part);
        if !cur_rel.is_empty() {
            cur_rel.push('/');
        }
        cur_rel.push_str(&part.to_string_lossy());
        let is_last = idx + 1 == comps.len();
        if !is_last {
            match std::fs::symlink_metadata(&cur) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return Err(format!(
                            "refusing symlink or non-directory parent in checkpoint path: {rel}"
                        ));
                    }
                    if !meta.is_dir() {
                        if scheduled_removals
                            .is_some_and(|removed| removed.contains(cur_rel.as_str()))
                        {
                            // A non-symlink file scheduled in `removed_files` will be removed
                            // before `ensure_safe_write_target` recreates parent dirs.
                            for rest in &comps[idx + 1..] {
                                let Component::Normal(part) = rest else {
                                    return Err(format!(
                                        "unsafe checkpoint path component in {rel}"
                                    ));
                                };
                                cur.push(part);
                            }
                            return Ok(cur);
                        }
                        return Err(format!(
                            "refusing symlink or non-directory parent in checkpoint path: {rel}"
                        ));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("failed to inspect checkpoint parent for {rel}: {e}")),
            }
        }
    }
    Ok(cur)
}

fn ensure_safe_write_target(canonical_root: &Path, rel: &str) -> Result<PathBuf, String> {
    if !is_safe_workspace_rel_path(rel) {
        return Err(format!("unsafe checkpoint relative path: {rel}"));
    }
    let rel_path = Path::new(rel);
    let mut cur = canonical_root.to_path_buf();
    let comps: Vec<_> = rel_path.components().collect();
    for (idx, comp) in comps.iter().enumerate() {
        let Component::Normal(part) = comp else {
            return Err(format!("unsafe checkpoint path component in {rel}"));
        };
        let is_last = idx + 1 == comps.len();
        cur.push(part);
        if is_last {
            if let Ok(meta) = std::fs::symlink_metadata(&cur) {
                if meta.is_dir() {
                    return Err(format!("refusing to overwrite directory at {rel}"));
                }
            }
            let parent = cur.parent().unwrap_or(canonical_root);
            let canon_parent = std::fs::canonicalize(parent)
                .map_err(|e| format!("failed to canonicalize parent for {rel}: {e}"))?;
            if !canon_parent.starts_with(canonical_root) {
                return Err(format!("checkpoint write target escapes root: {rel}"));
            }
            return Ok(canon_parent.join(part));
        }
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(format!(
                        "refusing symlink or non-directory parent in checkpoint path: {rel}"
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&cur)
                    .map_err(|err| format!("failed to recreate parent dir for {rel}: {err}"))?;
            }
            Err(e) => return Err(format!("failed to inspect parent dir for {rel}: {e}")),
        }
    }
    Err(format!("empty checkpoint relative path: {rel}"))
}

fn remove_file_and_empty_parents(root: &Path, rel: &str) -> Result<(), String> {
    let canonical_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let target = ensure_no_symlink_parent_components(&canonical_root, rel)?;
    if let Ok(meta) = std::fs::symlink_metadata(&target) {
        if !meta.is_dir() {
            std::fs::remove_file(&target)
                .map_err(|e| format!("failed to remove {rel}: {e}"))?;
        }
    }
    let mut parent = target.parent();
    while let Some(dir) = parent {
        if dir == canonical_root || !dir.starts_with(&canonical_root) {
            break;
        }
        if std::fs::remove_dir(dir).is_err() {
            break;
        }
        parent = dir.parent();
    }
    Ok(())
}
