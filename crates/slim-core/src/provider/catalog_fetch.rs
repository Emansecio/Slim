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

#[derive(Deserialize)]
struct RawCatalogEntry {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    context_length: Option<u64>,
}

pub(super) struct ParsedCatalogEntry {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) context_window: u64,
}

pub(super) fn parse_normalized_catalog(
    bytes: &[u8],
    label: &str,
    require_object_list: bool,
    bound_raw_len: bool,
    default_context_window: u64,
    accept_id: impl Fn(&str) -> Result<bool, ProviderError>,
    default_name: impl Fn(&str) -> String,
) -> Result<Vec<ParsedCatalogEntry>, ProviderError> {
    let entries: Vec<RawCatalogEntry> = parse_catalog_list(bytes, label, require_object_list)?;
    if bound_raw_len && entries.len() > MAX_CATALOG_ENTRIES {
        return Err(ProviderError::invalid(format!(
            "{label} catalog schema is invalid"
        )));
    }
    let mut models = Vec::with_capacity(entries.len().min(MAX_CATALOG_ENTRIES));
    let mut seen = std::collections::HashSet::new();
    for entry in entries {
        if !accept_id(&entry.id)? {
            continue;
        }
        // When `bound_raw_len` is false, the endpoint may include ineligible
        // rows; bound the eligible subset while MAX_CATALOG_BYTES bounds input.
        if !bound_raw_len && models.len() >= MAX_CATALOG_ENTRIES {
            return Err(ProviderError::invalid(format!(
                "{label} catalog exceeds its model bound"
            )));
        }
        if !seen.insert(entry.id.clone()) {
            return Err(ProviderError::invalid(format!(
                "{label} catalog contains a duplicate model id"
            )));
        }
        let name = entry
            .name
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| default_name(&entry.id));
        models.push(ParsedCatalogEntry {
            id: entry.id,
            name,
            context_window: entry.context_length.unwrap_or(default_context_window).max(1),
        });
    }
    if models.is_empty() {
        return Err(ProviderError::invalid(format!(
            "{label} catalog has no models"
        )));
    }
    Ok(models)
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
