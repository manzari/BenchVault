//! OrcaSlicer integration: locating the binary, opening model files in the GUI,
//! and building a fresh project (`.3mf`) from an object's mesh parts.
//!
//! The binary location is user-configurable (settings key `tools.orca_path`).
//! When unset we best-effort auto-detect a local install so the feature works
//! out of the box. The configured value may be either a path to an executable
//! (e.g. an AppImage) or a command line (e.g. `flatpak run io.github.softfever.OrcaSlicer`).
//!
//! Opening the GUI is fire-and-forget — we never block the UI on the slicer.
//! The one place we *do* wait is the headless project build, which is bounded by
//! a timeout and run on a blocking thread.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use sqlx::{Row, SqlitePool};

use crate::domain::{AssetId, ObjectId};
use crate::library::{self, Library};
use crate::parsers::orca_cache::{self, CachedPreset, VendorCache};
use crate::repository;

use super::objects as svc_objects;
use super::{ServiceError, ServiceResult};

const ORCA_PATH_KEY: &str = "tools.orca_path";
const ORCA_MACHINE_KEY: &str = "tools.orca_machine";
const ORCA_FILAMENT_KEY: &str = "tools.orca_filament";

/// Mesh formats Orca can import as plate objects when building a project.
const MESH_EXTENSIONS: [&str; 2] = [".stl", ".obj"];

/// How long to wait for the headless `--export-3mf` build before giving up and
/// falling back to opening the raw mesh files in the GUI.
const BUILD_TIMEOUT: Duration = Duration::from_secs(180);

/// A selectable OrcaSlicer preset discovered on disk. `path` identifies it: a
/// preset JSON, or `<Vendor>.opc#<name>` for one inside an Orca 2.5+ vendor
/// cache. `name`/`vendor` are for display.
#[derive(Debug, Clone, serde::Serialize, specta::Type)]
pub struct OrcaPreset {
    pub name: String,
    pub vendor: String,
    pub path: String,
}

/// Presets available to choose as defaults, grouped by kind.
#[derive(Debug, Clone, serde::Serialize, specta::Type)]
pub struct OrcaPresets {
    pub machines: Vec<OrcaPreset>,
    pub filaments: Vec<OrcaPreset>,
}

/// The configured default printer/filament presets (if any), as `OrcaPreset::path` ids.
#[derive(Debug, Clone, serde::Serialize, specta::Type)]
pub struct OrcaDefaults {
    pub machine_path: Option<String>,
    pub filament_path: Option<String>,
}

/// Outcome of [`new_project`], surfaced to the frontend so it can tailor the
/// toast (a clean build vs. a degraded fallback). Serializes to a snake_case
/// string on the wire.
#[derive(Debug, Clone, serde::Serialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum NewProjectOutcome {
    /// A `<name>.3mf` already existed in the object dir; opened it as-is.
    OpenedExisting,
    /// Built a fresh `<name>.3mf` headlessly and opened it.
    BuiltAndOpened,
    /// Headless build failed/timed out; loaded the raw mesh files into a new GUI
    /// project instead (the user must Save Project themselves).
    FellBackToStls,
}

// --- configuration ---------------------------------------------------------

/// The path/command shown in Settings: the stored value if set, otherwise the
/// auto-detected install (so the field is pre-filled and the feature works
/// before the user touches anything).
pub async fn get_configured_path(pool: &SqlitePool) -> ServiceResult<Option<String>> {
    if let Some(v) = repository::settings::get(pool, ORCA_PATH_KEY).await? {
        if !v.trim().is_empty() {
            return Ok(Some(v));
        }
    }
    Ok(detect_orca().map(|p| p.to_string_lossy().into_owned()))
}

pub async fn set_configured_path(pool: &SqlitePool, value: Option<&str>) -> ServiceResult<()> {
    put_or_delete(pool, ORCA_PATH_KEY, value).await
}

// --- default printer / filament presets ------------------------------------

/// The configured default printer/filament presets.
pub async fn get_defaults(pool: &SqlitePool) -> ServiceResult<OrcaDefaults> {
    let machine = nonempty(repository::settings::get(pool, ORCA_MACHINE_KEY).await?);
    let filament = nonempty(repository::settings::get(pool, ORCA_FILAMENT_KEY).await?);
    Ok(OrcaDefaults {
        machine_path: machine.map(|id| follow_into_cache(id, PresetKind::Machine)),
        filament_path: filament.map(|id| follow_into_cache(id, PresetKind::Filament)),
    })
}

pub async fn set_defaults(
    pool: &SqlitePool,
    machine_path: Option<&str>,
    filament_path: Option<&str>,
) -> ServiceResult<()> {
    put_or_delete(pool, ORCA_MACHINE_KEY, machine_path).await?;
    put_or_delete(pool, ORCA_FILAMENT_KEY, filament_path).await?;
    Ok(())
}

/// Discover the printer (machine) and filament presets OrcaSlicer ships/stores
/// on disk, so the frontend can offer them as dropdowns. Both system (bundled
/// vendor) and user presets are included.
pub fn list_presets() -> OrcaPresets {
    let mut machines = Vec::new();
    let mut filaments = Vec::new();
    if let Some(cfg) = orca_config_dir() {
        for base in ["system", "user"] {
            collect_presets(&cfg.join(base), "machine", &mut machines);
            collect_presets(&cfg.join(base), "filament", &mut filaments);
        }
        collect_cached_presets(&cfg.join("system"), &mut machines, &mut filaments);
    }
    finalize_presets(&mut machines);
    finalize_presets(&mut filaments);
    OrcaPresets { machines, filaments }
}

/// Locate OrcaSlicer's config root (`…/OrcaSlicer`), checking the XDG location,
/// the default `~/.config`, and the Flatpak sandbox paths.
fn orca_config_dir() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        candidates.push(PathBuf::from(xdg).join("OrcaSlicer"));
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        candidates.push(home.join(".config/OrcaSlicer"));
        for app in ["com.orcaslicer.OrcaSlicer", "io.github.softfever.OrcaSlicer"] {
            candidates.push(home.join(".var/app").join(app).join("config/OrcaSlicer"));
        }
    }
    candidates.into_iter().find(|p| p.is_dir())
}

#[derive(Debug, Clone, Copy)]
enum PresetKind {
    Machine,
    Filament,
    Process,
}

impl PresetKind {
    /// Orca's word for the kind: its preset directory and JSON `type`.
    fn label(self) -> &'static str {
        match self {
            Self::Machine => "machine",
            Self::Filament => "filament",
            Self::Process => "process",
        }
    }

    fn of(self, cache: &VendorCache) -> &[CachedPreset] {
        match self {
            Self::Machine => &cache.machines,
            Self::Filament => &cache.filaments,
            Self::Process => &cache.processes,
        }
    }
}

/// A preset inside a vendor cache is identified as `<…/Vendor.opc>#<name>`.
const CACHE_REF_MARK: &str = ".opc#";

fn cache_ref(cache: &Path, name: &str) -> String {
    format!("{}#{name}", cache.to_string_lossy())
}

fn split_cache_ref(id: &str) -> Option<(&Path, &str)> {
    let hash = id.find(CACHE_REF_MARK)? + CACHE_REF_MARK.len() - 1;
    Some((Path::new(&id[..hash]), &id[hash + 1..]))
}

fn has_cached_preset(cache: &Path, kind: PresetKind, name: &str) -> bool {
    orca_cache::parse_path(cache)
        .is_ok_and(|c| kind.of(&c).iter().any(|p| p.instantiable && p.name == name))
}

/// Orca 2.5+ installs each vendor's system presets as one `<Vendor>.opc` cache.
fn collect_cached_presets(
    system: &Path,
    machines: &mut Vec<OrcaPreset>,
    filaments: &mut Vec<OrcaPreset>,
) {
    let Ok(entries) = std::fs::read_dir(system) else { return };
    for path in entries.flatten().map(|e| e.path()) {
        if path.extension().and_then(|e| e.to_str()) != Some("opc") {
            continue;
        }
        // A vendor that still has its JSON tree is listed from there.
        if path.with_extension("json").is_file() {
            continue;
        }
        let cache = match orca_cache::parse_path(&path) {
            Ok(cache) => cache,
            Err(e) => {
                eprintln!("[orca] skipping preset cache {}: {e}", path.display());
                continue;
            }
        };
        let kinds = [(PresetKind::Machine, &mut *machines), (PresetKind::Filament, &mut *filaments)];
        for (kind, out) in kinds {
            for preset in kind.of(&cache).iter().filter(|p| p.instantiable) {
                out.push(OrcaPreset {
                    name: preset.name.clone(),
                    vendor: cache.vendor.clone(),
                    path: cache_ref(&path, &preset.name),
                });
            }
        }
    }
}

/// A saved `system/<Vendor>/<kind>/<name>.json` that an Orca upgrade folded into
/// `system/<Vendor>.opc` keeps selecting the same preset.
fn follow_into_cache(id: String, kind: PresetKind) -> String {
    let path = Path::new(&id);
    if split_cache_ref(&id).is_some() || path.exists() {
        return id;
    }
    let moved = (|| {
        let name = path.file_stem()?.to_str()?;
        let vendor_dir = path.parent()?.parent()?;
        let mut cache_name = vendor_dir.file_name()?.to_os_string();
        cache_name.push(".opc");
        let cache = vendor_dir.with_file_name(cache_name);
        has_cached_preset(&cache, kind, name).then(|| cache_ref(&cache, name))
    })();
    moved.unwrap_or(id)
}

/// Presets live at `<root>/<vendor-or-user>/<kind>/<name>.json`.
fn collect_presets(root: &Path, kind: &str, out: &mut Vec<OrcaPreset>) {
    let Ok(vendors) = std::fs::read_dir(root) else { return };
    for vendor in vendors.flatten() {
        if !vendor.path().is_dir() {
            continue;
        }
        let vendor_name = vendor.file_name().to_string_lossy().into_owned();
        let Ok(files) = std::fs::read_dir(vendor.path().join(kind)) else { continue };
        for f in files.flatten() {
            let p = f.path();
            if p.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let name = p
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            out.push(OrcaPreset {
                name,
                vendor: vendor_name.clone(),
                path: p.to_string_lossy().into_owned(),
            });
        }
    }
}

fn finalize_presets(v: &mut Vec<OrcaPreset>) {
    v.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    v.dedup_by(|a, b| a.path == b.path);
}

fn nonempty(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

async fn put_or_delete(pool: &SqlitePool, key: &str, value: Option<&str>) -> ServiceResult<()> {
    match value.map(str::trim).filter(|s| !s.is_empty()) {
        Some(v) => repository::settings::put(pool, key, v).await?,
        None => repository::settings::delete(pool, key).await?,
    }
    Ok(())
}

/// Resolve the launch spec (stored value or auto-detected), erroring if neither
/// is available so the frontend can prompt the user to configure it.
async fn resolve_spec(pool: &SqlitePool) -> ServiceResult<String> {
    if let Some(v) = repository::settings::get(pool, ORCA_PATH_KEY).await? {
        if !v.trim().is_empty() {
            return Ok(v.trim().to_string());
        }
    }
    detect_orca()
        .map(|p| p.to_string_lossy().into_owned())
        .ok_or_else(|| {
            ServiceError::Validation(
                "OrcaSlicer was not found. Set its path in Settings.".into(),
            )
        })
}

/// Best-effort discovery of a local OrcaSlicer: PATH names first, then
/// `*orca*.AppImage` files in the usual install dirs. Directories are tried in
/// priority order (a deliberate install under `~/Applications` beats a leftover
/// download), and within the first dir that has a match the newest wins. We
/// don't filter by the execute bit here — AppImages are often downloaded
/// without it, and the launcher chmods them just-in-time.
pub fn detect_orca() -> Option<PathBuf> {
    for name in ["orca-slicer", "OrcaSlicer", "orcaslicer", "orca_slicer"] {
        if let Some(p) = which(name) {
            return Some(p);
        }
    }

    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    for sub in ["Applications", "Apps", ".local/bin", "bin", "Downloads", "Desktop"] {
        let dir = home.join(sub);
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        let mut matches: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_lowercase();
            if name.contains("orca") && name.ends_with(".appimage") {
                let mtime = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::UNIX_EPOCH);
                matches.push((mtime, entry.path()));
            }
        }
        matches.sort_by(|a, b| b.0.cmp(&a.0));
        if let Some((_, p)) = matches.into_iter().next() {
            return Some(p);
        }
    }
    None
}

/// Minimal `which`: scan `$PATH` for an executable file named `name`.
fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|p| p.is_file())
}

// --- launching -------------------------------------------------------------

/// Open one or more model files in the OrcaSlicer GUI. Fire-and-forget.
pub async fn open_asset(
    pool: &SqlitePool,
    library: &Library,
    asset_id: AssetId,
) -> ServiceResult<()> {
    let asset = repository::assets::get(pool, asset_id).await?;
    let abs = library.absolute(Path::new(&asset.relative_path));
    if !abs.exists() {
        return Err(ServiceError::NotFound(format!(
            "file is missing on disk: {}",
            asset.original_filename
        )));
    }
    let spec = resolve_spec(pool).await?;
    spawn_open(&spec, &[abs])?;
    Ok(())
}

/// Build (or reopen) `<object-name>.3mf` in the object's library dir from all of
/// its mesh parts (`.stl`/`.obj`), then open it in the GUI. See
/// [`NewProjectOutcome`].
pub async fn new_project(
    pool: &SqlitePool,
    library: &Library,
    object_id: ObjectId,
) -> ServiceResult<NewProjectOutcome> {
    let spec = resolve_spec(pool).await?;
    let object = repository::objects::get_basic(pool, object_id).await?;
    let dir = svc_objects::ensure_dir(pool, library, object_id).await?;

    let meshes = mesh_part_paths(pool, library, object_id).await?;
    if meshes.is_empty() {
        return Err(ServiceError::Validation(
            "This object has no STL or OBJ parts to load into Orca.".into(),
        ));
    }

    let target = dir.join(format!("{}.3mf", library::sanitize_segment(&object.name)));

    // Don't clobber an existing project the user may have edited — just reopen.
    if target.exists() {
        spawn_open(&spec, &[target])?;
        return Ok(NewProjectOutcome::OpenedExisting);
    }

    let defaults = get_defaults(pool).await?;

    // Headless build runs Orca to completion, so push it off the async runtime.
    let built = {
        let spec = spec.clone();
        let meshes = meshes.clone();
        let target = target.clone();
        let scratch = library.orca_scratch_dir().to_path_buf();
        tokio::task::spawn_blocking(move || {
            build_project(&spec, &meshes, &target, &defaults, &scratch)
        })
        .await
        .unwrap_or(false)
    };

    if built && target.exists() {
        // The new file lands inside the watched library; the watcher will pick
        // it up and attach it to the object as an asset.
        spawn_open(&spec, &[target])?;
        Ok(NewProjectOutcome::BuiltAndOpened)
    } else {
        spawn_open(&spec, &meshes)?;
        Ok(NewProjectOutcome::FellBackToStls)
    }
}

/// Absolute paths of an object's mesh parts (`.stl`/`.obj`) that still exist on
/// disk, in the order they're shown in the UI.
async fn mesh_part_paths(
    pool: &SqlitePool,
    library: &Library,
    object_id: ObjectId,
) -> ServiceResult<Vec<PathBuf>> {
    let rows = sqlx::query(
        "SELECT a.relative_path
           FROM object_assets oa
           JOIN assets a ON a.id = oa.asset_id
          WHERE oa.object_id = ? AND oa.role = 'stl_part' AND a.deleted_at IS NULL
          ORDER BY oa.sort_order, a.id",
    )
    .bind(object_id.0)
    .fetch_all(pool)
    .await?;

    let mut out = Vec::new();
    for r in rows {
        let rel: String = r.get("relative_path");
        let lower = rel.to_lowercase();
        if !MESH_EXTENSIONS.iter().any(|ext| lower.ends_with(ext)) {
            continue;
        }
        let abs = library.absolute(Path::new(&rel));
        if abs.exists() {
            out.push(abs);
        }
    }
    Ok(out)
}

/// Run Orca headlessly to load every mesh as a separate object, arrange them on
/// the plate, apply the default printer/filament presets, and write the project
/// to `target`. Returns whether it succeeded.
fn build_project(
    spec: &str,
    meshes: &[PathBuf],
    target: &Path,
    defaults: &OrcaDefaults,
    scratch: &Path,
) -> bool {
    let mut cmd = build_command(spec);

    // `--load-settings` wants machine + process. Orca rejects a machine without
    // a compatible process ("process not compatible with printer"), so we only
    // pass the printer if we can also resolve one of its processes; otherwise we
    // skip it and let Orca fall back to its built-in default.
    let settings = defaults
        .machine_path
        .as_deref()
        .and_then(|id| PresetSource::locate(id, PresetKind::Machine))
        .and_then(|machine| {
            let process = find_process_for_machine(&machine)?;
            Some((machine, process))
        });
    let filament = defaults
        .filament_path
        .as_deref()
        .and_then(|id| PresetSource::locate(id, PresetKind::Filament));

    let staged = stage_presets(scratch, settings, filament).unwrap_or_else(|e| {
        eprintln!("[orca] building without default presets: {e}");
        StagedPresets::default()
    });
    if let Some(dir) = &staged.datadir {
        cmd.arg("--datadir").arg(dir.path());
    }
    if let Some((machine, process)) = &staged.settings {
        cmd.arg("--load-settings").arg(format!(
            "{};{}",
            machine.to_string_lossy(),
            process.to_string_lossy()
        ));
    }
    if let Some(f) = &staged.filament {
        cmd.arg("--load-filaments").arg(f);
    }

    for m in meshes {
        cmd.arg(m);
    }
    cmd.arg("--arrange").arg("1");
    cmd.arg("--export-3mf").arg(target);
    cmd.stdout(Stdio::null()).stderr(Stdio::null());
    run_bounded(cmd, BUILD_TIMEOUT)
}

/// Where a selected preset lives.
#[derive(Debug, Clone, PartialEq)]
enum PresetSource {
    /// A preset JSON: a user preset, or a system preset of Orca before 2.5.
    File(PathBuf),
    /// A system preset inside a vendor cache (Orca 2.5+).
    Cached { cache: PathBuf, name: String },
}

impl PresetSource {
    /// `None` when the saved selection is no longer on disk.
    fn locate(id: &str, kind: PresetKind) -> Option<Self> {
        match split_cache_ref(id) {
            Some((cache, name)) => has_cached_preset(cache, kind, name)
                .then(|| Self::Cached { cache: cache.to_path_buf(), name: name.to_string() }),
            None => Path::new(id).exists().then(|| Self::File(PathBuf::from(id))),
        }
    }
}

/// Preset files ready for one CLI run.
#[derive(Default)]
struct StagedPresets {
    /// Throwaway Orca data dir holding staged presets; must outlive the run.
    datadir: Option<tempfile::TempDir>,
    settings: Option<(PathBuf, PathBuf)>,
    filament: Option<PathBuf>,
}

/// The CLI only takes preset files from its data dir, and a cached preset has
/// none: stage a private data dir with a stub user preset inheriting each one.
fn stage_presets(
    scratch: &Path,
    settings: Option<(PresetSource, PresetSource)>,
    filament: Option<PresetSource>,
) -> std::io::Result<StagedPresets> {
    let (machine, process) = settings.unzip();
    let config_root = [&machine, &process, &filament].into_iter().flatten().find_map(|pick| {
        match pick {
            PresetSource::Cached { cache, .. } => cache.parent()?.parent().map(Path::to_path_buf),
            PresetSource::File(_) => None,
        }
    });
    let datadir = match &config_root {
        Some(root) => {
            std::fs::create_dir_all(scratch)?;
            let dir = tempfile::Builder::new().prefix("datadir-").tempdir_in(scratch)?;
            mirror_dir(&root.join("system"), &dir.path().join("system"))?;
            Some(dir)
        }
        None => None,
    };
    let real_user = config_root.map(|root| root.join("user"));
    let dirs = datadir.as_ref().map(|d| d.path()).zip(real_user.as_deref());

    let machine = stage_preset(PresetKind::Machine, machine, dirs)?;
    let process = stage_preset(PresetKind::Process, process, dirs)?;
    let filament = stage_preset(PresetKind::Filament, filament, dirs)?;
    Ok(StagedPresets { settings: machine.zip(process), filament, datadir })
}

/// `dirs` is the staged data dir and Orca's real `user` dir, when staging.
fn stage_preset(
    kind: PresetKind,
    pick: Option<PresetSource>,
    dirs: Option<(&Path, &Path)>,
) -> std::io::Result<Option<PathBuf>> {
    let (pick, (datadir, real_user)) = match (pick, dirs) {
        (Some(pick), Some(dirs)) => (pick, dirs),
        (Some(PresetSource::File(path)), None) => return Ok(Some(path)),
        _ => return Ok(None),
    };
    let kind_dir = datadir.join("user/default").join(kind.label());
    match pick {
        PresetSource::Cached { name, .. } => {
            std::fs::create_dir_all(&kind_dir)?;
            let stub = serde_json::json!({
                "type": kind.label(),
                "name": name,
                "from": "User",
                "inherits": name,
                "version": "2.5.0.0",
            });
            let file = kind_dir.join(format!("benchvault-{}.json", kind.label()));
            std::fs::write(&file, stub.to_string())?;
            Ok(Some(file))
        }
        // A user preset is matched inside the data dir, next to its siblings.
        PresetSource::File(path) if path.starts_with(real_user) => {
            let (Some(folder), Some(file_name)) = (path.parent(), path.file_name()) else {
                return Ok(Some(path));
            };
            mirror_dir(folder, &kind_dir)?;
            Ok(Some(kind_dir.join(file_name)))
        }
        PresetSource::File(path) => Ok(Some(path)),
    }
}

/// Recreate `src` as `dst`, linking its entries rather than copying them.
fn mirror_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)?.flatten() {
        link_entry(&entry.path(), &dst.join(entry.file_name()))?;
    }
    Ok(())
}

#[cfg(unix)]
fn link_entry(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(src, dst)
}

#[cfg(not(unix))]
fn link_entry(src: &Path, dst: &Path) -> std::io::Result<()> {
    if src.is_file() {
        std::fs::copy(src, dst)?;
    }
    Ok(())
}

/// Find a process (print-settings) preset compatible with `machine`, preferring
/// a standard 0.20mm profile.
fn find_process_for_machine(machine: &PresetSource) -> Option<PresetSource> {
    match machine {
        PresetSource::File(path) => find_process_file(path).map(PresetSource::File),
        PresetSource::Cached { cache, name } => {
            let process = cached_process_for(&orca_cache::parse_path(cache).ok()?, name)?;
            Some(PresetSource::Cached { cache: cache.clone(), name: process })
        }
    }
}

/// System presets name their processes `<quality> @<machine>`, and live in the
/// machine's sibling `process/` dir.
fn find_process_file(machine: &Path) -> Option<PathBuf> {
    let machine_name = machine.file_stem()?.to_string_lossy().into_owned();
    let process_dir = machine.parent()?.parent()?.join("process");

    std::fs::read_dir(&process_dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
        .filter(|p| {
            p.file_stem()
                .map(|s| s.to_string_lossy().contains(&machine_name))
                .unwrap_or(false)
        })
        .min_by_key(|p| process_rank(&p.file_stem().unwrap_or_default().to_string_lossy()))
}

/// The printer's own default process (set on it or inherited), else the best
/// process named after it.
fn cached_process_for(cache: &VendorCache, machine: &str) -> Option<String> {
    let usable = |name: &str| cache.processes.iter().any(|p| p.instantiable && p.name == name);

    let mut current = machine;
    // Bounded so an inheritance cycle in a damaged cache cannot hang.
    for _ in 0..32 {
        let Some(preset) = cache.machines.iter().find(|m| m.name == current) else { break };
        if let Some(default) = preset.default_process.as_deref() {
            if usable(default) {
                return Some(default.to_string());
            }
            break;
        }
        current = &preset.inherits;
    }

    cache
        .processes
        .iter()
        .filter(|p| p.instantiable && p.name.contains(machine))
        .map(|p| p.name.as_str())
        .min_by_key(|name| process_rank(name))
        .map(str::to_string)
}

/// Sort key that puts a standard 0.20mm profile first.
fn process_rank(name: &str) -> (u8, String) {
    let s = name.to_lowercase();
    let rank = match (s.contains("0.20"), s.contains("standard")) {
        (true, true) => 0,
        (false, true) => 1,
        (true, false) => 2,
        _ => 3,
    };
    (rank, s)
}

/// Launch the GUI on the given files without waiting for it to exit.
fn spawn_open(spec: &str, files: &[PathBuf]) -> ServiceResult<()> {
    let mut cmd = build_command(spec);
    for f in files {
        cmd.arg(f);
    }
    cmd.stdout(Stdio::null()).stderr(Stdio::null());
    cmd.spawn().map_err(ServiceError::Io)?;
    Ok(())
}

/// Turn a configured spec into a `Command`. If the whole string is an existing
/// path, it's the program (handles AppImage paths with spaces). Otherwise it's
/// treated as a `program arg arg…` command line (handles `flatpak run …`).
fn build_command(spec: &str) -> Command {
    let spec = spec.trim();
    if Path::new(spec).exists() {
        ensure_executable(Path::new(spec));
        let mut cmd = Command::new(spec);
        // AppImages mount themselves via FUSE, which is broken or absent on many
        // systems ("Cannot mount AppImage, please check your FUSE setup"). The
        // self-extracting fallback sidesteps FUSE entirely; it's slightly slower
        // to start but always works. Must be the first argument so the AppImage
        // runtime — not OrcaSlicer — consumes it.
        if spec.to_ascii_lowercase().ends_with(".appimage") {
            cmd.arg("--appimage-extract-and-run");
        }
        return cmd;
    }
    let mut parts = spec.split_whitespace();
    let prog = parts.next().unwrap_or(spec);
    let mut cmd = Command::new(prog);
    for arg in parts {
        cmd.arg(arg);
    }
    cmd
}

/// AppImages are routinely downloaded without the execute bit, which makes
/// `spawn()` fail with `EACCES`. When the configured/detected spec is a real
/// file we own, add the execute bit just-in-time. Best-effort: if we can't
/// (e.g. not the owner), the spawn error surfaces to the user as before.
#[cfg(unix)]
fn ensure_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = std::fs::metadata(path) {
        let mode = meta.permissions().mode();
        if mode & 0o111 == 0 {
            let mut perms = meta.permissions();
            perms.set_mode(mode | 0o755);
            let _ = std::fs::set_permissions(path, perms);
        }
    }
}

#[cfg(not(unix))]
fn ensure_executable(_path: &Path) {}

/// Spawn `cmd`, waiting up to `timeout` for it to finish; kill it if it runs
/// over. Returns whether it exited successfully within the budget.
fn run_bounded(mut cmd: Command, timeout: Duration) -> bool {
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(_) => return false,
    };
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {
                if start.elapsed() > timeout {
                    let _ = child.kill();
                    let _ = child.wait(); // reap so we don't leave a zombie
                    return false;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parsers::orca_cache::testing::{cache_bytes, preset, Preset};

    /// An Orca config root with one cached vendor and one user filament.
    fn config_root(default_process: Option<&str>) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        let system = root.path().join("system");
        std::fs::create_dir_all(&system).unwrap();
        let cache = cache_bytes(
            "Acme",
            &[preset("0.16mm Fine @Acme One"), preset("0.20mm Standard @Acme One")],
            &[preset("Acme PLA")],
            &[
                Preset { instantiation: "false", default_process, ..preset("fdm_common") },
                Preset { inherits: "fdm_common", ..preset("Acme One") },
            ],
        );
        std::fs::write(system.join("Acme.opc"), cache).unwrap();
        let filaments = root.path().join("user/default/filament");
        std::fs::create_dir_all(&filaments).unwrap();
        std::fs::write(filaments.join("My PLA.json"), "{}").unwrap();
        root
    }

    fn list(system: &Path) -> (Vec<OrcaPreset>, Vec<OrcaPreset>) {
        let (mut machines, mut filaments) = (Vec::new(), Vec::new());
        collect_cached_presets(system, &mut machines, &mut filaments);
        (machines, filaments)
    }

    #[test]
    fn lists_cached_presets_without_abstract_bases() {
        let root = config_root(None);
        let system = root.path().join("system");

        let (machines, filaments) = list(&system);
        assert_eq!(machines.len(), 1);
        assert_eq!((machines[0].name.as_str(), machines[0].vendor.as_str()), ("Acme One", "Acme"));
        assert_eq!(
            split_cache_ref(&machines[0].path),
            Some((system.join("Acme.opc").as_path(), "Acme One"))
        );
        assert_eq!(filaments.len(), 1);

        // Once the vendor's JSON tree is back, the cache is not listed twice.
        std::fs::write(system.join("Acme.json"), "{}").unwrap();
        assert!(list(&system).0.is_empty());
    }

    #[test]
    fn saved_json_selection_follows_into_cache() {
        let root = config_root(None);
        let cache = root.path().join("system/Acme.opc");
        let old = |name: &str| {
            let file = root.path().join("system/Acme/machine").join(format!("{name}.json"));
            file.to_string_lossy().into_owned()
        };

        let id = follow_into_cache(old("Acme One"), PresetKind::Machine);
        assert_eq!(id, cache_ref(&cache, "Acme One"));
        assert!(PresetSource::locate(&id, PresetKind::Machine).is_some());

        assert_eq!(follow_into_cache(old("Gone"), PresetKind::Machine), old("Gone"));
        assert_eq!(PresetSource::locate(&cache_ref(&cache, "Gone"), PresetKind::Machine), None);
        assert_eq!(PresetSource::locate(&old("Gone"), PresetKind::Machine), None);
    }

    #[test]
    fn picks_inherited_default_process_then_name_match() {
        let process = |default_process| {
            let root = config_root(default_process);
            let cache = orca_cache::parse_path(&root.path().join("system/Acme.opc")).unwrap();
            cached_process_for(&cache, "Acme One")
        };
        assert_eq!(process(Some("0.16mm Fine @Acme One")).as_deref(), Some("0.16mm Fine @Acme One"));
        assert_eq!(process(Some("missing")).as_deref(), Some("0.20mm Standard @Acme One"));
        assert_eq!(process(None).as_deref(), Some("0.20mm Standard @Acme One"));
    }

    #[test]
    fn stages_cached_presets_in_a_private_datadir() {
        let root = config_root(None);
        let scratch = tempfile::tempdir().unwrap();
        let cache = root.path().join("system/Acme.opc");
        let machine =
            PresetSource::locate(&cache_ref(&cache, "Acme One"), PresetKind::Machine).unwrap();
        let process = find_process_for_machine(&machine).unwrap();
        let filament = PresetSource::File(root.path().join("user/default/filament/My PLA.json"));

        let staged = stage_presets(scratch.path(), Some((machine, process)), Some(filament)).unwrap();
        let datadir = staged.datadir.as_ref().unwrap().path();
        assert!(datadir.join("system/Acme.opc").is_file());

        let (machine, process) = staged.settings.unwrap();
        let stub = |file: &Path| -> serde_json::Value {
            assert!(file.starts_with(datadir.join("user/default")));
            serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap()
        };
        let machine = stub(&machine);
        assert_eq!(machine["type"], "machine");
        assert_eq!(machine["from"], "User");
        assert_eq!(machine["inherits"], "Acme One");
        assert_eq!(stub(&process)["inherits"], "0.20mm Standard @Acme One");

        let filament = staged.filament.unwrap();
        assert_eq!(filament, datadir.join("user/default/filament/My PLA.json"));
        assert!(filament.is_file());

        // Orca's own config gained nothing.
        assert!(!root.path().join("user/default/machine").exists());
    }

    #[test]
    fn file_presets_are_passed_through_unstaged() {
        let file = PathBuf::from("/orca/user/default/filament/My PLA.json");
        let staged =
            stage_presets(Path::new("/unused"), None, Some(PresetSource::File(file.clone()))).unwrap();
        assert!(staged.datadir.is_none());
        assert_eq!(staged.filament, Some(file));
        assert_eq!(staged.settings, None);
    }
}
