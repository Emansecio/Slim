//! Isolated `agy` consumer OAuth credentials: URL parsing, export from a
//! temporary login directory, staging into a per-account `--gemini-dir`, and
//! OAuth2 refresh.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

/// Public installed-application client ID matching `agy`'s consumer OAuth branch.
pub const AGY_OAUTH_CLIENT_ID: &str = match option_env!("SLIM_AGY_OAUTH_CLIENT_ID") {
    Some(v) => v,
    None => "",
};
const AGY_OAUTH_CLIENT_SECRET_B64: &str = match option_env!("SLIM_AGY_OAUTH_CLIENT_SECRET_B64") {
    Some(v) => v,
    None => "",
};

fn agy_oauth_client_id() -> Option<String> {
    for key in ["SLIM_AGY_OAUTH_CLIENT_ID", "AGY_OAUTH_CLIENT_ID"] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    (!AGY_OAUTH_CLIENT_ID.is_empty()).then(|| AGY_OAUTH_CLIENT_ID.to_owned())
}

fn agy_oauth_client_secret() -> Option<String> {
    for key in ["SLIM_AGY_OAUTH_CLIENT_SECRET", "AGY_OAUTH_CLIENT_SECRET"] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    (!AGY_OAUTH_CLIENT_SECRET_B64.is_empty())
        .then(|| decode_b64_std(AGY_OAUTH_CLIENT_SECRET_B64))
        .flatten()
}
const TOKEN_REL_PATH: &str = "antigravity-cli/antigravity-oauth-token";
const KEYCHAIN_SERVICE: &str = "gemini";
const KEYCHAIN_ACCOUNT: &str = "antigravity";
const KEYCHAIN_SECRET_PREFIX: &str = "go-keyring-base64:";
const EXPIRY_SKEW_MS: u64 = 60_000;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgyCredential {
    pub access: String,
    pub refresh: String,
    /// Expiration timestamp in Unix milliseconds.
    pub expires_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
}

/// Environment overrides forcing `agy` to use file-backed auth instead of OS keychain.
/// `agy` checks `SSH_TTY` for any non-empty value to select file-only token storage.
pub fn agy_credential_env() -> [(&'static str, &'static str); 2] {
    [
        ("SSH_TTY", "slim-agy-file-auth"),
        ("AGY_CLI_DISABLE_AUTO_UPDATE", "1"),
    ]
}

pub(crate) const MAX_RFC3339_MS: u64 = 253_402_300_799_000;

/// Stable, non-secret directory key isolating one Google account's `--gemini-dir`.
pub fn agy_credential_key(cred: &AgyCredential) -> String {
    let email = cred
        .email
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let account_id = cred
        .account_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut h = Sha256::new();
    // Prefer stable e-mail identity so gaining a `sub` during refresh does not
    // move the staged directory. Callers passing an e-mail via `account_id`
    // normalize onto the same key.
    if let Some(email_id) = email.or_else(|| account_id.filter(|id| id.contains('@'))) {
        h.update(b"email:");
        h.update(email_id.to_ascii_lowercase().as_bytes());
    } else if let Some(account_id) = account_id {
        h.update(b"account:");
        h.update(account_id.as_bytes());
    } else if !cred.refresh.trim().is_empty() {
        h.update(b"refresh:");
        h.update(cred.refresh.as_bytes());
    } else {
        // Distinct raw access tokens without refresh/identity must not collide on "".
        h.update(b"access:");
        h.update(cred.access.trim().as_bytes());
    }
    let hash = h.finalize();
    let mut out = String::with_capacity(24);
    for b in &hash[..12] {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Non-secret revision fingerprint; changes when `access` or `expires_ms` rotates.
pub fn agy_credential_version(cred: &AgyCredential) -> String {
    let mut h = Sha256::new();
    h.update(cred.access.as_bytes());
    h.update(b":");
    h.update(cred.expires_ms.to_le_bytes());
    let digest = h.finalize();
    let mut out = String::with_capacity(16);
    for b in &digest[..8] {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Streaming parser for `agy acp --login` stdout/stderr to extract and validate
/// the Google OAuth URL.
#[derive(Default)]
pub struct AgyAuthUrlParser {
    pending: String,
}

impl AgyAuthUrlParser {
    pub fn push(&mut self, chunk: &str, end: bool) -> Result<Option<String>, String> {
        self.pending.push_str(chunk);
        if self.pending.len() > 64 * 1024 {
            return Err("Antigravity CLI sign-in output exceeded its limit".into());
        }
        let search_buf = if end {
            format!("{}\n", self.pending)
        } else {
            self.pending.clone()
        };
        if let Some(start) = search_buf.find("https://accounts.google.com/") {
            let rest = &search_buf[start..];
            if let Some(end_idx) = rest.find(|c: char| c.is_whitespace() || c == '\x1b') {
                let raw = &rest[..end_idx];
                let parsed = reqwest::Url::parse(raw).map_err(|_| {
                    "Antigravity CLI returned an invalid authorization URL".to_owned()
                })?;
                let client_id = parsed
                    .query_pairs()
                    .find(|(k, _)| k == "client_id")
                    .map(|(_, v)| v.into_owned());
                let valid_client = match agy_oauth_client_id() {
                    Some(expected) => client_id.as_deref() == Some(expected.as_str()),
                    None => client_id.as_deref().is_some_and(|id| {
                        !id.is_empty()
                            && id.ends_with(".apps.googleusercontent.com")
                            && !id.chars().any(|c| c.is_whitespace() || c.is_control())
                    }),
                };
                if !valid_client {
                    return Err("Antigravity CLI returned an unexpected OAuth client".into());
                }
                return Ok(Some(parsed.to_string()));
            }
        }
        if let Some(nl) = self.pending.rfind('\n') {
            self.pending.drain(..=nl);
        }
        Ok(None)
    }
}

/// Extracts an OAuth authorization code from either a raw code or a callback URL.
pub fn agy_authorization_code(input: &str) -> Result<String, String> {
    let trimmed = input.trim();
    let code = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        reqwest::Url::parse(trimmed)
            .ok()
            .and_then(|u| {
                u.query_pairs()
                    .find(|(k, _)| k == "code")
                    .map(|(_, v)| v.into_owned())
            })
            .unwrap_or_default()
    } else {
        trimmed.to_owned()
    };
    if code.is_empty() || code.contains(['\r', '\n']) {
        return Err("Paste the authorization code or a callback URL containing a code".into());
    }
    Ok(code)
}

/// Parses `agy`'s native consumer token file (`antigravity-cli/antigravity-oauth-token`).
pub fn parse_agy_stored_credentials(value: &Value) -> Result<AgyCredential, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "Antigravity CLI credential data is not a JSON object".to_owned())?;
    if obj.get("auth_method").and_then(Value::as_str) != Some("consumer") {
        return Err(
            "Antigravity CLI requires a consumer OAuth login; sign in with Google again".into(),
        );
    }
    let token = obj
        .get("token")
        .and_then(Value::as_object)
        .ok_or_else(|| "Antigravity CLI did not export a token object".to_owned())?;
    let access = token
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Antigravity CLI did not export a valid access_token".to_owned())?
        .to_owned();
    let refresh = token
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Antigravity CLI did not export a refresh_token".to_owned())?
        .to_owned();
    let expiry_str = token
        .get("expiry")
        .and_then(Value::as_str)
        .ok_or_else(|| "Antigravity CLI did not export a token expiry".to_owned())?;
    let expires_ms = parse_rfc3339_ms(expiry_str)
        .ok_or_else(|| "Antigravity CLI exported an invalid token expiry".to_owned())?;

    let (jwt_email, jwt_sub) = obj
        .get("id_token")
        .and_then(Value::as_str)
        .map(extract_jwt_identity)
        .unwrap_or((None, None));
    let email = jwt_email.or_else(|| {
        obj.get("id_token_email")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    });

    Ok(AgyCredential {
        access,
        refresh,
        expires_ms,
        email,
        account_id: jwt_sub,
    })
}

pub fn export_agy_file_credentials(gemini_dir: &Path) -> Result<Option<AgyCredential>, String> {
    let direct = gemini_dir.join(TOKEN_REL_PATH);
    let file_path = if direct.is_file() {
        Some(direct)
    } else {
        find_oauth_token_file(gemini_dir)
    };
    let Some(path) = file_path else {
        return Ok(None);
    };
        let raw = std::fs::read_to_string(&path)
            .map_err(|_| "Antigravity CLI did not write a token file during sign-in".to_owned())?;
        let val: Value = serde_json::from_str(&raw)
            .map_err(|_| "Antigravity CLI token file is not valid JSON".to_owned())?;
    parse_agy_stored_credentials(&val).map(Some)
}

pub fn export_agy_credentials(gemini_dir: &Path) -> Result<AgyCredential, String> {
    if let Some(cred) = export_agy_file_credentials(gemini_dir)? {
        return Ok(cred);
    }
    // agy 1.5.17 on macOS ignores SSH_TTY and persists the consumer grant in
    // the login keychain (`gemini` / `antigravity`, `go-keyring-base64:` JSON).
    if let Some(secret) = read_macos_keychain_secret() {
        return parse_agy_keychain_credentials(&secret);
    }
    Err("Antigravity CLI did not write a token file during sign-in".to_owned())
}

/// Decodes the `go-keyring-base64:` envelope `agy` writes to the macOS login keychain.
pub fn parse_agy_keychain_credentials(secret: &str) -> Result<AgyCredential, String> {
    let trimmed = secret.trim();
    let encoded = trimmed
        .strip_prefix(KEYCHAIN_SECRET_PREFIX)
        .unwrap_or(trimmed);
    if encoded.is_empty() {
        return Err(
            "Antigravity CLI keychain credential is not a go-keyring payload; sign in again"
                .to_owned(),
        );
    }
    let decoded = decode_b64_std(encoded)
        .or_else(|| decode_b64_url(encoded))
        .ok_or_else(|| {
            "Antigravity CLI keychain credential is not a go-keyring payload; sign in again"
                .to_owned()
        })?;
    let val: Value = serde_json::from_str(&decoded)
        .map_err(|_| "Antigravity CLI keychain credential is not valid JSON".to_owned())?;
    parse_agy_stored_credentials(&val)
}

#[cfg(target_os = "macos")]
fn read_macos_keychain_secret() -> Option<String> {
    let output = std::process::Command::new("security")
        .args([
            "find-generic-password",
            "-s",
            KEYCHAIN_SERVICE,
            "-a",
            KEYCHAIN_ACCOUNT,
            "-w",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

#[cfg(not(target_os = "macos"))]
fn read_macos_keychain_secret() -> Option<String> {
    None
}

fn find_oauth_token_file(dir: &Path) -> Option<std::path::PathBuf> {
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let p = entry.path();
        if p.is_file() {
            if p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with("-oauth-token"))
            {
                return Some(p);
            }
        } else if p.is_dir() {
            if let Some(found) = find_oauth_token_file(&p) {
                return Some(found);
            }
        }
    }
    None
}

pub(super) fn ensure_private_dir(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::fs::DirBuilder;
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "Refusing symlinked agy directory: {}",
                    path.display()
                ));
            }
            if !meta.is_dir() {
                return Err(format!(
                    "Expected directory at {} but found non-directory",
                    path.display()
                ));
            }
        } else {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(path)
                .map_err(|e| format!("Failed to create agy directory {}: {e}", path.display()))?;
        }
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("Failed to set permissions on {}: {e}", path.display()))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(path)
            .map_err(|e| format!("Failed to create agy directory {}: {e}", path.display()))
    }
}

pub(super) fn write_private_file_at(tmp: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut f = opts
        .open(tmp)
        .map_err(|e| format!("Failed to create agy credential temp file: {e}"))?;
    let write_res = (|| -> std::io::Result<()> {
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    drop(f);
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(tmp);
        return Err(format!("Failed to write agy credential: {e}"));
    }
    Ok(())
}

/// Writes an isolated `agy` consumer token file with `0o600` permissions.
pub fn stage_agy_credentials(cred: &AgyCredential, gemini_dir: &Path) -> Result<(), String> {
    let file = gemini_dir.join(TOKEN_REL_PATH);
    ensure_private_dir(gemini_dir)?;
    if let Some(parent) = file.parent() {
        ensure_private_dir(parent)?;
    }
    let payload = json!({
        "token": {
            "access_token": cred.access,
            "token_type": "Bearer",
            "refresh_token": cred.refresh,
            "expiry": format_rfc3339_ms(cred.expires_ms),
        },
        "auth_method": "consumer",
        "id_token_email": cred.email,
    });
    let bytes = serde_json::to_vec(&payload)
        .map_err(|e| format!("Failed to serialize agy credential: {e}"))?;
    static TMP_NONCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nonce = TMP_NONCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = file.with_extension(format!("tmp-{}-{nonce}", std::process::id()));
    write_private_file_at(&tmp, &bytes)?;
    std::fs::rename(&tmp, &file).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("Failed to stage agy credential: {e}")
    })
}

/// Refreshes an expired `agy` consumer OAuth token via Google's token endpoint
/// when OAuth client credentials are configured, or delegates to the managed
/// `agy` CLI binary in an isolated environment otherwise.
pub async fn refresh_agy_credentials(
    client: &Client,
    cred: &AgyCredential,
) -> Result<AgyCredential, String> {
    if cred.refresh.trim().is_empty() {
        return Err("Antigravity CLI credential has no refresh_token".into());
    }
    let (Some(client_id), Some(client_secret)) = (agy_oauth_client_id(), agy_oauth_client_secret())
    else {
        return refresh_agy_credentials_via_agy(client, cred).await;
    };
    let resp = client
        .post("https://oauth2.googleapis.com/token")
        .timeout(Duration::from_secs(30))
        .form(&[
            ("client_id", client_id.as_str()),
            ("client_secret", client_secret.as_str()),
            ("grant_type", "refresh_token"),
            ("refresh_token", cred.refresh.as_str()),
        ])
        .send()
        .await
        .map_err(|e| format!("Antigravity CLI credential refresh failed: {e}"))?;
    let status = resp.status();
    let body: Value = resp.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        let err_code = body.get("error").and_then(Value::as_str).unwrap_or("");
        let safe = matches!(status.as_u16(), 400 | 401)
            && matches!(
                err_code,
                "invalid_grant" | "invalid_client" | "unauthorized_client"
            );
        return Err(if safe {
            format!(
                "Antigravity CLI credential refresh failed: HTTP {} {err_code}",
                status.as_u16()
            )
        } else {
            format!(
                "Antigravity CLI credential refresh failed: HTTP {}",
                status.as_u16()
            )
        });
    }
    let access = body
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "Antigravity CLI refresh returned empty access_token".to_owned())?
        .to_owned();
    let expires_in = body
        .get("expires_in")
        .and_then(Value::as_u64)
        .filter(|&s| s > 0 && s <= 365 * 24 * 60 * 60)
        .ok_or_else(|| "Antigravity CLI refresh returned invalid expires_in".to_owned())?;
    let refresh = body
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map_or_else(|| cred.refresh.clone(), str::to_owned);
    let (next_email, next_sub) = body
        .get("id_token")
        .and_then(Value::as_str)
        .map(extract_jwt_identity)
        .unwrap_or((None, None));
    if identity_changed(cred, next_email.as_deref(), next_sub.as_deref()) {
        return Err("Antigravity CLI credential refresh changed account identity".into());
    }
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let skew = EXPIRY_SKEW_MS.min(expires_in.saturating_mul(100));
    Ok(AgyCredential {
        access,
        refresh,
        expires_ms: now_ms
            .saturating_add(expires_in.saturating_mul(1000))
            .saturating_sub(skew),
        email: next_email.or_else(|| cred.email.clone()),
        account_id: next_sub.or_else(|| cred.account_id.clone()),
    })
}

const REFRESH_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(25);
const REFRESH_EXIT_WAIT: Duration = Duration::from_secs(2);
const MAX_REFRESH_ACP_LINES: usize = 64;
const MAX_REFRESH_ACP_LINE_BYTES: usize = 256 * 1024;
const MAX_REFRESH_ERR_CHARS: usize = 160;
static REFRESH_NONCE: AtomicU64 = AtomicU64::new(0);

struct RefreshTempDirGuard {
    dir: Option<PathBuf>,
}

impl RefreshTempDirGuard {
    async fn cleanup_async(&mut self) {
        if let Some(dir) = self.dir.take() {
            let _ = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(&dir)).await;
        }
    }
}

impl Drop for RefreshTempDirGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.dir.take() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn_blocking(move || {
                    let _ = std::fs::remove_dir_all(&dir);
                });
            } else {
                let _ = std::fs::remove_dir_all(&dir);
            }
        }
    }
}

async fn refresh_agy_credentials_via_agy(
    client: &Client,
    cred: &AgyCredential,
) -> Result<AgyCredential, String> {
    let binary = super::binary::resolve_agy_binary(client).await?;
    refresh_agy_credentials_via_binary(&binary, cred).await
}

async fn refresh_agy_credentials_via_binary(
    binary: &Path,
    cred: &AgyCredential,
) -> Result<AgyCredential, String> {
    let refreshes_root = super::binary::agy_gemini_dir().join("refreshes");
    let nonce = REFRESH_NONCE.fetch_add(1, Ordering::Relaxed);
    let temp_dir = refreshes_root.join(format!("refresh-{}-{nonce}", std::process::id()));
    let home_dir = temp_dir.join("home");
    let gemini_dir = temp_dir.join("gemini");

    let mk_root = refreshes_root.clone();
    let mk_temp = temp_dir.clone();
    let mk_home = home_dir.clone();
    let mk_gemini = gemini_dir.clone();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        ensure_private_dir(&mk_root)?;
        ensure_private_dir(&mk_temp)?;
        ensure_private_dir(&mk_home)?;
        ensure_private_dir(&mk_gemini)?;
        Ok(())
    })
    .await
    .map_err(|e| format!("Failed to prepare agy refresh directories: {e}"))??;

    let mut cleanup = RefreshTempDirGuard {
        dir: Some(temp_dir.clone()),
    };

    // Always stage with `expires_ms = 0` (`expired=true`) so `agy` refreshes
    // proactively even when called within the pre-expiry background window.
    let staged_cred = AgyCredential {
        expires_ms: 0,
        ..cred.clone()
    };
    let stage_dir = gemini_dir.clone();
    tokio::task::spawn_blocking(move || stage_agy_credentials(&staged_cred, &stage_dir))
        .await
        .map_err(|e| format!("Failed to stage agy credential for refresh: {e}"))??;

    let mut cmd = Command::new(binary);
    cmd.args([
        "acp",
        "--gemini-dir",
        &gemini_dir.display().to_string(),
        "--app-data-dir",
        "antigravity-cli",
        "--dangerously-skip-permissions",
        "--disable-telemetry",
        "--include-default-customizations=false",
    ]);
    #[cfg(unix)]
    cmd.args(["--log-file", "/dev/null"]);
    cmd.current_dir(&temp_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in agy_credential_env() {
        cmd.env(k, v);
    }
    cmd.env("HOME", &home_dir)
        .env("XDG_CONFIG_HOME", home_dir.join(".config"))
        .env("XDG_DATA_HOME", home_dir.join(".local/share"));
    #[cfg(windows)]
    cmd.env("USERPROFILE", &home_dir);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to start agy acp for credential refresh: {e}"))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "agy acp refresh stdin unavailable".to_owned())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "agy acp refresh stdout unavailable".to_owned())?;
    let (stderr_tail, stderr_task) = match child.stderr.take() {
        Some(stderr) => {
            let (tail, task) = crate::provider::acp::spawn_stderr_tail(stderr);
            (Some(tail), Some(task))
        }
        None => (None, None),
    };

    let mut reader = BufReader::new(stdout);
    let temp_cwd = temp_dir.display().to_string();
    let session_err = match tokio::time::timeout(REFRESH_HANDSHAKE_TIMEOUT, async {
        let init_req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": 1,
                "clientCapabilities": {},
                "clientInfo": { "name": "slim", "version": env!("CARGO_PKG_VERSION") },
            },
        });
        let mut init_line = init_req.to_string();
        init_line.push('\n');
        if let Err(e) = stdin.write_all(init_line.as_bytes()).await {
            return Some(format!("failed to send initialize ({e})"));
        }
        if let Err(e) = stdin.flush().await {
            return Some(format!("failed to flush initialize ({e})"));
        }

        let mut lines_read = 0usize;
        let init_resp = match wait_for_acp_response(&mut reader, 1, &mut lines_read).await {
            Ok(val) => val,
            Err(err) => return Some(err),
        };
        if let Some(err) = init_resp.get("error").and_then(extract_acp_error) {
            return Some(err);
        }

        let new_req = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/new",
            "params": {
                "cwd": temp_cwd,
                "mcpServers": [],
            },
        });
        let mut new_line = new_req.to_string();
        new_line.push('\n');
        if let Err(e) = stdin.write_all(new_line.as_bytes()).await {
            return Some(format!("failed to send session/new ({e})"));
        }
        if let Err(e) = stdin.flush().await {
            return Some(format!("failed to flush session/new ({e})"));
        }

        let new_resp = match wait_for_acp_response(&mut reader, 2, &mut lines_read).await {
            Ok(val) => val,
            Err(err) => return Some(err),
        };
        new_resp.get("error").and_then(extract_acp_error)
    })
    .await
    {
        Ok(err) => err,
        Err(_) => Some("timed out waiting for agy acp".to_owned()),
    };

    drop(stdin);
    if tokio::time::timeout(Duration::from_millis(500), child.wait())
        .await
        .is_err()
    {
        let _ = child.start_kill();
        let _ = tokio::time::timeout(REFRESH_EXIT_WAIT, child.wait()).await;
    }
    if let Some(task) = stderr_task {
        let _ = tokio::time::timeout(Duration::from_millis(200), task).await;
    }

    let read_dir = gemini_dir.clone();
    let exported = tokio::task::spawn_blocking(move || export_agy_file_credentials(&read_dir))
        .await
        .map_err(|e| format!("Failed to read refreshed agy credential: {e}"));
    cleanup.cleanup_async().await;
    let refreshed_opt = exported??;

    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    if let Some(refreshed) = refreshed_opt {
        if !refreshed.access.trim().is_empty() && refreshed.expires_ms > now_ms {
            if identity_changed(
                cred,
                refreshed.email.as_deref(),
                refreshed.account_id.as_deref(),
            ) {
                return Err("Antigravity CLI credential refresh changed account identity".into());
            }
            let remaining_secs = refreshed.expires_ms.saturating_sub(now_ms) / 1000;
            let skew = EXPIRY_SKEW_MS.min(remaining_secs.saturating_mul(100));
            return Ok(AgyCredential {
                access: refreshed.access,
                refresh: if refreshed.refresh.trim().is_empty() {
                    cred.refresh.clone()
                } else {
                    refreshed.refresh
                },
                expires_ms: refreshed.expires_ms.saturating_sub(skew),
                email: refreshed.email.or_else(|| cred.email.clone()),
                account_id: refreshed.account_id.or_else(|| cred.account_id.clone()),
            });
        }
    }

    if let Some(msg) = session_err {
        let base = format!("Antigravity CLI credential refresh failed: {msg}; sign in again");
        let with_tail = match stderr_tail.as_deref() {
            Some(tail) => crate::provider::acp::append_stderr_tail(base, tail),
            None => base,
        };
        Err(with_tail)
    } else {
        let base = "Antigravity CLI did not persist a refreshed token; sign in again or set SLIM_AGY_OAUTH_CLIENT_ID".to_owned();
        let with_tail = match stderr_tail.as_deref() {
            Some(tail) => crate::provider::acp::append_stderr_tail(base, tail),
            None => base,
        };
        Err(with_tail)
    }
}

async fn wait_for_acp_response<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    expected_id: u64,
    lines_read: &mut usize,
) -> Result<Value, String> {
    while *lines_read < MAX_REFRESH_ACP_LINES {
        *lines_read += 1;
        let Some(line) = read_bounded_acp_line(reader, MAX_REFRESH_ACP_LINE_BYTES).await? else {
            return Err("agy acp exited before responding".to_owned());
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if val.get("id").and_then(Value::as_u64) == Some(expected_id) {
            return Ok(val);
        }
    }
    Err("agy acp exceeded maximum response lines".to_owned())
}

async fn read_bounded_acp_line<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    max_bytes: usize,
) -> Result<Option<String>, String> {
    let mut buf = Vec::new();
    let mut limited = reader.take((max_bytes + 1) as u64);
    let n = limited
        .read_until(b'\n', &mut buf)
        .await
        .map_err(|e| format!("failed to read agy acp output ({e})"))?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > max_bytes {
        return Err("agy acp output line exceeded size limit".to_owned());
    }
    Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
}

fn extract_acp_error(error: &Value) -> Option<String> {
    let raw = error
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| error.as_str())
        .unwrap_or("unknown error");
    Some(sanitize_agy_refresh_error(raw))
}

fn sanitize_agy_refresh_error(raw: &str) -> String {
    let mut cleaned = Vec::new();
    for token in raw.split_whitespace() {
        let lower = token.to_ascii_lowercase();
        if lower.contains("http://")
            || lower.contains("https://")
            || lower.contains("ya29.")
            || lower.contains("1//")
            || lower.contains("access_token")
            || lower.contains("refresh_token")
            || lower.contains("id_token")
            || lower.contains("client_secret")
            || lower == "bearer"
        {
            cleaned.push("[redacted]");
            continue;
        }
        cleaned.push(token);
    }
    let joined = cleaned.join(" ");
    let trimmed = joined.trim();
    if trimmed.is_empty() {
        return "unknown error".to_owned();
    }
    let mut chars = trimmed.chars();
    let head: String = chars.by_ref().take(MAX_REFRESH_ERR_CHARS).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

/// Whether a refreshed token names another account than `cred`. Callers that
/// store a single identity keep the login's e-mail or, without one, its
/// account id, in either field: each is checked against the token's identity
/// of its own kind, never an e-mail against a `sub`.
fn identity_changed(
    cred: &AgyCredential,
    next_email: Option<&str>,
    next_sub: Option<&str>,
) -> bool {
    [cred.account_id.as_deref(), cred.email.as_deref()]
        .into_iter()
        .flatten()
        .filter(|known| !known.is_empty())
        .any(|known| match (known.contains('@'), next_email, next_sub) {
            (true, Some(email), _) => !known.eq_ignore_ascii_case(email),
            (false, _, Some(sub)) => known != sub,
            _ => false,
        })
}

fn extract_jwt_identity(jwt: &str) -> (Option<String>, Option<String>) {
    let mut parts = jwt.split('.');
    let _header = parts.next();
    let Some(payload_b64) = parts.next() else {
        return (None, None);
    };
    let Some(decoded) = super::super::base64::decode_base64_url_utf8(payload_b64) else {
        return (None, None);
    };
    let Ok(val) = serde_json::from_str::<Value>(&decoded) else {
        return (None, None);
    };
    let email = val
        .get("email")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let sub = val
        .get("sub")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    (email, sub)
}

fn decode_b64_std(s: &str) -> Option<String> {
    super::super::base64::decode_base64_std_utf8(s)
}

fn decode_b64_url(s: &str) -> Option<String> {
    super::super::base64::decode_base64_url_utf8(s)
}

/// Parses RFC-3339 timestamps (`YYYY-MM-DDTHH:MM:SS(.frac)?(Z|±HH:MM)`) into Unix ms.
pub(crate) fn parse_rfc3339_ms(s: &str) -> Option<u64> {
    let s = s.trim();
    let (date, rest) = s.split_once('T').or_else(|| s.split_once('t'))?;
    let mut d = date.split('-');
    let year: i64 = d.next()?.parse().ok()?;
    let month: u32 = d.next()?.parse().ok()?;
    let day: u32 = d.next()?.parse().ok()?;
    let (time_part, offset_secs): (&str, i64) =
        if let Some(t) = rest.strip_suffix('Z').or_else(|| rest.strip_suffix('z')) {
        (t, 0)
    } else if let Some((t, tz)) = rest.rsplit_once('+') {
        (t, parse_tz_offset_secs(tz)?)
    } else if let Some((t, tz)) = rest.rsplit_once('-') {
        (t, -parse_tz_offset_secs(tz)?)
    } else {
        return None;
    };
    let (hms, frac) = time_part
        .split_once('.')
        .map_or((time_part, ""), |(a, b)| (a, b));
    let mut t = hms.split(':');
    let hour: u64 = t.next()?.parse().ok()?;
    let min: u64 = t.next()?.parse().ok()?;
    let sec: u64 = t.next()?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 60 {
        return None;
    }
    let days = days_from_civil(year, month, day)?;
    let ms: u64 = if frac.is_empty() {
        0
    } else {
        let mut digits = frac.bytes().take(3).collect::<Vec<_>>();
        while digits.len() < 3 {
            digits.push(b'0');
        }
        std::str::from_utf8(&digits).ok()?.parse().ok()?
    };
    let local_secs =
        i64::try_from(days.checked_mul(86_400)? + hour * 3600 + min * 60 + sec).ok()?;
    let utc_secs = u64::try_from(local_secs.checked_sub(offset_secs)?).ok()?;
    Some(utc_secs.saturating_mul(1000).saturating_add(ms))
}

fn parse_tz_offset_secs(tz: &str) -> Option<i64> {
    let (h, m) = tz.split_once(':')?;
    let hours: i64 = h.parse().ok()?;
    let mins: i64 = m.parse().ok()?;
    if !(0..=23).contains(&hours) || !(0..=59).contains(&mins) {
        return None;
    }
    Some(hours * 3600 + mins * 60)
}

/// Formats Unix milliseconds as `YYYY-MM-DDTHH:MM:SSZ`, clamping huge
/// placeholder expiries to a valid 4-digit year (`9999-12-31T23:59:59Z`).
pub(crate) fn format_rfc3339_ms(ms: u64) -> String {
    let secs = ms.min(MAX_RFC3339_MS) / 1000;
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
}

fn days_from_civil(y: i64, m: u32, d: u32) -> Option<u64> {
    let y = y - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = i64::from(m) + if m > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days).ok()
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let y = y + i64::from(m <= 2);
    (y, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn credential(email: Option<&str>, account_id: Option<&str>) -> AgyCredential {
        AgyCredential {
            access: "ya29.test".into(),
            refresh: "1//ref".into(),
            expires_ms: 0,
            email: email.map(str::to_owned),
            account_id: account_id.map(str::to_owned),
        }
    }

    #[test]
    fn refresh_of_the_same_account_keeps_its_identity() {
        // The CLI stores the login's e-mail and passes it in both fields.
        let stored = credential(Some("dev@example.com"), Some("dev@example.com"));
        assert!(!identity_changed(
            &stored,
            Some("Dev@Example.com"),
            Some("1093")
        ));
        // An e-mail is never compared with the token's `sub`.
        assert!(!identity_changed(&stored, None, Some("1093")));
        let by_sub = credential(None, Some("1093"));
        assert!(!identity_changed(
            &by_sub,
            Some("dev@example.com"),
            Some("1093")
        ));
        // Nothing known, or a token without identity, cannot contradict.
        assert!(!identity_changed(
            &credential(None, None),
            Some("x@example.com"),
            Some("7")
        ));
        assert!(!identity_changed(
            &credential(Some(""), Some("")),
            None,
            Some("7")
        ));
        assert!(!identity_changed(&stored, None, None));
    }

    #[test]
    fn refresh_into_another_account_is_detected() {
        let stored = credential(Some("dev@example.com"), Some("dev@example.com"));
        assert!(identity_changed(
            &stored,
            Some("other@example.com"),
            Some("1093")
        ));
        let by_sub = credential(None, Some("1093"));
        assert!(identity_changed(
            &by_sub,
            Some("dev@example.com"),
            Some("2204")
        ));
        let both = credential(Some("dev@example.com"), Some("1093"));
        assert!(identity_changed(
            &both,
            Some("dev@example.com"),
            Some("2204")
        ));
        assert!(identity_changed(
            &both,
            Some("other@example.com"),
            Some("1093")
        ));
    }

    #[test]
    fn credential_key_stays_stable_across_sub_addition_and_distinguishes_raw_tokens() {
        let pre = credential(Some("Dev@Example.com"), None);
        let refreshed = credential(Some("dev@example.com"), Some("1093"));
        assert_eq!(agy_credential_key(&pre), agy_credential_key(&refreshed));

        let mut tok_a = credential(None, None);
        tok_a.refresh.clear();
        tok_a.access = "ya29.alpha".into();
        let mut tok_b = tok_a.clone();
        tok_b.access = "ya29.beta".into();
        assert_ne!(agy_credential_key(&tok_a), agy_credential_key(&tok_b));
        assert_eq!(format_rfc3339_ms(u64::MAX / 2), "9999-12-31T23:59:59Z");
    }

    #[cfg(unix)]
    struct TestTempDir(PathBuf);

    #[cfg(unix)]
    impl TestTempDir {
        fn new(label: &str) -> Self {
            static TEST_NONCE: AtomicU64 = AtomicU64::new(0);
            let nonce = TEST_NONCE.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "slim-agy-refresh-test-{label}-{}-{nonce}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    #[cfg(unix)]
    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    fn write_fake_agy_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\nset -eu\n{body}")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refresh_via_binary_isolates_home_forces_expiry_and_reads_refreshed_token() {
        let tmp = TestTempDir::new("ok");
        let real_home = std::env::var("HOME").unwrap_or_default();
        let observed_home = tmp.path().join("observed-home");
        let observed_ssh = tmp.path().join("observed-ssh");
        let observed_staged_expiry = tmp.path().join("observed-expiry");
        let future_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
            + 3_600_000;
        let future_rfc3339 = format_rfc3339_ms(future_ms);

        let script = write_fake_agy_script(
            tmp.path(),
            "fake-agy.sh",
            &format!(
                r#"gdir=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --gemini-dir) gdir="$2"; shift 2 ;;
    *) shift ;;
  esac
done
printf '%s' "$HOME" > "{obs_home}"
printf '%s' "${{SSH_TTY:-}}" > "{obs_ssh}"
cat "$gdir/antigravity-cli/antigravity-oauth-token" > "{obs_exp}"
IFS= read -r _init
printf '{{"jsonrpc":"2.0","result":{{"protocolVersion":1}},"id":1}}\n'
IFS= read -r _new
cat > "$gdir/antigravity-cli/antigravity-oauth-token" << 'EOF'
{{"token":{{"access_token":"ya29.fresh-access","token_type":"Bearer","refresh_token":"1//rotated-refresh","expiry":"{expiry}"}},"auth_method":"consumer","id_token_email":"dev@example.com"}}
EOF
printf '{{"jsonrpc":"2.0","result":{{"sessionId":"s-1"}},"id":2}}\n'
"#,
                obs_home = observed_home.display(),
                obs_ssh = observed_ssh.display(),
                obs_exp = observed_staged_expiry.display(),
                expiry = future_rfc3339,
            ),
        );

        let initial = AgyCredential {
            access: "ya29.old".into(),
            refresh: "1//old-refresh".into(),
            expires_ms: future_ms,
            email: Some("dev@example.com".into()),
            account_id: Some("1093".into()),
        };
        let refreshed = refresh_agy_credentials_via_binary(&script, &initial)
            .await
            .expect("binary refresh should succeed");

        assert_eq!(refreshed.access, "ya29.fresh-access");
        assert_eq!(refreshed.refresh, "1//rotated-refresh");
        assert_eq!(refreshed.email.as_deref(), Some("dev@example.com"));
        assert_eq!(refreshed.account_id.as_deref(), Some("1093"));
        assert!(
            refreshed.expires_ms
                > SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as u64
        );

        let home_used = std::fs::read_to_string(&observed_home).unwrap();
        assert_ne!(home_used, real_home);
        assert!(home_used.ends_with("/home"));
        assert_eq!(
            std::fs::read_to_string(&observed_ssh).unwrap(),
            "slim-agy-file-auth"
        );
        let staged_raw = std::fs::read_to_string(&observed_staged_expiry).unwrap();
        let staged_val: Value = serde_json::from_str(&staged_raw).unwrap();
        assert_eq!(
            staged_val.pointer("/token/expiry").and_then(Value::as_str),
            Some("1970-01-01T00:00:00Z")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refresh_via_binary_rejects_identity_change() {
        let tmp = TestTempDir::new("identity");
        let future_rfc3339 = format_rfc3339_ms(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64
                + 3_600_000,
        );
        let script = write_fake_agy_script(
            tmp.path(),
            "fake-agy-other-user.sh",
            &format!(
                r#"gdir=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --gemini-dir) gdir="$2"; shift 2 ;;
    *) shift ;;
  esac
done
IFS= read -r _init
printf '{{"jsonrpc":"2.0","result":{{"protocolVersion":1}},"id":1}}\n'
IFS= read -r _new
cat > "$gdir/antigravity-cli/antigravity-oauth-token" << 'EOF'
{{"token":{{"access_token":"ya29.fresh","token_type":"Bearer","refresh_token":"1//ref","expiry":"{expiry}"}},"auth_method":"consumer","id_token_email":"other@example.com"}}
EOF
printf '{{"jsonrpc":"2.0","result":{{"sessionId":"s-1"}},"id":2}}\n'
"#,
                expiry = future_rfc3339,
            ),
        );

        let initial = credential(Some("dev@example.com"), Some("dev@example.com"));
        let err = refresh_agy_credentials_via_binary(&script, &initial)
            .await
            .unwrap_err();
        assert!(
            err.contains("changed account identity"),
            "unexpected error: {err}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refresh_via_binary_surfaces_auth_required_without_reading_keychain() {
        let tmp = TestTempDir::new("auth-req");
        let script = write_fake_agy_script(
            tmp.path(),
            "fake-agy-auth-required.sh",
            r#"IFS= read -r _init
printf '{"jsonrpc":"2.0","result":{"protocolVersion":1},"id":1}\n'
IFS= read -r _new
printf '{"jsonrpc":"2.0","error":{"code":-32000,"message":"Authentication required"},"id":2}\n'
"#,
        );

        let initial = credential(Some("dev@example.com"), Some("dev@example.com"));
        let err = refresh_agy_credentials_via_binary(&script, &initial)
            .await
            .unwrap_err();
        assert!(
            err.contains("Authentication required"),
            "unexpected error: {err}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refresh_via_binary_fails_when_session_succeeds_without_persisting_token() {
        let tmp = TestTempDir::new("no-token");
        let script = write_fake_agy_script(
            tmp.path(),
            "fake-agy-no-token.sh",
            r#"IFS= read -r _init
printf '{"jsonrpc":"2.0","result":{"protocolVersion":1},"id":1}\n'
IFS= read -r _new
printf '{"jsonrpc":"2.0","result":{"sessionId":"s-1"},"id":2}\n'
"#,
        );

        let initial = credential(Some("dev@example.com"), Some("dev@example.com"));
        let err = refresh_agy_credentials_via_binary(&script, &initial)
            .await
            .unwrap_err();
        assert!(
            err.contains("did not persist a refreshed token"),
            "unexpected error: {err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn stage_credentials_enforces_private_modes_and_rejects_symlinks() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let tmp = TestTempDir::new("perms-symlink");
        let gemini_dir = tmp.path().join("gemini");
        std::fs::create_dir(&gemini_dir).unwrap();
        std::fs::set_permissions(&gemini_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cred = credential(Some("dev@example.com"), Some("1093"));
        stage_agy_credentials(&cred, &gemini_dir).expect("stage credentials");
        let token_file = gemini_dir.join(TOKEN_REL_PATH);
        let parent_dir = token_file.parent().unwrap();

        assert_eq!(
            std::fs::metadata(&gemini_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(parent_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&token_file).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // Symlinked directory must be refused without altering target permissions.
        let target_dir = tmp.path().join("target-dir");
        std::fs::create_dir(&target_dir).unwrap();
        std::fs::set_permissions(&target_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let link_dir = tmp.path().join("link-dir");
        symlink(&target_dir, &link_dir).unwrap();
        assert!(stage_agy_credentials(&cred, &link_dir).is_err());
        assert_eq!(
            std::fs::metadata(&target_dir).unwrap().permissions().mode() & 0o777,
            0o755
        );

        // Symlinked temp file path must be refused without overwriting target file.
        let target_file = tmp.path().join("target-file");
        std::fs::write(&target_file, b"original").unwrap();
        let link_file = tmp.path().join("token.tmp");
        symlink(&target_file, &link_file).unwrap();
        assert!(write_private_file_at(&link_file, b"secret").is_err());
        assert_eq!(std::fs::read(&target_file).unwrap(), b"original");
    }
}
