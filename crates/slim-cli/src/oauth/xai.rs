use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use tokio::sync::{mpsc, watch};

use super::browser::{open_async, validate_browser_url, BrowserLauncher};
use super::{
    parse_json_response_bounded, OAuthCredential, OAuthEndpoints, OAuthError, OAuthProgress,
};

/// Public device-flow client, same value as the opencode and pi references.
/// xAI has no browser-redirect login for API access; the device flow shows a
/// user code the human approves at the verification URI.
const CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";
const SCOPE: &str = "openid profile email offline_access grok-cli:access api:access";
/// Refresh 5 minutes before real expiry, like the pi reference.
const EXPIRY_SKEW_MS: u64 = 300_000;

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
}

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
        return Err(OAuthError::InvalidResponse(format!(
            "xAI device authorization failed ({})",
            response.status().as_u16()
        )));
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
    let _ = progress.send(OAuthProgress::AuthUrl {
        url: device
            .verification_uri_complete
            .clone()
            .unwrap_or_else(|| device.verification_uri.clone()),
        user_code: Some(device.user_code.clone()),
    });
    let _ = open_async(browser, device.verification_uri.clone()).await;
    let clamped_expires_secs = device.expires_in.clamp(1, 3600);
    let deadline = now_ms().saturating_add(clamped_expires_secs.saturating_mul(1000));
    let mut interval = device.poll_interval_secs();
    loop {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(interval)) => {}
            _ = wait_cancelled_xai(&mut cancel) => {
                return Err(OAuthError::Cancelled);
            }
        }
        if now_ms() >= deadline {
            return Err(OAuthError::Timeout);
        }
        let response = client
            .post(&endpoints.xai_token)
            .form(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ("client_id", CLIENT_ID),
                ("device_code", device.device_code.as_str()),
            ])
            .send()
            .await
            .map_err(|_| OAuthError::Transport("xAI device polling failed".into()))?;
        if response.status().is_success() {
            return parse_token(response, None).await;
        }
        let value: serde_json::Value =
            parse_json_response_bounded(response, "xAI device token is invalid").await?;
        match value.get("error").and_then(|value| value.as_str()) {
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
    if !response.status().is_success() {
        return Err(OAuthError::InvalidResponse(format!(
            "xAI OAuth failed ({})",
            response.status().as_u16()
        )));
    }
    let token: TokenResponse =
        parse_json_response_bounded(response, "xAI token response is invalid").await?;
    if token.access_token.trim().is_empty() {
        return Err(OAuthError::InvalidResponse(
            "xAI access token is missing".into(),
        ));
    }
    let expires_ms = token
        .expires_in
        .unwrap_or(3600)
        .min(365 * 86_400)
        .saturating_mul(1000);
    let skew = EXPIRY_SKEW_MS.min(expires_ms / 10);
    Ok(OAuthCredential {
        access: token.access_token,
        refresh: token
            .refresh_token
            .or_else(|| prior_refresh.map(str::to_owned))
            .filter(|value| !value.is_empty())
            .ok_or_else(|| OAuthError::InvalidResponse("xAI refresh token is missing".into()))?,
        expires: now_ms().saturating_add(expires_ms).saturating_sub(skew),
        account_id: None,
    })
}

async fn wait_cancelled_xai(cancel: &mut watch::Receiver<bool>) {
    while !*cancel.borrow() {
        if cancel.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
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

impl DeviceCode {
    /// Server-supplied poll interval, clamped: an absurd value would overflow
    /// `Instant::now() + Duration::from_secs(interval)` inside `sleep`.
    fn poll_interval_secs(&self) -> u64 {
        self.interval.clamp(1, 300)
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_poll_interval_clamps_absurd_server_values() {
        let device: DeviceCode = serde_json::from_str(
            r#"{"device_code":"d","user_code":"u","verification_uri":"https://x","interval":18446744073709551615,"expires_in":900}"#,
        )
        .expect("device response parses");
        assert_eq!(device.poll_interval_secs(), 300);

        let device: DeviceCode = serde_json::from_str(
            r#"{"device_code":"d","user_code":"u","verification_uri":"https://x","expires_in":900}"#,
        )
        .expect("missing interval defaults");
        assert_eq!(device.poll_interval_secs(), 5);

        let device: DeviceCode = serde_json::from_str(
            r#"{"device_code":"d","user_code":"u","verification_uri":"https://x","interval":0,"expires_in":900}"#,
        )
        .expect("zero interval parses");
        assert_eq!(device.poll_interval_secs(), 1);
    }
}
