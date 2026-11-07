//! MCP write tools over real HTTP: access gating, the effect of every tool, and the privacy
//! threats (hidden ids, library paths, hash dedupe, sibling names, moves, credentials, hygiene).

mod common;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use benchvault_lib::commands::mcp::sync_server;
use benchvault_lib::domain::{AssetId, FolderId, ObjectAssetRole, ObjectId};
use benchvault_lib::jobs::watcher;
use benchvault_lib::mcp::McpController;
use benchvault_lib::service::ai;
use benchvault_lib::service::mcp_settings::{self, McpAccess};
use benchvault_lib::{repository, service};
use common::mcp::{
    all_tools, counting_controller, error_shape, ids, Probe, Session, MISSING, READ_TOOLS, TOKEN,
    WRITE_TOOLS,
};
use common::{png, seed_canary, setup, Env, Seed, CANARY};
use serde_json::{json, Value};

const STL: &[u8] = b"solid t\n facet normal 0 0 1\n  outer loop\n   vertex 0 0 0\n   vertex 1 0 0\n   \
vertex 0 1 0\n  endloop\n endfacet\nendsolid t\n";
const TABLES: [&str; 11] = [
    "folders", "objects", "assets", "object_assets", "tags", "entity_tags", "entity_links",
    "gcode_metadata", "mesh_metadata", "app_settings", "search_index",
];

/// A running write-enabled server plus a session, a probe over every response and a folder for
/// source files that lies outside the app data directory.
struct H {
    env: Env,
    mcp: McpController,
    notified: Arc<AtomicUsize>,
    s: Session,
    p: Probe,
    outside: tempfile::TempDir,
}

impl H {
    async fn start(env: Env) -> Self {
        let (mcp, notified) = counting_controller(&env, true);
        let port = mcp.start(0, TOKEN).await.unwrap().port();
        let mut s = Session::new(port, TOKEN);
        s.initialize().await;
        let outside = tempfile::tempdir().unwrap();
        let mut p = Probe::new(&env);
        p.forbidden_paths.push(outside.path().display().to_string());
        p.forbidden_strings.push(TOKEN.to_string());
        Self { env, mcp, notified, s, p, outside }
    }

    fn pool(&self) -> &sqlx::SqlitePool {
        &self.env.pool
    }

    fn notified(&self) -> usize {
        self.notified.load(Ordering::SeqCst)
    }

    /// A successful write: probe-checked, notifier fired exactly once. Returns structuredContent.
    async fn ok(&mut self, tool: &str, args: Value) -> Value {
        let before = self.notified();
        let (raw, res) = self.s.call(tool, args.clone()).await;
        self.p.check(&format!("{tool}({args})"), &raw);
        assert_ne!(res["isError"], true, "{tool}({args}): {res}");
        assert_eq!(self.notified(), before + 1, "{tool} did not notify exactly once");
        res["structuredContent"].clone()
    }

    /// A failed call: probe-checked, nothing notified. Returns the result and its error text.
    async fn fail(&mut self, tool: &str, args: Value) -> (Value, String) {
        let before = self.notified();
        let (raw, res) = self.s.call(tool, args.clone()).await;
        self.p.check(&format!("{tool}({args})"), &raw);
        assert_eq!(res["isError"], true, "{tool}({args}) should fail: {res}");
        assert_eq!(self.notified(), before, "{tool} notified on failure");
        let text = res["content"][0]["text"].as_str().unwrap().to_string();
        (res, text)
    }

    /// Any read call, probe-checked.
    async fn read(&mut self, tool: &str, args: Value) -> Value {
        let before = self.notified();
        let (raw, res) = self.s.call(tool, args.clone()).await;
        self.p.check(&format!("{tool}({args})"), &raw);
        assert_eq!(self.notified(), before, "read tool {tool} notified");
        res
    }

    fn outside_file(&self, rel: &str, bytes: &[u8]) -> PathBuf {
        let p = self.outside.path().join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, bytes).unwrap();
        p
    }

    async fn rel_path(&self, asset: i64) -> String {
        repository::assets::get(self.pool(), AssetId(asset)).await.unwrap().relative_path
    }

    async fn dir_name(&self, table: &str, id: i64) -> String {
        sqlx::query_scalar(&format!("SELECT dir_name FROM {table} WHERE id = ?"))
            .bind(id)
            .fetch_one(self.pool())
            .await
            .unwrap()
    }
}

fn id_of(v: &Value) -> i64 {
    v["id"].as_i64().unwrap_or_else(|| panic!("no id in {v}"))
}

fn path_arg(p: &Path) -> Value {
    Value::String(p.display().to_string())
}

/// A tag without a color (NULL reads back as an empty string).
fn uncolored(tag: &Value) -> bool {
    tag["color"].is_null() || tag["color"] == ""
}

/// `v` with the given top-level fields nulled, to compare shapes and the remaining values.
fn masked(v: &Value, fields: &[&str]) -> Value {
    let mut v = v.clone();
    for f in fields {
        assert!(v.get(*f).is_some(), "missing {f} in {v}");
        v[*f] = Value::Null;
    }
    v
}

/// Every row of the tables that matter plus every directory and file under the library root.
async fn snapshot(env: &Env) -> Vec<String> {
    let mut out = Vec::new();
    for table in TABLES {
        let cols: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info(?)")
            .bind(table)
            .fetch_all(&env.pool)
            .await
            .unwrap();
        assert!(!cols.is_empty(), "{table}");
        let expr = cols.iter().map(|c| format!("quote(\"{c}\")")).collect::<Vec<_>>().join(" || '|' || ");
        let rows: Vec<String> = sqlx::query_scalar(&format!("SELECT {expr} FROM {table} ORDER BY rowid"))
            .fetch_all(&env.pool)
            .await
            .unwrap();
        out.extend(rows.into_iter().map(|r| format!("{table}: {r}")));
    }
    let mut files = Vec::new();
    walk(env.lib.root(), env.lib.root(), &mut files);
    files.sort();
    out.extend(files);
    out
}

fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        let rel = p.strip_prefix(root).unwrap().display().to_string();
        if e.file_type().unwrap().is_dir() {
            out.push(format!("dir {rel}"));
            walk(root, &p, out);
        } else {
            out.push(format!("file {rel} {}", String::from_utf8_lossy(&std::fs::read(&p).unwrap_or_default())));
        }
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_tools_follow_the_access_setting() {
    let env = setup().await;
    let pool = &env.pool;
    let (mcp, notified) = counting_controller(&env, false);
    let port = free_port();
    mcp_settings::set_port(pool, port as i64).await.unwrap();
    mcp_settings::set_enabled(pool, true).await.unwrap();
    let st = sync_server(pool, &mcp).await.unwrap();
    assert_eq!(st.access, McpAccess::Read);
    let mut s = Session::new(port, st.token.as_deref().unwrap());
    s.initialize().await;
    let folders = || async { ids(&env, "folders").await.len() };

    assert_eq!(s.tool_names().await, READ_TOOLS);
    let (_, reply) = s.call_raw("create_folder", json!({"name": "Nope"})).await;
    assert_eq!(reply["error"]["code"], -32602, "{reply}");
    assert!(reply["result"].is_null(), "{reply}");
    assert_eq!((folders().await, notified.load(Ordering::SeqCst)), (0, 0));

    mcp_settings::set_access(pool, McpAccess::Write).await.unwrap();
    sync_server(pool, &mcp).await.unwrap();
    assert_eq!(s.tool_names().await, all_tools());
    let destructive = ["rename_folder", "update_object", "remove_tag", "write_doc"];
    let open_world = ["add_file_from_path", "import_from_url"];
    for t in s.tools().await {
        let name = t["name"].as_str().unwrap();
        let a = &t["annotations"];
        assert_eq!(t["inputSchema"]["type"], "object", "{name}");
        if READ_TOOLS.contains(&name) {
            assert_eq!(a["readOnlyHint"], true, "{name}");
            continue;
        }
        assert!(WRITE_TOOLS.contains(&name), "{name}");
        assert_eq!(a["readOnlyHint"], false, "{name}");
        assert_eq!(a["destructiveHint"], destructive.contains(&name), "{name}");
        assert_eq!(a["openWorldHint"], open_world.contains(&name), "{name}");
        assert_eq!(t["inputSchema"]["additionalProperties"], false, "{name} must reject unknown fields");
        let d = t["description"].as_str().unwrap();
        assert!(d.contains("enabled write access") && d.contains("nothing can be deleted"), "{name}: {d}");
    }
    let add = s.tools().await.into_iter().find(|t| t["name"] == "add_file_from_path").unwrap();
    let d = add["description"].as_str().unwrap();
    assert!(d.contains("from the user's computer") && d.contains("reads that file"), "{d}");

    let (_, res) = s.call("create_folder", json!({"name": "Made", "bogus": 1})).await;
    assert_eq!(res["isError"], true, "unknown fields are rejected: {res}");
    let (_, res) = s.call("create_folder", json!({"name": "Made"})).await;
    assert_ne!(res["isError"], true, "{res}");
    assert_eq!((folders().await, notified.load(Ordering::SeqCst)), (1, 1));

    mcp_settings::set_access(pool, McpAccess::Read).await.unwrap();
    sync_server(pool, &mcp).await.unwrap();
    assert_eq!(s.tool_names().await, READ_TOOLS);
    for tool in WRITE_TOOLS {
        let (_, reply) = s.call_raw(tool, json!({})).await;
        assert_eq!(reply["error"]["code"], -32602, "{tool}: {reply}");
    }
    assert_eq!((folders().await, notified.load(Ordering::SeqCst)), (1, 1));
    mcp.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_write_tool_changes_db_and_disk() {
    let env = setup().await;
    let mut h = H::start(env).await;
    let root = h.env.lib.root().to_path_buf();

    let ws = h.ok("create_folder", json!({"name": "  Workshop "})).await;
    assert_eq!((ws["name"].as_str(), ws["path"].as_str(), ws["object_count"].as_i64()), (Some("Workshop"), Some("Workshop"), Some(0)));
    assert!(ws["parent_id"].is_null());
    let ws_id = id_of(&ws);
    assert!(root.join("Workshop").is_dir());
    let jigs = h.ok("create_folder", json!({"parent_id": ws_id, "name": "Jigs"})).await;
    let jigs_id = id_of(&jigs);
    assert_eq!((jigs["path"].as_str(), jigs["parent_id"].as_i64()), (Some("Workshop/Jigs"), Some(ws_id)));
    assert_eq!(repository::folders::get(h.pool(), FolderId(jigs_id)).await.unwrap().parent_id, Some(FolderId(ws_id)));
    assert!(root.join("Workshop/Jigs").is_dir());

    let o = h
        .ok("create_object", json!({"folder_id": jigs_id, "name": "Clamp", "notes": "first notes",
            "source_url": "https://example.com/clamp", "author": "Ada", "license": "MIT"}))
        .await;
    let clamp = id_of(&o);
    assert_eq!((o["name"].as_str(), o["folder_id"].as_i64(), o["notes"].as_str()), (Some("Clamp"), Some(jigs_id), Some("first notes")));
    assert_eq!((o["author"].as_str(), o["license"].as_str()), (Some("Ada"), Some("MIT")));
    assert_eq!((o["assets"].as_array().unwrap().len(), o["tags"].as_array().unwrap().len()), (0, 0));
    let row = repository::objects::get_basic(h.pool(), ObjectId(clamp)).await.unwrap();
    assert_eq!((row.name.as_str(), row.source_url.as_deref(), row.is_private), ("Clamp", Some("https://example.com/clamp"), false));
    assert!(root.join("Workshop/Jigs/Clamp").is_dir());

    let files: Vec<(&str, Vec<u8>, &str, &str)> = vec![
        ("clamp.stl", STL.to_vec(), "stl", "stl_part"),
        ("clamp.gcode", b"; generated by PrusaSlicer 2.7.0\nG28\nG1 X1\n".to_vec(), "gcode", "gcode"),
        ("clamp.scad", b"cube(10);\n".to_vec(), "scad", "scad"),
        ("notes.md", b"# Notes\n".to_vec(), "markdown", "document"),
        ("readme.txt", b"plain readme".to_vec(), "text", "document"),
        ("photo.png", png("pixels"), "image", "attachment"),
        ("gen.py", b"import cadquery as cq\nresult = cq.Workplane().box(1, 1, 1)\n".to_vec(), "cadquery", "scad"),
        ("model.f3d", b"f3d bytes".to_vec(), "cad", "attachment"),
    ];
    let mut asset_of: HashMap<&str, i64> = HashMap::new();
    for (name, bytes, kind, role) in &files {
        let src = h.outside_file(name, bytes);
        let r = h.ok("add_file_from_path", json!({"object_id": clamp, "path": path_arg(&src)})).await;
        let aid = r["asset_id"].as_i64().unwrap();
        let entry = r["object"]["assets"].as_array().unwrap().iter().find(|a| a["id"] == aid).cloned();
        let entry = entry.unwrap_or_else(|| panic!("{name} missing from {r}"));
        assert_eq!((entry["kind"].as_str(), entry["role"].as_str(), entry["filename"].as_str()), (Some(*kind), Some(*role), Some(*name)));
        assert_eq!(entry["size_bytes"].as_i64(), Some(bytes.len() as i64));
        let rel = h.rel_path(aid).await;
        assert!(rel.starts_with("Workshop/Jigs/Clamp/"), "{rel}");
        assert_eq!(&std::fs::read(root.join(&rel)).unwrap(), bytes, "{name}");
        assert_eq!(&std::fs::read(&src).unwrap(), bytes, "the original stays in place");
        asset_of.insert(*name, aid);
    }
    let full = repository::objects::get_full(h.pool(), ObjectId(clamp)).await.unwrap();
    assert_eq!(full.assets.len(), files.len());
    let roles: HashSet<ObjectAssetRole> = full.assets.iter().map(|a| a.role).collect();
    assert_eq!(roles.len(), 5);

    let md = asset_of["notes.md"];
    let d = h.ok("write_doc", json!({"asset_id": md, "content": "# Rewritten\nby the AI\n"})).await;
    assert_eq!((d["asset_id"].as_i64(), d["kind"].as_str(), d["size_bytes"].as_i64()), (Some(md), Some("markdown"), Some(22)));
    assert_eq!(d["filename"], "notes.md");
    assert_eq!(std::fs::read_to_string(root.join(h.rel_path(md).await)).unwrap(), "# Rewritten\nby the AI\n");
    let t = h.read("read_asset_text", json!({"asset_id": md})).await;
    assert_eq!(t["structuredContent"]["text"], "# Rewritten\nby the AI\n");
    let txt = asset_of["readme.txt"];
    h.ok("write_doc", json!({"asset_id": txt, "content": ""})).await;
    assert_eq!(std::fs::read(root.join(h.rel_path(txt).await)).unwrap(), b"");
    for other in ["clamp.stl", "clamp.scad", "gen.py", "photo.png", "clamp.gcode"] {
        let (_, text) = h.fail("write_doc", json!({"asset_id": asset_of[other], "content": "x"})).await;
        assert!(text.contains("not an editable markdown or text document"), "{other}: {text}");
    }
    let too_big = "a".repeat(ai::MAX_DOC_BYTES + 1);
    let (_, text) = h.fail("write_doc", json!({"asset_id": md, "content": too_big})).await;
    assert!(text.contains("longer than"), "{text}");

    let u = h
        .ok("update_object", json!({"id": clamp, "name": "Bench Clamp", "notes": "second notes", "license": ""}))
        .await;
    assert_eq!((u["name"].as_str(), u["notes"].as_str(), u["license"].as_str(), u["author"].as_str()), (Some("Bench Clamp"), Some("second notes"), Some(""), Some("Ada")));
    let row = repository::objects::get_basic(h.pool(), ObjectId(clamp)).await.unwrap();
    assert_eq!((row.name.as_str(), row.license.as_deref()), ("Bench Clamp", Some("")));
    assert!(root.join("Workshop/Jigs/Bench Clamp").is_dir() && !root.join("Workshop/Jigs/Clamp").exists());
    let pool = h.env.pool.clone();
    let check_files = |prefix: String| {
        let full = full.clone();
        let root = root.clone();
        let pool = pool.clone();
        async move {
            for a in &full.assets {
                let rel = repository::assets::get(&pool, a.asset.id).await.unwrap().relative_path;
                assert!(rel.starts_with(&prefix), "{rel} not under {prefix}");
                assert!(root.join(&rel).is_file(), "{rel} missing on disk");
            }
        }
    };
    check_files("Workshop/Jigs/Bench Clamp/".into()).await;
    let (_, text) = h.fail("update_object", json!({"id": clamp})).await;
    assert!(text.contains("nothing to update"), "{text}");
    let (_, text) = h.fail("update_object", json!({"id": clamp, "name": "  "})).await;
    assert!(text.contains("must not be empty"), "{text}");

    let m = h.ok("move_object", json!({"id": clamp, "folder_id": ws_id})).await;
    assert_eq!(m["folder_id"].as_i64(), Some(ws_id));
    check_files("Workshop/Bench Clamp/".into()).await;
    let m = h.ok("move_object", json!({"id": clamp, "to_root": true})).await;
    assert!(m["folder_id"].is_null());
    check_files("Bench Clamp/".into()).await;
    let (_, text) = h.fail("move_object", json!({"id": clamp})).await;
    assert!(text.contains("pass folder_id"), "{text}");
    let (_, text) = h.fail("move_object", json!({"id": clamp, "folder_id": ws_id, "to_root": true})).await;
    assert!(text.contains("not both"), "{text}");
    h.ok("move_object", json!({"id": clamp, "folder_id": jigs_id})).await;

    let r = h.ok("rename_folder", json!({"id": jigs_id, "name": "Fixtures"})).await;
    assert_eq!((r["name"].as_str(), r["path"].as_str(), r["object_count"].as_i64()), (Some("Fixtures"), Some("Workshop/Fixtures"), Some(1)));
    assert_eq!(repository::folders::get(h.pool(), FolderId(jigs_id)).await.unwrap().name, "Fixtures");
    check_files("Workshop/Fixtures/Bench Clamp/".into()).await;
    assert!(!root.join("Workshop/Jigs").exists());

    let mv = h.ok("move_folder", json!({"id": jigs_id, "to_top_level": true})).await;
    assert_eq!((mv["path"].as_str(), mv["parent_id"].is_null()), (Some("Fixtures"), true));
    check_files("Fixtures/Bench Clamp/".into()).await;
    let mv = h.ok("move_folder", json!({"id": jigs_id, "parent_id": ws_id})).await;
    assert_eq!(mv["path"], "Workshop/Fixtures");
    check_files("Workshop/Fixtures/Bench Clamp/".into()).await;
    for bad in [json!({"id": ws_id, "parent_id": jigs_id}), json!({"id": ws_id, "parent_id": ws_id})] {
        let (_, text) = h.fail("move_folder", bad).await;
        assert!(text.contains("cannot move a folder into itself"), "{text}");
    }
    assert_eq!(repository::folders::get(h.pool(), FolderId(ws_id)).await.unwrap().parent_id, None);

    let t = h.ok("add_tag", json!({"object_id": clamp, "tag": "tools", "color": "#ff8800"})).await;
    assert_eq!(t["tags"], json!([{"id": t["tags"][0]["id"], "name": "tools", "color": "#ff8800"}]));
    let t = h.ok("add_tag", json!({"object_id": clamp, "tag": " TOOLS ", "color": "red"})).await;
    assert_eq!(t["tags"].as_array().unwrap().len(), 1, "case-insensitive match, no duplicate: {t}");
    assert_eq!(t["tags"][0]["color"], "#ff8800", "existing tags keep their color");
    let attached = || async {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM entity_tags WHERE entity_kind = 'object' AND entity_id = ?")
            .bind(clamp)
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    assert_eq!(attached().await, 1);
    let (_, text) = h.fail("add_tag", json!({"object_id": clamp, "tag": "bad", "color": "url(x)"})).await;
    assert!(text.contains("color must be"), "{text}");
    let t = h.ok("remove_tag", json!({"object_id": clamp, "tag": "Tools"})).await;
    assert_eq!(t["tags"], json!([]));
    assert_eq!(attached().await, 0);
    assert!(repository::tags::find_by_name(h.pool(), "tools").await.unwrap().is_some(), "the tag itself stays");
    h.ok("remove_tag", json!({"object_id": clamp, "tag": "tools"})).await;

    match GitServer::start().await {
        Some(git) => {
            let (_, text) = h.fail("import_from_url", json!({"url": git.url("fixtures/widget.git"), "folder_id": ws_id})).await;
            assert!(text.starts_with("validation: unsupported URL"), "{text}");
            assert_eq!(git.hits(), 0, "the AI path must not contact a generic git host");
        }
        None => eprintln!("git is not available; skipping the generic git refusal"),
    }
    h.mcp.stop().await;
}

/// Generic `.git` URLs stay importable from the app itself, just not through `service::ai`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_app_still_imports_generic_git_urls() {
    let Some(git) = GitServer::start().await else {
        eprintln!("git is not available; skipping the generic git import");
        return;
    };
    let env = setup().await;
    let (pool, root) = (&env.pool, env.lib.root().to_path_buf());
    let ws = env.folder(None, "Workshop").await;
    let url = git.url("fixtures/widget.git");
    let r = service::imports::import_from_url(pool, &env.lib, &url, Some(ws)).await.unwrap();
    assert!(matches!(r.source, ai::ImportSource::Git));
    assert_eq!((r.model_files_imported, r.cover_imported), (1, true));
    let obj = &r.object;
    assert_eq!((obj.name.as_str(), obj.folder_id, obj.author.as_deref()), ("widget", Some(ws), Some("fixtures")));
    assert_eq!(obj.source_url.as_deref(), Some(url.as_str()));
    let assets = repository::objects::get_full(pool, obj.id).await.unwrap().assets;
    let names: HashSet<&str> = assets.iter().map(|a| a.asset.original_filename.as_str()).collect();
    assert_eq!(names, HashSet::from(["part.stl", "README.md", "photo.png"]));
    for a in &assets {
        assert!(a.asset.relative_path.starts_with("Workshop/widget/"), "{}", a.asset.relative_path);
        assert!(root.join(&a.asset.relative_path).is_file());
    }
    assert!(git.hits() > 0);
}

fn cases(tool: &'static str, ids: &[i64], args: impl Fn(i64) -> Value) -> Vec<(&'static str, i64, Value, Value)> {
    ids.iter().map(|&id| (tool, id, args(id), args(MISSING))).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hidden_ids_fail_like_missing_and_change_nothing() {
    let env = setup().await;
    let seed: Seed = seed_canary(&env).await;
    let shared_doc = service::files::add_doc(&env.pool, &env.lib, seed.clamp, &env.file("shared-CANARY.md", b"CANARY shared"))
        .await
        .unwrap()
        .id;
    repository::objects::attach_asset(&env.pool, seed.bracket, shared_doc, ObjectAssetRole::Document, 3).await.unwrap();
    let mut h = H::start(env).await;
    let src = h.outside_file("part.stl", STL);
    let before = snapshot(&h.env).await;

    let (vault, deep, jigs, clamp) = (seed.vault.0, seed.deep.0, seed.jigs.0, seed.clamp.0);
    let folders = [vault, deep];
    let objects = [seed.gadget.0, seed.nested.0, seed.bracket.0];
    let assets = [
        seed.diary.0, seed.readme.0, shared_doc.0, seed.orphan.0, seed.photo.0, seed.private_gcode.0,
        seed.shared_img.0, seed.shared_3mf.0,
    ];
    let src_arg = path_arg(&src);
    let mut all = Vec::new();
    all.extend(cases("create_folder", &folders, |id| json!({"parent_id": id, "name": "X"})));
    all.extend(cases("rename_folder", &folders, |id| json!({"id": id, "name": "X"})));
    all.extend(cases("move_folder", &folders, |id| json!({"id": id, "to_top_level": true})));
    all.extend(cases("move_folder", &folders, |id| json!({"id": id, "parent_id": jigs})));
    all.extend(cases("move_folder", &folders, |id| json!({"id": jigs, "parent_id": id})));
    all.extend(cases("create_object", &folders, |id| json!({"folder_id": id, "name": "X", "notes": "n"})));
    all.extend(cases("update_object", &objects, |id| json!({"id": id, "name": "X", "notes": "pwned"})));
    all.extend(cases("update_object", &objects, |id| json!({"id": id})));
    all.extend(cases("move_object", &objects, |id| json!({"id": id, "to_root": true})));
    all.extend(cases("move_object", &objects, |id| json!({"id": id, "folder_id": jigs})));
    all.extend(cases("move_object", &folders, |id| json!({"id": clamp, "folder_id": id})));
    all.extend(cases("add_tag", &objects, |id| json!({"object_id": id, "tag": "tools"})));
    all.extend(cases("add_tag", &objects, |id| json!({"object_id": id, "tag": "brand-new", "color": "red"})));
    all.extend(cases("remove_tag", &objects, |id| json!({"object_id": id, "tag": "tools"})));
    all.extend(cases("write_doc", &assets, |id| json!({"asset_id": id, "content": "pwned"})));
    all.extend(cases("add_file_from_path", &objects, |id| json!({"object_id": id, "path": src_arg})));
    all.extend(cases("import_from_url", &folders, |id| json!({"url": "https://www.thingiverse.com/thing:1", "folder_id": id})));
    all.extend(cases("import_from_url", &folders, |id| json!({"url": "not a url", "folder_id": id})));

    let tools: HashSet<&str> = all.iter().map(|c| c.0).collect();
    assert_eq!(tools.len(), WRITE_TOOLS.len(), "every write tool is covered");
    for (tool, hidden, with_hidden, with_missing) in all {
        let (h_res, h_text) = h.fail(tool, with_hidden.clone()).await;
        let (m_res, _) = h.fail(tool, with_missing).await;
        assert_eq!(error_shape(&h_res, hidden), error_shape(&m_res, MISSING), "{tool}({with_hidden})");
        assert!(h_text.starts_with("not found: "), "{tool}({with_hidden}): {h_text}");
    }
    assert_eq!(snapshot(&h.env).await, before, "a rejected write changed the database or the library");
    assert_eq!(h.notified(), 0);
    h.mcp.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn add_file_from_path_refuses_the_data_folder() {
    let env = setup().await;
    let seed = seed_canary(&env).await;
    let diary_rel = repository::assets::get(&env.pool, seed.diary).await.unwrap().relative_path;
    let diary = env.lib.root().join(&diary_rel);
    assert!(diary.is_file());
    let in_data = env.file("data-folder-doc.md", b"# CANARY in the data folder");
    let mut h = H::start(env).await;
    let (root, lib) = (h.env.root.clone(), h.env.lib.root().to_path_buf());
    let out = h.outside.path().to_path_buf();
    let clamp = seed.clamp.0;

    let big = out.join("huge.stl");
    std::fs::File::create(&big).unwrap().set_len(ai::MAX_FILE_BYTES + 1).unwrap();
    let mut refused: Vec<PathBuf> = vec![
        diary.clone(),
        lib.join("Vault CANARY/no-such-file.txt"),
        lib.join("Vault CANARY.md"),
        root.join("benchvault.md"),
        in_data,
        PathBuf::from(format!("{}/../{}/library/{diary_rel}", out.display(), root.file_name().unwrap().to_string_lossy())),
        out.join("no-such-file.stl"),
        out.join("no-such-script.py"),
        h.outside_file("script.py", b"print('TOP SECRET CONTENT')"),
        big,
        out.join("folder.stl"),
    ];
    std::fs::create_dir_all(out.join("folder.stl")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink(&diary, out.join("link-to-private.txt")).unwrap();
        symlink(root.join("benchvault.db"), out.join("link-to-db.md")).unwrap();
        symlink(&lib, out.join("libdir")).unwrap();
        symlink(&root, out.join("datadir")).unwrap();
        symlink(out.join("no-such-target.md"), out.join("dangling.md")).unwrap();
        refused.extend([
            out.join("link-to-private.txt"),
            out.join("link-to-db.md"),
            out.join("libdir").join(&diary_rel),
            out.join("datadir/src/data-folder-doc.md"),
            out.join("dangling.md"),
        ]);
        if std::fs::hard_link(&diary, out.join("hard.txt")).is_ok() {
            refused.push(out.join("hard.txt"));
        }
        std::fs::write(out.join("two-links.stl"), STL).unwrap();
        std::fs::hard_link(out.join("two-links.stl"), out.join("second-link.stl")).unwrap();
        refused.push(out.join("two-links.stl"));
    }
    let before = snapshot(&h.env).await;

    let mut texts = HashSet::new();
    for p in &refused {
        let (_, text) = h.fail("add_file_from_path", json!({"object_id": clamp, "path": path_arg(p)})).await;
        texts.insert(text);
    }
    assert_eq!(texts.len(), 1, "existing, missing, protected, oversized and linked paths must look the same: {texts:?}");
    assert!(texts.iter().all(|t| t.starts_with("validation: cannot add this file")), "{texts:?}");

    let secret = b"TOP SECRET CONTENT";
    let other: Vec<(Value, &str)> = vec![
        (json!("relative/part.stl"), "path must be absolute"),
        (json!(""), "non-empty absolute file path"),
        (json!("/tmp/a\u{0}b.stl"), "non-empty absolute file path"),
        (path_arg(&h.outside_file("secret.bin", secret)), "unsupported file type"),
        (path_arg(&out.join("no-such-secret.bin")), "unsupported file type"),
        (path_arg(&h.outside_file("drawing.svg", b"<svg>TOP SECRET CONTENT</svg>")), "unsupported file type"),
        (path_arg(&root.join("benchvault.db")), "unsupported file type"),
        (path_arg(&root.join("benchvault.db-wal")), "unsupported file type"),
        (path_arg(&lib.join("Vault CANARY")), "unsupported file type"),
        (path_arg(&lib), "unsupported file type"),
        (path_arg(&out.join("no-such-dir")), "unsupported file type"),
    ];
    let mut unsupported = HashSet::new();
    for (p, expected) in other {
        let (_, text) = h.fail("add_file_from_path", json!({"object_id": clamp, "path": p})).await;
        assert!(text.contains(expected), "{p}: {text}");
        assert!(!text.contains("TOP SECRET") && !text.contains(CANARY), "{text}");
        if expected == "unsupported file type" {
            unsupported.insert(text);
        }
    }
    assert_eq!(unsupported.len(), 1, "the extension refusal must not depend on the file: {unsupported:?}");
    let _ = std::fs::remove_file(out.join("hard.txt"));
    assert_eq!(snapshot(&h.env).await, before);

    let ok = h.outside_file("fine.stl", STL);
    let r = h.ok("add_file_from_path", json!({"object_id": clamp, "path": path_arg(&ok)})).await;
    assert!(r["asset_id"].as_i64().is_some());
    h.mcp.stop().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_doc_never_writes_through_links() {
    use std::os::unix::fs::symlink;
    let env = setup().await;
    let seed = seed_canary(&env).await;
    let decoy = service::files::add_doc(&env.pool, &env.lib, seed.gadget, &env.file("clamp-notes.md", b"CANARY decoy"))
        .await
        .unwrap()
        .id;
    let mut h = H::start(env).await;
    let lib = h.env.lib.root().to_path_buf();
    let doc = lib.join(h.rel_path(seed.clamp_doc.0).await);
    let diary = lib.join(h.rel_path(seed.diary.0).await);
    let decoy_file = lib.join(h.rel_path(decoy.0).await);
    let outside = h.outside_file("target.md", b"outside original");
    let original = std::fs::read(&doc).unwrap();
    let write = json!({"asset_id": seed.clamp_doc.0, "content": "pwned"});
    let untouched = |h: &H| {
        assert_eq!(std::fs::read(&diary).unwrap(), b"CANARY secret content");
        assert_eq!(std::fs::read(&decoy_file).unwrap(), b"CANARY decoy");
        assert_eq!(std::fs::read(h.outside.path().join("target.md")).unwrap(), b"outside original");
    };

    for target in [&diary, &outside] {
        std::fs::remove_file(&doc).unwrap();
        symlink(target, &doc).unwrap();
        let (_, text) = h.fail("write_doc", write.clone()).await;
        assert_eq!(text, format!("not found: asset {}", seed.clamp_doc.0));
        untouched(&h);
    }
    std::fs::remove_file(&doc).unwrap();
    std::fs::hard_link(&diary, &doc).unwrap();
    let (_, text) = h.fail("write_doc", write.clone()).await;
    assert!(text.starts_with("not found: asset"), "{text}");
    untouched(&h);

    std::fs::remove_file(&doc).unwrap();
    std::fs::write(&doc, &original).unwrap();
    let dir = doc.parent().unwrap().to_path_buf();
    let moved = dir.with_file_name("moved-away");
    std::fs::rename(&dir, &moved).unwrap();
    symlink(decoy_file.parent().unwrap(), &dir).unwrap();
    let (_, text) = h.fail("write_doc", write.clone()).await;
    assert!(text.starts_with("not found: asset"), "{text}");
    untouched(&h);

    std::fs::remove_file(&dir).unwrap();
    std::fs::rename(&moved, &dir).unwrap();
    h.ok("write_doc", write).await;
    assert_eq!(std::fs::read(&doc).unwrap(), b"pwned");
    untouched(&h);
    h.mcp.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_bytes_as_a_hidden_asset_change_nothing_about_it() {
    let env = setup().await;
    let seed = seed_canary(&env).await;
    let payload = b"identical payload, kept private\n";
    let hidden = service::files::add_doc(&env.pool, &env.lib, seed.gadget, &env.file("hidden-note.md", payload))
        .await
        .unwrap()
        .id;
    let pool = env.pool.clone();
    let mut h = H::start(env).await;
    let hidden_links = || async {
        sqlx::query_scalar::<_, i64>("SELECT object_id FROM object_assets WHERE asset_id = ? ORDER BY object_id")
            .bind(hidden.0)
            .fetch_all(&pool)
            .await
            .unwrap()
    };
    assert_eq!(hidden_links().await, [seed.gadget.0]);

    let dup = h.outside_file("a/note.md", payload);
    let uniq = h.outside_file("b/note.md", b"different payload, same length\n\n");
    assert_eq!(std::fs::metadata(&dup).unwrap().len(), std::fs::metadata(&uniq).unwrap().len());
    let r1 = h.ok("add_file_from_path", json!({"object_id": seed.clamp.0, "path": path_arg(&dup)})).await;
    let r2 = h.ok("add_file_from_path", json!({"object_id": seed.widget.0, "path": path_arg(&uniq)})).await;
    let (a1, a2) = (r1["asset_id"].as_i64().unwrap(), r2["asset_id"].as_i64().unwrap());
    assert!(a1 != hidden.0 && a2 != hidden.0);
    let entry = |r: &Value, id: i64| {
        let e = r["object"]["assets"].as_array().unwrap().iter().find(|a| a["id"] == id).unwrap().clone();
        masked(&e, &["id", "created_at", "updated_at"])
    };
    assert_eq!(entry(&r1, a1), entry(&r2, a2), "a duplicate of hidden bytes must look like any new file");
    assert!(r1["object"]["assets"].as_array().unwrap().iter().all(|a| a["id"] != hidden.0));

    let (h_asset, a1_asset) = (
        repository::assets::get(h.pool(), hidden).await.unwrap(),
        repository::assets::get(h.pool(), AssetId(a1)).await.unwrap(),
    );
    assert_eq!(h_asset.sha256, a1_asset.sha256, "precondition: the hashes really collide");
    assert_ne!(h_asset.relative_path, a1_asset.relative_path, "the new asset has its own file");
    assert_eq!(hidden_links().await, [seed.gadget.0], "the hidden asset was not attached anywhere");
    assert!(matches!(ai::get_asset(h.pool(), hidden).await, Err(service::ServiceError::NotFound(_))));
    let text = h.read("read_asset_text", json!({"asset_id": a1})).await;
    assert_eq!(text["structuredContent"]["text"], String::from_utf8_lossy(payload).as_ref());

    let before = snapshot(&h.env).await;
    assert_eq!(watcher::reconcile(h.pool(), &h.env.lib).await.unwrap(), 0, "the watcher sweep adds nothing");
    assert_eq!(snapshot(&h.env).await, before);
    h.mcp.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn names_shared_with_private_siblings_reveal_nothing() {
    let env = setup().await;
    let seed = seed_canary(&env).await;
    let shelf = env.folder(None, "Shelf").await;
    service::folders::set_private(&env.pool, shelf, true).await.unwrap();
    env.object(Some(shelf), "Shelf CANARY item", Some(CANARY)).await;
    let spare = env.object(Some(seed.workshop), "Spare Part", Some(CANARY)).await;
    service::objects::set_private(&env.pool, spare, true).await.unwrap();
    let mut h = H::start(env).await;
    let ws = seed.workshop.0;

    let fields = ["id", "name", "path", "created_at", "updated_at"];
    let a = h.ok("create_folder", json!({"name": "Shelf"})).await;
    let b = h.ok("create_folder", json!({"name": "Rack"})).await;
    assert_eq!(masked(&a, &fields), masked(&b, &fields));
    assert_eq!((a["name"].as_str(), a["path"].as_str()), (Some("Shelf"), Some("Shelf")));
    let a_dir = h.dir_name("folders", id_of(&a)).await;
    assert!(a_dir.starts_with("Shelf__"), "precondition: the on-disk name was de-duplicated: {a_dir}");
    assert!(h.env.lib.root().join(&a_dir).is_dir());

    let fields = ["id", "name", "created_at", "updated_at"];
    let o1 = h.ok("create_object", json!({"folder_id": ws, "name": "Spare Part"})).await;
    let o2 = h.ok("create_object", json!({"folder_id": ws, "name": "Other Part"})).await;
    assert_eq!(masked(&o1, &fields), masked(&o2, &fields));
    assert!(h.dir_name("objects", id_of(&o1)).await.starts_with("Spare Part__"));

    let r = h.ok("rename_folder", json!({"id": id_of(&b), "name": "Shelf"})).await;
    assert_eq!(r["name"], "Shelf");
    let r = h.ok("update_object", json!({"id": id_of(&o2), "name": "Spare Part"})).await;
    assert_eq!(r["name"], "Spare Part");
    let r = h.ok("update_object", json!({"id": seed.widget.0, "name": "Shelf"})).await;
    assert_eq!((r["name"].as_str(), r["folder_id"].is_null()), (Some("Shelf"), true));
    h.ok("move_object", json!({"id": id_of(&o1), "to_root": true})).await;
    h.ok("move_object", json!({"id": id_of(&o1), "folder_id": ws})).await;
    h.ok("move_folder", json!({"id": seed.jigs.0, "to_top_level": true})).await;
    h.ok("rename_folder", json!({"id": seed.jigs.0, "name": "Shelf"})).await;

    let lf = h.read("list_folders", json!({})).await;
    let listed = lf["structuredContent"]["folders"].as_array().unwrap().clone();
    assert_eq!(listed.iter().filter(|f| f["name"] == "Shelf").count(), 3);
    assert!(listed.iter().all(|f| f["id"] != shelf.0));
    let page = h.read("list_objects", json!({"folder_id": ws})).await;
    let names: Vec<&str> = page["structuredContent"]["items"].as_array().unwrap().iter().map(|o| o["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["Bench Clamp", "Spare Part", "Spare Part"]);
    assert!(!h.p.seen.contains("__"), "an on-disk name leaked: {}", h.p.seen);
    h.mcp.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn moves_keep_private_descendants_private() {
    let env = setup().await;
    let seed = seed_canary(&env).await;
    let pool = env.pool.clone();
    let outer = env.folder(None, "Outer").await;
    let inner = env.folder(Some(outer), "Inner").await;
    service::folders::set_private(&pool, inner, true).await.unwrap();
    let inner_obj = env.object(Some(inner), "Inner CANARY object", Some(CANARY)).await;
    let inner_doc = service::files::add_doc(&pool, &env.lib, inner_obj, &env.file("inner-CANARY.md", b"CANARY inner"))
        .await
        .unwrap()
        .id;
    let dest = env.folder(None, "Dest").await;
    let mut h = H::start(env).await;
    let lib = h.env.lib.root().to_path_buf();
    let readme_rel = || async { repository::assets::get(&pool, seed.readme).await.unwrap().relative_path };

    let r = h.ok("move_folder", json!({"id": outer.0, "parent_id": dest.0})).await;
    assert_eq!(r["path"], "Dest/Outer");
    assert!(repository::folders::get(&pool, inner).await.unwrap().is_private);
    assert!(ai::ensure_folder_visible(&pool, inner).await.is_err());
    assert!(ai::get_object(&pool, inner_obj).await.is_err());
    let doc_rel = repository::assets::get(&pool, inner_doc).await.unwrap().relative_path;
    assert!(doc_rel.starts_with("Dest/Outer/Inner/"), "{doc_rel}");
    assert_eq!(std::fs::read(lib.join(&doc_rel)).unwrap(), b"CANARY inner");

    let r = h.ok("move_folder", json!({"id": seed.workshop.0, "parent_id": dest.0})).await;
    assert_eq!(r["path"], "Dest/Workshop");
    assert!(repository::objects::get_basic(&pool, seed.bracket).await.unwrap().is_private);
    let (res, _) = h.fail("get_object", json!({"id": seed.bracket.0})).await;
    assert!(res["content"][0]["text"].as_str().unwrap().starts_with("not found: object"));
    let rel = readme_rel().await;
    assert!(rel.starts_with("Dest/Workshop/") && lib.join(&rel).is_file(), "{rel}");
    let lf = h.read("list_folders", json!({})).await;
    let paths: HashSet<String> = lf["structuredContent"]["folders"].as_array().unwrap().iter().map(|f| f["path"].as_str().unwrap().to_string()).collect();
    assert_eq!(paths, HashSet::from(["Dest", "Dest/Outer", "Dest/Workshop", "Dest/Workshop/Jigs"].map(String::from)));

    let before = snapshot(&h.env).await;
    for (tool, args) in [
        ("move_folder", json!({"id": dest.0, "parent_id": seed.vault.0})),
        ("move_folder", json!({"id": dest.0, "parent_id": seed.deep.0})),
        ("move_folder", json!({"id": dest.0, "parent_id": inner.0})),
        ("move_object", json!({"id": seed.clamp.0, "folder_id": inner.0})),
        ("move_object", json!({"id": seed.clamp.0, "folder_id": seed.deep.0})),
        ("create_folder", json!({"parent_id": inner.0, "name": "Sneak"})),
    ] {
        let (_, text) = h.fail(tool, args.clone()).await;
        assert!(text.starts_with("not found: folder"), "{tool}({args}): {text}");
    }
    for args in [
        json!({"id": dest.0, "parent_id": outer.0}),
        json!({"id": dest.0, "parent_id": seed.jigs.0}),
        json!({"id": outer.0, "parent_id": outer.0}),
    ] {
        let (_, text) = h.fail("move_folder", args.clone()).await;
        assert!(text.contains("cannot move a folder into itself"), "{args}: {text}");
    }
    assert_eq!(snapshot(&h.env).await, before);

    let r = h.ok("move_folder", json!({"id": outer.0, "to_top_level": true})).await;
    assert_eq!(r["path"], "Outer");
    assert!(repository::folders::get(&pool, inner).await.unwrap().is_private);
    assert!(ai::get_object(&pool, inner_obj).await.is_err());
    h.mcp.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn import_errors_and_results_never_carry_credentials() {
    let env = setup().await;
    let seed = seed_canary(&env).await;
    let pool = env.pool.clone();
    let git = GitServer::start().await;
    let secrets = ["thingiverse-secret-7f3a91", "mmf-secret-key-55c2d0", "github-secret-pat-0b77e1", "local-git-secret-9d1e"];
    service::imports::set_thingiverse_token(&pool, Some(secrets[0])).await.unwrap();
    service::imports::set_myminifactory_key(&pool, Some(secrets[1])).await.unwrap();
    service::imports::set_git_token(&pool, "github.com", Some(secrets[2])).await.unwrap();
    if let Some(g) = &git {
        service::imports::set_git_token(&pool, &format!("127.0.0.1:{}", g.port), Some(secrets[3])).await.unwrap();
    }
    let mcp_token = mcp_settings::regenerate_token(&pool).await.unwrap();
    let mut h = H::start(env).await;
    h.p.forbidden_strings.extend(secrets.iter().map(|s| s.to_string()));
    h.p.forbidden_strings.push(mcp_token);
    let objects = || async {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM objects").fetch_one(&pool).await.unwrap()
    };
    let count = objects().await;

    let long = format!("https://github.com/{}", "a/".repeat(1500));
    for url in [
        "", "   ", "not a url", "https://example.com/project", "ftp://example.com/x.git", "file:///etc/passwd",
        "https://github.com/onlyowner", "javascript:alert(1)", long.as_str(),
    ] {
        let (_, text) = h.fail("import_from_url", json!({"url": url})).await;
        assert!(text.starts_with("validation: unsupported URL"), "{url}: {text}");
    }
    for folder in [seed.vault.0, seed.deep.0, MISSING] {
        let (_, text) = h.fail("import_from_url", json!({"url": "https://www.myminifactory.com/object/x-1", "folder_id": folder})).await;
        assert!(text.starts_with("not found: folder"), "{text}");
    }
    assert_eq!(objects().await, count);

    // Only https links to the known providers; checked before any network or git activity.
    match &git {
        Some(g) => {
            let urls = [
                g.url("fixtures/widget.git"),
                g.url("fixtures/missing.git"),
                format!("https://127.0.0.1:{}/fixtures/widget.git", g.port),
            ];
            for url in urls {
                let (_, text) = h.fail("import_from_url", json!({"url": url, "folder_id": seed.jigs.0})).await;
                assert!(text.starts_with("validation: unsupported URL"), "{url}: {text}");
            }
            assert_eq!(g.hits(), 0, "nothing may reach a generic git host from the AI path");
        }
        None => eprintln!("git is not available; skipping the local git refusals"),
    }
    for url in [
        "http://github.com/a/b", "http://www.thingiverse.com/thing:1", "http://www.myminifactory.com/object/x-1",
        "http://codeberg.org/o/r", "http://gitlab.com/g/r", "https://git.example.invalid/me/thing.git",
        "https://github.com.example.invalid/a/b", "https://user:pw@github.com/a/b", "https://github.com:8443/a/b",
        "https://example.invalid/thing:123", "https://example.invalid/things/123", "https://localhost/a/b.git",
    ] {
        let (_, text) = h.fail("import_from_url", json!({"url": url})).await;
        assert!(text.starts_with("validation: unsupported URL"), "{url}: {text}");
    }
    assert_eq!(objects().await, count);
    h.mcp.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adopting_a_hidden_tag_looks_like_creating_one() {
    let env = setup().await;
    let pool = env.pool.clone();
    let a = env.object(None, "A", None).await;
    let b = env.object(None, "B", None).await;
    let p = env.object(None, "P", None).await;
    service::objects::set_private(&pool, p, true).await.unwrap();
    env.tag("alpha", &[("object", a.0)]).await;
    let stash = repository::tags::create(&pool, "stash", Some("#123456")).await.unwrap().id;
    repository::tags::attach(&pool, "object", p.0, stash).await.unwrap();
    let stash2 = repository::tags::create(&pool, "stash2", None).await.unwrap().id;
    repository::tags::attach(&pool, "object", p.0, stash2).await.unwrap();
    env.tag("omega", &[("object", a.0)]).await;
    let max_before: i64 = sqlx::query_scalar("SELECT MAX(id) FROM tags").fetch_one(&pool).await.unwrap();
    let mut h = H::start(env).await;
    let tag_of = |r: &Value, name: &str| {
        r["tags"].as_array().unwrap().iter().find(|t| t["name"] == name).cloned().unwrap_or_else(|| panic!("{name} in {r}"))
    };

    let adopted = tag_of(&h.ok("add_tag", json!({"object_id": a.0, "tag": "stash"})).await, "stash");
    let fresh = tag_of(&h.ok("add_tag", json!({"object_id": b.0, "tag": "fresh"})).await, "fresh");
    assert_eq!(adopted["id"].as_i64(), Some(max_before + 1), "looks freshly created: {adopted}");
    assert_eq!(fresh["id"].as_i64(), Some(max_before + 2));
    assert_eq!(masked(&adopted, &["id", "name"]), masked(&fresh, &["id", "name"]));
    assert!(uncolored(&adopted), "the hidden tag's color must not show: {adopted}");

    let adopted = tag_of(&h.ok("add_tag", json!({"object_id": a.0, "tag": "stash2", "color": "red"})).await, "stash2");
    let fresh = tag_of(&h.ok("add_tag", json!({"object_id": b.0, "tag": "fresh2", "color": "red"})).await, "fresh2");
    assert_eq!(adopted["id"].as_i64(), Some(max_before + 3));
    assert_eq!(fresh["id"].as_i64(), Some(max_before + 4));
    assert_eq!(masked(&adopted, &["id", "name"]), masked(&fresh, &["id", "name"]));

    let alpha = tag_of(&h.ok("add_tag", json!({"object_id": b.0, "tag": "ALPHA", "color": "red"})).await, "alpha");
    assert!(alpha["id"].as_i64().unwrap() <= max_before && uncolored(&alpha), "visible tags are reused as is");

    let p_tags: HashSet<String> = repository::objects::get_full(&pool, p).await.unwrap().tags.into_iter().map(|t| t.name).collect();
    assert_eq!(p_tags, HashSet::from(["stash".to_string(), "stash2".to_string()]), "private items keep their tags");
    for old in [stash, stash2] {
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM entity_tags WHERE tag_id = ?").bind(old.0).fetch_one(&pool).await.unwrap();
        assert_eq!(n, 0);
    }
    let dupes: i64 = sqlx::query_scalar("SELECT COUNT(*) - COUNT(DISTINCT name) FROM tags").fetch_one(&pool).await.unwrap();
    assert_eq!(dupes, 0);

    let r1 = h.ok("remove_tag", json!({"object_id": b.0, "tag": "stash"})).await;
    let r2 = h.ok("remove_tag", json!({"object_id": b.0, "tag": "never-existed"})).await;
    assert_eq!(masked(&r1, &["updated_at"]), masked(&r2, &["updated_at"]));
    h.ok("remove_tag", json!({"object_id": a.0, "tag": "stash"})).await;
    let p_tags: HashSet<String> = repository::objects::get_full(&pool, p).await.unwrap().tags.into_iter().map(|t| t.name).collect();
    assert!(p_tags.contains("stash"), "removing from a visible object leaves the private one alone");
    let lt = h.read("list_tags", json!({})).await;
    let names: Vec<&str> = lt["structuredContent"]["tags"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["alpha", "fresh", "fresh2", "omega", "stash2"]);
    h.mcp.stop().await;
}

/// The read sweep from the canary test, run over whatever the library holds now.
async fn sweep(h: &mut H) {
    h.read("list_folders", json!({})).await;
    h.read("list_tags", json!({})).await;
    for id in ids(&h.env, "folders").await.into_iter().chain([MISSING]) {
        h.read("list_objects", json!({"folder_id": id})).await;
    }
    for args in [
        json!({}), json!({"root_only": true}), json!({"tag": "tools"}), json!({"tag": "stash"}),
        json!({"tag": "painted"}), json!({"tag": "CANARY-only"}), json!({"limit": 200}),
    ] {
        h.read("list_objects", args).await;
    }
    for id in ids(&h.env, "objects").await.into_iter().chain([MISSING]) {
        h.read("get_object", json!({"id": id})).await;
    }
    for id in ids(&h.env, "assets").await.into_iter().chain([MISSING]) {
        h.read("read_asset_text", json!({"asset_id": id})).await;
        h.read("get_asset_image", json!({"asset_id": id})).await;
    }
    let terms = [
        "CANARY", "canary", "secret", "gadget", "vault", "deep", "nested", "hidden", "bracket", "diary",
        "readme", "photo", "cover", "project", "notes", "clamp", "shelf", "spare", "stash", "painted",
        "item", "part", "md", "txt", "CAN*",
    ];
    for term in terms {
        for kinds in [Value::Null, json!(["object"]), json!(["folder"]), json!(["asset"])] {
            h.read("search", json!({"query": term, "kinds": kinds, "limit": 100})).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn canary_never_leaks_after_a_batch_of_writes() {
    let env = setup().await;
    let seed = seed_canary(&env).await;
    let pool = env.pool.clone();
    let shelf = env.folder(None, "Shelf").await;
    service::folders::set_private(&pool, shelf, true).await.unwrap();
    env.object(Some(shelf), "Shelf CANARY item", Some(CANARY)).await;
    let spare = env.object(Some(seed.workshop), "Spare Part", Some(CANARY)).await;
    service::objects::set_private(&pool, spare, true).await.unwrap();
    env.tag("stash", &[("object", seed.gadget.0), ("object", seed.nested.0)]).await;
    let painted = repository::tags::create(&pool, "painted", Some(CANARY)).await.unwrap().id;
    repository::tags::attach(&pool, "object", seed.gadget.0, painted).await.unwrap();
    let mut h = H::start(env).await;
    let (ws, clamp, widget) = (seed.workshop.0, seed.clamp.0, seed.widget.0);
    let extra = h.outside_file("extra.md", b"# extra public doc\n");
    let private_file = h.env.lib.root().join(h.rel_path(seed.diary.0).await);

    let f = h.ok("create_folder", json!({"name": "Shelf"})).await;
    h.ok("create_object", json!({"folder_id": ws, "name": "Spare Part", "notes": "public spare"})).await;
    h.ok("rename_folder", json!({"id": seed.jigs.0, "name": "Shelf"})).await;
    h.ok("update_object", json!({"id": widget, "name": "Spare Part", "notes": "public widget notes"})).await;
    h.ok("move_object", json!({"id": seed.holder.0, "to_root": true})).await;
    h.ok("move_folder", json!({"id": seed.jigs.0, "parent_id": id_of(&f)})).await;
    h.ok("move_folder", json!({"id": ws, "to_top_level": true})).await;
    h.ok("add_tag", json!({"object_id": clamp, "tag": "stash"})).await;
    h.ok("add_tag", json!({"object_id": clamp, "tag": "painted"})).await;
    h.ok("add_tag", json!({"object_id": widget, "tag": "tools"})).await;
    h.ok("remove_tag", json!({"object_id": widget, "tag": "stash"})).await;
    h.ok("write_doc", json!({"asset_id": seed.clamp_doc.0, "content": "# rewritten public doc\n"})).await;
    h.ok("add_file_from_path", json!({"object_id": clamp, "path": path_arg(&extra)})).await;
    for (tool, args) in [
        ("update_object", json!({"id": seed.gadget.0, "notes": "x"})),
        ("move_object", json!({"id": seed.bracket.0, "to_root": true})),
        ("move_object", json!({"id": spare.0, "folder_id": ws})),
        ("write_doc", json!({"asset_id": seed.diary.0, "content": "x"})),
        ("add_tag", json!({"object_id": seed.nested.0, "tag": "tools"})),
        ("remove_tag", json!({"object_id": seed.gadget.0, "tag": "stash"})),
        ("create_folder", json!({"parent_id": shelf.0, "name": "Shelf"})),
        ("rename_folder", json!({"id": shelf.0, "name": "Shelf"})),
        ("move_folder", json!({"id": ws, "parent_id": seed.deep.0})),
        ("add_file_from_path", json!({"object_id": seed.gadget.0, "path": path_arg(&extra)})),
        ("add_file_from_path", json!({"object_id": clamp, "path": path_arg(&private_file)})),
        ("import_from_url", json!({"url": "https://github.com/a/b", "folder_id": seed.vault.0})),
    ] {
        h.fail(tool, args).await;
    }

    sweep(&mut h).await;
    assert!(h.p.calls > 150, "probe ran {} calls", h.p.calls);
    for needle in ["Shelf", "Spare Part", "public spare", "stash", "painted", "rewritten public doc", "extra.md", "Bench Clamp"] {
        assert!(h.p.seen.contains(needle), "public result missing: {needle}");
    }
    let lt = h.read("list_tags", json!({})).await;
    let tags = lt["structuredContent"]["tags"].as_array().unwrap().clone();
    let stash = tags.iter().find(|t| t["name"] == "stash").unwrap();
    assert_eq!(stash["usage_count"], 1, "private uses are not counted");
    assert!(uncolored(tags.iter().find(|t| t["name"] == "painted").unwrap()));
    let g_tags: HashSet<String> = repository::objects::get_full(&pool, seed.gadget).await.unwrap().tags.into_iter().map(|t| t.name).collect();
    assert!(g_tags.contains("stash") && g_tags.contains("painted"), "{g_tags:?}");
    h.mcp.stop().await;
}

/// `git http-backend` behind a tiny CGI bridge on 127.0.0.1, serving one fixture repository.
struct GitServer {
    port: u16,
    hits: Arc<AtomicUsize>,
    _dir: tempfile::TempDir,
}

impl GitServer {
    async fn start() -> Option<Self> {
        let probe = std::process::Command::new("git").arg("--version").output().ok()?;
        if !probe.status.success() {
            return None;
        }
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(work.join("sub")).unwrap();
        std::fs::write(work.join("part.stl"), STL).unwrap();
        std::fs::write(work.join("README.md"), "# Widget\n").unwrap();
        std::fs::write(work.join("sub/photo.png"), png("widget")).unwrap();
        let srv = dir.path().join("srv/fixtures");
        std::fs::create_dir_all(&srv).unwrap();
        let git = |args: &[&str], cwd: &Path| {
            let ok = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"])
                .args(args)
                .current_dir(cwd)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q"], &work);
        git(&["add", "-A"], &work);
        git(&["commit", "-qm", "init"], &work);
        git(&["clone", "-q", "--bare", work.to_str().unwrap(), srv.join("widget.git").to_str().unwrap()], dir.path());

        let hits = Arc::new(AtomicUsize::new(0));
        let app = axum::Router::new().fallback(git_cgi).with_state((dir.path().join("srv"), hits.clone()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Some(Self { port, hits, _dir: dir })
    }

    fn url(&self, repo: &str) -> String {
        format!("http://127.0.0.1:{}/{repo}", self.port)
    }

    /// Requests the server has received.
    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

async fn git_cgi(
    axum::extract::State((root, hits)): axum::extract::State<(PathBuf, Arc<AtomicUsize>)>,
    req: axum::extract::Request,
) -> axum::response::Response {
    use tokio::io::AsyncWriteExt;
    hits.fetch_add(1, Ordering::SeqCst);
    let (parts, body) = req.into_parts();
    let body = axum::body::to_bytes(body, 64 << 20).await.unwrap_or_default();
    let header = |name: &str| parts.headers.get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
    let mut cmd = tokio::process::Command::new("git");
    cmd.arg("http-backend")
        .env("GIT_PROJECT_ROOT", &root)
        .env("GIT_HTTP_EXPORT_ALL", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("REQUEST_METHOD", parts.method.as_str())
        .env("PATH_INFO", parts.uri.path())
        .env("QUERY_STRING", parts.uri.query().unwrap_or(""))
        .env("CONTENT_TYPE", header("content-type").unwrap_or_default())
        .env("CONTENT_LENGTH", body.len().to_string())
        .env("REMOTE_ADDR", "127.0.0.1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(enc) = header("content-encoding") {
        cmd.env("HTTP_CONTENT_ENCODING", enc);
    }
    if let Some(proto) = header("git-protocol") {
        cmd.env("GIT_PROTOCOL", proto);
    }
    let mut child = cmd.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let writer = tokio::spawn(async move {
        let _ = stdin.write_all(&body).await;
    });
    let out = child.wait_with_output().await.unwrap();
    let _ = writer.await;

    let raw = out.stdout;
    let (head, rest) = match raw.windows(4).position(|w| w == b"\r\n\r\n") {
        Some(i) => (&raw[..i], &raw[i + 4..]),
        None => match raw.windows(2).position(|w| w == b"\n\n") {
            Some(i) => (&raw[..i], &raw[i + 2..]),
            None => (&raw[..0], &raw[..]),
        },
    };
    let mut status = 200u16;
    let mut resp = axum::response::Response::builder();
    for line in String::from_utf8_lossy(head).lines() {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("status") {
                status = v.trim().get(..3).and_then(|c| c.parse().ok()).unwrap_or(500);
            } else {
                resp = resp.header(k.trim(), v.trim());
            }
        }
    }
    resp.status(status).body(axum::body::Body::from(rest.to_vec())).unwrap()
}
