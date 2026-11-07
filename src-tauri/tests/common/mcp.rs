//! MCP-over-HTTP helpers shared by the server tests.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use benchvault_lib::mcp::{McpController, McpDeps};
use reqwest::{header, StatusCode};
use serde_json::{json, Value};

use super::{Env, CANARY};

pub const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
pub const PROTOCOL: &str = "2025-06-18";
pub const READ_TOOLS: [&str; 7] = [
    "get_asset_image",
    "get_object",
    "list_folders",
    "list_objects",
    "list_tags",
    "read_asset_text",
    "search",
];
pub const WRITE_TOOLS: [&str; 11] = [
    "add_file_from_path",
    "add_tag",
    "create_folder",
    "create_object",
    "import_from_url",
    "move_folder",
    "move_object",
    "remove_tag",
    "rename_folder",
    "update_object",
    "write_doc",
];
pub const FORBIDDEN_KEYS: [&str; 6] = ["relative_path", "sha256", "metadata_json", "is_private", "deleted_at", "dir_name"];
pub const MISSING: i64 = 999_999;

pub fn controller(env: &Env) -> McpController {
    McpController::new(McpDeps {
        pool: env.pool.clone(),
        library: Arc::clone(&env.lib),
        write_enabled: Arc::new(AtomicBool::new(false)),
        on_change: Arc::new(|| {}),
    })
}

/// Controller with write access set as given and a counter of change notifications.
pub fn counting_controller(env: &Env, write: bool) -> (McpController, Arc<AtomicUsize>) {
    let count = Arc::new(AtomicUsize::new(0));
    let c = Arc::clone(&count);
    let mcp = McpController::new(McpDeps {
        pool: env.pool.clone(),
        library: Arc::clone(&env.lib),
        write_enabled: Arc::new(AtomicBool::new(write)),
        on_change: Arc::new(move || {
            c.fetch_add(1, Ordering::SeqCst);
        }),
    });
    (mcp, count)
}

pub fn all_tools() -> Vec<&'static str> {
    let mut all: Vec<&str> = READ_TOOLS.iter().chain(WRITE_TOOLS.iter()).copied().collect();
    all.sort();
    all
}

pub fn http() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(60)).build().unwrap()
}

pub fn init_body() -> Value {
    json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
        "protocolVersion": PROTOCOL, "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}}})
}

/// JSON-RPC message with `id` from an SSE-framed (or plain JSON) response body.
pub fn message(raw: &str, id: i64) -> Value {
    let msgs: Vec<Value> = if raw.trim_start().starts_with('{') {
        vec![serde_json::from_str(raw).unwrap()]
    } else {
        raw.lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .map(str::trim)
            .filter_map(|d| serde_json::from_str(d).ok())
            .collect()
    };
    msgs.into_iter().find(|m| m["id"] == json!(id)).unwrap_or_else(|| panic!("no reply {id} in {raw}"))
}

pub struct Session {
    pub http: reqwest::Client,
    pub url: String,
    pub token: String,
    pub id: Option<String>,
    pub next: i64,
}

impl Session {
    pub fn new(port: u16, token: &str) -> Self {
        Self { http: http(), url: format!("http://127.0.0.1:{port}/mcp"), token: token.into(), id: None, next: 0 }
    }

    pub fn post(&self, body: &Value) -> reqwest::RequestBuilder {
        let mut rb = self
            .http
            .post(&self.url)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .bearer_auth(&self.token)
            .body(body.to_string());
        if let Some(id) = &self.id {
            rb = rb.header("mcp-session-id", id).header("mcp-protocol-version", PROTOCOL);
        }
        rb
    }

    pub async fn initialize(&mut self) -> Value {
        let resp = self.post(&init_body()).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        self.id = resp.headers().get("mcp-session-id").map(|v| v.to_str().unwrap().to_string());
        assert!(self.id.is_some(), "initialize returned no session id");
        let reply = message(&resp.text().await.unwrap(), 0);
        let ack = self.post(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).send().await.unwrap();
        assert_eq!(ack.status(), StatusCode::ACCEPTED);
        reply["result"].clone()
    }

    pub async fn request(&mut self, method: &str, params: Value) -> (StatusCode, String) {
        self.next += 1;
        let body = json!({"jsonrpc": "2.0", "id": self.next, "method": method, "params": params});
        let resp = self.post(&body).send().await.unwrap();
        (resp.status(), resp.text().await.unwrap())
    }

    /// Raw body plus the `result` of a tools/call.
    pub async fn call(&mut self, tool: &str, args: Value) -> (String, Value) {
        let (status, raw) = self.request("tools/call", json!({"name": tool, "arguments": args})).await;
        assert_eq!(status, StatusCode::OK, "{tool}: {raw}");
        let result = message(&raw, self.next)["result"].clone();
        assert!(result.is_object(), "{tool} {args}: no result in {raw}");
        (raw, result)
    }

    /// Raw body plus the whole JSON-RPC reply, for calls that may fail at the protocol level.
    pub async fn call_raw(&mut self, tool: &str, args: Value) -> (String, Value) {
        let (status, raw) = self.request("tools/call", json!({"name": tool, "arguments": args})).await;
        assert_eq!(status, StatusCode::OK, "{tool}: {raw}");
        let reply = message(&raw, self.next);
        (raw, reply)
    }

    pub async fn tools(&mut self) -> Vec<Value> {
        let (status, raw) = self.request("tools/list", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{raw}");
        message(&raw, self.next)["result"]["tools"].as_array().unwrap().clone()
    }

    pub async fn tool_names(&mut self) -> Vec<String> {
        let mut names: Vec<String> =
            self.tools().await.iter().map(|t| t["name"].as_str().unwrap().to_string()).collect();
        names.sort();
        names
    }

    pub async fn open_stream(&self) -> reqwest::Response {
        let resp = self
            .http
            .get(&self.url)
            .header(header::ACCEPT, "text/event-stream")
            .bearer_auth(&self.token)
            .header("mcp-session-id", self.id.as_deref().unwrap())
            .header("mcp-protocol-version", PROTOCOL)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        resp
    }
}

/// Every response body seen, checked one by one.
pub struct Probe {
    pub forbidden_paths: Vec<String>,
    pub forbidden_strings: Vec<String>,
    pub seen: String,
    pub calls: usize,
}

impl Probe {
    pub fn new(env: &Env) -> Self {
        let mut forbidden_paths = vec![env.root.display().to_string(), env.lib.root().display().to_string()];
        if let Ok(c) = env.root.canonicalize() {
            forbidden_paths.push(c.display().to_string());
        }
        Self { forbidden_paths, forbidden_strings: Vec::new(), seen: String::new(), calls: 0 }
    }

    pub fn check(&mut self, label: &str, raw: &str) {
        self.calls += 1;
        assert!(!raw.contains(CANARY), "{label} leaked CANARY: {raw}");
        for key in FORBIDDEN_KEYS {
            assert!(!raw.contains(key), "{label} exposes {key}: {raw}");
        }
        for p in &self.forbidden_paths {
            assert!(!raw.contains(p.as_str()), "{label} exposes a path: {raw}");
        }
        for s in &self.forbidden_strings {
            assert!(!raw.contains(s.as_str()), "{label} exposes a secret: {raw}");
        }
        self.seen.push_str(raw);
    }
}

pub fn error_shape(result: &Value, id: i64) -> String {
    assert_eq!(result["isError"], true, "{result}");
    result.to_string().replace(&id.to_string(), "<id>")
}

pub async fn ids(env: &Env, table: &str) -> Vec<i64> {
    sqlx::query_scalar(&format!("SELECT id FROM {table} ORDER BY id")).fetch_all(&env.pool).await.unwrap()
}
