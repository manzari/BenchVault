use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use notify::event::{ModifyKind, RenameMode};
use notify::{EventKind, RecursiveMode};
use notify_debouncer_full::{new_debouncer, DebouncedEvent};
use sqlx::{Row, SqlitePool};
use tauri::AppHandle;

use crate::domain::{Asset, AssetKind, GcodeMetadata, ObjectAssetRole, ObjectId};
use crate::events::{self, AppEvent};
use crate::jobs::autosync::AutoSync;
use crate::library::{self, Library};
use crate::parsers;
use crate::repository;
use crate::service;
use crate::service::paths::IngestMode;
use crate::service::relocate::{self, Sweep};
use crate::service::ServiceResult;

const DEBOUNCE: Duration = Duration::from_millis(750);

/// Spawn the library file-watcher on its own OS thread. The thread owns the `notify`
/// debouncer and dispatches each batched event into a tokio runtime via
/// `tauri::async_runtime::block_on` so it can call into the existing async services.
pub fn spawn(pool: SqlitePool, library: Arc<Library>, app: AppHandle, autosync: AutoSync) {
    let _ = std::thread::Builder::new()
        .name("library-watcher".into())
        .spawn(move || run(pool, library, app, autosync));
}

fn run(pool: SqlitePool, library: Arc<Library>, app: AppHandle, autosync: AutoSync) {
    let (tx, rx) = std::sync::mpsc::channel();
    let mut debouncer = match new_debouncer(DEBOUNCE, None, tx) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("[watcher] failed to start debouncer: {e}");
            return;
        }
    };
    if let Err(e) = debouncer.watch(library.root(), RecursiveMode::Recursive) {
        eprintln!("[watcher] failed to watch {:?}: {e}", library.root());
        return;
    }
    eprintln!("[watcher] watching {:?}", library.root());

    while let Ok(result) = rx.recv() {
        tauri::async_runtime::block_on(handle_batch(&pool, &library, &app, &autosync, result));
    }

    drop(debouncer);
}

async fn handle_batch(
    pool: &SqlitePool,
    library: &Library,
    app: &AppHandle,
    autosync: &AutoSync,
    result: notify_debouncer_full::DebounceEventResult,
) {
    let events = match result {
        Ok(ev) => ev,
        Err(errs) => {
            for e in errs {
                eprintln!("[watcher] notify error: {e}");
            }
            return;
        }
    };

    let mut changed = false;
    for ev in events {
        match dispatch_event(pool, library, ev).await {
            Ok(true) => changed = true,
            Ok(false) => {}
            Err(e) => eprintln!("[watcher] handler error: {e}"),
        }
    }
    if changed {
        events::emit(app, AppEvent::LibraryChanged);
        autosync.ping();
    }
}

async fn dispatch_event(
    pool: &SqlitePool,
    library: &Library,
    ev: DebouncedEvent,
) -> ServiceResult<bool> {
    let kind = ev.kind;
    let paths = ev.paths.clone();

    let thumbnails = library.root().join("thumbnails");
    if paths.iter().any(|p| p.starts_with(&thumbnails)) {
        return Ok(false);
    }
    if paths.is_empty() {
        return Ok(false);
    }

    match kind {
        EventKind::Create(_) => on_create(pool, library, &paths[0]).await,
        EventKind::Modify(ModifyKind::Data(_)) => on_modify(pool, library, &paths[0]).await,
        EventKind::Modify(ModifyKind::Name(RenameMode::Both)) if paths.len() >= 2 => {
            on_rename(pool, library, &paths[0], &paths[1]).await
        }
        EventKind::Modify(ModifyKind::Name(RenameMode::From)) => {
            on_delete(pool, library, &paths[0]).await
        }
        EventKind::Modify(ModifyKind::Name(RenameMode::To)) => {
            on_create(pool, library, &paths[0]).await
        }
        EventKind::Remove(_) => on_delete(pool, library, &paths[0]).await,
        _ => Ok(false),
    }
}

/// Walk the whole library tree and ingest any on-disk file that isn't tracked
/// yet, returning the number of files newly ingested.
///
/// The live watcher only sees filesystem events while the app is running, and
/// even then inotify can drop them (queue overflow, or the lost-event race when
/// a file is written into a directory the instant it's created). So anything a
/// slicer or the user dropped into the library while we weren't looking —
/// notably gcode a slicer saved back into an object's folder between sessions —
/// stays invisible, and therefore never syncs to USB. This sweep closes that
/// gap. Unlike live events it runs in mirror mode, so directories holding asset
/// files that aren't objects yet are materialized too (ancestors become folders)
/// — new object dirs dropped on disk show up, not just files in known objects.
/// Classification, path→object resolution and the relpath/sha dedupe otherwise
/// match a live event; already-tracked files are skipped (by relative path)
/// before they're hashed, so re-running over a mostly-tracked library is cheap.
///
/// It also follows what was moved or removed on disk meanwhile: an untracked file
/// whose content matches a tracked file that is gone from its path is that file,
/// moved (its object or folder row is carried along when the whole directory
/// moved); tracked files found nowhere are dropped. The count includes those.
pub async fn reconcile(pool: &SqlitePool, library: &Library) -> ServiceResult<usize> {
    let root = library.root();
    // The thumbnails cache and the `_orphans` parking lot (migrate_layout) aren't
    // part of the user-visible tree and must never become objects.
    let skip = [root.join("thumbnails"), root.join("_orphans")];
    let mut files = Vec::new();
    collect_files(root, &skip, &mut files);

    let mut sweep = Sweep::default();
    let mut ingested = 0usize;
    // Moved files first, so a moved directory takes its row along before any new file in
    // it could spawn a second object for the same directory.
    for pass in [Pass::MovesOnly, Pass::All] {
        for abs in &files {
            // Mirror mode: an asset-bearing directory that isn't a known object becomes
            // one (ancestors become folders), so new object dirs dropped on disk show up
            // — not just files landing in objects we already track.
            match ingest_new_file(pool, library, abs, IngestMode::AutoCreateMirror, &mut sweep, pass).await {
                Ok(true) => ingested += 1,
                Ok(false) => {}
                Err(e) => eprintln!("[watcher] reconcile error for {}: {e}", abs.display()),
            }
        }
    }
    // Only now is a still-missing file really gone rather than moved.
    let pruned = prune_missing(pool, library, &mut sweep).await?;
    let folded = relocate::fold_drained(pool, library, sweep).await?;
    if ingested + pruned + folded > 0 {
        eprintln!(
            "[watcher] reconcile: {ingested} file(s) ingested or relocated, {pruned} vanished, {folded} object(s) merged"
        );
    }
    Ok(ingested + pruned + folded)
}

#[derive(Clone, Copy, PartialEq)]
enum Pass {
    /// Only re-home tracked files that moved; leave new files alone.
    MovesOnly,
    All,
}

/// Drop asset rows whose file no longer exists, as a live delete event would have.
async fn prune_missing(pool: &SqlitePool, library: &Library, sweep: &mut Sweep) -> ServiceResult<usize> {
    if !library.root().is_dir() {
        return Ok(0);
    }
    let mut pruned = 0usize;
    for (id, rel) in repository::assets::list_active_paths(pool).await? {
        if rel.is_empty() || library.absolute(Path::new(&rel)).exists() {
            continue;
        }
        let asset = repository::assets::get(pool, id).await?;
        let owner = repository::objects::object_id_for_asset(pool, id).await?;
        // An identical file tracked elsewhere tells us where this object's content went.
        let mut dest = None;
        if let Some(sha) = asset.sha256.as_deref() {
            for twin in repository::assets::list_by_sha256(pool, sha).await? {
                if twin.id != id && is_present(library, &twin) {
                    dest = repository::objects::object_id_for_asset(pool, twin.id).await?;
                    break;
                }
            }
        }
        service::files::purge_asset_rows(pool, id).await?;
        if let Some(o) = owner {
            repository::objects::touch(pool, o).await?;
        }
        sweep.note(owner, dest);
        eprintln!("[watcher] dropped vanished file {rel}");
        pruned += 1;
    }
    Ok(pruned)
}

fn is_present(library: &Library, asset: &Asset) -> bool {
    !asset.relative_path.is_empty() && library.absolute(Path::new(&asset.relative_path)).is_file()
}

/// Depth-first collect of regular files under `root`, skipping any directory in
/// `skip_dirs`, hidden entries (including our own `.bv-*` tempfiles), macOS junk,
/// and symlinks — mirroring the folder-import walker. A directory's files come before those of
/// its subdirectories, so a new directory with files becomes the object that owns the files below.
fn collect_files(root: &Path, skip_dirs: &[PathBuf], out: &mut Vec<PathBuf>) {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_s = name.to_string_lossy();
            if name_s.starts_with('.') || name_s == "__MACOSX" {
                continue;
            }
            let ft = match entry.file_type() {
                Ok(ft) => ft,
                Err(_) => continue,
            };
            if ft.is_symlink() {
                continue;
            }
            let path = entry.path();
            if skip_dirs.iter().any(|s| *s == path) {
                continue;
            }
            if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file() {
                out.push(path);
            }
        }
    }
}

/// Live watcher entrypoint for a created/renamed-in path. Uses the conservative
/// marker mode so transient activity from other tools doesn't spawn objects.
async fn on_create(pool: &SqlitePool, library: &Library, abs: &Path) -> ServiceResult<bool> {
    let mut sweep = Sweep::default();
    if !abs.is_dir() {
        return ingest_new_file(pool, library, abs, IngestMode::AutoCreateMarked, &mut sweep, Pass::All).await;
    }
    // A whole directory appeared (moved or copied in): its files raise no events of their own.
    let mut files = Vec::new();
    collect_files(abs, &[], &mut files);
    let mut changed = false;
    for f in files {
        changed |= ingest_new_file(pool, library, &f, IngestMode::AutoCreateMarked, &mut sweep, Pass::All).await?;
    }
    Ok(changed)
}

/// Ingest a single on-disk file as a new asset under its owning object, creating the
/// object/folders per `mode` if needed. Shared by live events (`on_create`) and the
/// reconcile sweep. Idempotent: skips files already tracked by relative path or sha.
async fn ingest_new_file(
    pool: &SqlitePool,
    library: &Library,
    abs: &Path,
    mode: IngestMode,
    sweep: &mut Sweep,
    pass: Pass,
) -> ServiceResult<bool> {
    if !abs.is_file() {
        return Ok(false);
    }
    if library.ignore_set().check(abs) {
        return Ok(false);
    }
    let (kind, role) = match classify(abs) {
        Some(c) => c,
        None => return Ok(false),
    };

    // Clean the OrcaSlicer 2.3.2 Kobra-breaking line on first discovery if the
    // user opted in, before the dedupe/attach below stat & hash the file — so the
    // tracked size/hash reflect the cleaned bytes.
    if matches!(kind, AssetKind::Gcode)
        && service::settings::get_clean_kobra_gcode(pool).await.unwrap_or(false)
    {
        if let Err(e) = service::files::clean_gcode_file_in_place(library, abs) {
            eprintln!("[watcher] kobra clean failed for {}: {e}", abs.display());
        }
    }

    let rel = match abs.strip_prefix(library.root()) {
        Ok(r) => r.to_string_lossy().into_owned(),
        Err(_) => return Ok(false),
    };
    if repository::assets::find_by_relative_path(pool, &rel).await?.is_some() {
        return Ok(false);
    }

    if let Ok(sha) = service::files::sha256_file(abs) {
        let twins = repository::assets::list_by_sha256(pool, &sha).await?;
        if let Some(existing) = twins.iter().find(|a| is_present(library, a)) {
            eprintln!(
                "[watcher] sha256 dedupe: skipping {} (already tracked at {})",
                rel, existing.relative_path
            );
            return Ok(false);
        }
        // Every tracked copy is gone from its path, so this is that file, moved.
        let name = abs.file_name().map(|n| n.to_string_lossy().into_owned());
        let moved = twins
            .iter()
            .filter(|a| !a.relative_path.is_empty())
            .max_by_key(|a| Path::new(&a.relative_path).file_name().map(|n| n.to_string_lossy().into_owned()) == name);
        if let Some(asset) = moved {
            return adopt_moved(pool, library, asset, abs, sweep).await;
        }
    }
    if pass == Pass::MovesOnly {
        return Ok(false);
    }

    let target = match service::paths::resolve_for_ingest(pool, library, abs, mode).await? {
        Some(t) => t,
        None => return Ok(false),
    };

    match kind {
        AssetKind::Gcode => {
            service::files::attach_existing_gcode(pool, library, target.object_id, abs).await?;
        }
        AssetKind::Stl | AssetKind::Obj | AssetKind::Step | AssetKind::ThreeMf => {
            service::files::attach_existing_model(pool, library, target.object_id, abs, kind).await?;
        }
        AssetKind::Scad => {
            service::files::attach_existing_scad(pool, library, target.object_id, abs).await?;
        }
        _ => {
            service::files::attach_existing_attachment(
                pool,
                library,
                target.object_id,
                abs,
                kind,
                role,
            )
            .await?;
        }
    }
    eprintln!("[watcher] ingested {} ({:?})", target.rel_path, kind);
    Ok(true)
}

async fn on_modify(pool: &SqlitePool, library: &Library, abs: &Path) -> ServiceResult<bool> {
    if !abs.is_file() {
        return Ok(false);
    }
    if library.ignore_set().check(abs) {
        return Ok(false);
    }

    let rel = match abs.strip_prefix(library.root()) {
        Ok(r) => r.to_string_lossy().into_owned(),
        Err(_) => return Ok(false),
    };
    let asset = match repository::assets::find_by_relative_path(pool, &rel).await? {
        Some(a) => a,
        None => return on_create(pool, library, abs).await,
    };

    let bytes = std::fs::metadata(abs)?.len() as i64;
    let sha = service::files::sha256_file(abs).ok();
    repository::assets::update_path_and_size(
        pool,
        asset.id,
        &rel,
        &asset.original_filename,
        bytes,
        sha.as_deref(),
    )
    .await?;

    if matches!(asset.kind, AssetKind::Gcode) {
        let parsed = parsers::gcode::parse_path(abs).unwrap_or_default();
        let metadata = GcodeMetadata {
            asset_id: asset.id,
            slicer_name: parsed.slicer_name,
            slicer_version: parsed.slicer_version,
            profile_name: parsed.profile_name,
            layer_height_mm: parsed.layer_height_mm,
            nozzle_temp_c: parsed.nozzle_temp_c,
            bed_temp_c: parsed.bed_temp_c,
            estimated_time_seconds: parsed.estimated_time_seconds,
            filament_length_mm: parsed.filament_length_mm,
            filament_weight_g: parsed.filament_weight_g,
            filament_type: parsed.filament_type,
            parsed_at: Some(crate::db::now_ts()),
            export_to_usb: true,
        };
        repository::gcode_metadata::upsert(pool, &metadata).await?;
    }
    eprintln!("[watcher] modified {}", rel);
    Ok(true)
}

pub async fn on_rename(
    pool: &SqlitePool,
    library: &Library,
    from: &Path,
    to: &Path,
) -> ServiceResult<bool> {
    let rel_from = match from.strip_prefix(library.root()) {
        Ok(r) => r.to_string_lossy().into_owned(),
        Err(_) => return Ok(false),
    };
    let rel_to = match to.strip_prefix(library.root()) {
        Ok(r) => r.to_string_lossy().into_owned(),
        Err(_) => return Ok(false),
    };

    if to.is_dir() {
        return on_dir_rename(pool, library, from, to, &rel_from).await;
    }

    let asset = match repository::assets::find_by_relative_path(pool, &rel_from).await? {
        Some(a) => a,
        None => return on_create(pool, library, to).await,
    };

    if move_tracked_file(pool, library, &asset, to, IngestMode::AutoCreateMarked).await?.is_none() {
        eprintln!(
            "[watcher] rename target unresolvable, deleting tracked asset: {}",
            rel_to
        );
        service::files::purge_asset_rows(pool, asset.id).await?;
        return Ok(true);
    }

    if let Some(parent) = from.parent() {
        library::prune_empty_ancestors(parent, library.root());
    }

    eprintln!("[watcher] renamed {} → {}", rel_from, rel_to);
    Ok(true)
}

/// A directory was renamed or moved inside the library. inotify reports that as one event
/// for the directory and none for the files below it.
async fn on_dir_rename(
    pool: &SqlitePool,
    library: &Library,
    from: &Path,
    to: &Path,
    rel_from: &str,
) -> ServiceResult<bool> {
    if let (Some(old), Some(new)) = (
        service::paths::rel_segments(library, from),
        service::paths::rel_segments(library, to),
    ) {
        if relocate::move_dir_row(pool, &old, &new).await? {
            return Ok(true);
        }
    }

    // Not a row of its own (a subdirectory of an object, or it landed inside a known
    // object): follow the files one by one.
    let mut files = Vec::new();
    collect_files(to, &[], &mut files);
    let mut sweep = Sweep::default();
    let mut changed = false;
    for f in files {
        let Ok(suffix) = f.strip_prefix(to) else { continue };
        let old_rel = Path::new(rel_from).join(suffix).to_string_lossy().into_owned();
        match repository::assets::find_by_relative_path(pool, &old_rel).await? {
            Some(asset) => {
                changed |= move_tracked_file(pool, library, &asset, &f, IngestMode::AutoCreateMirror)
                    .await?
                    .is_some();
            }
            None => {
                changed |=
                    ingest_new_file(pool, library, &f, IngestMode::AutoCreateMarked, &mut sweep, Pass::All).await?;
            }
        }
    }
    Ok(changed)
}

/// A tracked file whose path is gone was found at `abs`. Prefer carrying its whole object or
/// folder along (a moved directory); otherwise re-point just this asset.
async fn adopt_moved(
    pool: &SqlitePool,
    library: &Library,
    asset: &Asset,
    abs: &Path,
    sweep: &mut Sweep,
) -> ServiceResult<bool> {
    let Some(new_segs) = service::paths::rel_segments(library, abs) else {
        return Ok(false);
    };
    let owner = repository::objects::object_id_for_asset(pool, asset.id).await?;
    if let Some(object) = owner {
        if relocate::follow_moved_dir(pool, library, object, &asset.relative_path, &new_segs).await? {
            return Ok(true);
        }
    }
    match move_tracked_file(pool, library, asset, abs, IngestMode::AutoCreateMirror).await? {
        Some(new_owner) => {
            sweep.note(owner, Some(new_owner));
            eprintln!(
                "[watcher] relocated {} → {}",
                asset.relative_path,
                service::paths::segments_to_rel(&new_segs)
            );
            Ok(true)
        }
        None => Ok(false),
    }
}

/// Re-point a tracked asset at `to`, moving it to the object that owns that path.
/// Returns that object, or `None` when the path has no owner under `mode`.
async fn move_tracked_file(
    pool: &SqlitePool,
    library: &Library,
    asset: &Asset,
    to: &Path,
    mode: IngestMode,
) -> ServiceResult<Option<ObjectId>> {
    let Some(target) = service::paths::resolve_for_ingest(pool, library, to, mode).await? else {
        return Ok(None);
    };

    let bytes = std::fs::metadata(to).map(|m| m.len() as i64).ok();
    let sha = service::files::sha256_file(to).ok();
    let prior_size = asset.size_bytes.unwrap_or(0);
    repository::assets::update_path_and_size(
        pool,
        asset.id,
        &target.rel_path,
        &target.file_name,
        bytes.unwrap_or(prior_size),
        sha.as_deref(),
    )
    .await?;

    let old_object_id: Option<i64> = sqlx::query(
        "SELECT object_id FROM object_assets WHERE asset_id = ? LIMIT 1",
    )
    .bind(asset.id.0)
    .fetch_optional(pool)
    .await?
    .map(|r| r.get::<i64, _>("object_id"));

    if old_object_id != Some(target.object_id.0) {
        repository::assets::move_to_object(pool, asset.id, target.object_id.0).await?;
        repository::objects::touch(pool, target.object_id).await?;
        if let Some(oid) = old_object_id {
            repository::objects::touch(pool, ObjectId(oid)).await?;
        }
    } else {
        repository::objects::touch(pool, target.object_id).await?;
    }
    Ok(Some(target.object_id))
}

async fn on_delete(pool: &SqlitePool, library: &Library, abs: &Path) -> ServiceResult<bool> {
    let rel = match abs.strip_prefix(library.root()) {
        Ok(r) => r.to_string_lossy().into_owned(),
        Err(_) => return Ok(false),
    };
    let asset = match repository::assets::find_by_relative_path(pool, &rel).await? {
        Some(a) => a,
        None => return Ok(false),
    };

    let object_id: Option<i64> = sqlx::query(
        "SELECT object_id FROM object_assets WHERE asset_id = ? LIMIT 1",
    )
    .bind(asset.id.0)
    .fetch_optional(pool)
    .await?
    .map(|r| r.get::<i64, _>("object_id"));

    service::files::purge_asset_rows(pool, asset.id).await?;
    if let Some(oid) = object_id {
        repository::objects::touch(pool, ObjectId(oid)).await?;
    }
    if let Some(parent) = abs.parent() {
        library::prune_empty_ancestors(parent, library.root());
    }
    eprintln!("[watcher] deleted {}", rel);
    Ok(true)
}

fn classify(abs: &Path) -> Option<(AssetKind, ObjectAssetRole)> {
    let ext = abs
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    match ext.as_deref() {
        Some("gcode") | Some("bgcode") | Some("gco") | Some("g") => {
            Some((AssetKind::Gcode, ObjectAssetRole::Gcode))
        }
        Some("stl") => Some((AssetKind::Stl, ObjectAssetRole::StlPart)),
        Some("obj") => Some((AssetKind::Obj, ObjectAssetRole::StlPart)),
        Some("step") | Some("stp") => Some((AssetKind::Step, ObjectAssetRole::StlPart)),
        // 3MF lands in Models (like the picker) so its geometry/metadata is derived.
        Some("3mf") => Some((AssetKind::ThreeMf, ObjectAssetRole::StlPart)),
        Some("scad") => Some((AssetKind::Scad, ObjectAssetRole::Scad)),
        // A `.py` is only auto-ingested when it sniffs as a CadQuery script;
        // unrelated Python is ignored by the watcher.
        Some("py") if crate::service::files::is_cadquery_py(abs) => {
            Some((AssetKind::CadQuery, ObjectAssetRole::Scad))
        }
        Some("md") | Some("markdown") => Some((AssetKind::Markdown, ObjectAssetRole::Document)),
        Some("txt") => Some((AssetKind::Text, ObjectAssetRole::Document)),
        Some("iges") | Some("igs") | Some("f3d") | Some("sldprt") => {
            Some((AssetKind::Cad, ObjectAssetRole::Attachment))
        }
        Some("png") | Some("jpg") | Some("jpeg") | Some("webp") | Some("gif") | Some("bmp") => {
            Some((AssetKind::Image, ObjectAssetRole::Attachment))
        }
        _ => None,
    }
}

