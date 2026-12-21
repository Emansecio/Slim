use serde::Deserialize;

use super::catalog_fetch::{parse_catalog_list, validate_model_id, MAX_CATALOG_ENTRIES};
use super::endpoint::protocol_url;
use super::hosted_chat::{HostedChatAdapter, HostedChatFlavor, HostedModel};
use super::{ProviderError, ProviderKind};

/// Local Gemini-Web2API OpenAI-compatible endpoint (the same identifier used
/// for this provider in Pi and OpenCode).
pub const GEMINI_WEB2API_BASE_URL: &str = "http://127.0.0.1:8007/v1/chat/completions";
pub const GEMINI_WEB2API_DEFAULT_MODEL: &str = "gemini-auto";
pub const GEMINI_WEB2API_MODELS_URL: &str = "http://127.0.0.1:8007/v1/models";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GeminiWeb2ApiModel {
    pub id: &'static str,
    pub name: &'static str,
    pub context_window: u64,
    pub max_output_tokens: u32,
    pub accepts_images: bool,
    pub reasoning_levels: &'static [&'static str],
}

const fn model(
    id: &'static str,
    name: &'static str,
    context_window: u64,
    max_output_tokens: u32,
    accepts_images: bool,
) -> GeminiWeb2ApiModel {
    GeminiWeb2ApiModel {
        id,
        name,
        context_window,
        max_output_tokens,
        accepts_images,
        reasoning_levels: &["low", "medium", "high"],
    }
}

const MODELS: &[GeminiWeb2ApiModel] = &[
    model("gemini-auto", "Gemini Auto", 1_048_576, 65_536, true),
    model("gemini-default", "Gemini Default", 1_048_576, 65_536, true),
    model("gemini-carbon", "Gemini Carbon", 1_048_576, 65_536, true),
    model("gemini-neon", "Gemini Neon", 1_048_576, 65_536, true),
    model("gemini-helium", "Gemini Helium", 1_048_576, 65_536, true),
];

pub fn gemini_web2api_models() -> &'static [GeminiWeb2ApiModel] {
    MODELS
}

pub fn gemini_web2api_model(id: &str) -> Option<&'static GeminiWeb2ApiModel> {
    MODELS.iter().find(|model| model.id == id)
}

/// Non-chat Gemini Web tools appear in the same catalog but must not be
/// offered as coding chat models.
const NON_CHAT_MARKERS: &[&str] = &[
    "-deep-research",
    "-task",
    "-music",
    "-video",
    "-gif",
    "-image",
    "-canvas",
    "guided-learning",
];

pub fn is_gemini_web2api_model_id(id: &str) -> bool {
    if !validate_model_id(id, false) {
        return false;
    }
    let slug = id
        .strip_prefix("models/")
        .or_else(|| id.strip_prefix("google/"))
        .unwrap_or(id);
    slug.starts_with("gemini-")
        && !NON_CHAT_MARKERS
            .iter()
            .any(|marker| slug.contains(marker))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GeminiWeb2ApiCatalogEntry {
    pub id: String,
    pub name: String,
    pub context_window: u64,
}

#[derive(Deserialize)]
struct CatalogEntry {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    context_length: Option<u64>,
}

pub fn parse_gemini_web2api_catalog(
    bytes: &[u8],
) -> Result<Vec<GeminiWeb2ApiCatalogEntry>, ProviderError> {
    let entries: Vec<CatalogEntry> = parse_catalog_list(bytes, "Gemini Web2API", false)?;
    let mut models = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for entry in entries {
        if !is_gemini_web2api_model_id(&entry.id) {
            continue;
        }
        if models.len() >= MAX_CATALOG_ENTRIES {
            return Err(ProviderError::invalid(
                "Gemini Web2API catalog exceeds its model bound",
            ));
        }
        if !seen.insert(entry.id.clone()) {
            return Err(ProviderError::invalid(
                "Gemini Web2API catalog contains a duplicate model id",
            ));
        }
        let name = entry
            .name
            .filter(|name| !name.is_empty())
            .or_else(|| entry.display_name.filter(|name| !name.is_empty()))
            .unwrap_or_else(|| entry.id.clone());
        models.push(GeminiWeb2ApiCatalogEntry {
            id: entry.id,
            name,
            context_window: entry.context_length.unwrap_or(1_048_576).max(1),
        });
    }
    if models.is_empty() {
        return Err(ProviderError::invalid(
            "Gemini Web2API catalog has no chat models",
        ));
    }
    Ok(models)
}

pub fn gemini_web2api_models_url(endpoint: &str) -> String {
    protocol_url(endpoint, "models")
}

pub async fn fetch_gemini_web2api_catalog(
    client: &reqwest::Client,
    url: &str,
    api_key: &str,
) -> Result<Vec<GeminiWeb2ApiCatalogEntry>, ProviderError> {
    let bytes = super::catalog_fetch::fetch_bounded_catalog(
        client,
        url,
        api_key,
        "Gemini Web2API",
    )
    .await?;
    parse_gemini_web2api_catalog(&bytes)
}

/// Local Gemini-Web2API routes chat ids through one Chat Completions
/// endpoint; see [`super::hosted_chat`] for the shared adapter.
pub struct GeminiWeb2ApiFlavor;

impl HostedChatFlavor for GeminiWeb2ApiFlavor {
    const KIND: ProviderKind = ProviderKind::GeminiWeb2Api;
    const LABEL: &'static str = "Gemini Web2API";
    const PROMPT_CACHE_KEY_FOR_GPT: bool = false;
    const FAST_COMPACTION_EXCLUDED: &'static [&'static str] = &["gemini-auto", "gemini-default"];
    const FAST_COMPACTION_MODEL: (&'static str, u64) = ("gemini-auto", 1_048_576);
    const SKIPS_ADAPTIVE_FOR_CLAUDE: bool = false;

    fn lookup(model_id: &str) -> Option<HostedModel> {
        if !is_gemini_web2api_model_id(model_id) {
            return None;
        }
        Some(HostedModel {
            accepts_images: gemini_web2api_model(model_id)
                .is_some_and(|model| model.accepts_images),
        })
    }
}

pub type GeminiWeb2ApiAdapter = HostedChatAdapter<GeminiWeb2ApiFlavor>;
