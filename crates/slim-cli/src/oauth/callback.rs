use std::net::SocketAddr;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinSet;

use super::{wait_cancelled, OAuthError};

const MAX_CALLBACK_REQUEST_BYTES: usize = 16 * 1024;
const CALLBACK_READ_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_CONCURRENT_CALLBACK_CONNS: usize = 16;

pub(crate) struct CallbackResponse {
    pub code: String,
    pub iss: Option<String>,
}

pub(crate) struct CallbackConfig<'a> {
    pub path: &'a str,
    pub expected_state: &'a str,
    pub success_message: &'a str,
    pub error_status: u16,
    pub invalid_state_message: &'a str,
    pub fail_on_missing_code: bool,
}

pub async fn bind_loopback_listeners(port: u16) -> Result<Vec<TcpListener>, OAuthError> {
    let attempts = if port == 0 { 4 } else { 1 };
    for attempt in 0..attempts {
        let mut listeners = Vec::new();
        let mut v4_err = None;
        match TcpListener::bind(("127.0.0.1", port)).await {
            Ok(l) => listeners.push(l),
            Err(e) => {
                if port != 0 && e.kind() == std::io::ErrorKind::AddrInUse {
                    return Err(OAuthError::Callback(format!(
                        "OAuth callback port {port} is unavailable: {e}"
                    )));
                }
                v4_err = Some(e);
            }
        }
        let effective_port = listeners
            .first()
            .and_then(|l| l.local_addr().ok())
            .map_or(port, |a| a.port());
        match TcpListener::bind(("::1", effective_port)).await {
            Ok(l6) => listeners.push(l6),
            Err(e) => {
                if e.kind() == std::io::ErrorKind::AddrInUse {
                    if port != 0 {
                        return Err(OAuthError::Callback(format!(
                            "OAuth callback port {port} is unavailable: {e}"
                        )));
                    }
                    if attempt + 1 < attempts && !listeners.is_empty() {
                        drop(listeners);
                        continue;
                    }
                }
            }
        }
        if !listeners.is_empty() {
            return Ok(listeners);
        }
        let _ = v4_err;
    }
    Err(OAuthError::Callback(format!(
        "OAuth callback port {port} is unavailable"
    )))
}

async fn accept_any(listeners: &[TcpListener]) -> Result<(TcpStream, SocketAddr), OAuthError> {
    match listeners {
        [only] => only
            .accept()
            .await
            .map_err(|_| OAuthError::Callback("OAuth callback accept failed".into())),
        [first, second, ..] => tokio::select! {
            res = first.accept() => res.map_err(|_| OAuthError::Callback("OAuth callback accept failed".into())),
            res = second.accept() => res.map_err(|_| OAuthError::Callback("OAuth callback accept failed".into())),
        },
        [] => Err(OAuthError::Callback(
            "OAuth callback listener missing".into(),
        )),
    }
}

pub async fn await_callback(
    listener: TcpListener,
    path: &str,
    expected_state: &str,
    cancel: watch::Receiver<bool>,
    timeout: Duration,
) -> Result<String, OAuthError> {
    await_callback_listeners(vec![listener], path, expected_state, cancel, timeout).await
}

pub async fn await_callback_listeners(
    listeners: Vec<TcpListener>,
    path: &str,
    expected_state: &str,
    mut cancel: watch::Receiver<bool>,
    timeout: Duration,
) -> Result<String, OAuthError> {
    if *cancel.borrow() {
        return Err(OAuthError::Cancelled);
    }
    let config = CallbackConfig {
        path,
        expected_state,
        success_message: "Authentication completed. Return to Slim.",
        error_status: 400,
        invalid_state_message: "OAuth state mismatch",
        fail_on_missing_code: false,
    };
    let wait = async {
        let mut inflight: JoinSet<Result<Option<CallbackResponse>, OAuthError>> = JoinSet::new();
        loop {
            while inflight.len() >= MAX_CONCURRENT_CALLBACK_CONNS {
                match tokio::select! {
                    joined = inflight.join_next() => joined,
                    _ = wait_cancelled(&mut cancel) => return Err(OAuthError::Cancelled),
                } {
                    Some(Ok(Ok(Some(response)))) => return Ok(response.code),
                    Some(Ok(Err(err))) => return Err(err),
                    Some(Ok(Ok(None))) | Some(Err(_)) | None => {}
                }
            }
            tokio::select! {
                accepted = accept_any(&listeners) => {
                    let (stream, address) = accepted?;
                    if !address.ip().is_loopback() {
                        continue;
                    }
                    let req_path = config.path.to_owned();
                    let req_state = config.expected_state.to_owned();
                    let req_success = config.success_message.to_owned();
                    let req_error_status = config.error_status;
                    let req_invalid_state = config.invalid_state_message.to_owned();
                    let req_fail_missing = config.fail_on_missing_code;
                    let req_cancel = cancel.clone();
                    inflight.spawn(async move {
                        let owned = CallbackConfig {
                            path: &req_path,
                            expected_state: &req_state,
                            success_message: &req_success,
                            error_status: req_error_status,
                            invalid_state_message: &req_invalid_state,
                            fail_on_missing_code: req_fail_missing,
                        };
                        handle_callback_connection(stream, &owned, Some(req_cancel)).await
                    });
                }
                Some(joined) = inflight.join_next(), if !inflight.is_empty() => {
                    match joined {
                        Ok(Ok(Some(response))) => return Ok(response.code),
                        Ok(Err(err)) => return Err(err),
                        Ok(Ok(None)) | Err(_) => {}
                    }
                }
                _ = wait_cancelled(&mut cancel) => {
                    return Err(OAuthError::Cancelled);
                }
            }
        }
    };
    tokio::time::timeout(timeout, wait)
        .await
        .map_err(|_| OAuthError::Timeout)?
}

/// Accepts loopback HTTP callback requests sequentially until one matches
/// `config` or returns a terminal authorization error. Callers race this
/// future against their own cancel/timeout/paste futures.
pub(crate) async fn accept_callback_loop(
    listener: &TcpListener,
    config: &CallbackConfig<'_>,
) -> Result<CallbackResponse, OAuthError> {
    loop {
        let (stream, address) = listener
            .accept()
            .await
            .map_err(|_| OAuthError::Callback("OAuth callback accept failed".into()))?;
        if !address.ip().is_loopback() {
            continue;
        }
        if let Some(response) = handle_callback_connection(stream, config, None).await? {
            return Ok(response);
        }
    }
}

async fn handle_callback_connection(
    mut stream: TcpStream,
    config: &CallbackConfig<'_>,
    mut cancel: Option<watch::Receiver<bool>>,
) -> Result<Option<CallbackResponse>, OAuthError> {
    let Some(bytes) = read_request(&mut stream, cancel.as_mut()).await? else {
        respond(&mut stream, 400, "Invalid OAuth callback").await;
        return Ok(None);
    };
    let Ok(request) = std::str::from_utf8(&bytes) else {
        respond(&mut stream, 400, "Invalid OAuth callback").await;
        return Ok(None);
    };
    let mut request_line = request
        .lines()
        .next()
        .unwrap_or_default()
        .split_whitespace();
    let method = request_line.next().unwrap_or_default();
    let target = request_line.next().unwrap_or_default();
    if method != "GET" {
        respond(&mut stream, 405, "Method not allowed").await;
        return Ok(None);
    }
    let parsed = if target.starts_with("http://") || target.starts_with("https://") {
        reqwest::Url::parse(target)
    } else {
        reqwest::Url::parse(&format!("http://localhost{target}"))
    };
    let Ok(url) = parsed else {
        respond(&mut stream, 400, "Invalid OAuth callback").await;
        return Ok(None);
    };
    if url.path() != config.path {
        respond(&mut stream, 404, "OAuth callback route not found").await;
        return Ok(None);
    }
    let state = url
        .query_pairs()
        .find(|(name, _)| name == "state")
        .map(|(_, value)| value.into_owned());
    if state.as_deref() != Some(config.expected_state) {
        respond(&mut stream, 400, config.invalid_state_message).await;
        return Ok(None);
    }
    let error = url
        .query_pairs()
        .find(|(name, _)| name == "error")
        .map(|(_, value)| sanitize_error_text(&value, MAX_ERROR_DETAIL_CHARS));
    let error_desc = url
        .query_pairs()
        .find(|(name, _)| name == "error_description")
        .map(|(_, value)| sanitize_error_text(&value, MAX_ERROR_DETAIL_CHARS));
    if let Some(err) = error.filter(|e| !e.is_empty()) {
        let detail = error_desc
            .filter(|d| !d.is_empty())
            .map_or_else(|| err.clone(), |d| format!("{err}: {d}"));
        let body = if config.error_status == 200 {
            format!("Authorization failed. You may close this window. ({detail})")
        } else {
            "OAuth authorization failed".to_owned()
        };
        respond(&mut stream, config.error_status, &body).await;
        return Err(OAuthError::Callback(format!(
            "OAuth authorization failed: {detail}"
        )));
    }
    let code = url
        .query_pairs()
        .find(|(name, _)| name == "code")
        .map(|(_, value)| value.into_owned());
    let Some(code) = code.filter(|code| !code.is_empty()) else {
        if config.fail_on_missing_code {
            respond(&mut stream, 400, "Missing authorization code").await;
            return Err(OAuthError::Callback(
                "the OAuth callback did not include an authorization code".into(),
            ));
        }
        respond(&mut stream, 400, "OAuth code missing").await;
        return Ok(None);
    };
    let iss = url
        .query_pairs()
        .find(|(name, _)| name == "iss")
        .map(|(_, value)| value.into_owned());
    respond(&mut stream, 200, config.success_message).await;
    Ok(Some(CallbackResponse { code, iss }))
}

async fn read_request(
    stream: &mut TcpStream,
    mut cancel: Option<&mut watch::Receiver<bool>>,
) -> Result<Option<Vec<u8>>, OAuthError> {
    let read = async {
        let mut bytes = Vec::with_capacity(1024);
        loop {
            if bytes.windows(4).any(|window| window == b"\r\n\r\n") {
                return Ok(Some(bytes));
            }
            if bytes.len() == MAX_CALLBACK_REQUEST_BYTES {
                return Ok(None);
            }
            let mut chunk = [0_u8; 1024];
            let limit = chunk.len().min(MAX_CALLBACK_REQUEST_BYTES - bytes.len());
            let size = match cancel.as_deref_mut() {
                Some(cancel) => tokio::select! {
                    result = stream.read(&mut chunk[..limit]) => match result {
                        Ok(size) => size,
                        Err(_) => return Ok(None),
                    },
                    _ = wait_cancelled(cancel) => {
                        return Err(OAuthError::Cancelled);
                    }
                },
                None => match stream.read(&mut chunk[..limit]).await {
                    Ok(size) => size,
                    Err(_) => return Ok(None),
                },
            };
            if size == 0 {
                return Ok(None);
            }
            bytes.extend_from_slice(&chunk[..size]);
        }
    };
    tokio::time::timeout(CALLBACK_READ_TIMEOUT, read)
        .await
        .unwrap_or(Ok(None))
}

const MAX_ERROR_DETAIL_CHARS: usize = 200;

pub(crate) fn sanitize_error_text(text: &str, max_chars: usize) -> String {
    text.chars()
        .filter(|ch| !ch.is_control())
        .take(max_chars)
        .collect()
}

pub(crate) fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

async fn respond(stream: &mut TcpStream, status: u16, message: &str) {
    let reason = match status {
        200 => "OK",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Bad Request",
    };
    let body = format!(
        "<!doctype html><meta charset=\"utf-8\"><title>Slim</title><body>{}</body>",
        escape_html(message)
    );
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

