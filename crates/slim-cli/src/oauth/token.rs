//! Shared OAuth token response parsing and sanitized HTTP error formatting.

use serde::Deserialize;
use serde_json::Value;

use super::{now_ms, parse_json_response_bounded, OAuthCredential, OAuthError};

const MAX_OAUTH_ERROR_BYTES: usize = 4096;
const MAX_OAUTH_ERROR_CHARS: usize = 200;

#[derive(Deserialize)]
struct StandardTokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
}

pub(super) struct TokenParseSpec<'a> {
    pub provider_name: &'a str,
    pub prior_refresh: Option<&'a str>,
    pub default_expires_secs: Option<u64>,
    pub max_expires_secs: Option<u64>,
    pub expiry_skew_ms: u64,
    pub require_non_blank_access: bool,
}

pub(super) async fn parse_oauth_token_response(
    response: reqwest::Response,
    spec: TokenParseSpec<'_>,
) -> Result<OAuthCredential, OAuthError> {
    if !response.status().is_success() {
        return Err(format_oauth_http_error(
            response,
            &format!("{} OAuth failed", spec.provider_name),
        )
        .await);
    }
    let token: StandardTokenResponse = parse_json_response_bounded(
        response,
        &format!("{} token response is invalid", spec.provider_name),
    )
    .await?;
    let access_empty = if spec.require_non_blank_access {
        token.access_token.trim().is_empty()
    } else {
        token.access_token.is_empty()
    };
    if access_empty {
        return Err(OAuthError::InvalidResponse(format!(
            "{} token response is incomplete",
            spec.provider_name
        )));
    }
    let raw_expires = match (token.expires_in, spec.default_expires_secs) {
        (Some(secs), _) => secs,
        (None, Some(default)) => default,
        (None, None) => {
            return Err(OAuthError::InvalidResponse(format!(
                "{} token response is invalid",
                spec.provider_name
            )));
        }
    };
    let clamped_expires = spec
        .max_expires_secs
        .map_or(raw_expires, |max| raw_expires.min(max));
    let expires_ms = clamped_expires.saturating_mul(1000);
    let skew = spec.expiry_skew_ms.min(expires_ms / 10);
    let refresh = token
        .refresh_token
        .or_else(|| spec.prior_refresh.map(str::to_owned))
        .filter(|v| !v.is_empty())
        .ok_or_else(|| {
            OAuthError::InvalidResponse(format!("{} refresh token is missing", spec.provider_name))
        })?;
    Ok(OAuthCredential {
        access: token.access_token,
        refresh,
        expires: now_ms().saturating_add(expires_ms).saturating_sub(skew),
        account_id: None,
    })
}

pub(super) async fn refresh_form_token_with_dispatch(
    client: &reqwest::Client,
    token_url: &str,
    client_id: &str,
    transport_error: &'static str,
    credential: &OAuthCredential,
    spec: TokenParseSpec<'_>,
    on_dispatch: impl FnOnce() -> Result<(), OAuthError> + Send,
) -> Result<OAuthCredential, OAuthError> {
    let request = client.post(token_url).form(&[
        ("grant_type", "refresh_token"),
        ("refresh_token", credential.refresh.as_str()),
        ("client_id", client_id),
    ]);
    on_dispatch()?;
    let response = request
        .send()
        .await
        .map_err(|_| OAuthError::Transport(transport_error.into()))?;
    let mut refreshed = parse_oauth_token_response(response, spec).await?;
    if refreshed.account_id.is_none() {
        refreshed.account_id.clone_from(&credential.account_id);
    }
    Ok(refreshed)
}

pub(super) async fn format_oauth_http_error(
    response: reqwest::Response,
    label: &str,
) -> OAuthError {
    let status = response.status().as_u16();
    let detail = read_sanitized_error_detail(response).await;
    let message = match detail {
        Some(detail) => format!("{label} ({status}): {detail}"),
        None => format!("{label} ({status})"),
    };
    OAuthError::InvalidResponse(message)
}

pub(super) async fn read_bounded_bytes(response: reqwest::Response, max_bytes: usize) -> Vec<u8> {
    match response.bytes().await {
        Ok(bytes) => {
            if bytes.len() > max_bytes {
                bytes.slice(..max_bytes).to_vec()
            } else {
                bytes.to_vec()
            }
        }
        Err(_) => Vec::new(),
    }
}

async fn read_sanitized_error_detail(response: reqwest::Response) -> Option<String> {
    let bytes = read_bounded_bytes(response, MAX_OAUTH_ERROR_BYTES).await;
    extract_oauth_error_detail_from_bytes(&bytes)
}

pub(super) fn extract_oauth_error_detail_from_bytes(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return None;
    }
    let value: Value = serde_json::from_slice(bytes).ok()?;
    let (code, description) = extract_oauth_error_fields(&value);
    match (code, description) {
        (Some(code), Some(desc)) if !desc.eq_ignore_ascii_case(&code) => {
            Some(format!("{code} - {desc}"))
        }
        (Some(code), _) => Some(code),
        (None, Some(desc)) => Some(desc),
        (None, None) => None,
    }
}

pub(super) fn extract_oauth_error_fields(value: &Value) -> (Option<String>, Option<String>) {
    let mut code = value
        .get("error")
        .and_then(Value::as_str)
        .and_then(sanitize_oauth_error_text);
    let mut description = value
        .get("error_description")
        .and_then(Value::as_str)
        .and_then(sanitize_oauth_error_text);

    if code.is_none() {
        if let Some(error_obj) = value.get("error").and_then(Value::as_object) {
            code = error_obj
                .get("code")
                .or_else(|| error_obj.get("type"))
                .and_then(Value::as_str)
                .and_then(sanitize_oauth_error_text);
            if description.is_none() {
                description = error_obj
                    .get("message")
                    .and_then(Value::as_str)
                    .and_then(sanitize_oauth_error_text);
            }
        }
    }
    if code.is_none() {
        code = value
            .get("code")
            .and_then(Value::as_str)
            .and_then(sanitize_oauth_error_text);
    }
    if description.is_none() {
        description = value
            .get("message")
            .and_then(Value::as_str)
            .and_then(sanitize_oauth_error_text);
    }
    (code, description)
}

pub(super) fn sanitize_oauth_error_text(raw: &str) -> Option<String> {
    let collapsed = raw
        .split_whitespace()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if collapsed.is_empty() {
        return None;
    }
    let redacted = crate::redact(&collapsed);
    let lower = redacted.to_ascii_lowercase();
    if lower.contains("access_token")
        || lower.contains("refresh_token")
        || lower.contains("id_token")
        || lower.contains("ya29.")
        || lower.contains("bearer ")
    {
        return None;
    }
    let filtered: String = redacted
        .chars()
        .filter(|ch| !ch.is_control())
        .take(MAX_OAUTH_ERROR_CHARS)
        .collect();
    let trimmed = filtered.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

pub(super) fn is_permanent_refresh_error(error: &OAuthError) -> bool {
    let OAuthError::InvalidResponse(message) = error else {
        return false;
    };
    let lower = message.to_ascii_lowercase();
    lower.contains("invalid_grant")
        || lower.contains("invalid_client")
        || lower.contains("unauthorized_client")
        || lower.contains("refresh token is missing")
        || lower.contains("revoked")
        || lower.contains("(400)")
        || lower.contains("(401)")
        || lower.contains("(403)")
        || lower.contains("http 400")
        || lower.contains("http 401")
        || lower.contains("http 403")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_oauth_error_detail_surfaces_invalid_grant() {
        let body = br#"{"error":"invalid_grant","error_description":"Refresh token has been revoked"}"#;
        assert_eq!(
            extract_oauth_error_detail_from_bytes(body).as_deref(),
            Some("invalid_grant - Refresh token has been revoked")
        );
    }

    #[test]
    fn extract_oauth_error_detail_drops_sensitive_token_echoes() {
        let body = br#"{"error":"invalid_grant","error_description":"bad refresh_token=secret123"}"#;
        assert_eq!(
            extract_oauth_error_detail_from_bytes(body).as_deref(),
            Some("invalid_grant")
        );
    }

    #[test]
    fn permanent_refresh_error_classification() {
        assert!(is_permanent_refresh_error(&OAuthError::InvalidResponse(
            "Anthropic OAuth failed (400): invalid_grant".into()
        )));
        assert!(is_permanent_refresh_error(&OAuthError::InvalidResponse(
            "Codex OAuth failed (401)".into()
        )));
        assert!(!is_permanent_refresh_error(&OAuthError::InvalidResponse(
            "xAI OAuth failed (503)".into()
        )));
        assert!(!is_permanent_refresh_error(&OAuthError::Transport(
            "network timeout".into()
        )));
    }
}
