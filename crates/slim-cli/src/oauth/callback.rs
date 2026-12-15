use std::net::SocketAddr;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinSet;

use super::OAuthError;

const MAX_CALLBACK_REQUEST_BYTES: usize = 16 * 1024;
const CALLBACK_READ_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_CONCURRENT_CALLBACK_CONNS: usize = 16;

pub async fn bind_loopback_listeners(port: u16) -> Result<Vec<TcpListener>, OAuthError> {
    let mut listeners = Vec::new();
    let mut v4_err = None;
    match TcpListener::bind(("127.0.0.1", port)).await {
        Ok(l) => listeners.push(l),
        Err(e) => v4_err = Some(e),
    }
    let effective_port = listeners
        .first()
        .and_then(|l| l.local_addr().ok())
        .map_or(port, |a| a.port());
    if let Ok(l6) = TcpListener::bind(("::1", effective_port)).await {
        listeners.push(l6);
    }
    if listeners.is_empty() {
        let _ = v4_err;
        return Err(OAuthError::Callback(format!(
            "OAuth callback port {port} is unavailable"
        )));
    }
    Ok(listeners)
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
        [] => Err(OAuthError::Callback("OAuth callback listener missing".into())),
    }
}

async fn wait_cancelled(cancel: &mut watch::Receiver<bool>) {
    while !*cancel.borrow() {
        if cancel.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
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
    let path = path.to_owned();
    let expected_state = expected_state.to_owned();
    let wait = async {
        let mut inflight: JoinSet<Result<String, OAuthError>> = JoinSet::new();
        loop {
            while inflight.len() >= MAX_CONCURRENT_CALLBACK_CONNS {
                match tokio::select! {
                    joined = inflight.join_next() => joined,
                    _ = wait_cancelled(&mut cancel) => return Err(OAuthError::Cancelled),
                } {
                    Some(Ok(Ok(code))) => return Ok(code),
                    Some(Ok(Err(err))) => return Err(err),
                    Some(Err(_)) | None => {}
                }
            }
            tokio::select! {
                accepted = accept_any(&listeners) => {
                    let (stream, address) = accepted?;
                    if !address.ip().is_loopback() {
                        continue;
                    }
                    let req_path = path.clone();
                    let req_state = expected_state.clone();
                    let req_cancel = cancel.clone();
                    inflight.spawn(async move {
                        handle_callback_connection(stream, &req_path, &req_state, req_cancel).await
                    });
                }
                Some(joined) = inflight.join_next(), if !inflight.is_empty() => {
                    if let Ok(result) = joined {
                        return result;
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

async fn handle_callback_connection(
    mut stream: TcpStream,
    path: &str,
    expected_state: &str,
    mut cancel: watch::Receiver<bool>,
) -> Result<String, OAuthError> {
    let Some(bytes) = read_request(&mut stream, &mut cancel).await? else {
        respond(&mut stream, 400, "Invalid OAuth callback").await;
        return std::future::pending().await;
    };
    let Ok(request) = std::str::from_utf8(&bytes) else {
        respond(&mut stream, 400, "Invalid OAuth callback").await;
        return std::future::pending().await;
    };
    let mut request_line = request.lines().next().unwrap_or_default().split_whitespace();
    let method = request_line.next().unwrap_or_default();
    let target = request_line.next().unwrap_or_default();
    if method != "GET" {
        respond(&mut stream, 405, "Method not allowed").await;
        return std::future::pending().await;
    }
    let parsed = if target.starts_with("http://") || target.starts_with("https://") {
        reqwest::Url::parse(target)
    } else {
        reqwest::Url::parse(&format!("http://localhost{target}"))
    };
    let Ok(url) = parsed else {
        respond(&mut stream, 400, "Invalid OAuth callback").await;
        return std::future::pending().await;
    };
    if url.path() != path {
        respond(&mut stream, 404, "OAuth callback route not found").await;
        return std::future::pending().await;
    }
    let error = url
        .query_pairs()
        .find(|(name, _)| name == "error")
        .map(|(_, value)| value.into_owned());
    let error_desc = url
        .query_pairs()
        .find(|(name, _)| name == "error_description")
        .map(|(_, value)| value.into_owned());
    if let Some(err) = error.filter(|e| !e.is_empty()) {
        respond(&mut stream, 400, "OAuth authorization failed").await;
        let detail = error_desc
            .filter(|d| !d.is_empty())
            .map_or_else(|| err.clone(), |d| format!("{err}: {d}"));
        return Err(OAuthError::Callback(format!(
            "OAuth authorization failed: {detail}"
        )));
    }
    let state = url
        .query_pairs()
        .find(|(name, _)| name == "state")
        .map(|(_, value)| value.into_owned());
    let code = url
        .query_pairs()
        .find(|(name, _)| name == "code")
        .map(|(_, value)| value.into_owned());
    if state.as_deref() != Some(expected_state) {
        respond(&mut stream, 400, "OAuth state mismatch").await;
        return std::future::pending().await;
    }
    let Some(code) = code.filter(|code| !code.is_empty()) else {
        respond(&mut stream, 400, "OAuth code missing").await;
        return std::future::pending().await;
    };
    respond(
        &mut stream,
        200,
        "Authentication completed. Return to Slim.",
    )
    .await;
    Ok(code)
}

async fn read_request(
    stream: &mut TcpStream,
    cancel: &mut watch::Receiver<bool>,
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
            let size = tokio::select! {
                result = stream.read(&mut chunk[..limit]) => match result {
                    Ok(size) => size,
                    Err(_) => return Ok(None),
                },
                _ = wait_cancelled(cancel) => {
                    return Err(OAuthError::Cancelled);
                }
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

async fn respond(stream: &mut TcpStream, status: u16, message: &str) {
    let reason = match status {
        200 => "OK",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Bad Request",
    };
    let body = format!("<html><body>{message}</body></html>");
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
}
