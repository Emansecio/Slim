//! Shared implementation behind the OpenCode Zen model catalog.

use std::collections::HashSet;
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use slim_core::provider::OpenCodeModel;

pub use crate::catalog::CatalogSource;
use crate::catalog::{self, DiskError, FetchError, MemoCache};

const MAX_CATALOG_BYTES: usize = 1024 * 1024;
const MAX_CATALOG_ENTRIES: usize = 256;
static MEMO: MemoCache<CatalogSnapshot> = MemoCache::new();

pub(crate) struct CatalogSpec {
    pub label: &'static str,
    pub cache_env: &'static str,
    pub cache_file: &'static str,
    pub temp_prefix: &'static str,
    pub url: &'static str,
    pub models: fn() -> &'static [OpenCodeModel],
    pub model: fn(&str) -> Option<&'static OpenCodeModel>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CatalogErrorKind {
    Oversized,
    InvalidSchema,
    InvalidModelId,
    DuplicateModelId,
    Network,
    UnsafeCache,
    CacheIo,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CatalogError {
    kind: CatalogErrorKind,
    label: &'static str,
}

impl CatalogError {
    pub fn kind(&self) -> CatalogErrorKind {
        self.kind
    }
}

impl fmt::Display for CatalogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = self.label;
        match self.kind {
            CatalogErrorKind::Oversized => write!(f, "{label} catalog exceeds its bound"),
            CatalogErrorKind::InvalidSchema => write!(f, "{label} catalog schema is invalid"),
            CatalogErrorKind::InvalidModelId => write!(f, "{label} catalog model id is invalid"),
            CatalogErrorKind::DuplicateModelId => {
                write!(f, "{label} catalog contains a duplicate model id")
            }
            CatalogErrorKind::Network => write!(f, "{label} catalog request failed"),
            CatalogErrorKind::UnsafeCache => write!(f, "{label} catalog cache path is unsafe"),
            CatalogErrorKind::CacheIo => write!(f, "{label} catalog cache I/O failed"),
        }
    }
}

impl std::error::Error for CatalogError {}

type Kind = CatalogErrorKind;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CatalogSnapshot {
    pub model_ids: Vec<String>,
    pub source: CatalogSource,
}

#[derive(Deserialize)]
struct CatalogDocument {
    object: String,
    data: Vec<CatalogEntry>,
}

#[derive(Deserialize)]
struct CatalogEntry {
    id: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CacheDocument {
    version: u32,
    model_ids: Vec<String>,
}

#[derive(Clone)]
pub(crate) struct CatalogClient {
    spec: &'static CatalogSpec,
    url: String,
    cache_path: PathBuf,
}

fn map_disk(err: DiskError) -> Kind {
    match err {
        DiskError::Unsafe => Kind::UnsafeCache,
        DiskError::Oversized => Kind::Oversized,
        DiskError::Missing | DiskError::Io => Kind::CacheIo,
    }
}

impl CatalogClient {
    pub(crate) fn production(spec: &'static CatalogSpec) -> Result<Self, CatalogError> {
        let cache_path = catalog::resolve_cache_path(spec.cache_env, spec.cache_file)
            .ok_or_else(|| spec.error(Kind::UnsafeCache))?;
        Self::at(spec, spec.url, cache_path)
    }

    pub(crate) fn at(
        spec: &'static CatalogSpec,
        url: impl Into<String>,
        cache_path: impl Into<PathBuf>,
    ) -> Result<Self, CatalogError> {
        Ok(Self {
            spec,
            url: url.into(),
            cache_path: cache_path.into(),
        })
    }

    pub(crate) fn load_or_fallback(&self) -> CatalogSnapshot {
        self.load_cache().unwrap_or_else(|_| CatalogSnapshot {
            model_ids: (self.spec.models)()
                .iter()
                .map(|m| m.id.to_owned())
                .collect(),
            source: CatalogSource::Fallback,
        })
    }

    pub(crate) async fn refresh(&self) -> Result<CatalogSnapshot, CatalogError> {
        self.refresh_kind().await.map_err(|k| self.spec.error(k))
    }

    async fn refresh_kind(&self) -> Result<CatalogSnapshot, Kind> {
        let client = catalog::http_client(Duration::from_secs(15)).map_err(|_| Kind::Network)?;
        let req = client.get(&self.url).timeout(Duration::from_secs(15));
        let bytes = catalog::fetch_bounded(req, MAX_CATALOG_BYTES)
            .await
            .map_err(|e| match e {
                FetchError::Oversized => Kind::Oversized,
                FetchError::Unauthorized | FetchError::Network => Kind::Network,
            })?;
        let model_ids = parse_kind(self.spec, &bytes)?;
        let spec = self.spec;
        let path = self.cache_path.clone();
        let to_write = model_ids.clone();
        tokio::task::spawn_blocking(move || {
            validate_cached_ids(spec, &to_write)?;
            let bytes = serde_json::to_vec_pretty(&CacheDocument {
                version: 1,
                model_ids: to_write,
            })
            .map_err(|_| Kind::InvalidSchema)?;
            catalog::write_atomic(&path, spec.temp_prefix, &bytes, MAX_CATALOG_BYTES)
                .map_err(map_disk)?;
            MEMO.invalidate(&path);
            Ok::<_, Kind>(())
        })
        .await
        .map_err(|_| Kind::CacheIo)??;
        Ok(CatalogSnapshot {
            model_ids,
            source: CatalogSource::Live,
        })
    }

    fn load_cache(&self) -> Result<CatalogSnapshot, Kind> {
        let stamp = catalog::inspect_cache_file(&self.cache_path, MAX_CATALOG_BYTES)
            .map_err(map_disk)?;
        if let Some(cached) = MEMO.get(&self.cache_path, stamp) {
            return Ok(cached);
        }
        let (bytes, stamp) =
            catalog::read_bounded(&self.cache_path, MAX_CATALOG_BYTES).map_err(map_disk)?;
        let doc: CacheDocument =
            serde_json::from_slice(&bytes).map_err(|_| Kind::InvalidSchema)?;
        if doc.version != 1 {
            return Err(Kind::InvalidSchema);
        }
        validate_cached_ids(self.spec, &doc.model_ids)?;
        let snapshot = CatalogSnapshot {
            model_ids: doc.model_ids,
            source: CatalogSource::Cache,
        };
        MEMO.insert(&self.cache_path, stamp, snapshot.clone());
        Ok(snapshot)
    }
}

impl CatalogSpec {
    fn error(&'static self, kind: Kind) -> CatalogError {
        CatalogError {
            kind,
            label: self.label,
        }
    }
}

pub(crate) fn parse_catalog(
    spec: &'static CatalogSpec,
    bytes: &[u8],
) -> Result<Vec<String>, CatalogError> {
    parse_kind(spec, bytes).map_err(|k| spec.error(k))
}

fn parse_kind(spec: &CatalogSpec, bytes: &[u8]) -> Result<Vec<String>, Kind> {
    if bytes.len() > MAX_CATALOG_BYTES {
        return Err(Kind::Oversized);
    }
    let doc: CatalogDocument = serde_json::from_slice(bytes).map_err(|_| Kind::InvalidSchema)?;
    if doc.object != "list" || doc.data.len() > MAX_CATALOG_ENTRIES {
        return Err(Kind::InvalidSchema);
    }
    let mut live = HashSet::with_capacity(doc.data.len());
    for entry in doc.data {
        if !catalog::validate_model_id(&entry.id) {
            return Err(Kind::InvalidModelId);
        }
        if !live.insert(entry.id) {
            return Err(Kind::DuplicateModelId);
        }
    }
    let supported: Vec<String> = (spec.models)()
        .iter()
        .filter(|m| live.contains(m.id))
        .map(|m| m.id.to_owned())
        .collect();
    if supported.is_empty() {
        return Err(Kind::InvalidSchema);
    }
    Ok(supported)
}

fn validate_cached_ids(spec: &CatalogSpec, model_ids: &[String]) -> Result<(), Kind> {
    if model_ids.is_empty() || model_ids.len() > MAX_CATALOG_ENTRIES {
        return Err(Kind::InvalidSchema);
    }
    let mut unique = HashSet::with_capacity(model_ids.len());
    for id in model_ids {
        if !catalog::validate_model_id(id) || (spec.model)(id).is_none() {
            return Err(Kind::InvalidModelId);
        }
        if !unique.insert(id) {
            return Err(Kind::DuplicateModelId);
        }
    }
    Ok(())
}
