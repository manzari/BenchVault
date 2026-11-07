//! MCP tool handlers. Each one parses its input, calls `service::ai` (the only library API allowed
//! here) and maps the result to a DTO.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig},
    service::NotificationContext,
    tool, tool_handler, tool_router, Json, Peer, RoleServer, ServerHandler,
};
use sqlx::SqlitePool;

use super::dto::{
    AssetIdArgs, AssetTextDto, FolderList, GetObjectArgs, ListObjectsArgs, ObjectDto, ObjectPageDto,
    ReadAssetTextArgs, SearchArgs, SearchResults, TagList,
};
use super::McpDeps;
use crate::domain::{AssetId, EntityKind, FolderId, ObjectId};
use crate::library::Library;
use crate::service::ai::{self, FolderScope};
use crate::service::ServiceError;

const INSTRUCTIONS: &str = "BenchVault is the user's local desktop library of 3D-printing and CAD \
projects. Folders (nestable) hold objects; an object is one project or model with notes, source \
URL, author, license, tags and attached assets (files: STL/3MF/OBJ/STEP meshes, gcode, OpenSCAD \
and CadQuery sources, markdown/text documents, images). All ids are integers and timestamps are \
Unix seconds. A typical flow: \
list_folders or search to find things, list_objects to page through objects, get_object for \
details and asset ids, then read_asset_text or get_asset_image to look at a file. The user can \
hide folders and objects from AI clients. Hidden items never appear in any result, and asking for \
a hidden id returns the same 'not found' error as an id that does not exist; do not keep probing \
for them.";

const READ_ONLY_NOTE: &str = " This server is read-only.";
const WRITE_NOTE: &str = " Write tools are enabled; nothing can be deleted through this server.";
const NOTIFY_TIMEOUT: Duration = Duration::from_secs(1);

/// State shared by every per-session handler of one controller.
pub(crate) struct Shared {
    pub(crate) deps: McpDeps,
    peers: Mutex<Vec<Peer<RoleServer>>>,
    read_tools: ToolRouter<BenchServer>,
    write_tools: ToolRouter<BenchServer>,
}

impl Shared {
    pub(crate) fn new(deps: McpDeps) -> Self {
        Self {
            deps,
            peers: Mutex::new(Vec::new()),
            read_tools: BenchServer::read_tools(),
            write_tools: BenchServer::write_tools(),
        }
    }

    fn add_peer(&self, peer: Peer<RoleServer>) {
        let mut peers = self.peers.lock().unwrap_or_else(|e| e.into_inner());
        peers.retain(|p| !p.is_transport_closed());
        peers.push(peer);
    }

    pub(crate) fn clear_peers(&self) {
        self.peers.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// Sends `notifications/tools/list_changed` to every connected session.
    pub(crate) async fn notify_tools_changed(&self) {
        let peers: Vec<_> = {
            let mut g = self.peers.lock().unwrap_or_else(|e| e.into_inner());
            g.retain(|p| !p.is_transport_closed());
            g.clone()
        };
        for p in peers {
            let _ = tokio::time::timeout(NOTIFY_TIMEOUT, p.notify_tool_list_changed()).await;
        }
    }
}

#[derive(Clone)]
pub struct BenchServer {
    shared: Arc<Shared>,
}

impl BenchServer {
    pub(crate) fn new(shared: Arc<Shared>) -> Self {
        Self { shared }
    }

    pub(crate) fn deps(&self) -> &McpDeps {
        &self.shared.deps
    }

    pub(super) fn pool(&self) -> &SqlitePool {
        &self.shared.deps.pool
    }

    pub(super) fn library(&self) -> &Library {
        &self.shared.deps.library
    }

    pub(crate) fn writes_enabled(&self) -> bool {
        self.deps().write_enabled.load(Ordering::SeqCst)
    }

    /// Evaluated on every list/call: write tools exist only while writes are enabled.
    fn live_router(&self) -> ToolRouter<Self> {
        let mut router = self.shared.read_tools.clone();
        if self.writes_enabled() {
            router.merge(self.shared.write_tools.clone());
        }
        router
    }
}

/// Tool error text. NotFound/Validation/Conflict messages carry only kinds and ids; anything else
/// is reduced to its code.
pub(crate) fn tool_error(e: ServiceError) -> String {
    match e {
        ServiceError::NotFound(_) | ServiceError::Validation(_) | ServiceError::Conflict(_) => {
            e.to_string()
        }
        other => {
            eprintln!("[mcp] {other}");
            format!("internal error ({})", other.code())
        }
    }
}

#[tool_router(router = read_tools)]
impl BenchServer {
    #[tool(
        description = "List every folder you can see, as a flat list. Each folder has its id, \
            parent_id (null for top-level folders), name, slash-separated path and object_count \
            (objects directly inside it, not in subfolders). Pass a folder id to list_objects.",
        annotations(title = "List folders", read_only_hint = true, idempotent_hint = true, open_world_hint = false)
    )]
    async fn list_folders(&self) -> Result<Json<FolderList>, String> {
        let folders = ai::list_folders(self.pool()).await.map_err(tool_error)?;
        Ok(Json(folders.into()))
    }

    #[tool(
        description = "Page through objects (projects/models), sorted by name. Without filters it \
            lists objects in every folder and at the root. Set folder_id for objects directly in \
            one folder, or root_only for objects outside every folder; tag filters by tag name. \
            Returns items plus total, limit and offset; increase offset to get the next page.",
        annotations(title = "List objects", read_only_hint = true, idempotent_hint = true, open_world_hint = false)
    )]
    async fn list_objects(
        &self,
        Parameters(args): Parameters<ListObjectsArgs>,
    ) -> Result<Json<ObjectPageDto>, String> {
        let scope = match (args.folder_id, args.root_only) {
            (Some(_), true) => return Err("use either folder_id or root_only, not both".into()),
            (Some(id), false) => FolderScope::Folder(FolderId(id)),
            (None, true) => FolderScope::Root,
            (None, false) => FolderScope::All,
        };
        let page = ai::list_objects(self.pool(), scope, args.tag.as_deref(), args.limit, args.offset)
            .await
            .map_err(tool_error)?;
        Ok(Json(page.into()))
    }

    #[tool(
        description = "Get one object by id: name, notes, source URL, author, license, folder, \
            tags and its assets (files) with kind, role, filename and size, plus parsed gcode \
            settings or mesh geometry where available. Use asset ids with read_asset_text or \
            get_asset_image.",
        annotations(title = "Get object", read_only_hint = true, idempotent_hint = true, open_world_hint = false)
    )]
    async fn get_object(
        &self,
        Parameters(GetObjectArgs { id }): Parameters<GetObjectArgs>,
    ) -> Result<Json<ObjectDto>, String> {
        let full = ai::get_object(self.pool(), ObjectId(id)).await.map_err(tool_error)?;
        Ok(Json(full.into()))
    }

    #[tool(
        description = "Full-text search over object names and notes, folder names and asset \
            filenames. Returns hits with kind (object, folder or asset), id, name and a snippet. \
            Use get_object for object hits, list_objects with folder_id for folder hits, and \
            read_asset_text or get_asset_image for asset hits.",
        annotations(title = "Search", read_only_hint = true, idempotent_hint = true, open_world_hint = false)
    )]
    async fn search(
        &self,
        Parameters(args): Parameters<SearchArgs>,
    ) -> Result<Json<SearchResults>, String> {
        let kinds: Option<Vec<EntityKind>> = args.kinds.map(|ks| ks.into_iter().map(Into::into).collect());
        let hits = ai::search(self.pool(), &args.query, kinds.as_deref(), args.limit)
            .await
            .map_err(tool_error)?;
        Ok(Json(hits.into()))
    }

    #[tool(
        description = "List the tags in use on objects, folders or assets you can see, with \
            usage_count. Pass a tag name to list_objects to filter by it.",
        annotations(title = "List tags", read_only_hint = true, idempotent_hint = true, open_world_hint = false)
    )]
    async fn list_tags(&self) -> Result<Json<TagList>, String> {
        let tags = ai::list_tags(self.pool()).await.map_err(tool_error)?;
        Ok(Json(tags.into()))
    }

    #[tool(
        description = "Read the text of a markdown, plain text, OpenSCAD, CadQuery or gcode asset. \
            Returns up to max_bytes from the start of the file (for gcode only the head); \
            truncated is true when the file is longer. Other kinds return an error.",
        annotations(title = "Read asset text", read_only_hint = true, idempotent_hint = true, open_world_hint = false)
    )]
    async fn read_asset_text(
        &self,
        Parameters(ReadAssetTextArgs { asset_id, max_bytes }): Parameters<ReadAssetTextArgs>,
    ) -> Result<Json<AssetTextDto>, String> {
        let text = ai::read_asset_text(self.pool(), self.library(), AssetId(asset_id), max_bytes)
            .await
            .map_err(tool_error)?;
        Ok(Json(text.into()))
    }

    #[tool(
        description = "Return an image asset (PNG, JPEG, GIF or WebP, at most 5 MiB) as image \
            content, for example an object's cover_asset_id. Other kinds return an error.",
        annotations(title = "Get asset image", read_only_hint = true, idempotent_hint = true, open_world_hint = false)
    )]
    async fn get_asset_image(
        &self,
        Parameters(AssetIdArgs { asset_id }): Parameters<AssetIdArgs>,
    ) -> Result<CallToolResult, String> {
        let img = ai::read_asset_image(self.pool(), self.library(), AssetId(asset_id))
            .await
            .map_err(tool_error)?;
        let caption = format!("asset {asset_id}: {}, {} bytes", img.mime_type, img.bytes.len());
        let data = base64::engine::general_purpose::STANDARD.encode(&img.bytes);
        Ok(CallToolResult::success(vec![
            ContentBlock::image(data, img.mime_type),
            ContentBlock::text(caption),
        ]))
    }
}

#[tool_handler(router = self.live_router())]
impl ServerHandler for BenchServer {
    async fn on_initialized(&self, context: NotificationContext<RoleServer>) {
        self.shared.add_peer(context.peer);
    }

    fn get_info(&self) -> ServerConfig {
        let note = if self.writes_enabled() { WRITE_NOTE } else { READ_ONLY_NOTE };
        ServerConfig::new(ServerCapabilities::builder().enable_tools().enable_tool_list_changed().build())
            .with_server_info(
                Implementation::new("benchvault", env!("CARGO_PKG_VERSION")).with_title("BenchVault"),
            )
            .with_instructions(format!("{INSTRUCTIONS}{note}"))
    }
}
