use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use slim_core::provider::{
    antigravity_models, probe_antigravity_models, AgyCredential, AntigravityCatalogEntry,
};

pub use crate::command_code_catalog::CatalogSource;

const MAX_CATALOG_BYTES: usize = 2 * 1024 * 1024;
static TEMP_NONCE: AtomicU64 = AtomicU64::new(1);
static REFRESH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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
    client: reqwest::Client,
}

fn failure(message: &str) -> slim_core::ProviderError {
    slim_core::ProviderError::InvalidResponse {
        message: format!("Antigravity catalog {message}"),
    }
}

impl AntigravityCatalog {
    pub fn production() -> Result<Self, slim_core::ProviderError> {
        let cache_path = if let Some(path) = std::env::var_os("SLIM_ANTIGRAVITY_MODELS_FILE") {
            PathBuf::from(path)
        } else {
            let home =
                crate::auth::user_home_var().ok_or_else(|| failure("cache path is unsafe"))?;
            PathBuf::from(home)
                .join(".slim")
                .join("antigravity-models.json")
        };
        let client = slim_core::provider::shared_http_client(Duration::from_secs(30))
            .map_err(|_| failure("HTTP client failed"))?;
        Ok(Self { cache_path, client })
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
        let meta = fs::metadata(&self.cache_path).map_err(|_| failure("cache missing"))?;
        if meta.len() as usize > MAX_CATALOG_BYTES {
            return Err(failure("cache exceeds size limit"));
        }
        let raw = fs::read(&self.cache_path).map_err(|_| failure("cache unreadable"))?;
        let doc: CacheDocument =
            serde_json::from_slice(&raw).map_err(|_| failure("cache is invalid JSON"))?;
        if doc.models.is_empty() {
            return Err(failure("cache is empty"));
        }
        Ok(AntigravityCatalogSnapshot {
            models: doc.models,
            source: CatalogSource::Cache,
        })
    }

    pub async fn refresh(
        &self,
        cred: &AgyCredential,
    ) -> Result<AntigravityCatalogSnapshot, slim_core::ProviderError> {
        let _guard = REFRESH_LOCK.lock().await;
        let models = probe_antigravity_models(&self.client, cred)
            .await
            .map_err(|message| slim_core::ProviderError::Transport {
                safe_to_retry: false,
                message,
            })?;
        if models.is_empty() {
            return Ok(self.load_or_fallback());
        }
        let _ = self.write_cache(&models);
        Ok(AntigravityCatalogSnapshot {
            models,
            source: CatalogSource::Live,
        })
    }

    fn write_cache(&self, models: &[AntigravityCatalogEntry]) -> Result<(), std::io::Error> {
        if let Some(parent) = self.cache_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let doc = CacheDocument {
            version: 1,
            models: models.to_vec(),
        };
        let bytes = serde_json::to_vec_pretty(&doc)?;
        let nonce = TEMP_NONCE.fetch_add(1, Ordering::Relaxed);
        let tmp = self.cache_path.with_file_name(format!(
            ".antigravity-models-{}-{nonce}.tmp",
            std::process::id()
        ));
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        fs::rename(&tmp, &self.cache_path)?;
        Ok(())
    }
}
