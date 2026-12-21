use std::path::PathBuf;

use slim_core::provider::{probe_qoder_models, qoder_models, QoderCatalogEntry};

pub use crate::catalog::CatalogSource;
use crate::catalog::{self, MemoCache};

const LABEL: &str = "Qoder";
const MAX_CATALOG_BYTES: usize = 2 * 1024 * 1024;
static REFRESH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static MEMO: MemoCache<QoderCatalogSnapshot> = MemoCache::new();

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QoderCatalogSnapshot {
    pub models: Vec<QoderCatalogEntry>,
    pub source: CatalogSource,
}

impl QoderCatalogSnapshot {
    pub fn find(&self, id: &str) -> Option<&QoderCatalogEntry> {
        self.models.iter().find(|m| m.id == id)
    }
}

#[derive(Clone)]
pub struct QoderCatalog {
    cache_path: PathBuf,
}

impl QoderCatalog {
    pub fn production() -> Result<Self, slim_core::ProviderError> {
        let cache_path = catalog::resolve_cache_path("SLIM_QODER_MODELS_FILE", "qoder-models.json")
            .ok_or_else(|| catalog::catalog_failure(LABEL, "cache path is unsafe"))?;
        Ok(Self { cache_path })
    }

    pub fn load_or_fallback(&self) -> QoderCatalogSnapshot {
        self.load_cache().unwrap_or_else(|_| QoderCatalogSnapshot {
            models: qoder_models()
                .iter()
                .map(|m| QoderCatalogEntry {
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

    pub fn load_cache(&self) -> Result<QoderCatalogSnapshot, slim_core::ProviderError> {
        catalog::read_versioned_cache(
            &self.cache_path,
            &MEMO,
            MAX_CATALOG_BYTES,
            LABEL,
            |e| catalog::cli_disk_error(LABEL, e),
            catalog::CLI_CACHE_MESSAGES,
            |models| {
                Ok(QoderCatalogSnapshot {
                    models,
                    source: CatalogSource::Cache,
                })
            },
        )
    }

    pub async fn refresh(
        &self,
        pat_token: Option<&str>,
    ) -> Result<QoderCatalogSnapshot, slim_core::ProviderError> {
        let _guard = REFRESH_LOCK.lock().await;
        let models = probe_qoder_models(pat_token).await.map_err(|message| {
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
            ".qoder-models-",
            &MEMO,
            MAX_CATALOG_BYTES,
            LABEL,
            models.clone(),
        )
        .await;
        Ok(QoderCatalogSnapshot {
            models,
            source: CatalogSource::Live,
        })
    }
}
