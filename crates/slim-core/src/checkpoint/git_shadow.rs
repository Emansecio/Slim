use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

const SHADOW_GIT_TIMEOUT: Duration = Duration::from_secs(3);

/// Pathspec for `git add -A` that keeps Slim's own journals and artifacts out
/// of every captured tree without hashing them first.
const ADD_ALL_EXCEPT_SLIM: &[&str] = &["add", "-A", "--", ".", ":(exclude).slim"];

use super::{
    is_safe_workspace_rel_path, now_ms, project_hash, remove_file_and_empty_parents,
    sanitize_ref_component, slim_data_root, CheckpointPayload, RestoreSummary, TurnCheckpoint,
    CHECKPOINT_VERSION,
};

static TMP_INDEX_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempIndex {
    path: PathBuf,
}

impl TempIndex {
    fn new(prefix: &str) -> Result<Self, String> {
        let base = slim_data_root()
            .map(|r| r.join("checkpoints").join("tmp"))
            .unwrap_or_else(|| std::env::temp_dir().join("slim-checkpoints"));
        std::fs::create_dir_all(&base)
            .map_err(|e| format!("checkpoint temp dir creation failed: {e}"))?;
        let seq = TMP_INDEX_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = base.join(format!("{prefix}-{}-{seq}.idx", std::process::id()));
        let _ = std::fs::remove_file(&path);
        Ok(Self { path })
    }
}

impl Drop for TempIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Repository roots already resolved per canonical workspace. Only positive
/// answers are kept, and each use re-checks them (see [`cached_repo_root`]).
static REPO_ROOTS: LazyLock<Mutex<HashMap<PathBuf, PathBuf>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// [`git_repo_root`] without a `git rev-parse` per turn. A cached root is
/// reused only while its `.git` still exists and no directory between `cwd`
/// and that root gained a `.git` of its own (a nested `git init`); otherwise
/// git is asked again.
pub(super) fn cached_repo_root(cwd: &Path) -> Option<PathBuf> {
    let cached = REPO_ROOTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(cwd)
        .cloned();
    if let Some(root) = cached {
        let nested_repo = cwd
            .ancestors()
            .take_while(|dir| *dir != root.as_path())
            .any(|dir| dir.join(".git").exists());
        if !nested_repo && root.join(".git").exists() {
            return Some(root);
        }
    }
    let resolved = git_repo_root(cwd);
    let mut roots = REPO_ROOTS.lock().unwrap_or_else(|e| e.into_inner());
    match &resolved {
        Some(root) => {
            roots.insert(cwd.to_path_buf(), root.clone());
        }
        None => {
            roots.remove(cwd);
        }
    }
    resolved
}

pub(super) fn git_repo_root(cwd: &Path) -> Option<PathBuf> {
    let out = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if raw.is_empty() {
        return None;
    }
    let path = PathBuf::from(&raw);
    Some(std::fs::canonicalize(&path).unwrap_or(path))
}

fn run_git_with_index(
    repo_root: &Path,
    index_path: &Path,
    args: &[&str],
) -> Result<Vec<u8>, String> {
    let mut child = Command::new("git")
        .args(args)
        .current_dir(repo_root)
        .env("GIT_INDEX_FILE", index_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("git {:?} failed: {e}", args))?;

    // Each pipe is drained on its own thread and reported on a channel, so the
    // caller blocks until both reach EOF (git exited) or the deadline passes,
    // instead of polling `try_wait` on a fixed interval.
    let (done_tx, done_rx) = std::sync::mpsc::channel::<(bool, Vec<u8>)>();
    for (is_stdout, pipe) in [
        (true, child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>)),
        (false, child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>)),
    ] {
        let done_tx = done_tx.clone();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut p) = pipe {
                let _ = p.read_to_end(&mut buf);
            }
            let _ = done_tx.send((is_stdout, buf));
        });
    }
    drop(done_tx);

    let deadline = Instant::now() + SHADOW_GIT_TIMEOUT;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    for _ in 0..2 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match done_rx.recv_timeout(remaining) {
            Ok((true, buf)) => stdout = buf,
            Ok((false, buf)) => stderr = buf,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "git {:?} timed out after {}s",
                    args,
                    SHADOW_GIT_TIMEOUT.as_secs()
                ));
            }
        }
    }
    // Both pipes closed: git is exiting, so this wait returns at once.
    let status = match child.wait() {
        Ok(status) => status,
        Err(e) => {
            let _ = child.kill();
            return Err(format!("git {:?} wait failed: {e}", args));
        }
    };
    if status.success() {
        Ok(stdout)
    } else {
        let stderr = String::from_utf8_lossy(&stderr).trim().to_owned();
        Err(if stderr.is_empty() {
            format!("git {:?} exited with {}", args, status)
        } else {
            stderr
        })
    }
}

fn run_git(repo_root: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(repo_root)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("git {:?} failed: {e}", args))?;
    if out.status.success() {
        Ok(out.stdout)
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        Err(if stderr.is_empty() {
            format!("git {:?} exited with {}", args, out.status)
        } else {
            stderr
        })
    }
}

/// Per-process guards for the persistent shadow indexes, one per index file,
/// so captures of concurrent sessions in one project (the Desktop) take turns
/// instead of failing on git's `index.lock`.
static SHADOW_INDEX_LOCKS: LazyLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The project's persistent shadow index: `~/.slim/checkpoints/<hash>/shadow.index`.
fn persistent_index_path(repo_root: &Path) -> Option<PathBuf> {
    Some(
        slim_data_root()?
            .join("checkpoints")
            .join(project_hash(repo_root))
            .join("shadow.index"),
    )
}

/// Tree of the current worktree (minus `.slim/` and ignored files).
///
/// The project keeps a persistent shadow index, so `git add -A` reuses its
/// stat cache and only re-hashes files that changed since the previous
/// capture instead of the whole worktree. Any failure of that path (missing
/// objects, a corrupt index, a lock held by another process) falls back to a
/// fresh temporary index built from scratch, which is the reference result.
fn write_transient_tree(repo_root: &Path) -> Result<String, String> {
    if let Some(index_path) = persistent_index_path(repo_root) {
        let lock = {
            let mut locks = SHADOW_INDEX_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
            Arc::clone(locks.entry(index_path.clone()).or_default())
        };
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        remove_stale_index_lock(&index_path);
        let persisted = index_path
            .parent()
            .ok_or_else(|| "invalid shadow index path".to_owned())
            .and_then(|dir| {
                std::fs::create_dir_all(dir)
                    .map_err(|e| format!("checkpoint index dir creation failed: {e}"))
            })
            .and_then(|()| tree_from_index(repo_root, &index_path, true));
        match persisted {
            Ok(sha) => return Ok(sha),
            Err(error) => {
                // Another process holds the index: leave its file alone.
                if !error.contains(".lock") {
                    let _ = std::fs::remove_file(&index_path);
                }
            }
        }
    }
    let tmp = TempIndex::new("shadow")?;
    tree_from_index(repo_root, &tmp.path, false)
}

/// A `<index>.lock` left by a git that was killed (the timeout above) would
/// otherwise send every later capture down the slow path. No shadow git
/// command outlives its timeout, so a lock this old has no live owner.
fn remove_stale_index_lock(index_path: &Path) {
    let mut lock_name = index_path.as_os_str().to_owned();
    lock_name.push(".lock");
    let lock_path = PathBuf::from(lock_name);
    let stale = std::fs::metadata(&lock_path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age > SHADOW_GIT_TIMEOUT * 20);
    if stale {
        let _ = std::fs::remove_file(&lock_path);
    }
}

/// Stages the worktree into `index_path` and writes its tree. A `reused`
/// index may still hold paths that became ignored since it was written (a
/// fresh `add -A` would not add them), so those are dropped before the tree
/// is written; the result equals a capture from an empty index.
fn tree_from_index(repo_root: &Path, index_path: &Path, reused: bool) -> Result<String, String> {
    if !reused {
        run_git_with_index(repo_root, index_path, &["read-tree", "--empty"])?;
    }
    run_git_with_index(repo_root, index_path, ADD_ALL_EXCEPT_SLIM)?;
    if reused {
        let ignored = run_git_with_index(
            repo_root,
            index_path,
            &["ls-files", "-z", "--cached", "--ignored", "--exclude-standard"],
        )?;
        let ignored: Vec<String> = ignored
            .split(|b| *b == 0)
            .filter(|path| !path.is_empty())
            .map(|path| String::from_utf8_lossy(path).into_owned())
            .collect();
        for chunk in ignored.chunks(200) {
            // Literal: a file name with glob characters must not match others.
            let mut args = vec![
                "--literal-pathspecs",
                "rm",
                "--cached",
                "-q",
                "--ignore-unmatch",
                "--",
            ];
            args.extend(chunk.iter().map(String::as_str));
            run_git_with_index(repo_root, index_path, &args)?;
        }
    }
    let tree_bytes = run_git_with_index(repo_root, index_path, &["write-tree"])?;
    let sha = String::from_utf8_lossy(&tree_bytes).trim().to_owned();
    if sha.len() < 40 {
        return Err(format!("unexpected git write-tree output: {sha}"));
    }
    Ok(sha)
}

/// The tree a capture from an empty index produces (the reference result the
/// persistent index must match).
#[cfg(test)]
pub(super) fn fresh_tree_for_tests(repo_root: &Path) -> Result<String, String> {
    let tmp = TempIndex::new("fresh-test")?;
    tree_from_index(repo_root, &tmp.path, false)
}

pub(super) fn capture(
    repo_root: &Path,
    session_id: &str,
    first_seq: u64,
) -> Result<CheckpointPayload, String> {
    let tree_sha = write_transient_tree(repo_root)?;
    let ref_name = format!(
        "refs/slim/checkpoints/{}/{}",
        sanitize_ref_component(session_id),
        first_seq
    );
    run_git(repo_root, &["update-ref", &ref_name, &tree_sha])?;
    Ok(CheckpointPayload::GitShadow {
        repo_root: repo_root.display().to_string(),
        tree_sha,
        ref_name,
    })
}

fn diff_trees(
    repo_root: &Path,
    from_tree: &str,
    to_tree: &str,
) -> Result<(Vec<String>, Vec<String>), String> {
    let raw = run_git(
        repo_root,
        &["diff-tree", "-r", "--name-status", "--no-renames", "-z", from_tree, to_tree],
    )?;
    let mut restored = Vec::new();
    let mut removed = Vec::new();
    let mut tokens = raw.split(|b| *b == 0);
    while let Some(status_bytes) = tokens.next() {
        if status_bytes.is_empty() {
            continue;
        }
        let Some(path_bytes) = tokens.next() else {
            break;
        };
        let status = String::from_utf8_lossy(status_bytes);
        let rel = String::from_utf8_lossy(path_bytes).into_owned();
        if !is_safe_workspace_rel_path(&rel) {
            continue;
        }
        match status.chars().next() {
            Some('D') => removed.push(rel),
            Some('A' | 'M' | 'T') => restored.push(rel),
            _ => {}
        }
    }
    Ok((restored, removed))
}

pub(super) fn preview(repo_root: &Path, target_tree: &str) -> Result<RestoreSummary, String> {
    let cur_tree = write_transient_tree(repo_root)?;
    let (restored_files, removed_files) = diff_trees(repo_root, &cur_tree, target_tree)?;
    Ok(RestoreSummary {
        restored_files,
        removed_files,
        undo_checkpoint: None,
    })
}

pub(super) fn restore(
    repo_root: &Path,
    session_id: &str,
    undo_seq: u64,
    target_tree: &str,
) -> Result<RestoreSummary, String> {
    let undo_ref = format!(
        "refs/slim/checkpoints/{}/undo-{}",
        sanitize_ref_component(session_id),
        undo_seq
    );
    let undo_tree = write_transient_tree(repo_root)?;
    run_git(repo_root, &["update-ref", &undo_ref, &undo_tree])?;
    let undo_checkpoint = TurnCheckpoint {
        version: CHECKPOINT_VERSION,
        first_seq: undo_seq,
        created_at_ms: now_ms(),
        cwd: repo_root.display().to_string(),
        payload: CheckpointPayload::GitShadow {
            repo_root: repo_root.display().to_string(),
            tree_sha: undo_tree.clone(),
            ref_name: undo_ref,
        },
    };

    let (restored_files, removed_files) = diff_trees(repo_root, &undo_tree, target_tree)?;
    for rel in &removed_files {
        remove_file_and_empty_parents(repo_root, rel)?;
    }

    if !restored_files.is_empty() {
        let tmp = TempIndex::new("restore")?;
        run_git_with_index(repo_root, &tmp.path, &["read-tree", target_tree])?;
        for chunk in restored_files.chunks(200) {
            let mut cmd = Command::new("git");
            cmd.args(["checkout-index", "-f", "--"])
                .args(chunk)
                .current_dir(repo_root)
                .env("GIT_INDEX_FILE", &tmp.path)
                .stdin(Stdio::null());
            let out = cmd
                .output()
                .map_err(|e| format!("git checkout-index failed: {e}"))?;
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                return Err(if stderr.is_empty() {
                    format!("git checkout-index exited with {}", out.status)
                } else {
                    stderr
                });
            }
        }
    }

    Ok(RestoreSummary {
        restored_files,
        removed_files,
        undo_checkpoint: Some(undo_checkpoint),
    })
}

pub(super) fn prune(repo_root: &Path, keep_latest: usize) {
    let Ok(out) = run_git(
        repo_root,
        &[
            "for-each-ref",
            "--sort=-creatordate",
            "--format=%(refname)",
            "refs/slim/checkpoints",
        ],
    ) else {
        return;
    };
    let refs: Vec<&str> = std::str::from_utf8(&out)
        .unwrap_or("")
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    for old_ref in refs.into_iter().skip(keep_latest) {
        let _ = run_git(repo_root, &["update-ref", "-d", old_ref]);
    }
}
