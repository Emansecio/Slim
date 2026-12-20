use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde_json::Value;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};

use super::browser::{open_async, BrowserLauncher};
use super::callback::{await_callback_listeners, bind_loopback_listeners};
use super::pkce::{generate_pkce, generate_state};
use super::token::{
    extract_oauth_error_detail_from_bytes, extract_oauth_error_fields, format_oauth_http_error,
    parse_oauth_token_response, read_bounded_bytes, TokenParseSpec,
};
use super::{
    parse_json_response_bounded, wait_cancelled, OAuthCredential, OAuthEndpoints, OAuthError,
    OAuthProgress,
};

const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const CALLBACK_PORT: u16 = 1455;
const CALLBACK_PATH: &str = "/auth/callback";
const DEVICE_REDIRECT: &str = "https://auth.openai.com/deviceauth/callback";
const JWT_AUTH_CLAIM: &str = "https://api.openai.com/auth";

pub async fn login(
    client: &reqwest::Client,
    endpoints: &OAuthEndpoints,
    browser: Arc<dyn BrowserLauncher>,
    progress: &mpsc::UnboundedSender<OAuthProgress>,
    cancel: watch::Receiver<bool>,
) -> Result<OAuthCredential, OAuthError> {
    match bind_loopback_listeners(CALLBACK_PORT).await {
        Ok(listeners) => browser_login(client, endpoints, browser, progress, cancel, listeners).await,
        Err(_) => device_login(client, endpoints, browser, progress, cancel).await,
    }
}

async fn browser_login(
    client: &reqwest::Client,
    endpoints: &OAuthEndpoints,
    browser: Arc<dyn BrowserLauncher>,
    progress: &mpsc::UnboundedSender<OAuthProgress>,
    cancel: watch::Receiver<bool>,
    listeners: Vec<TcpListener>,
) -> Result<OAuthCredential, OAuthError> {
    let pkce = generate_pkce()?;
    let state = generate_state()?;
    let redirect = format!("http://localhost:{CALLBACK_PORT}{CALLBACK_PATH}");
    let mut url = reqwest::Url::parse(&endpoints.codex_authorize)
        .map_err(|_| OAuthError::InvalidResponse("Codex authorization URL is invalid".into()))?;
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", CLIENT_ID)
        .append_pair("redirect_uri", &redirect)
        .append_pair(
            "scope",
            "openid profile email offline_access api.connectors.read api.connectors.invoke",
        )
        .append_pair("code_challenge", &pkce.challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", &state)
        .append_pair("id_token_add_organizations", "true")
        .append_pair("codex_cli_simplified_flow", "true")
        .append_pair("originator", "slim");
    let url = url.to_string();
    let _ = progress.send(OAuthProgress::AuthUrl {
        url: url.clone(),
        user_code: None,
    });
    let _ = open_async(browser, url).await;
    let code = await_callback_listeners(
        listeners,
        CALLBACK_PATH,
        &state,
        cancel,
        Duration::from_secs(10 * 60),
    )
    .await?;
    exchange(
        client,
        &endpoints.codex_token,
        &code,
        &pkce.verifier,
        &redirect,
        None,
    )
    .await
}

async fn device_login(
    client: &reqwest::Client,
    endpoints: &OAuthEndpoints,
    browser: Arc<dyn BrowserLauncher>,
    progress: &mpsc::UnboundedSender<OAuthProgress>,
    mut cancel: watch::Receiver<bool>,
) -> Result<OAuthCredential, OAuthError> {
    let response = client
        .post(&endpoints.codex_device_code)
        .json(&serde_json::json!({"client_id": CLIENT_ID}))
        .send()
        .await
        .map_err(|_| OAuthError::Transport("Codex device authorization failed".into()))?;
    if !response.status().is_success() {
        return Err(format_oauth_http_error(response, "Codex device authorization failed").await);
    }
    let value: Value =
        parse_json_response_bounded(response, "Codex device response is invalid").await?;
    let device_id = value
        .get("device_auth_id")
        .and_then(Value::as_str)
        .ok_or_else(|| OAuthError::InvalidResponse("Codex device id is missing".into()))?;
    let user_code = value
        .get("user_code")
        .and_then(Value::as_str)
        .ok_or_else(|| OAuthError::InvalidResponse("Codex user code is missing".into()))?;
    if *cancel.borrow() {
        return Err(OAuthError::Cancelled);
    }
    let mut interval = poll_interval_secs(&value);
    let _ = progress.send(OAuthProgress::AuthUrl {
        url: endpoints.codex_device_verify.clone(),
        user_code: Some(user_code.into()),
    });
    let _ = open_async(browser, endpoints.codex_device_verify.clone()).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15 * 60);
    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(OAuthError::Timeout);
        }
        let sleep_for = Duration::from_secs(interval).min(deadline - now);
        tokio::select! {
            _ = tokio::time::sleep(sleep_for) => {}
            _ = wait_cancelled(&mut cancel) => return Err(OAuthError::Cancelled),
        }
        let response = client
            .post(&endpoints.codex_device_token)
            .json(&serde_json::json!({
                "device_auth_id": device_id,
                "user_code": user_code,
            }))
            .send()
            .await
            .map_err(|_| OAuthError::Transport("Codex device polling failed".into()))?;
        let status = response.status();
        if status.as_u16() == 404 {
            continue;
        }
        if status.as_u16() == 403 {
            let bytes = read_bounded_bytes(response, 4096).await;
            if let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
                let (code, desc) = extract_oauth_error_fields(&value);
                let code_lower = code.as_deref().unwrap_or("").to_ascii_lowercase();
                let desc_lower = desc.as_deref().unwrap_or("").to_ascii_lowercase();
                if code_lower == "slow_down" {
                    interval = interval.saturating_add(5).min(300);
                    continue;
                }
                if code_lower == "authorization_pending"
                    || code_lower == "deviceauth_authorization_unknown"
                    || desc_lower.contains("pending")
                {
                    continue;
                }
                if !code_lower.is_empty() || !desc_lower.is_empty() {
                    let detail = extract_oauth_error_detail_from_bytes(&bytes);
                    let message = match detail {
                        Some(d) => format!("Codex device polling failed (403): {d}"),
                        None => "Codex device polling failed (403)".into(),
                    };
                    return Err(OAuthError::InvalidResponse(message));
                }
            }
            continue;
        }
        if !status.is_success() {
            return Err(format_oauth_http_error(response, "Codex device polling failed").await);
        }
        let value: Value =
            parse_json_response_bounded(response, "Codex device token is invalid").await?;
        let code = value
            .get("authorization_code")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                OAuthError::InvalidResponse("Codex authorization code is missing".into())
            })?;
        let verifier = value
            .get("code_verifier")
            .and_then(Value::as_str)
            .ok_or_else(|| OAuthError::InvalidResponse("Codex verifier is missing".into()))?;
        return exchange(
            client,
            &endpoints.codex_token,
            code,
            verifier,
            DEVICE_REDIRECT,
            None,
        )
        .await;
    }
}

pub async fn refresh_with_dispatch(
    client: &reqwest::Client,
    endpoints: &OAuthEndpoints,
    credential: &OAuthCredential,
    on_dispatch: impl FnOnce() -> Result<(), OAuthError> + Send,
) -> Result<OAuthCredential, OAuthError> {
    let request = client.post(&endpoints.codex_token).form(&[
        ("grant_type", "refresh_token"),
        ("refresh_token", credential.refresh.as_str()),
        ("client_id", CLIENT_ID),
    ]);
    on_dispatch()?;
    let response = request
        .send()
        .await
        .map_err(|_| OAuthError::Transport("Codex token refresh failed".into()))?;
    let mut refreshed = parse_token(response, Some(&credential.refresh)).await?;
    if refreshed.account_id.is_none() {
        refreshed.account_id.clone_from(&credential.account_id);
    }
    Ok(refreshed)
}

async fn exchange(
    client: &reqwest::Client,
    token_url: &str,
    code: &str,
    verifier: &str,
    redirect: &str,
    prior_refresh: Option<&str>,
) -> Result<OAuthCredential, OAuthError> {
    let response = client
        .post(token_url)
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", CLIENT_ID),
            ("code", code),
            ("code_verifier", verifier),
            ("redirect_uri", redirect),
        ])
        .send()
        .await
        .map_err(|_| OAuthError::Transport("Codex token exchange failed".into()))?;
    parse_token(response, prior_refresh).await
}

async fn parse_token(
    response: reqwest::Response,
    prior_refresh: Option<&str>,
) -> Result<OAuthCredential, OAuthError> {
    let mut cred = parse_oauth_token_response(
        response,
        TokenParseSpec {
            provider_name: "Codex",
            prior_refresh,
            default_expires_secs: None,
            max_expires_secs: Some(365 * 86_400),
            expiry_skew_ms: 0,
            require_non_blank_access: false,
        },
    )
    .await?;
    let account_id = account_id(&cred.access)?;
    cred.account_id = Some(account_id);
    Ok(cred)
}

pub fn account_id(access_token: &str) -> Result<String, OAuthError> {
    let payload = access_token
        .split('.')
        .nth(1)
        .ok_or_else(|| OAuthError::InvalidResponse("Codex access token is not a JWT".into()))?;
    let bytes = URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|_| OAuthError::InvalidResponse("Codex access token payload is invalid".into()))?;
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|_| OAuthError::InvalidResponse("Codex access token claims are invalid".into()))?;
    value
        .get(JWT_AUTH_CLAIM)
        .and_then(|claims| claims.get("chatgpt_account_id"))
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| OAuthError::InvalidResponse("Codex account id is missing".into()))
}

fn poll_interval_secs(value: &Value) -> u64 {
    value
        .get("interval")
        .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
        .unwrap_or(5)
        .clamp(1, 300)
}
