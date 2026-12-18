use serde::Deserialize;

use super::hosted_chat::{HostedChatAdapter, HostedChatFlavor, HostedModel};
use super::{ProviderError, ProviderKind};

pub const CLINEPASS_BASE_URL: &str = "https://api.cline.bot/api/v1/chat/completions";
pub const CLINEPASS_MODELS_URL: &str = "https://api.cline.bot/api/v1/models";
pub const CLINEPASS_DEFAULT_MODEL: &str = "cline-pass/qwen3.7-max";

use super::catalog_fetch::MAX_CATALOG_BYTES;
const MAX_CATALOG_ENTRIES: usize = 256;
const MAX_MODEL_ID_BYTES: usize = 128;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClinePassModel {
    pub id: &'static str,
    pub name: &'static str,
    pub context_window: u64,
    pub max_output_tokens: u32,
    pub accepts_images: bool,
}

const fn model(
    id: &'static str,
    name: &'static str,
    context_window: u64,
    max_output_tokens: u32,
    accepts_images: bool,
) -> ClinePassModel {
    ClinePassModel {
        id,
        name,
        context_window,
        max_output_tokens,
        accepts_images,
    }
}

const MODELS: &[ClinePassModel] = &[
    model("cline-pass/glm-5.3", "GLM-5.3", 1_000_000, 131_072, true),
    model("cline-pass/glm-5.2", "GLM-5.2", 1_000_000, 131_072, true),
    model("cline-pass/kimi-k3", "Kimi K3", 1_000_000, 128_000, true),
    model(
        "cline-pass/kimi-k2.7-code",
        "Kimi K2.7 Code",
        1_000_000,
        128_000,
        false,
    ),
    model(
        "cline-pass/kimi-k2.6",
        "Kimi K2.6",
        1_000_000,
        128_000,
        false,
    ),
    model(
        "cline-pass/deepseek-v4-pro",
        "DeepSeek V4 Pro",
        1_000_000,
        384_000,
        false,
    ),
    model(
        "cline-pass/deepseek-v4-flash",
        "DeepSeek V4 Flash",
        1_000_000,
        384_000,
        false,
    ),
    model(
        "cline-pass/mimo-v2.5",
        "MiMo-V2.5",
        1_000_000,
        128_000,
        true,
    ),
    model(
        "cline-pass/mimo-v2.5-pro",
        "MiMo-V2.5-Pro",
        1_048_576,
        128_000,
        false,
    ),
    model(
        "cline-pass/minimax-m3",
        "MiniMax M3",
        1_000_000,
        131_072,
        true,
    ),
    model(
        "cline-pass/qwen3.8-max",
        "Qwen3.8 Max",
        1_000_000,
        131_072,
        true,
    ),
    model(
        "cline-pass/qwen3.7-max",
        "Qwen3.7 Max",
        1_000_000,
        65_536,
        false,
    ),
    model(
        "cline-pass/qwen3.7-plus",
        "Qwen3.7 Plus",
        1_000_000,
        65_536,
        true,
    ),
];

pub fn clinepass_models() -> &'static [ClinePassModel] {
    MODELS
}

pub fn clinepass_model(id: &str) -> Option<&'static ClinePassModel> {
    MODELS.iter().find(|model| model.id == id)
}

pub fn is_clinepass_model_id(id: &str) -> bool {
    id.starts_with("cline-pass/") && validate_model_id(id)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClinePassCatalogEntry {
    pub id: String,
    pub name: String,
    pub context_window: u64,
}

#[derive(Deserialize)]
struct CatalogDocument {
    #[serde(default)]
    object: Option<String>,
    data: Vec<CatalogEntry>,
}

#[derive(Deserialize)]
struct CatalogEntry {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    context_length: Option<u64>,
}

pub fn parse_clinepass_catalog(bytes: &[u8]) -> Result<Vec<ClinePassCatalogEntry>, ProviderError> {
    if bytes.len() > MAX_CATALOG_BYTES {
        return Err(ProviderError::invalid("ClinePass catalog exceeds its bound"));
    }
    let document: CatalogDocument =
        serde_json::from_slice(bytes).map_err(|_| ProviderError::invalid("ClinePass catalog schema is invalid"))?;
    if document
        .object
        .as_deref()
        .is_some_and(|object| object != "list")
    {
        return Err(ProviderError::invalid("ClinePass catalog schema is invalid"));
    }
    let mut models = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for entry in document.data {
        if !is_clinepass_model_id(&entry.id) {
            continue;
        }
        // The endpoint also lists the general Cline catalog; bound the
        // eligible ClinePass subset, while MAX_CATALOG_BYTES bounds the input.
        if models.len() >= MAX_CATALOG_ENTRIES {
            return Err(ProviderError::invalid("ClinePass catalog exceeds its model bound"));
        }
        if !seen.insert(entry.id.clone()) {
            return Err(ProviderError::invalid("ClinePass catalog contains a duplicate model id"));
        }
        let name = entry
            .name
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| {
                entry
                    .id
                    .strip_prefix("cline-pass/")
                    .unwrap_or(&entry.id)
                    .to_owned()
            });
        models.push(ClinePassCatalogEntry {
            id: entry.id,
            name,
            context_window: entry.context_length.unwrap_or(1_000_000).max(1),
        });
    }
    if models.is_empty() {
        return Err(ProviderError::invalid("ClinePass catalog has no cline-pass models"));
    }
    Ok(models)
}

pub async fn fetch_clinepass_catalog(
    client: &reqwest::Client,
    url: &str,
    api_key: &str,
) -> Result<Vec<ClinePassCatalogEntry>, ProviderError> {
    let bytes =
        super::catalog_fetch::fetch_bounded_catalog(client, url, api_key, "ClinePass").await?;
    parse_clinepass_catalog(&bytes)
}

fn validate_model_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_MODEL_ID_BYTES
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'/' | b'-'))
}

/// ClinePass routes bare `cline-pass/` ids through one Chat Completions
/// endpoint; see [`super::hosted_chat`] for the shared adapter.
pub struct ClinePassFlavor;

impl HostedChatFlavor for ClinePassFlavor {
    const KIND: ProviderKind = ProviderKind::ClinePass;
    const LABEL: &'static str = "ClinePass";
    const PROMPT_CACHE_KEY_FOR_GPT: bool = false;
    const FAST_COMPACTION_EXCLUDED: &'static [&'static str] = &["flash", "fast", "mini"];
    const FAST_COMPACTION_MODEL: (&'static str, u64) = ("cline-pass/deepseek-v4-flash", 1_000_000);
    const SKIPS_ADAPTIVE_FOR_CLAUDE: bool = false;

    fn lookup(model_id: &str) -> Option<HostedModel> {
        if !is_clinepass_model_id(model_id) {
            return None;
        }
        Some(HostedModel {
            accepts_images: clinepass_model(model_id).is_some_and(|model| model.accepts_images),
        })
    }
}

pub type ClinePassAdapter = HostedChatAdapter<ClinePassFlavor>;
