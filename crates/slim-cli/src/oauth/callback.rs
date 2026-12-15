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
            if port != 0 && e.kind() == std::io::ErrorKind::AddrInUse {
                return Err(OAuthError::Callback(format!(
                    "OAuth callback port {port} is unavailable: {e}"
                )));
            }
        }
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
        [] => Err(OAuthError::Callback(
            "OAuth callback listener missing".into(),
        )),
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
        let mut inflight: JoinSet<Result<Option<String>, OAuthError>> = JoinSet::new();
        loop {
            while inflight.len() >= MAX_CONCURRENT_CALLBACK_CONNS {
                match tokio::select! {
                    joined = inflight.join_next() => joined,
                    _ = wait_cancelled(&mut cancel) => return Err(OAuthError::Cancelled),
                } {
                    Some(Ok(Ok(Some(code)))) => return Ok(code),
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
                    let req_path = path.clone();
                    let req_state = expected_state.clone();
                    let req_cancel = cancel.clone();
                    inflight.spawn(async move {
                        handle_callback_connection(stream, &req_path, &req_state, req_cancel).await
                    });
                }
                Some(joined) = inflight.join_next(), if !inflight.is_empty() => {
                    match joined {
                        Ok(Ok(Some(code))) => return Ok(code),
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

async fn handle_callback_connection(
    mut stream: TcpStream,
    path: &str,
    expected_state: &str,
    mut cancel: watch::Receiver<bool>,
) -> Result<Option<String>, OAuthError> {
    let Some(bytes) = read_request(&mut stream, &mut cancel).await? else {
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
    if url.path() != path {
        respond(&mut stream, 404, "OAuth callback route not found").await;
        return Ok(None);
    }
    let state = url
        .query_pairs()
        .find(|(name, _)| name == "state")
        .map(|(_, value)| value.into_owned());
    if state.as_deref() != Some(expected_state) {
        respond(&mut stream, 400, "OAuth state mismatch").await;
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
        respond(&mut stream, 400, "OAuth authorization failed").await;
        let detail = error_desc
            .filter(|d| !d.is_empty())
            .map_or_else(|| err.clone(), |d| format!("{err}: {d}"));
        return Err(OAuthError::Callback(format!(
            "OAuth authorization failed: {detail}"
        )));
    }
    let code = url
        .query_pairs()
        .find(|(name, _)| name == "code")
        .map(|(_, value)| value.into_owned());
    let Some(code) = code.filter(|code| !code.is_empty()) else {
        respond(&mut stream, 400, "OAuth code missing").await;
        return Ok(None);
    };
    respond(
        &mut stream,
        200,
        "Authentication completed. Return to Slim.",
    )
    .await;
    Ok(Some(code))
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

const MAX_ERROR_DETAIL_CHARS: usize = 200;

fn sanitize_error_text(text: &str, max_chars: usize) -> String {
    text.chars()
        .filter(|ch| !ch.is_control())
        .take(max_chars)
        .collect()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reg_a2_1_non_terminal_connections_do_not_exhaust_inflight_slots() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        let server = tokio::spawn(async move {
            await_callback(
                listener,
                "/callback",
                "expected-state",
                cancel_rx,
                Duration::from_secs(5),
            )
            .await
        });

        let bad_requests: &[&[u8]] = &[
            b"GET /favicon.ico HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"POST /callback?state=expected-state&code=nope HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"\xff\xfe\xfd\r\n\r\n",
            b"GET /callback?state=wrong&code=nope HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"GET /callback?state=expected-state HTTP/1.1\r\nHost: localhost\r\n\r\n",
        ];
        // Open more than MAX_CONCURRENT_CALLBACK_CONNS (16) non-terminal connections.
        for idx in 0..20 {
            let mut stream = TcpStream::connect(addr).await.unwrap();
            let req = bad_requests[idx % bad_requests.len()];
            stream.write_all(req).await.unwrap();
            let mut buf = [0_u8; 512];
            let _ = stream.read(&mut buf).await;
        }

        let mut valid = TcpStream::connect(addr).await.unwrap();
        valid
            .write_all(
                b"GET /callback?state=expected-state&code=real-code-123 HTTP/1.1\r\nHost: localhost\r\n\r\n",
            )
            .await
            .unwrap();
        let mut resp = Vec::new();
        let _ = valid.read_to_end(&mut resp).await;
        let resp_text = String::from_utf8_lossy(&resp);
        assert!(resp_text.starts_with("HTTP/1.1 200 OK"), "{resp_text}");

        let code = server.await.unwrap().unwrap();
        assert_eq!(code, "real-code-123");
    }

    #[tokio::test]
    async fn reg_a2_4_bind_loopback_listeners_fails_when_ipv6_port_is_in_use() {
        let Ok(v6_holder) = TcpListener::bind(("::1", 0)).await else {
            return;
        };
        let port = v6_holder.local_addr().unwrap().port();
        let res = bind_loopback_listeners(port).await;
        assert!(
            matches!(res, Err(OAuthError::Callback(_))),
            "expected Callback error when ::1:{port} is already bound, got {res:?}"
        );
    }

    #[tokio::test]
    async fn reg_5e_7_wrong_state_with_error_is_ignored_and_valid_callback_succeeds() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        let server = tokio::spawn(async move {
            await_callback(
                listener,
                "/callback",
                "expected",
                cancel_rx,
                Duration::from_secs(5),
            )
            .await
        });

        let mut forged = TcpStream::connect(addr).await.unwrap();
        forged
            .write_all(
                b"GET /callback?error=access_denied&state=wrong HTTP/1.1\r\nHost: localhost\r\n\r\n",
            )
            .await
            .unwrap();
        let mut resp = Vec::new();
        let _ = forged.read_to_end(&mut resp).await;
        let resp_text = String::from_utf8_lossy(&resp);
        assert!(resp_text.starts_with("HTTP/1.1 400"), "{resp_text}");

        let mut valid = TcpStream::connect(addr).await.unwrap();
        valid
            .write_all(b"GET /callback?code=ok&state=expected HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut resp = Vec::new();
        let _ = valid.read_to_end(&mut resp).await;
        let resp_text = String::from_utf8_lossy(&resp);
        assert!(resp_text.starts_with("HTTP/1.1 200 OK"), "{resp_text}");

        let code = server.await.unwrap().unwrap();
        assert_eq!(code, "ok");
    }

    #[tokio::test]
    async fn reg_5e_7_error_description_strips_control_chars_and_caps_length() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        let server = tokio::spawn(async move {
            await_callback(
                listener,
                "/callback",
                "expected",
                cancel_rx,
                Duration::from_secs(5),
            )
            .await
        });

        let long_tail = "x".repeat(250);
        let req = format!(
            "GET /callback?state=expected&error=access%0a_denied&error_description=bad%0d%0a%1bdetail-{long_tail} HTTP/1.1\r\nHost: localhost\r\n\r\n"
        );
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        let _ = stream.read_to_end(&mut resp).await;
        let resp_text = String::from_utf8_lossy(&resp);
        assert!(resp_text.starts_with("HTTP/1.1 400"), "{resp_text}");

        let Err(OAuthError::Callback(msg)) = server.await.unwrap() else {
            panic!("expected Callback error");
        };
        assert!(!msg.chars().any(char::is_control), "{msg:?}");
        assert!(msg.contains("access_denied: baddetail-"), "{msg:?}");
        let desc_part = msg.split("access_denied: ").nth(1).unwrap();
        assert_eq!(desc_part.chars().count(), 200);
    }
}
