//! Importers for fetching 3D projects from external sources by URL.
//!
//! `import_from_url` sniffs the pasted URL and dispatches to a provider-specific importer.
//! Every importer stages downloads in a temp dir and funnels them into an object via the
//! shared object/folder ingest services, returning a uniform [`UrlImportReport`].

mod git;
mod http;
mod myminifactory;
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
    Git,
    MyMiniFactory,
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
    if let Some(object_id) = myminifactory::parse_object_id(url) {
        return myminifactory::import(pool, library, object_id, url, folder_id).await;
    }
    if let Some(target) = git::parse_git_target(url) {
        return git::import(pool, library, target, folder_id).await;
    }
    Err(ServiceError::Other(format!(
        "unsupported URL: {url} (supported: Thingiverse `thing:NNN`, and GitHub/GitLab/Codeberg \
         or any `.git` repository URL)"
    )))
}

/// True when `import_from_url` would dispatch `url` to an importer.
pub fn is_supported_url(url: &str) -> bool {
    thingiverse::parse_thing_id(url).is_some()
        || myminifactory::parse_object_id(url).is_some()
        || git::parse_git_target(url).is_some()
}

/// Stricter `is_supported_url` for AI clients: an https URL on the host of the importer it
/// dispatches to, which must be Thingiverse, MyMiniFactory, GitHub, GitLab or Codeberg. Generic
/// `.git` URLs are refused: they would clone any host with the user's git credentials.
pub fn is_known_provider_url(url: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(url.trim()) else { return false };
    if u.scheme() != "https" || u.port().is_some() || !u.username().is_empty() || u.password().is_some() {
        return false;
    }
    let host = u.host_str().unwrap_or_default().to_ascii_lowercase();
    if thingiverse::parse_thing_id(url).is_some() {
        return matches!(host.as_str(), "thingiverse.com" | "www.thingiverse.com");
    }
    if myminifactory::parse_object_id(url).is_some() {
        return true;
    }
    git::parse_git_target(url).is_some_and(|t| t.host != git::GitHost::Generic)
}

/// Every stored import credential, so messages leaving the app can be scrubbed of them.
pub async fn stored_secrets(pool: &SqlitePool) -> ServiceResult<Vec<String>> {
    let mut out = repository::settings::values_with_prefix(pool, GIT_TOKEN_PREFIX).await?;
    out.extend(get_thingiverse_token(pool).await?);
    out.extend(get_myminifactory_key(pool).await?);
    out.retain(|s| !s.trim().is_empty());
    Ok(out)
}

const MYMINIFACTORY_KEY: &str = "myminifactory.api_key";

pub async fn get_myminifactory_key(pool: &SqlitePool) -> ServiceResult<Option<String>> {
    Ok(repository::settings::get(pool, MYMINIFACTORY_KEY).await?)
}

pub async fn set_myminifactory_key(pool: &SqlitePool, key: Option<&str>) -> ServiceResult<()> {
    match key.map(str::trim).filter(|s| !s.is_empty()) {
        Some(k) => repository::settings::put(pool, MYMINIFACTORY_KEY, k).await?,
        None => repository::settings::delete(pool, MYMINIFACTORY_KEY).await?,
    }
    Ok(())
}

const GIT_TOKEN_PREFIX: &str = "git.token.";

/// Optional per-host git credential. `host` is a bare hostname, e.g. `github.com`.
pub async fn get_git_token(pool: &SqlitePool, host: &str) -> ServiceResult<Option<String>> {
    Ok(repository::settings::get(pool, &format!("{GIT_TOKEN_PREFIX}{host}")).await?)
}

pub async fn set_git_token(pool: &SqlitePool, host: &str, token: Option<&str>) -> ServiceResult<()> {
    let key = format!("{GIT_TOKEN_PREFIX}{host}");
    match token.map(str::trim).filter(|s| !s.is_empty()) {
        Some(t) => repository::settings::put(pool, &key, t).await?,
        None => repository::settings::delete(pool, &key).await?,
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::{is_known_provider_url, is_supported_url};

    #[test]
    fn ai_imports_only_known_providers_over_https() {
        for u in [
            "https://www.thingiverse.com/thing:1",
            "https://thingiverse.com/thing:1/files",
            "https://www.myminifactory.com/object/x-1",
            "https://github.com/a/b",
            "https://www.github.com/a/b/tree/main/x",
            "https://gitlab.com/g/s/r",
            "https://codeberg.org/o/r/src/branch/main/stl",
        ] {
            assert!(is_known_provider_url(u), "{u}");
        }
        for u in [
            "http://github.com/a/b",
            "http://www.thingiverse.com/thing:1",
            "http://codeberg.org/o/r",
            "https://git.example.com/a/b.git",
            "http://127.0.0.1:8080/a/b.git",
            "https://github.com:8443/a/b",
            "https://u:p@github.com/a/b",
            "https://example.com/thing:1",
            "https://example.com/things/1",
            "ftp://github.com/a/b",
            "not a url",
        ] {
            assert!(!is_known_provider_url(u), "{u}");
        }
        assert!(is_supported_url("https://git.example.com/a/b.git"), "the app keeps generic git");
    }
}
