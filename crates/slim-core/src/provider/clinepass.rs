use super::hosted_chat::{HostedChatAdapter, HostedChatFlavor, HostedModel};
use super::{ProviderError, ProviderKind};

pub const CLINEPASS_BASE_URL: &str = "https://api.cline.bot/api/v1/chat/completions";
pub const CLINEPASS_DEFAULT_MODEL: &str = "cline-pass/qwen3.7-max";

use super::catalog_fetch::{parse_normalized_catalog, validate_model_id};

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
    id.starts_with("cline-pass/") && validate_model_id(id, false)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClinePassCatalogEntry {
    pub id: String,
    pub name: String,
    pub context_window: u64,
}

pub fn parse_clinepass_catalog(bytes: &[u8]) -> Result<Vec<ClinePassCatalogEntry>, ProviderError> {
    parse_normalized_catalog(
        bytes,
        "ClinePass",
        false,
        false,
        1_000_000,
        |id| Ok(is_clinepass_model_id(id)),
        |id| id.strip_prefix("cline-pass/").unwrap_or(id).to_owned(),
    )
    .map_err(|err| match err {
        ProviderError::InvalidResponse { message } if message == "ClinePass catalog has no models" => {
            ProviderError::invalid("ClinePass catalog has no cline-pass models")
        }
        other => other,
    })
    .map(|entries| {
        entries
            .into_iter()
            .map(|entry| ClinePassCatalogEntry {
                id: entry.id,
                name: entry.name,
                context_window: entry.context_window,
            })
            .collect()
    })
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
