//! Write tools. Served only while `McpDeps::write_enabled` is set (see `BenchServer::live_router`).
//! Handlers must call `service::ai` write wrappers, then `(self.deps().on_change)()` on success.

use rmcp::{handler::server::wrapper::Parameters, tool, tool_router, Json};

use super::dto::{
    AddFileArgs, AddTagArgs, AddedFileDto, CreateFolderArgs, CreateObjectArgs, DocDto, FolderDto,
    ImportDto, ImportUrlArgs, MoveFolderArgs, MoveObjectArgs, ObjectDto, RemoveTagArgs,
    RenameFolderArgs, UpdateObjectArgs, WriteDocArgs,
};
use super::server::{tool_error, BenchServer};
use crate::domain::{AssetId, FolderId, ObjectId, UpdateObjectPatch};
use crate::service::ai;

macro_rules! write_desc {
    ($text:literal) => {
        concat!(
            $text,
            " This tool exists only because the user enabled write access for AI clients in \
             BenchVault; nothing can be deleted through this server."
        )
    };
}

impl BenchServer {
    fn ensure_writable(&self) -> Result<(), String> {
        if self.writes_enabled() {
            Ok(())
        } else {
            Err("write access is turned off in BenchVault".into())
        }
    }

    fn changed(&self) {
        (self.deps().on_change)();
    }
}

fn target<T>(id: Option<i64>, to_top: bool, id_field: &str, flag: &str, wrap: fn(i64) -> T) -> Result<Option<T>, String> {
    match (id, to_top) {
        (Some(_), true) => Err(format!("use either {id_field} or {flag}, not both")),
        (Some(id), false) => Ok(Some(wrap(id))),
        (None, true) => Ok(None),
        (None, false) => Err(format!("pass {id_field}, or {flag}: true")),
    }
}

#[tool_router(router = write_tools, vis = "pub(super)")]
impl BenchServer {
    #[tool(
        description = write_desc!("Create a folder at the top level, or inside parent_id. Returns \
            the folder with its id and slash-separated path."),
        annotations(title = "Create folder", read_only_hint = false, destructive_hint = false, idempotent_hint = false, open_world_hint = false)
    )]
    async fn create_folder(&self, Parameters(a): Parameters<CreateFolderArgs>) -> Result<Json<FolderDto>, String> {
        self.ensure_writable()?;
        let f = ai::create_folder(self.pool(), self.library(), a.parent_id.map(FolderId), &a.name)
            .await
            .map_err(tool_error)?;
        self.changed();
        Ok(Json(f.into()))
    }

    #[tool(
        description = write_desc!("Rename a folder; the old name is replaced. Its contents stay \
            inside it. Returns the folder."),
        annotations(title = "Rename folder", read_only_hint = false, destructive_hint = true, idempotent_hint = true, open_world_hint = false)
    )]
    async fn rename_folder(&self, Parameters(a): Parameters<RenameFolderArgs>) -> Result<Json<FolderDto>, String> {
        self.ensure_writable()?;
        let f = ai::rename_folder(self.pool(), self.library(), FolderId(a.id), &a.name)
            .await
            .map_err(tool_error)?;
        self.changed();
        Ok(Json(f.into()))
    }

    #[tool(
        description = write_desc!("Move a folder, with everything in it, into another folder \
            (parent_id) or to the top level (to_top_level: true). A folder cannot be moved into \
            itself or one of its subfolders. Returns the folder."),
        annotations(title = "Move folder", read_only_hint = false, destructive_hint = false, idempotent_hint = true, open_world_hint = false)
    )]
    async fn move_folder(&self, Parameters(a): Parameters<MoveFolderArgs>) -> Result<Json<FolderDto>, String> {
        self.ensure_writable()?;
        let to = target(a.parent_id, a.to_top_level, "parent_id", "to_top_level", FolderId)?;
        let f = ai::move_folder(self.pool(), self.library(), FolderId(a.id), to)
            .await
            .map_err(tool_error)?;
        self.changed();
        Ok(Json(f.into()))
    }

    #[tool(
        description = write_desc!("Create an object (a project or model) without files, in \
            folder_id or at the library root, with optional notes, source_url, author and license. \
            Add files afterwards with add_file_from_path. Returns the object."),
        annotations(title = "Create object", read_only_hint = false, destructive_hint = false, idempotent_hint = false, open_world_hint = false)
    )]
    async fn create_object(&self, Parameters(a): Parameters<CreateObjectArgs>) -> Result<Json<ObjectDto>, String> {
        self.ensure_writable()?;
        let new = ai::NewObject {
            folder_id: a.folder_id.map(FolderId),
            name: a.name,
            notes: a.notes,
            source_url: a.source_url,
            author: a.author,
            license: a.license,
        };
        let o = ai::create_object(self.pool(), self.library(), new).await.map_err(tool_error)?;
        self.changed();
        Ok(Json(o.into()))
    }

    #[tool(
        description = write_desc!("Change an object's name, notes, source_url, author or license. \
            Only the fields you pass change, and each one overwrites the previous value; an empty \
            string clears a field (except name). Returns the object."),
        annotations(title = "Update object", read_only_hint = false, destructive_hint = true, idempotent_hint = true, open_world_hint = false)
    )]
    async fn update_object(&self, Parameters(a): Parameters<UpdateObjectArgs>) -> Result<Json<ObjectDto>, String> {
        self.ensure_writable()?;
        let patch = UpdateObjectPatch {
            name: a.name,
            notes: a.notes,
            source_url: a.source_url,
            author: a.author,
            license: a.license,
        };
        let o = ai::update_object(self.pool(), self.library(), ObjectId(a.id), patch)
            .await
            .map_err(tool_error)?;
        self.changed();
        Ok(Json(o.into()))
    }

    #[tool(
        description = write_desc!("Move an object, with its files, into a folder (folder_id) or to \
            the library root (to_root: true). Returns the object."),
        annotations(title = "Move object", read_only_hint = false, destructive_hint = false, idempotent_hint = true, open_world_hint = false)
    )]
    async fn move_object(&self, Parameters(a): Parameters<MoveObjectArgs>) -> Result<Json<ObjectDto>, String> {
        self.ensure_writable()?;
        let to = target(a.folder_id, a.to_root, "folder_id", "to_root", FolderId)?;
        let o = ai::move_object(self.pool(), self.library(), ObjectId(a.id), to)
            .await
            .map_err(tool_error)?;
        self.changed();
        Ok(Json(o.into()))
    }

    #[tool(
        description = write_desc!("Tag an object. A tag from list_tags is matched by name, \
            case-insensitively, and keeps its color; any other name creates a new tag, using color \
            if given. Adding a tag the object already has changes nothing. Returns the object."),
        annotations(title = "Add tag", read_only_hint = false, destructive_hint = false, idempotent_hint = true, open_world_hint = false)
    )]
    async fn add_tag(&self, Parameters(a): Parameters<AddTagArgs>) -> Result<Json<ObjectDto>, String> {
        self.ensure_writable()?;
        let o = ai::add_tag(self.pool(), ObjectId(a.object_id), &a.tag, a.color.as_deref())
            .await
            .map_err(tool_error)?;
        self.changed();
        Ok(Json(o.into()))
    }

    #[tool(
        description = write_desc!("Remove a tag from an object, matched by name case-insensitively. \
            The tag stays on other objects. Removing a tag the object does not have changes \
            nothing. Returns the object."),
        annotations(title = "Remove tag", read_only_hint = false, destructive_hint = true, idempotent_hint = true, open_world_hint = false)
    )]
    async fn remove_tag(&self, Parameters(a): Parameters<RemoveTagArgs>) -> Result<Json<ObjectDto>, String> {
        self.ensure_writable()?;
        let o = ai::remove_tag(self.pool(), ObjectId(a.object_id), &a.tag)
            .await
            .map_err(tool_error)?;
        self.changed();
        Ok(Json(o.into()))
    }

    #[tool(
        description = write_desc!("Replace the entire content of an existing markdown or text \
            document asset (kind markdown or text in get_object) with new UTF-8 text, at most 1 MiB. \
            The previous content is overwritten, not merged; read it first with read_asset_text if \
            you need it. Returns the updated asset."),
        annotations(title = "Write document", read_only_hint = false, destructive_hint = true, idempotent_hint = true, open_world_hint = false)
    )]
    async fn write_doc(&self, Parameters(a): Parameters<WriteDocArgs>) -> Result<Json<DocDto>, String> {
        self.ensure_writable()?;
        let d = ai::write_doc(self.pool(), self.library(), AssetId(a.asset_id), &a.content)
            .await
            .map_err(tool_error)?;
        self.changed();
        Ok(Json(d.into()))
    }

    #[tool(
        description = write_desc!("Copy a file from the user's computer into an object. path is an \
            absolute path on the machine running BenchVault; BenchVault reads that file and stores \
            a copy, leaving the original in place. Supported: .stl .obj .step .stp .3mf .gcode \
            .bgcode .gco .g .scad .py (CadQuery) .md .markdown .txt .iges .igs .f3d .sldprt .png \
            .jpg .jpeg .webp .gif .bmp, at most 100 MiB. Files inside BenchVault's own data folder \
            are refused. Returns the new asset id and the object."),
        annotations(title = "Add file from path", read_only_hint = false, destructive_hint = false, idempotent_hint = false, open_world_hint = true)
    )]
    async fn add_file_from_path(&self, Parameters(a): Parameters<AddFileArgs>) -> Result<Json<AddedFileDto>, String> {
        self.ensure_writable()?;
        let r = ai::add_file_from_path(self.pool(), self.library(), ObjectId(a.object_id), &a.path)
            .await
            .map_err(tool_error)?;
        self.changed();
        Ok(Json(r.into()))
    }

    #[tool(
        description = write_desc!("Import a project from the internet as a new object, in \
            folder_id or at the library root, from an https link to a Thingiverse thing, a \
            MyMiniFactory object (metadata and cover only), or a GitHub, GitLab or Codeberg \
            repository or folder. Other URLs are refused. BenchVault downloads it using \
            credentials from its own settings, which are never returned. May take a while. \
            Returns the new object and a summary."),
        annotations(title = "Import from URL", read_only_hint = false, destructive_hint = false, idempotent_hint = false, open_world_hint = true)
    )]
    async fn import_from_url(&self, Parameters(a): Parameters<ImportUrlArgs>) -> Result<Json<ImportDto>, String> {
        self.ensure_writable()?;
        let r = ai::import_from_url(self.pool(), self.library(), &a.url, a.folder_id.map(FolderId))
            .await
            .map_err(tool_error)?;
        self.changed();
        Ok(Json(r.into()))
    }
}
