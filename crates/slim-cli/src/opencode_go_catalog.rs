use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use slim_core::provider::{
    is_trusted_opencode_base_url, open_code_model, open_code_models, register_open_code_models,
    resolve_open_code_model, OpenCodeApi, OpenCodeModelSpec, OPENCODE_GO_CONSOLE_MODELS_URL,
    OPENCODE_GO_MODELS_URL, OPENCODE_GO_OPENAI_BASE_URL,
};

pub use crate::catalog::CatalogSource;
use crate::catalog::{self, DiskError, FetchError as BoundFetchError, MemoCache};
pub use crate::opencode_catalog::CatalogErrorKind;

const LABEL: &str = "OpenCode Go";
const CACHE_VERSION: u32 = 2;
const MAX_CATALOG_BYTES: usize = 4 * 1024 * 1024;
const MAX_CATALOG_ENTRIES: usize = 256;
const SUPPORTED_REASONING_LEVELS: &[&str] = &["low", "medium", "high", "xhigh", "max", "ultra"];

static MEMO: MemoCache<Vec<OpenCodeModelSpec>> = MemoCache::new();

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CatalogError {
    kind: CatalogErrorKind,
}

impl CatalogError {
    fn new(kind: CatalogErrorKind) -> Self {
        Self { kind }
    }

    pub fn kind(&self) -> CatalogErrorKind {
        self.kind
    }
}

impl fmt::Display for CatalogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            CatalogErrorKind::Oversized => write!(f, "{LABEL} catalog exceeds its bound"),
            CatalogErrorKind::InvalidSchema => write!(f, "{LABEL} catalog schema is invalid"),
            CatalogErrorKind::InvalidModelId => write!(f, "{LABEL} catalog model id is invalid"),
            CatalogErrorKind::DuplicateModelId => {
                write!(f, "{LABEL} catalog contains a duplicate model id")
            }
            CatalogErrorKind::Network => write!(f, "{LABEL} catalog request failed"),
            CatalogErrorKind::UnsafeCache => write!(f, "{LABEL} catalog cache path is unsafe"),
            CatalogErrorKind::CacheIo => write!(f, "{LABEL} catalog cache I/O failed"),
        }
    }
}

impl std::error::Error for CatalogError {}

type Kind = CatalogErrorKind;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CatalogSnapshot {
    pub models: Vec<OpenCodeModelSpec>,
    pub source: CatalogSource,
}

impl CatalogSnapshot {
    pub fn model_ids(&self) -> Vec<String> {
        self.models.iter().map(|m| m.id.clone()).collect()
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CacheDocument {
    version: u32,
    models: Vec<OpenCodeModelSpec>,
}

enum FetchError {
    Unauthorized,
    Other(Kind),
}

impl FetchError {
    fn into_kind(self) -> Kind {
        match self {
            Self::Unauthorized => Kind::Network,
            Self::Other(k) => k,
        }
    }
}

#[derive(Clone)]
pub struct OpenCodeCatalog {
    console_url: Option<String>,
    url: String,
    cache_path: PathBuf,
}

pub(crate) fn cache_path() -> Option<PathBuf> {
    catalog::resolve_cache_path("SLIM_OPENCODE_MODELS_FILE", "opencode-go-models.json")
}

pub fn resolve_model(id: &str) -> Option<OpenCodeModelSpec> {
    if let Some(spec) = resolve_open_code_model(id) {
        return Some(spec);
    }
    let path = cache_path()?;
    read_and_register_cached(&path).ok()?;
    resolve_open_code_model(id)
}

pub fn known_model(id: &str) -> bool {
    resolve_model(id).is_some()
}

fn map_disk(err: DiskError) -> Kind {
    match err {
        DiskError::Unsafe => Kind::UnsafeCache,
        DiskError::Oversized => Kind::Oversized,
        DiskError::Missing | DiskError::Io => Kind::CacheIo,
    }
}

impl OpenCodeCatalog {
    pub fn production() -> Result<Self, CatalogError> {
        let cache_path = cache_path().ok_or_else(|| CatalogError::new(Kind::UnsafeCache))?;
        Self::at_with_console(
            OPENCODE_GO_CONSOLE_MODELS_URL,
            OPENCODE_GO_MODELS_URL,
            cache_path,
        )
    }

    pub fn at(
        url: impl Into<String>,
        cache_path: impl Into<PathBuf>,
    ) -> Result<Self, CatalogError> {
        Ok(Self {
            console_url: None,
            url: url.into(),
            cache_path: cache_path.into(),
        })
    }

    pub fn at_with_console(
        console_url: impl Into<String>,
        url: impl Into<String>,
        cache_path: impl Into<PathBuf>,
    ) -> Result<Self, CatalogError> {
        Ok(Self {
            console_url: Some(console_url.into()),
            url: url.into(),
            cache_path: cache_path.into(),
        })
    }

    pub fn load_or_fallback(&self) -> CatalogSnapshot {
        match read_and_register_cached(&self.cache_path) {
            Ok(models) => CatalogSnapshot {
                models,
                source: CatalogSource::Cache,
            },
            Err(_) => CatalogSnapshot {
                models: open_code_models()
                    .iter()
                    .map(OpenCodeModelSpec::from)
                    .collect(),
                source: CatalogSource::Fallback,
            },
        }
    }

    pub async fn refresh(&self) -> Result<CatalogSnapshot, CatalogError> {
        self.refresh_with_key(None).await
    }

    pub async fn refresh_with_key(
        &self,
        api_key: Option<&str>,
    ) -> Result<CatalogSnapshot, CatalogError> {
        let key = api_key.map(str::trim).filter(|k| !k.is_empty());
        if let (Some(console_url), Some(key)) = (self.console_url.as_deref(), key) {
            if let Ok(models) = self.fetch_and_parse(console_url, Some(key)).await {
                self.publish_async(&models).await.map_err(CatalogError::new)?;
                return Ok(CatalogSnapshot {
                    models,
                    source: CatalogSource::Live,
                });
            }
        }
        let models = match self.fetch_and_parse(&self.url, key).await {
            Ok(models) => models,
            Err(FetchError::Unauthorized) if key.is_some() => self
                .fetch_and_parse(&self.url, None)
                .await
                .map_err(|e| CatalogError::new(e.into_kind()))?,
            Err(e) => return Err(CatalogError::new(e.into_kind())),
        };
        self.publish_async(&models).await.map_err(CatalogError::new)?;
        Ok(CatalogSnapshot {
            models,
            source: CatalogSource::Live,
        })
    }

    async fn publish_async(&self, models: &[OpenCodeModelSpec]) -> Result<(), Kind> {
        let path = self.cache_path.clone();
        let to_write = models.to_vec();
        tokio::task::spawn_blocking(move || {
            validate_cached_specs(&to_write)?;
            let bytes = serde_json::to_vec_pretty(&CacheDocument {
                version: CACHE_VERSION,
                models: to_write,
            })
            .map_err(|_| Kind::InvalidSchema)?;
            catalog::write_atomic(&path, ".opencode-go-models-", &bytes, MAX_CATALOG_BYTES)
                .map_err(map_disk)?;
            MEMO.invalidate(&path);
            Ok::<_, Kind>(())
        })
        .await
        .map_err(|_| Kind::CacheIo)??;
        register_open_code_models(models);
        Ok(())
    }

    async fn fetch_and_parse(
        &self,
        url: &str,
        api_key: Option<&str>,
    ) -> Result<Vec<OpenCodeModelSpec>, FetchError> {
        let client = catalog::http_client(Duration::from_secs(15))
            .map_err(|_| FetchError::Other(Kind::Network))?;
        let mut req = client.get(url).timeout(Duration::from_secs(15));
        if let Some(key) = api_key {
            req = req.bearer_auth(key);
        }
        let bytes = catalog::fetch_bounded(req, MAX_CATALOG_BYTES)
            .await
            .map_err(|e| match e {
                BoundFetchError::Unauthorized => FetchError::Unauthorized,
                BoundFetchError::Network => FetchError::Other(Kind::Network),
                BoundFetchError::Oversized => FetchError::Other(Kind::Oversized),
            })?;
        parse_specs_kind(&bytes).map_err(FetchError::Other)
    }
}

pub fn parse_catalog_specs(bytes: &[u8]) -> Result<Vec<OpenCodeModelSpec>, CatalogError> {
    parse_specs_kind(bytes).map_err(CatalogError::new)
}

pub fn parse_catalog(bytes: &[u8]) -> Result<Vec<String>, CatalogError> {
    parse_catalog_specs(bytes).map(|models| models.into_iter().map(|m| m.id).collect())
}

fn parse_specs_kind(bytes: &[u8]) -> Result<Vec<OpenCodeModelSpec>, Kind> {
    if bytes.len() > MAX_CATALOG_BYTES {
        return Err(Kind::Oversized);
    }
    let root: Value = serde_json::from_slice(bytes).map_err(|_| Kind::InvalidSchema)?;
    let object = root.as_object().ok_or(Kind::InvalidSchema)?;
    if object.get("object").and_then(Value::as_str) == Some("list") {
        let data = object
            .get("data")
            .and_then(Value::as_array)
            .ok_or(Kind::InvalidSchema)?;
        return parse_model_entries(data.iter().map(|item| (None, item)));
    }
    if let Some(go_provider) = object.get("opencode-go").and_then(Value::as_object) {
        if let Some(map) = go_provider.get("models").and_then(Value::as_object) {
            return parse_model_entries(map.iter().map(|(k, v)| (Some(k.as_str()), v)));
        }
        if let Some(list) = go_provider.get("models").and_then(Value::as_array) {
            return parse_model_entries(list.iter().map(|v| (None, v)));
        }
    }
    Err(Kind::InvalidSchema)
}

fn parse_model_entries<'a>(
    entries: impl ExactSizeIterator<Item = (Option<&'a str>, &'a Value)>,
) -> Result<Vec<OpenCodeModelSpec>, Kind> {
    if entries.len() > MAX_CATALOG_ENTRIES {
        return Err(Kind::InvalidSchema);
    }
    let mut seen = HashSet::with_capacity(entries.len());
    let mut specs = Vec::with_capacity(entries.len());
    for (fallback_id, item) in entries {
        let obj = item.as_object().ok_or(Kind::InvalidSchema)?;
        let id = obj
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .or(fallback_id)
            .ok_or(Kind::InvalidSchema)?;
        if !catalog::validate_model_id(id) {
            return Err(Kind::InvalidModelId);
        }
        if !seen.insert(id.to_owned()) {
            return Err(Kind::DuplicateModelId);
        }
        if obj.get("type").and_then(Value::as_str).is_some_and(|t| t != "chat") {
            continue;
        }
        specs.push(spec_from_json(id, obj));
    }
    if specs.is_empty() {
        return Err(Kind::InvalidSchema);
    }
    Ok(specs)
}

fn spec_from_json(id: &str, obj: &serde_json::Map<String, Value>) -> OpenCodeModelSpec {
    let bundled = open_code_model(id);
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_owned)
        .or_else(|| bundled.map(|m| m.name.to_owned()))
        .unwrap_or_else(|| id.to_owned());
    let (api, base_url) = parse_api_and_base_url(obj, bundled);
    let limit = obj.get("limit").and_then(Value::as_object);
    let context_window = limit
        .and_then(|l| l.get("context"))
        .and_then(Value::as_u64)
        .filter(|&n| n > 0)
        .or_else(|| bundled.and_then(|m| m.context_window));
    let max_output_tokens = limit
        .and_then(|l| l.get("output"))
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .filter(|&n| n > 0)
        .or_else(|| bundled.and_then(|m| m.max_output_tokens));
    let accepts_images = obj
        .get("modalities")
        .and_then(|m| m.get("input"))
        .and_then(Value::as_array)
        .map(|inputs| {
            inputs.iter().filter_map(Value::as_str).any(|mod_str| {
                mod_str.eq_ignore_ascii_case("image")
                    || mod_str
                        .get(..6)
                        .is_some_and(|p| p.eq_ignore_ascii_case("image/"))
            })
        })
        .unwrap_or_else(|| bundled.is_some_and(|m| m.accepts_images));
    let reasoning_levels = if let Some(caps) = obj.get("capabilities").and_then(Value::as_object) {
        caps.get("reasoning")
            .and_then(|r| r.get("effort"))
            .and_then(Value::as_array)
            .map(|levels| normalize_reasoning_levels(levels))
            .unwrap_or_default()
    } else {
        bundled
            .map(|m| m.reasoning_levels.iter().map(|s| (*s).to_owned()).collect())
            .unwrap_or_default()
    };
    OpenCodeModelSpec {
        id: id.to_owned(),
        name,
        api,
        context_window,
        max_output_tokens,
        accepts_images,
        reasoning_levels,
        base_url,
    }
}

fn parse_api_and_base_url(
    obj: &serde_json::Map<String, Value>,
    bundled: Option<&slim_core::provider::OpenCodeModel>,
) -> (OpenCodeApi, Option<String>) {
    let api_map = obj.get("api").and_then(Value::as_object);
    let trusted_base = |key: &str| -> Option<String> {
        api_map?
            .get(key)?
            .get("base_url")?
            .as_str()
            .filter(|u| is_trusted_opencode_base_url(u))
            .map(str::to_owned)
    };
    let map_kind = |name: &str| match name {
        "messages" => Some((OpenCodeApi::AnthropicMessages, trusted_base("messages"))),
        "responses" => Some((OpenCodeApi::Responses, trusted_base("responses"))),
        "chat-completions" => Some((OpenCodeApi::ChatCompletions, trusted_base("chat-completions"))),
        _ => None,
    };
    if let Some(hit) = obj.get("recommended_api").and_then(Value::as_str).and_then(map_kind) {
        return hit;
    }
    if let Some(map) = api_map {
        for key in ["messages", "responses", "chat-completions"] {
            if map.contains_key(key) {
                if let Some(hit) = map_kind(key) {
                    return hit;
                }
            }
        }
        return (
            OpenCodeApi::ChatCompletions,
            Some(OPENCODE_GO_OPENAI_BASE_URL.to_owned()),
        );
    }
    (
        bundled.map(|m| m.api).unwrap_or(OpenCodeApi::ChatCompletions),
        None,
    )
}

fn normalize_reasoning_levels(levels: &[Value]) -> Vec<String> {
    let mut out = Vec::new();
    for level in levels.iter().filter_map(Value::as_str) {
        let lower = level.trim().to_ascii_lowercase();
        if let Some(&canon) = SUPPORTED_REASONING_LEVELS.iter().find(|&&s| s == lower) {
            if !out.iter().any(|e| e == canon) {
                out.push(canon.to_owned());
            }
        }
    }
    out
}

fn read_and_register_cached(path: &Path) -> Result<Vec<OpenCodeModelSpec>, Kind> {
    let stamp = catalog::inspect_cache_file(path, MAX_CATALOG_BYTES).map_err(map_disk)?;
    if let Some(cached) = MEMO.get(path, stamp) {
        return Ok(cached);
    }
    let (bytes, stamp) = catalog::read_bounded(path, MAX_CATALOG_BYTES).map_err(map_disk)?;
    let doc: CacheDocument = serde_json::from_slice(&bytes).map_err(|_| Kind::InvalidSchema)?;
    if doc.version != CACHE_VERSION || doc.models.is_empty() {
        return Err(Kind::InvalidSchema);
    }
    validate_cached_specs(&doc.models)?;
    register_open_code_models(&doc.models);
    MEMO.insert(path, stamp, doc.models.clone());
    Ok(doc.models)
}

fn validate_cached_specs(models: &[OpenCodeModelSpec]) -> Result<(), Kind> {
    if models.is_empty() || models.len() > MAX_CATALOG_ENTRIES {
        return Err(Kind::InvalidSchema);
    }
    let mut unique = HashSet::with_capacity(models.len());
    for model in models {
        if !catalog::validate_model_id(&model.id) {
            return Err(Kind::InvalidModelId);
        }
        if model
            .base_url
            .as_deref()
            .is_some_and(|u| !is_trusted_opencode_base_url(u))
        {
            return Err(Kind::InvalidSchema);
        }
        if !unique.insert(model.id.as_str()) {
            return Err(Kind::DuplicateModelId);
        }
    }
    Ok(())
}
