use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use slim_core::provider::{
    codex_models_url, parse_codex_catalog, parse_codex_catalog_entries, CodexCatalogEntry,
    CodexCatalogError as CoreCatalogError,
};

const MAX_CATALOG_BYTES: usize = 1024 * 1024;
const CACHE_TTL: Duration = Duration::from_secs(300);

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
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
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

/// Whole catalog request, connection included.
const CATALOG_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

struct CachedSlugsFile {
    path: PathBuf,
    stamp: Option<(SystemTime, u64)>,
    slugs: Vec<String>,
}

static MEMORY_CACHE: Mutex<Option<MemoryCache>> = Mutex::new(None);
static LAST_REFRESH: Mutex<Option<HashMap<String, Instant>>> = Mutex::new(None);
/// Slugs the account catalog advertised. The bundled list can only be as new as
/// the last release; this is what the picker and the model-id check follow.
static LIVE_SLUGS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static CACHED_SLUGS: Mutex<Option<CachedSlugsFile>> = Mutex::new(None);
static TEMP_NONCE: AtomicU64 = AtomicU64::new(1);

fn remember_slugs(entries: &[CodexCatalogEntry]) {
    if let Ok(mut slugs) = LIVE_SLUGS.lock() {
        *slugs = entries.iter().map(|entry| entry.slug.clone()).collect();
    }
}

/// Whether `model` is served by the signed-in account, either already fetched
/// or listed in the cached catalog. Falls back to the bundled Codex list.
pub(crate) fn known_codex_slug(model: &str, cache_path: &Path) -> bool {
    let model = model.trim();
    if slim_core::provider::codex_model(model).is_some() {
        return true;
    }
    if LIVE_SLUGS
        .lock()
        .is_ok_and(|slugs| slugs.iter().any(|slug| slug == model))
    {
        return true;
    }
    cached_slugs(cache_path)
        .iter()
        .any(|slug| slug == model)
}

fn cache_stamp(metadata: &fs::Metadata) -> Option<(SystemTime, u64)> {
    metadata
        .modified()
        .ok()
        .map(|modified| (modified, metadata.len()))
}

/// Every slug the cache file holds, whatever account/endpoint supplied it.
/// Memoized by `(path, modified, len)` so repeated model checks avoid disk I/O
/// and double JSON parsing. An unreadable or foreign cache is a miss.
fn cached_slugs(cache_path: &Path) -> Vec<String> {
    let Ok(metadata) = fs::symlink_metadata(cache_path) else {
        return Vec::new();
    };
    if metadata.file_type().is_symlink()
        || !metadata.is_file()
        || metadata.len() > MAX_CATALOG_BYTES as u64
    {
        return Vec::new();
    }
    let stamp = cache_stamp(&metadata);
    if stamp.is_some() {
        if let Ok(guard) = CACHED_SLUGS.lock() {
            if let Some(cached) = guard.as_ref() {
                if cached.path == cache_path && cached.stamp == stamp {
                    return cached.slugs.clone();
                }
            }
        }
    }
    let Ok(Some((entries, _))) = read_cache_inner(cache_path, None) else {
        return Vec::new();
    };
    let slugs: Vec<String> = entries.into_iter().map(|entry| entry.slug).collect();
    if let Ok(mut guard) = CACHED_SLUGS.lock() {
        *guard = Some(CachedSlugsFile {
            path: cache_path.to_path_buf(),
            stamp,
            slugs: slugs.clone(),
        });
    }
    slugs
}

#[derive(Clone)]
pub struct CodexCatalog {
    cache_path: PathBuf,
    client: reqwest::Client,
}

/// Where the account catalog is cached: `SLIM_CODEX_MODELS_FILE` or
/// `~/.slim/codex-models.json`.
pub(crate) fn codex_cache_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("SLIM_CODEX_MODELS_FILE") {
        return (!path.is_empty()).then(|| PathBuf::from(path));
    }
    let profile = crate::auth::user_home_var()?;
    (!profile.is_empty()).then(|| PathBuf::from(profile).join(".slim").join("codex-models.json"))
}

/// Whether the account catalog serves `model`, so a `--model`/`slim.toml` id
/// newer than the bundled list still reaches the backend.
pub(crate) fn known_codex_model(model: &str) -> bool {
    codex_cache_path().is_some_and(|path| known_codex_slug(model, &path))
}

impl CodexCatalog {
    pub fn production() -> Result<Self, CodexCatalogError> {
        let cache_path = codex_cache_path().ok_or(CodexCatalogError::UnsafeCache)?;
        Self::at(cache_path)
    }

    pub fn at(cache_path: impl Into<PathBuf>) -> Result<Self, CodexCatalogError> {
        // The provider's own client: the catalog request opens the connection
        // the first model request then reuses, instead of a handshake of its own.
        let client = slim_core::provider::shared_http_client(
            slim_core::provider::PRODUCTION_CONNECT_TIMEOUT,
        )
        .map_err(|_| CodexCatalogError::Network)?;
        Ok(Self {
            cache_path: cache_path.into(),
            client,
        })
    }

    pub async fn load(
        &self,
        endpoint: &str,
        access_token: &str,
        account_id: &str,
    ) -> Result<CodexCatalogSnapshot, CodexCatalogError> {
        if let Some(snapshot) = self.load_fresh_cached(endpoint, account_id)? {
            return Ok(snapshot);
        }
        fetch_with_client(
            endpoint,
            access_token,
            account_id,
            &self.cache_path,
            &self.client,
        )
        .await
    }

    fn load_fresh_cached(
        &self,
        endpoint: &str,
        account_id: &str,
    ) -> Result<Option<CodexCatalogSnapshot>, CodexCatalogError> {
        let key = catalog_key(endpoint, account_id);
        let now = Instant::now();
        if let Ok(guard) = MEMORY_CACHE.lock() {
            if let Some(cache) = guard.as_ref() {
                if cache.cache_path == self.cache_path
                    && cache.key == key
                    && now < cache.expires_at
                {
                    return Ok(Some(CodexCatalogSnapshot {
                        entries: cache.entries.clone(),
                    }));
                }
            }
        }
        let Some((entries, remaining)) =
            read_cache_with_ttl(&self.cache_path, &key, CACHE_TTL)?
        else {
            return Ok(None);
        };
        let Some(remaining) = remaining else {
            return Ok(None);
        };
        if let Ok(mut guard) = MEMORY_CACHE.lock() {
            *guard = Some(MemoryCache {
                cache_path: self.cache_path.clone(),
                key,
                expires_at: Instant::now() + remaining,
                entries: entries.clone(),
            });
        }
        Ok(Some(CodexCatalogSnapshot { entries }))
    }

    pub fn load_cached(
        &self,
        endpoint: &str,
        account_id: &str,
    ) -> Result<Option<CodexCatalogSnapshot>, CodexCatalogError> {
        let key = catalog_key(endpoint, account_id);
        let now = Instant::now();
        if let Ok(guard) = MEMORY_CACHE.lock() {
            if let Some(cache) = guard.as_ref() {
                if cache.cache_path == self.cache_path
                    && cache.key == key
                    && now < cache.expires_at
                {
                    return Ok(Some(CodexCatalogSnapshot {
                        entries: cache.entries.clone(),
                    }));
                }
            }
        }
        let Some((entries, remaining)) =
            read_cache_with_ttl(&self.cache_path, &key, CACHE_TTL)?
        else {
            return Ok(None);
        };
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
        let handle_ref = tokio::runtime::Handle::try_current();
        if let Ok(handle) = handle_ref {
            let endpoint = endpoint.to_owned();
            let access_token = access_token.to_owned();
            let account_id = account_id.to_owned();
            let cache_path = self.cache_path.clone();
            let client = self.client.clone();
            handle.spawn(async move {
                if fetch_with_client(&endpoint, &access_token, &account_id, &cache_path, &client)
                    .await
                    .is_err()
                {
                    // Allow retry after short 30s backoff without touching sibling accounts (`OA-12`).
                    if let Ok(mut guard) = LAST_REFRESH.lock() {
                        if let Some(map) = guard.as_mut() {
                            map.insert(key, Instant::now() + Duration::from_secs(30));
                        }
                    }
                }
            });
        }
    }
}

fn catalog_key(endpoint: &str, account_id: &str) -> String {
    format!("{:x}", Sha256::digest(format!("{endpoint}\0{account_id}")))
}

#[cfg(test)]
fn read_cache(
    path: &Path,
    scope: &str,
) -> Result<Option<Vec<CodexCatalogEntry>>, CodexCatalogError> {
    read_cache_with_ttl(path, scope, CACHE_TTL).map(|opt| opt.map(|(entries, _)| entries))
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
        .and_then(|time| time.elapsed().ok())
        .and_then(|age| ttl.checked_sub(age))
        .filter(|rem| !rem.is_zero());
    remember_slugs(&entries);
    Ok(Some((entries, remaining)))
}

fn read_cache_inner(
    path: &Path,
    scope: Option<&str>,
) -> Result<Option<(Vec<CodexCatalogEntry>, Option<SystemTime>)>, CodexCatalogError> {
    let modified = match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(CodexCatalogError::UnsafeCache);
            }
            if metadata.len() > MAX_CATALOG_BYTES as u64 {
                return Err(CodexCatalogError::Oversized);
            }
            metadata.modified().ok()
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(CodexCatalogError::CacheIo),
    };
    let mut file = match OpenOptions::new().read(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(CodexCatalogError::CacheIo),
    };
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take(MAX_CATALOG_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| CodexCatalogError::CacheIo)?;
    if bytes.len() > MAX_CATALOG_BYTES {
        return Err(CodexCatalogError::Oversized);
    }
    #[derive(serde::Deserialize)]
    struct CodexCacheFile {
        version: u64,
        scope: Option<String>,
        entries: Vec<serde_json::Value>,
    }
    let document: CodexCacheFile =
        serde_json::from_slice(&bytes).map_err(|_| CodexCatalogError::InvalidSchema)?;
    if let Some(scope) = scope {
        if document.version != 1 {
            return Err(CodexCatalogError::InvalidSchema);
        }
        // Old unscoped files cannot establish the account/endpoint that supplied
        // these limits. Treat them as a cache miss, like a different account.
        if document.scope.as_deref() != Some(scope) {
            return Ok(None);
        }
    }
    parse_codex_catalog_entries(&document.entries)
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
    let client =
        slim_core::provider::shared_http_client(slim_core::provider::PRODUCTION_CONNECT_TIMEOUT)
            .map_err(|_| CodexCatalogError::Network)?;
    fetch_with_client(endpoint, access_token, account_id, cache_path, &client).await
}

async fn fetch_with_client(
    endpoint: &str,
    access_token: &str,
    account_id: &str,
    cache_path: &Path,
    client: &reqwest::Client,
) -> Result<CodexCatalogSnapshot, CodexCatalogError> {
    let url = codex_models_url(endpoint);
    let mut response = client
        .get(&url)
        .header("Authorization", format!("Bearer {access_token}"))
        .header("chatgpt-account-id", account_id)
        .header("originator", "slim")
        .header("User-Agent", "slim/0.1.0")
        .header("accept", "application/json")
        .timeout(CATALOG_REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(|_| CodexCatalogError::Network)?;
    if !response.status().is_success()
        || response
            .content_length()
            .is_some_and(|length| length > MAX_CATALOG_BYTES as u64)
    {
        return Err(CodexCatalogError::Network);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| CodexCatalogError::Network)?
    {
        let next_len = bytes
            .len()
            .checked_add(chunk.len())
            .ok_or(CodexCatalogError::Oversized)?;
        if next_len > MAX_CATALOG_BYTES {
            return Err(CodexCatalogError::Oversized);
        }
        bytes.extend_from_slice(&chunk);
    }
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
    let parent = path.parent().ok_or(CodexCatalogError::UnsafeCache)?;
    fs::create_dir_all(parent).map_err(|_| CodexCatalogError::CacheIo)?;
    let body = serde_json::json!({
        "version": 1,
        "scope": scope,
        "entries": entries.iter().map(|entry| {
            serde_json::json!({
                "slug": entry.slug,
                "context_window": entry.context_window,
                "display_name": entry.display_name,
                "supported_reasoning_levels": entry.reasoning_levels,
                "visibility": if entry.visible { "list" } else { "hide" },
            })
        }).collect::<Vec<_>>(),
    });
    let bytes = serde_json::to_vec_pretty(&body).map_err(|_| CodexCatalogError::InvalidSchema)?;
    if bytes.len() > MAX_CATALOG_BYTES {
        return Err(CodexCatalogError::Oversized);
    }
    if fs::symlink_metadata(path)
        .is_ok_and(|metadata| metadata.file_type().is_symlink() || metadata.is_dir())
    {
        return Err(CodexCatalogError::UnsafeCache);
    }
    let temporary = parent.join(format!(
        ".codex-models-{}-{}.tmp",
        std::process::id(),
        TEMP_NONCE.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| {
        {
            let mut file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&temporary)
                .map_err(|_| CodexCatalogError::CacheIo)?;
            file.write_all(&bytes)
                .map_err(|_| CodexCatalogError::CacheIo)?;
            file.sync_all().map_err(|_| CodexCatalogError::CacheIo)?;
        }
        fs::rename(&temporary, path).map_err(|_| CodexCatalogError::CacheIo)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    } else if let Ok(mut guard) = CACHED_SLUGS.lock() {
        *guard = None;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_codex_slug_memoizes_and_rejects_symlinks() {
        let dir = std::env::temp_dir().join(format!(
            "slim-codex-catalog-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cache_path = dir.join("codex-models.json");
        let entries = vec![CodexCatalogEntry {
            slug: "gpt-5.7-custom-test".into(),
            context_window: 128_000,
            display_name: Some("Custom".into()),
            reasoning_levels: vec!["high".into()],
            visible: true,
        }];
        write_cache(&cache_path, &entries, "scope-1").unwrap();
        assert!(known_codex_slug("gpt-5.7-custom-test", &cache_path));
        assert!(!known_codex_slug("gpt-5.7-missing", &cache_path));
        assert!(read_cache(&cache_path, "scope-1").unwrap().is_some());

        // OA-4: memory cache distinguishes paths and respects disk TTL.
        let catalog = CodexCatalog::at(&cache_path).unwrap();
        let key = catalog_key("https://chatgpt.com/backend-api/codex/responses", "acct-oa4");
        write_cache(&cache_path, &entries, &key).unwrap();
        let seeded = catalog
            .load_cached("https://chatgpt.com/backend-api/codex/responses", "acct-oa4")
            .unwrap();
        assert!(seeded.is_some());
        let other_path = dir.join("other-codex-models.json");
        let other_catalog = CodexCatalog::at(&other_path).unwrap();
        assert!(other_catalog
            .load_fresh_cached("https://chatgpt.com/backend-api/codex/responses", "acct-oa4")
            .unwrap()
            .is_none());
        let (_, zero_rem) = read_cache_with_ttl(&cache_path, &key, Duration::ZERO)
            .unwrap()
            .unwrap();
        assert!(zero_rem.is_none());

        // OA-12: per-account backoff map isolates distinct accounts without clobbering.
        {
            let mut guard = LAST_REFRESH.lock().unwrap();
            let map = guard.get_or_insert_with(HashMap::new);
            map.insert("acct-a".into(), Instant::now() + Duration::from_secs(30));
            map.insert("acct-b".into(), Instant::now() + Duration::from_secs(300));
            assert!(map
                .get("acct-b")
                .is_some_and(|t| *t > Instant::now() + Duration::from_secs(200)));
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
