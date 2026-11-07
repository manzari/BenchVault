//! Privacy boundary for AI/MCP clients. MCP code must call only this module, never `repository::*`
//! or other services. Hidden ids fail exactly like missing ones; returned assets have no path.

use std::io::Read;
use std::path::{Component, Path, PathBuf};

use serde::Serialize;
use sqlx::SqlitePool;

use crate::domain::{
    Asset, AssetId, AssetKind, EntityKind, FolderId, ObjectFull, ObjectId, SearchHit,
};
use crate::library::Library;
use crate::repository::visibility;

use super::{ServiceError, ServiceResult};

mod write;
pub use write::*;

pub use crate::repository::visibility::{
    FolderScope, FolderWithCount, ObjectPage, TagWithCount, MAX_OBJECT_PAGE, MAX_SEARCH_HITS,
};

pub const DEFAULT_OBJECT_PAGE: i64 = 50;
pub const DEFAULT_SEARCH_HITS: i64 = 50;
pub const DEFAULT_TEXT_BYTES: u64 = 64 * 1024;
pub const MAX_TEXT_BYTES: u64 = 1024 * 1024;
pub const MAX_IMAGE_BYTES: u64 = 5 * 1024 * 1024;

#[derive(Debug, Clone, Serialize)]
pub struct AssetText {
    pub asset_id: AssetId,
    pub kind: AssetKind,
    pub text: String,
    pub truncated: bool,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct AssetImage {
    pub asset_id: AssetId,
    pub mime_type: String,
    pub bytes: Vec<u8>,
}

fn not_found(kind: &str, id: i64) -> ServiceError {
    ServiceError::NotFound(format!("{kind} {id}"))
}

fn scrub(asset: &mut Asset) {
    asset.relative_path.clear();
}

pub async fn ensure_folder_visible(pool: &SqlitePool, id: FolderId) -> ServiceResult<()> {
    if visibility::folder_visible(pool, id).await? {
        Ok(())
    } else {
        Err(not_found("folder", id.0))
    }
}

pub async fn ensure_object_visible(pool: &SqlitePool, id: ObjectId) -> ServiceResult<()> {
    if visibility::object_visible(pool, id).await? {
        Ok(())
    } else {
        Err(not_found("object", id.0))
    }
}

pub async fn ensure_asset_visible(pool: &SqlitePool, id: AssetId) -> ServiceResult<()> {
    if visibility::asset_visible(pool, id).await? {
        Ok(())
    } else {
        Err(not_found("asset", id.0))
    }
}

pub async fn list_folders(pool: &SqlitePool) -> ServiceResult<Vec<FolderWithCount>> {
    Ok(visibility::visible_folders(pool).await?)
}

/// Paged object summaries. `tag` matches a tag name case-insensitively; `limit` defaults to
/// `DEFAULT_OBJECT_PAGE` and is capped at `MAX_OBJECT_PAGE`.
pub async fn list_objects(
    pool: &SqlitePool,
    scope: FolderScope,
    tag: Option<&str>,
    limit: Option<i64>,
    offset: Option<i64>,
) -> ServiceResult<ObjectPage> {
    if let FolderScope::Folder(f) = scope {
        ensure_folder_visible(pool, f).await?;
    }
    let tag = tag.map(str::trim).filter(|t| !t.is_empty());
    let limit = limit.unwrap_or(DEFAULT_OBJECT_PAGE);
    Ok(visibility::visible_objects(pool, scope, tag, limit, offset.unwrap_or(0)).await?)
}

pub async fn get_object(pool: &SqlitePool, id: ObjectId) -> ServiceResult<ObjectFull> {
    let mut full = visibility::visible_object_full(pool, id)
        .await?
        .ok_or_else(|| not_found("object", id.0))?;
    for a in &mut full.assets {
        scrub(&mut a.asset);
    }
    Ok(full)
}

pub async fn get_asset(pool: &SqlitePool, id: AssetId) -> ServiceResult<Asset> {
    let mut asset = load_visible_asset(pool, id).await?;
    scrub(&mut asset);
    Ok(asset)
}

pub async fn list_tags(pool: &SqlitePool) -> ServiceResult<Vec<TagWithCount>> {
    Ok(visibility::visible_tags(pool).await?)
}

/// `kinds` of `None` or empty searches every kind; `limit` defaults to `DEFAULT_SEARCH_HITS`
/// and is capped at `MAX_SEARCH_HITS`.
pub async fn search(
    pool: &SqlitePool,
    query: &str,
    kinds: Option<&[EntityKind]>,
    limit: Option<i64>,
) -> ServiceResult<Vec<SearchHit>> {
    let limit = limit.unwrap_or(DEFAULT_SEARCH_HITS);
    Ok(visibility::search_visible(pool, query.trim(), kinds, limit).await?)
}

/// Text of a markdown, text, scad, cadquery or gcode asset (gcode: head only), lossy UTF-8.
/// `max_bytes` defaults to `DEFAULT_TEXT_BYTES` and is capped at `MAX_TEXT_BYTES`.
pub async fn read_asset_text(
    pool: &SqlitePool,
    library: &Library,
    asset_id: AssetId,
    max_bytes: Option<u64>,
) -> ServiceResult<AssetText> {
    let asset = load_visible_asset(pool, asset_id).await?;
    if !matches!(
        asset.kind,
        AssetKind::Markdown | AssetKind::Text | AssetKind::Scad | AssetKind::CadQuery | AssetKind::Gcode
    ) {
        return Err(ServiceError::Validation(format!("asset {} is not a text asset", asset_id.0)));
    }
    let cap = max_bytes.unwrap_or(DEFAULT_TEXT_BYTES).clamp(1, MAX_TEXT_BYTES);
    let (path, total_bytes) = plain_library_file(library, &asset)?;

    let mut buf = Vec::new();
    std::fs::File::open(&path)?.take(cap + 1).read_to_end(&mut buf)?;
    let truncated = buf.len() as u64 > cap;
    buf.truncate(cap as usize);
    ensure_asset_visible(pool, asset_id).await?;
    Ok(AssetText {
        asset_id,
        kind: asset.kind,
        text: String::from_utf8_lossy(&buf).into_owned(),
        truncated,
        total_bytes,
    })
}

/// Bytes of an image asset up to `MAX_IMAGE_BYTES`; larger files are rejected.
pub async fn read_asset_image(
    pool: &SqlitePool,
    library: &Library,
    asset_id: AssetId,
) -> ServiceResult<AssetImage> {
    let asset = load_visible_asset(pool, asset_id).await?;
    if asset.kind != AssetKind::Image {
        return Err(ServiceError::Validation(format!("asset {} is not an image", asset_id.0)));
    }
    let too_large = || {
        ServiceError::Validation(format!(
            "asset {} exceeds the {MAX_IMAGE_BYTES} byte image limit",
            asset_id.0
        ))
    };
    let (path, size) = plain_library_file(library, &asset)?;
    if size > MAX_IMAGE_BYTES {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    std::fs::File::open(&path)?.take(MAX_IMAGE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_IMAGE_BYTES {
        return Err(too_large());
    }
    let mime_type = image_mime(&asset, &bytes).ok_or_else(|| {
        ServiceError::Validation(format!("asset {} has an unsupported image format", asset_id.0))
    })?;
    ensure_asset_visible(pool, asset_id).await?;
    Ok(AssetImage { asset_id, mime_type, bytes })
}

async fn load_visible_asset(pool: &SqlitePool, id: AssetId) -> ServiceResult<Asset> {
    visibility::visible_asset(pool, id).await?.ok_or_else(|| not_found("asset", id.0))
}

/// Canonical path of the asset's file plus its size. Anything outside the library root, or not a
/// regular file, is reported as NotFound.
fn resolve_in_library(library: &Library, asset: &Asset) -> ServiceResult<(PathBuf, u64)> {
    let missing = || not_found("asset", asset.id.0);
    if asset.relative_path.is_empty() {
        return Err(missing());
    }
    let root = library.root().canonicalize().map_err(|_| missing())?;
    let path = library
        .absolute(Path::new(&asset.relative_path))
        .canonicalize()
        .map_err(|_| missing())?;
    if path == root || !path.starts_with(&root) {
        return Err(missing());
    }
    let meta = std::fs::metadata(&path).map_err(|_| missing())?;
    if !meta.is_file() {
        return Err(missing());
    }
    Ok((path, meta.len()))
}

/// Like `resolve_in_library`, but the file must also sit at its recorded path with no symlink on
/// the way and no second hard link, so neither a read nor a write can reach another file.
fn plain_library_file(library: &Library, asset: &Asset) -> ServiceResult<(PathBuf, u64)> {
    let missing = || not_found("asset", asset.id.0);
    let (canonical, size) = resolve_in_library(library, asset)?;
    let root = library.root().canonicalize().map_err(|_| missing())?;
    if canonical != root.join(lexical_normalize(Path::new(&asset.relative_path))) {
        return Err(missing());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if std::fs::metadata(&canonical).map_err(|_| missing())?.nlink() > 1 {
            return Err(missing());
        }
    }
    Ok((canonical, size))
}

/// Resolves `.` and `..` without touching the filesystem.
fn lexical_normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn image_mime(asset: &Asset, bytes: &[u8]) -> Option<String> {
    if let Some(m) = asset.mime_type.as_deref().filter(|m| m.starts_with("image/")) {
        return Some(m.to_string());
    }
    let sniffed = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "image/jpeg"
    } else if bytes.starts_with(b"GIF8") {
        "image/gif"
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "image/webp"
    } else {
        return None;
    };
    Some(sniffed.to_string())
}
