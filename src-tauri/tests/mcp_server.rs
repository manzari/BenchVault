//! The embedded MCP server over real HTTP: auth, tool list, CANARY privacy, output hygiene and
//! lifecycle.

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use benchvault_lib::commands::mcp::sync_server;
use benchvault_lib::mcp::McpRuntimeStatus;
use benchvault_lib::service::mcp_settings::{self, McpAccess};
use benchvault_lib::service::ServiceError;
use common::mcp::{
    all_tools, controller, error_shape, http, ids, init_body, message, Probe, Session, MISSING,
    READ_TOOLS, TOKEN,
};
use common::{png, seed_canary, setup, Seed, CANARY};
use reqwest::{header, StatusCode};
use serde_json::{json, Value};

/// Reads the stream until `needle` shows up (true), it ends, or `wait` passes (false).
async fn stream_sees(resp: &mut reqwest::Response, needle: &str, wait: Duration) -> bool {
    let deadline = Instant::now() + wait;
    let mut buf = String::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, resp.chunk()).await {
            Ok(Ok(Some(bytes))) => {
                buf.push_str(&String::from_utf8_lossy(&bytes));
                if buf.contains(needle) {
                    return true;
                }
            }
            _ => return false,
        }
    }
}

/// True when the stream closes (cleanly or with an error) within `wait`.
async fn stream_ends(resp: &mut reqwest::Response, wait: Duration) -> bool {
    let deadline = Instant::now() + wait;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, resp.chunk()).await {
            Ok(Ok(Some(_))) => continue,
            Ok(_) => return true,
            Err(_) => return false,
        }
    }
}

async fn status_of(url: &str, auth: Option<&str>, extra: &[(header::HeaderName, String)]) -> StatusCode {
    let mut rb = http()
        .post(url)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .body(init_body().to_string());
    if let Some(a) = auth {
        rb = rb.header(header::AUTHORIZATION, a);
    }
    for (k, v) in extra {
        rb = rb.header(k.clone(), v);
    }
    rb.send().await.unwrap().status()
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejects_missing_or_wrong_token_bad_host_and_any_origin() {
    let env = setup().await;
    let mcp = controller(&env);
    let port = mcp.start(0, TOKEN).await.unwrap().port();
    let url = format!("http://127.0.0.1:{port}/mcp");
    let good = format!("Bearer {TOKEN}");
    let other_port = if port == u16::MAX { port - 1 } else { port + 1 };

    assert_eq!(status_of(&url, None, &[]).await, StatusCode::UNAUTHORIZED);
    assert_eq!(status_of(&url, Some(&format!("Bearer {TOKEN}x")), &[]).await, StatusCode::UNAUTHORIZED);
    assert_eq!(status_of(&url, Some(&format!("Bearer {}", &TOKEN[1..])), &[]).await, StatusCode::UNAUTHORIZED);
    assert_eq!(status_of(&url, Some("Bearer "), &[]).await, StatusCode::UNAUTHORIZED);
    assert_eq!(status_of(&url, Some(&format!("Basic {TOKEN}")), &[]).await, StatusCode::UNAUTHORIZED);
    assert_eq!(status_of(&url, Some(TOKEN), &[]).await, StatusCode::UNAUTHORIZED);

    for host in [format!("evil.example:{port}"), format!("127.0.0.1:{other_port}"), "localhost".into()] {
        assert_eq!(status_of(&url, Some(&good), &[(header::HOST, host.clone())]).await, StatusCode::FORBIDDEN, "{host}");
    }
    for origin in ["http://evil.example".to_string(), format!("http://127.0.0.1:{port}"), "null".into()] {
        assert_eq!(status_of(&url, Some(&good), &[(header::ORIGIN, origin.clone())]).await, StatusCode::FORBIDDEN, "{origin}");
    }
    assert_eq!(status_of(&url, Some(&good), &[(header::HOST, format!("localhost:{port}"))]).await, StatusCode::OK);
    assert_eq!(status_of(&url, Some(&format!("bearer {TOKEN}")), &[]).await, StatusCode::OK);

    let resp = http().post(&url).body("{}").send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(resp.headers().get(header::WWW_AUTHENTICATE).unwrap(), "Bearer");

    let mut s = Session::new(port, TOKEN);
    let init = s.initialize().await;
    assert_eq!(init["serverInfo"]["name"], "benchvault");
    let instructions = init["instructions"].as_str().unwrap();
    assert!(instructions.contains("integers") && instructions.contains("not found") && instructions.contains("read-only"));
    mcp.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lists_exactly_the_read_tools_annotated_read_only() {
    let env = setup().await;
    let mcp = controller(&env);
    let port = mcp.start(0, TOKEN).await.unwrap().port();
    let mut s = Session::new(port, TOKEN);
    s.initialize().await;

    let (status, raw) = s.request("tools/list", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    let tools = message(&raw, s.next)["result"]["tools"].as_array().unwrap().clone();
    let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    names.sort();
    assert_eq!(names, READ_TOOLS);
    for t in &tools {
        let name = &t["name"];
        assert_eq!(t["annotations"]["readOnlyHint"], true, "{name}");
        assert_eq!(t["inputSchema"]["type"], "object", "{name}");
        assert!(t["description"].as_str().is_some_and(|d| d.len() > 40), "{name}");
    }

    mcp.set_write_enabled(true).await;
    assert_eq!(s.tool_names().await, all_tools(), "write tools join the same session");
    mcp.set_write_enabled(false).await;
    assert_eq!(s.tool_names().await, READ_TOOLS);
    mcp.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn canary_never_crosses_the_http_boundary() {
    let env = setup().await;
    let seed: Seed = seed_canary(&env).await;
    let mcp = controller(&env);
    let port = mcp.start(0, TOKEN).await.unwrap().port();
    let mut s = Session::new(port, TOKEN);
    let init = s.initialize().await;

    let mut p = Probe::new(&env);
    p.check("initialize", &init.to_string());
    let (_, raw) = s.request("tools/list", json!({})).await;
    assert!(!raw.contains(CANARY));

    let (raw, folders) = s.call("list_folders", json!({})).await;
    p.check("list_folders", &raw);
    let paths: Vec<&str> = folders["structuredContent"]["folders"].as_array().unwrap().iter().map(|f| f["path"].as_str().unwrap()).collect();
    assert_eq!(paths, ["Workshop/Jigs", "Workshop"]);
    let (raw, _) = s.call("list_tags", json!({})).await;
    p.check("list_tags", &raw);

    for id in ids(&env, "folders").await.into_iter().chain([MISSING]) {
        let (raw, res) = s.call("list_objects", json!({"folder_id": id})).await;
        p.check(&format!("list_objects(folder {id})"), &raw);
        let hidden = id == seed.vault.0 || id == seed.deep.0 || id == MISSING;
        assert_eq!(res["isError"] == true, hidden, "folder {id}: {res}");
    }
    for args in [
        json!({}),
        json!({"root_only": true}),
        json!({"tag": "tools"}),
        json!({"tag": "CANARY-only"}),
        json!({"tag": "manual"}),
        json!({"limit": 1, "offset": 1}),
        json!({"limit": 10_000, "offset": -5}),
        json!({"folder_id": seed.workshop.0, "root_only": true}),
        json!({"folder_id": "x"}),
        json!({"bogus": 1}),
    ] {
        let (raw, _) = s.call("list_objects", args.clone()).await;
        p.check(&format!("list_objects({args})"), &raw);
    }
    let (_, all) = s.call("list_objects", json!({})).await;
    let page = &all["structuredContent"];
    assert_eq!(page["total"], 3);
    let names: Vec<&str> = page["items"].as_array().unwrap().iter().map(|o| o["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["Bench Clamp", "Root Widget", "Shared Holder"]);

    let hidden_objects = [seed.gadget.0, seed.nested.0, seed.bracket.0];
    for id in ids(&env, "objects").await.into_iter().chain([MISSING]) {
        let (raw, res) = s.call("get_object", json!({"id": id})).await;
        p.check(&format!("get_object({id})"), &raw);
        assert_eq!(res["isError"] == true, hidden_objects.contains(&id) || id == MISSING, "object {id}");
    }
    let (_, clamp) = s.call("get_object", json!({"id": seed.clamp.0})).await;
    let clamp = &clamp["structuredContent"];
    assert_eq!(clamp["name"], "Bench Clamp");
    assert_eq!(clamp["tags"][0]["name"], "tools");
    assert_eq!(clamp["assets"].as_array().unwrap().len(), 3);

    let public_assets = [seed.clamp_doc.0, seed.clamp_img.0, seed.clamp_gcode.0, seed.holder_scad.0, seed.widget_txt.0];
    for id in ids(&env, "assets").await.into_iter().chain([MISSING]) {
        for (tool, args) in [
            ("read_asset_text", json!({"asset_id": id})),
            ("read_asset_text", json!({"asset_id": id, "max_bytes": 8})),
            ("get_asset_image", json!({"asset_id": id})),
        ] {
            let (raw, res) = s.call(tool, args).await;
            p.check(&format!("{tool}({id})"), &raw);
            if !public_assets.contains(&id) {
                assert!(error_shape(&res, id).contains("not found: asset <id>"), "{tool}({id}): {res}");
            }
        }
    }
    let (_, doc) = s.call("read_asset_text", json!({"asset_id": seed.clamp_doc.0})).await;
    assert_eq!(doc["structuredContent"]["text"], "# Clamp\npublic doc body\n");
    assert_eq!(doc["structuredContent"]["truncated"], false);
    let (_, img) = s.call("get_asset_image", json!({"asset_id": seed.clamp_img.0})).await;
    let block = &img["content"][0];
    assert_eq!((block["type"].as_str(), block["mimeType"].as_str()), (Some("image"), Some("image/png")));
    let bytes = base64::engine::general_purpose::STANDARD.decode(block["data"].as_str().unwrap()).unwrap();
    assert_eq!(bytes, png("public pixels"));

    let terms = [
        "CANARY", "canary", "secret", "gadget", "vault", "deep", "nested", "thing", "hidden", "bracket",
        "diary", "readme", "photo", "cover", "project", "print", "orphan", "notes", "clamp", "author",
        "holder", "widget", "workshop", "jigs", "png", "txt", "md", "CANARY clamp", "\"CANARY\"", "CAN*",
    ];
    let kind_sets = [
        Value::Null,
        json!([]),
        json!(["object"]),
        json!(["folder"]),
        json!(["asset"]),
        json!(["asset", "object", "folder", "object"]),
    ];
    for term in terms {
        for kinds in &kind_sets {
            let (raw, res) = s.call("search", json!({"query": term, "kinds": kinds, "limit": 100})).await;
            p.check(&format!("search({term:?}, {kinds})"), &raw);
            assert_ne!(res["isError"], true, "search({term:?}, {kinds}): {res}");
        }
    }
    let (_, hits) = s.call("search", json!({"query": "CANARY"})).await;
    assert_eq!(hits["structuredContent"]["hits"], json!([]));
    let (_, hits) = s.call("search", json!({"query": "clamp"})).await;
    let hits = hits["structuredContent"]["hits"].as_array().unwrap().clone();
    assert!(hits.iter().any(|h| h["kind"] == "object" && h["id"] == seed.clamp.0));
    assert!(hits.iter().any(|h| h["kind"] == "asset" && h["id"] == seed.clamp_doc.0));

    for needle in [
        "Workshop", "Jigs", "Bench Clamp", "Root Widget", "Shared Holder", "public author",
        "https://example.com/public", "clamp-notes.md", "holder.scad", "public doc body",
        "public widget text", "workshop-area", "manual", "tools",
    ] {
        assert!(p.seen.contains(needle), "public data missing from results: {needle}");
    }
    assert!(p.calls > 200, "probe ran {} calls", p.calls);
    mcp.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hidden_and_missing_ids_give_identical_tool_errors() {
    let env = setup().await;
    let seed = seed_canary(&env).await;
    let mcp = controller(&env);
    let port = mcp.start(0, TOKEN).await.unwrap().port();
    let mut s = Session::new(port, TOKEN);
    s.initialize().await;

    let cases: [(&str, &str, i64, i64); 7] = [
        ("get_object", "id", seed.gadget.0, MISSING),
        ("get_object", "id", seed.bracket.0, MISSING),
        ("list_objects", "folder_id", seed.vault.0, MISSING),
        ("list_objects", "folder_id", seed.deep.0, MISSING),
        ("read_asset_text", "asset_id", seed.diary.0, MISSING),
        ("get_asset_image", "asset_id", seed.photo.0, MISSING),
        ("get_asset_image", "asset_id", seed.shared_img.0, MISSING),
    ];
    for (tool, key, hidden, missing) in cases {
        let (_, h) = s.call(tool, json!({ key: hidden })).await;
        let (_, m) = s.call(tool, json!({ key: missing })).await;
        assert_eq!(error_shape(&h, hidden), error_shape(&m, missing), "{tool}");
        let text = m["content"][0]["text"].as_str().unwrap();
        assert!(text.starts_with("not found: "), "{tool}: {text}");
    }
    mcp.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_toggle_notifies_open_sessions() {
    let env = setup().await;
    let mcp = controller(&env);
    let port = mcp.start(0, TOKEN).await.unwrap().port();
    let mut s = Session::new(port, TOKEN);
    s.initialize().await;
    let mut stream = s.open_stream().await;

    let mut seen = false;
    for i in 0..10 {
        mcp.set_write_enabled(i % 2 == 0).await;
        if stream_sees(&mut stream, "notifications/tools/list_changed", Duration::from_millis(500)).await {
            seen = true;
            break;
        }
    }
    assert!(seen, "no tools/list_changed after toggling write access");
    mcp.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_restart_and_port_conflicts() {
    let env = setup().await;
    let mcp = controller(&env);
    let first = mcp.start(0, TOKEN).await.unwrap();
    assert_eq!(mcp.status().await, McpRuntimeStatus { running: true, addr: Some(first), error: None });
    let mut s = Session::new(first.port(), TOKEN);
    s.initialize().await;
    let mut stream = s.open_stream().await;

    let t = Instant::now();
    mcp.stop().await;
    assert!(t.elapsed() < Duration::from_secs(2), "stop took {:?}", t.elapsed());
    assert!(stream_ends(&mut stream, Duration::from_secs(2)).await, "SSE stream outlived stop");
    assert_eq!(mcp.status().await, McpRuntimeStatus::default());
    assert!(http().post(format!("http://{first}/mcp")).send().await.is_err(), "old port still open");

    let port = free_port();
    let second = mcp.restart(port, TOKEN).await.unwrap();
    assert_eq!(second.port(), port);
    let mut stale = Session::new(port, TOKEN);
    stale.id = s.id.clone();
    let (status, _) = stale.request("tools/list", json!({})).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "stale session accepted");
    let mut s2 = Session::new(port, TOKEN);
    s2.initialize().await;
    assert_eq!(s2.tool_names().await.len(), READ_TOOLS.len());

    assert_eq!(mcp.ensure_running(port, TOKEN).await.unwrap(), second);
    assert_eq!(s2.tool_names().await.len(), READ_TOOLS.len(), "no-op ensure must keep sessions");
    let new_token = TOKEN.replace('0', "f");
    mcp.ensure_running(port, &new_token).await.unwrap();
    assert_eq!(status_of(&format!("http://{second}/mcp"), Some(&format!("Bearer {TOKEN}")), &[]).await, StatusCode::UNAUTHORIZED);
    assert_eq!(status_of(&format!("http://{second}/mcp"), Some(&format!("Bearer {new_token}")), &[]).await, StatusCode::OK);

    let blocker = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let busy = blocker.local_addr().unwrap().port();
    let err = mcp.start(busy, TOKEN).await.unwrap_err();
    assert!(err.contains(&busy.to_string()), "{err}");
    let st = mcp.status().await;
    assert!(!st.running && st.addr.is_none());
    assert_eq!(st.error.as_deref(), Some(err.as_str()));
    assert!(mcp.start(0, "short").await.is_err());

    let recovered = mcp.start(0, TOKEN).await.unwrap();
    assert_eq!(mcp.status().await, McpRuntimeStatus { running: true, addr: Some(recovered), error: None });
    mcp.stop().await;
    drop(blocker);
}

#[tokio::test]
async fn controller_spawned_on_another_task_survives_it() {
    let env = setup().await;
    let mcp = Arc::new(controller(&env));
    let spawned = Arc::clone(&mcp);
    let addr = tokio::spawn(async move { spawned.start(0, TOKEN).await }).await.unwrap().unwrap();
    let mut s = Session::new(addr.port(), TOKEN);
    s.initialize().await;
    assert_eq!(s.tool_names().await.len(), READ_TOOLS.len());
    mcp.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_drive_the_server() {
    let env = setup().await;
    let pool = &env.pool;
    let mcp = controller(&env);

    let s = mcp_settings::load(pool).await.unwrap();
    assert!(!s.enabled && s.token.is_none() && s.access == McpAccess::Read);
    assert_eq!(s.port, mcp_settings::DEFAULT_PORT);
    for bad in [0, 80, 1023, 65_536, -1] {
        assert!(matches!(mcp_settings::set_port(pool, bad).await, Err(ServiceError::Validation(_))), "{bad}");
    }
    let port = free_port();
    mcp_settings::set_port(pool, port as i64).await.unwrap();

    let off = sync_server(pool, &mcp).await.unwrap();
    assert!(!off.running && !off.enabled && off.token.is_none() && off.error.is_none());

    mcp_settings::set_enabled(pool, true).await.unwrap();
    let on = sync_server(pool, &mcp).await.unwrap();
    let token = on.token.clone().unwrap();
    assert!(on.running && on.enabled && on.error.is_none(), "{on:?}");
    assert_eq!((on.port, on.url.as_str()), (port, format!("http://127.0.0.1:{port}/mcp").as_str()));
    assert_eq!(token.len(), 64);
    let mut sess = Session::new(port, &token);
    sess.initialize().await;

    mcp_settings::set_access(pool, McpAccess::Write).await.unwrap();
    let w = sync_server(pool, &mcp).await.unwrap();
    assert_eq!(w.access, McpAccess::Write);
    assert!(mcp.write_enabled());
    assert_eq!(sess.tool_names().await, all_tools(), "access change must not restart");

    mcp_settings::regenerate_token(pool).await.unwrap();
    let rotated = sync_server(pool, &mcp).await.unwrap();
    let new_token = rotated.token.clone().unwrap();
    assert_ne!(new_token, token);
    let url = rotated.url.clone();
    assert_eq!(status_of(&url, Some(&format!("Bearer {token}")), &[]).await, StatusCode::UNAUTHORIZED);
    assert_eq!(status_of(&url, Some(&format!("Bearer {new_token}")), &[]).await, StatusCode::OK);

    mcp_settings::set_enabled(pool, false).await.unwrap();
    let off = sync_server(pool, &mcp).await.unwrap();
    assert!(!off.running && off.error.is_none());
    assert_eq!(off.token.as_deref(), Some(new_token.as_str()), "disabling keeps the token");

    let blocker = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let busy = blocker.local_addr().unwrap().port();
    mcp_settings::set_port(pool, busy as i64).await.unwrap();
    mcp_settings::set_enabled(pool, true).await.unwrap();
    let blocked = sync_server(pool, &mcp).await.unwrap();
    assert!(blocked.enabled && !blocked.running && blocked.error.is_some(), "{blocked:?}");
    mcp.stop().await;
}
