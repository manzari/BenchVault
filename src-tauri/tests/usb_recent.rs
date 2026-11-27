//! USB mirror: the library tree plus a `Recent/` dir holding copies of the gcodes
//! of the 30 most recently updated objects.

mod common;

use std::collections::BTreeSet;
use std::path::Path;

use benchvault_lib::domain::{AssetId, FolderId, ObjectId, SyncReport};
use benchvault_lib::jobs::watcher;
use benchvault_lib::{repository, service};
use common::Env;

async fn mirror(env: &Env, usb: &Path) -> SyncReport {
    let report = service::usb::mirror_to(&env.pool, &env.lib, usb, false, |_, _| {})
        .await
        .unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    report
}

fn changes(r: &SyncReport) -> (u32, u32, u32) {
    (r.copied, r.updated, r.deleted)
}

/// Every file under `root` as a sorted `/`-separated relative path.
fn tree(root: &Path) -> BTreeSet<String> {
    fn walk(dir: &Path, root: &Path, out: &mut BTreeSet<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, root, out);
            } else {
                out.insert(path.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/"));
            }
        }
    }
    let mut out = BTreeSet::new();
    walk(root, root, &mut out);
    out
}

async fn set_updated(env: &Env, id: ObjectId, ts: i64) {
    sqlx::query("UPDATE objects SET updated_at = ? WHERE id = ?")
        .bind(ts)
        .bind(id.0)
        .execute(&env.pool)
        .await
        .unwrap();
}

/// Object with one gcode `file` holding `body`; returns the object and the asset's library path.
async fn gcode_object(
    env: &Env,
    folder: Option<FolderId>,
    name: &str,
    file: &str,
    body: &str,
    updated_at: i64,
) -> (ObjectId, AssetId, String) {
    let id = env.object(folder, name, None).await;
    let asset = service::files::add_gcode(&env.pool, &env.lib, id, &env.file(file, body.as_bytes()))
        .await
        .unwrap()
        .0;
    set_updated(env, id, updated_at).await;
    (id, asset.id, asset.relative_path)
}

#[tokio::test]
async fn recent_holds_the_30_most_recently_updated_objects() {
    let env = common::setup().await;
    let usb = tempfile::tempdir().unwrap();
    let printer = env.folder(None, "Printer").await;
    let parts = env.folder(Some(printer), "Parts").await;

    // Files the app never wrote must survive every sync, even inside Recent/.
    std::fs::create_dir_all(usb.path().join("Recent")).unwrap();
    std::fs::write(usb.path().join("Recent/mine.txt"), b"stranger").unwrap();
    std::fs::write(usb.path().join("keep.gcode"), b"stranger").unwrap();
    let strangers = ["Recent/mine.txt".to_string(), "keep.gcode".to_string()];

    let mut objects = Vec::new();
    for i in 1..=32 {
        let name = format!("Part {i:02}");
        let file = format!("part_{i:02}.gcode");
        objects.push(gcode_object(&env, Some(parts), &name, &file, &format!("; {name}\nG28\n"), 1000 + i).await);
    }
    let in_tree = |i: usize| objects[i - 1].2.clone();
    let in_recent = |i: usize| format!("Recent/Part {i:02}/part_{i:02}.gcode");
    assert_eq!(in_tree(1), "Printer/Parts/Part 01/part_01.gcode");

    let expect = |recent: &[usize], exported: &[usize]| -> BTreeSet<String> {
        strangers
            .iter()
            .cloned()
            .chain(exported.iter().map(|&i| in_tree(i)))
            .chain(recent.iter().map(|&i| in_recent(i)))
            .collect()
    };
    let all: Vec<usize> = (1..=32).collect();

    // First sync: the whole tree, and the 30 newest objects again under Recent/.
    let report = mirror(&env, usb.path()).await;
    assert_eq!(changes(&report), (62, 0, 0));
    assert_eq!(tree(usb.path()), expect(&all[2..], &all));
    assert_eq!(std::fs::read(usb.path().join(in_recent(32))).unwrap(), b"; Part 32\nG28\n");

    // Nothing changed, nothing copied.
    assert_eq!(changes(&mirror(&env, usb.path()).await), (0, 0, 0));

    // The oldest object is touched: it enters Recent/, the 30th leaves.
    set_updated(&env, objects[0].0, 5000).await;
    assert_eq!(changes(&mirror(&env, usb.path()).await), (1, 0, 1));
    let recent: Vec<usize> = [1].into_iter().chain(4..=32).collect();
    assert_eq!(tree(usb.path()), expect(&recent, &all));
    assert!(!usb.path().join("Recent/Part 03").exists(), "emptied project dir is pruned");

    // A gcode taken off the USB leaves both places; the next object moves up.
    service::usb::set_export_flag(&env.pool, objects[31].1, false).await.unwrap();
    assert_eq!(changes(&mirror(&env, usb.path()).await), (1, 0, 2));
    let recent: Vec<usize> = [1].into_iter().chain(3..=31).collect();
    assert_eq!(tree(usb.path()), expect(&recent, &all[..31]));

    // A re-sliced gcode is refreshed in the tree and in Recent/.
    let (rel, resliced) = (in_tree(31), b"; Part 31 resliced\nG28\nG1 X5\n");
    std::fs::write(env.lib.root().join(&rel), resliced).unwrap();
    repository::assets::update_size_sha(&env.pool, objects[30].1, resliced.len() as i64, None).await.unwrap();
    assert_eq!(changes(&mirror(&env, usb.path()).await), (0, 2, 0));
    for path in [rel, in_recent(31)] {
        assert_eq!(std::fs::read(usb.path().join(path)).unwrap(), resliced);
    }
    assert_eq!(changes(&mirror(&env, usb.path()).await), (0, 0, 0));
}

#[tokio::test]
async fn recent_keeps_colliding_names_apart() {
    let env = common::setup().await;
    let usb = tempfile::tempdir().unwrap();
    let a = env.folder(None, "A").await;
    let b = env.folder(None, "B").await;
    // A library folder that would land in the same directory as Recent/ on FAT.
    let taken = env.folder(None, "recent").await;

    let (first, _, first_rel) = gcode_object(&env, Some(a), "Widget", "widget.gcode", "; first\n", 10).await;
    let (second, _, second_rel) = gcode_object(&env, Some(b), "Widget", "widget.gcode", "; second\n", 20).await;
    let (_, _, thing_rel) = gcode_object(&env, Some(taken), "Thing", "thing.gcode", "; thing\n", 30).await;
    assert_eq!(thing_rel, "recent/Thing/thing.gcode");

    // A second gcode of the same name in a sub-directory of the first Widget.
    let sub = env.lib.root().join("A/Widget/v2");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(sub.join("widget.gcode"), b"; nested\n").unwrap();
    assert_eq!(watcher::reconcile(&env.pool, &env.lib).await.unwrap(), 1);
    let nested_rel = "A/Widget/v2/widget.gcode";
    let nested = repository::assets::find_by_relative_path(&env.pool, nested_rel).await.unwrap().unwrap();

    mirror(&env, usb.path()).await;
    let expected: BTreeSet<String> = [
        first_rel,
        second_rel,
        thing_rel,
        nested_rel.to_string(),
        "Recent 2/Thing/thing.gcode".to_string(),
        "Recent 2/Widget/widget.gcode".to_string(),
        format!("Recent 2/Widget/widget_{}.gcode", nested.id.0),
        format!("Recent 2/Widget__{}/widget.gcode", second.0),
    ]
    .into_iter()
    .collect();
    assert_eq!(tree(usb.path()), expected);
    assert!(first.0 < second.0);
    let read = |p: &str| std::fs::read_to_string(usb.path().join(p)).unwrap();
    assert_eq!(read("Recent 2/Widget/widget.gcode"), "; first\n");
    assert_eq!(read(&format!("Recent 2/Widget/widget_{}.gcode", nested.id.0)), "; nested\n");
    assert_eq!(read(&format!("Recent 2/Widget__{}/widget.gcode", second.0)), "; second\n");
}

#[tokio::test]
async fn recent_path_taken_over_by_another_object_gets_its_content() {
    let env = common::setup().await;
    let usb = tempfile::tempdir().unwrap();
    let a = env.folder(None, "A").await;
    let b = env.folder(None, "B").await;
    // Same object name, file name and size, so only the asset id tells them apart.
    let (_, first, _) = gcode_object(&env, Some(a), "Widget", "widget.gcode", "; one\n", 10).await;
    let (_, second, _) = gcode_object(&env, Some(b), "Widget", "widget.gcode", "; two\n", 10).await;
    let recent = usb.path().join("Recent/Widget/widget.gcode");

    service::usb::set_export_flag(&env.pool, second, false).await.unwrap();
    mirror(&env, usb.path()).await;
    assert_eq!(std::fs::read_to_string(&recent).unwrap(), "; one\n");

    service::usb::set_export_flag(&env.pool, first, false).await.unwrap();
    service::usb::set_export_flag(&env.pool, second, true).await.unwrap();
    mirror(&env, usb.path()).await;
    assert_eq!(std::fs::read_to_string(&recent).unwrap(), "; two\n");
    assert_eq!(
        tree(usb.path()),
        ["B/Widget/widget.gcode", "Recent/Widget/widget.gcode"].map(String::from).into_iter().collect()
    );
}
