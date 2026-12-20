use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, watch};

use super::browser::{open_async, BrowserLauncher};
use super::callback::{await_callback_listeners, bind_loopback_listeners};
use super::pkce::{generate_pkce, generate_state};
use super::token::{parse_oauth_token_response, TokenParseSpec};
use super::{OAuthCredential, OAuthEndpoints, OAuthError, OAuthProgress};

const CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const SCOPES: &str = "org:create_api_key user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload";
const CALLBACK_PORT: u16 = 54545;
const CALLBACK_PATH: &str = "/callback";

pub async fn login(
    client: &reqwest::Client,
    endpoints: &OAuthEndpoints,
    browser: Arc<dyn BrowserLauncher>,
    progress: &mpsc::UnboundedSender<OAuthProgress>,
    cancel: watch::Receiver<bool>,
) -> Result<OAuthCredential, OAuthError> {
    let pkce = generate_pkce()?;
    let state = generate_state()?;
    let listeners = bind_loopback_listeners(CALLBACK_PORT).await?;
    let redirect = format!("http://localhost:{CALLBACK_PORT}{CALLBACK_PATH}");
    let mut url = reqwest::Url::parse(&endpoints.anthropic_authorize)
        .map_err(|_| OAuthError::InvalidResponse("Anthropic authorization URL is invalid".into()))?;
    url.query_pairs_mut()
        .append_pair("code", "true")
        .append_pair("client_id", CLIENT_ID)
        .append_pair("response_type", "code")
        .append_pair("redirect_uri", &redirect)
        .append_pair("scope", SCOPES)
        .append_pair("code_challenge", &pkce.challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", &state);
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
        "Exchanging Anthropic authorization code…".into(),
    ));
    let response = client
        .post(&endpoints.anthropic_token)
        .json(&serde_json::json!({
            "grant_type": "authorization_code",
            "client_id": CLIENT_ID,
            "code": code,
            "state": state,
            "redirect_uri": redirect,
            "code_verifier": pkce.verifier,
        }))
        .send()
        .await
        .map_err(|_| OAuthError::Transport("Anthropic token exchange failed".into()))?;
    parse_token(response, None).await
}

pub async fn refresh_with_dispatch(
    client: &reqwest::Client,
    endpoints: &OAuthEndpoints,
    credential: &OAuthCredential,
    on_dispatch: impl FnOnce() -> Result<(), OAuthError> + Send,
) -> Result<OAuthCredential, OAuthError> {
    let request = client
        .post(&endpoints.anthropic_token)
        .header("anthropic-beta", "oauth-2025-04-20")
        .header("User-Agent", "anthropic-sdk-rust/0.1 userOAuthProvider")
        .json(&serde_json::json!({
            "grant_type": "refresh_token",
            "client_id": CLIENT_ID,
            "refresh_token": credential.refresh,
        }));
    on_dispatch()?;
    let response = request
        .send()
        .await
        .map_err(|_| OAuthError::Transport("Anthropic token refresh failed".into()))?;
    let mut refreshed = parse_token(response, Some(&credential.refresh)).await?;
    refreshed.account_id.clone_from(&credential.account_id);
    Ok(refreshed)
}

async fn parse_token(
    response: reqwest::Response,
    prior_refresh: Option<&str>,
) -> Result<OAuthCredential, OAuthError> {
    parse_oauth_token_response(
        response,
        TokenParseSpec {
            provider_name: "Anthropic",
            prior_refresh,
            default_expires_secs: None,
            max_expires_secs: None,
            expiry_skew_ms: 0,
            require_non_blank_access: false,
        },
    )
    .await
}
