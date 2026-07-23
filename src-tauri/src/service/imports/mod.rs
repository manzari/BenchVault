//! Importers for fetching 3D projects from external sources by URL.
//!
//! `import_from_url` sniffs the pasted URL and dispatches to a provider-specific importer.
//! Every importer stages downloads in a temp dir and funnels them into an object via the
//! shared object/folder ingest services, returning a uniform [`UrlImportReport`].

mod http;
mod thingiverse;

use sqlx::SqlitePool;

use crate::domain::{FolderId, Object};
use crate::library::Library;
use crate::repository;

use super::{ServiceError, ServiceResult};

const THINGIVERSE_TOKEN_KEY: &str = "thingiverse.api_token";

#[derive(Debug, Clone, serde::Serialize, specta::Type)]
pub struct UrlImportReport {
    pub object: Object,
    pub source: ImportSource,
    /// Number of model files (.stl / .3mf / .obj) downloaded into the object.
    pub model_files_imported: u32,
    /// Number of files that were listed by the source but skipped (unsupported extension).
    pub files_skipped: u32,
    /// True if a cover image was set from the source.
    pub cover_imported: bool,
    /// Set when the source has files we could fetch but the user has not configured the
    /// required credentials (e.g. a Thingiverse API token).
    pub auth_required: bool,
    /// Human-readable warning to surface in the UI, if any.
    pub warning: Option<String>,
}

#[derive(Debug, Clone, Copy, serde::Serialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum ImportSource {
    Thingiverse,
}

/// Dispatch on URL host.
pub async fn import_from_url(
    pool: &SqlitePool,
    library: &Library,
    url: &str,
    folder_id: Option<FolderId>,
) -> ServiceResult<UrlImportReport> {
    if let Some(thing_id) = thingiverse::parse_thing_id(url) {
        return thingiverse::import(pool, library, thing_id, folder_id).await;
    }
    Err(ServiceError::Other(format!(
        "unsupported URL: {url} (only Thingiverse `thing:NNN` URLs are supported right now)"
    )))
}

pub async fn get_thingiverse_token(pool: &SqlitePool) -> ServiceResult<Option<String>> {
    Ok(repository::settings::get(pool, THINGIVERSE_TOKEN_KEY).await?)
}

pub async fn set_thingiverse_token(pool: &SqlitePool, token: Option<&str>) -> ServiceResult<()> {
    match token.map(str::trim).filter(|s| !s.is_empty()) {
        Some(t) => repository::settings::put(pool, THINGIVERSE_TOKEN_KEY, t).await?,
        None => repository::settings::delete(pool, THINGIVERSE_TOKEN_KEY).await?,
    }
    Ok(())
}
