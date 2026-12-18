use serde::Deserialize;

use super::hosted_chat::{HostedChatAdapter, HostedChatFlavor, HostedModel};
use super::{ProviderError, ProviderKind};

/// Open Design Cloud's model gateway, in its OpenAI Chat Completions format.
pub const OPEN_DESIGN_BASE_URL: &str = "https://amr-link.open-design.ai/v1/chat/completions";
pub const OPEN_DESIGN_MODELS_URL: &str = "https://amr-link.open-design.ai/v1/models";
pub const OPEN_DESIGN_DEFAULT_MODEL: &str = "deepseek-v4.1-flash";

use super::catalog_fetch::MAX_CATALOG_BYTES;
const MAX_CATALOG_ENTRIES: usize = 256;
const MAX_MODEL_ID_BYTES: usize = 128;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OpenDesignModel {
    pub id: &'static str,
    pub name: &'static str,
    /// The gateway's `context_budget`, which is below the model's own limit.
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
) -> OpenDesignModel {
    OpenDesignModel {
        id,
        name,
        context_window,
        max_output_tokens,
        accepts_images,
    }
}

/// The catalog as `GET /v1/models` listed it on 19/10/2026, except where a
/// context window is set here on purpose: these windows win over the live
/// catalog's budget, which fills in only models this table does not know.
/// DeepSeek V4.1 Flash runs at 1M (its model limit is 1,048,000) instead of
/// the gateway's 328,000 budget.
const MODELS: &[OpenDesignModel] = &[
    model(
        "deepseek-v4.1-flash",
        "DeepSeek V4.1 Flash",
        1_000_000,
        128_000,
        true,
    ),
    model(
        "deepseek-v4-pro",
        "DeepSeek V4 Pro",
        328_000,
        128_000,
        false,
    ),
    model(
        "deepseek-v4-flash",
        "DeepSeek V4 Flash",
        232_000,
        32_000,
        false,
    ),
    model(
        "deepseek-v4-flash-vision-exp",
        "DeepSeek V4 Flash Vision (exp)",
        232_000,
        32_000,
        true,
    ),
    model(
        "claude-haiku-5.5",
        "Claude Haiku 5.5",
        228_000,
        128_000,
        true,
    ),
    model("gpt-6-luna", "GPT-6 Luna", 400_000, 128_000, true),
    model("glm-5.3-flash", "GLM-5.3 Flash", 232_000, 32_000, true),
    model("glm-5.3-flashx", "GLM-5.3 FlashX", 232_000, 32_000, true),
    model("kimi-k2.7-code", "Kimi K2.7 Code", 262_000, 32_000, true),
    model("mimo-v2.6-flash", "MiMo-V2.6 Flash", 232_000, 32_000, true),
    model("mimo-v2.6-pro", "MiMo-V2.6 Pro", 232_000, 32_000, true),
    model("hy4-preview", "HY4 Preview", 232_000, 32_000, false),
];

pub fn open_design_models() -> &'static [OpenDesignModel] {
    MODELS
}

pub fn open_design_model(id: &str) -> Option<&'static OpenDesignModel> {
    MODELS.iter().find(|model| model.id == id)
}

/// The gateway lists bare ids; any well-formed one may be routed.
pub fn is_open_design_model_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_MODEL_ID_BYTES
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'/' | b'-'))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OpenDesignCatalogEntry {
    pub id: String,
    pub name: String,
    pub context_window: u64,
    pub max_output_tokens: u32,
    pub accepts_images: bool,
    /// The gateway's own default model.
    pub default: bool,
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
    architecture: Option<CatalogArchitecture>,
    #[serde(default)]
    metadata: Option<CatalogMetadata>,
    #[serde(default)]
    default: bool,
    #[serde(default = "enabled_by_default")]
    enabled: bool,
}

fn enabled_by_default() -> bool {
    true
}

#[derive(Default, Deserialize)]
struct CatalogArchitecture {
    #[serde(default)]
    input_modalities: Vec<String>,
}

#[derive(Default, Deserialize)]
struct CatalogMetadata {
    #[serde(default)]
    context_limit: Option<u64>,
    #[serde(default)]
    context_budget: Option<u64>,
    #[serde(default)]
    output_budget: Option<u64>,
}

pub fn parse_open_design_catalog(
    bytes: &[u8],
) -> Result<Vec<OpenDesignCatalogEntry>, ProviderError> {
    let invalid = |message: &str| ProviderError::invalid(format!("Open Design catalog {message}"));
    if bytes.len() > MAX_CATALOG_BYTES {
        return Err(invalid("exceeds its bound"));
    }
    let document: CatalogDocument =
        serde_json::from_slice(bytes).map_err(|_| invalid("schema is invalid"))?;
    if document
        .object
        .as_deref()
        .is_some_and(|object| object != "list")
    {
        return Err(invalid("schema is invalid"));
    }
    if document.data.len() > MAX_CATALOG_ENTRIES {
        return Err(invalid("exceeds its model bound"));
    }
    let mut models = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for entry in document.data {
        if !entry.enabled || !is_open_design_model_id(&entry.id) {
            continue;
        }
        if !seen.insert(entry.id.clone()) {
            return Err(invalid("contains a duplicate model id"));
        }
        let known = open_design_model(&entry.id);
        let metadata = entry.metadata.unwrap_or_default();
        // A window set in the table wins; otherwise the budget is what the
        // gateway accepts and the limit is the model's.
        let context_window = known
            .map(|model| model.context_window)
            .or(metadata.context_budget)
            .or(metadata.context_limit)
            .unwrap_or(128_000)
            .max(1);
        let max_output_tokens = metadata
            .output_budget
            .and_then(|tokens| u32::try_from(tokens).ok())
            .or(known.map(|model| model.max_output_tokens))
            .unwrap_or(super::DEFAULT_MAX_OUTPUT_TOKENS)
            .max(1);
        let accepts_images = entry.architecture.map_or_else(
            || known.is_some_and(|model| model.accepts_images),
            |architecture| {
                architecture
                    .input_modalities
                    .iter()
                    .any(|modality| modality == "image")
            },
        );
        let name = entry
            .name
            .filter(|name| !name.is_empty())
            .or_else(|| known.map(|model| model.name.to_owned()))
            .unwrap_or_else(|| entry.id.clone());
        models.push(OpenDesignCatalogEntry {
            id: entry.id,
            name,
            context_window,
            max_output_tokens,
            accepts_images,
            default: entry.default,
        });
    }
    if models.is_empty() {
        return Err(invalid("has no enabled models"));
    }
    Ok(models)
}

pub async fn fetch_open_design_catalog(
    client: &reqwest::Client,
    url: &str,
    api_key: &str,
) -> Result<Vec<OpenDesignCatalogEntry>, ProviderError> {
    let bytes =
        super::catalog_fetch::fetch_bounded_catalog(client, url, api_key, "Open Design").await?;
    parse_open_design_catalog(&bytes)
}

/// Open Design routes bare ids through one Chat Completions gateway; see
/// [`super::hosted_chat`] for the shared adapter.
pub struct OpenDesignFlavor;

impl HostedChatFlavor for OpenDesignFlavor {
    const KIND: ProviderKind = ProviderKind::OpenDesign;
    const LABEL: &'static str = "Open Design";
    const PROMPT_CACHE_KEY_FOR_GPT: bool = true;
    const FAST_COMPACTION_EXCLUDED: &'static [&'static str] = &["flash", "fast", "haiku", "mini"];
    const FAST_COMPACTION_MODEL: (&'static str, u64) = ("deepseek-v4.1-flash", 1_000_000);
    const SKIPS_ADAPTIVE_FOR_CLAUDE: bool = true;

    fn lookup(model_id: &str) -> Option<HostedModel> {
        if !is_open_design_model_id(model_id) {
            return None;
        }
        Some(HostedModel {
            accepts_images: open_design_model(model_id)
                .is_some_and(|model| model.accepts_images),
        })
    }
}

pub type OpenDesignAdapter = HostedChatAdapter<OpenDesignFlavor>;

#[cfg(test)]
mod tests {
    use super::{is_open_design_model_id, parse_open_design_catalog, OpenDesignAdapter};
    use crate::provider::{ProviderAdapter, ProviderKind};

    /// The shape `GET /v1/models` returns, trimmed to what the parser reads.
    const CATALOG: &str = r#"{"object":"list","data":[
        {"id":"deepseek-v4.1-flash","object":"model","owned_by":"vela",
         "architecture":{"input_modalities":["text","image"],"output_modalities":["text"]},
         "metadata":{"cost":"low","capability":"advanced","context_limit":1048000,"context_budget":328000,"output_budget":128000},
         "default":true,"enabled":true},
        {"id":"hy4-preview","object":"model",
         "architecture":{"input_modalities":["text"]},
         "metadata":{"context_limit":1048000,"context_budget":232000,"output_budget":32000},
         "default":false,"enabled":true},
        {"id":"retired-model","object":"model","enabled":false},
        {"id":"brand-new","object":"model"}
    ]}"#;

    #[test]
    fn catalog_uses_the_gateway_budgets_and_skips_disabled_models() {
        let models = parse_open_design_catalog(CATALOG.as_bytes()).expect("catalog");
        let ids: Vec<_> = models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(ids, ["deepseek-v4.1-flash", "hy4-preview", "brand-new"]);

        let flash = &models[0];
        assert_eq!(
            flash.context_window, 1_000_000,
            "the table's window, not the gateway budget"
        );
        assert_eq!(flash.max_output_tokens, 128_000);
        assert!(flash.accepts_images);
        assert!(flash.default);
        assert_eq!(flash.name, "DeepSeek V4.1 Flash");

        assert_eq!(
            models[1].context_window, 232_000,
            "unknown model: context_budget, not context_limit"
        );
        assert!(!models[1].accepts_images);
        assert_eq!(models[1].max_output_tokens, 32_000);

        // Unknown and without metadata: conservative defaults.
        assert_eq!(models[2].name, "brand-new");
        assert_eq!(models[2].context_window, 128_000);
        assert!(!models[2].accepts_images);
    }

    #[test]
    fn catalog_rejects_duplicates_and_empty_lists() {
        let duplicate = r#"{"data":[{"id":"a"},{"id":"a"}]}"#;
        assert!(parse_open_design_catalog(duplicate.as_bytes()).is_err());
        let empty = r#"{"object":"list","data":[{"id":"x","enabled":false}]}"#;
        assert!(parse_open_design_catalog(empty.as_bytes()).is_err());
        assert!(parse_open_design_catalog(b"[]").is_err());
    }

    #[test]
    fn adapter_speaks_chat_completions_under_its_own_kind() {
        assert!(is_open_design_model_id("deepseek-v4.1-flash"));
        assert!(!is_open_design_model_id("bad model"));
        let adapter = OpenDesignAdapter::new(
            super::OPEN_DESIGN_BASE_URL,
            "deepseek-v4.1-flash",
            "sk-amr-test",
            Some("high"),
        )
        .expect("adapter");
        assert_eq!(adapter.kind(), ProviderKind::OpenDesign);
        assert_eq!(adapter.wire_kind(), ProviderKind::OpenAiCompatible);
        let request =
            adapter.build_messages_request(&[crate::provider::ProviderMessage::user("hi")]);
        assert_eq!(request.url, super::OPEN_DESIGN_BASE_URL);
        assert!(request.body.contains("\"model\":\"deepseek-v4.1-flash\""));
        assert!(
            OpenDesignAdapter::new(super::OPEN_DESIGN_BASE_URL, "bad model", "k", None).is_err()
        );
    }
}
