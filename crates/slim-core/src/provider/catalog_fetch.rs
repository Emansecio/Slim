use serde::de::DeserializeOwned;
use serde::Deserialize;
use std::time::Duration;

use super::ProviderError;

pub(super) const MAX_CATALOG_BYTES: usize = 1024 * 1024;
pub(super) const MAX_CATALOG_ENTRIES: usize = 256;
pub(super) const MAX_MODEL_ID_BYTES: usize = 128;
const CATALOG_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// Checks whether a model id/slug is non-empty, bounded, and ASCII-safe.
pub(super) fn validate_model_id(id: &str, allow_colon: bool) -> bool {
    !id.is_empty()
        && id.len() <= MAX_MODEL_ID_BYTES
        && id.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(byte, b'.' | b'_' | b'/' | b'-')
                || (allow_colon && byte == b':')
        })
}

#[derive(Deserialize)]
struct OpenAiCatalogDocument<T> {
    #[serde(default)]
    object: Option<String>,
    data: Vec<T>,
}

/// Parses an OpenAI-style `{ "object": "list", "data": [...] }` catalog payload
/// within `MAX_CATALOG_BYTES`.
pub(super) fn parse_catalog_list<T: DeserializeOwned>(
    bytes: &[u8],
    label: &str,
    require_object_list: bool,
) -> Result<Vec<T>, ProviderError> {
    if bytes.len() > MAX_CATALOG_BYTES {
        return Err(ProviderError::invalid(format!(
            "{label} catalog exceeds its bound"
        )));
    }
    let document: OpenAiCatalogDocument<T> = serde_json::from_slice(bytes)
        .map_err(|_| ProviderError::invalid(format!("{label} catalog schema is invalid")))?;
    let bad_object = match document.object.as_deref() {
        Some(object) => object != "list",
        None => require_object_list,
    };
    if bad_object {
        return Err(ProviderError::invalid(format!(
            "{label} catalog schema is invalid"
        )));
    }
    Ok(document.data)
}

fn build_catalog_request(
    client: &reqwest::Client,
    url: &str,
    api_key: &str,
) -> reqwest::RequestBuilder {
    let mut req = client.get(url).timeout(CATALOG_REQUEST_TIMEOUT);
    if !api_key.trim().is_empty() {
        req = req.header("Authorization", format!("Bearer {api_key}"));
    }
    req
}

/// Downloads a provider model catalog with a hard size bound. `label` names
/// the provider in error messages; the API key never appears in them.
pub(super) async fn fetch_bounded_catalog(
    client: &reqwest::Client,
    url: &str,
    api_key: &str,
    label: &str,
) -> Result<Vec<u8>, ProviderError> {
    let redact = |message: String| super::redact_values(&message, &[api_key.to_owned()]);
    let mut response = build_catalog_request(client, url, api_key)
        .send()
        .await
        .map_err(|error| ProviderError::Transport {
            safe_to_retry: error.is_connect() || error.is_timeout(),
            message: redact(format!(
                "{label} catalog connection: {}",
                error.without_url()
            )),
        })?;
    if !response.status().is_success() {
        let status = response.status().as_u16();
        let retry_after =
            super::parse_retry_after_headers(response.headers(), std::time::SystemTime::now());
        return Err(ProviderError::Http {
            status,
            retry_after,
            message: format!("{label} catalog failed ({status})"),
        });
    }
    let over_bound = || ProviderError::invalid(format!("{label} catalog exceeds its bound"));
    if response
        .content_length()
        .is_some_and(|length| length > MAX_CATALOG_BYTES as u64)
    {
        return Err(over_bound());
    }
    let mut bytes = Vec::with_capacity(
        response
            .content_length()
            .unwrap_or_default()
            .min(MAX_CATALOG_BYTES as u64) as usize,
    );
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| ProviderError::Transport {
            safe_to_retry: true,
            message: redact(format!("{label} catalog stream: {}", error.without_url())),
        })?
    {
        if bytes
            .len()
            .checked_add(chunk.len())
            .is_none_or(|length| length > MAX_CATALOG_BYTES)
        {
            return Err(over_bound());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_request_attaches_bounded_request_timeout() {
        let client = reqwest::Client::new();
        let request = build_catalog_request(&client, "https://example.com/models", "test-key")
            .build()
            .expect("build catalog request");
        assert_eq!(request.timeout(), Some(&Duration::from_secs(15)));
    }
}
