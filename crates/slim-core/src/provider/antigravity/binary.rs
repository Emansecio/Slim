//! Managed `agy` binary installation from Google's official Antigravity CLI
//! release manifest, isolated under `~/.slim/antigravity-cli/bin/`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::provider::acp;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha512};

fn unique_tmp_suffix() -> String {
    static NONCE: AtomicU64 = AtomicU64::new(0);
    format!("{}-{}", std::process::id(), NONCE.fetch_add(1, Ordering::Relaxed))
}

const MANIFEST_BASE_URL: &str =
    "https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests";
const UPDATE_INTERVAL_SECS: u64 = 24 * 60 * 60;

#[derive(Debug, Deserialize)]
struct ReleaseManifest {
    version: String,
    url: String,
    sha512: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct InstallRecord {
    version: String,
    checked_at: u64,
}

pub fn agy_root_dir() -> PathBuf {
    if let Ok(home) = std::env::var("SLIM_HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home).join("antigravity-cli");
        }
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    home.join(".slim").join("antigravity-cli")
}

pub fn agy_gemini_dir() -> PathBuf {
    agy_root_dir().join("gemini")
}

pub fn agy_platform_key() -> Result<&'static str, String> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Ok("darwin_arm64"),
        ("macos", "x86_64") => Ok("darwin_amd64"),
        ("windows", "x86_64") => Ok("windows_amd64"),
        ("windows", "aarch64") => Ok("windows_arm64"),
        ("linux", "x86_64") => {
            if Path::new("/lib/libc.musl-x86_64.so.1").exists() {
                Ok("linux_amd64_musl")
            } else {
                Ok("linux_amd64")
            }
        }
        ("linux", "aarch64") => {
            if Path::new("/lib/libc.musl-aarch64.so.1").exists() {
                Ok("linux_arm64_musl")
            } else {
                Ok("linux_arm64")
            }
        }
        (os, arch) => Err(format!("Antigravity CLI has no release for {os}/{arch}")),
    }
}

fn release_path(bin_dir: &Path, version: &str) -> PathBuf {
    let name = if cfg!(windows) { "agy.exe" } else { "agy" };
    bin_dir.join(version).join(name)
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn read_record(bin_dir: &Path) -> Option<InstallRecord> {
    let bytes = std::fs::read(bin_dir.join("install.json")).ok()?;
    serde_json::from_slice(&bytes).ok()
}

struct CachedBinaryRecord {
    record_path: PathBuf,
    modified: Option<SystemTime>,
    len: u64,
    binary: PathBuf,
    checked_at: u64,
}

static RESOLVED_BINARY_CACHE: OnceLock<Mutex<Option<CachedBinaryRecord>>> = OnceLock::new();

fn read_record_cached(bin_dir: &Path) -> Option<(PathBuf, u64)> {
    let record_path = bin_dir.join("install.json");
    let meta = std::fs::symlink_metadata(&record_path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let modified = meta.modified().ok();
    let len = meta.len();
    {
        let guard = RESOLVED_BINARY_CACHE
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.as_ref() {
            if entry.record_path == record_path
                && entry.modified == modified
                && entry.len == len
            {
                return Some((entry.binary.clone(), entry.checked_at));
            }
        }
    }
    let rec = read_record(bin_dir)?;
    let binary = release_path(bin_dir, &rec.version);
    if !binary.is_file() {
        return None;
    }
    let mut guard = RESOLVED_BINARY_CACHE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *guard = Some(CachedBinaryRecord {
        record_path,
        modified,
        len,
        binary: binary.clone(),
        checked_at: rec.checked_at,
    });
    Some((binary, rec.checked_at))
}

/// Resolves `SLIM_AGY_PATH` override or installs/reuses the managed `agy` release.
pub async fn resolve_agy_binary(client: &Client) -> Result<PathBuf, String> {
    if let Ok(override_path) = std::env::var("SLIM_AGY_PATH") {
        let trimmed = override_path.trim();
        if !trimmed.is_empty() {
            let path = PathBuf::from(trimmed);
            if acp::is_executable_file(&path) {
                return Ok(path);
            }
            return Err(format!(
                "SLIM_AGY_PATH points to a missing or non-executable binary: {}",
                path.display()
            ));
        }
    }
    let bin_dir = agy_root_dir().join("bin");
    let check_dir = bin_dir.clone();
    if let Some((binary, checked_at)) = tokio::task::spawn_blocking(move || read_record_cached(&check_dir))
        .await
        .ok()
        .flatten()
    {
        if now_secs().saturating_sub(checked_at) >= UPDATE_INTERVAL_SECS {
            let bg_client = client.clone();
            let bg_dir = bin_dir.clone();
            tokio::spawn(async move {
                let _ = install_latest(&bg_client, &bg_dir).await;
            });
        }
        return Ok(binary);
    }
    install_latest(client, &bin_dir).await
}

async fn install_latest(client: &Client, bin_dir: &Path) -> Result<PathBuf, String> {
    static INSTALL_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    let _install_guard = INSTALL_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await;
    let platform = agy_platform_key()?;
    let manifest_url = format!("{MANIFEST_BASE_URL}/{platform}.json");
    let resp = client
        .get(&manifest_url)
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(|e| format!("Antigravity CLI manifest request failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!(
            "Antigravity CLI manifest request failed: HTTP {}",
            resp.status().as_u16()
        ));
    }
    let manifest: ReleaseManifest = resp
        .json()
        .await
        .map_err(|e| format!("Malformed Antigravity CLI release manifest: {e}"))?;
    if manifest.version.is_empty()
        || manifest.version.contains('/')
        || manifest.version.contains("..")
    {
        return Err("Malformed Antigravity CLI version in manifest".into());
    }
    let parsed_url = reqwest::Url::parse(&manifest.url)
        .map_err(|_| "Antigravity CLI manifest URL is invalid".to_owned())?;
    if parsed_url.scheme() != "https" || parsed_url.host_str() != Some("storage.googleapis.com") {
        return Err(
            "Antigravity CLI manifest did not reference Google's HTTPS release storage".into(),
        );
    }

    let binary = release_path(bin_dir, &manifest.version);
    let already_installed = {
        let check = binary.clone();
        tokio::task::spawn_blocking(move || check.is_file())
            .await
            .unwrap_or(false)
    };
    if !already_installed {
        let mk_binary = binary.clone();
        tokio::task::spawn_blocking(move || {
            if let Some(parent) = mk_binary.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("Failed to create agy release directory: {e}"))?;
            }
            Ok::<_, String>(())
        })
        .await
        .map_err(|e| format!("Antigravity CLI release dir task failed: {e}"))??;
        let payload_resp = client
            .get(parsed_url.clone())
            .timeout(Duration::from_secs(300))
            .send()
            .await
            .map_err(|e| format!("Antigravity CLI download failed: {e}"))?;
        if !payload_resp.status().is_success() {
            return Err(format!(
                "Antigravity CLI download failed: HTTP {}",
                payload_resp.status().as_u16()
            ));
        }
        let bytes = payload_resp
            .bytes()
            .await
            .map_err(|e| format!("Antigravity CLI download body failed: {e}"))?;
        let expected_sha = manifest.sha512.clone();
        let bytes_for_hash = bytes.clone();
        tokio::task::spawn_blocking(move || {
            let digest = Sha512::digest(&bytes_for_hash);
            let hex_digest = acp::hex_lower(&digest);
            if !hex_digest.eq_ignore_ascii_case(expected_sha.trim()) {
                return Err("Antigravity CLI SHA-512 verification failed".into());
            }
            Ok::<_, String>(())
        })
        .await
        .map_err(|e| format!("Antigravity CLI checksum task failed: {e}"))??;

        let suffix = unique_tmp_suffix();
        let staging = binary.with_extension(format!("tmp-{suffix}"));
        if parsed_url.path().ends_with(".tar.gz") {
            let archive_path = binary.with_extension(format!("tar.gz.{suffix}"));
            let extract_dir = binary.with_extension(format!("extract.{suffix}"));
            let prep_dir = extract_dir.clone();
            let prep_arch = archive_path.clone();
            let prep_bytes = bytes.clone();
            tokio::task::spawn_blocking(move || {
                std::fs::create_dir_all(&prep_dir)
                    .map_err(|e| format!("Failed to create extract dir: {e}"))?;
                std::fs::write(&prep_arch, &prep_bytes)
                    .map_err(|e| format!("Failed to write archive: {e}"))?;
                Ok::<_, String>(())
            })
            .await
            .map_err(|e| format!("Archive prep task failed: {e}"))??;
            let status = tokio::process::Command::new("tar")
                .arg("-xzf")
                .arg(&archive_path)
                .arg("-C")
                .arg(&extract_dir)
                .status()
                .await
                .map_err(|e| format!("Failed to run tar for agy archive: {e}"))?;
            let fin_arch = archive_path.clone();
            let fin_dir = extract_dir.clone();
            let fin_staging = staging.clone();
            let fin_binary = binary.clone();
            tokio::task::spawn_blocking(move || {
                let _ = std::fs::remove_file(&fin_arch);
                if !status.success() {
                    let _ = std::fs::remove_dir_all(&fin_dir);
                    return Err("Failed to extract Antigravity CLI archive".into());
                }
                let extracted = find_executable(&fin_dir).ok_or_else(|| {
                    let _ = std::fs::remove_dir_all(&fin_dir);
                    "Antigravity CLI archive has no antigravity executable".to_owned()
                })?;
                std::fs::rename(&extracted, &fin_staging)
                    .map_err(|e| format!("Failed to stage extracted agy binary: {e}"))?;
                let _ = std::fs::remove_dir_all(&fin_dir);
                finalize_staged_binary(&fin_staging, &fin_binary)
            })
            .await
            .map_err(|e| format!("Archive finalize task failed: {e}"))??;
        } else {
            let fin_staging = staging.clone();
            let fin_binary = binary.clone();
            tokio::task::spawn_blocking(move || {
                std::fs::write(&fin_staging, &bytes)
                    .map_err(|e| format!("Failed to stage agy binary: {e}"))?;
                finalize_staged_binary(&fin_staging, &fin_binary)
            })
            .await
            .map_err(|e| format!("Binary stage task failed: {e}"))??;
        }
    }

    let rec = InstallRecord {
        version: manifest.version,
        checked_at: now_secs(),
    };
    let rec_dir = bin_dir.to_path_buf();
    let _ = tokio::task::spawn_blocking(move || {
        let rec_tmp = rec_dir.join(format!("install.{}.tmp", unique_tmp_suffix()));
        if let Ok(text) = serde_json::to_string(&rec) {
            if std::fs::write(&rec_tmp, text).is_ok() {
                if std::fs::rename(&rec_tmp, rec_dir.join("install.json")).is_err() {
                    let _ = std::fs::remove_file(&rec_tmp);
                }
            }
        }
    })
    .await;
    Ok(binary)
}

fn finalize_staged_binary(staging: &Path, binary: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(staging, std::fs::Permissions::from_mode(0o755));
    }
    std::fs::rename(staging, binary).map_err(|e| {
        let _ = std::fs::remove_file(staging);
        format!("Failed to finalize agy binary: {e}")
    })
}

fn find_executable(dir: &Path) -> Option<PathBuf> {
    for name in ["antigravity", "agy", "antigravity.exe", "agy.exe"] {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let p = entry.path();
        if p.is_dir() {
            if let Some(found) = find_executable(&p) {
                return Some(found);
            }
        }
    }
    None
}

#[cfg(test)]
pub(super) fn test_env_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unique_tmp_suffix_never_collides_within_same_second() {
        let a = unique_tmp_suffix();
        let b = unique_tmp_suffix();
        assert_ne!(a, b);
    }

    #[tokio::test]
    async fn resolve_agy_binary_rejects_missing_slim_agy_path() {
        let _guard = test_env_lock().lock().await;
        let prev = std::env::var_os("SLIM_AGY_PATH");
        unsafe {
            std::env::set_var("SLIM_AGY_PATH", "/nonexistent-slim-agy-binary-check");
        }
        let res = resolve_agy_binary(&Client::new()).await;
        match prev {
            Some(v) => unsafe { std::env::set_var("SLIM_AGY_PATH", v) },
            None => unsafe { std::env::remove_var("SLIM_AGY_PATH") },
        }
        let err = res.expect_err("missing SLIM_AGY_PATH must return Err");
        assert!(
            err.contains("SLIM_AGY_PATH") && err.contains("missing or non-executable"),
            "unexpected error: {err}"
        );
    }
}
