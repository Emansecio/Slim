use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot, watch};

use slim_core::provider::{
    agy_authorization_code, agy_credential_env, agy_gemini_dir, export_agy_credentials,
    refresh_agy_credentials, resolve_agy_binary, AgyAuthUrlParser, AgyCredential,
};

use super::browser::{open_async, BrowserLauncher};
use super::{wait_cancelled, OAuthCredential, OAuthError, OAuthProgress};

const START_TIMEOUT: Duration = Duration::from_secs(60);
const LOGIN_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const FINISH_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_DIAG_BYTES: usize = 2048;
const MAX_DIAG_SUMMARY_CHARS: usize = 240;
static LOGIN_NONCE: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
struct DiagBuffer {
    raw: String,
}

impl DiagBuffer {
    fn push(&mut self, chunk: &str) {
        if self.raw.len() >= MAX_DIAG_BYTES || chunk.is_empty() {
            return;
        }
        let remaining = MAX_DIAG_BYTES - self.raw.len();
        if chunk.len() <= remaining {
            self.raw.push_str(chunk);
        } else {
            let mut end = remaining;
            while end > 0 && !chunk.is_char_boundary(end) {
                end -= 1;
            }
            self.raw.push_str(&chunk[..end]);
        }
    }

    fn summary(&self) -> Option<String> {
        let mut parts = Vec::new();
        for line in self.raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || is_boilerplate_or_sensitive(trimmed) {
                continue;
            }
            parts.push(trimmed);
        }
        if parts.is_empty() {
            return None;
        }
        let joined = parts.join(" | ");
        Some(truncate_chars(&joined, MAX_DIAG_SUMMARY_CHARS))
    }
}

fn is_boilerplate_or_sensitive(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("open this link in a browser")
        || lower.contains("then paste the authorization code")
        || lower.contains("https://accounts.google.com/")
        || lower.contains("code=")
        || lower.contains("access_token")
        || lower.contains("refresh_token")
        || lower.contains("id_token")
        || lower.contains("ya29.")
        || lower.contains("bearer ")
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

struct LoginCleanup {
    temp_dir: Option<PathBuf>,
    readers: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for LoginCleanup {
    fn drop(&mut self) {
        for reader in self.readers.drain(..) {
            reader.abort();
        }
        if let Some(dir) = self.temp_dir.take() {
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

fn ensure_private_dir(path: &Path, label: &str) -> Result<(), OAuthError> {
    #[cfg(unix)]
    {
        use std::fs::DirBuilder;
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            if meta.file_type().is_symlink() {
                return Err(OAuthError::Store(format!(
                    "Refusing symlinked {label}: {}",
                    path.display()
                )));
            }
            if !meta.is_dir() {
                return Err(OAuthError::Store(format!(
                    "Expected directory for {label}: {}",
                    path.display()
                )));
            }
        } else {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(path)
                .map_err(|e| OAuthError::Store(format!("Failed to create {label}: {e}")))?;
        }
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| OAuthError::Store(format!("Failed to set permissions on {label}: {e}")))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(path)
            .map_err(|e| OAuthError::Store(format!("Failed to create {label}: {e}")))
    }
}

pub async fn login(
    client: &reqwest::Client,
    browser: Arc<dyn BrowserLauncher>,
    progress: &mpsc::UnboundedSender<OAuthProgress>,
    mut cancel: watch::Receiver<bool>,
    manual_code_rx: oneshot::Receiver<String>,
) -> Result<OAuthCredential, OAuthError> {
    if *cancel.borrow() {
        return Err(OAuthError::Cancelled);
    }
    let _ = progress.send(OAuthProgress::Message(
        "Preparing Antigravity CLI (agy)…".into(),
    ));
    let binary = tokio::select! {
        res = resolve_agy_binary(client) => res.map_err(OAuthError::Transport)?,
        _ = wait_cancelled(&mut cancel) => return Err(OAuthError::Cancelled),
    };

    let temp_dir = tokio::task::spawn_blocking(|| {
        let logins_root = agy_gemini_dir().join("logins");
        ensure_private_dir(&logins_root, "agy login dir")?;
        let nonce = LOGIN_NONCE.fetch_add(1, Ordering::Relaxed);
        let temp_dir = logins_root.join(format!("login-{}-{nonce}", std::process::id()));
        ensure_private_dir(&temp_dir, "temp agy login dir")?;
        Ok::<_, OAuthError>(temp_dir)
    })
    .await
    .map_err(|e| OAuthError::Store(format!("agy login dir task failed: {e}")))??;

    let mut cleanup = LoginCleanup {
        temp_dir: Some(temp_dir.clone()),
        readers: Vec::new(),
    };
    let result = run_agy_login(
        &binary,
        &temp_dir,
        browser,
        progress,
        &mut cancel,
        manual_code_rx,
        &mut cleanup.readers,
    )
    .await;
    for reader in cleanup.readers.drain(..) {
        reader.abort();
    }
    if let Some(dir) = cleanup.temp_dir.take() {
        let _ = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(&dir)).await;
    }
    result
}

async fn run_agy_login(
    binary: &Path,
    temp_dir: &Path,
    browser: Arc<dyn BrowserLauncher>,
    progress: &mpsc::UnboundedSender<OAuthProgress>,
    cancel: &mut watch::Receiver<bool>,
    manual_code_rx: oneshot::Receiver<String>,
    readers: &mut Vec<tokio::task::JoinHandle<()>>,
) -> Result<OAuthCredential, OAuthError> {
    // Isolate HOME/XDG state so an active desktop unified Google session or OS
    // keychain does not cause `agy acp --login` to abort without printing a URL.
    let home_dir = temp_dir.join("home");
    let mk_home = home_dir.clone();
    tokio::task::spawn_blocking(move || {
        ensure_private_dir(&mk_home, "isolated agy HOME")?;
        Ok::<_, OAuthError>(())
    })
    .await
    .map_err(|e| OAuthError::Store(format!("agy isolated HOME task failed: {e}")))??;

    let mut cmd = Command::new(binary);
    cmd.args([
        "acp",
        "--login",
        "--gemini-dir",
        &temp_dir.display().to_string(),
        "--app-data-dir",
        "antigravity-cli",
    ])
    .env("HOME", &home_dir)
    .env("XDG_CONFIG_HOME", home_dir.join(".config"))
    .env("XDG_DATA_HOME", home_dir.join(".local/share"))
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);
    #[cfg(windows)]
    cmd.env("USERPROFILE", &home_dir);
    for (k, v) in agy_credential_env() {
        cmd.env(k, v);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| OAuthError::Transport(format!("Failed to start agy acp --login: {e}")))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| OAuthError::Transport("agy login stdin unavailable".into()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| OAuthError::Transport("agy login stdout unavailable".into()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| OAuthError::Transport("agy login stderr unavailable".into()))?;

    let (url_tx, url_rx) = oneshot::channel::<Result<String, String>>();
    let url_tx = Arc::new(tokio::sync::Mutex::new(Some(url_tx)));
    let diag = Arc::new(Mutex::new(DiagBuffer::default()));
    readers.push(spawn_url_reader(
        stdout,
        Arc::clone(&url_tx),
        Arc::clone(&diag),
    ));
    // Move the last `url_tx` handle into the second reader so `url_rx` closes
    // immediately on EOF instead of hanging until START_TIMEOUT.
    readers.push(spawn_url_reader(stderr, url_tx, Arc::clone(&diag)));

    let url = tokio::select! {
        res = tokio::time::timeout(START_TIMEOUT, url_rx) => {
            match res {
                Ok(Ok(Ok(u))) => u,
                Ok(Ok(Err(msg))) => {
                    let _ = child.kill().await;
                    return Err(OAuthError::InvalidResponse(msg));
                }
                Ok(Err(_)) => {
                    let _ = tokio::time::timeout(Duration::from_millis(200), child.wait()).await;
                    let _ = child.kill().await;
                    let detail = diag.lock().unwrap_or_else(|e| e.into_inner()).summary();
                    let message = match detail {
                        Some(d) => format!("Antigravity CLI did not produce an authorization URL: {d}"),
                        None => "Antigravity CLI did not produce an authorization URL".into(),
                    };
                    return Err(OAuthError::InvalidResponse(message));
                }
                Err(_) => {
                    let _ = child.kill().await;
                    return Err(OAuthError::Timeout);
                }
            }
        }
        _ = wait_cancelled(cancel) => {
            let _ = child.kill().await;
            return Err(OAuthError::Cancelled);
        }
    };

    let _ = progress.send(OAuthProgress::AuthUrl {
        url: url.clone(),
        user_code: Some("__MANUAL_CODE__".into()),
    });
    let _ = open_async(browser, url.clone()).await;

    let raw_input = tokio::select! {
        res = tokio::time::timeout(LOGIN_TIMEOUT, manual_code_rx) => {
            match res {
                Ok(Ok(code)) => code,
                Ok(Err(_)) => {
                    let _ = child.kill().await;
                    return Err(OAuthError::Cancelled);
                }
                Err(_) => {
                    let _ = child.kill().await;
                    return Err(OAuthError::Timeout);
                }
            }
        }
        _ = wait_cancelled(cancel) => {
            let _ = child.kill().await;
            return Err(OAuthError::Cancelled);
        }
    };

    let code = match agy_authorization_code(&raw_input) {
        Ok(c) => c,
        Err(msg) => {
            let _ = child.kill().await;
            return Err(OAuthError::InvalidResponse(msg));
        }
    };
    let _ = progress.send(OAuthProgress::Message(
        "Finishing Antigravity CLI sign-in…".into(),
    ));
    let _ = stdin.write_all(format!("{code}\n").as_bytes()).await;
    let _ = stdin.shutdown().await;
    drop(stdin);

    let status = tokio::select! {
        res = tokio::time::timeout(FINISH_TIMEOUT, child.wait()) => {
            match res {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => return Err(OAuthError::Transport(format!("agy login wait failed: {e}"))),
                Err(_) => {
                    let _ = child.kill().await;
                    return Err(OAuthError::Timeout);
                }
            }
        }
        _ = wait_cancelled(cancel) => {
            let _ = child.kill().await;
            return Err(OAuthError::Cancelled);
        }
    };
    if !status.success() {
        for reader in readers.drain(..) {
            let _ = tokio::time::timeout(Duration::from_millis(50), reader).await;
        }
        let detail = diag.lock().unwrap_or_else(|e| e.into_inner()).summary();
        let message = match detail {
            Some(d) => format!("Antigravity CLI sign-in failed ({d}); please try signing in again"),
            None => "Antigravity CLI sign-in failed; please try signing in again".into(),
        };
        return Err(OAuthError::InvalidResponse(message));
    }

    let export_dir = temp_dir.to_path_buf();
    let exported = tokio::task::spawn_blocking(move || export_agy_credentials(&export_dir))
        .await
        .map_err(|e| OAuthError::InvalidResponse(format!("Antigravity credential export task failed: {e}")))?
        .map_err(OAuthError::InvalidResponse)?;
    Ok(OAuthCredential {
        access: exported.access,
        refresh: exported.refresh,
        expires: exported.expires_ms,
        account_id: exported.email.or(exported.account_id),
    })
}

fn spawn_url_reader<R: tokio::io::AsyncRead + Unpin + Send + 'static>(
    mut reader: R,
    tx: Arc<tokio::sync::Mutex<Option<oneshot::Sender<Result<String, String>>>>>,
    diag: Arc<Mutex<DiagBuffer>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut parser = AgyAuthUrlParser::default();
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf).await {
                Ok(0) => {
                    if let Ok(Some(url)) = parser.push("", true) {
                        if let Some(sender) = tx.lock().await.take() {
                            let _ = sender.send(Ok(url));
                        }
                    }
                    break;
                }
                Ok(n) => {
                    let chunk = String::from_utf8_lossy(&buf[..n]);
                    diag.lock().unwrap_or_else(|e| e.into_inner()).push(&chunk);
                    match parser.push(&chunk, false) {
                        Ok(Some(url)) => {
                            if let Some(sender) = tx.lock().await.take() {
                                let _ = sender.send(Ok(url));
                            }
                        }
                        Ok(None) => {}
                        Err(err) => {
                            if let Some(sender) = tx.lock().await.take() {
                                let _ = sender.send(Err(err));
                            }
                            break;
                        }
                    }
                }
                Err(_) => break,
            }
        }
    })
}

pub async fn refresh_with_dispatch(
    client: &reqwest::Client,
    credential: &OAuthCredential,
    on_dispatch: impl FnOnce() -> Result<(), OAuthError> + Send,
) -> Result<OAuthCredential, OAuthError> {
    let is_email = credential
        .account_id
        .as_deref()
        .is_some_and(|s| s.contains('@'));
    let agy = AgyCredential {
        access: credential.access.clone(),
        refresh: credential.refresh.clone(),
        expires_ms: credential.expires,
        email: is_email.then(|| credential.account_id.clone()).flatten(),
        account_id: (!is_email).then(|| credential.account_id.clone()).flatten(),
    };
    on_dispatch()?;
    let refreshed = refresh_agy_credentials(client, &agy)
        .await
        .map_err(map_agy_refresh_error)?;
    Ok(OAuthCredential {
        access: refreshed.access,
        refresh: refreshed.refresh,
        expires: refreshed.expires_ms,
        account_id: refreshed
            .email
            .or(refreshed.account_id)
            .or_else(|| credential.account_id.clone()),
    })
}

fn map_agy_refresh_error(err: String) -> OAuthError {
    if err.contains("timed out") {
        OAuthError::Timeout
    } else if err.contains("Failed to start")
        || err.contains("Failed to resolve")
        || err.contains("HTTP 5")
        || err.contains("error sending request")
        || err.contains("connect")
    {
        OAuthError::Transport(err)
    } else {
        OAuthError::InvalidResponse(err)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn ensure_private_dir_tightens_mode_and_rejects_symlinks() {
        let base = std::env::temp_dir().join(format!(
            "slim-oauth-agy-dir-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let created = base.join("fresh");
        ensure_private_dir(&created, "fresh dir").expect("create private dir");
        assert_eq!(
            std::fs::metadata(&created).unwrap().permissions().mode() & 0o777,
            0o700
        );

        let existing = base.join("existing");
        std::fs::create_dir(&existing).unwrap();
        std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o755)).unwrap();
        ensure_private_dir(&existing, "existing dir").expect("tighten dir");
        assert_eq!(
            std::fs::metadata(&existing).unwrap().permissions().mode() & 0o777,
            0o700
        );

        let target = base.join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
        let link = base.join("link");
        symlink(&target, &link).unwrap();
        assert!(ensure_private_dir(&link, "linked dir").is_err());
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o755
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}

