//! Workspace-digest-keyed Build/Test Validation Receipt Cache (L3/L4).
//!
//! When an allowlisted read-only validation command (`cargo check/test/clippy`,
//! `pytest`, `vitest run`, `jest`, `tsc --noEmit`, `eslint`, `ruff check`,
//! `mypy`, `go test/vet`, etc.) exits cleanly (`exit 0`), we store its redacted
//! receipt in [`crate::cache_db::CacheDb`] keyed by:
//! `(canonical_cwd, normalized_cmd, workspace_tree_digest, env_digest)`.
//!
//! If another agent (e.g. Swarm `@verifier` after `@dev`) runs the exact same
//! validation while `workspace_tree_digest` is unchanged (checked in O(1) via
//! [`crate::project_index::ProjectIndexDaemon`]), the verified receipt returns
//! in 0 ms while preserving `"exit 0"` verbatim on line 1 (required by
//! `CausalGovernor::validation_green`).
//!
//! Bypass: pass `no_cache: true` to the `shell` tool or set
//! `SLIM_VALIDATION_CACHE=0`.

use std::path::Path;
use std::sync::Arc;

use sha2::{Digest, Sha256};

use crate::cache_db::{self, CacheDb, DEFAULT_VALIDATION_TTL_SECS};

const RELEVANT_ENV_VARS: &[&str] = &[
    "RUSTFLAGS",
    "RUSTDOCFLAGS",
    "RUSTUP_TOOLCHAIN",
    "CARGO_TARGET_DIR",
    "CARGO_BUILD_TARGET",
    "CARGO_PROFILE",
    "NODE_ENV",
    "PYTEST_ADDOPTS",
    "PYTHONPATH",
    "VIRTUAL_ENV",
    "GOPATH",
    "GOROOT",
    "GOOS",
    "GOARCH",
    "CI",
    "TARGET",
];

const SHELL_METACHARS: &[char] = &[';', '|', '&', '>', '<', '`', '$', '\n', '\r'];

const DISALLOWED_FLAGS: &[&str] = &[
    "--fix",
    "--fix-only",
    "--write",
    "-u",
    "--update",
    "--update-snapshots",
    "--updateSnapshot",
    "--overwrite",
    "--output-file",
    "-o",
    "--help",
    "-h",
    "--version",
    "-V",
    "--watch",
    "-w",
];

struct NormalizedValidation {
    display: String,
    key: String,
}

pub(crate) fn validation_cache_enabled() -> bool {
    !std::env::var("SLIM_VALIDATION_CACHE")
        .ok()
        .is_some_and(|v| matches!(v.trim(), "0" | "false" | "FALSE" | "off" | "OFF"))
}

/// Returns a canonical normalized command string if `(command, args)` is an
/// allowlisted, side-effect-free validation command eligible for receipt caching.
#[cfg(test)]
pub(crate) fn normalized_cacheable_validation(
    command: &str,
    args: Option<&[String]>,
) -> Option<String> {
    normalize_validation(command, args).map(|v| v.key)
}

fn has_script_quoting_or_glob(command: &str) -> bool {
    command
        .bytes()
        .any(|b| matches!(b, b'\'' | b'"' | b'\\' | b'*' | b'?' | b'[' | b']' | b'~'))
}

fn normalize_validation(command: &str, args: Option<&[String]>) -> Option<NormalizedValidation> {
    let (mode_tag, tokens): (&str, Vec<&str>) = match args {
        Some(list) => {
            let mut v = Vec::with_capacity(1 + list.len());
            v.push(command);
            for a in list {
                v.push(a.as_str());
            }
            ("", v)
        }
        None => {
            let tag = if has_script_quoting_or_glob(command) {
                "script"
            } else {
                ""
            };
            (tag, split_command_tokens(command)?)
        }
    };
    normalized_cacheable_validation_tokens(mode_tag, tokens)
}

/// Allocation-free variant for callers that already borrow `args` as `&str` slices.
pub(crate) fn normalized_cacheable_validation_strs(
    command: &str,
    args: Option<&[&str]>,
) -> Option<String> {
    let (mode_tag, tokens): (&str, Vec<&str>) = match args {
        Some(list) => {
            let mut v = Vec::with_capacity(1 + list.len());
            v.push(command);
            v.extend_from_slice(list);
            ("", v)
        }
        None => {
            let tag = if has_script_quoting_or_glob(command) {
                "script"
            } else {
                ""
            };
            (tag, split_command_tokens(command)?)
        }
    };
    normalized_cacheable_validation_tokens(mode_tag, tokens).map(|v| v.key)
}

fn split_command_tokens(command: &str) -> Option<Vec<&str>> {
    if command.chars().any(|c| SHELL_METACHARS.contains(&c)) {
        return None;
    }
    Some(command.split_whitespace().collect())
}

fn normalized_cacheable_validation_tokens(
    mode_tag: &str,
    tokens: Vec<&str>,
) -> Option<NormalizedValidation> {
    if tokens.is_empty() {
        return None;
    }

    let mut idx = 0usize;
    if tokens.first() == Some(&"env") {
        idx = 1;
        while idx < tokens.len() {
            if tokens[idx] == "-u" {
                idx = idx.saturating_add(2);
            } else if tokens[idx].starts_with("--unset=") {
                idx = idx.saturating_add(1);
            } else {
                break;
            }
        }
    }

    let cmd_tokens = tokens.get(idx..)?;
    if cmd_tokens.iter().any(|tok| {
        let unquoted = tok
            .strip_prefix('\'')
            .and_then(|t| t.strip_suffix('\''))
            .or_else(|| tok.strip_prefix('"').and_then(|t| t.strip_suffix('"')))
            .unwrap_or(tok);
        DISALLOWED_FLAGS.contains(&unquoted)
            || unquoted.starts_with("--fix=")
            || unquoted.starts_with("--output-file=")
            || unquoted.starts_with("--updateSnapshot=")
            || unquoted.starts_with("--update-snapshots=")
    }) {
        return None;
    }

    let bin = *tokens.get(idx)?;
    let rest = &tokens[idx + 1..];
    let allowed = match bin {
        "cargo" | "cargo.exe" => match rest.first().copied() {
            Some("test" | "check" | "clippy") => true,
            Some("fmt") => rest[1..].contains(&"--check"),
            _ => false,
        },
        "pytest" | "py.test" | "mypy" => true,
        "ruff" => matches!(rest.first().copied(), Some("check")),
        "vitest" => matches!(rest.first().copied(), Some("run")),
        "jest" => !rest.contains(&"--watchAll"),
        "tsc" => rest.contains(&"--noEmit"),
        "eslint" => true,
        "go" => matches!(rest.first().copied(), Some("test" | "vet")),
        "npm" | "pnpm" | "yarn" | "bun" => match rest.first().copied() {
            Some("test") => true,
            Some("run") => matches!(
                rest.get(1).copied(),
                Some("test" | "check" | "lint" | "typecheck" | "type-check")
            ),
            _ => false,
        },
        _ => false,
    };
    if !allowed {
        return None;
    }
    let display = tokens.join(" ");
    let mut key = String::with_capacity(mode_tag.len() + display.len() + tokens.len() + 2);
    if !mode_tag.is_empty() {
        key.push_str(mode_tag);
        key.push('\0');
    }
    for (i, tok) in tokens.iter().enumerate() {
        if i > 0 {
            key.push('\0');
        }
        key.push_str(tok);
    }
    Some(NormalizedValidation { display, key })
}

fn parse_env_prefix<'a>(norm_display: &'a str, fallback_bin: &'a str) -> (&'a str, Vec<&'a str>) {
    let tokens: Vec<&str> = norm_display.split('\0').collect();
    let mut idx = usize::from(matches!(tokens.first().copied(), Some("args" | "script")));
    let mut unsets = Vec::new();
    if tokens.get(idx) == Some(&"env") {
        idx += 1;
        while idx < tokens.len() {
            if tokens[idx] == "-u" {
                if let Some(&var) = tokens.get(idx + 1) {
                    unsets.push(var);
                }
                idx = idx.saturating_add(2);
            } else if let Some(var) = tokens[idx].strip_prefix("--unset=") {
                unsets.push(var);
                idx = idx.saturating_add(1);
            } else {
                break;
            }
        }
    }
    let bin = tokens.get(idx).copied().unwrap_or(fallback_bin);
    (bin, unsets)
}

fn compute_env_digest_with_unsets(bin: &str, unsets: &[&str]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"slim-validation-env-v1\n");
    hasher.update(std::env::consts::OS.as_bytes());
    hasher.update(b"/");
    hasher.update(std::env::consts::ARCH.as_bytes());
    hasher.update(b"\nbin:");
    hasher.update(bin.as_bytes());
    hasher.update(b"\n");
    for &var in RELEVANT_ENV_VARS {
        if unsets.contains(&var) {
            continue;
        }
        if let Ok(val) = std::env::var(var) {
            hasher.update(var.as_bytes());
            hasher.update(b"=");
            hasher.update(val.as_bytes());
            hasher.update([0u8]);
        }
    }
    hasher.finalize().into()
}

fn make_receipt_key(canonical_cwd: &Path, normalized_cmd: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"slim-validation-key-v1\n");
    hasher.update(canonical_cwd.to_string_lossy().as_bytes());
    hasher.update([0u8]);
    hasher.update(normalized_cmd.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

#[derive(Clone, Debug)]
pub(crate) struct CachedValidationHit {
    pub(crate) output: String,
}

fn daemon_for_cwd(
    canonical_cwd: &Path,
) -> Option<Arc<crate::project_index::ProjectIndexDaemon>> {
    crate::project_index::existing_for_path(canonical_cwd)
        .or_else(|| crate::project_index::for_workspace(canonical_cwd).ok())
}

/// Attempts to resolve a verified green validation receipt from `db` (or the
/// shared L4 SQLite DB) when the workspace tree digest matches in O(1).
#[cfg(test)]
pub(crate) fn try_lookup_in(
    db: &Arc<CacheDb>,
    canonical_cwd: &Path,
    command: &str,
    args: Option<&[String]>,
) -> Option<CachedValidationHit> {
    if !validation_cache_enabled() {
        return None;
    }
    let norm = normalize_validation(command, args)?;
    let daemon = daemon_for_cwd(canonical_cwd)?;
    let tree_digest = daemon.workspace_tree_digest()?;
    let (bin, unsets) = parse_env_prefix(&norm.key, command);
    let env_digest = compute_env_digest_with_unsets(bin, &unsets);
    let key = make_receipt_key(canonical_cwd, &norm.key);
    let _ = &norm.display;
    match db.get_validation_receipt(&key, &tree_digest, &env_digest) {
        Some(receipt) if receipt.exit_code == 0 => {
            cache_db::record_validation_hit();
            let output = format_cached_output(&receipt.stdout, receipt.duration_ms);
            Some(CachedValidationHit { output })
        }
        _ => {
            cache_db::record_validation_miss();
            None
        }
    }
}

pub(crate) struct PreRunValidationSnapshot {
    pub(crate) tree_digest: [u8; 32],
    pub(crate) fs_epoch: u64,
}

#[cfg(test)]
pub(crate) fn capture_pre_run(
    canonical_cwd: &Path,
    command: &str,
    args: Option<&[String]>,
) -> Option<PreRunValidationSnapshot> {
    if !validation_cache_enabled() {
        return None;
    }
    normalized_cacheable_validation(command, args)?;
    let daemon = daemon_for_cwd(canonical_cwd)?;
    let fs_epoch = daemon.fs_epoch();
    let tree_digest = daemon.workspace_tree_digest()?;
    if daemon.fs_epoch() != fs_epoch {
        return None;
    }
    Some(PreRunValidationSnapshot {
        tree_digest,
        fs_epoch,
    })
}

pub(crate) enum ValidationPreCheck {
    Hit(CachedValidationHit),
    Miss(Option<PreRunValidationSnapshot>),
}

/// Combined lookup + pre-run snapshot capture that computes
/// `daemon.workspace_tree_digest()` at most ONCE instead of twice on a miss.
pub(crate) fn lookup_or_capture_pre_run(
    canonical_cwd: &Path,
    command: &str,
    args: Option<&[String]>,
) -> ValidationPreCheck {
    if !validation_cache_enabled() {
        return ValidationPreCheck::Miss(None);
    }
    let Some(norm) = normalize_validation(command, args) else {
        return ValidationPreCheck::Miss(None);
    };
    let Some(daemon) = daemon_for_cwd(canonical_cwd) else {
        return ValidationPreCheck::Miss(None);
    };
    let fs_epoch = daemon.fs_epoch();
    let Some(tree_digest) = daemon.workspace_tree_digest() else {
        return ValidationPreCheck::Miss(None);
    };
    if let Some(db) = CacheDb::default_shared() {
        let (bin, unsets) = parse_env_prefix(&norm.key, command);
        let env_digest = compute_env_digest_with_unsets(bin, &unsets);
        let key = make_receipt_key(canonical_cwd, &norm.key);
        match db.get_validation_receipt(&key, &tree_digest, &env_digest) {
            Some(receipt) if receipt.exit_code == 0 => {
                cache_db::record_validation_hit();
                let output = format_cached_output(&receipt.stdout, receipt.duration_ms);
                return ValidationPreCheck::Hit(CachedValidationHit { output });
            }
            _ => {
                cache_db::record_validation_miss();
            }
        }
    }
    if daemon.fs_epoch() != fs_epoch {
        return ValidationPreCheck::Miss(None);
    }
    ValidationPreCheck::Miss(Some(PreRunValidationSnapshot {
        tree_digest,
        fs_epoch,
    }))
}

pub(crate) fn record_success_if_unchanged(
    canonical_cwd: &Path,
    command: &str,
    args: Option<&[String]>,
    redacted_output: &str,
    duration_ms: u64,
    pre_run: Option<&PreRunValidationSnapshot>,
) {
    let Some(pre) = pre_run else {
        return;
    };
    let Some(db) = CacheDb::default_shared() else {
        return;
    };
    record_success_if_unchanged_in(
        &db,
        canonical_cwd,
        command,
        args,
        redacted_output,
        duration_ms,
        pre,
    );
}

pub(crate) fn record_success_if_unchanged_in(
    db: &Arc<CacheDb>,
    canonical_cwd: &Path,
    command: &str,
    args: Option<&[String]>,
    redacted_output: &str,
    duration_ms: u64,
    pre: &PreRunValidationSnapshot,
) {
    if !validation_cache_enabled() {
        return;
    }
    let Some(norm) = normalize_validation(command, args) else {
        return;
    };
    let Some(daemon) = daemon_for_cwd(canonical_cwd) else {
        return;
    };
    if daemon.fs_epoch() != pre.fs_epoch
        || (!daemon.watcher_active() && daemon.workspace_tree_digest() != Some(pre.tree_digest))
    {
        return;
    }
    let (bin, unsets) = parse_env_prefix(&norm.key, command);
    let env_digest = compute_env_digest_with_unsets(bin, &unsets);
    let key = make_receipt_key(canonical_cwd, &norm.key);
    db.put_validation_receipt(
        &key,
        &canonical_cwd.to_string_lossy(),
        &norm.display,
        &pre.tree_digest,
        &env_digest,
        0,
        redacted_output,
        "",
        duration_ms,
        DEFAULT_VALIDATION_TTL_SECS,
    );
    // Close post-write TOCTOU window: if the workspace changed while writing
    // the SQLite row, poison the receipt so future lookups cannot match.
    if daemon.fs_epoch() != pre.fs_epoch
        || (!daemon.watcher_active() && daemon.workspace_tree_digest() != Some(pre.tree_digest))
    {
        db.put_validation_receipt(
            &key,
            &canonical_cwd.to_string_lossy(),
            &norm.display,
            &pre.tree_digest,
            &env_digest,
            -1,
            "",
            "",
            0,
            0,
        );
    }
}

#[cfg(test)]
pub(crate) fn record_success_in(
    db: &Arc<CacheDb>,
    canonical_cwd: &Path,
    command: &str,
    args: Option<&[String]>,
    redacted_output: &str,
    duration_ms: u64,
) {
    if !validation_cache_enabled() {
        return;
    }
    let Some(norm) = normalize_validation(command, args) else {
        return;
    };
    let Some(daemon) = daemon_for_cwd(canonical_cwd) else {
        return;
    };
    let Some(tree_digest) = daemon.workspace_tree_digest() else {
        return;
    };
    let (bin, unsets) = parse_env_prefix(&norm.key, command);
    let env_digest = compute_env_digest_with_unsets(bin, &unsets);
    let key = make_receipt_key(canonical_cwd, &norm.key);
    db.put_validation_receipt(
        &key,
        &canonical_cwd.to_string_lossy(),
        &norm.display,
        &tree_digest,
        &env_digest,
        0,
        redacted_output,
        "",
        duration_ms,
        DEFAULT_VALIDATION_TTL_SECS,
    );
}

/// Keeps `"exit 0"` verbatim on line 1 (contract of `CausalGovernor::validation_green`)
/// and inserts the verified-cache tag on line 2.
fn format_cached_output(stored: &str, saved_ms: u64) -> String {
    let tag = format!("[verified-cache hit · 0ms · saved {saved_ms}ms · workspace unchanged]");
    match stored.split_once('\n') {
        Some((first, rest)) if first == "exit 0" => format!("{first}\n{tag}\n{rest}"),
        _ => format!("exit 0\n{tag}\n{stored}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn allowlist_accepts_safe_validations_and_rejects_mutating_or_piped_commands() {
        assert!(normalized_cacheable_validation("cargo check --workspace", None).is_some());
        assert!(normalized_cacheable_validation("cargo fmt --check", None).is_some());
        assert!(normalized_cacheable_validation("pytest -q", None).is_some());
        assert!(normalized_cacheable_validation("vitest run", None).is_some());
        assert!(normalized_cacheable_validation("tsc --noEmit", None).is_some());
        assert!(normalized_cacheable_validation("eslint src/", None).is_some());
        assert!(normalized_cacheable_validation("go test ./...", None).is_some());

        // Unsafe / mutating commands must never be cached.
        assert!(normalized_cacheable_validation("cargo fmt", None).is_none());
        assert!(normalized_cacheable_validation("eslint --fix src/", None).is_none());
        assert!(normalized_cacheable_validation("eslint --fix-only src/", None).is_none());
        assert!(normalized_cacheable_validation("jest --updateSnapshot", None).is_none());
        assert!(normalized_cacheable_validation("vitest run --update", None).is_none());
        assert!(normalized_cacheable_validation("pytest --output-file out.txt", None).is_none());
        assert!(normalized_cacheable_validation("cargo test -o out.txt", None).is_none());
        assert!(normalized_cacheable_validation("pytest | tee log.txt", None).is_none());
        assert!(normalized_cacheable_validation("cargo test && rm -rf /tmp/x", None).is_none());
        assert!(normalized_cacheable_validation("vitest --watch", None).is_none());

        // Mode & token separator must avoid collisions between script vs args.
        let s1 = normalized_cacheable_validation("cargo test a b", None).unwrap();
        let a1 = normalized_cacheable_validation(
            "cargo",
            Some(&["test".into(), "a b".into()]),
        )
        .unwrap();
        assert_ne!(s1, a1);

        // Equivalent unquoted argv must share the exact same key across script and args.
        let eq_script = normalized_cacheable_validation("cargo test -p slim-core", None).unwrap();
        let eq_args = normalized_cacheable_validation(
            "cargo",
            Some(&["test".into(), "-p".into(), "slim-core".into()]),
        )
        .unwrap();
        assert_eq!(eq_script, eq_args);
        assert_eq!(
            normalized_cacheable_validation_strs(
                "cargo",
                Some(&["test", "-p", "slim-core"]),
            )
            .unwrap(),
            eq_script
        );

        // Quoted script stays distinct from literal argv token.
        let q_script = normalized_cacheable_validation("cargo test 'foo'", None).unwrap();
        let q_args = normalized_cacheable_validation(
            "cargo",
            Some(&["test".into(), "'foo'".into()]),
        )
        .unwrap();
        assert_ne!(q_script, q_args);
    }

    #[test]
    fn validation_receipt_hits_when_unchanged_and_misses_after_one_byte_edit() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "slim-val-cache-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("lib.rs");
        fs::write(&file, "pub fn a() -> i32 { 1 }\n").unwrap();
        let canon = fs::canonicalize(&dir).unwrap();
        let canon_file = fs::canonicalize(&file).unwrap();

        let db = Arc::new(CacheDb::open_in_memory().expect("mem db"));
        assert!(try_lookup_in(&db, &canon, "cargo check", None).is_none());

        record_success_in(
            &db,
            &canon,
            "cargo check",
            None,
            "exit 0\nstdout:\nFinished dev profile\nstderr:\n",
            450,
        );

        let hit = try_lookup_in(&db, &canon, "cargo check", None).expect("must hit");
        assert_eq!(
            hit.output.lines().next(),
            Some("exit 0"),
            "line 1 must remain verbatim `exit 0` for CausalGovernor::validation_green"
        );
        assert!(hit.output.contains("[verified-cache hit · 0ms · saved 450ms · workspace unchanged]"));

        // Edit a single byte and notify daemon -> must miss immediately.
        fs::write(&canon_file, "pub fn a() -> i32 { 2 }\n").unwrap();
        if let Ok(daemon) = crate::project_index::for_workspace(&canon) {
            daemon.notify_local_write(&canon_file, Some(b"pub fn a() -> i32 { 2 }\n"));
        }
        assert!(
            try_lookup_in(&db, &canon, "cargo check", None).is_none(),
            "changing 1 byte must invalidate the validation receipt"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn nested_subdir_reuses_warm_root_daemon_without_spawning_child_daemon() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "slim-val-nested-{}-{nanos}",
            std::process::id()
        ));
        let app = root.join("app");
        fs::create_dir_all(&app).unwrap();
        let file = app.join("main.rs");
        fs::write(&file, "fn main() {}\n").unwrap();
        let canon_root = fs::canonicalize(&root).unwrap();
        let canon_app = fs::canonicalize(&app).unwrap();
        let canon_file = fs::canonicalize(&file).unwrap();

        // Warm the root daemon first.
        let root_daemon = crate::project_index::for_workspace(&canon_root).unwrap();
        let db = Arc::new(CacheDb::open_in_memory().expect("mem db"));

        record_success_in(
            &db,
            &canon_app,
            "cargo check",
            None,
            "exit 0\nstdout:\nok\nstderr:\n",
            320,
        );
        assert!(
            crate::project_index::existing_for_workspace(&canon_app).is_none(),
            "nested validation cache lookup must reuse warm root daemon instead of spawning a child daemon"
        );
        let hit = try_lookup_in(&db, &canon_app, "cargo check", None).expect("nested cache hit");
        assert!(hit.output.contains("saved 320ms"));

        // Mutating a file in the nested subdir via root daemon must invalidate the receipt.
        fs::write(&canon_file, "fn main() { let _ = 1; }\n").unwrap();
        root_daemon.notify_local_write(&canon_file, Some(b"fn main() { let _ = 1; }\n"));
        assert!(
            try_lookup_in(&db, &canon_app, "cargo check", None).is_none(),
            "editing a file under the nested subdir must invalidate the cached validation"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn toctou_pre_run_mismatch_refuses_caching_and_same_tick_edit_changes_digest() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "slim-val-toctou-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("lib.rs");
        fs::write(&file, "pub fn a() -> i32 { 1 }\n").unwrap();
        let canon = fs::canonicalize(&dir).unwrap();
        let canon_file = fs::canonicalize(&file).unwrap();
        let daemon = crate::project_index::for_workspace(&canon).unwrap();
        let d1 = daemon.workspace_tree_digest().unwrap();

        let pre = capture_pre_run(&canon, "cargo check", None).expect("pre_run snapshot");
        assert_eq!(pre.tree_digest, d1);

        // Simulate same-length mutation during test execution (notify_local_write updates epoch & digest).
        fs::write(&canon_file, "pub fn a() -> i32 { 2 }\n").unwrap();
        daemon.notify_local_write(&canon_file, Some(b"pub fn a() -> i32 { 2 }\n"));
        let d2 = daemon.workspace_tree_digest().unwrap();
        assert_ne!(d1, d2, "same-length edit must alter workspace_tree_digest");

        // Post-edit record_success_if_unchanged must refuse caching D1's output against D2.
        let mut guard_ok = daemon.fs_epoch() == pre.fs_epoch
            && daemon.workspace_tree_digest() == Some(pre.tree_digest);
        assert!(!guard_ok, "pre_run snapshot must detect mid-run mutation");
        guard_ok = false;
        let _ = guard_ok;

        let db = Arc::new(CacheDb::open_in_memory().expect("mem db"));
        record_success_if_unchanged_in(
            &db,
            &canon,
            "cargo check",
            None,
            "exit 0\nstdout:\nok\nstderr:\n",
            120,
            &pre,
        );
        assert!(
            try_lookup_in(&db, &canon, "cargo check", None).is_none(),
            "record_success_if_unchanged_in must refuse caching stale pre_run after edit"
        );

        let pre_after = capture_pre_run(&canon, "cargo check", None).expect("post-edit snapshot");
        record_success_if_unchanged_in(
            &db,
            &canon,
            "cargo check",
            None,
            "exit 0\nstdout:\nok\nstderr:\n",
            120,
            &pre_after,
        );
        assert!(
            try_lookup_in(&db, &canon, "cargo check", None).is_some(),
            "unchanged post-edit snapshot must cache cleanly"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
