use std::path::PathBuf;

use crate::opencode_catalog::CatalogClient;
pub use crate::opencode_catalog::{CatalogError, CatalogErrorKind, CatalogSnapshot, CatalogSource};

#[derive(Clone)]
pub struct OpenCodeZenCatalog(CatalogClient);

impl OpenCodeZenCatalog {
    pub fn production() -> Result<Self, CatalogError> {
        CatalogClient::production().map(Self)
    }

    pub fn at(
        url: impl Into<String>,
        cache_path: impl Into<PathBuf>,
    ) -> Result<Self, CatalogError> {
        CatalogClient::at(url, cache_path).map(Self)
    }

    pub fn load_or_fallback(&self) -> CatalogSnapshot {
        self.0.load_or_fallback()
    }

    pub async fn refresh(&self) -> Result<CatalogSnapshot, CatalogError> {
        self.0.refresh().await
    }
}

/// The live catalog lists every Zen model (paid included); the selector keeps
/// only ids with verified local metadata — the zero-cost set.
pub fn parse_catalog(bytes: &[u8]) -> Result<Vec<String>, CatalogError> {
    crate::opencode_catalog::parse_catalog(bytes)
}
