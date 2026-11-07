//! Shared integration-test fixtures: a temp library and the CANARY privacy seed.
#![allow(dead_code)]

pub mod mcp;

use std::path::PathBuf;
use std::sync::Arc;

use benchvault_lib::domain::{
    AssetId, AssetKind, CreateObjectInput, FolderId, ObjectAssetRole, ObjectId, TagId,
};
use benchvault_lib::library::Library;
use benchvault_lib::repository::assets::NewAsset;
use benchvault_lib::{db, repository, service};
use sqlx::SqlitePool;

pub const CANARY: &str = "CANARY";
pub const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";

pub struct Env {
    pub _tmp: tempfile::TempDir,
    pub root: PathBuf,
    pub pool: SqlitePool,
    pub lib: Arc<Library>,
}

pub async fn setup() -> Env {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    let lib = Arc::new(Library::new(root.clone()));
    lib.ensure_dirs().unwrap();
    let pool = db::init_pool(&root.join("benchvault.db")).await.unwrap();
    db::run_migrations(&pool).await.unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();
    Env { _tmp: tmp, root, pool, lib }
}

impl Env {
    pub async fn folder(&self, parent: Option<FolderId>, name: &str) -> FolderId {
        service::folders::create(&self.pool, &self.lib, parent, name).await.unwrap().id
    }

    pub async fn object(&self, folder: Option<FolderId>, name: &str, extra: Option<&str>) -> ObjectId {
        let input = CreateObjectInput {
            name: name.into(),
            folder_id: folder,
            notes: extra.map(|e| format!("{e} notes about the clamp")),
            source_url: extra.map(|e| format!("https://example.com/{e}")),
            author: extra.map(|e| format!("{e} author")),
            license: extra.map(|e| format!("{e} license")),
            stl_paths: vec![],
            cover_image_path: None,
        };
        service::objects::create_with_files(&self.pool, &self.lib, input).await.unwrap().id
    }

    pub fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let p = self.root.join("src").join(name);
        std::fs::write(&p, bytes).unwrap();
        p
    }

    pub async fn tag(&self, name: &str, targets: &[(&str, i64)]) -> TagId {
        let id = repository::tags::create(&self.pool, name, None).await.unwrap().id;
        for (kind, eid) in targets {
            repository::tags::attach(&self.pool, kind, *eid, id).await.unwrap();
        }
        id
    }

    /// Asset row with a hand-picked `relative_path`, attached to `owner`.
    pub async fn raw_asset(&self, owner: ObjectId, kind: AssetKind, rel: &str) -> AssetId {
        let new = NewAsset { kind, original_filename: "raw.txt", mime_type: None };
        let a = repository::assets::allocate(&self.pool, new).await.unwrap();
        repository::assets::finalize(&self.pool, a.id, rel, 1, None, None).await.unwrap();
        repository::objects::attach_asset(&self.pool, owner, a.id, ObjectAssetRole::Document, 9)
            .await
            .unwrap();
        a.id
    }
}

pub fn png(payload: &str) -> Vec<u8> {
    [PNG, payload.as_bytes()].concat()
}

/// Ids created by [`seed_canary`]. Every private name, note, filename and tag contains `CANARY`.
pub struct Seed {
    pub workshop: FolderId,
    pub jigs: FolderId,
    pub clamp: ObjectId,
    pub widget: ObjectId,
    pub holder: ObjectId,
    pub clamp_doc: AssetId,
    pub clamp_img: AssetId,
    pub clamp_gcode: AssetId,
    pub holder_scad: AssetId,
    pub widget_txt: AssetId,
    pub vault: FolderId,
    pub deep: FolderId,
    pub gadget: ObjectId,
    pub nested: ObjectId,
    pub bracket: ObjectId,
    pub diary: AssetId,
    pub readme: AssetId,
    pub private_gcode: AssetId,
    pub photo: AssetId,
    pub shared_img: AssetId,
    pub shared_3mf: AssetId,
    pub orphan: AssetId,
}

pub async fn seed_canary(env: &Env) -> Seed {
    let (pool, lib) = (&env.pool, env.lib.as_ref());

    // Public side.
    let workshop = env.folder(None, "Workshop").await;
    let jigs = env.folder(Some(workshop), "Jigs").await;
    let clamp = env.object(Some(workshop), "Bench Clamp", Some("public")).await;
    let widget = env.object(None, "Root Widget", None).await;
    let holder = env.object(Some(jigs), "Shared Holder", None).await;
    let clamp_doc = service::files::add_doc(pool, lib, clamp, &env.file("clamp-notes.md", b"# Clamp\npublic doc body\n"))
        .await
        .unwrap()
        .id;
    let clamp_img = service::files::add_attachment(pool, lib, clamp, &env.file("clamp.png", &png("public pixels")))
        .await
        .unwrap()
        .id;
    let clamp_gcode = service::files::add_gcode(pool, lib, clamp, &env.file("clamp.gcode", b"; public gcode\nG28\nG1 X10 Y10\n"))
        .await
        .unwrap()
        .0
        .id;
    let holder_scad = service::files::add_scad(pool, lib, holder, &env.file("holder.scad", b"cube([10,10,10]); // public scad\n"))
        .await
        .unwrap()
        .id;
    let widget_txt = service::files::add_doc(pool, lib, widget, &env.file("widget.txt", b"public widget text"))
        .await
        .unwrap()
        .id;

    // Private side: a private folder tree and a private object in a public folder.
    let vault = env.folder(None, "Vault CANARY").await;
    let deep = env.folder(Some(vault), "Deep CANARY").await;
    service::folders::set_private(pool, vault, true).await.unwrap();
    let gadget = env.object(Some(vault), "Secret CANARY Gadget", Some(CANARY)).await;
    let nested = env.object(Some(deep), "Nested CANARY Thing", Some(CANARY)).await;
    let bracket = env.object(Some(workshop), "Hidden CANARY Bracket", Some(CANARY)).await;
    service::objects::set_private(pool, bracket, true).await.unwrap();

    let diary = service::files::add_doc(pool, lib, gadget, &env.file("CANARY diary.txt", b"CANARY secret content"))
        .await
        .unwrap()
        .id;
    let readme = service::files::add_doc(pool, lib, bracket, &env.file("CANARY readme.md", b"# CANARY readme"))
        .await
        .unwrap()
        .id;
    let private_gcode = service::files::add_gcode(pool, lib, gadget, &env.file("CANARY print.gcode", b"; CANARY gcode\nG28\n"))
        .await
        .unwrap()
        .0
        .id;
    let photo = service::files::add_attachment(pool, lib, nested, &env.file("CANARY photo.png", &png("CANARY pixels")))
        .await
        .unwrap()
        .id;

    // Assets shared between the public holder and private objects: cover + main project.
    let shared_img = service::files::set_cover_image(pool, lib, bracket, &env.file("CANARY cover.png", &png("CANARY cover")))
        .await
        .unwrap()
        .id;
    repository::objects::attach_asset(pool, holder, shared_img, ObjectAssetRole::Attachment, 5).await.unwrap();
    service::files::set_cover_from_asset(pool, holder, shared_img).await.unwrap();
    let shared_3mf = service::files::add_stl(pool, lib, gadget, &env.file("CANARY project.3mf", b"CANARY not a zip"))
        .await
        .unwrap()
        .id;
    repository::objects::attach_asset(pool, holder, shared_3mf, ObjectAssetRole::StlPart, 0).await.unwrap();

    let orphan = repository::assets::allocate(
        pool,
        NewAsset { kind: AssetKind::Text, original_filename: "CANARY orphan.txt", mime_type: None },
    )
    .await
    .unwrap()
    .id;

    // Tags: shared, public-only (object / folder / asset) and private-only.
    env.tag("tools", &[("object", clamp.0), ("object", widget.0), ("object", gadget.0), ("object", bracket.0)]).await;
    env.tag("CANARY-only", &[("object", gadget.0), ("object", nested.0), ("object", bracket.0)]).await;
    env.tag("workshop-area", &[("folder", workshop.0)]).await;
    env.tag("CANARY-vault", &[("folder", vault.0), ("folder", deep.0)]).await;
    env.tag("manual", &[("asset", clamp_doc.0)]).await;
    env.tag("CANARY-asset", &[("asset", diary.0), ("asset", shared_img.0), ("asset", orphan.0)]).await;

    Seed {
        workshop,
        jigs,
        clamp,
        widget,
        holder,
        clamp_doc,
        clamp_img,
        clamp_gcode,
        holder_scad,
        widget_txt,
        vault,
        deep,
        gadget,
        nested,
        bracket,
        diary,
        readme,
        private_gcode,
        photo,
        shared_img,
        shared_3mf,
        orphan,
    }
}
