use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use slim_core::provider::{
    devin_models, fetch_devin_model_configs, DevinCatalogEntry, DEVIN_DEFAULT_BASE_URL,
};

pub use crate::catalog::CatalogSource;
use crate::catalog::{self, MemoCache};

const LABEL: &str = "Devin";
const MAX_CATALOG_BYTES: usize = 4 * 1024 * 1024;
static REFRESH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static MEMO: MemoCache<DevinCatalogSnapshot> = MemoCache::new();

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DevinCatalogSnapshot {
    pub models: Vec<DevinCatalogEntry>,
    pub source: CatalogSource,
}

impl DevinCatalogSnapshot {
    pub fn find(&self, id: &str) -> Option<&DevinCatalogEntry> {
        self.models.iter().find(|m| m.id == id)
    }
}

#[derive(Deserialize, Serialize)]
struct CacheEntry {
    id: String,
    name: String,
    context_window: u64,
    max_output_tokens: u32,
    #[serde(default)]
    accepts_images: bool,
    #[serde(default)]
    model_router: bool,
    #[serde(default)]
    default: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    request_model: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    effort_routes: Vec<(String, String)>,
    #[serde(default)]
    parallel_tool_calls: bool,
}

#[derive(Clone)]
pub struct DevinCatalog {
    url: String,
    cache_path: PathBuf,
}

fn failure(message: &str) -> slim_core::ProviderError {
    catalog::catalog_failure(LABEL, message)
}

impl DevinCatalog {
    pub fn default_cache_path() -> Result<PathBuf, slim_core::ProviderError> {
        catalog::resolve_cache_path("SLIM_DEVIN_MODELS_FILE", "devin-models.json")
            .ok_or_else(|| failure("cache path is unsafe"))
    }

    pub fn production() -> Result<Self, slim_core::ProviderError> {
        Self::at(DEVIN_DEFAULT_BASE_URL, Self::default_cache_path()?)
    }

    pub fn cached_entry(model: &str) -> Option<DevinCatalogEntry> {
        let snapshot = Self::default_cache_path()
            .ok()
            .and_then(|p| Self::load_cache_from_path(&p).ok())
            .unwrap_or_else(Self::fallback_snapshot);
        snapshot.find(model).cloned()
    }

    pub fn at(
        url: impl Into<String>,
        cache_path: impl Into<PathBuf>,
    ) -> Result<Self, slim_core::ProviderError> {
        Ok(Self {
            url: url.into(),
            cache_path: cache_path.into(),
        })
    }

    fn fallback_snapshot() -> DevinCatalogSnapshot {
        DevinCatalogSnapshot {
            models: devin_models()
                .iter()
                .map(|m| DevinCatalogEntry {
                    id: m.id.to_owned(),
                    name: m.name.to_owned(),
                    context_window: m.context_window,
                    max_output_tokens: m.max_output_tokens,
                    accepts_images: m.accepts_images,
                    model_router: m.model_router,
                    default: m.id == slim_core::provider::DEVIN_DEFAULT_MODEL,
                    ..DevinCatalogEntry::default()
                })
                .collect(),
            source: CatalogSource::Fallback,
        }
    }

    pub fn load_or_fallback(&self) -> DevinCatalogSnapshot {
        Self::load_cache_from_path(&self.cache_path).unwrap_or_else(|_| Self::fallback_snapshot())
    }

    pub fn cache_is_fresh(&self, ttl: Duration) -> bool {
        catalog::cache_is_fresh(&self.cache_path, ttl)
    }

    pub async fn refresh(
        &self,
        api_key: &str,
    ) -> Result<DevinCatalogSnapshot, slim_core::ProviderError> {
        let _guard = REFRESH_LOCK.lock().await;
        self.refresh_unlocked(api_key).await
    }

    pub async fn refresh_if_stale(
        &self,
        api_key: &str,
        ttl: Duration,
    ) -> Result<Option<DevinCatalogSnapshot>, slim_core::ProviderError> {
        catalog::refresh_if_stale(&self.cache_path, ttl, &REFRESH_LOCK, || {
            self.refresh_unlocked(api_key)
        })
        .await
    }

    async fn refresh_unlocked(
        &self,
        api_key: &str,
    ) -> Result<DevinCatalogSnapshot, slim_core::ProviderError> {
        let client = catalog::http_client(slim_core::provider::PRODUCTION_CONNECT_TIMEOUT)
            .map_err(|_| failure("request failed"))?;
        let models = fetch_devin_model_configs(&client, &self.url, api_key).await?;
        let cache_models = models
            .iter()
            .map(|m| CacheEntry {
                id: m.id.clone(),
                name: m.name.clone(),
                context_window: m.context_window,
                max_output_tokens: m.max_output_tokens,
                accepts_images: m.accepts_images,
                model_router: m.model_router,
                default: m.default,
                request_model: m.request_model.clone(),
                effort_routes: m.effort_routes.clone(),
                parallel_tool_calls: m.parallel_tool_calls,
            })
            .collect();
        catalog::write_versioned_cache(
            self.cache_path.clone(),
            ".devin-models-",
            &MEMO,
            MAX_CATALOG_BYTES,
            LABEL,
            cache_models,
        )
        .await?;
        Ok(DevinCatalogSnapshot {
            models,
            source: CatalogSource::Live,
        })
    }

    fn load_cache_from_path(
        cache_path: &Path,
    ) -> Result<DevinCatalogSnapshot, slim_core::ProviderError> {
        catalog::read_versioned_cache(
            cache_path,
            &MEMO,
            MAX_CATALOG_BYTES,
            LABEL,
            |_| failure("cache I/O failed"),
            catalog::SCHEMA_CACHE_MESSAGES,
            |entries: Vec<CacheEntry>| {
                let models: Vec<DevinCatalogEntry> = entries
                    .into_iter()
                    .filter(|e| {
                        slim_core::provider::is_devin_model_id(&e.id)
                            && !slim_core::provider::is_fusion_devin_model_id(&e.id)
                    })
                    .map(|e| DevinCatalogEntry {
                        id: e.id,
                        name: e.name,
                        context_window: e.context_window.max(1),
                        max_output_tokens: e.max_output_tokens.max(1),
                        accepts_images: e.accepts_images,
                        model_router: e.model_router,
                        default: e.default,
                        request_model: e.request_model,
                        effort_routes: e.effort_routes,
                        parallel_tool_calls: e.parallel_tool_calls,
                    })
                    .collect();
                if models.is_empty() {
                    return Err(failure("cache is empty"));
                }
                Ok(DevinCatalogSnapshot {
                    models,
                    source: CatalogSource::Cache,
                })
            },
        )
    }
}
