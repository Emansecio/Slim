use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use slim_core::provider::{
    fetch_open_design_catalog, open_design_models, OpenDesignCatalogEntry, OPEN_DESIGN_MODELS_URL,
};

pub use crate::catalog::CatalogSource;
use crate::catalog::{self, MemoCache};

const MAX_CATALOG_BYTES: usize = 1024 * 1024;
static REFRESH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static MEMO: MemoCache<OpenDesignCatalogSnapshot> = MemoCache::new();

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OpenDesignCatalogSnapshot {
    pub models: Vec<OpenDesignCatalogEntry>,
    pub source: CatalogSource,
}

impl OpenDesignCatalogSnapshot {
    pub fn find(&self, id: &str) -> Option<&OpenDesignCatalogEntry> {
        self.models.iter().find(|m| m.id == id)
    }
}

#[derive(Deserialize, Serialize)]
struct CacheDocument {
    version: u32,
    models: Vec<CacheEntry>,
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
    default: bool,
}

#[derive(Clone)]
pub struct OpenDesignCatalog {
    url: String,
    cache_path: PathBuf,
}

fn failure(message: &str) -> slim_core::ProviderError {
    slim_core::ProviderError::InvalidResponse {
        message: format!("Open Design catalog {message}"),
    }
}

impl OpenDesignCatalog {
    pub fn production() -> Result<Self, slim_core::ProviderError> {
        let cache_path = catalog::resolve_cache_path(
            "SLIM_OPEN_DESIGN_MODELS_FILE",
            "open-design-models.json",
        )
        .ok_or_else(|| failure("cache path is unsafe"))?;
        Self::at(OPEN_DESIGN_MODELS_URL, cache_path)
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

    pub fn load_or_fallback(&self) -> OpenDesignCatalogSnapshot {
        self.load_cache().unwrap_or_else(|_| OpenDesignCatalogSnapshot {
            models: open_design_models()
                .iter()
                .map(|m| OpenDesignCatalogEntry {
                    id: m.id.to_owned(),
                    name: m.name.to_owned(),
                    context_window: m.context_window,
                    max_output_tokens: m.max_output_tokens,
                    accepts_images: m.accepts_images,
                    default: m.id == slim_core::provider::OPEN_DESIGN_DEFAULT_MODEL,
                })
                .collect(),
            source: CatalogSource::Fallback,
        })
    }

    pub fn cache_is_fresh(&self, ttl: Duration) -> bool {
        catalog::cache_is_fresh(&self.cache_path, ttl)
    }

    pub async fn refresh(
        &self,
        api_key: &str,
    ) -> Result<OpenDesignCatalogSnapshot, slim_core::ProviderError> {
        let _guard = REFRESH_LOCK.lock().await;
        self.refresh_unlocked(api_key).await
    }

    pub async fn refresh_if_stale(
        &self,
        api_key: &str,
        ttl: Duration,
    ) -> Result<Option<OpenDesignCatalogSnapshot>, slim_core::ProviderError> {
        if self.cache_is_fresh(ttl) {
            return Ok(None);
        }
        let _guard = REFRESH_LOCK.lock().await;
        if self.cache_is_fresh(ttl) {
            return Ok(None);
        }
        self.refresh_unlocked(api_key).await.map(Some)
    }

    async fn refresh_unlocked(
        &self,
        api_key: &str,
    ) -> Result<OpenDesignCatalogSnapshot, slim_core::ProviderError> {
        let client = catalog::http_client(Duration::from_secs(15))
            .map_err(|_| failure("request failed"))?;
        let models = fetch_open_design_catalog(&client, &self.url, api_key).await?;
        let path = self.cache_path.clone();
        let to_write = models.clone();
        tokio::task::spawn_blocking(move || {
            let bytes = serde_json::to_vec_pretty(&CacheDocument {
                version: 1,
                models: to_write
                    .iter()
                    .map(|m| CacheEntry {
                        id: m.id.clone(),
                        name: m.name.clone(),
                        context_window: m.context_window,
                        max_output_tokens: m.max_output_tokens,
                        accepts_images: m.accepts_images,
                        default: m.default,
                    })
                    .collect(),
            })
            .map_err(|_| failure("schema is invalid"))?;
            catalog::write_atomic(&path, ".open-design-models-", &bytes, MAX_CATALOG_BYTES)
                .map_err(|_| failure("cache I/O failed"))?;
            MEMO.invalidate(&path);
            Ok::<_, slim_core::ProviderError>(())
        })
        .await
        .map_err(|_| failure("cache I/O failed"))??;
        Ok(OpenDesignCatalogSnapshot {
            models,
            source: CatalogSource::Live,
        })
    }

    fn load_cache(&self) -> Result<OpenDesignCatalogSnapshot, slim_core::ProviderError> {
        let stamp = catalog::inspect_cache_file(&self.cache_path, MAX_CATALOG_BYTES)
            .map_err(|_| failure("cache I/O failed"))?;
        if let Some(cached) = MEMO.get(&self.cache_path, stamp) {
            return Ok(cached);
        }
        let (bytes, stamp) = catalog::read_bounded(&self.cache_path, MAX_CATALOG_BYTES)
            .map_err(|_| failure("cache I/O failed"))?;
        let doc: CacheDocument =
            serde_json::from_slice(&bytes).map_err(|_| failure("schema is invalid"))?;
        if doc.version != 1 || doc.models.is_empty() {
            return Err(failure("schema is invalid"));
        }
        let models: Vec<OpenDesignCatalogEntry> = doc
            .models
            .into_iter()
            .filter(|e| slim_core::provider::is_open_design_model_id(&e.id))
            .map(|e| OpenDesignCatalogEntry {
                id: e.id,
                name: e.name,
                context_window: e.context_window.max(1),
                max_output_tokens: e.max_output_tokens.max(1),
                accepts_images: e.accepts_images,
                default: e.default,
            })
            .collect();
        if models.is_empty() {
            return Err(failure("cache is empty"));
        }
        let snapshot = OpenDesignCatalogSnapshot {
            models,
            source: CatalogSource::Cache,
        };
        MEMO.insert(&self.cache_path, stamp, snapshot.clone());
        Ok(snapshot)
    }
}
