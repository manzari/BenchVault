//! `service::ai` is the AI privacy boundary: nothing private may ever come out of it.

mod common;

use std::collections::HashSet;

use benchvault_lib::domain::{AssetId, AssetKind, EntityKind, FolderId, ObjectId};
use benchvault_lib::service::ai::{self, FolderScope};
use benchvault_lib::service::{ServiceError, ServiceResult};
use benchvault_lib::{repository, service};
use common::{png, seed_canary, setup, Seed, CANARY, PNG};
use serde::Serialize;
use sqlx::SqlitePool;

fn contains_canary(bytes: &[u8]) -> bool {
    bytes.windows(CANARY.len()).any(|w| w == CANARY.as_bytes())
}

/// Serializes every successful result, fails on any CANARY, and keeps the JSON for positive checks.
#[derive(Default)]
struct Probe {
    seen: String,
    calls: usize,
}

impl Probe {
    fn check<T: Serialize>(&mut self, label: &str, r: &ServiceResult<T>) {
        self.calls += 1;
        match r {
            Ok(v) => {
                let json = serde_json::to_string(v).unwrap();
                assert!(!json.contains(CANARY), "{label} leaked: {json}");
                self.seen.push_str(&json);
            }
            Err(e) => assert!(!e.to_string().contains(CANARY), "{label} error leaked: {e}"),
        }
    }

    fn saw(&self, needle: &str) -> bool {
        self.seen.contains(needle)
    }
}

fn assert_not_found<T: std::fmt::Debug>(r: ServiceResult<T>, kind: &str, id: i64) {
    match r {
        Err(ServiceError::NotFound(m)) => assert_eq!(m, format!("{kind} {id}")),
        other => panic!("expected NotFound({kind} {id}), got {other:?}"),
    }
}

fn names<T>(items: &[T], f: impl Fn(&T) -> &str) -> Vec<String> {
    items.iter().map(|i| f(i).to_string()).collect()
}

#[tokio::test]
async fn canary_never_leaves_service_ai() {
    let env = setup().await;
    let (pool, lib) = (&env.pool, env.lib.as_ref());
    let Seed {
        workshop,
        jigs,
        clamp,
        widget: _,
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
    } = seed_canary(&env).await;

    let public_assets: HashSet<i64> =
        [clamp_doc, clamp_img, clamp_gcode, holder_scad, widget_txt].iter().map(|a| a.0).collect();
    let hidden_assets = [diary, readme, private_gcode, photo, shared_img, shared_3mf, orphan];
    let mut p = Probe::default();

    // Folders.
    let folders = ai::list_folders(pool).await;
    p.check("list_folders", &folders);
    let folders = folders.unwrap();
    assert_eq!(names(&folders, |f| &f.folder.name), ["Jigs", "Workshop"]);
    assert!(folders.iter().all(|f| f.object_count == 1), "hidden bracket must not count");

    let all_folders: Vec<i64> = sqlx::query_scalar("SELECT id FROM folders").fetch_all(pool).await.unwrap();
    for id in all_folders {
        let fid = FolderId(id);
        let guard = ai::ensure_folder_visible(pool, fid).await;
        let listed = ai::list_objects(pool, FolderScope::Folder(fid), None, None, None).await;
        p.check("list_objects(folder)", &listed);
        if fid == vault || fid == deep {
            assert_not_found(guard, "folder", id);
            assert_not_found(listed, "folder", id);
        } else {
            guard.unwrap();
            listed.unwrap();
        }
    }

    // Object lists with and without filters.
    let page = |scope, tag: Option<&'static str>, limit, offset| ai::list_objects(pool, scope, tag, limit, offset);
    let cases: Vec<(&str, ServiceResult<ai::ObjectPage>, Vec<&str>)> = vec![
        ("all", page(FolderScope::All, None, None, None).await, vec!["Bench Clamp", "Root Widget", "Shared Holder"]),
        ("root", page(FolderScope::Root, None, None, None).await, vec!["Root Widget"]),
        ("workshop", page(FolderScope::Folder(workshop), None, None, None).await, vec!["Bench Clamp"]),
        ("jigs", page(FolderScope::Folder(jigs), None, None, None).await, vec!["Shared Holder"]),
        ("tag tools", page(FolderScope::All, Some("tools"), None, None).await, vec!["Bench Clamp", "Root Widget"]),
        ("tag TOOLS root", page(FolderScope::Root, Some(" TOOLS "), None, None).await, vec!["Root Widget"]),
        ("tag canary", page(FolderScope::All, Some("CANARY-only"), None, None).await, vec![]),
        ("tag manual", page(FolderScope::All, Some("manual"), None, None).await, vec![]),
        ("paged", page(FolderScope::All, None, Some(1), Some(1)).await, vec!["Root Widget"]),
        ("huge limit", page(FolderScope::All, None, Some(10_000), Some(-5)).await, vec!["Bench Clamp", "Root Widget", "Shared Holder"]),
    ];
    for (label, res, expected) in cases {
        p.check(label, &res);
        let pg = res.unwrap();
        assert_eq!(names(&pg.items, |o| &o.name), expected, "{label}");
        assert!(pg.limit <= ai::MAX_OBJECT_PAGE && pg.offset >= 0);
        if label == "paged" {
            assert_eq!(pg.total, 3);
        }
    }
    let all = ai::list_objects(pool, FolderScope::All, None, None, None).await.unwrap();
    let holder_sum = all.items.iter().find(|o| o.id == holder).unwrap();
    assert_eq!(holder_sum.cover_asset_id, None, "cover points at a hidden asset");
    assert_eq!(holder_sum.stl_count, 0, "shared 3mf is hidden");
    let clamp_sum = all.items.iter().find(|o| o.id == clamp).unwrap();
    assert_eq!((clamp_sum.gcode_count, clamp_sum.stl_count), (1, 0));

    // Every object id.
    let all_objects: Vec<i64> = sqlx::query_scalar("SELECT id FROM objects").fetch_all(pool).await.unwrap();
    for id in all_objects {
        let oid = ObjectId(id);
        let guard = ai::ensure_object_visible(pool, oid).await;
        let full = ai::get_object(pool, oid).await;
        p.check("get_object", &full);
        if [gadget, nested, bracket].contains(&oid) {
            assert_not_found(guard, "object", id);
            assert_not_found(full, "object", id);
        } else {
            guard.unwrap();
            let full = full.unwrap();
            assert!(full.assets.iter().all(|a| public_assets.contains(&a.asset.id.0)));
            assert!(full.assets.iter().all(|a| a.asset.relative_path.is_empty()), "paths are scrubbed");
        }
    }
    let holder_full = ai::get_object(pool, holder).await.unwrap();
    assert_eq!(holder_full.assets.iter().map(|a| a.asset.id).collect::<Vec<_>>(), [holder_scad]);
    assert_eq!(holder_full.object.cover_asset_id, None);
    assert_eq!(holder_full.main_project_asset_id, None);
    let clamp_full = ai::get_object(pool, clamp).await.unwrap();
    assert_eq!(names(&clamp_full.tags, |t| &t.name), ["tools"]);
    assert_eq!(clamp_full.assets.len(), 3);

    // Every asset id through every asset reader.
    let all_assets: Vec<i64> = sqlx::query_scalar("SELECT id FROM assets").fetch_all(pool).await.unwrap();
    for id in all_assets {
        let aid = AssetId(id);
        let guard = ai::ensure_asset_visible(pool, aid).await;
        let asset = ai::get_asset(pool, aid).await;
        let text = ai::read_asset_text(pool, lib, aid, None).await;
        let image = ai::read_asset_image(pool, lib, aid).await;
        p.check("get_asset", &asset);
        p.check("read_asset_text", &text);
        p.check("read_asset_image", &image);
        if let Ok(img) = &image {
            assert!(!contains_canary(&img.bytes), "image bytes leaked");
        }
        if public_assets.contains(&id) {
            guard.unwrap();
            assert!(asset.unwrap().relative_path.is_empty());
            for r in [text.as_ref().err(), image.as_ref().err()].into_iter().flatten() {
                assert!(matches!(r, ServiceError::Validation(_)), "only kind errors for public: {r:?}");
            }
        } else {
            assert!(hidden_assets.contains(&aid), "unexpected asset {id}");
            assert_not_found(guard, "asset", id);
            assert_not_found(asset, "asset", id);
            assert_not_found(text, "asset", id);
            assert_not_found(image, "asset", id);
        }
    }
    let doc = ai::read_asset_text(pool, lib, clamp_doc, None).await.unwrap();
    assert!(doc.text.contains("public doc body") && !doc.truncated);
    let head = ai::read_asset_text(pool, lib, clamp_gcode, Some(8)).await.unwrap();
    assert_eq!((head.text.as_str(), head.truncated), ("; public", true));
    let img = ai::read_asset_image(pool, lib, clamp_img).await.unwrap();
    assert_eq!((img.mime_type.as_str(), img.bytes), ("image/png", png("public pixels")));

    // Tags.
    let tags = ai::list_tags(pool).await;
    p.check("list_tags", &tags);
    let tags = tags.unwrap();
    assert_eq!(names(&tags, |t| &t.tag.name), ["manual", "tools", "workshop-area"]);
    assert_eq!(tags.iter().find(|t| t.tag.name == "tools").unwrap().usage_count, 2);

    // Search for every private term, with every kind filter.
    let terms = [
        "CANARY", "canary", "secret", "gadget", "vault", "deep", "nested", "thing", "hidden", "bracket",
        "diary", "readme", "photo", "cover", "project", "print", "orphan", "notes", "clamp", "author",
        "holder", "widget", "workshop", "jigs", "png", "txt", "md", "CANARY clamp", "\"CANARY\"", "CAN*",
    ];
    let kind_sets: [Option<&[EntityKind]>; 6] = [
        None,
        Some(&[]),
        Some(&[EntityKind::Object]),
        Some(&[EntityKind::Folder]),
        Some(&[EntityKind::Asset]),
        Some(&[EntityKind::Asset, EntityKind::Object, EntityKind::Folder, EntityKind::Object]),
    ];
    for term in terms {
        for kinds in kind_sets {
            for limit in [None, Some(1), Some(1_000)] {
                let hits = ai::search(pool, term, kinds, limit).await;
                p.check(&format!("search({term:?}, {kinds:?}, {limit:?})"), &hits);
            }
        }
    }
    let clamp_hits = ai::search(pool, "clamp", None, None).await.unwrap();
    assert!(clamp_hits.iter().any(|h| h.entity_kind == "object" && h.entity_id == clamp.0));
    assert!(clamp_hits.iter().any(|h| h.entity_kind == "asset" && h.entity_id == clamp_doc.0));
    assert!(clamp_hits.iter().all(|h| h.entity_id != gadget.0 || h.entity_kind != "object"));
    let folder_hits = ai::search(pool, "workshop", Some(&[EntityKind::Folder]), None).await.unwrap();
    assert_eq!(folder_hits.len(), 1);
    assert_eq!((folder_hits[0].entity_kind.as_str(), folder_hits[0].entity_id), ("folder", workshop.0));
    assert!(ai::search(pool, "CANARY", None, None).await.unwrap().is_empty());

    // The user-facing search still sees private rows, so the filter above is doing the work.
    let raw = repository::search::search(pool, "CANARY", None).await.unwrap();
    assert!(raw.len() > 5);

    for needle in [
        "Workshop", "Jigs", "Bench Clamp", "Root Widget", "Shared Holder", "public author",
        "https://example.com/public", "clamp-notes.md", "holder.scad", "public doc body",
        "public widget text", "workshop-area", "manual", "tools",
    ] {
        assert!(p.saw(needle), "public data missing from results: {needle}");
    }
    assert!(p.calls > 500, "probe ran {} calls", p.calls);
}

fn shape<T: std::fmt::Debug>(r: ServiceResult<T>, id: i64) -> (&'static str, String) {
    let e = r.expect_err("hidden and missing ids must fail");
    (e.code(), e.to_string().replace(&id.to_string(), "<id>"))
}

#[tokio::test]
async fn hidden_and_missing_ids_fail_identically() {
    let env = setup().await;
    let (pool, lib) = (&env.pool, env.lib.as_ref());

    let vault = env.folder(None, "Vault").await;
    service::folders::set_private(pool, vault, true).await.unwrap();
    let secret = env.object(Some(vault), "Secret", None).await;
    let text = service::files::add_doc(pool, lib, secret, &env.file("s.md", b"secret")).await.unwrap().id;
    let image = service::files::add_attachment(pool, lib, secret, &env.file("s.png", &png("x"))).await.unwrap().id;
    let gone = env.object(None, "Gone", None).await;
    service::objects::delete(pool, lib, gone).await.unwrap();
    let missing = 999_999;

    let f = |id: i64| FolderId(id);
    assert_eq!(shape(ai::ensure_folder_visible(pool, vault).await, vault.0), shape(ai::ensure_folder_visible(pool, f(missing)).await, missing));
    assert_eq!(
        shape(ai::list_objects(pool, FolderScope::Folder(vault), None, None, None).await, vault.0),
        shape(ai::list_objects(pool, FolderScope::Folder(f(missing)), None, None, None).await, missing),
    );

    let o = |id: i64| ObjectId(id);
    for hidden in [secret, gone] {
        let expected = ("not_found", "not found: object <id>".to_string());
        assert_eq!(shape(ai::ensure_object_visible(pool, hidden).await, hidden.0), expected);
        assert_eq!(shape(ai::ensure_object_visible(pool, o(missing)).await, missing), expected);
        assert_eq!(shape(ai::get_object(pool, hidden).await, hidden.0), expected);
        assert_eq!(shape(ai::get_object(pool, o(missing)).await, missing), expected);
    }

    let a = AssetId(missing);
    let expected = ("not_found", "not found: asset <id>".to_string());
    for hidden in [text, image] {
        assert_eq!(shape(ai::ensure_asset_visible(pool, hidden).await, hidden.0), expected);
        assert_eq!(shape(ai::get_asset(pool, hidden).await, hidden.0), expected);
        assert_eq!(shape(ai::read_asset_text(pool, lib, hidden, None).await, hidden.0), expected);
        assert_eq!(shape(ai::read_asset_image(pool, lib, hidden).await, hidden.0), expected);
    }
    assert_eq!(shape(ai::ensure_asset_visible(pool, a).await, missing), expected);
    assert_eq!(shape(ai::get_asset(pool, a).await, missing), expected);
    assert_eq!(shape(ai::read_asset_text(pool, lib, a, None).await, missing), expected);
    assert_eq!(shape(ai::read_asset_image(pool, lib, a).await, missing), expected);
    assert_eq!(shape(ai::ensure_folder_visible(pool, f(missing)).await, missing), ("not_found", "not found: folder <id>".to_string()));
}

#[tokio::test]
async fn search_filters_before_limit() {
    let env = setup().await;
    let pool = &env.pool;

    let vault = env.folder(None, "Vault").await;
    service::folders::set_private(pool, vault, true).await.unwrap();
    for i in 0..120 {
        env.object(Some(vault), &format!("Sprocket sprocket sprocket {CANARY} {i}"), None).await;
    }
    let mut public = HashSet::new();
    for i in 0..3 {
        let id = env.object(None, &format!("Sprocket public {i} with a much longer and wordier display name"), None).await;
        public.insert(id.0);
    }

    let raw = repository::search::search(pool, "sprocket", None).await.unwrap();
    assert_eq!(raw.len(), 100);
    assert!(raw.iter().all(|h| !public.contains(&h.entity_id)), "precondition: public rows rank below the raw top 100");

    for (kinds, limit) in [
        (None, None),
        (Some(&[EntityKind::Object][..]), Some(100)),
        (Some(&[EntityKind::Object, EntityKind::Folder][..]), Some(10_000)),
    ] {
        let hits = ai::search(pool, "sprocket", kinds, limit).await.unwrap();
        let ids: HashSet<i64> = hits.iter().map(|h| h.entity_id).collect();
        assert_eq!(ids, public);
        assert!(hits.iter().all(|h| h.entity_kind == "object" && !h.name.contains(CANARY)));
    }
    assert!(ai::search(pool, "sprocket", Some(&[EntityKind::Folder]), None).await.unwrap().is_empty());
}

#[tokio::test]
async fn read_asset_text_caps_and_rejects() {
    let env = setup().await;
    let (pool, lib) = (&env.pool, env.lib.as_ref());
    let docs = env.object(None, "Docs", None).await;

    let big = service::files::add_doc(pool, lib, docs, &env.file("big.txt", &vec![b'a'; 100 * 1024])).await.unwrap().id;
    let t = ai::read_asset_text(pool, lib, big, None).await.unwrap();
    assert_eq!((t.text.len() as u64, t.truncated, t.total_bytes), (ai::DEFAULT_TEXT_BYTES, true, 100 * 1024));
    let t = ai::read_asset_text(pool, lib, big, Some(10)).await.unwrap();
    assert_eq!((t.text.as_str(), t.truncated), ("aaaaaaaaaa", true));
    let t = ai::read_asset_text(pool, lib, big, Some(0)).await.unwrap();
    assert_eq!((t.text.len(), t.truncated), (1, true));

    let huge = service::files::add_doc(pool, lib, docs, &env.file("huge.md", &vec![b'b'; 2 * 1024 * 1024])).await.unwrap().id;
    let t = ai::read_asset_text(pool, lib, huge, Some(u64::MAX)).await.unwrap();
    assert_eq!((t.text.len() as u64, t.truncated), (ai::MAX_TEXT_BYTES, true));

    let small = service::files::add_doc(pool, lib, docs, &env.file("small.md", "héllo \u{1F600}".as_bytes())).await.unwrap().id;
    let t = ai::read_asset_text(pool, lib, small, Some(ai::MAX_TEXT_BYTES)).await.unwrap();
    assert_eq!((t.text.as_str(), t.truncated, t.kind), ("héllo \u{1F600}", false, AssetKind::Markdown));
    let t = ai::read_asset_text(pool, lib, small, Some(2)).await.unwrap();
    assert!(t.truncated && t.text.starts_with('h'), "lossy split of a multibyte char");

    let mut gcode = b"; head line\n".to_vec();
    gcode.extend(std::iter::repeat(b"G1 X1 Y1\n".as_slice()).take(20_000).flatten());
    let g = service::files::add_gcode(pool, lib, docs, &env.file("part.gcode", &gcode)).await.unwrap().0.id;
    let t = ai::read_asset_text(pool, lib, g, None).await.unwrap();
    assert!(t.truncated && t.text.starts_with("; head line\n") && t.text.len() as u64 == ai::DEFAULT_TEXT_BYTES);
    let scad = service::files::add_scad(pool, lib, docs, &env.file("p.scad", b"sphere(1);")).await.unwrap().id;
    assert_eq!(ai::read_asset_text(pool, lib, scad, None).await.unwrap().text, "sphere(1);");

    let stl = service::files::add_stl(pool, lib, docs, &env.file("m.stl", b"solid x\nendsolid x\n")).await.unwrap().id;
    let img = service::files::add_attachment(pool, lib, docs, &env.file("i.png", &png("i"))).await.unwrap().id;
    for id in [stl, img] {
        match ai::read_asset_text(pool, lib, id, None).await {
            Err(ServiceError::Validation(m)) => assert_eq!(m, format!("asset {} is not a text asset", id.0)),
            other => panic!("expected Validation, got {other:?}"),
        }
    }

    // Paths that resolve outside the library root, or to no regular file, read as NotFound.
    let outside = env.root.join("outside.txt");
    std::fs::write(&outside, "outside the library").unwrap();
    let docs_dir = std::path::Path::new(&ai_rel_dir(pool, big).await).to_path_buf();
    let mut escapes = vec![
        env.raw_asset(docs, AssetKind::Text, "../outside.txt").await,
        env.raw_asset(docs, AssetKind::Text, &format!("{}/../../outside.txt", docs_dir.display())).await,
        env.raw_asset(docs, AssetKind::Text, outside.to_str().unwrap()).await,
        env.raw_asset(docs, AssetKind::Text, "nope/missing.txt").await,
        env.raw_asset(docs, AssetKind::Text, &docs_dir.display().to_string()).await,
        env.raw_asset(docs, AssetKind::Image, "../outside.txt").await,
    ];
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, lib.root().join("evil.txt")).unwrap();
        std::os::unix::fs::symlink(env.root.as_path(), lib.root().join("evil_dir")).unwrap();
        escapes.push(env.raw_asset(docs, AssetKind::Text, "evil.txt").await);
        escapes.push(env.raw_asset(docs, AssetKind::Text, "evil_dir/outside.txt").await);
    }
    for id in escapes {
        ai::ensure_asset_visible(pool, id).await.unwrap();
        let text = ai::read_asset_text(pool, lib, id, None).await;
        let image = ai::read_asset_image(pool, lib, id).await;
        let kind = repository::assets::get(pool, id).await.unwrap().kind;
        if kind == AssetKind::Image {
            assert!(matches!(text, Err(ServiceError::Validation(_))));
            assert_not_found(image, "asset", id.0);
        } else {
            assert_not_found(text, "asset", id.0);
            assert!(matches!(image, Err(ServiceError::Validation(_))));
        }
    }
}

async fn ai_rel_dir(pool: &SqlitePool, id: AssetId) -> String {
    let rel = repository::assets::get(pool, id).await.unwrap().relative_path;
    std::path::Path::new(&rel).parent().unwrap().display().to_string()
}

#[tokio::test]
async fn read_asset_image_caps_size_and_kind() {
    let env = setup().await;
    let (pool, lib) = (&env.pool, env.lib.as_ref());
    let pics = env.object(None, "Pics", None).await;

    let ok = service::files::add_attachment(pool, lib, pics, &env.file("ok.png", &png("small"))).await.unwrap().id;
    let img = ai::read_asset_image(pool, lib, ok).await.unwrap();
    assert_eq!((img.asset_id, img.mime_type.as_str(), img.bytes.len()), (ok, "image/png", PNG.len() + 5));

    let mut at_cap = png("");
    at_cap.resize(ai::MAX_IMAGE_BYTES as usize, 0);
    let edge = service::files::add_attachment(pool, lib, pics, &env.file("edge.png", &at_cap)).await.unwrap().id;
    assert_eq!(ai::read_asset_image(pool, lib, edge).await.unwrap().bytes.len() as u64, ai::MAX_IMAGE_BYTES);

    let mut over = at_cap.clone();
    over.push(0);
    let big = service::files::add_attachment(pool, lib, pics, &env.file("big.png", &over)).await.unwrap().id;
    match ai::read_asset_image(pool, lib, big).await {
        Err(ServiceError::Validation(m)) => assert!(m.starts_with(&format!("asset {} exceeds", big.0))),
        other => panic!("expected Validation, got {other:?}"),
    }

    let doc = service::files::add_doc(pool, lib, pics, &env.file("d.md", b"doc")).await.unwrap().id;
    match ai::read_asset_image(pool, lib, doc).await {
        Err(ServiceError::Validation(m)) => assert_eq!(m, format!("asset {} is not an image", doc.0)),
        other => panic!("expected Validation, got {other:?}"),
    }
}

/// AI search order for two visible calibration objects, with `hidden` private objects that also
/// contain one of the terms (reviewer probe p4).
async fn search_order(hidden: usize) -> Vec<String> {
    let env = setup().await;
    let pool = &env.pool;
    let vault = env.folder(None, "V").await;
    service::folders::set_private(pool, vault, true).await.unwrap();
    for i in 0..hidden {
        let id = env.object(Some(vault), &format!("h{i}"), None).await;
        let patch = benchvault_lib::domain::UpdateObjectPatch { notes: Some("acme invoice".into()), ..Default::default() };
        service::objects::update(pool, &env.lib, id, patch).await.unwrap();
    }
    for i in 0..40 {
        env.object(None, &format!("bulk{i}"), None).await;
    }
    let mk = |name: &str, notes: &str| ai::NewObject { name: name.into(), notes: Some(notes.into()), ..Default::default() };
    ai::create_object(pool, &env.lib, mk("pb", "nonce nonce nonce nonce acme")).await.unwrap();
    ai::create_object(pool, &env.lib, mk("pa", "nonce acme acme acme acme")).await.unwrap();
    ai::create_object(pool, &env.lib, mk("Zed acme nonce", "")).await.unwrap();
    ai::search(pool, "nonce acme", None, None).await.unwrap().into_iter().map(|h| h.name).collect()
}

#[tokio::test]
async fn search_order_does_not_depend_on_hidden_rows() {
    let base = search_order(0).await;
    assert_eq!(base, ["Zed acme nonce", "pa", "pb"], "name matches first, then by name");
    for hidden in [1, 3, 10] {
        assert_eq!(search_order(hidden).await, base, "order changed with {hidden} hidden rows");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn reads_never_follow_links_to_other_files() {
    let env = setup().await;
    let (pool, lib) = (&env.pool, env.lib.as_ref());
    let seed = seed_canary(&env).await;
    let path = |id: AssetId| async move { lib.root().join(repository::assets::get(pool, id).await.unwrap().relative_path) };
    let (doc, diary) = (path(seed.clamp_doc).await, path(seed.diary).await);
    let (img, photo) = (path(seed.clamp_img).await, path(seed.photo).await);

    std::fs::remove_file(&doc).unwrap();
    std::os::unix::fs::symlink(&diary, &doc).unwrap();
    assert_not_found(ai::read_asset_text(pool, lib, seed.clamp_doc, None).await, "asset", seed.clamp_doc.0);
    std::fs::remove_file(&doc).unwrap();
    std::fs::hard_link(&diary, &doc).unwrap();
    assert_not_found(ai::read_asset_text(pool, lib, seed.clamp_doc, None).await, "asset", seed.clamp_doc.0);

    std::fs::remove_file(&img).unwrap();
    std::os::unix::fs::symlink(&photo, &img).unwrap();
    assert_not_found(ai::read_asset_image(pool, lib, seed.clamp_img).await, "asset", seed.clamp_img.0);
    std::fs::remove_file(&img).unwrap();
    std::fs::hard_link(&photo, &img).unwrap();
    assert_not_found(ai::read_asset_image(pool, lib, seed.clamp_img).await, "asset", seed.clamp_img.0);

    // A link from a directory on the way counts too.
    let obj_dir = doc.parent().unwrap().to_path_buf();
    let moved = obj_dir.with_file_name("moved-away");
    std::fs::remove_file(&doc).unwrap();
    std::fs::write(&doc, b"# Clamp\npublic doc body\n").unwrap();
    std::fs::rename(&obj_dir, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &obj_dir).unwrap();
    assert_not_found(ai::read_asset_text(pool, lib, seed.clamp_doc, None).await, "asset", seed.clamp_doc.0);
    std::fs::remove_file(&obj_dir).unwrap();
    std::fs::rename(&moved, &obj_dir).unwrap();
    assert_eq!(ai::read_asset_text(pool, lib, seed.clamp_doc, None).await.unwrap().text, "# Clamp\npublic doc body\n");
}
