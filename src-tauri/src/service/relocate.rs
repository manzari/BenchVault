//! Keeps DB rows attached to directories the user moved or renamed on disk.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use sqlx::SqlitePool;

use crate::domain::{FolderId, ObjectId, UpdateObjectPatch};
use crate::library::Library;
use crate::repository;

use super::paths::{self, DirOwner};
use super::ServiceResult;

/// Objects that lost assets during one sweep, with the objects that received them.
#[derive(Default)]
pub struct Sweep {
    drained: HashMap<ObjectId, HashSet<ObjectId>>,
}

impl Sweep {
    pub fn note(&mut self, from: Option<ObjectId>, to: Option<ObjectId>) {
        let Some(from) = from else { return };
        let dests = self.drained.entry(from).or_default();
        if let Some(to) = to.filter(|t| *t != from) {
            dests.insert(to);
        }
    }
}

async fn folder_hidden(pool: &SqlitePool, id: Option<FolderId>) -> ServiceResult<bool> {
    Ok(match id {
        Some(f) => repository::folders::is_effectively_private(pool, f).await?,
        None => false,
    })
}

/// Re-point the folder or object row that owned directory `old` at `new`, rewriting asset
/// paths below it. Only acts when `old` is a known row and `new` is not; missing parents
/// of `new` become folders. A row leaving a private ancestor is flagged private itself.
pub async fn move_dir_row(pool: &SqlitePool, old: &[String], new: &[String]) -> ServiceResult<bool> {
    if old.is_empty() || new.starts_with(old) {
        return Ok(false);
    }
    let Some((new_dir, parent_segs)) = new.split_last() else {
        return Ok(false);
    };
    let owner = paths::locate_dir(pool, old).await?;
    if !matches!(owner, DirOwner::Folder(_) | DirOwner::Object(_)) {
        return Ok(false);
    }
    if paths::locate_dir(pool, new).await? != DirOwner::Unknown {
        return Ok(false);
    }

    let mut parent: Option<FolderId> = None;
    for seg in parent_segs {
        parent = Some(match repository::folders::find_by_parent_and_dir(pool, parent, seg).await? {
            Some(f) => f.id,
            None => repository::folders::create(pool, parent, seg, seg).await?.id,
        });
    }
    let parent_hidden = folder_hidden(pool, parent).await?;
    let renamed = old.last() != Some(new_dir);

    match owner {
        DirOwner::Folder(id) => {
            let was_hidden = repository::folders::is_effectively_private(pool, id).await?;
            repository::folders::move_to(pool, id, parent).await?;
            repository::folders::set_dir_name(pool, id, new_dir).await?;
            if renamed {
                repository::folders::rename(pool, id, new_dir).await?;
            }
            if was_hidden && !parent_hidden {
                repository::folders::set_private(pool, id, true).await?;
            }
        }
        DirOwner::Object(id) => {
            let object = repository::objects::get_basic(pool, id).await?;
            let was_hidden = object.is_private || folder_hidden(pool, object.folder_id).await?;
            repository::objects::move_to(pool, id, parent).await?;
            repository::objects::set_dir_name(pool, id, new_dir).await?;
            if renamed {
                let patch = UpdateObjectPatch {
                    name: Some(paths::strip_marker(new_dir).to_string()),
                    ..Default::default()
                };
                repository::objects::update(pool, id, patch).await?;
            }
            if was_hidden && !parent_hidden {
                repository::objects::set_private(pool, id, true).await?;
            }
        }
        _ => unreachable!(),
    }

    repository::assets::relocate_prefix(
        pool,
        &paths::segments_to_rel(old),
        &paths::segments_to_rel(new),
    )
    .await?;
    eprintln!(
        "[watcher] directory moved {} → {}",
        paths::segments_to_rel(old),
        paths::segments_to_rel(new)
    );
    Ok(true)
}

/// A tracked file of `object` (at `old_rel`, now gone) turned up at `new_segs`. If one of the
/// object's directories vanished and the file sits at the same spot below a new, unknown
/// directory, that directory was moved: carry the row along instead of re-ingesting.
pub async fn follow_moved_dir(
    pool: &SqlitePool,
    library: &Library,
    object: ObjectId,
    old_rel: &str,
    new_segs: &[String],
) -> ServiceResult<bool> {
    // The owner may be a deleted object whose asset rows outlived it.
    let row = match repository::objects::get_basic(pool, object).await {
        Ok(o) => o,
        Err(sqlx::Error::RowNotFound) => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    let mut chain = match row.folder_id {
        Some(f) => repository::folders::dir_chain(pool, f).await?,
        None => Vec::new(),
    };
    match repository::objects::get_dir_name(pool, object).await? {
        Some(d) if !d.is_empty() => chain.push(d),
        _ => return Ok(false),
    }
    let old_segs: Vec<String> = Path::new(old_rel)
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    if old_segs.len() <= chain.len() || !old_segs.starts_with(&chain) {
        return Ok(false);
    }
    for i in 1..=chain.len() {
        let unit = &chain[..i];
        if library.absolute(Path::new(&paths::segments_to_rel(unit))).exists() {
            continue;
        }
        let suffix = &old_segs[i..];
        if new_segs.len() <= suffix.len() || !new_segs.ends_with(suffix) {
            continue;
        }
        if move_dir_row(pool, unit, &new_segs[..new_segs.len() - suffix.len()]).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Drop objects this sweep emptied whose directory is gone and whose files all ended up in
/// one other object; that object inherits their notes, tags, links and privacy. Folders left
/// empty and without a directory go too. Objects that merely lost files are kept.
pub async fn fold_drained(pool: &SqlitePool, library: &Library, sweep: Sweep) -> ServiceResult<usize> {
    let mut folded = 0;
    for (id, dests) in sweep.drained {
        if dests.len() != 1 {
            continue;
        }
        let dest = *dests.iter().next().unwrap();
        if !repository::objects::asset_ids_for_object(pool, id).await?.is_empty() {
            continue;
        }
        let object = match repository::objects::get_basic(pool, id).await {
            Ok(o) => o,
            Err(sqlx::Error::RowNotFound) => continue,
            Err(e) => return Err(e.into()),
        };
        let mut chain = match object.folder_id {
            Some(f) => repository::folders::dir_chain(pool, f).await?,
            None => Vec::new(),
        };
        chain.push(repository::objects::get_dir_name(pool, id).await?.unwrap_or_default());
        if library.absolute(Path::new(&paths::segments_to_rel(&chain))).exists() {
            continue;
        }

        if object.is_private || folder_hidden(pool, object.folder_id).await? {
            repository::objects::set_private(pool, dest, true).await?;
        }
        repository::objects::absorb(pool, id, dest).await?;
        repository::tags::delete_for_entity(pool, "object", id.0).await?;
        repository::objects::soft_delete(pool, id).await?;
        eprintln!("[watcher] merged moved object id={} into id={}", id.0, dest.0);
        folded += 1;

        let mut cur = object.folder_id;
        while let Some(f) = cur {
            chain.pop();
            if library.absolute(Path::new(&paths::segments_to_rel(&chain))).exists()
                || !repository::folders::list_active_children(pool, f).await?.is_empty()
                || !repository::folders::list_active_object_children(pool, f).await?.is_empty()
            {
                break;
            }
            cur = repository::folders::get(pool, f).await?.parent_id;
            repository::folders::soft_delete(pool, f).await?;
            eprintln!("[watcher] removed empty folder id={} (directory gone)", f.0);
        }
    }
    Ok(folded)
}
