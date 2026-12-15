use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot, watch};

use slim_core::provider::{
    agy_authorization_code, agy_credential_env, agy_gemini_dir, export_agy_credentials,
    refresh_agy_credentials, resolve_agy_binary, AgyAuthUrlParser, AgyCredential,
};

use super::browser::{open_async, BrowserLauncher};
use super::{OAuthCredential, OAuthError, OAuthProgress};

const START_TIMEOUT: Duration = Duration::from_secs(60);
const LOGIN_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const FINISH_TIMEOUT: Duration = Duration::from_secs(60);
static LOGIN_NONCE: AtomicU64 = AtomicU64::new(1);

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
        "Preparando o Antigravity CLI (agy)…".into(),
    ));
    let binary = tokio::select! {
        res = resolve_agy_binary(client) => res.map_err(OAuthError::Transport)?,
        _ = wait_cancelled(&mut cancel) => return Err(OAuthError::Cancelled),
    };

    let temp_dir = tokio::task::spawn_blocking(|| {
        let logins_root = agy_gemini_dir().join("logins");
        std::fs::create_dir_all(&logins_root)
            .map_err(|e| OAuthError::Store(format!("Failed to create agy login dir: {e}")))?;
        let nonce = LOGIN_NONCE.fetch_add(1, Ordering::Relaxed);
        let temp_dir = logins_root.join(format!("login-{}-{nonce}", std::process::id()));
        std::fs::create_dir_all(&temp_dir)
            .map_err(|e| OAuthError::Store(format!("Failed to create temp agy login dir: {e}")))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&logins_root, std::fs::Permissions::from_mode(0o700));
            let _ = std::fs::set_permissions(&temp_dir, std::fs::Permissions::from_mode(0o700));
        }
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
    binary: &PathBuf,
    temp_dir: &PathBuf,
    browser: Arc<dyn BrowserLauncher>,
    progress: &mpsc::UnboundedSender<OAuthProgress>,
    cancel: &mut watch::Receiver<bool>,
    manual_code_rx: oneshot::Receiver<String>,
    readers: &mut Vec<tokio::task::JoinHandle<()>>,
) -> Result<OAuthCredential, OAuthError> {
    let mut cmd = Command::new(binary);
    cmd.args([
        "acp",
        "--login",
        "--gemini-dir",
        &temp_dir.display().to_string(),
        "--app-data-dir",
        "antigravity-cli",
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);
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
    readers.push(spawn_url_reader(stdout, Arc::clone(&url_tx)));
    readers.push(spawn_url_reader(stderr, Arc::clone(&url_tx)));

    let url = tokio::select! {
        res = tokio::time::timeout(START_TIMEOUT, url_rx) => {
            match res {
                Ok(Ok(Ok(u))) => u,
                Ok(Ok(Err(msg))) => {
                    let _ = child.kill().await;
                    return Err(OAuthError::InvalidResponse(msg));
                }
                Ok(Err(_)) => {
                    let _ = child.kill().await;
                    return Err(OAuthError::InvalidResponse(
                        "Antigravity CLI did not produce an authorization URL".into(),
                    ));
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
        "Concluindo login no Antigravity CLI…".into(),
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
        return Err(OAuthError::InvalidResponse(
            "Antigravity CLI sign-in failed; tente entrar novamente".into(),
        ));
    }

    let export_dir = temp_dir.clone();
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

async fn wait_cancelled(cancel: &mut watch::Receiver<bool>) {
    while !*cancel.borrow() {
        if cancel.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

pub async fn refresh_with_dispatch(
    client: &reqwest::Client,
    credential: &OAuthCredential,
    on_dispatch: impl FnOnce() -> Result<(), OAuthError> + Send,
) -> Result<OAuthCredential, OAuthError> {
    let agy = AgyCredential {
        access: credential.access.clone(),
        refresh: credential.refresh.clone(),
        expires_ms: credential.expires,
        email: credential.account_id.clone(),
        account_id: credential.account_id.clone(),
    };
    on_dispatch()?;
    let refreshed = refresh_agy_credentials(client, &agy)
        .await
        .map_err(OAuthError::InvalidResponse)?;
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
