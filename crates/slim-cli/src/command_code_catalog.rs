use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use slim_core::provider::{
    command_code_models, parse_command_code_catalog, CommandCodeCatalogEntry,
    COMMANDCODE_MODELS_URL,
};

const MAX_CATALOG_BYTES: usize = 1024 * 1024;
static TEMP_NONCE: AtomicU64 = AtomicU64::new(1);
static REFRESH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct MemoizedCache {
    path: PathBuf,
    stamp: Option<(SystemTime, u64)>,
    snapshot: CatalogSnapshot,
}

static MEMO_CACHE: Mutex<Option<MemoizedCache>> = Mutex::new(None);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CatalogSource {
    Live,
    Cache,
    Fallback,
}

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
    client: reqwest::Client,
}

impl CommandCodeCatalog {
    pub fn production() -> Result<Self, slim_core::ProviderError> {
        let cache_path = if let Some(path) = std::env::var_os("SLIM_COMMANDCODE_MODELS_FILE") {
            PathBuf::from(path)
        } else {
            let profile = crate::auth::user_home_var().ok_or_else(|| {
                slim_core::ProviderError::InvalidResponse {
                    message: "Command Code catalog cache path is unsafe".into(),
                }
            })?;
            PathBuf::from(profile)
                .join(".slim")
                .join("command-code-models.json")
        };
        Self::at(COMMANDCODE_MODELS_URL, cache_path)
    }

    pub fn at(
        url: impl Into<String>,
        cache_path: impl Into<PathBuf>,
    ) -> Result<Self, slim_core::ProviderError> {
        let client = slim_core::provider::shared_http_client(Duration::from_secs(15)).map_err(
            |_| slim_core::ProviderError::InvalidResponse {
                message: "Command Code catalog request failed".into(),
            },
        )?;
        Ok(Self {
            url: url.into(),
            cache_path: cache_path.into(),
            client,
        })
    }

    pub fn load_or_fallback(&self) -> CatalogSnapshot {
        self.load_cache().unwrap_or_else(|_| CatalogSnapshot {
            models: command_code_models()
                .iter()
                .map(|model| CommandCodeCatalogEntry {
                    id: model.id.to_owned(),
                    name: model.name.to_owned(),
                    context_window: model.context_window,
                })
                .collect(),
            source: CatalogSource::Fallback,
        })
    }

    pub fn cache_is_fresh(&self, ttl: Duration) -> bool {
        fs::symlink_metadata(&self.cache_path)
            .ok()
            .filter(|metadata| metadata.is_file())
            .and_then(|metadata| metadata.modified().ok())
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age <= ttl)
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
        let mut response = self
            .client
            .get(&self.url)
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|_| slim_core::ProviderError::InvalidResponse {
                message: "Command Code catalog request failed".into(),
            })?;
        if !response.status().is_success()
            || response
                .content_length()
                .is_some_and(|length| length > MAX_CATALOG_BYTES as u64)
        {
            return Err(slim_core::ProviderError::InvalidResponse {
                message: "Command Code catalog request failed".into(),
            });
        }
        let mut bytes = Vec::new();
        while let Some(chunk) =
            response
                .chunk()
                .await
                .map_err(|_| slim_core::ProviderError::InvalidResponse {
                    message: "Command Code catalog request failed".into(),
                })?
        {
            let next_len = bytes.len().saturating_add(chunk.len());
            if next_len > MAX_CATALOG_BYTES {
                return Err(slim_core::ProviderError::InvalidResponse {
                    message: "Command Code catalog exceeds its bound".into(),
                });
            }
            bytes.extend_from_slice(&chunk);
        }
        let models = parse_command_code_catalog(&bytes)?;
        let this = self.clone();
        let to_write = models.clone();
        tokio::task::spawn_blocking(move || this.write_cache(&to_write))
            .await
            .map_err(|_| slim_core::ProviderError::InvalidResponse {
                message: "Command Code catalog cache I/O failed".into(),
            })??;
        Ok(CatalogSnapshot {
            models,
            source: CatalogSource::Live,
        })
    }

    fn load_cache(&self) -> Result<CatalogSnapshot, slim_core::ProviderError> {
        let metadata = fs::symlink_metadata(&self.cache_path).map_err(|_| {
            slim_core::ProviderError::InvalidResponse {
                message: "Command Code catalog cache I/O failed".into(),
            }
        })?;
        if metadata.file_type().is_symlink()
            || !metadata.is_file()
            || metadata.len() > MAX_CATALOG_BYTES as u64
        {
            return Err(slim_core::ProviderError::InvalidResponse {
                message: "Command Code catalog cache path is unsafe".into(),
            });
        }
        let stamp = metadata.modified().ok().map(|m| (m, metadata.len()));
        if stamp.is_some() {
            if let Ok(guard) = MEMO_CACHE.lock() {
                if let Some(memo) = guard.as_ref() {
                    if memo.path == self.cache_path && memo.stamp == stamp {
                        return Ok(memo.snapshot.clone());
                    }
                }
            }
        }
        let bytes =
            fs::read(&self.cache_path).map_err(|_| slim_core::ProviderError::InvalidResponse {
                message: "Command Code catalog cache I/O failed".into(),
            })?;
        let document: CacheDocument = serde_json::from_slice(&bytes).map_err(|_| {
            slim_core::ProviderError::InvalidResponse {
                message: "Command Code catalog schema is invalid".into(),
            }
        })?;
        if document.version != 1 || document.models.is_empty() {
            return Err(slim_core::ProviderError::InvalidResponse {
                message: "Command Code catalog schema is invalid".into(),
            });
        }
        let snapshot = CatalogSnapshot {
            models: document
                .models
                .into_iter()
                .map(|entry| CommandCodeCatalogEntry {
                    id: entry.id,
                    name: entry.name,
                    context_window: entry.context_window.max(1),
                })
                .collect(),
            source: CatalogSource::Cache,
        };
        if let Ok(mut guard) = MEMO_CACHE.lock() {
            *guard = Some(MemoizedCache {
                path: self.cache_path.clone(),
                stamp,
                snapshot: snapshot.clone(),
            });
        }
        Ok(snapshot)
    }

    fn write_cache(
        &self,
        models: &[CommandCodeCatalogEntry],
    ) -> Result<(), slim_core::ProviderError> {
        let parent =
            self.cache_path
                .parent()
                .ok_or_else(|| slim_core::ProviderError::InvalidResponse {
                    message: "Command Code catalog cache path is unsafe".into(),
                })?;
        fs::create_dir_all(parent).map_err(|_| slim_core::ProviderError::InvalidResponse {
            message: "Command Code catalog cache I/O failed".into(),
        })?;
        let bytes = serde_json::to_vec_pretty(&CacheDocument {
            version: 1,
            models: models
                .iter()
                .map(|model| CacheEntry {
                    id: model.id.clone(),
                    name: model.name.clone(),
                    context_window: model.context_window,
                })
                .collect(),
        })
        .map_err(|_| slim_core::ProviderError::InvalidResponse {
            message: "Command Code catalog schema is invalid".into(),
        })?;
        let temporary = parent.join(format!(
            ".command-code-models-{}-{}.tmp",
            std::process::id(),
            TEMP_NONCE.fetch_add(1, Ordering::Relaxed)
        ));
        let result = (|| {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)
                .map_err(|_| slim_core::ProviderError::InvalidResponse {
                    message: "Command Code catalog cache I/O failed".into(),
                })?;
            file.write_all(&bytes)
                .and_then(|_| file.sync_all())
                .map_err(|_| slim_core::ProviderError::InvalidResponse {
                    message: "Command Code catalog cache I/O failed".into(),
                })?;
            drop(file);
            fs::rename(&temporary, &self.cache_path).map_err(|_| {
                slim_core::ProviderError::InvalidResponse {
                    message: "Command Code catalog cache I/O failed".into(),
                }
            })
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_cache_falls_back_to_bundled_models() {
        let dir = std::env::temp_dir().join(format!(
            "slim-command-code-catalog-oa11-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("command-code-models.json");
        fs::write(&path, r#"{"version":1,"models":[]}"#).unwrap();
        let catalog = CommandCodeCatalog::at("http://127.0.0.1:9/v1/models", &path).unwrap();
        let snapshot = catalog.load_or_fallback();
        assert_eq!(snapshot.source, CatalogSource::Fallback);
        assert!(!snapshot.models.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
