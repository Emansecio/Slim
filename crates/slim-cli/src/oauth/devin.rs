use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::Deserialize;
use tokio::sync::{mpsc, watch};

use super::browser::{open_async, BrowserLauncher};
use super::callback::{await_callback_listeners, bind_loopback_listeners};
use super::pkce::{generate_pkce, generate_state};
use super::token::format_oauth_http_error;
use super::{
    now_ms, parse_json_response_bounded, OAuthCredential, OAuthEndpoints, OAuthError,
    OAuthProgress,
};

const CALLBACK_PORT: u16 = 59653;
const CALLBACK_PATH: &str = "/callback";
const FALLBACK_LIFETIME_MS: u64 = 365 * 24 * 60 * 60 * 1000;
const EXPIRY_SKEW_MS: u64 = 5 * 60 * 1000;

#[derive(Deserialize)]
struct TokenResponse {
    token: String,
}

pub async fn login(
    client: &reqwest::Client,
    endpoints: &OAuthEndpoints,
    browser: Arc<dyn BrowserLauncher>,
    progress: &mpsc::UnboundedSender<OAuthProgress>,
    cancel: watch::Receiver<bool>,
) -> Result<OAuthCredential, OAuthError> {
    let pkce = generate_pkce()?;
    let state = generate_state()?;
    let listeners = match bind_loopback_listeners(CALLBACK_PORT).await {
        Ok(listeners) => listeners,
        Err(_) => bind_loopback_listeners(0).await?,
    };
    let port = listeners
        .first()
        .ok_or_else(|| OAuthError::Callback("OAuth callback port is unavailable".into()))?
        .local_addr()
        .map_err(|_| OAuthError::Callback("OAuth callback port is unavailable".into()))?
        .port();
    let redirect = format!("http://127.0.0.1:{port}{CALLBACK_PATH}");
    let mut url = reqwest::Url::parse(&endpoints.devin_authorize)
        .map_err(|_| OAuthError::InvalidResponse("Devin authorization URL is invalid".into()))?;
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("redirect_uri", &redirect)
        .append_pair("code_challenge", &pkce.challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", &state)
        .append_pair("prompt", "select_account");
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
    let _ = progress.send(OAuthProgress::Message(
        "Exchanging Devin authorization code…".into(),
    ));
    let response = client
        .post(&endpoints.devin_token)
        .header("Accept", "application/json")
        .json(&serde_json::json!({
            "code": code,
            "code_verifier": pkce.verifier,
        }))
        .send()
        .await
        .map_err(|_| OAuthError::Transport("Devin token exchange failed".into()))?;
    if !response.status().is_success() {
        return Err(format_oauth_http_error(response, "Devin OAuth failed").await);
    }
    let token: TokenResponse =
        parse_json_response_bounded(response, "Devin token response is invalid").await?;
    if token.token.is_empty() {
        return Err(OAuthError::InvalidResponse(
            "Devin token response is incomplete".into(),
        ));
    }
    Ok(OAuthCredential {
        expires: token_expiry_ms(&token.token, now_ms()),
        refresh: token.token.clone(),
        access: token.token,
        account_id: None,
    })
}

fn token_expiry_ms(token: &str, now_ms: u64) -> u64 {
    jwt_exp_ms(token).map_or(now_ms.saturating_add(FALLBACK_LIFETIME_MS), |expires| {
        expires.saturating_sub(EXPIRY_SKEW_MS)
    })
}

fn jwt_exp_ms(token: &str) -> Option<u64> {
    let payload = token.rsplit('$').next()?.split('.').nth(1)?;
    let bytes = URL_SAFE_NO_PAD.decode(payload).ok()?;
    let claims: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    claims.get("exp")?.as_u64()?.checked_mul(1000)
}
