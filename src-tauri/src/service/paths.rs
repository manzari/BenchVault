use std::path::{Component, Path};

use sqlx::SqlitePool;

use crate::domain::{FolderId, ObjectId};
use crate::library::Library;
use crate::repository;

use super::ServiceResult;

/// Marker suffix that signals "this directory is an object" when the watcher needs to
/// auto-materialize tree nodes for a path it's never seen before.
pub const OBJECT_DIR_MARKER: &str = ".obj";

/// How `resolve_for_ingest` should treat a path whose owning object isn't in the DB yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngestMode {
    /// Only resolve to objects that already exist; never create anything. Used when
    /// we just need to map a path to its (existing) owner.
    AttachOnly,
    /// Auto-create missing folders/objects, but only when the directory directly
    /// containing the file is tagged with the `.obj` marker. Conservative default
    /// for *live* watcher events, where transient activity from other tools should
    /// not spawn objects.
    AutoCreateMarked,
    /// Auto-create missing folders/objects for any asset-bearing directory, no marker
    /// required. Mirrors the on-disk tree into the DB. Used by the explicit / startup
    /// reconcile sweep, where the user has opted into "make the library match disk".
    AutoCreateMirror,
}

impl IngestMode {
    fn creates(self) -> bool {
        !matches!(self, IngestMode::AttachOnly)
    }
    fn requires_marker(self) -> bool {
        matches!(self, IngestMode::AutoCreateMarked)
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedTarget {
    pub object_id: ObjectId,
    pub file_name: String,
    pub rel_path: String,
}

/// Resolve `abs` (which must live under `library.root()`) to an object that should own
/// the file. `mode` controls whether missing folders/objects are created and whether the
/// `.obj` marker is required to do so (see [`IngestMode`]). Known folder and object
/// directories are matched from the root down: the first known object directory on the way
/// owns the file (also from a subdirectory of it). Otherwise the directory directly containing
/// the file becomes the object and the unknown directories above it folders — matching the
/// canonical `<folder chain>/<object dir>/<files>` layout. A new row never takes a directory
/// that a sibling folder or object already has. Returns `Ok(None)` for paths we deliberately
/// ignore (loose root file, file directly inside a folder's directory, file under an unknown
/// dir we won't create, file outside the library, …). Folder creation is gated on the object
/// segment being resolvable, so we never leave orphan folder rows behind.
pub async fn resolve_for_ingest(
    pool: &SqlitePool,
    library: &Library,
    abs: &Path,
    mode: IngestMode,
) -> ServiceResult<Option<ResolvedTarget>> {
    let rel = match abs.strip_prefix(library.root()) {
        Ok(r) => r,
        Err(_) => return Ok(None),
    };

    let mut comps: Vec<String> = Vec::new();
    for c in rel.components() {
        match c {
            Component::Normal(s) => match s.to_str() {
                Some(s) => comps.push(s.to_string()),
                None => return Ok(None),
            },
            Component::CurDir => {}
            _ => return Ok(None),
        }
    }
    if comps.is_empty() {
        return Ok(None);
    }

    let file_name = comps.pop().unwrap();
    if comps.is_empty() {
        eprintln!("[watcher] ignoring loose file at library root: {}", rel.display());
        return Ok(None);
    }
    let resolved = |object_id| {
        Ok(Some(ResolvedTarget {
            object_id,
            file_name: file_name.clone(),
            rel_path: rel.to_string_lossy().into_owned(),
        }))
    };

    // Walk known directories non-mutatively. Every segment from the first unknown one on is
    // queued for creation, since nested DB rows can't exist under a non-existent parent.
    let mut current_folder_id: Option<FolderId> = None;
    let mut known = 0;
    for seg in &comps {
        if let Some(f) = repository::folders::find_by_parent_and_dir(pool, current_folder_id, seg).await? {
            current_folder_id = Some(f.id);
            known += 1;
            continue;
        }
        if let Some(o) = repository::objects::find_by_folder_and_dir(pool, current_folder_id, seg).await? {
            return resolved(o.id);
        }
        break;
    }

    // The deepest segment is the object; the others become folders. Neither can collide
    // with a sibling: the first pending segment matched no folder or object above.
    let Some((object_dir, pending_folders)) = comps[known..].split_last() else {
        eprintln!(
            "[watcher] ignoring file directly inside a folder's directory: {}",
            rel.display()
        );
        return Ok(None);
    };

    // The .obj marker is only valid on the *object* segment, never on a folder segment.
    if pending_folders.iter().any(|s| s.ends_with(OBJECT_DIR_MARKER)) {
        eprintln!(
            "[watcher] ignoring path: .obj marker on a non-leaf segment: {}",
            rel.display()
        );
        return Ok(None);
    }
    if !may_create_object(mode, object_dir) {
        eprintln!("[watcher] ignoring file under unknown dir: {}", rel.display());
        return Ok(None);
    }

    // Commit the deferred folder creations now that we know the object will be created too.
    let mut parent = current_folder_id;
    for seg in pending_folders {
        let created = repository::folders::create(pool, parent, seg, seg).await?;
        eprintln!(
            "[watcher] auto-created folder id={} dir_name='{}'",
            created.id.0, seg
        );
        parent = Some(created.id);
    }
    resolved(create_object(pool, parent, object_dir).await?)
}

/// Whether `mode` permits materializing an object for `object_dir` that isn't in the DB:
/// the mode must create at all, and if it requires the marker the dir must carry it.
fn may_create_object(mode: IngestMode, object_dir: &str) -> bool {
    mode.creates() && (!mode.requires_marker() || object_dir.ends_with(OBJECT_DIR_MARKER))
}

async fn create_object(
    pool: &SqlitePool,
    folder_id: Option<FolderId>,
    object_dir: &str,
) -> ServiceResult<ObjectId> {
    let display_name = strip_marker(object_dir);
    let created = repository::objects::create(pool, folder_id, display_name, object_dir).await?;
    eprintln!(
        "[watcher] auto-created object id={} dir_name='{}' name='{}'",
        created.id.0, object_dir, display_name
    );
    Ok(created.id)
}

pub(crate) fn strip_marker(dir_name: &str) -> &str {
    dir_name
        .strip_suffix(OBJECT_DIR_MARKER)
        .map(|s| s.trim_end_matches('.').trim_end())
        .filter(|s| !s.is_empty())
        .unwrap_or(dir_name)
}

/// What the DB knows about a library-relative directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirOwner {
    Folder(FolderId),
    Object(ObjectId),
    InsideObject(ObjectId),
    Unknown,
}

pub async fn locate_dir(pool: &SqlitePool, segs: &[String]) -> ServiceResult<DirOwner> {
    let mut current: Option<FolderId> = None;
    for (i, seg) in segs.iter().enumerate() {
        if let Some(f) = repository::folders::find_by_parent_and_dir(pool, current, seg).await? {
            current = Some(f.id);
            continue;
        }
        if let Some(o) = repository::objects::find_by_folder_and_dir(pool, current, seg).await? {
            return Ok(if i + 1 == segs.len() {
                DirOwner::Object(o.id)
            } else {
                DirOwner::InsideObject(o.id)
            });
        }
        return Ok(DirOwner::Unknown);
    }
    Ok(current.map(DirOwner::Folder).unwrap_or(DirOwner::Unknown))
}

/// Library-relative path segments of `abs`, or `None` if it isn't a plain path under the root.
pub fn rel_segments(library: &Library, abs: &Path) -> Option<Vec<String>> {
    let rel = abs.strip_prefix(library.root()).ok()?;
    let mut out = Vec::new();
    for c in rel.components() {
        match c {
            Component::Normal(s) => out.push(s.to_str()?.to_string()),
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(out)
}

pub fn segments_to_rel(segs: &[String]) -> String {
    segs.iter().collect::<std::path::PathBuf>().to_string_lossy().into_owned()
}
