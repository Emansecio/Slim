use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use slim_core::provider::{
    codex_models_url, parse_codex_catalog, parse_codex_catalog_entries, CodexCatalogEntry,
    CodexCatalogError as CoreCatalogError,
};

use crate::catalog::{self, DiskError, FetchError, MemoCache};

const MAX_CATALOG_BYTES: usize = 1024 * 1024;
const CACHE_TTL: Duration = Duration::from_secs(300);
const CATALOG_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CodexCatalogError {
    Empty,
    InvalidSchema,
    DuplicateSlug,
    Oversized,
    Network,
    UnsafeCache,
    CacheIo,
}

impl From<CoreCatalogError> for CodexCatalogError {
    fn from(error: CoreCatalogError) -> Self {
        match error {
            CoreCatalogError::InvalidSchema => Self::InvalidSchema,
            CoreCatalogError::DuplicateSlug => Self::DuplicateSlug,
            CoreCatalogError::Oversized => Self::Oversized,
        }
    }
}

impl fmt::Display for CodexCatalogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "Codex catalog contained no models",
            Self::InvalidSchema => "Codex catalog schema is invalid",
            Self::DuplicateSlug => "Codex catalog contains a duplicate model slug",
            Self::Oversized => "Codex catalog exceeds its bound",
            Self::Network => "Codex catalog request failed",
            Self::UnsafeCache => "Codex catalog cache path is unsafe",
            Self::CacheIo => "Codex catalog cache I/O failed",
        })
    }
}

impl std::error::Error for CodexCatalogError {}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CodexCatalogSnapshot {
    pub entries: Vec<CodexCatalogEntry>,
}

struct MemoryCache {
    cache_path: PathBuf,
    key: String,
    expires_at: Instant,
    entries: Vec<CodexCatalogEntry>,
}

static MEMORY_CACHE: Mutex<Option<MemoryCache>> = Mutex::new(None);
static LAST_REFRESH: Mutex<Option<HashMap<String, Instant>>> = Mutex::new(None);
static LIVE_SLUGS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static CACHED_SLUGS: MemoCache<Vec<String>> = MemoCache::new();

fn remember_slugs(entries: &[CodexCatalogEntry]) {
    if let Ok(mut slugs) = LIVE_SLUGS.lock() {
        *slugs = entries.iter().map(|e| e.slug.clone()).collect();
    }
}

pub(crate) fn known_codex_slug(model: &str, cache_path: &Path) -> bool {
    let model = model.trim();
    slim_core::provider::codex_model(model).is_some()
        || LIVE_SLUGS
            .lock()
            .is_ok_and(|slugs| slugs.iter().any(|s| s == model))
        || cached_slugs(cache_path).iter().any(|s| s == model)
}

fn cached_slugs(cache_path: &Path) -> Vec<String> {
    let Ok(stamp) = catalog::inspect_cache_file(cache_path, MAX_CATALOG_BYTES) else {
        return Vec::new();
    };
    if let Some(slugs) = CACHED_SLUGS.get(cache_path, stamp) {
        return slugs;
    }
    let Ok(Some((entries, _))) = read_cache_inner(cache_path, None) else {
        return Vec::new();
    };
    let slugs: Vec<String> = entries.into_iter().map(|e| e.slug).collect();
    CACHED_SLUGS.insert(cache_path, stamp, slugs.clone());
    slugs
}

#[derive(Clone)]
pub struct CodexCatalog {
    cache_path: PathBuf,
}

pub(crate) fn codex_cache_path() -> Option<PathBuf> {
    catalog::resolve_cache_path("SLIM_CODEX_MODELS_FILE", "codex-models.json")
}

pub(crate) fn known_codex_model(model: &str) -> bool {
    codex_cache_path().is_some_and(|p| known_codex_slug(model, &p))
}

impl CodexCatalog {
    pub fn production() -> Result<Self, CodexCatalogError> {
        let cache_path = codex_cache_path().ok_or(CodexCatalogError::UnsafeCache)?;
        Self::at(cache_path)
    }

    pub fn at(cache_path: impl Into<PathBuf>) -> Result<Self, CodexCatalogError> {
        Ok(Self {
            cache_path: cache_path.into(),
        })
    }

    pub async fn load(
        &self,
        endpoint: &str,
        access_token: &str,
        account_id: &str,
    ) -> Result<CodexCatalogSnapshot, CodexCatalogError> {
        if let Some(snapshot) = self.load_cached_inner(endpoint, account_id, true)? {
            return Ok(snapshot);
        }
        fetch_codex_catalog(endpoint, access_token, account_id, &self.cache_path).await
    }

    pub fn load_cached(
        &self,
        endpoint: &str,
        account_id: &str,
    ) -> Result<Option<CodexCatalogSnapshot>, CodexCatalogError> {
        self.load_cached_inner(endpoint, account_id, false)
    }

    fn load_cached_inner(
        &self,
        endpoint: &str,
        account_id: &str,
        require_fresh: bool,
    ) -> Result<Option<CodexCatalogSnapshot>, CodexCatalogError> {
        let key = catalog_key(endpoint, account_id);
        let now = Instant::now();
        if let Ok(guard) = MEMORY_CACHE.lock() {
            if let Some(cache) = guard.as_ref() {
                if cache.cache_path == self.cache_path && cache.key == key && now < cache.expires_at
                {
                    return Ok(Some(CodexCatalogSnapshot {
                        entries: cache.entries.clone(),
                    }));
                }
            }
        }
        let Some((entries, remaining)) = read_cache_with_ttl(&self.cache_path, &key, CACHE_TTL)?
        else {
            return Ok(None);
        };
        if require_fresh && remaining.is_none() {
            return Ok(None);
        }
        if let Some(remaining) = remaining {
            if let Ok(mut guard) = MEMORY_CACHE.lock() {
                *guard = Some(MemoryCache {
                    cache_path: self.cache_path.clone(),
                    key,
                    expires_at: Instant::now() + remaining,
                    entries: entries.clone(),
                });
            }
        }
        Ok(Some(CodexCatalogSnapshot { entries }))
    }

    pub fn refresh_in_background(&self, endpoint: &str, access_token: &str, account_id: &str) {
        // Check Tokio runtime availability before recording LAST_REFRESH so
        // calls outside a runtime do not suppress refreshes for CACHE_TTL.
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let key = catalog_key(endpoint, account_id);
        let should_refresh = LAST_REFRESH.lock().is_ok_and(|mut guard| {
            let map = guard.get_or_insert_with(HashMap::new);
            let now = Instant::now();
            if map.len() >= 16 {
                map.retain(|_, next| *next > now);
            }
            if map.get(&key).is_some_and(|next| now < *next) {
                return false;
            }
            map.insert(key.clone(), now + CACHE_TTL);
            true
        });
        if !should_refresh {
            return;
        }
        let endpoint = endpoint.to_owned();
        let access_token = access_token.to_owned();
        let account_id = account_id.to_owned();
        let cache_path = self.cache_path.clone();
        handle.spawn(async move {
            if fetch_codex_catalog(&endpoint, &access_token, &account_id, &cache_path)
                .await
                .is_err()
            {
                if let Ok(mut guard) = LAST_REFRESH.lock() {
                    if let Some(map) = guard.as_mut() {
                        map.insert(key, Instant::now() + Duration::from_secs(30));
                    }
                }
            }
        });
    }
}

fn catalog_key(endpoint: &str, account_id: &str) -> String {
    format!("{:x}", Sha256::digest(format!("{endpoint}\0{account_id}")))
}

fn read_cache_with_ttl(
    path: &Path,
    scope: &str,
    ttl: Duration,
) -> Result<Option<(Vec<CodexCatalogEntry>, Option<Duration>)>, CodexCatalogError> {
    let Some((entries, modified)) = read_cache_inner(path, Some(scope))? else {
        return Ok(None);
    };
    if entries.is_empty() {
        return Err(CodexCatalogError::Empty);
    }
    let remaining = modified
        .and_then(|t| t.elapsed().ok())
        .and_then(|age| ttl.checked_sub(age))
        .filter(|rem| !rem.is_zero());
    remember_slugs(&entries);
    Ok(Some((entries, remaining)))
}

fn read_cache_inner(
    path: &Path,
    scope: Option<&str>,
) -> Result<Option<(Vec<CodexCatalogEntry>, Option<SystemTime>)>, CodexCatalogError> {
    let (bytes, _) = match catalog::read_bounded(path, MAX_CATALOG_BYTES) {
        Ok(ok) => ok,
        Err(DiskError::Missing) => return Ok(None),
        Err(DiskError::Unsafe) => return Err(CodexCatalogError::UnsafeCache),
        Err(DiskError::Oversized) => return Err(CodexCatalogError::Oversized),
        Err(DiskError::Io) => return Err(CodexCatalogError::CacheIo),
    };
    let modified = std::fs::symlink_metadata(path)
        .ok()
        .and_then(|m| m.modified().ok());
    #[derive(serde::Deserialize)]
    struct CodexCacheFile {
        version: u64,
        scope: Option<String>,
        entries: Vec<serde_json::Value>,
    }
    let doc: CodexCacheFile =
        serde_json::from_slice(&bytes).map_err(|_| CodexCatalogError::InvalidSchema)?;
    if let Some(scope) = scope {
        if doc.version != 1 {
            return Err(CodexCatalogError::InvalidSchema);
        }
        if doc.scope.as_deref() != Some(scope) {
            return Ok(None);
        }
    }
    parse_codex_catalog_entries(&doc.entries)
        .map(|entries| Some((entries, modified)))
        .map_err(CodexCatalogError::from)
}

pub fn should_fetch_live_codex_catalog(endpoint: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(endpoint) else {
        return endpoint.contains("chatgpt.com") || endpoint.contains("chat.openai.com");
    };
    matches!(
        url.host_str(),
        Some("chatgpt.com" | "www.chatgpt.com" | "chat.openai.com")
    )
}

pub async fn fetch_codex_catalog(
    endpoint: &str,
    access_token: &str,
    account_id: &str,
    cache_path: &Path,
) -> Result<CodexCatalogSnapshot, CodexCatalogError> {
    let client = catalog::http_client(slim_core::provider::PRODUCTION_CONNECT_TIMEOUT)
        .map_err(|_| CodexCatalogError::Network)?;
    let url = codex_models_url(endpoint);
    let req = client
        .get(&url)
        .header("Authorization", format!("Bearer {access_token}"))
        .header("chatgpt-account-id", account_id)
        .header("originator", "slim")
        .header("User-Agent", "slim/0.1.0")
        .header("accept", "application/json")
        .timeout(CATALOG_REQUEST_TIMEOUT);
    let bytes = catalog::fetch_bounded(req, MAX_CATALOG_BYTES)
        .await
        .map_err(|e| match e {
            FetchError::Oversized => CodexCatalogError::Oversized,
            FetchError::Unauthorized | FetchError::Network => CodexCatalogError::Network,
        })?;
    let entries = parse_codex_catalog(&bytes)?;
    if entries.is_empty() {
        return Err(CodexCatalogError::Empty);
    }
    remember_slugs(&entries);
    let write_path = cache_path.to_path_buf();
    let write_entries = entries.clone();
    let write_key = catalog_key(endpoint, account_id);
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let _ = handle
            .spawn_blocking(move || write_cache(&write_path, &write_entries, &write_key))
            .await;
    } else {
        let _ = write_cache(&write_path, &write_entries, &write_key);
    }
    if let Ok(mut guard) = MEMORY_CACHE.lock() {
        *guard = Some(MemoryCache {
            cache_path: cache_path.to_path_buf(),
            key: catalog_key(endpoint, account_id),
            expires_at: Instant::now() + CACHE_TTL,
            entries: entries.clone(),
        });
    }
    Ok(CodexCatalogSnapshot { entries })
}

fn write_cache(
    path: &Path,
    entries: &[CodexCatalogEntry],
    scope: &str,
) -> Result<(), CodexCatalogError> {
    let body = serde_json::json!({
        "version": 1,
        "scope": scope,
        "entries": entries.iter().map(|e| serde_json::json!({
            "slug": e.slug,
            "context_window": e.context_window,
            "display_name": e.display_name,
            "supported_reasoning_levels": e.reasoning_levels,
            "visibility": if e.visible { "list" } else { "hide" },
        })).collect::<Vec<_>>(),
    });
    let bytes = serde_json::to_vec_pretty(&body).map_err(|_| CodexCatalogError::InvalidSchema)?;
    catalog::write_atomic(path, ".codex-models-", &bytes, MAX_CATALOG_BYTES).map_err(|e| {
        match e {
            DiskError::Oversized => CodexCatalogError::Oversized,
            DiskError::Unsafe => CodexCatalogError::UnsafeCache,
            DiskError::Missing | DiskError::Io => CodexCatalogError::CacheIo,
        }
    })?;
    CACHED_SLUGS.invalidate(path);
    Ok(())
}
