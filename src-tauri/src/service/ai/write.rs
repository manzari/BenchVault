//! Write side of the AI boundary. Every id is checked with the visibility guards before anything
//! changes (hidden reads as missing), and results come back through the visible-only reads above.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::Serialize;
use sqlx::SqlitePool;

use crate::domain::{
    Asset, AssetId, AssetKind, CreateObjectInput, EntityKind, FolderId, ObjectFull, ObjectId,
    UpdateObjectPatch,
};
use crate::library::Library;
use crate::repository::{tags, visibility};
use crate::service::{files, folders, imports, mcp_settings, objects, settings};

use super::{
    ensure_asset_visible, ensure_folder_visible, ensure_object_visible, get_asset, get_object,
    lexical_normalize, list_folders, load_visible_asset, not_found, plain_library_file,
    FolderWithCount, ServiceError, ServiceResult, MAX_TEXT_BYTES,
};

pub use crate::service::imports::ImportSource;

pub const MAX_NAME_CHARS: usize = 255;
pub const MAX_FIELD_CHARS: usize = 2048;
pub const MAX_NOTES_BYTES: usize = 256 * 1024;
pub const MAX_DOC_BYTES: usize = MAX_TEXT_BYTES as usize;
pub const MAX_TAG_CHARS: usize = 64;
pub const MAX_COLOR_CHARS: usize = 32;
pub const MAX_PATH_BYTES: usize = 4096;
pub const MAX_URL_CHARS: usize = 2048;
pub const MAX_FILE_BYTES: u64 = settings::DEFAULT_STL_PREVIEW_MAX_BYTES as u64;

pub const SUPPORTED_FILE_TYPES: &str = ".stl .obj .step .stp .3mf .gcode .bgcode .gco .g .scad \
    .py (CadQuery scripts only) .md .markdown .txt .iges .igs .f3d .sldprt .png .jpg .jpeg .webp \
    .gif .bmp";

const UNREADABLE_SOURCE: &str = "cannot add this file: it must be an existing, readable regular \
    file within the size limit, with a single hard link, outside BenchVault's data folder (a .py \
    file must be a CadQuery script)";
const UNSUPPORTED_URL: &str = "unsupported URL: use an https link to a Thingiverse thing, a \
    MyMiniFactory object, or a GitHub, GitLab or Codeberg repository (or a folder in one)";
const REDACTED: &str = "[redacted]";

#[derive(Debug, Clone, Serialize)]
pub struct FolderView {
    pub folder: FolderWithCount,
    /// Visible folder names from the top level down to this folder.
    pub path: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct NewObject {
    pub folder_id: Option<FolderId>,
    pub name: String,
    pub notes: Option<String>,
    pub source_url: Option<String>,
    pub author: Option<String>,
    pub license: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AddedFile {
    pub asset_id: AssetId,
    pub object: ObjectFull,
}

#[derive(Debug, Clone, Serialize)]
pub struct UrlImport {
    pub object: ObjectFull,
    pub source: ImportSource,
    pub model_files_imported: u32,
    pub files_skipped: u32,
    pub cover_imported: bool,
    pub auth_required: bool,
    pub warning: Option<String>,
}

pub async fn create_folder(
    pool: &SqlitePool,
    library: &Library,
    parent: Option<FolderId>,
    name: &str,
) -> ServiceResult<FolderView> {
    if let Some(p) = parent {
        ensure_folder_visible(pool, p).await?;
    }
    let name = clean_name("folder", name)?;
    let folder = folders::create(pool, library, parent, &name).await?;
    folder_view(pool, folder.id).await
}

pub async fn rename_folder(
    pool: &SqlitePool,
    library: &Library,
    id: FolderId,
    name: &str,
) -> ServiceResult<FolderView> {
    ensure_folder_visible(pool, id).await?;
    let name = clean_name("folder", name)?;
    folders::rename(pool, library, id, &name).await?;
    folder_view(pool, id).await
}

/// `None` moves the folder to the top level. Private folders and objects inside it stay private.
pub async fn move_folder(
    pool: &SqlitePool,
    library: &Library,
    id: FolderId,
    new_parent: Option<FolderId>,
) -> ServiceResult<FolderView> {
    ensure_folder_visible(pool, id).await?;
    if let Some(p) = new_parent {
        ensure_folder_visible(pool, p).await?;
    }
    folders::move_to(pool, library, id, new_parent).await?;
    folder_view(pool, id).await
}

pub async fn create_object(
    pool: &SqlitePool,
    library: &Library,
    new: NewObject,
) -> ServiceResult<ObjectFull> {
    if let Some(f) = new.folder_id {
        ensure_folder_visible(pool, f).await?;
    }
    let non_empty = |v: Option<String>| v.filter(|s| !s.is_empty());
    let input = CreateObjectInput {
        name: clean_name("object", &new.name)?,
        folder_id: new.folder_id,
        notes: non_empty(clean_notes(new.notes)?),
        source_url: non_empty(clean_field("source_url", new.source_url)?),
        author: non_empty(clean_field("author", new.author)?),
        license: non_empty(clean_field("license", new.license)?),
        stl_paths: Vec::new(),
        cover_image_path: None,
    };
    let object = objects::create_with_files(pool, library, input).await?;
    get_object(pool, object.id).await
}

/// Only the fields that are `Some` change; an empty string clears a field (not the name).
pub async fn update_object(
    pool: &SqlitePool,
    library: &Library,
    id: ObjectId,
    patch: UpdateObjectPatch,
) -> ServiceResult<ObjectFull> {
    ensure_object_visible(pool, id).await?;
    let patch = UpdateObjectPatch {
        name: patch.name.map(|n| clean_name("object", &n)).transpose()?,
        notes: clean_notes(patch.notes)?,
        source_url: clean_field("source_url", patch.source_url)?,
        author: clean_field("author", patch.author)?,
        license: clean_field("license", patch.license)?,
    };
    if patch.name.is_none()
        && patch.notes.is_none()
        && patch.source_url.is_none()
        && patch.author.is_none()
        && patch.license.is_none()
    {
        return Err(ServiceError::Validation(
            "nothing to update: pass name, notes, source_url, author or license".into(),
        ));
    }
    objects::update(pool, library, id, patch).await?;
    get_object(pool, id).await
}

/// `None` moves the object to the library root.
pub async fn move_object(
    pool: &SqlitePool,
    library: &Library,
    id: ObjectId,
    folder: Option<FolderId>,
) -> ServiceResult<ObjectFull> {
    ensure_object_visible(pool, id).await?;
    if let Some(f) = folder {
        ensure_folder_visible(pool, f).await?;
    }
    objects::move_to(pool, library, id, folder).await?;
    get_object(pool, id).await
}

/// Attaches a tag by name. Visible tags match case-insensitively and keep their color; any other
/// name behaves exactly like a brand-new tag, whether or not hidden items already use it.
pub async fn add_tag(
    pool: &SqlitePool,
    object_id: ObjectId,
    tag: &str,
    color: Option<&str>,
) -> ServiceResult<ObjectFull> {
    ensure_object_visible(pool, object_id).await?;
    let name = clean_tag(tag)?;
    let color = clean_color(color)?;

    let visible = visibility::visible_tags(pool).await?;
    let seen = visible
        .iter()
        .find(|t| t.tag.name == name)
        .or_else(|| visible.iter().find(|t| t.tag.name.eq_ignore_ascii_case(&name)))
        .map(|t| t.tag.id);
    let tag_id = match seen {
        Some(id) => id,
        None => match tags::find_by_name(pool, &name).await? {
            // Re-issue so neither its id nor its color can tell that hidden items carry it.
            Some(t) if !visibility::tag_visible(pool, t.id).await? => {
                tags::reissue(pool, t.id, color.as_deref()).await?.id
            }
            Some(t) => t.id,
            None => tags::create(pool, &name, color.as_deref()).await?.id,
        },
    };
    tags::attach(pool, EntityKind::Object.as_str(), object_id.0, tag_id).await?;
    get_object(pool, object_id).await
}

/// Detaches a tag the object carries (exact name first, then case-insensitive). The tag row stays.
pub async fn remove_tag(pool: &SqlitePool, object_id: ObjectId, tag: &str) -> ServiceResult<ObjectFull> {
    let full = get_object(pool, object_id).await?;
    let name = clean_tag(tag)?;
    let own = full
        .tags
        .iter()
        .find(|t| t.name == name)
        .or_else(|| full.tags.iter().find(|t| t.name.eq_ignore_ascii_case(&name)));
    if let Some(t) = own {
        tags::detach(pool, EntityKind::Object.as_str(), object_id.0, t.id).await?;
    }
    get_object(pool, object_id).await
}

/// Replaces the content of a visible markdown or text asset.
pub async fn write_doc(
    pool: &SqlitePool,
    library: &Library,
    asset_id: AssetId,
    content: &str,
) -> ServiceResult<Asset> {
    let asset = load_visible_asset(pool, asset_id).await?;
    if !matches!(asset.kind, AssetKind::Markdown | AssetKind::Text) {
        return Err(ServiceError::Validation(format!(
            "asset {} is not an editable markdown or text document",
            asset_id.0
        )));
    }
    if content.len() > MAX_DOC_BYTES {
        return Err(ServiceError::Validation(format!("content is longer than {MAX_DOC_BYTES} bytes")));
    }
    plain_library_file(library, &asset)?;
    ensure_asset_visible(pool, asset_id).await?;
    files::write_doc(pool, library, asset_id, content).await?;
    get_asset(pool, asset_id).await
}

/// Copies a file from outside BenchVault's data folder into a visible object.
pub async fn add_file_from_path(
    pool: &SqlitePool,
    library: &Library,
    object_id: ObjectId,
    path: &str,
) -> ServiceResult<AddedFile> {
    ensure_object_visible(pool, object_id).await?;
    let given = absolute_path(path)?;
    if extension_kind(given).is_none() {
        return Err(ServiceError::Validation(format!(
            "unsupported file type; supported: {SUPPORTED_FILE_TYPES}"
        )));
    }
    let source = checked_source(library, given)?;
    let kind = classify_source(&source).ok_or_else(unreadable)?;
    let asset_id = match kind {
        Ingest::Gcode => files::add_gcode(pool, library, object_id, &source).await?.0.id,
        Ingest::Model => files::add_stl(pool, library, object_id, &source).await?.id,
        Ingest::Scad => files::add_scad(pool, library, object_id, &source).await?.id,
        Ingest::CadQuery => files::add_cadquery(pool, library, object_id, &source).await?.id,
        Ingest::Doc => files::add_doc(pool, library, object_id, &source).await?.id,
        Ingest::Attachment => files::add_attachment(pool, library, object_id, &source).await?.id,
    };
    let object = get_object(pool, object_id).await?;
    Ok(AddedFile { asset_id, object })
}

/// Imports into a visible folder (or the root). Stored credentials never appear in the result.
pub async fn import_from_url(
    pool: &SqlitePool,
    library: &Library,
    url: &str,
    folder: Option<FolderId>,
) -> ServiceResult<UrlImport> {
    if let Some(f) = folder {
        ensure_folder_visible(pool, f).await?;
    }
    let url = url.trim();
    if url.chars().count() > MAX_URL_CHARS || !imports::is_known_provider_url(url) {
        return Err(ServiceError::Validation(UNSUPPORTED_URL.into()));
    }
    let mut secrets = imports::stored_secrets(pool).await?;
    secrets.extend(mcp_settings::load(pool).await?.token);

    let report = imports::import_from_url(pool, library, url, folder)
        .await
        .map_err(|e| redact_error(e, &secrets))?;
    let object = get_object(pool, report.object.id).await?;
    Ok(UrlImport {
        object,
        source: report.source,
        model_files_imported: report.model_files_imported,
        files_skipped: report.files_skipped,
        cover_imported: report.cover_imported,
        auth_required: report.auth_required,
        warning: report.warning.map(|w| redact(&w, &secrets)),
    })
}

async fn folder_view(pool: &SqlitePool, id: FolderId) -> ServiceResult<FolderView> {
    let rows = list_folders(pool).await?;
    let by_id: HashMap<i64, &FolderWithCount> = rows.iter().map(|r| (r.folder.id.0, r)).collect();
    let row = by_id.get(&id.0).copied().ok_or_else(|| not_found("folder", id.0))?;
    let mut path = Vec::new();
    let mut cur = Some(row);
    while let Some(f) = cur {
        if path.len() > by_id.len() {
            break;
        }
        path.push(f.folder.name.clone());
        cur = f.folder.parent_id.and_then(|p| by_id.get(&p.0).copied());
    }
    path.reverse();
    Ok(FolderView { folder: row.clone(), path })
}

fn clean_name(kind: &str, raw: &str) -> ServiceResult<String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err(ServiceError::Validation(format!("{kind} name must not be empty")));
    }
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(ServiceError::Validation(format!(
            "{kind} name is longer than {MAX_NAME_CHARS} characters"
        )));
    }
    if name.chars().any(char::is_control) {
        return Err(ServiceError::Validation(format!("{kind} name must not contain control characters")));
    }
    Ok(name.to_string())
}

fn clean_field(field: &str, raw: Option<String>) -> ServiceResult<Option<String>> {
    let Some(raw) = raw else { return Ok(None) };
    let v = raw.trim();
    if v.chars().count() > MAX_FIELD_CHARS {
        return Err(ServiceError::Validation(format!("{field} is longer than {MAX_FIELD_CHARS} characters")));
    }
    if v.chars().any(char::is_control) {
        return Err(ServiceError::Validation(format!("{field} must not contain control characters")));
    }
    Ok(Some(v.to_string()))
}

fn clean_notes(raw: Option<String>) -> ServiceResult<Option<String>> {
    match raw {
        Some(n) if n.len() > MAX_NOTES_BYTES => Err(ServiceError::Validation(format!(
            "notes are longer than {MAX_NOTES_BYTES} bytes"
        ))),
        other => Ok(other),
    }
}

fn clean_tag(raw: &str) -> ServiceResult<String> {
    let tag = raw.trim();
    if tag.is_empty() {
        return Err(ServiceError::Validation("tag must not be empty".into()));
    }
    if tag.chars().count() > MAX_TAG_CHARS {
        return Err(ServiceError::Validation(format!("tag is longer than {MAX_TAG_CHARS} characters")));
    }
    if tag.chars().any(char::is_control) {
        return Err(ServiceError::Validation("tag must not contain control characters".into()));
    }
    Ok(tag.to_string())
}

fn clean_color(raw: Option<&str>) -> ServiceResult<Option<String>> {
    let Some(c) = raw.map(str::trim).filter(|c| !c.is_empty()) else { return Ok(None) };
    if c.len() > MAX_COLOR_CHARS || !c.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '#' || ch == '-') {
        return Err(ServiceError::Validation(
            "color must be a hex color like #ff8800 or a color name like red".into(),
        ));
    }
    Ok(Some(c.to_string()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ingest {
    Gcode,
    Model,
    Scad,
    CadQuery,
    Doc,
    Attachment,
}

/// Same extension set as the library watcher's classifier, from the name alone (`.py` counts as
/// CadQuery here); anything else (an `Other` kind) is refused.
fn extension_kind(path: &Path) -> Option<Ingest> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "gcode" | "bgcode" | "gco" | "g" => Ingest::Gcode,
        "stl" | "obj" | "step" | "stp" | "3mf" => Ingest::Model,
        "scad" => Ingest::Scad,
        "py" => Ingest::CadQuery,
        "md" | "markdown" | "txt" => Ingest::Doc,
        "iges" | "igs" | "f3d" | "sldprt" | "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" => {
            Ingest::Attachment
        }
        _ => return None,
    })
}

/// `extension_kind`, with a `.py` file accepted only when it looks like a CadQuery script.
fn classify_source(path: &Path) -> Option<Ingest> {
    match extension_kind(path)? {
        Ingest::CadQuery if !files::is_cadquery_py(path) => None,
        kind => Some(kind),
    }
}

fn unreadable() -> ServiceError {
    ServiceError::Validation(UNREADABLE_SOURCE.into())
}

/// Checks on the path string alone, before anything touches the filesystem.
fn absolute_path(raw: &str) -> ServiceResult<&Path> {
    if raw.is_empty() || raw.len() > MAX_PATH_BYTES || raw.contains('\0') {
        return Err(ServiceError::Validation("path must be a non-empty absolute file path".into()));
    }
    let given = Path::new(raw);
    if !given.is_absolute() {
        return Err(ServiceError::Validation("path must be absolute".into()));
    }
    Ok(given)
}

/// Canonical path of a readable regular file outside the app data dir (the library root's parent,
/// holding the DB). Every refusal that depends on the filesystem shares one error, so no path can
/// be probed.
fn checked_source(library: &Library, given: &Path) -> ServiceResult<PathBuf> {
    let protected = protected_dirs(library);
    if within_any(&lexical_normalize(given), &protected) {
        return Err(unreadable());
    }
    let canonical = given.canonicalize().map_err(|_| unreadable())?;
    if within_any(&canonical, &protected) {
        return Err(unreadable());
    }
    let meta = std::fs::metadata(&canonical).map_err(|_| unreadable())?;
    if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
        return Err(unreadable());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() > 1 {
            return Err(unreadable());
        }
    }
    std::fs::File::open(&canonical).map_err(|_| unreadable())?;
    Ok(canonical)
}

fn protected_dirs(library: &Library) -> Vec<PathBuf> {
    let root = library.root();
    let data = root.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(root);
    let mut dirs = Vec::new();
    for dir in [data, root] {
        dirs.push(lexical_normalize(dir));
        if let Ok(c) = dir.canonicalize() {
            dirs.push(c);
        }
    }
    dirs
}

fn within_any(path: &Path, dirs: &[PathBuf]) -> bool {
    dirs.iter().any(|d| within(path, d))
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn within(path: &Path, dir: &Path) -> bool {
    let lower = |p: &Path| PathBuf::from(p.to_string_lossy().to_lowercase());
    lower(path).starts_with(lower(dir))
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn within(path: &Path, dir: &Path) -> bool {
    path.starts_with(dir)
}

fn redact_error(e: ServiceError, secrets: &[String]) -> ServiceError {
    match e {
        ServiceError::NotFound(m) => ServiceError::NotFound(redact(&m, secrets)),
        ServiceError::Conflict(m) => ServiceError::Conflict(redact(&m, secrets)),
        ServiceError::Validation(m) => ServiceError::Validation(redact(&m, secrets)),
        ServiceError::Other(m) => ServiceError::Other(redact(&m, secrets)),
        other => other,
    }
}

/// Removes stored secrets (raw and percent-encoded) and any `key=` / `token=` query value.
fn redact(text: &str, secrets: &[String]) -> String {
    let mut out = text.to_string();
    for s in secrets.iter().map(|s| s.trim()).filter(|s| s.len() >= 4) {
        out = out.replace(s, REDACTED).replace(&percent_encode(s), REDACTED);
    }
    scrub_query_secrets(&out)
}

fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn scrub_query_secrets(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        let hit = ["key=", "token="]
            .iter()
            .filter_map(|n| lower[i..].find(n).map(|p| i + p + n.len()))
            .min();
        let Some(start) = hit else {
            out.push_str(&text[i..]);
            break;
        };
        out.push_str(&text[i..start]);
        if text[start..].starts_with(REDACTED) {
            out.push_str(REDACTED);
            i = start + REDACTED.len();
            continue;
        }
        let end = text[start..]
            .find(|c: char| c.is_whitespace() || "&)\"'>],;".contains(c))
            .map_or(text.len(), |e| start + e);
        if end > start {
            out.push_str(REDACTED);
        }
        i = end;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_lexically() {
        assert_eq!(lexical_normalize(Path::new("/a/b/../c/./d")), PathBuf::from("/a/c/d"));
        assert_eq!(lexical_normalize(Path::new("/../../etc")), PathBuf::from("/etc"));
        assert_eq!(lexical_normalize(Path::new("x/./y/..")), PathBuf::from("x"));
    }

    #[test]
    fn redacts_stored_secrets_and_query_values() {
        let secrets = vec!["s3cr3t/key+1".to_string(), "ab".to_string()];
        let msg = "http: error sending request for url (https://x.test/api?key=s3cr3t%2Fkey%2B1&a=1) s3cr3t/key+1";
        assert_eq!(
            redact(msg, &secrets),
            "http: error sending request for url (https://x.test/api?key=[redacted]&a=1) [redacted]"
        );
        assert_eq!(
            redact("see https://h/x?access_token=QQQ&Private_Token=RRR done", &[]),
            "see https://h/x?access_token=[redacted]&Private_Token=[redacted] done"
        );
        assert_eq!(redact("no secrets here", &[]), "no secrets here");
        let e = redact_error(ServiceError::Validation("bad s3cr3t/key+1".into()), &secrets);
        assert_eq!(e.to_string(), "validation: bad [redacted]");
    }

    #[test]
    fn cleans_names_tags_and_colors() {
        assert_eq!(clean_name("folder", "  Jigs ").unwrap(), "Jigs");
        assert!(clean_name("folder", "   ").is_err());
        assert!(clean_name("folder", "a\nb").is_err());
        assert!(clean_name("folder", &"x".repeat(MAX_NAME_CHARS + 1)).is_err());
        assert!(clean_name("folder", &"é".repeat(MAX_NAME_CHARS)).is_ok());
        assert!(clean_tag("").is_err());
        assert_eq!(clean_color(Some(" #ff8800 ")).unwrap().as_deref(), Some("#ff8800"));
        assert_eq!(clean_color(Some("")).unwrap(), None);
        assert!(clean_color(Some("red; drop")).is_err());
    }

    #[test]
    fn classifies_like_the_watcher() {
        for (name, kind) in [
            ("a.STL", Some(Ingest::Model)),
            ("a.3mf", Some(Ingest::Model)),
            ("a.gcode", Some(Ingest::Gcode)),
            ("a.scad", Some(Ingest::Scad)),
            ("a.md", Some(Ingest::Doc)),
            ("a.txt", Some(Ingest::Doc)),
            ("a.png", Some(Ingest::Attachment)),
            ("a.f3d", Some(Ingest::Attachment)),
            ("a.svg", None),
            ("a.exe", None),
            ("a.db", None),
            ("noext", None),
            ("missing.py", None),
        ] {
            assert_eq!(classify_source(Path::new(name)), kind, "{name}");
        }
        assert_eq!(extension_kind(Path::new("/x/missing.py")), Some(Ingest::CadQuery));
        assert_eq!(extension_kind(Path::new("/x/benchvault.db")), None);
    }
}
