use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use slim_core::provider::{probe_qoder_models, qoder_models, QoderCatalogEntry};

pub use crate::command_code_catalog::CatalogSource;

const MAX_CATALOG_BYTES: usize = 2 * 1024 * 1024;
static TEMP_NONCE: AtomicU64 = AtomicU64::new(1);
static REFRESH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct CachedQoderCatalogDisk {
    modified: Option<SystemTime>,
    len: u64,
    snapshot: QoderCatalogSnapshot,
}

static QODER_CATALOG_MEMORY_CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedQoderCatalogDisk>>> =
    OnceLock::new();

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

#[derive(Deserialize, Serialize)]
struct CacheDocument {
    version: u32,
    models: Vec<QoderCatalogEntry>,
}

#[derive(Clone)]
pub struct QoderCatalog {
    cache_path: PathBuf,
}

fn failure(message: &str) -> slim_core::ProviderError {
    slim_core::ProviderError::InvalidResponse {
        message: format!("Qoder catalog {message}"),
    }
}

impl QoderCatalog {
    pub fn production() -> Result<Self, slim_core::ProviderError> {
        let cache_path = if let Some(path) =
            std::env::var_os("SLIM_QODER_MODELS_FILE").filter(|path| !path.is_empty())
        {
            PathBuf::from(path)
        } else {
            let home =
                crate::auth::user_home_var().ok_or_else(|| failure("cache path is unsafe"))?;
            PathBuf::from(home).join(".slim").join("qoder-models.json")
        };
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
        let meta = fs::symlink_metadata(&self.cache_path).map_err(|_| failure("cache missing"))?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(failure("cache path is unsafe"));
        }
        if meta.len() as usize > MAX_CATALOG_BYTES {
            return Err(failure("cache exceeds size limit"));
        }
        let modified = meta.modified().ok();
        let len = meta.len();
        if let Some(cached) = QODER_CATALOG_MEMORY_CACHE
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&self.cache_path)
            .filter(|entry| entry.modified == modified && entry.len == len)
            .map(|entry| entry.snapshot.clone())
        {
            return Ok(cached);
        }
        let raw = fs::read(&self.cache_path).map_err(|_| failure("cache unreadable"))?;
        let doc: CacheDocument =
            serde_json::from_slice(&raw).map_err(|_| failure("cache is invalid JSON"))?;
        if doc.version != 1 {
            return Err(failure("cache version is unsupported"));
        }
        if doc.models.is_empty() {
            return Err(failure("cache is empty"));
        }
        let snapshot = QoderCatalogSnapshot {
            models: doc.models,
            source: CatalogSource::Cache,
        };
        let mut cache = QODER_CATALOG_MEMORY_CACHE
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if cache.len() >= 8 {
            cache.clear();
        }
        cache.insert(
            self.cache_path.clone(),
            CachedQoderCatalogDisk {
                modified,
                len,
                snapshot: snapshot.clone(),
            },
        );
        Ok(snapshot)
    }

    pub async fn refresh(
        &self,
        pat_token: Option<&str>,
    ) -> Result<QoderCatalogSnapshot, slim_core::ProviderError> {
        let _guard = REFRESH_LOCK.lock().await;
        let models = probe_qoder_models(pat_token)
            .await
            .map_err(|message| slim_core::ProviderError::Transport {
                safe_to_retry: false,
                message,
            })?;
        if models.is_empty() {
            return Ok(self.load_or_fallback());
        }
        let this = self.clone();
        let to_write = models.clone();
        let _ = tokio::task::spawn_blocking(move || this.write_cache(&to_write)).await;
        Ok(QoderCatalogSnapshot {
            models,
            source: CatalogSource::Live,
        })
    }

    fn write_cache(&self, models: &[QoderCatalogEntry]) -> Result<(), std::io::Error> {
        if fs::symlink_metadata(&self.cache_path)
            .is_ok_and(|meta| meta.file_type().is_symlink() || meta.is_dir())
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "unsafe cache path",
            ));
        }
        if let Some(parent) = self.cache_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let doc = CacheDocument {
            version: 1,
            models: models.to_vec(),
        };
        let bytes = serde_json::to_vec_pretty(&doc)?;
        if bytes.len() > MAX_CATALOG_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "cache exceeds size limit",
            ));
        }
        let nonce = TEMP_NONCE.fetch_add(1, Ordering::Relaxed);
        let tmp = self.cache_path.with_file_name(format!(
            ".qoder-models-{}-{nonce}.tmp",
            std::process::id()
        ));
        let result = (|| {
            let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
            f.write_all(&bytes)?;
            f.sync_all()?;
            drop(f);
            fs::rename(&tmp, &self.cache_path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_cache_rejects_unsupported_version() {
        let dir = std::env::temp_dir().join(format!(
            "slim-qoder-catalog-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cache_path = dir.join("qoder-models.json");
        fs::write(
            &cache_path,
            r#"{"version":2,"models":[{"id":"auto","display_name":"Auto","context_window":200000,"max_output_tokens":64000,"reasoning_levels":[]}]}"#,
        )
        .unwrap();
        let catalog = QoderCatalog { cache_path };
        assert!(catalog.load_cache().is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_or_fallback_returns_bundled_models() {
        let dir = std::env::temp_dir().join(format!(
            "slim-qoder-catalog-fallback-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let catalog = QoderCatalog {
            cache_path: dir.join("missing.json"),
        };
        let snap = catalog.load_or_fallback();
        assert_eq!(snap.source, CatalogSource::Fallback);
        assert_eq!(snap.models.len(), qoder_models().len());
        assert!(snap.find("auto").is_some());
    }
}
