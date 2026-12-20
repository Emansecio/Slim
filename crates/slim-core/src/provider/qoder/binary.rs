//! Binary discovery, environment sanitization, auth probing, and interactive
//! login runner for Qoder CLI (`qodercli`).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::provider::acp::is_executable_file;
use serde::{Deserialize, Serialize};

pub const QODER_LOCAL_CLI_SENTINEL: &str = "qoder-cli-local";
const STATUS_TIMEOUT: Duration = Duration::from_secs(25);
const STATUS_CACHE_TTL: Duration = Duration::from_secs(300);

#[derive(Clone, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
pub struct QoderCliStatus {
    #[serde(default)]
    pub logged_in: bool,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub auth_source: String,
    #[serde(default)]
    pub account_type: String,
    #[serde(default)]
    pub login_method: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub user_type: String,
}

#[derive(Clone)]
struct CachedStatus {
    bin_path: PathBuf,
    checked_at: Instant,
    status: QoderCliStatus,
}

static STATUS_CACHE: OnceLock<Mutex<Option<CachedStatus>>> = OnceLock::new();

#[cfg(test)]
pub fn invalidate_qoder_cli_status_cache() {
    let mut guard = STATUS_CACHE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *guard = None;
}

/// Resolves the `qodercli` binary:
/// 1. `SLIM_QODER_CLI_PATH` override (fails immediately if invalid/missing).
/// 2. `PATH` lookup for `qodercli`, then `qoder`.
/// 3. Standard macOS/Linux install paths under Homebrew and `$HOME`.
pub fn resolve_qoder_cli_binary() -> Result<PathBuf, String> {
    if let Some(raw) = std::env::var_os("SLIM_QODER_CLI_PATH").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(raw);
        if is_executable_file(&p) {
            return Ok(p);
        }
        return Err(format!(
            "SLIM_QODER_CLI_PATH points to an invalid or non-executable binary: {}",
            p.display()
        ));
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        for candidate in ["qodercli", "qoder"] {
            for dir in std::env::split_paths(&path_var) {
                let p = dir.join(candidate);
                if is_executable_file(&p) {
                    return Ok(p);
                }
            }
        }
    }

    let mut fallbacks = vec![
        PathBuf::from("/opt/homebrew/bin/qodercli"),
        PathBuf::from("/usr/local/bin/qodercli"),
        PathBuf::from("/opt/homebrew/bin/qoder"),
        PathBuf::from("/usr/local/bin/qoder"),
    ];
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        let home = PathBuf::from(home);
        fallbacks.push(home.join(".local/bin/qodercli"));
        fallbacks.push(home.join(".qoder/bin/qodercli"));
    }
    for p in fallbacks {
        if is_executable_file(&p) {
            return Ok(p);
        }
    }

    Err("qodercli binary not found in PATH or standard install directories".to_owned())
}

/// Builds a child environment with `127.0.0.1,localhost,::1` merged into both
/// `NO_PROXY` and `no_proxy` so loopback MCP HTTP traffic never hits an HTTP proxy.
pub(crate) fn sanitize_qoder_env(pat_token: Option<&str>) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = Vec::new();
    let mut upper_no_proxy: Option<String> = None;
    let mut lower_no_proxy: Option<String> = None;

    for (k, v) in std::env::vars() {
        if k == "NO_PROXY" {
            upper_no_proxy = Some(v);
            continue;
        }
        if k == "no_proxy" {
            lower_no_proxy = Some(v);
            continue;
        }
        if k == "QODER_PERSONAL_ACCESS_TOKEN" {
            continue;
        }
        env.push((k, v));
    }

    let merged_upper = merge_no_proxy(upper_no_proxy.as_deref());
    let merged_lower = merge_no_proxy(lower_no_proxy.as_deref());
    env.push(("NO_PROXY".to_owned(), merged_upper));
    env.push(("no_proxy".to_owned(), merged_lower));

    if let Some(token) = pat_token
        .map(str::trim)
        .filter(|t| !t.is_empty() && *t != QODER_LOCAL_CLI_SENTINEL)
    {
        env.push(("QODER_PERSONAL_ACCESS_TOKEN".to_owned(), token.to_owned()));
    } else if let Some(existing) = std::env::var("QODER_PERSONAL_ACCESS_TOKEN")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty() && s != QODER_LOCAL_CLI_SENTINEL)
    {
        env.push(("QODER_PERSONAL_ACCESS_TOKEN".to_owned(), existing));
    }

    env
}

fn merge_no_proxy(existing: Option<&str>) -> String {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<String> = Vec::new();
    if let Some(raw) = existing {
        for part in raw.split(',') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            let key = trimmed.to_ascii_lowercase();
            if seen.insert(key) {
                out.push(trimmed.to_owned());
            }
        }
    }
    for host in ["127.0.0.1", "localhost", "::1"] {
        if seen.insert(host.to_owned()) {
            out.push(host.to_owned());
        }
    }
    out.join(",")
}

/// Runs `qodercli status -o json` synchronously and extracts the JSON payload
/// even if CLI prints preamble lines beforehand.
pub fn probe_qoder_cli_status_sync() -> Result<QoderCliStatus, String> {
    let bin = resolve_qoder_cli_binary()?;
    probe_qoder_cli_status_sync_with_bin(&bin)
}

fn probe_qoder_cli_status_sync_with_bin(bin: &Path) -> Result<QoderCliStatus, String> {
    let env = sanitize_qoder_env(None);
    let mut cmd = std::process::Command::new(bin);
    cmd.args(["status", "-o", "json"])
        .current_dir(std::env::temp_dir())
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to launch {}: {e}", bin.display()))?;

    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() >= STATUS_TIMEOUT => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "qodercli status timed out after {}s",
                    STATUS_TIMEOUT.as_secs()
                ));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
            Err(e) => return Err(format!("failed waiting for qodercli status: {e}")),
        }
    }

    let output = child
        .wait_with_output()
        .map_err(|e| format!("failed reading qodercli status output: {e}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let status = parse_status_json(&stdout, &stderr, output.status.success())?;

    let mut cache = STATUS_CACHE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *cache = Some(CachedStatus {
        bin_path: bin.to_path_buf(),
        checked_at: Instant::now(),
        status: status.clone(),
    });
    Ok(status)
}

/// Returns the cached `qodercli status` within `STATUS_CACHE_TTL` without
/// spawning a subprocess, or `None` if uncached/expired.
pub fn cached_qoder_cli_status() -> Option<QoderCliStatus> {
    let bin = resolve_qoder_cli_binary().ok()?;
    let cache = STATUS_CACHE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    cache
        .as_ref()
        .filter(|entry| entry.bin_path == bin && entry.checked_at.elapsed() < STATUS_CACHE_TTL)
        .map(|entry| entry.status.clone())
}

/// Returns cached `qodercli status -o json` within `STATUS_CACHE_TTL`, or probes fresh.
pub fn probe_qoder_cli_status_cached() -> Result<QoderCliStatus, String> {
    if let Some(status) = cached_qoder_cli_status() {
        return Ok(status);
    }
    probe_qoder_cli_status_sync()
}

fn parse_status_json(stdout: &str, stderr: &str, success: bool) -> Result<QoderCliStatus, String> {
    if success {
        if let Some(start) = stdout.find('{') {
            let candidate = &stdout[start..];
            if let Ok(parsed) = serde_json::from_str::<QoderCliStatus>(candidate) {
                return Ok(parsed);
            }
            if let Some(end) = candidate.rfind('}') {
                if let Ok(parsed) = serde_json::from_str::<QoderCliStatus>(&candidate[..=end]) {
                    return Ok(parsed);
                }
            }
        }
    }
    let detail = if !stderr.trim().is_empty() {
        stderr.trim()
    } else {
        stdout.trim()
    };
    if detail.is_empty() {
        Err(format!(
            "qodercli status failed (ok={success})"
        ))
    } else {
        Err(format!("qodercli status failed: {detail}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_no_proxy_dedups_and_adds_loopback() {
        let merged = merge_no_proxy(Some("LOCALHOST,example.com, 127.0.0.1"));
        assert_eq!(merged, "LOCALHOST,example.com,127.0.0.1,::1");
    }

    #[test]
    fn parse_status_json_skips_preamble_noise() {
        let out = "Notice: checking session...\n{\"logged_in\":true,\"username\":\"thiago\",\"version\":\"1.1.111\"}\n";
        let st = parse_status_json(out, "", true).expect("parse status");
        assert!(st.logged_in);
        assert_eq!(st.username, "thiago");
        assert_eq!(st.version, "1.1.111");
    }

    #[test]
    fn parse_status_json_rejects_nonzero_exit_with_error_json() {
        let out = r#"{"error":"boom"}"#;
        let err = parse_status_json(out, "", false).expect_err("nonzero exit must fail");
        assert!(err.contains("boom"), "expected error detail, got: {err}");
    }

    #[test]
    fn cached_status_respects_invalidation_and_timeout_budget() {
        assert!(STATUS_TIMEOUT >= Duration::from_secs(20));
        assert!(STATUS_CACHE_TTL >= Duration::from_secs(300));
        invalidate_qoder_cli_status_cache();
        assert!(cached_qoder_cli_status().is_none());
    }

}
