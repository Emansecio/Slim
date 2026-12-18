use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use slim_core::provider::{
    command_code_models, parse_command_code_catalog, CommandCodeCatalogEntry,
    COMMANDCODE_MODELS_URL,
};

pub use crate::catalog::CatalogSource;
use crate::catalog::{self, FetchError, MemoCache};

const MAX_CATALOG_BYTES: usize = 1024 * 1024;
static REFRESH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static MEMO: MemoCache<CatalogSnapshot> = MemoCache::new();

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CatalogSnapshot {
    pub models: Vec<CommandCodeCatalogEntry>,
    pub source: CatalogSource,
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
}

#[derive(Clone)]
pub struct CommandCodeCatalog {
    url: String,
    cache_path: PathBuf,
}

fn failure(message: &str) -> slim_core::ProviderError {
    slim_core::ProviderError::InvalidResponse {
        message: format!("Command Code catalog {message}"),
    }
}

impl CommandCodeCatalog {
    pub fn production() -> Result<Self, slim_core::ProviderError> {
        let cache_path = catalog::resolve_cache_path(
            "SLIM_COMMANDCODE_MODELS_FILE",
            "command-code-models.json",
        )
        .ok_or_else(|| failure("cache path is unsafe"))?;
        Self::at(COMMANDCODE_MODELS_URL, cache_path)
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

    pub fn load_or_fallback(&self) -> CatalogSnapshot {
        self.load_cache().unwrap_or_else(|_| CatalogSnapshot {
            models: command_code_models()
                .iter()
                .map(|m| CommandCodeCatalogEntry {
                    id: m.id.to_owned(),
                    name: m.name.to_owned(),
                    context_window: m.context_window,
                })
                .collect(),
            source: CatalogSource::Fallback,
        })
    }

    pub fn cache_is_fresh(&self, ttl: Duration) -> bool {
        catalog::cache_is_fresh(&self.cache_path, ttl)
    }

    pub async fn refresh(&self) -> Result<CatalogSnapshot, slim_core::ProviderError> {
        let _guard = REFRESH_LOCK.lock().await;
        self.refresh_unlocked().await
    }

    pub async fn refresh_if_stale(
        &self,
        ttl: Duration,
    ) -> Result<Option<CatalogSnapshot>, slim_core::ProviderError> {
        if self.cache_is_fresh(ttl) {
            return Ok(None);
        }
        let _guard = REFRESH_LOCK.lock().await;
        if self.cache_is_fresh(ttl) {
            return Ok(None);
        }
        self.refresh_unlocked().await.map(Some)
    }

    async fn refresh_unlocked(&self) -> Result<CatalogSnapshot, slim_core::ProviderError> {
        let client = catalog::http_client(Duration::from_secs(15))
            .map_err(|_| failure("request failed"))?;
        let req = client.get(&self.url).timeout(Duration::from_secs(15));
        let bytes = catalog::fetch_bounded(req, MAX_CATALOG_BYTES)
            .await
            .map_err(|e| match e {
                FetchError::Oversized => failure("exceeds its bound"),
                FetchError::Unauthorized | FetchError::Network => failure("request failed"),
            })?;
        let models = parse_command_code_catalog(&bytes)?;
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
                    })
                    .collect(),
            })
            .map_err(|_| failure("schema is invalid"))?;
            catalog::write_atomic(&path, ".command-code-models-", &bytes, MAX_CATALOG_BYTES)
                .map_err(|_| failure("cache I/O failed"))?;
            MEMO.invalidate(&path);
            Ok::<_, slim_core::ProviderError>(())
        })
        .await
        .map_err(|_| failure("cache I/O failed"))??;
        Ok(CatalogSnapshot {
            models,
            source: CatalogSource::Live,
        })
    }

    fn load_cache(&self) -> Result<CatalogSnapshot, slim_core::ProviderError> {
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
        let snapshot = CatalogSnapshot {
            models: doc
                .models
                .into_iter()
                .map(|e| CommandCodeCatalogEntry {
                    id: e.id,
                    name: e.name,
                    context_window: e.context_window.max(1),
                })
                .collect(),
            source: CatalogSource::Cache,
        };
        MEMO.insert(&self.cache_path, stamp, snapshot.clone());
        Ok(snapshot)
    }
}
