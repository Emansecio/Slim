use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard};

use super::*;

pub(crate) static SLIM_HOME_LOCK: Mutex<()> = Mutex::new(());

fn lock_slim_home(path: &Path) -> MutexGuard<'static, ()> {
    let guard = SLIM_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("SLIM_HOME", path);
    guard
}

fn run_git_ok(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .expect("git invocation");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn git_shadow_capture_restore_and_undo_preserves_git_status_and_ignored_files() {
    let root = std::env::temp_dir().join(format!("slim-cp-git-{}", now_ms()));
    let slim_home = root.join(".slim-home");
    let repo = root.join("repo");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::create_dir_all(repo.join(".slim")).unwrap();

    run_git_ok(&repo, &["init"]);
    run_git_ok(&repo, &["config", "user.name", "Slim Test"]);
    run_git_ok(&repo, &["config", "user.email", "slim@example.com"]);
    std::fs::write(repo.join(".gitignore"), "ignored.log\n").unwrap();
    std::fs::write(repo.join("src/main.rs"), "fn main() { println!(\"v1\"); }\n").unwrap();
    std::fs::write(repo.join("src/keep.rs"), "pub fn keep() {}\n").unwrap();
    std::fs::write(repo.join("src/remove_me_later.rs"), "pub fn temp() {}\n").unwrap();
    run_git_ok(&repo, &["add", ".gitignore", "src"]);
    run_git_ok(&repo, &["commit", "-m", "initial"]);

    // Dirty tracked edit + ignored file + internal `.slim/session.jsonl`.
    std::fs::write(repo.join("src/main.rs"), "fn main() { println!(\"v2\"); }\n").unwrap();
    std::fs::write(repo.join("ignored.log"), "secret-ignored-data").unwrap();
    std::fs::write(repo.join(".slim/session.jsonl"), "keep-session-intact").unwrap();

    let _guard = lock_slim_home(&slim_home);
    let keep_mtime_before = std::fs::metadata(repo.join("src/keep.rs"))
        .unwrap()
        .modified()
        .unwrap();

    let cp = capture_turn_checkpoint(&repo, "tui-1", 10).expect("capture git shadow");
    assert!(matches!(cp.payload, CheckpointPayload::GitShadow { .. }));

    // Simulate an agent turn making destructive changes.
    std::fs::write(repo.join("src/main.rs"), "broken syntax").unwrap();
    std::fs::remove_file(repo.join("src/remove_me_later.rs")).unwrap();
    std::fs::create_dir_all(repo.join("src/nested")).unwrap();
    std::fs::write(repo.join("src/nested/new_untracked.rs"), "// extra").unwrap();
    std::fs::write(repo.join(".slim/session.jsonl"), "keep-session-updated").unwrap();

    // Preview must not touch disk.
    let preview = preview_restore(&repo, &cp).expect("preview");
    assert!(preview.restored_files.contains(&"src/main.rs".to_owned()));
    assert!(preview
        .restored_files
        .contains(&"src/remove_me_later.rs".to_owned()));
    assert!(preview
        .removed_files
        .contains(&"src/nested/new_untracked.rs".to_owned()));
    assert_eq!(std::fs::read_to_string(repo.join("src/main.rs")).unwrap(), "broken syntax");

    // Restore back to checkpoint.
    let summary = restore_turn_checkpoint(&repo, "tui-1", &cp).expect("restore");
    assert!(summary.undo_checkpoint.is_some());
    assert_eq!(
        std::fs::read_to_string(repo.join("src/main.rs")).unwrap(),
        "fn main() { println!(\"v2\"); }\n"
    );
    assert_eq!(
        std::fs::read_to_string(repo.join("src/remove_me_later.rs")).unwrap(),
        "pub fn temp() {}\n"
    );
    assert!(!repo.join("src/nested/new_untracked.rs").exists());
    assert!(!repo.join("src/nested").exists());
    assert_eq!(
        std::fs::read_to_string(repo.join("ignored.log")).unwrap(),
        "secret-ignored-data"
    );
    assert_eq!(
        std::fs::read_to_string(repo.join(".slim/session.jsonl")).unwrap(),
        "keep-session-updated"
    );
    assert_eq!(
        std::fs::metadata(repo.join("src/keep.rs"))
            .unwrap()
            .modified()
            .unwrap(),
        keep_mtime_before,
        "untouched file mtime must be preserved"
    );

    // Git stash list must remain empty; HEAD untouched.
    let stash = Command::new("git")
        .args(["stash", "list"])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(stash.stdout.is_empty());

    // Undo rewind brings back post-turn state!
    let undo_cp = summary.undo_checkpoint.unwrap();
    let _ = restore_turn_checkpoint(&repo, "tui-1", &undo_cp).expect("undo");
    assert_eq!(
        std::fs::read_to_string(repo.join("src/main.rs")).unwrap(),
        "broken syntax"
    );
    assert!(!repo.join("src/remove_me_later.rs").exists());
    assert!(repo.join("src/nested/new_untracked.rs").exists());

    std::env::remove_var("SLIM_HOME");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn file_backup_capture_restore_and_undo_works_outside_git() {
    let root = std::env::temp_dir().join(format!("slim-cp-nogit-{}", now_ms()));
    let slim_home = root.join(".slim-home");
    let work = root.join("workspace");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(work.join("sub")).unwrap();
    std::fs::write(work.join("sub/a.txt"), "hello-v1").unwrap();
    std::fs::write(work.join("b.txt"), "stay").unwrap();

    let _guard = lock_slim_home(&slim_home);
    let cp = capture_turn_checkpoint(&work, "sess-ng", 3).expect("capture non-git");
    assert!(matches!(cp.payload, CheckpointPayload::FileBackup { .. }));

    std::fs::write(work.join("sub/a.txt"), "mutated-v2").unwrap();
    std::fs::write(work.join("added.txt"), "created").unwrap();
    std::fs::remove_file(work.join("b.txt")).unwrap();

    let summary = restore_turn_checkpoint(&work, "sess-ng", &cp).expect("restore non-git");
    assert_eq!(std::fs::read_to_string(work.join("sub/a.txt")).unwrap(), "hello-v1");
    assert_eq!(std::fs::read_to_string(work.join("b.txt")).unwrap(), "stay");
    assert!(!work.join("added.txt").exists());

    let undo = summary.undo_checkpoint.unwrap();
    let _ = restore_turn_checkpoint(&work, "sess-ng", &undo).expect("undo non-git");
    assert_eq!(std::fs::read_to_string(work.join("sub/a.txt")).unwrap(), "mutated-v2");
    assert!(work.join("added.txt").exists());
    assert!(!work.join("b.txt").exists());

    std::env::remove_var("SLIM_HOME");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn subdir_inside_parent_git_repo_uses_scoped_file_backup_not_parent_git_shadow() {
    let root = std::env::temp_dir().join(format!("slim-cp-subdir-{}", now_ms()));
    let slim_home = root.join(".slim-home");
    let parent_repo = root.join("documents");
    let project_dir = parent_repo.join("desconto-pro");
    let sibling_dir = parent_repo.join("unrelated-sibling");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&project_dir).unwrap();
    std::fs::create_dir_all(&sibling_dir).unwrap();

    run_git_ok(&parent_repo, &["init"]);
    run_git_ok(&parent_repo, &["config", "user.name", "Slim Test"]);
    run_git_ok(&parent_repo, &["config", "user.email", "slim@example.com"]);
    std::fs::write(parent_repo.join("root.txt"), "root").unwrap();
    run_git_ok(&parent_repo, &["add", "root.txt"]);
    run_git_ok(&parent_repo, &["commit", "-m", "initial"]);

    std::fs::write(project_dir.join("app.txt"), "project-v1").unwrap();
    std::fs::write(sibling_dir.join("huge.bin"), "sibling-untouched").unwrap();

    let _guard = lock_slim_home(&slim_home);
    let cp = capture_turn_checkpoint(&project_dir, "sess-sub", 1).expect("capture subdir");
    assert!(
        matches!(cp.payload, CheckpointPayload::FileBackup { .. }),
        "child folder inside ancestor git repo must not hijack parent repo via git_shadow"
    );

    // Parent repo must have no refs/slim/checkpoints created.
    let refs = Command::new("git")
        .args(["for-each-ref", "refs/slim/checkpoints"])
        .current_dir(&parent_repo)
        .output()
        .unwrap();
    assert!(refs.stdout.is_empty());

    // Restore only touches files inside `project_dir`, never `sibling_dir`.
    std::fs::write(project_dir.join("app.txt"), "project-v2").unwrap();
    std::fs::write(sibling_dir.join("huge.bin"), "sibling-modified").unwrap();
    let _ = restore_turn_checkpoint(&project_dir, "sess-sub", &cp).expect("restore subdir");
    assert_eq!(std::fs::read_to_string(project_dir.join("app.txt")).unwrap(), "project-v1");
    assert_eq!(std::fs::read_to_string(sibling_dir.join("huge.bin")).unwrap(), "sibling-modified");

    std::env::remove_var("SLIM_HOME");
    let _ = std::fs::remove_dir_all(&root);
}

fn manifest_hashes(cp: &TurnCheckpoint) -> serde_json::Map<String, serde_json::Value> {
    let CheckpointPayload::FileBackup { backup_dir, .. } = &cp.payload else {
        panic!("expected a file backup checkpoint");
    };
    let raw = std::fs::read(Path::new(backup_dir).join("manifest.json")).unwrap();
    let manifest: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    manifest["files"].as_object().cloned().unwrap()
}

fn tree_of(cp: &TurnCheckpoint) -> String {
    match &cp.payload {
        CheckpointPayload::GitShadow { tree_sha, .. } => tree_sha.clone(),
        other => panic!("expected a git shadow checkpoint, got {other:?}"),
    }
}

#[test]
fn persistent_shadow_index_matches_a_fresh_capture_across_turns() {
    let root = std::env::temp_dir().join(format!("slim-cp-persist-{}", now_ms()));
    let slim_home = root.join(".slim-home");
    let repo = root.join("repo");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::create_dir_all(repo.join(".slim")).unwrap();
    run_git_ok(&repo, &["init"]);
    std::fs::write(repo.join("src/a.rs"), "a1").unwrap();
    std::fs::write(repo.join("src/b.rs"), "b1").unwrap();
    std::fs::write(repo.join("notes [draft].txt"), "glob-like name").unwrap();
    std::fs::write(repo.join(".slim/session.jsonl"), "journal").unwrap();
    let _guard = lock_slim_home(&slim_home);
    let repo = std::fs::canonicalize(&repo).unwrap();

    let first = capture_turn_checkpoint(&repo, "persist", 1).expect("first capture");
    assert_eq!(tree_of(&first), git_shadow::fresh_tree_for_tests(&repo).unwrap());
    let index = slim_home
        .join("checkpoints")
        .join(project_hash(&repo))
        .join("shadow.index");
    assert!(index.is_file(), "the shadow index persists between captures");

    // A turn edits, deletes and creates files; another file becomes ignored
    // after the index already holds it.
    std::fs::write(repo.join("src/a.rs"), "a2 changed").unwrap();
    std::fs::remove_file(repo.join("src/b.rs")).unwrap();
    std::fs::write(repo.join("src/c.rs"), "c1").unwrap();
    std::fs::write(repo.join(".gitignore"), "notes*\n").unwrap();
    std::fs::write(repo.join(".slim/session.jsonl"), "journal grew").unwrap();

    let second = capture_turn_checkpoint(&repo, "persist", 2).expect("second capture");
    assert_eq!(tree_of(&second), git_shadow::fresh_tree_for_tests(&repo).unwrap());
    let listed = Command::new("git")
        .args(["ls-tree", "-r", "--name-only", &tree_of(&second)])
        .current_dir(&repo)
        .output()
        .unwrap();
    let names = String::from_utf8_lossy(&listed.stdout).into_owned();
    assert!(names.contains("src/a.rs") && names.contains("src/c.rs"));
    assert!(!names.contains("src/b.rs"));
    assert!(!names.contains("notes"), "a newly ignored file leaves the tree: {names}");
    assert!(!names.contains(".slim"), "Slim's journals are never captured: {names}");

    // A corrupt persistent index falls back to a full rebuild, not a wrong tree.
    std::fs::write(&index, b"not an index").unwrap();
    let third = capture_turn_checkpoint(&repo, "persist", 3).expect("capture after corruption");
    assert_eq!(tree_of(&third), tree_of(&second));

    // Restoring the first checkpoint brings its files back.
    restore_turn_checkpoint(&repo, "persist", &first).expect("restore");
    assert_eq!(std::fs::read_to_string(repo.join("src/a.rs")).unwrap(), "a1");
    assert_eq!(std::fs::read_to_string(repo.join("src/b.rs")).unwrap(), "b1");
    assert!(!repo.join("src/c.rs").exists());

    std::env::remove_var("SLIM_HOME");
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn file_backup_reuses_unchanged_hashes_and_rehashes_changed_files() {
    use std::os::unix::fs::PermissionsExt as _;

    let root = std::env::temp_dir().join(format!("slim-cp-reuse-{}", now_ms()));
    let slim_home = root.join(".slim-home");
    let work = root.join("workspace");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&work).unwrap();
    let old = SystemTime::now() - std::time::Duration::from_secs(3600);
    for (name, body) in [("same.txt", "unchanged"), ("edit.txt", "before")] {
        let path = work.join(name);
        std::fs::write(&path, body).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old)
            .unwrap();
    }
    let _guard = lock_slim_home(&slim_home);

    let first = capture_turn_checkpoint(&work, "reuse", 1).expect("first capture");
    let first_files = manifest_hashes(&first);

    // An unreadable file can only stay in the manifest through the reused
    // hash: same size and mtime as in the previous capture.
    let same = work.join("same.txt");
    std::fs::set_permissions(&same, std::fs::Permissions::from_mode(0o000)).unwrap();
    std::fs::write(work.join("edit.txt"), "after, longer").unwrap();

    let second = capture_turn_checkpoint(&work, "reuse", 2).expect("second capture");
    std::fs::set_permissions(&same, std::fs::Permissions::from_mode(0o644)).unwrap();
    let second_files = manifest_hashes(&second);
    assert_eq!(second_files["same.txt"], first_files["same.txt"]);
    assert_ne!(second_files["edit.txt"], first_files["edit.txt"]);

    restore_turn_checkpoint(&work, "reuse", &first).expect("restore");
    assert_eq!(std::fs::read_to_string(work.join("edit.txt")).unwrap(), "before");
    assert_eq!(std::fs::read_to_string(&same).unwrap(), "unchanged");

    std::env::remove_var("SLIM_HOME");
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn file_backup_preserves_skipped_oversized_mode_and_collects_blobs_and_blocks_symlinks() {
    use std::os::unix::fs::PermissionsExt as _;

    let root = std::env::temp_dir().join(format!("slim-cp-sec-{}", now_ms()));
    let slim_home = root.join(".slim-home");
    let work = root.join("workspace");
    let outside = root.join("outside");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&outside).unwrap();

    // Oversized > 4 MiB file must survive restore even if truncated afterwards (`CP-1`).
    std::fs::write(work.join("big.bin"), vec![b'x'; 5 * 1024 * 1024]).unwrap();
    let script = work.join("run.sh");
    std::fs::write(&script, "#!/bin/sh\necho ok\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let target_secret = outside.join("secret.txt");
    std::fs::write(&target_secret, "do-not-touch").unwrap();

    let _guard = lock_slim_home(&slim_home);
    let cp1 = capture_turn_checkpoint(&work, "sec", 1).expect("cp1");

    // Mutate workspace: truncate `big.bin` below 4 MiB + chmod run.sh.
    std::fs::write(work.join("big.bin"), b"shrunk").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o644)).unwrap();
    std::fs::write(work.join("ephemeral.txt"), "gone").unwrap();
    let cp2 = capture_turn_checkpoint(&work, "sec", 2).expect("cp2");

    let summary = restore_turn_checkpoint(&work, "sec", &cp1).expect("restore cp1");
    assert!(work.join("big.bin").is_file(), "skipped oversized file must not be deleted");
    assert!(!summary.removed_files.iter().any(|p| p == "big.bin"));
    let restored_mode = std::fs::metadata(&script).unwrap().permissions().mode() & 0o777;
    assert_eq!(restored_mode, 0o755, "POSIX executable mode must be restored");

    // Prune down to 1 latest snapshot and confirm unreferenced blobs are collected (`CP-10`).
    let proj_blobs = slim_home
        .join("checkpoints")
        .join(project_hash(&std::fs::canonicalize(&work).unwrap()))
        .join("blobs");
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(work.join("fresh.txt"), "only-latest").unwrap();
    let _cp3 = capture_turn_checkpoint(&work, "sec", 3).expect("cp3");
    let blobs_before = std::fs::read_dir(&proj_blobs).unwrap().count();
    let _ = cp2;
    prune_old_checkpoints(&work, 1, 30);
    let blobs_after = std::fs::read_dir(&proj_blobs).unwrap().count();
    assert!(blobs_after < blobs_before, "prune must GC orphaned blobs");

    // Symlink parent traversal must be rejected (`CP-2`).
    std::os::unix::fs::symlink(&outside, work.join("sub")).unwrap();
    let err = remove_file_and_empty_parents(&work, "sub/secret.txt").unwrap_err();
    assert!(err.contains("symlink"));
    assert_eq!(std::fs::read_to_string(&target_secret).unwrap(), "do-not-touch");

    std::env::remove_var("SLIM_HOME");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn git_shadow_commits_refs_preserves_force_tracked_ignored_and_prunes_by_time() {
    let root = std::env::temp_dir().join(format!("slim-cp-gitsec-{}", now_ms()));
    let slim_home = root.join(".slim-home");
    let repo = root.join("repo");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&repo).unwrap();

    run_git_ok(&repo, &["init"]);
    run_git_ok(&repo, &["config", "user.name", "Slim Test"]);
    run_git_ok(&repo, &["config", "user.email", "slim@example.com"]);
    std::fs::write(repo.join(".gitignore"), "*.secret\n").unwrap();
    std::fs::write(repo.join("tracked.secret"), "keep-me").unwrap();
    std::fs::write(repo.join("app.rs"), "fn a() {}\n").unwrap();
    run_git_ok(&repo, &["add", ".gitignore", "app.rs"]);
    run_git_ok(&repo, &["add", "-f", "tracked.secret"]);
    run_git_ok(&repo, &["commit", "-m", "init"]);

    let _guard = lock_slim_home(&slim_home);
    let cp1 = capture_turn_checkpoint(&repo, "gsec", 9).expect("cp9");
    std::fs::write(repo.join("app.rs"), "fn b() {}\n").unwrap();
    let cp2 = capture_turn_checkpoint(&repo, "gsec", 10).expect("cp10");

    // Checkpoint ref must be a commit object (`CP-3`, `CP-8`) and keep force-tracked ignored file (`CP-12`).
    let CheckpointPayload::GitShadow { ref_name, tree_sha, .. } = &cp2.payload else {
        panic!("expected git shadow");
    };
    let obj_type = Command::new("git")
        .args(["cat-file", "-t", ref_name])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&obj_type.stdout).trim(), "commit");
    let listed = Command::new("git")
        .args(["ls-tree", "-r", "--name-only", tree_sha])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&listed.stdout).contains("tracked.secret"));

    // Prune keeping 1 latest: seq 10 must survive while seq 9 is pruned (lexicographic `"9" > "10"` bug fixed).
    let _ = cp1;
    prune_old_checkpoints(&repo, 1, 30);
    let remaining = Command::new("git")
        .args(["for-each-ref", "--format=%(refname)", "refs/slim/checkpoints"])
        .current_dir(&repo)
        .output()
        .unwrap();
    let rem_str = String::from_utf8_lossy(&remaining.stdout).into_owned();
    assert!(rem_str.contains("refs/slim/checkpoints/gsec/10"), "latest 10 lost: {rem_str}");
    assert!(!rem_str.contains("refs/slim/checkpoints/gsec/9"), "older 9 kept: {rem_str}");

    std::env::remove_var("SLIM_HOME");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn file_backup_restores_same_dir_rename_replace_recreating_parent_dir() {
    let root = std::env::temp_dir().join(format!("slim-cp-rename-dir-{}", now_ms()));
    let slim_home = root.join(".slim-home");
    let work = root.join("workspace");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(work.join("sub")).unwrap();
    std::fs::write(work.join("sub/old.txt"), "old-v1").unwrap();

    let _guard = lock_slim_home(&slim_home);
    let cp = capture_turn_checkpoint(&work, "rename-dir", 1).expect("capture");

    // Same-dir rename/replace removes `sub/old.txt` and leaves only `sub/new.txt`.
    std::fs::remove_file(work.join("sub/old.txt")).unwrap();
    std::fs::write(work.join("sub/new.txt"), "new-v2").unwrap();

    let summary = restore_turn_checkpoint(&work, "rename-dir", &cp).expect("restore");
    assert!(work.join("sub").is_dir());
    assert_eq!(std::fs::read_to_string(work.join("sub/old.txt")).unwrap(), "old-v1");
    assert!(!work.join("sub/new.txt").exists());

    let undo = summary.undo_checkpoint.expect("undo checkpoint");
    restore_turn_checkpoint(&work, "rename-dir", &undo).expect("undo");
    assert_eq!(std::fs::read_to_string(work.join("sub/new.txt")).unwrap(), "new-v2");
    assert!(!work.join("sub/old.txt").exists());

    std::env::remove_var("SLIM_HOME");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn file_backup_restores_file_dir_swaps_in_both_directions() {
    let root = std::env::temp_dir().join(format!("slim-cp-swap-{}", now_ms()));
    let slim_home = root.join(".slim-home");
    let work = root.join("workspace");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(work.join("foo"), "as-file").unwrap();

    let _guard = lock_slim_home(&slim_home);
    let cp_file = capture_turn_checkpoint(&work, "swap", 1).expect("capture file");

    // Replace file `foo` with directory `foo/bar.txt`.
    std::fs::remove_file(work.join("foo")).unwrap();
    std::fs::create_dir_all(work.join("foo")).unwrap();
    std::fs::write(work.join("foo/bar.txt"), "as-dir-child").unwrap();
    let cp_dir = capture_turn_checkpoint(&work, "swap", 2).expect("capture dir");

    // Dir -> File swap.
    restore_turn_checkpoint(&work, "swap", &cp_file).expect("restore file over dir");
    assert!(work.join("foo").is_file());
    assert_eq!(std::fs::read_to_string(work.join("foo")).unwrap(), "as-file");
    assert!(!work.join("foo/bar.txt").exists());

    // File -> Dir swap.
    restore_turn_checkpoint(&work, "swap", &cp_dir).expect("restore dir over file");
    assert!(work.join("foo").is_dir());
    assert_eq!(
        std::fs::read_to_string(work.join("foo/bar.txt")).unwrap(),
        "as-dir-child"
    );

    std::env::remove_var("SLIM_HOME");
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn file_backup_restore_turn_checkpoint_rejects_symlink_parent_and_guards_leaf_symlink() {
    let root = std::env::temp_dir().join(format!("slim-cp-sym-restore-{}", now_ms()));
    let slim_home = root.join(".slim-home");
    let work = root.join("workspace");
    let outside = root.join("outside");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(work.join("sub")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(work.join("sub/file.txt"), "sub-v1").unwrap();
    std::fs::write(work.join("leaf.txt"), "leaf-v1").unwrap();
    std::fs::write(outside.join("file.txt"), "outside-keep").unwrap();
    std::fs::write(outside.join("secret.txt"), "do-not-touch").unwrap();

    let _guard = lock_slim_home(&slim_home);
    let cp = capture_turn_checkpoint(&work, "sym", 1).expect("capture");

    // Replace `sub` with a symlink pointing outside the workspace.
    std::fs::remove_dir_all(work.join("sub")).unwrap();
    std::os::unix::fs::symlink(&outside, work.join("sub")).unwrap();
    let err = restore_turn_checkpoint(&work, "sym", &cp).unwrap_err();
    assert!(err.contains("symlink"), "unexpected error: {err}");
    assert_eq!(
        std::fs::read_to_string(outside.join("file.txt")).unwrap(),
        "outside-keep"
    );

    // Restore real `sub` directory, and replace `leaf.txt` with a symlink to `outside/secret.txt`.
    std::fs::remove_file(work.join("sub")).unwrap();
    std::fs::create_dir_all(work.join("sub")).unwrap();
    std::fs::write(work.join("sub/file.txt"), "sub-v1").unwrap();
    std::fs::remove_file(work.join("leaf.txt")).unwrap();
    std::os::unix::fs::symlink(outside.join("secret.txt"), work.join("leaf.txt")).unwrap();

    restore_turn_checkpoint(&work, "sym", &cp).expect("leaf symlink replaced atomically");
    assert!(
        !std::fs::symlink_metadata(work.join("leaf.txt"))
            .unwrap()
            .file_type()
            .is_symlink(),
        "leaf symlink must be replaced with a regular file"
    );
    assert_eq!(std::fs::read_to_string(work.join("leaf.txt")).unwrap(), "leaf-v1");
    assert_eq!(
        std::fs::read_to_string(outside.join("secret.txt")).unwrap(),
        "do-not-touch"
    );

    std::env::remove_var("SLIM_HOME");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn file_backup_corrupt_or_missing_blob_fails_before_deleting_removed_files() {
    let root = std::env::temp_dir().join(format!("slim-cp-blob-err-{}", now_ms()));
    let slim_home = root.join(".slim-home");
    let work = root.join("workspace");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(work.join("keep.txt"), "v1").unwrap();

    let _guard = lock_slim_home(&slim_home);
    let cp = capture_turn_checkpoint(&work, "blob-err", 1).expect("capture");
    let files = manifest_hashes(&cp);
    let sha = files["keep.txt"]["sha256"].as_str().unwrap().to_owned();
    let canon_work = std::fs::canonicalize(&work).unwrap();
    let blob_path = slim_home
        .join("checkpoints")
        .join(project_hash(&canon_work))
        .join("blobs")
        .join(&sha);

    std::fs::write(work.join("keep.txt"), "v2").unwrap();
    std::fs::write(work.join("added.txt"), "must-survive").unwrap();

    // Missing blob must fail in pre-validation before deleting `added.txt`.
    std::fs::remove_file(&blob_path).unwrap();
    let missing_err = restore_turn_checkpoint(&work, "blob-err", &cp).unwrap_err();
    assert!(missing_err.contains("missing checkpoint blob"), "{missing_err}");
    assert_eq!(
        std::fs::read_to_string(work.join("added.txt")).unwrap(),
        "must-survive"
    );
    assert_eq!(std::fs::read_to_string(work.join("keep.txt")).unwrap(), "v2");

    // Corrupt blob must also fail before deleting `added.txt`.
    std::fs::write(&blob_path, b"corrupt-bytes").unwrap();
    let corrupt_err = restore_turn_checkpoint(&work, "blob-err", &cp).unwrap_err();
    assert!(corrupt_err.contains("corrupt checkpoint blob"), "{corrupt_err}");
    assert_eq!(
        std::fs::read_to_string(work.join("added.txt")).unwrap(),
        "must-survive"
    );
    assert_eq!(std::fs::read_to_string(work.join("keep.txt")).unwrap(), "v2");

    std::env::remove_var("SLIM_HOME");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn git_shadow_prune_respects_max_age_undo_priority_and_suppresses_hooks() {
    let root = std::env::temp_dir().join(format!("slim-cp-gitprune-{}", now_ms()));
    let slim_home = root.join(".slim-home");
    let repo = root.join("repo");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&repo).unwrap();

    run_git_ok(&repo, &["init"]);
    run_git_ok(&repo, &["config", "user.name", "Slim Test"]);
    run_git_ok(&repo, &["config", "user.email", "slim@example.com"]);
    std::fs::write(repo.join("app.rs"), "fn v1() {}\n").unwrap();
    run_git_ok(&repo, &["add", "app.rs"]);
    run_git_ok(&repo, &["commit", "-m", "init"]);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let hooks_dir = repo.join(".git/hooks");
        std::fs::create_dir_all(&hooks_dir).unwrap();
        let marker = hooks_dir.join("hook-ran");
        for hook_name in ["pre-commit", "post-checkout", "reference-transaction"] {
            let hook_path = hooks_dir.join(hook_name);
            let script = format!("#!/bin/sh\ntouch \"{}\"\nexit 1\n", marker.display());
            std::fs::write(&hook_path, script).unwrap();
            std::fs::set_permissions(&hook_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    let _guard = lock_slim_home(&slim_home);
    let cp1 = capture_turn_checkpoint(&repo, "age", 1).expect("cp1");
    let CheckpointPayload::GitShadow { tree_sha, .. } = &cp1.payload else {
        panic!("expected git shadow");
    };
    std::fs::write(repo.join("app.rs"), "fn v2() {}\n").unwrap();
    let summary = restore_turn_checkpoint(&repo, "age", &cp1).expect("restore suppresses hooks");
    assert!(summary.undo_checkpoint.is_some());

    // Add a ref dated well in the past (2020) and prune with keep_latest=100, max_age_days=7.
    let old_commit_out = Command::new("git")
        .args(["commit-tree", tree_sha, "-m", "old"])
        .current_dir(&repo)
        .env("GIT_AUTHOR_NAME", "Slim")
        .env("GIT_AUTHOR_EMAIL", "slim@local")
        .env("GIT_COMMITTER_NAME", "Slim")
        .env("GIT_COMMITTER_EMAIL", "slim@local")
        .env("GIT_COMMITTER_DATE", "2020-01-01T00:00:00Z")
        .output()
        .unwrap();
    assert!(old_commit_out.status.success());
    let old_commit = String::from_utf8_lossy(&old_commit_out.stdout).trim().to_owned();
    run_git_ok(
        &repo,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "update-ref",
            "refs/slim/checkpoints/age/old-0",
            &old_commit,
        ],
    );

    prune_old_checkpoints(&repo, 100, 7);
    let refs_after_age = Command::new("git")
        .args(["for-each-ref", "--format=%(refname)", "refs/slim/checkpoints"])
        .current_dir(&repo)
        .output()
        .unwrap();
    let refs_str = String::from_utf8_lossy(&refs_after_age.stdout);
    assert!(!refs_str.contains("refs/slim/checkpoints/age/old-0"), "{refs_str}");
    assert!(refs_str.contains("refs/slim/checkpoints/age/1"), "{refs_str}");

    // At identical timestamp + sequence, `undo-50` takes priority over `50` when keeping 1.
    let same_date = "2099-01-01T00:00:00Z";
    let tie_commit_out = Command::new("git")
        .args(["commit-tree", tree_sha, "-m", "tie"])
        .current_dir(&repo)
        .env("GIT_AUTHOR_NAME", "Slim")
        .env("GIT_AUTHOR_EMAIL", "slim@local")
        .env("GIT_COMMITTER_NAME", "Slim")
        .env("GIT_COMMITTER_EMAIL", "slim@local")
        .env("GIT_COMMITTER_DATE", same_date)
        .output()
        .unwrap();
    assert!(tie_commit_out.status.success());
    let tie_commit = String::from_utf8_lossy(&tie_commit_out.stdout).trim().to_owned();
    run_git_ok(
        &repo,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "update-ref",
            "refs/slim/checkpoints/tie/50",
            &tie_commit,
        ],
    );
    run_git_ok(
        &repo,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "update-ref",
            "refs/slim/checkpoints/tie/undo-50",
            &tie_commit,
        ],
    );
    prune_old_checkpoints(&repo, 1, 0);
    let refs_after_tie = Command::new("git")
        .args(["for-each-ref", "--format=%(refname)", "refs/slim/checkpoints"])
        .current_dir(&repo)
        .output()
        .unwrap();
    let tie_str = String::from_utf8_lossy(&refs_after_tie.stdout);
    assert!(
        tie_str.contains("refs/slim/checkpoints/tie/undo-50"),
        "undo-50 should win tie-breaker: {tie_str}"
    );
    assert!(
        !tie_str.contains("refs/slim/checkpoints/tie/50"),
        "non-undo 50 should be pruned: {tie_str}"
    );

    #[cfg(unix)]
    assert!(
        !repo.join(".git/hooks/hook-ran").exists(),
        "shadow git must suppress repo hooks"
    );

    std::env::remove_var("SLIM_HOME");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn is_unsafe_file_backup_root_rejects_root_and_home_and_allows_project() {
    assert!(is_unsafe_file_backup_root(Path::new("/")));
    #[cfg(unix)]
    {
        assert!(is_unsafe_file_backup_root(Path::new("/Users")));
        assert!(is_unsafe_file_backup_root(Path::new("/home")));
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        let canonical_home = std::fs::canonicalize(&home).unwrap_or_else(|_| PathBuf::from(home));
        assert!(is_unsafe_file_backup_root(&canonical_home));
        assert!(!is_unsafe_file_backup_root(&canonical_home.join("some-slim-project-subdir")));
    }
}
