//! Managed `agy` binary installation from Google's official Antigravity CLI
//! release manifest, isolated under `~/.slim/antigravity-cli/bin/`.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha512};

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

/// Resolves `SLIM_AGY_PATH` override or installs/reuses the managed `agy` release.
pub async fn resolve_agy_binary(client: &Client) -> Result<PathBuf, String> {
    if let Ok(override_path) = std::env::var("SLIM_AGY_PATH") {
        let trimmed = override_path.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }
    let bin_dir = agy_root_dir().join("bin");
    if let Some(rec) = read_record(&bin_dir) {
        let binary = release_path(&bin_dir, &rec.version);
        if binary.is_file() {
            if now_secs().saturating_sub(rec.checked_at) >= UPDATE_INTERVAL_SECS {
                let bg_client = client.clone();
                let bg_dir = bin_dir.clone();
                tokio::spawn(async move {
                    let _ = install_latest(&bg_client, &bg_dir).await;
                });
            }
            return Ok(binary);
        }
    }
    install_latest(client, &bin_dir).await
}

async fn install_latest(client: &Client, bin_dir: &Path) -> Result<PathBuf, String> {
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
    if !binary.is_file() {
        if let Some(parent) = binary.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create agy release directory: {e}"))?;
        }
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
        let digest = Sha512::digest(&bytes);
        let hex_digest = hex_lower(&digest);
        if !hex_digest.eq_ignore_ascii_case(manifest.sha512.trim()) {
            return Err("Antigravity CLI SHA-512 verification failed".into());
        }

        let staging = binary.with_extension(format!("tmp-{}", now_secs()));
        if parsed_url.path().ends_with(".tar.gz") {
            let archive_path = binary.with_extension(format!("tar.gz.{}", now_secs()));
            let extract_dir = binary.with_extension(format!("extract.{}", now_secs()));
            std::fs::create_dir_all(&extract_dir)
                .map_err(|e| format!("Failed to create extract dir: {e}"))?;
            std::fs::write(&archive_path, &bytes)
                .map_err(|e| format!("Failed to write archive: {e}"))?;
            let status = tokio::process::Command::new("tar")
                .arg("-xzf")
                .arg(&archive_path)
                .arg("-C")
                .arg(&extract_dir)
                .status()
                .await
                .map_err(|e| format!("Failed to run tar for agy archive: {e}"))?;
            let _ = std::fs::remove_file(&archive_path);
            if !status.success() {
                let _ = std::fs::remove_dir_all(&extract_dir);
                return Err("Failed to extract Antigravity CLI archive".into());
            }
            let extracted = find_executable(&extract_dir).ok_or_else(|| {
                let _ = std::fs::remove_dir_all(&extract_dir);
                "Antigravity CLI archive has no antigravity executable".to_owned()
            })?;
            std::fs::rename(&extracted, &staging)
                .map_err(|e| format!("Failed to stage extracted agy binary: {e}"))?;
            let _ = std::fs::remove_dir_all(&extract_dir);
        } else {
            std::fs::write(&staging, &bytes)
                .map_err(|e| format!("Failed to stage agy binary: {e}"))?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o755));
        }
        std::fs::rename(&staging, &binary)
            .map_err(|e| format!("Failed to finalize agy binary: {e}"))?;
    }

    let rec = InstallRecord {
        version: manifest.version,
        checked_at: now_secs(),
    };
    let rec_tmp = bin_dir.join(format!("install.{}.tmp", now_secs()));
    if let Ok(text) = serde_json::to_string(&rec) {
        if std::fs::write(&rec_tmp, text).is_ok() {
            let _ = std::fs::rename(&rec_tmp, bin_dir.join("install.json"));
        }
    }
    Ok(binary)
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

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}
