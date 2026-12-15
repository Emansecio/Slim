use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const SHADOW_GIT_TIMEOUT: Duration = Duration::from_secs(3);

/// Pathspec for `git add -A` that keeps Slim's own journals and artifacts out
/// of every captured tree without hashing them first.
const ADD_ALL_EXCEPT_SLIM: &[&str] = &["add", "-A", "--", ".", ":(exclude).slim"];

/// Overrides hooks, fsmonitor, autocrlf, and LFS/custom filters on all shadow git calls (`CP-6`).
const SHADOW_GIT_CONFIG_ARGS: &[&str] = &[
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.autocrlf=false",
    "-c",
    "filter.lfs.clean=",
    "-c",
    "filter.lfs.smudge=",
    "-c",
    "filter.lfs.process=",
    "-c",
    "filter.lfs.required=false",
];

fn shadow_git_cmd(repo_root: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.args(SHADOW_GIT_CONFIG_ARGS).current_dir(repo_root);
    cmd
}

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

/// Repository roots already resolved per canonical workspace, caching both `Some` and `None`
/// (bounded to avoid unbounded growth in long-running Desktop hubs) (`CP-B7`).
static REPO_ROOTS: LazyLock<Mutex<HashMap<PathBuf, Option<PathBuf>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// [`git_repo_root`] without a `git rev-parse` per turn.
pub(super) fn cached_repo_root(cwd: &Path) -> Option<PathBuf> {
    let cached = REPO_ROOTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(cwd)
        .cloned();
    if let Some(entry) = cached {
        match entry {
            Some(root) => {
                let nested_repo = cwd
                    .ancestors()
                    .take_while(|dir| *dir != root.as_path())
                    .any(|dir| dir.join(".git").exists());
                if !nested_repo && root.join(".git").exists() {
                    return Some(root);
                }
            }
            None => {
                if !cwd.ancestors().any(|dir| dir.join(".git").exists()) {
                    return None;
                }
            }
        }
    }
    let resolved = git_repo_root(cwd);
    let mut roots = REPO_ROOTS.lock().unwrap_or_else(|e| e.into_inner());
    if roots.len() >= 64 {
        roots.clear();
    }
    roots.insert(cwd.to_path_buf(), resolved.clone());
    resolved
}

pub(super) fn git_repo_root(cwd: &Path) -> Option<PathBuf> {
    let out = shadow_git_cmd(cwd)
        .args(["rev-parse", "--show-toplevel"])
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

#[derive(Debug)]
enum GitIndexError {
    TimedOut(String),
    Failed(String),
}

impl GitIndexError {
    fn into_string(self) -> String {
        match self {
            Self::TimedOut(m) | Self::Failed(m) => m,
        }
    }
}

fn run_git_with_index(
    repo_root: &Path,
    index_path: &Path,
    args: &[&str],
) -> Result<Vec<u8>, GitIndexError> {
    let mut child = shadow_git_cmd(repo_root)
        .args(args)
        .env("GIT_INDEX_FILE", index_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| GitIndexError::Failed(format!("git {:?} failed: {e}", args)))?;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let mut timed_out = false;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();

    std::thread::scope(|scope| {
        let (done_tx, done_rx) = std::sync::mpsc::channel::<(bool, Vec<u8>)>();
        for (is_stdout, pipe) in [
            (true, stdout_pipe.map(|p| Box::new(p) as Box<dyn Read + Send>)),
            (false, stderr_pipe.map(|p| Box::new(p) as Box<dyn Read + Send>)),
        ] {
            let done_tx = done_tx.clone();
            scope.spawn(move || {
                let mut buf = Vec::new();
                if let Some(mut p) = pipe {
                    let _ = p.read_to_end(&mut buf);
                }
                let _ = done_tx.send((is_stdout, buf));
            });
        }
        drop(done_tx);

        let deadline = Instant::now() + SHADOW_GIT_TIMEOUT;
        for _ in 0..2 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match done_rx.recv_timeout(remaining) {
                Ok((true, buf)) => stdout = buf,
                Ok((false, buf)) => stderr = buf,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    timed_out = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
            }
        }
    });

    if timed_out {
        return Err(GitIndexError::TimedOut(format!(
            "git {:?} timed out after {}s",
            args,
            SHADOW_GIT_TIMEOUT.as_secs()
        )));
    }
    // Both pipes closed: git is exiting, so this wait returns at once.
    let status = match child.wait() {
        Ok(status) => status,
        Err(e) => {
            let _ = child.kill();
            return Err(GitIndexError::Failed(format!("git {:?} wait failed: {e}", args)));
        }
    };
    if status.success() {
        Ok(stdout)
    } else {
        let stderr = String::from_utf8_lossy(&stderr).trim().to_owned();
        Err(GitIndexError::Failed(if stderr.is_empty() {
            format!("git {:?} exited with {}", args, status)
        } else {
            stderr
        }))
    }
}

fn run_git(repo_root: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let out = shadow_git_cmd(repo_root)
        .args(args)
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

fn run_git_stdin(repo_root: &Path, args: &[&str], input: &[u8]) -> Result<Vec<u8>, String> {
    let mut child = shadow_git_cmd(repo_root)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("git {:?} failed: {e}", args))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(input)
            .map_err(|e| format!("git {:?} stdin write failed: {e}", args))?;
    }
    let out = child
        .wait_with_output()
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
            if locks.len() >= 64 {
                locks.retain(|_, v| Arc::strong_count(v) > 1);
            }
            Arc::clone(locks.entry(index_path.clone()).or_default())
        };
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        remove_stale_index_lock(&index_path);
        let persisted = index_path
            .parent()
            .ok_or_else(|| "invalid shadow index path".to_owned())
            .map_err(GitIndexError::Failed)
            .and_then(|dir| {
                std::fs::create_dir_all(dir).map_err(|e| {
                    GitIndexError::Failed(format!("checkpoint index dir creation failed: {e}"))
                })
            })
            .and_then(|()| {
                let has_existing_index = index_path.is_file();
                tree_from_index(repo_root, &index_path, has_existing_index)
            });
        match persisted {
            Ok(sha) => return Ok(sha),
            Err(GitIndexError::TimedOut(msg)) => {
                // We killed our timed-out child while holding the in-process lock:
                // clear its `.lock` immediately and don't double-timeout on TempIndex (`CP-12`, `CP-B5`).
                remove_index_lock_now(&index_path);
                return Err(msg);
            }
            Err(GitIndexError::Failed(error)) => {
                // Another process holds the index: leave its file alone.
                if !error.contains(".lock") {
                    let _ = std::fs::remove_file(&index_path);
                }
            }
        }
    }
    let tmp = TempIndex::new("shadow")?;
    tree_from_index(repo_root, &tmp.path, false).map_err(GitIndexError::into_string)
}

fn remove_index_lock_now(index_path: &Path) {
    let mut lock_name = index_path.as_os_str().to_owned();
    lock_name.push(".lock");
    let _ = std::fs::remove_file(PathBuf::from(lock_name));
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
        .is_some_and(|age| age > SHADOW_GIT_TIMEOUT * 2);
    if stale {
        let _ = std::fs::remove_file(&lock_path);
    }
}

/// Stages the worktree into `index_path` and writes its tree. Seeded from `HEAD`
/// on fresh builds so force-tracked `.gitignore`-matched files (`git add -f`) are
/// preserved; reused indexes preserve files tracked in the repository index (`CP-12`).
fn tree_from_index(
    repo_root: &Path,
    index_path: &Path,
    reused: bool,
) -> Result<String, GitIndexError> {
    if !reused {
        run_git_with_index(repo_root, index_path, &["read-tree", "--empty"])?;
        if run_git(repo_root, &["rev-parse", "--verify", "-q", "HEAD"]).is_ok() {
            let _ = run_git_with_index(repo_root, index_path, &["read-tree", "HEAD"]);
            let _ = run_git_with_index(
                repo_root,
                index_path,
                &["rm", "-r", "--cached", "-q", "--ignore-unmatch", "--", ".slim"],
            );
        }
    }
    let real_force_tracked: HashSet<Vec<u8>> = run_git(
        repo_root,
        &["ls-files", "-z", "--cached", "--ignored", "--exclude-standard"],
    )
    .map(|raw| {
        raw.split(|b| *b == 0)
            .filter(|p| !p.is_empty() && *p != b".slim" && !p.starts_with(b".slim/"))
            .map(|p| p.to_vec())
            .collect()
    })
    .unwrap_or_default();

    run_git_with_index(repo_root, index_path, ADD_ALL_EXCEPT_SLIM)?;
    if !real_force_tracked.is_empty() {
        let live_forced: Vec<String> = real_force_tracked
            .iter()
            .map(|p| String::from_utf8_lossy(p).into_owned())
            .filter(|rel| repo_root.join(rel).exists())
            .collect();
        for chunk in live_forced.chunks(200) {
            let mut args = vec!["--literal-pathspecs", "add", "-f", "--"];
            args.extend(chunk.iter().map(String::as_str));
            run_git_with_index(repo_root, index_path, &args)?;
        }
    }
    if reused {
        let ignored = run_git_with_index(
            repo_root,
            index_path,
            &["ls-files", "-z", "--cached", "--ignored", "--exclude-standard"],
        )?;
        let ignored: Vec<String> = ignored
            .split(|b| *b == 0)
            .filter(|path| !path.is_empty() && !real_force_tracked.contains(*path))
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
        return Err(GitIndexError::Failed(format!(
            "unexpected git write-tree output: {sha}"
        )));
    }
    Ok(sha)
}

/// The tree a capture from an empty index produces (the reference result the
/// persistent index must match).
#[cfg(test)]
pub(super) fn fresh_tree_for_tests(repo_root: &Path) -> Result<String, String> {
    let tmp = TempIndex::new("fresh-test")?;
    tree_from_index(repo_root, &tmp.path, false).map_err(GitIndexError::into_string)
}

#[derive(Clone)]
struct CachedShadowTree {
    fs_epoch: u64,
    any_fsevent_epoch: u64,
    git_dirty_epoch: u64,
    head_stamp: Option<(u64, u64, u32)>,
    index_stamp: Option<(u64, u64, u32)>,
    tree_sha: String,
}

static SHADOW_TREE_CACHE: std::sync::OnceLock<Mutex<HashMap<PathBuf, CachedShadowTree>>> =
    std::sync::OnceLock::new();

fn git_meta_stamp(path: &Path) -> Option<(u64, u64, u32)> {
    let meta = std::fs::metadata(path).ok()?;
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or((0, 0), |d| (d.as_secs(), d.subsec_nanos()));
    Some((meta.len(), modified.0, modified.1))
}

fn resolve_git_dir(repo_root: &Path) -> PathBuf {
    let dot_git = repo_root.join(".git");
    if dot_git.is_file() {
        if let Ok(raw) = std::fs::read_to_string(&dot_git) {
            if let Some(rest) = raw.lines().next().and_then(|l| l.strip_prefix("gitdir:")) {
                let p = Path::new(rest.trim());
                return if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    repo_root.join(p)
                };
            }
        }
    }
    dot_git
}

fn write_checkpoint_ref(
    repo_root: &Path,
    ref_name: &str,
    tree_sha: &str,
) -> Result<(), String> {
    // Wrap the tree in a parentless commit so `for-each-ref %(creatordate:unix)` has
    // a real timestamp and `git update-ref` handles loose, packed, and reftable backends (`CP-3`, `CP-8`).
    let out = shadow_git_cmd(repo_root)
        .args([
            "commit-tree",
            tree_sha,
            "-m",
            &format!("slim checkpoint {ref_name}"),
        ])
        .env("GIT_AUTHOR_NAME", "Slim")
        .env("GIT_AUTHOR_EMAIL", "slim@local")
        .env("GIT_COMMITTER_NAME", "Slim")
        .env("GIT_COMMITTER_EMAIL", "slim@local")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("git commit-tree failed: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!("git commit-tree exited with {}", out.status)
        } else {
            stderr
        });
    }
    let commit_sha = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    run_git(repo_root, &["update-ref", ref_name, &commit_sha]).map(|_| ())
}

pub(super) fn capture(
    repo_root: &Path,
    session_id: &str,
    first_seq: u64,
) -> Result<CheckpointPayload, String> {
    let daemon = crate::project_index::existing_for_workspace(repo_root)
        .filter(|d| d.watcher_active());
    let git_dir = resolve_git_dir(repo_root);
    let head_stamp = git_meta_stamp(&git_dir.join("HEAD"));
    let index_stamp = git_meta_stamp(&git_dir.join("index"));
    let cache = SHADOW_TREE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));

    let cached_tree = daemon.as_ref().and_then(|d| {
        let fs_epoch = d.fs_epoch();
        let any_fsevent_epoch = d.any_fsevent_epoch();
        let git_dirty_epoch = d.git_dirty_epoch();
        let guard = cache.lock().unwrap_or_else(|p| p.into_inner());
        guard.get(repo_root).and_then(|entry| {
            (entry.fs_epoch == fs_epoch
                && entry.any_fsevent_epoch == any_fsevent_epoch
                && entry.git_dirty_epoch == git_dirty_epoch
                && entry.head_stamp == head_stamp
                && entry.index_stamp == index_stamp)
                .then(|| entry.tree_sha.clone())
        })
    });

    let tree_sha = match cached_tree {
        Some(sha) => sha,
        None => {
            let pre_epochs = daemon
                .as_ref()
                .map(|d| (d.fs_epoch(), d.any_fsevent_epoch(), d.git_dirty_epoch()));
            let sha = write_transient_tree(repo_root)?;
            if let (Some(d), Some((fs_e, any_e, git_e))) = (&daemon, pre_epochs) {
                if d.fs_epoch() == fs_e
                    && d.any_fsevent_epoch() == any_e
                    && d.git_dirty_epoch() == git_e
                {
                    let mut guard = cache.lock().unwrap_or_else(|p| p.into_inner());
                    if guard.len() >= 32 {
                        guard.clear();
                    }
                    guard.insert(
                        repo_root.to_path_buf(),
                        CachedShadowTree {
                            fs_epoch: fs_e,
                            any_fsevent_epoch: any_e,
                            git_dirty_epoch: git_e,
                            head_stamp,
                            index_stamp,
                            tree_sha: sha.clone(),
                        },
                    );
                }
            }
            sha
        }
    };
    let ref_name = format!(
        "refs/slim/checkpoints/{}/{}",
        sanitize_ref_component(session_id),
        first_seq
    );
    write_checkpoint_ref(repo_root, &ref_name, &tree_sha)?;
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

fn invalidate_shadow_cache(repo_root: &Path) {
    if let Some(cache) = SHADOW_TREE_CACHE.get() {
        cache.lock().unwrap_or_else(|p| p.into_inner()).remove(repo_root);
    }
    if let Some(daemon) = crate::project_index::existing_for_workspace(repo_root) {
        daemon.invalidate_workspace();
    }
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
    write_checkpoint_ref(repo_root, &undo_ref, &undo_tree)?;
    let undo_checkpoint = TurnCheckpoint {
        version: CHECKPOINT_VERSION,
        first_seq: undo_seq,
        created_at_ms: now_ms(),
        cwd: repo_root.display().to_string(),
        payload: CheckpointPayload::GitShadow {
            repo_root: repo_root.display().to_string(),
            tree_sha: undo_tree.clone(),
            ref_name: undo_ref.clone(),
        },
    };

    let (restored_files, removed_files) = diff_trees(repo_root, &undo_tree, target_tree)?;
    for rel in &removed_files {
        if let Err(err) = remove_file_and_empty_parents(repo_root, rel) {
            invalidate_shadow_cache(repo_root);
            return Err(format!("{err} (pre-restore undo ref saved at {undo_ref})"));
        }
    }

    if !restored_files.is_empty() {
        let tmp = TempIndex::new("restore")?;
        run_git_with_index(repo_root, &tmp.path, &["read-tree", target_tree])
            .map_err(|e| format!("{} (pre-restore undo ref saved at {undo_ref})", e.into_string()))?;
        for chunk in restored_files.chunks(200) {
            let mut cmd = shadow_git_cmd(repo_root);
            cmd.args(["checkout-index", "-f", "--"])
                .args(chunk)
                .env("GIT_INDEX_FILE", &tmp.path)
                .stdin(Stdio::null());
            let out = cmd.output().map_err(|e| {
                invalidate_shadow_cache(repo_root);
                format!("git checkout-index failed: {e} (pre-restore undo ref saved at {undo_ref})")
            })?;
            if !out.status.success() {
                invalidate_shadow_cache(repo_root);
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                let msg = if stderr.is_empty() {
                    format!("git checkout-index exited with {}", out.status)
                } else {
                    stderr
                };
                return Err(format!("{msg} (pre-restore undo ref saved at {undo_ref})"));
            }
        }
    }

    invalidate_shadow_cache(repo_root);
    Ok(RestoreSummary {
        restored_files,
        removed_files,
        undo_checkpoint: Some(undo_checkpoint),
    })
}

pub(super) fn prune(repo_root: &Path, keep_latest: usize, max_age_days: u64) {
    let Ok(out) = run_git(
        repo_root,
        &[
            "for-each-ref",
            "--format=%(creatordate:unix)\t%(refname)",
            "refs/slim/checkpoints",
        ],
    ) else {
        return;
    };
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let max_age_secs = max_age_days.saturating_mul(86_400);
    let mut parsed: Vec<(u64, bool, u64, &str)> = std::str::from_utf8(&out)
        .unwrap_or("")
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() {
                return None;
            }
            let (ts_raw, refname) = line.split_once('\t').unwrap_or(("0", line));
            let ts = ts_raw.trim().parse::<u64>().unwrap_or(0);
            let tail = refname.rsplit('/').next().unwrap_or("");
            let is_undo = tail.starts_with("undo-");
            let seq = tail
                .strip_prefix("undo-")
                .unwrap_or(tail)
                .parse::<u64>()
                .unwrap_or(0);
            Some((ts, is_undo, seq, refname.trim()))
        })
        .collect();
    // Sort newest first by commit timestamp, then undo priority, then sequence (`CP-3`).
    parsed.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| b.3.cmp(&a.3))
    });

    let mut delete_script = String::new();
    for (idx, (ts, _, _, old_ref)) in parsed.into_iter().enumerate() {
        let too_old = max_age_days > 0 && ts > 0 && now_secs.saturating_sub(ts) > max_age_secs;
        if idx >= keep_latest || too_old {
            delete_script.push_str("delete ");
            delete_script.push_str(old_ref);
            delete_script.push('\n');
        }
    }
    if !delete_script.is_empty() {
        let _ = run_git_stdin(repo_root, &["update-ref", "--stdin"], delete_script.as_bytes());
    }
}
