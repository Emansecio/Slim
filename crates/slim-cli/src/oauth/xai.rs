use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use tokio::sync::{mpsc, watch};

use super::browser::{open_async, validate_browser_url, BrowserLauncher};
use super::token::{format_oauth_http_error, parse_oauth_token_response, TokenParseSpec};
use super::{
    now_ms, parse_json_response_bounded, wait_cancelled, OAuthCredential, OAuthEndpoints,
    OAuthError, OAuthProgress,
};

const CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";
const SCOPE: &str = "openid profile email offline_access grok-cli:access api:access";
const EXPIRY_SKEW_MS: u64 = 300_000;

pub async fn login(
    client: &reqwest::Client,
    endpoints: &OAuthEndpoints,
    browser: Arc<dyn BrowserLauncher>,
    progress: &mpsc::UnboundedSender<OAuthProgress>,
    mut cancel: watch::Receiver<bool>,
) -> Result<OAuthCredential, OAuthError> {
    let response = client
        .post(&endpoints.xai_device_code)
        .form(&[("client_id", CLIENT_ID), ("scope", SCOPE)])
        .send()
        .await
        .map_err(|_| OAuthError::Transport("xAI device authorization failed".into()))?;
    if !response.status().is_success() {
        return Err(format_oauth_http_error(response, "xAI device authorization failed").await);
    }
    if *cancel.borrow() {
        return Err(OAuthError::Cancelled);
    }
    let device: DeviceCode =
        parse_json_response_bounded(response, "xAI device response is invalid").await?;
    validate_browser_url(&device.verification_uri)
        .map_err(|_| OAuthError::InvalidResponse("xAI verification URI is invalid".into()))?;
    if let Some(ref uri_complete) = device.verification_uri_complete {
        validate_browser_url(uri_complete)
            .map_err(|_| OAuthError::InvalidResponse("xAI verification URI is invalid".into()))?;
    }
    let browser_url = device
        .verification_uri_complete
        .clone()
        .unwrap_or_else(|| device.verification_uri.clone());
    let _ = progress.send(OAuthProgress::AuthUrl {
        url: browser_url.clone(),
        user_code: Some(device.user_code.clone()),
    });
    let _ = open_async(browser, browser_url).await;
    let deadline = now_ms().saturating_add(device.expires_in.clamp(1, 3600).saturating_mul(1000));
    let mut interval = device.interval.clamp(1, 300);
    let mut consecutive_transient = 0usize;
    loop {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(interval)) => {}
            _ = wait_cancelled(&mut cancel) => return Err(OAuthError::Cancelled),
        }
        if now_ms() >= deadline {
            return Err(OAuthError::Timeout);
        }
        let response = match client
            .post(&endpoints.xai_token)
            .form(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ("client_id", CLIENT_ID),
                ("device_code", device.device_code.as_str()),
            ])
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(_) => {
                consecutive_transient += 1;
                if consecutive_transient <= 5 {
                    interval = interval.saturating_add(2).min(30);
                    continue;
                }
                return Err(OAuthError::Transport("xAI device polling failed".into()));
            }
        };
        let status = response.status();
        if status.is_success() {
            return parse_token(response, None).await;
        }
        if status.as_u16() == 429 || status.is_server_error() {
            consecutive_transient += 1;
            if consecutive_transient <= 5 {
                interval = interval.saturating_add(2).min(30);
                continue;
            }
            return Err(OAuthError::InvalidResponse(format!(
                "xAI OAuth polling failed ({})",
                status.as_u16()
            )));
        }
        consecutive_transient = 0;
        let value: serde_json::Value =
            parse_json_response_bounded(response, "xAI device token is invalid").await?;
        match value.get("error").and_then(|v| v.as_str()) {
            Some("authorization_pending") => continue,
            Some("slow_down") => {
                interval = interval.saturating_add(5).min(300);
                continue;
            }
            Some("access_denied" | "authorization_denied") => {
                return Err(OAuthError::InvalidResponse(
                    "xAI device authorization was denied".into(),
                ));
            }
            Some("expired_token") => {
                return Err(OAuthError::InvalidResponse(
                    "xAI device code expired - please re-run login".into(),
                ));
            }
            _ => {
                return Err(OAuthError::InvalidResponse(
                    "xAI device token exchange failed".into(),
                ));
            }
        }
    }
}

pub async fn refresh_with_dispatch(
    client: &reqwest::Client,
    endpoints: &OAuthEndpoints,
    credential: &OAuthCredential,
    on_dispatch: impl FnOnce() -> Result<(), OAuthError> + Send,
) -> Result<OAuthCredential, OAuthError> {
    let request = client.post(&endpoints.xai_token).form(&[
        ("grant_type", "refresh_token"),
        ("refresh_token", credential.refresh.as_str()),
        ("client_id", CLIENT_ID),
    ]);
    on_dispatch()?;
    let response = request
        .send()
        .await
        .map_err(|_| OAuthError::Transport("xAI token refresh failed".into()))?;
    let mut refreshed = parse_token(response, Some(&credential.refresh)).await?;
    if refreshed.account_id.is_none() {
        refreshed.account_id.clone_from(&credential.account_id);
    }
    Ok(refreshed)
}

async fn parse_token(
    response: reqwest::Response,
    prior_refresh: Option<&str>,
) -> Result<OAuthCredential, OAuthError> {
    parse_oauth_token_response(
        response,
        TokenParseSpec {
            provider_name: "xAI",
            prior_refresh,
            default_expires_secs: Some(3600),
            max_expires_secs: Some(365 * 86_400),
            expiry_skew_ms: EXPIRY_SKEW_MS,
            require_non_blank_access: true,
        },
    )
    .await
}

#[derive(Deserialize)]
struct DeviceCode {
    device_code: String,
    user_code: String,
    verification_uri: String,
    verification_uri_complete: Option<String>,
    #[serde(default = "default_interval")]
    interval: u64,
    expires_in: u64,
}

fn default_interval() -> u64 {
    5
}
