//! AI-facing tool inputs and outputs. Domain structs are never serialized to MCP clients: these
//! omit storage paths, hashes, raw metadata, the private flag, deletion state and dir names.

use std::collections::HashMap;

use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};

use crate::domain::{
    Asset, AttachedAsset, EntityKind, GcodeMetadata, MeshMetadata, ObjectFull, ObjectSummary,
    SearchHit, Tag,
};
use crate::service::ai::{
    AddedFile, AssetText, FolderView, FolderWithCount, ImportSource, ObjectPage, TagWithCount,
    UrlImport,
};

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListObjectsArgs {
    /// Only objects directly inside this folder (not in its subfolders).
    pub folder_id: Option<i64>,
    /// Only objects at the library root, outside every folder. Cannot be combined with folder_id.
    #[serde(default)]
    pub root_only: bool,
    /// Only objects carrying this tag (tag name, case-insensitive).
    pub tag: Option<String>,
    /// Page size, 1 to 200. Default 50.
    pub limit: Option<i64>,
    /// Number of objects to skip. Default 0.
    pub offset: Option<i64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GetObjectArgs {
    /// Object id.
    pub id: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SearchKind {
    Object,
    Folder,
    Asset,
}

impl From<SearchKind> for EntityKind {
    fn from(k: SearchKind) -> Self {
        match k {
            SearchKind::Object => EntityKind::Object,
            SearchKind::Folder => EntityKind::Folder,
            SearchKind::Asset => EntityKind::Asset,
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchArgs {
    /// Words to look for. Every word must match; each matches as a prefix ("ben" finds "Benchy").
    pub query: String,
    /// Only return hits of these kinds. Default: all kinds.
    pub kinds: Option<Vec<SearchKind>>,
    /// Maximum number of hits, 1 to 100. Default 50.
    pub limit: Option<i64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadAssetTextArgs {
    /// Asset id (from get_object or search).
    pub asset_id: i64,
    /// Maximum bytes to return from the start of the file, up to 1048576. Default 65536.
    pub max_bytes: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AssetIdArgs {
    /// Asset id (from get_object, e.g. an object's cover_asset_id).
    pub asset_id: i64,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateFolderArgs {
    /// Folder to create it in. Omit for a new top-level folder.
    pub parent_id: Option<i64>,
    /// Folder name, 1 to 255 characters. Sibling folders may share a name.
    pub name: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RenameFolderArgs {
    /// Folder id.
    pub id: i64,
    /// New name, 1 to 255 characters.
    pub name: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MoveFolderArgs {
    /// Folder to move.
    pub id: i64,
    /// Folder to move it into. Use either this or to_top_level.
    pub parent_id: Option<i64>,
    /// Move it to the top level instead of into a folder.
    #[serde(default)]
    pub to_top_level: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateObjectArgs {
    /// Folder to create the object in. Omit to create it at the library root.
    pub folder_id: Option<i64>,
    /// Object name, 1 to 255 characters.
    pub name: String,
    /// Free-form notes (markdown), up to 256 KiB.
    pub notes: Option<String>,
    /// Where the design comes from, e.g. a web page.
    pub source_url: Option<String>,
    pub author: Option<String>,
    pub license: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateObjectArgs {
    /// Object id.
    pub id: i64,
    /// New name, 1 to 255 characters.
    pub name: Option<String>,
    /// Replaces all notes (markdown, up to 256 KiB). An empty string clears them.
    pub notes: Option<String>,
    /// Replaces the source URL. An empty string clears it.
    pub source_url: Option<String>,
    /// Replaces the author. An empty string clears it.
    pub author: Option<String>,
    /// Replaces the license. An empty string clears it.
    pub license: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MoveObjectArgs {
    /// Object to move.
    pub id: i64,
    /// Folder to move it into. Use either this or to_root.
    pub folder_id: Option<i64>,
    /// Move it to the library root instead of into a folder.
    #[serde(default)]
    pub to_root: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AddTagArgs {
    /// Object id.
    pub object_id: i64,
    /// Tag name, 1 to 64 characters. Matches a tag from list_tags case-insensitively.
    pub tag: String,
    /// Color for a newly created tag, e.g. "#ff8800" or "red".
    pub color: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RemoveTagArgs {
    /// Object id.
    pub object_id: i64,
    /// Name of a tag on the object, case-insensitive.
    pub tag: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WriteDocArgs {
    /// Id of a markdown or text asset (from get_object).
    pub asset_id: i64,
    /// The complete new content (UTF-8, up to 1 MiB). Replaces everything in the document.
    pub content: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AddFileArgs {
    /// Object to add the file to.
    pub object_id: i64,
    /// Absolute path of a file on the computer running BenchVault.
    pub path: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ImportUrlArgs {
    /// https URL of a Thingiverse thing, MyMiniFactory object, or GitHub, GitLab or Codeberg repository or folder.
    pub url: String,
    /// Folder to put the new object in. Omit to import at the library root.
    pub folder_id: Option<i64>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct FolderList {
    pub folders: Vec<FolderDto>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct FolderDto {
    pub id: i64,
    /// Null for top-level folders.
    pub parent_id: Option<i64>,
    pub name: String,
    /// Slash-separated names from the top-level folder down to this one.
    pub path: String,
    /// Objects directly inside this folder, not counting subfolders.
    pub object_count: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

impl From<Vec<FolderWithCount>> for FolderList {
    fn from(rows: Vec<FolderWithCount>) -> Self {
        let by_id: HashMap<i64, (Option<i64>, &str)> = rows
            .iter()
            .map(|r| (r.folder.id.0, (r.folder.parent_id.map(|p| p.0), r.folder.name.as_str())))
            .collect();
        let path_of = |id: i64| {
            let mut names = Vec::new();
            let mut cur = Some(id);
            while let Some((parent, name)) = cur.and_then(|c| by_id.get(&c)) {
                if names.len() > by_id.len() {
                    break;
                }
                names.push(*name);
                cur = *parent;
            }
            names.reverse();
            names.join("/")
        };
        let folders = rows
            .iter()
            .map(|r| FolderDto {
                id: r.folder.id.0,
                parent_id: r.folder.parent_id.map(|p| p.0),
                name: r.folder.name.clone(),
                path: path_of(r.folder.id.0),
                object_count: r.object_count,
                created_at: r.folder.created_at,
                updated_at: r.folder.updated_at,
            })
            .collect();
        FolderList { folders }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ObjectPageDto {
    pub items: Vec<ObjectSummaryDto>,
    /// Number of matching objects across all pages.
    pub total: i64,
    pub limit: i64,
    pub offset: i64,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ObjectSummaryDto {
    pub id: i64,
    /// Null when the object is at the library root.
    pub folder_id: Option<i64>,
    pub name: String,
    /// Image asset id of the cover picture, if any (see get_asset_image).
    pub cover_asset_id: Option<i64>,
    pub stl_count: i64,
    pub gcode_count: i64,
    pub updated_at: i64,
}

impl From<ObjectSummary> for ObjectSummaryDto {
    fn from(o: ObjectSummary) -> Self {
        Self {
            id: o.id.0,
            folder_id: o.folder_id.map(|f| f.0),
            name: o.name,
            cover_asset_id: o.cover_asset_id.map(|a| a.0),
            stl_count: o.stl_count,
            gcode_count: o.gcode_count,
            updated_at: o.updated_at,
        }
    }
}

impl From<ObjectPage> for ObjectPageDto {
    fn from(p: ObjectPage) -> Self {
        Self {
            items: p.items.into_iter().map(Into::into).collect(),
            total: p.total,
            limit: p.limit,
            offset: p.offset,
        }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ObjectDto {
    pub id: i64,
    /// Null when the object is at the library root.
    pub folder_id: Option<i64>,
    pub name: String,
    pub notes: Option<String>,
    pub source_url: Option<String>,
    pub author: Option<String>,
    pub license: Option<String>,
    pub cover_asset_id: Option<i64>,
    /// The object's main .3mf slicer project, if it has one.
    pub main_project_asset_id: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
    pub tags: Vec<TagRefDto>,
    pub assets: Vec<AssetDto>,
}

impl From<ObjectFull> for ObjectDto {
    fn from(f: ObjectFull) -> Self {
        let o = f.object;
        Self {
            id: o.id.0,
            folder_id: o.folder_id.map(|x| x.0),
            name: o.name,
            notes: o.notes,
            source_url: o.source_url,
            author: o.author,
            license: o.license,
            cover_asset_id: o.cover_asset_id.map(|a| a.0),
            main_project_asset_id: f.main_project_asset_id.map(|a| a.0),
            created_at: o.created_at,
            updated_at: o.updated_at,
            tags: f.tags.into_iter().map(Into::into).collect(),
            assets: f.assets.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct TagRefDto {
    pub id: i64,
    pub name: String,
    pub color: Option<String>,
}

impl From<Tag> for TagRefDto {
    fn from(t: Tag) -> Self {
        Self { id: t.id.0, name: t.name, color: t.color }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct AssetDto {
    pub id: i64,
    /// stl, gcode, image, cad, scad, obj, step, cadquery, threemf, markdown, text or other.
    pub kind: String,
    /// stl_part, gcode, scad, document or attachment.
    pub role: String,
    pub filename: String,
    pub mime_type: Option<String>,
    pub size_bytes: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
    /// Settings parsed from a gcode file.
    pub gcode: Option<GcodeDto>,
    /// Geometry of a mesh file.
    pub mesh: Option<MeshDto>,
}

impl From<AttachedAsset> for AssetDto {
    fn from(a: AttachedAsset) -> Self {
        let asset = a.asset;
        Self {
            id: asset.id.0,
            kind: asset.kind.as_str().to_string(),
            role: a.role.as_str().to_string(),
            filename: asset.original_filename,
            mime_type: asset.mime_type,
            size_bytes: asset.size_bytes,
            created_at: asset.created_at,
            updated_at: asset.updated_at,
            gcode: a.gcode_metadata.map(Into::into),
            mesh: a.mesh_metadata.map(Into::into),
        }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct GcodeDto {
    pub slicer_name: Option<String>,
    pub slicer_version: Option<String>,
    pub profile_name: Option<String>,
    pub layer_height_mm: Option<f64>,
    pub nozzle_temp_c: Option<i64>,
    pub bed_temp_c: Option<i64>,
    pub estimated_time_seconds: Option<i64>,
    pub filament_length_mm: Option<f64>,
    pub filament_weight_g: Option<f64>,
    pub filament_type: Option<String>,
}

impl From<GcodeMetadata> for GcodeDto {
    fn from(g: GcodeMetadata) -> Self {
        Self {
            slicer_name: g.slicer_name,
            slicer_version: g.slicer_version,
            profile_name: g.profile_name,
            layer_height_mm: g.layer_height_mm,
            nozzle_temp_c: g.nozzle_temp_c,
            bed_temp_c: g.bed_temp_c,
            estimated_time_seconds: g.estimated_time_seconds,
            filament_length_mm: g.filament_length_mm,
            filament_weight_g: g.filament_weight_g,
            filament_type: g.filament_type,
        }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct MeshDto {
    pub source_format: Option<String>,
    /// Units of the distances below; millimeters unless stated otherwise.
    pub source_units: Option<String>,
    pub triangle_count: Option<i64>,
    pub vertex_count: Option<i64>,
    pub bbox_x_mm: Option<f64>,
    pub bbox_y_mm: Option<f64>,
    pub bbox_z_mm: Option<f64>,
    pub volume_mm3: Option<f64>,
    pub surface_area_mm2: Option<f64>,
    pub is_watertight: Option<bool>,
}

impl From<MeshMetadata> for MeshDto {
    fn from(m: MeshMetadata) -> Self {
        Self {
            source_format: m.source_format,
            source_units: m.source_units,
            triangle_count: m.triangle_count,
            vertex_count: m.vertex_count,
            bbox_x_mm: m.bbox_x_mm,
            bbox_y_mm: m.bbox_y_mm,
            bbox_z_mm: m.bbox_z_mm,
            volume_mm3: m.volume_mm3,
            surface_area_mm2: m.surface_area_mm2,
            is_watertight: m.is_watertight,
        }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct SearchResults {
    pub hits: Vec<SearchHitDto>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct SearchHitDto {
    /// object, folder or asset.
    pub kind: String,
    pub id: i64,
    pub name: String,
    /// Matching excerpt of object notes with matches in <b></b>; empty for folders and assets.
    pub snippet: String,
}

impl From<Vec<SearchHit>> for SearchResults {
    fn from(hits: Vec<SearchHit>) -> Self {
        let hits = hits
            .into_iter()
            .map(|h| SearchHitDto { kind: h.entity_kind, id: h.entity_id, name: h.name, snippet: h.snippet })
            .collect();
        Self { hits }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct TagList {
    pub tags: Vec<TagDto>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct TagDto {
    pub id: i64,
    pub name: String,
    pub color: Option<String>,
    /// Number of objects, folders and assets carrying the tag.
    pub usage_count: i64,
}

impl From<Vec<TagWithCount>> for TagList {
    fn from(rows: Vec<TagWithCount>) -> Self {
        let tags = rows
            .into_iter()
            .map(|r| TagDto { id: r.tag.id.0, name: r.tag.name, color: r.tag.color, usage_count: r.usage_count })
            .collect();
        Self { tags }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct AssetTextDto {
    pub asset_id: i64,
    pub kind: String,
    pub text: String,
    /// True when the file is longer than the returned text.
    pub truncated: bool,
    pub total_bytes: u64,
}

impl From<AssetText> for AssetTextDto {
    fn from(t: AssetText) -> Self {
        Self {
            asset_id: t.asset_id.0,
            kind: t.kind.as_str().to_string(),
            text: t.text,
            truncated: t.truncated,
            total_bytes: t.total_bytes,
        }
    }
}

impl From<FolderView> for FolderDto {
    fn from(v: FolderView) -> Self {
        let f = v.folder.folder;
        Self {
            id: f.id.0,
            parent_id: f.parent_id.map(|p| p.0),
            name: f.name,
            path: v.path.join("/"),
            object_count: v.folder.object_count,
            created_at: f.created_at,
            updated_at: f.updated_at,
        }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct DocDto {
    pub asset_id: i64,
    /// markdown or text.
    pub kind: String,
    pub filename: String,
    pub size_bytes: Option<i64>,
    pub updated_at: i64,
}

impl From<Asset> for DocDto {
    fn from(a: Asset) -> Self {
        Self {
            asset_id: a.id.0,
            kind: a.kind.as_str().to_string(),
            filename: a.original_filename,
            size_bytes: a.size_bytes,
            updated_at: a.updated_at,
        }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct AddedFileDto {
    /// Id of the new asset.
    pub asset_id: i64,
    /// The object after the file was added.
    pub object: ObjectDto,
}

impl From<AddedFile> for AddedFileDto {
    fn from(a: AddedFile) -> Self {
        Self { asset_id: a.asset_id.0, object: a.object.into() }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ImportDto {
    /// The newly created object.
    pub object: ObjectDto,
    /// thingiverse, myminifactory or git.
    pub source: String,
    pub model_files_imported: u32,
    /// Files the source listed but that were not imported.
    pub files_skipped: u32,
    pub cover_imported: bool,
    /// True when the source needs credentials the user has not set up in BenchVault.
    pub auth_required: bool,
    pub warning: Option<String>,
}

impl From<UrlImport> for ImportDto {
    fn from(r: UrlImport) -> Self {
        let source = match r.source {
            ImportSource::Thingiverse => "thingiverse",
            ImportSource::MyMiniFactory => "myminifactory",
            ImportSource::Git => "git",
        };
        Self {
            object: r.object.into(),
            source: source.to_string(),
            model_files_imported: r.model_files_imported,
            files_skipped: r.files_skipped,
            cover_imported: r.cover_imported,
            auth_required: r.auth_required,
            warning: r.warning,
        }
    }
}
