//! Private flag: the `ai_*` views must hide private folders (with their whole
//! subtree), private objects and any asset touching a hidden object.

use std::collections::HashSet;
use std::sync::Arc;

use benchvault_lib::domain::{AssetId, AssetKind, CreateObjectInput, FolderId, ObjectAssetRole, ObjectId};
use benchvault_lib::library::Library;
use benchvault_lib::repository::assets::NewAsset;
use benchvault_lib::{db, repository, service};
use sqlx::SqlitePool;

async fn setup() -> (tempfile::TempDir, SqlitePool, Arc<Library>) {
    let tmp = tempfile::tempdir().unwrap();
    let app_data = tmp.path().to_path_buf();
    let library = Arc::new(Library::new(app_data.clone()));
    library.ensure_dirs().unwrap();
    let pool = db::init_pool(&app_data.join("benchvault.db")).await.unwrap();
    db::run_migrations(&pool).await.unwrap();
    (tmp, pool, library)
}

async fn folder(pool: &SqlitePool, lib: &Library, parent: Option<FolderId>, name: &str) -> FolderId {
    service::folders::create(pool, lib, parent, name).await.unwrap().id
}

async fn object(pool: &SqlitePool, lib: &Library, folder: Option<FolderId>, name: &str) -> ObjectId {
    let input = CreateObjectInput {
        name: name.into(),
        folder_id: folder,
        notes: None,
        source_url: None,
        author: None,
        license: None,
        stl_paths: vec![],
        cover_image_path: None,
    };
    service::objects::create_with_files(pool, lib, input).await.unwrap().id
}

async fn asset(pool: &SqlitePool, name: &str) -> AssetId {
    let new = NewAsset { kind: AssetKind::Other, original_filename: name, mime_type: None };
    let a = repository::assets::allocate(pool, new).await.unwrap();
    repository::assets::finalize(pool, a.id, &format!("test/{}_{name}", a.id.0), 1, None, None)
        .await
        .unwrap();
    a.id
}

async fn attach(pool: &SqlitePool, o: ObjectId, a: AssetId) {
    repository::objects::attach_asset(pool, o, a, ObjectAssetRole::Attachment, 0).await.unwrap();
}

async fn ids(pool: &SqlitePool, sql: &str) -> HashSet<i64> {
    sqlx::query_scalar::<_, i64>(sql).fetch_all(pool).await.unwrap().into_iter().collect()
}

async fn visible_folders(pool: &SqlitePool) -> HashSet<i64> {
    ids(pool, "SELECT id FROM ai_visible_folders").await
}

async fn visible_objects(pool: &SqlitePool) -> HashSet<i64> {
    ids(pool, "SELECT id FROM ai_visible_objects").await
}

async fn visible_assets(pool: &SqlitePool) -> HashSet<i64> {
    ids(pool, "SELECT id FROM ai_visible_assets").await
}

#[tokio::test]
async fn private_folder_hides_nested_subtree_and_objects() {
    let (_tmp, pool, lib) = setup().await;

    let public = folder(&pool, &lib, None, "Public").await;
    let secret = folder(&pool, &lib, Some(public), "Secret").await;
    let child = folder(&pool, &lib, Some(secret), "Child").await;
    let grand = folder(&pool, &lib, Some(child), "Grand").await;
    let public_obj = object(&pool, &lib, Some(public), "Public Obj").await;
    let root_obj = object(&pool, &lib, None, "Root Obj").await;
    let secret_obj = object(&pool, &lib, Some(secret), "Secret Obj").await;
    let child_obj = object(&pool, &lib, Some(child), "Child Obj").await;
    let grand_obj = object(&pool, &lib, Some(grand), "Grand Obj").await;

    let all_folders: HashSet<i64> = [public, secret, child, grand].iter().map(|f| f.0).collect();
    assert_eq!(visible_folders(&pool).await, all_folders, "nothing hidden before the flag");

    let updated = service::folders::set_private(&pool, secret, true).await.unwrap();
    assert!(updated.is_private);
    assert!(!repository::folders::get(&pool, grand).await.unwrap().is_private, "inherited, not copied");

    assert_eq!(visible_folders(&pool).await, HashSet::from([public.0]));
    assert_eq!(visible_objects(&pool).await, HashSet::from([public_obj.0, root_obj.0]));
    for hidden in [secret_obj, child_obj, grand_obj] {
        assert!(!visible_objects(&pool).await.contains(&hidden.0));
    }

    service::folders::set_private(&pool, secret, false).await.unwrap();
    assert_eq!(visible_folders(&pool).await, all_folders);
    assert_eq!(visible_objects(&pool).await.len(), 5);
}

#[tokio::test]
async fn private_object_hidden_while_sibling_visible() {
    let (_tmp, pool, lib) = setup().await;

    let shelf = folder(&pool, &lib, None, "Shelf").await;
    let hidden = object(&pool, &lib, Some(shelf), "Hidden").await;
    let sibling = object(&pool, &lib, Some(shelf), "Sibling").await;

    let updated = service::objects::set_private(&pool, hidden, true).await.unwrap();
    assert!(updated.is_private);

    assert_eq!(visible_objects(&pool).await, HashSet::from([sibling.0]));
    assert!(visible_folders(&pool).await.contains(&shelf.0), "folder itself stays visible");

    let in_folder = repository::objects::list_in_folder(&pool, Some(shelf)).await.unwrap();
    let all = repository::objects::list_all(&pool).await.unwrap();
    for list in [&in_folder, &all] {
        let flag = |id: ObjectId| list.iter().find(|s| s.id == id).unwrap().is_private;
        assert!(flag(hidden));
        assert!(!flag(sibling));
    }
}

#[tokio::test]
async fn asset_visibility_follows_every_owning_object() {
    let (_tmp, pool, lib) = setup().await;

    let public = object(&pool, &lib, None, "Public").await;
    let private = object(&pool, &lib, None, "Private").await;
    service::objects::set_private(&pool, private, true).await.unwrap();

    let shared = asset(&pool, "shared.txt").await;
    let public_only = asset(&pool, "public.txt").await;
    let private_only = asset(&pool, "private.txt").await;
    let orphan = asset(&pool, "orphan.txt").await;
    attach(&pool, public, shared).await;
    attach(&pool, private, shared).await;
    attach(&pool, public, public_only).await;
    attach(&pool, private, private_only).await;

    let visible = visible_assets(&pool).await;
    assert!(visible.contains(&public_only.0));
    assert!(!visible.contains(&shared.0), "one hidden owner hides the asset");
    assert!(!visible.contains(&private_only.0));
    assert!(!visible.contains(&orphan.0), "unattached assets are denied by default");
}

#[tokio::test]
async fn deleting_private_folder_keeps_former_children_private() {
    let (_tmp, pool, lib) = setup().await;

    let vault = folder(&pool, &lib, None, "Vault").await;
    let inner = folder(&pool, &lib, Some(vault), "Inner").await;
    let loose = object(&pool, &lib, Some(vault), "Loose").await;
    let deep = object(&pool, &lib, Some(inner), "Deep").await;
    service::folders::set_private(&pool, vault, true).await.unwrap();

    service::folders::delete(&pool, &lib, vault).await.unwrap();

    let inner_row = repository::folders::get(&pool, inner).await.unwrap();
    assert_eq!(inner_row.parent_id, None, "reparented to root");
    assert!(inner_row.is_private);
    let loose_row = repository::objects::get_basic(&pool, loose).await.unwrap();
    assert_eq!(loose_row.folder_id, None);
    assert!(loose_row.is_private);

    assert!(!visible_folders(&pool).await.contains(&inner.0));
    let objs = visible_objects(&pool).await;
    assert!(!objs.contains(&loose.0));
    assert!(!objs.contains(&deep.0), "grandchild stays hidden under the now-private child");
}

#[tokio::test]
async fn deleting_folder_with_private_ancestor_marks_children_private() {
    let (_tmp, pool, lib) = setup().await;

    let outer = folder(&pool, &lib, None, "Outer").await;
    let mid = folder(&pool, &lib, Some(outer), "Mid").await;
    let kid = folder(&pool, &lib, Some(mid), "Kid").await;
    let obj = object(&pool, &lib, Some(mid), "Obj").await;
    service::folders::set_private(&pool, outer, true).await.unwrap();

    service::folders::delete(&pool, &lib, mid).await.unwrap();

    assert!(repository::folders::get(&pool, kid).await.unwrap().is_private);
    assert!(repository::objects::get_basic(&pool, obj).await.unwrap().is_private);
    assert!(!visible_folders(&pool).await.contains(&kid.0));
    assert!(!visible_objects(&pool).await.contains(&obj.0));
}

#[tokio::test]
async fn deleting_public_folder_leaves_children_public() {
    let (_tmp, pool, lib) = setup().await;

    let open = folder(&pool, &lib, None, "Open").await;
    let kid = folder(&pool, &lib, Some(open), "Kid").await;
    let obj = object(&pool, &lib, Some(open), "Obj").await;

    service::folders::delete(&pool, &lib, open).await.unwrap();

    assert!(!repository::folders::get(&pool, kid).await.unwrap().is_private);
    assert!(!repository::objects::get_basic(&pool, obj).await.unwrap().is_private);
    assert!(visible_folders(&pool).await.contains(&kid.0));
    assert!(visible_objects(&pool).await.contains(&obj.0));
}

#[tokio::test]
async fn is_effectively_private_covers_descendants() {
    let (_tmp, pool, lib) = setup().await;

    let top = folder(&pool, &lib, None, "Top").await;
    let mid = folder(&pool, &lib, Some(top), "Mid").await;
    let leaf = folder(&pool, &lib, Some(mid), "Leaf").await;
    let other = folder(&pool, &lib, None, "Other").await;
    service::folders::set_private(&pool, top, true).await.unwrap();

    for f in [top, mid, leaf] {
        assert!(repository::folders::is_effectively_private(&pool, f).await.unwrap());
    }
    assert!(!repository::folders::is_effectively_private(&pool, other).await.unwrap());

    service::folders::set_private(&pool, top, false).await.unwrap();
    assert!(!repository::folders::is_effectively_private(&pool, leaf).await.unwrap());
}

#[tokio::test]
async fn migration_upgrades_existing_db_with_data() {
    let tmp = tempfile::tempdir().unwrap();
    let pool = db::init_pool(&tmp.path().join("benchvault.db")).await.unwrap();

    // Apply only the migrations that predate the private flag.
    let old_dir = tmp.path().join("old_migrations");
    std::fs::create_dir_all(&old_dir).unwrap();
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    for entry in std::fs::read_dir(&src).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        if name.ends_with(".sql") && name.as_str() < "0012" {
            std::fs::copy(&path, old_dir.join(&name)).unwrap();
        }
    }
    sqlx::migrate::Migrator::new(old_dir.as_path()).await.unwrap().run(&pool).await.unwrap();

    sqlx::query(
        "INSERT INTO folders (id, parent_id, name, dir_name, created_at, updated_at) VALUES
           (1, NULL, 'Old Folder', 'Old Folder', 0, 0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO objects (id, folder_id, name, dir_name, created_at, updated_at) VALUES
           (1, 1, 'Old Object', 'Old Object', 0, 0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;

    // Reopen like an upgraded app would; pooled connections with a pre-ALTER schema confuse sqlx.
    let pool = db::init_pool(&tmp.path().join("benchvault.db")).await.unwrap();
    db::run_migrations(&pool).await.unwrap();

    assert!(!repository::folders::get(&pool, FolderId(1)).await.unwrap().is_private);
    assert!(!repository::objects::get_basic(&pool, ObjectId(1)).await.unwrap().is_private);
    assert_eq!(visible_folders(&pool).await, HashSet::from([1]));
    assert_eq!(visible_objects(&pool).await, HashSet::from([1]));
}
