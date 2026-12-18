use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use slim_core::provider::{
    antigravity_models, probe_antigravity_models, AgyCredential, AntigravityCatalogEntry,
};

pub use crate::catalog::CatalogSource;
use crate::catalog::{self, DiskError, MemoCache};

const MAX_CATALOG_BYTES: usize = 2 * 1024 * 1024;
static REFRESH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static MEMO: MemoCache<AntigravityCatalogSnapshot> = MemoCache::new();

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AntigravityCatalogSnapshot {
    pub models: Vec<AntigravityCatalogEntry>,
    pub source: CatalogSource,
}

impl AntigravityCatalogSnapshot {
    pub fn find(&self, id: &str) -> Option<&AntigravityCatalogEntry> {
        self.models.iter().find(|m| m.id == id)
    }
}

#[derive(Deserialize, Serialize)]
struct CacheDocument {
    version: u32,
    models: Vec<AntigravityCatalogEntry>,
}

#[derive(Clone)]
pub struct AntigravityCatalog {
    cache_path: PathBuf,
}

fn failure(message: &str) -> slim_core::ProviderError {
    slim_core::ProviderError::InvalidResponse {
        message: format!("Antigravity catalog {message}"),
    }
}

impl AntigravityCatalog {
    pub fn production() -> Result<Self, slim_core::ProviderError> {
        let cache_path =
            catalog::resolve_cache_path("SLIM_ANTIGRAVITY_MODELS_FILE", "antigravity-models.json")
                .ok_or_else(|| failure("cache path is unsafe"))?;
        Ok(Self { cache_path })
    }

    pub fn load_or_fallback(&self) -> AntigravityCatalogSnapshot {
        self.load_cache().unwrap_or_else(|_| AntigravityCatalogSnapshot {
            models: antigravity_models()
                .iter()
                .map(|m| AntigravityCatalogEntry {
                    id: m.id.to_owned(),
                    display_name: m.display_name.to_owned(),
                    context_window: m.context_window,
                    max_output_tokens: m.max_output_tokens,
                    reasoning_levels: m.reasoning_levels.iter().map(|s| (*s).to_owned()).collect(),
                })
                .collect(),
            source: CatalogSource::Fallback,
        })
    }

    pub fn load_cache(&self) -> Result<AntigravityCatalogSnapshot, slim_core::ProviderError> {
        let stamp = catalog::inspect_cache_file(&self.cache_path, MAX_CATALOG_BYTES).map_err(
            |e| match e {
                DiskError::Missing => failure("cache missing"),
                DiskError::Unsafe => failure("cache path is unsafe"),
                DiskError::Oversized => failure("cache exceeds size limit"),
                DiskError::Io => failure("cache unreadable"),
            },
        )?;
        if let Some(cached) = MEMO.get(&self.cache_path, stamp) {
            return Ok(cached);
        }
        let (raw, stamp) = catalog::read_bounded(&self.cache_path, MAX_CATALOG_BYTES)
            .map_err(|_| failure("cache unreadable"))?;
        let doc: CacheDocument =
            serde_json::from_slice(&raw).map_err(|_| failure("cache is invalid JSON"))?;
        if doc.version != 1 {
            return Err(failure("cache version is unsupported"));
        }
        if doc.models.is_empty() {
            return Err(failure("cache is empty"));
        }
        let snapshot = AntigravityCatalogSnapshot {
            models: doc.models,
            source: CatalogSource::Cache,
        };
        MEMO.insert(&self.cache_path, stamp, snapshot.clone());
        Ok(snapshot)
    }

    pub async fn refresh(
        &self,
        cred: &AgyCredential,
    ) -> Result<AntigravityCatalogSnapshot, slim_core::ProviderError> {
        let _guard = REFRESH_LOCK.lock().await;
        let client = catalog::http_client(slim_core::provider::PRODUCTION_CONNECT_TIMEOUT)
            .map_err(|_| failure("HTTP client failed"))?;
        let models = probe_antigravity_models(&client, cred).await.map_err(|message| {
            slim_core::ProviderError::Transport {
                safe_to_retry: false,
                message,
            }
        })?;
        if models.is_empty() {
            return Ok(self.load_or_fallback());
        }
        let path = self.cache_path.clone();
        let to_write = models.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let doc = CacheDocument {
                version: 1,
                models: to_write,
            };
            if let Ok(bytes) = serde_json::to_vec_pretty(&doc) {
                if catalog::write_atomic(&path, ".antigravity-models-", &bytes, MAX_CATALOG_BYTES)
                    .is_ok()
                {
                    MEMO.invalidate(&path);
                }
            }
        })
        .await;
        Ok(AntigravityCatalogSnapshot {
            models,
            source: CatalogSource::Live,
        })
    }
}
