use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::Deserialize;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};

use super::browser::BrowserLauncher;
use super::callback::await_callback;
use super::pkce::generate_pkce;
use super::{
    parse_json_response_bounded, OAuthCredential, OAuthEndpoints, OAuthError, OAuthProgress,
};

const CALLBACK_PORT: u16 = 59653;
const CALLBACK_PATH: &str = "/callback";
/// A token without a JWT `exp` claim is treated as valid for one year.
const FALLBACK_LIFETIME_MS: u64 = 365 * 24 * 60 * 60 * 1000;
const EXPIRY_SKEW_MS: u64 = 5 * 60 * 1000;

#[derive(Deserialize)]
struct TokenResponse {
    token: String,
}

/// Devin's CLI browser login: PKCE without a client id, redirected to loopback.
/// The session token never refreshes, so `refresh` repeats it and an expired
/// session signs in again.
pub async fn login(
    client: &reqwest::Client,
    endpoints: &OAuthEndpoints,
    browser: Arc<dyn BrowserLauncher>,
    progress: &mpsc::UnboundedSender<OAuthProgress>,
    cancel: watch::Receiver<bool>,
) -> Result<OAuthCredential, OAuthError> {
    let pkce = generate_pkce()?;
    let state = generate_uuid()?;
    let listener = match TcpListener::bind(("127.0.0.1", CALLBACK_PORT)).await {
        Ok(listener) => listener,
        Err(_) => TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|_| OAuthError::Callback("OAuth callback port is unavailable".into()))?,
    };
    let port = listener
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
    let _ = browser.open(&url);
    let code = await_callback(
        listener,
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
        return Err(OAuthError::InvalidResponse(format!(
            "Devin OAuth failed ({})",
            response.status().as_u16()
        )));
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

fn generate_uuid() -> Result<String, OAuthError> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|_| OAuthError::InvalidResponse("secure random generation failed".into()))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex = bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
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

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

