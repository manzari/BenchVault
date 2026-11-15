//! Folders and object directories moved or renamed on disk (outside the app) must keep their
//! rows, files and privacy instead of splitting into a stale old copy and a new one.

mod common;

use std::path::{Path, PathBuf};

use benchvault_lib::domain::{AssetId, FolderId, ObjectId};
use benchvault_lib::jobs::watcher;
use benchvault_lib::service::{self, ai};
use benchvault_lib::repository;
use common::Env;
use sqlx::Row;

async fn doc(env: &Env, object: ObjectId, name: &str, body: &str) -> AssetId {
    service::files::add_doc(&env.pool, &env.lib, object, &env.file(name, body.as_bytes()))
        .await
        .unwrap()
        .id
}

async fn rel(env: &Env, asset: AssetId) -> String {
    repository::assets::get(&env.pool, asset).await.unwrap().relative_path
}

async fn folder_dir(env: &Env, id: FolderId) -> PathBuf {
    let chain = repository::folders::dir_chain(&env.pool, id).await.unwrap();
    env.lib.root().join(chain.iter().collect::<PathBuf>())
}

async fn object_dir(env: &Env, id: ObjectId) -> PathBuf {
    let o = repository::objects::get_basic(&env.pool, id).await.unwrap();
    let base = match o.folder_id {
        Some(f) => folder_dir(env, f).await,
        None => env.lib.root().to_path_buf(),
    };
    base.join(repository::objects::get_dir_name(&env.pool, id).await.unwrap().unwrap())
}

async fn count(env: &Env, table: &str) -> i64 {
    sqlx::query(&format!("SELECT count(*) AS n FROM {table} WHERE deleted_at IS NULL"))
        .fetch_one(&env.pool)
        .await
        .unwrap()
        .get("n")
}

/// Every tracked asset points at a file that exists.
async fn assert_no_broken_paths(env: &Env) {
    for (_, p) in repository::assets::list_active_paths(&env.pool).await.unwrap() {
        assert!(env.lib.absolute(Path::new(&p)).is_file(), "broken path: {p}");
    }
}

#[tokio::test]
async fn object_dir_moved_into_another_folder_keeps_its_row() {
    let env = common::setup().await;
    let diy = env.folder(None, "DIY Parts").await;
    let fashion = env.folder(None, "Fashion").await;
    let shirts = env.object(Some(diy), "Tshirts", Some("stamp")).await;
    let a = doc(&env, shirts, "readme.md", "stamp readme").await;
    let b = doc(&env, shirts, "todo.txt", "stamp todo").await;
    let before = (count(&env, "objects").await, count(&env, "folders").await);

    let old = object_dir(&env, shirts).await;
    std::fs::rename(&old, folder_dir(&env, fashion).await.join("Tshirts")).unwrap();
    std::fs::write(folder_dir(&env, fashion).await.join("Tshirts/new.txt"), b"brand new").unwrap();

    assert!(watcher::reconcile(&env.pool, &env.lib).await.unwrap() > 0);

    let o = repository::objects::get_basic(&env.pool, shirts).await.unwrap();
    assert_eq!(o.folder_id, Some(fashion));
    assert_eq!(o.notes.as_deref(), Some("stamp notes about the clamp"));
    assert_eq!((count(&env, "objects").await, count(&env, "folders").await), before);
    assert_eq!(rel(&env, a).await, "Fashion/Tshirts/readme.md");
    assert_eq!(rel(&env, b).await, "Fashion/Tshirts/todo.txt");
    let owned = repository::objects::asset_ids_for_object(&env.pool, shirts).await.unwrap();
    assert_eq!(owned.len(), 3, "old files and the new one share the object");
    assert_no_broken_paths(&env).await;
    assert_eq!(watcher::reconcile(&env.pool, &env.lib).await.unwrap(), 0);
}

#[tokio::test]
async fn folder_renamed_and_moved_under_a_new_dir_keeps_its_subtree() {
    let env = common::setup().await;
    let wall = env.folder(None, "Honeycomb Wall").await;
    let hooks = env.object(Some(wall), "Hooks", Some("hook")).await;
    let shelves = env.object(Some(wall), "Shelves", None).await;
    let a = doc(&env, hooks, "hook.md", "hook body").await;
    let b = doc(&env, shelves, "shelf.md", "shelf body").await;

    let dest = env.lib.root().join("Storage");
    std::fs::create_dir_all(&dest).unwrap();
    std::fs::rename(folder_dir(&env, wall).await, dest.join("Wall")).unwrap();

    watcher::reconcile(&env.pool, &env.lib).await.unwrap();

    let f = repository::folders::get(&env.pool, wall).await.unwrap();
    assert_eq!(f.name, "Wall");
    let parent = repository::folders::get(&env.pool, f.parent_id.expect("reparented")).await.unwrap();
    assert_eq!(parent.name, "Storage");
    assert_eq!(count(&env, "folders").await, 2);
    assert_eq!(count(&env, "objects").await, 2);
    for o in [hooks, shelves] {
        assert_eq!(repository::objects::get_basic(&env.pool, o).await.unwrap().folder_id, Some(wall));
    }
    assert_eq!(rel(&env, a).await, "Storage/Wall/Hooks/hook.md");
    assert_eq!(rel(&env, b).await, "Storage/Wall/Shelves/shelf.md");
    assert_no_broken_paths(&env).await;
}

#[tokio::test]
async fn private_object_moved_out_of_its_private_folder_stays_hidden() {
    let env = common::setup().await;
    let vault = env.folder(None, "Vault").await;
    repository::folders::set_private(&env.pool, vault, true).await.unwrap();
    let secret = env.object(Some(vault), "Secret", None).await;
    let a = doc(&env, secret, "secret.md", "hidden body").await;
    assert!(ai::get_object(&env.pool, secret).await.is_err());

    std::fs::rename(object_dir(&env, secret).await, env.lib.root().join("Secret")).unwrap();
    watcher::reconcile(&env.pool, &env.lib).await.unwrap();

    let o = repository::objects::get_basic(&env.pool, secret).await.unwrap();
    assert_eq!(o.folder_id, None);
    assert!(o.is_private, "inherited privacy must survive the move");
    assert!(ai::get_object(&env.pool, secret).await.is_err());
    assert!(ai::get_asset(&env.pool, a).await.is_err());
    assert_eq!(count(&env, "objects").await, 1);
}

/// The state the old sweep left behind: a duplicate object already exists at the new
/// location holding only the files that were new, while the original keeps dead paths.
#[tokio::test]
async fn split_object_left_by_an_earlier_sweep_is_merged_back() {
    let env = common::setup().await;
    let diy = env.folder(None, "DIY Parts").await;
    let fashion = env.folder(None, "Fashion").await;
    let shirts = env.object(Some(diy), "Tshirts", Some("stamp")).await;
    let tag = env.tag("printed", &[("object", shirts.0)]).await;
    let a = doc(&env, shirts, "readme.md", "stamp readme").await;
    let gone = doc(&env, shirts, "old.txt", "deleted meanwhile").await;

    let new_dir = folder_dir(&env, fashion).await.join("Tshirts");
    std::fs::rename(object_dir(&env, shirts).await, &new_dir).unwrap();
    std::fs::remove_file(new_dir.join("old.txt")).unwrap();
    let dup = repository::objects::create(&env.pool, Some(fashion), "Tshirts", "Tshirts").await.unwrap().id;
    std::fs::write(new_dir.join("new.txt"), b"brand new").unwrap();
    service::files::attach_existing_attachment(
        &env.pool,
        &env.lib,
        dup,
        &new_dir.join("new.txt"),
        benchvault_lib::domain::AssetKind::Text,
        benchvault_lib::domain::ObjectAssetRole::Document,
    )
    .await
    .unwrap();

    watcher::reconcile(&env.pool, &env.lib).await.unwrap();

    assert_eq!(count(&env, "objects").await, 1, "the stale original is gone");
    let o = repository::objects::get_basic(&env.pool, dup).await.unwrap();
    assert_eq!(o.notes.as_deref(), Some("stamp notes about the clamp"), "user data carried over");
    let full = repository::objects::get_full(&env.pool, dup).await.unwrap();
    assert!(full.tags.iter().any(|t| t.id == tag));
    assert_eq!(rel(&env, a).await, "Fashion/Tshirts/readme.md");
    assert!(repository::assets::get(&env.pool, gone).await.is_err(), "vanished file dropped");
    assert_eq!(repository::objects::asset_ids_for_object(&env.pool, dup).await.unwrap().len(), 2);
    assert_no_broken_paths(&env).await;
    assert_eq!(watcher::reconcile(&env.pool, &env.lib).await.unwrap(), 0);
}

#[tokio::test]
async fn object_whose_files_were_deleted_is_kept_but_emptied() {
    let env = common::setup().await;
    let o = env.object(None, "Lonely", Some("keep")).await;
    doc(&env, o, "a.md", "only file").await;
    std::fs::remove_dir_all(object_dir(&env, o).await).unwrap();

    assert_eq!(watcher::reconcile(&env.pool, &env.lib).await.unwrap(), 1);
    assert_eq!(count(&env, "objects").await, 1);
    assert_eq!(count(&env, "assets").await, 0);
}

#[tokio::test]
async fn copy_of_a_tracked_file_is_still_deduped() {
    let env = common::setup().await;
    let a = env.object(None, "A", None).await;
    let b = env.object(None, "B", None).await;
    let asset = doc(&env, a, "same.md", "identical").await;
    std::fs::write(object_dir(&env, b).await.join("copy.md"), b"identical").unwrap();

    assert_eq!(watcher::reconcile(&env.pool, &env.lib).await.unwrap(), 0);
    assert_eq!(rel(&env, asset).await, "A/same.md");
}

#[tokio::test]
async fn live_directory_rename_moves_the_row() {
    let env = common::setup().await;
    let diy = env.folder(None, "DIY Parts").await;
    let fashion = env.folder(None, "Fashion").await;
    let shoe = env.object(Some(diy), "Shoe", None).await;
    let a = doc(&env, shoe, "shoe.md", "shoe body").await;

    let from = object_dir(&env, shoe).await;
    let to = folder_dir(&env, fashion).await.join("Hoof Shoe");
    std::fs::rename(&from, &to).unwrap();
    assert!(watcher::on_rename(&env.pool, &env.lib, &from, &to).await.unwrap());

    let o = repository::objects::get_basic(&env.pool, shoe).await.unwrap();
    assert_eq!((o.folder_id, o.name.as_str()), (Some(fashion), "Hoof Shoe"));
    assert_eq!(rel(&env, a).await, "Fashion/Hoof Shoe/shoe.md");
    assert_eq!(count(&env, "objects").await, 1);
    assert_eq!(watcher::reconcile(&env.pool, &env.lib).await.unwrap(), 0);
}
