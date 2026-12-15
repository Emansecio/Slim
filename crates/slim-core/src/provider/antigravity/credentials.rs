//! Isolated `agy` consumer OAuth credentials: URL parsing, export from a
//! temporary login directory, staging into a per-account `--gemini-dir`, and
//! OAuth2 refresh.

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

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
                let parsed = reqwest::Url::parse(raw)
                    .map_err(|_| "Antigravity CLI returned an invalid authorization URL".to_owned())?;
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

pub fn export_agy_credentials(gemini_dir: &Path) -> Result<AgyCredential, String> {
    let direct = gemini_dir.join(TOKEN_REL_PATH);
    let file_path = if direct.is_file() {
        Some(direct)
    } else {
        find_oauth_token_file(gemini_dir)
    };
    if let Some(path) = file_path {
        let raw = std::fs::read_to_string(&path)
            .map_err(|_| "Antigravity CLI did not write a token file during sign-in".to_owned())?;
        let val: Value = serde_json::from_str(&raw)
            .map_err(|_| "Antigravity CLI token file is not valid JSON".to_owned())?;
        return parse_agy_stored_credentials(&val);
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

/// Writes an isolated `agy` consumer token file with `0o600` permissions.
pub fn stage_agy_credentials(cred: &AgyCredential, gemini_dir: &Path) -> Result<(), String> {
    let file = gemini_dir.join(TOKEN_REL_PATH);
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create agy credential directory: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(gemini_dir, std::fs::Permissions::from_mode(0o700));
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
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
    std::fs::write(&tmp, &bytes).map_err(|e| format!("Failed to write agy credential: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, &file).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("Failed to stage agy credential: {e}")
    })
}

/// Refreshes an expired `agy` consumer OAuth token via Google's token endpoint.
pub async fn refresh_agy_credentials(
    client: &Client,
    cred: &AgyCredential,
) -> Result<AgyCredential, String> {
    if cred.refresh.trim().is_empty() {
        return Err("Antigravity CLI credential has no refresh_token".into());
    }
    let client_id = agy_oauth_client_id().ok_or_else(|| {
        "Antigravity OAuth client id not configured; set SLIM_AGY_OAUTH_CLIENT_ID".to_owned()
    })?;
    let client_secret = agy_oauth_client_secret().ok_or_else(|| {
        "Antigravity OAuth client secret not configured; set SLIM_AGY_OAUTH_CLIENT_SECRET"
            .to_owned()
    })?;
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

/// Whether a refreshed token names another account than `cred`. Callers that
/// store a single identity keep the login's e-mail or, without one, its
/// account id, in either field: each is checked against the token's identity
/// of its own kind, never an e-mail against a `sub`.
fn identity_changed(cred: &AgyCredential, next_email: Option<&str>, next_sub: Option<&str>) -> bool {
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
    let Some(decoded) = decode_b64_url(payload_b64) else {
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
    decode_b64_bytes(s, false).and_then(|b| String::from_utf8(b).ok())
}

fn decode_b64_url(s: &str) -> Option<String> {
    decode_b64_bytes(s, true).and_then(|b| String::from_utf8(b).ok())
}

fn decode_b64_bytes(input: &str, url_safe: bool) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf = 0u32;
    let mut bits = 0u8;
    for b in input.bytes() {
        if b == b'=' || b.is_ascii_whitespace() {
            continue;
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' if !url_safe => 62,
            b'/' if !url_safe => 63,
            b'-' if url_safe => 62,
            b'_' if url_safe => 63,
            _ => return None,
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
            buf &= (1u32 << bits) - 1;
        }
    }
    Some(out)
}

/// Parses RFC-3339 timestamps (`YYYY-MM-DDTHH:MM:SS(.frac)?(Z|±HH:MM)`) into Unix ms.
pub(crate) fn parse_rfc3339_ms(s: &str) -> Option<u64> {
    let s = s.trim();
    let (date, rest) = s.split_once('T').or_else(|| s.split_once('t'))?;
    let mut d = date.split('-');
    let year: i64 = d.next()?.parse().ok()?;
    let month: u32 = d.next()?.parse().ok()?;
    let day: u32 = d.next()?.parse().ok()?;
    let (time_part, offset_secs): (&str, i64) = if let Some(t) =
        rest.strip_suffix('Z').or_else(|| rest.strip_suffix('z'))
    {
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
    let local_secs = i64::try_from(days.checked_mul(86_400)? + hour * 3600 + min * 60 + sec).ok()?;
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
        assert!(!identity_changed(&stored, Some("Dev@Example.com"), Some("1093")));
        // An e-mail is never compared with the token's `sub`.
        assert!(!identity_changed(&stored, None, Some("1093")));
        let by_sub = credential(None, Some("1093"));
        assert!(!identity_changed(&by_sub, Some("dev@example.com"), Some("1093")));
        // Nothing known, or a token without identity, cannot contradict.
        assert!(!identity_changed(&credential(None, None), Some("x@example.com"), Some("7")));
        assert!(!identity_changed(&credential(Some(""), Some("")), None, Some("7")));
        assert!(!identity_changed(&stored, None, None));
    }

    #[test]
    fn refresh_into_another_account_is_detected() {
        let stored = credential(Some("dev@example.com"), Some("dev@example.com"));
        assert!(identity_changed(&stored, Some("other@example.com"), Some("1093")));
        let by_sub = credential(None, Some("1093"));
        assert!(identity_changed(&by_sub, Some("dev@example.com"), Some("2204")));
        let both = credential(Some("dev@example.com"), Some("1093"));
        assert!(identity_changed(&both, Some("dev@example.com"), Some("2204")));
        assert!(identity_changed(&both, Some("other@example.com"), Some("1093")));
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
}
