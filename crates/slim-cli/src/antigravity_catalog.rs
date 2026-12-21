use std::path::PathBuf;

use slim_core::provider::{
    antigravity_models, probe_antigravity_models, AgyCredential, AntigravityCatalogEntry,
};

pub use crate::catalog::CatalogSource;
use crate::catalog::{self, MemoCache};

const LABEL: &str = "Antigravity";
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

#[derive(Clone)]
pub struct AntigravityCatalog {
    cache_path: PathBuf,
}

impl AntigravityCatalog {
    pub fn production() -> Result<Self, slim_core::ProviderError> {
        let cache_path =
            catalog::resolve_cache_path("SLIM_ANTIGRAVITY_MODELS_FILE", "antigravity-models.json")
                .ok_or_else(|| catalog::catalog_failure(LABEL, "cache path is unsafe"))?;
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
        catalog::read_versioned_cache(
            &self.cache_path,
            &MEMO,
            MAX_CATALOG_BYTES,
            LABEL,
            |e| catalog::cli_disk_error(LABEL, e),
            catalog::CLI_CACHE_MESSAGES,
            |models| {
                Ok(AntigravityCatalogSnapshot {
                    models,
                    source: CatalogSource::Cache,
                })
            },
        )
    }

    pub async fn refresh(
        &self,
        cred: &AgyCredential,
    ) -> Result<AntigravityCatalogSnapshot, slim_core::ProviderError> {
        let _guard = REFRESH_LOCK.lock().await;
        let client = catalog::http_client(slim_core::provider::PRODUCTION_CONNECT_TIMEOUT)
            .map_err(|_| catalog::catalog_failure(LABEL, "HTTP client failed"))?;
        let models = probe_antigravity_models(&client, cred).await.map_err(|message| {
            slim_core::ProviderError::Transport {
                safe_to_retry: false,
                message,
            }
        })?;
        if models.is_empty() {
            return Ok(self.load_or_fallback());
        }
        let _ = catalog::write_versioned_cache(
            self.cache_path.clone(),
            ".antigravity-models-",
            &MEMO,
            MAX_CATALOG_BYTES,
            LABEL,
            models.clone(),
        )
        .await;
        Ok(AntigravityCatalogSnapshot {
            models,
            source: CatalogSource::Live,
        })
    }
}
