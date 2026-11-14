//! `benchvault mcp`: the stdio bridge against the real server over HTTP.

mod common;

use std::collections::HashMap;
use std::time::Duration;

use benchvault_lib::mcp::McpController;
use benchvault_lib::mcp_bridge::{self, BridgeError, Endpoint};
use benchvault_lib::service::mcp_settings;
use common::mcp::{all_tools, controller, init_body, READ_TOOLS};
use common::{seed_canary, setup, Env, CANARY};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, ReadHalf, WriteHalf};
use tokio::task::JoinHandle;

const WAIT: Duration = Duration::from_secs(10);
const LIST_CHANGED: &str = "notifications/tools/list_changed";

struct Client {
    input: WriteHalf<DuplexStream>,
    output: Lines<BufReader<ReadHalf<DuplexStream>>>,
    bridge: JoinHandle<Result<(), BridgeError>>,
}

impl Client {
    fn start(ep: Endpoint) -> Self {
        let (ours, theirs) = tokio::io::duplex(1 << 16);
        let (r, w) = tokio::io::split(theirs);
        let bridge = tokio::spawn(mcp_bridge::run(ep, r, w));
        let (r, w) = tokio::io::split(ours);
        Self { input: w, output: BufReader::new(r).lines(), bridge }
    }

    async fn send_raw(&mut self, line: &str) {
        let _ = self.input.write_all(format!("{line}\n").as_bytes()).await;
    }

    async fn send(&mut self, msg: Value) {
        self.send_raw(&msg.to_string()).await;
    }

    /// Next stdout line within `wait`; `None` when the bridge closed its output.
    async fn next_within(&mut self, wait: Duration) -> Result<Option<Value>, ()> {
        match tokio::time::timeout(wait, self.output.next_line()).await {
            Ok(line) => Ok(line.unwrap().map(|l| serde_json::from_str(&l).unwrap())),
            Err(_) => Err(()),
        }
    }

    async fn reply(&mut self, id: i64) -> Value {
        loop {
            let m = self.next_within(WAIT).await.expect("no reply in time").expect("output ended");
            if m.get("method").is_none() && m["id"] == json!(id) {
                return m;
            }
        }
    }

    async fn request(&mut self, id: i64, method: &str, params: Value) -> Value {
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})).await;
        self.reply(id).await
    }

    async fn initialize(&mut self) -> Value {
        self.send(init_body()).await;
        let reply = self.reply(0).await;
        self.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).await;
        reply
    }

    async fn sees(&mut self, method: &str, wait: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            match self.next_within(left).await {
                Ok(Some(m)) if m["method"] == method => return true,
                Ok(Some(_)) => continue,
                _ => return false,
            }
        }
    }

    async fn result(self) -> Result<(), BridgeError> {
        tokio::time::timeout(WAIT, self.bridge).await.expect("bridge did not stop").unwrap()
    }

    async fn finish(self) -> Result<(), BridgeError> {
        let Client { mut input, output, bridge } = self;
        input.shutdown().await.unwrap();
        let res = tokio::time::timeout(WAIT, bridge).await.expect("bridge did not stop").unwrap();
        drop(output);
        res
    }
}

/// Starts the server the way the app does and resolves the endpoint like `benchvault mcp`,
/// through a second, read-only connection to the database.
async fn serve(env: &Env) -> (McpController, Endpoint) {
    mcp_settings::set_enabled(&env.pool, true).await.unwrap();
    let token = mcp_settings::ensure_token(&env.pool).await.unwrap();
    let mcp = controller(env);
    let addr = mcp.start(0, &token).await.unwrap();
    mcp_settings::set_port(&env.pool, addr.port() as i64).await.unwrap();
    let ro = mcp_bridge::open_db(&env.root.join("benchvault.db")).await.unwrap();
    let ep = mcp_bridge::endpoint(&ro).await.unwrap();
    assert_eq!(ep.token, token);
    (mcp, ep)
}

fn tool_names(reply: &Value) -> Vec<String> {
    let mut names: Vec<String> = reply["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    names.sort();
    names
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relays_a_session() {
    let env = setup().await;
    seed_canary(&env).await;
    let (mcp, ep) = serve(&env).await;
    let mut c = Client::start(ep);

    c.send_raw("not json").await;
    let bad = c.next_within(WAIT).await.unwrap().unwrap();
    assert_eq!(bad["error"]["code"], -32700, "{bad}");
    assert_eq!(bad["id"], Value::Null);

    let init = c.initialize().await;
    assert!(init["result"]["protocolVersion"].is_string(), "{init}");
    assert_eq!(tool_names(&c.request(1, "tools/list", json!({})).await), READ_TOOLS);

    let folders = c.request(2, "tools/call", json!({"name": "list_folders", "arguments": {}})).await;
    let raw = folders.to_string();
    assert!(raw.contains("Workshop"), "{raw}");
    assert!(!raw.contains(CANARY), "{raw}");

    c.send(json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "list_tags", "arguments": {}}}))
        .await;
    c.send(json!({"jsonrpc": "2.0", "id": 4, "method": "ping"})).await;
    let mut got = HashMap::new();
    while got.len() < 2 {
        let m = c.next_within(WAIT).await.unwrap().unwrap();
        if let Some(id) = m["id"].as_i64() {
            got.insert(id, m);
        }
    }
    assert!(got[&3]["result"].is_object() && got[&4]["result"].is_object(), "{got:?}");

    let mut seen = false;
    for i in 0..10 {
        mcp.set_write_enabled(i % 2 == 0).await;
        if c.sees(LIST_CHANGED, Duration::from_millis(500)).await {
            seen = true;
            break;
        }
    }
    assert!(seen, "tools/list_changed was not relayed");
    mcp.set_write_enabled(true).await;
    assert_eq!(tool_names(&c.request(5, "tools/list", json!({})).await), all_tools());

    c.finish().await.unwrap();
    mcp.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn answers_requests_sent_just_before_stdin_closes() {
    let env = setup().await;
    let (mcp, ep) = serve(&env).await;
    let mut c = Client::start(ep);
    c.initialize().await;
    c.send(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})).await;
    let Client { mut input, mut output, bridge } = c;
    input.shutdown().await.unwrap();
    let mut replied = false;
    while let Some(line) = tokio::time::timeout(WAIT, output.next_line()).await.unwrap().unwrap() {
        replied |= serde_json::from_str::<Value>(&line).unwrap()["id"] == 1;
    }
    assert!(replied, "the pending reply was dropped");
    tokio::time::timeout(WAIT, bridge).await.unwrap().unwrap().unwrap();
    mcp.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stops_when_the_app_closes() {
    let env = setup().await;
    let (mcp, ep) = serve(&env).await;
    let mut c = Client::start(ep);
    c.initialize().await;
    c.request(1, "tools/list", json!({})).await;

    mcp.stop().await;
    c.send(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})).await;
    while let Ok(Some(m)) = c.next_within(WAIT).await {
        if m["id"] == 2 {
            assert_eq!(m["error"]["code"], -32000, "{m}");
        }
    }
    assert!(matches!(c.result().await, Err(BridgeError::Closed)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stops_when_the_token_is_regenerated() {
    let env = setup().await;
    let (mcp, ep) = serve(&env).await;
    let port: u16 = ep.url.trim_start_matches("http://127.0.0.1:").trim_end_matches("/mcp").parse().unwrap();
    let mut c = Client::start(ep);
    c.initialize().await;
    c.request(1, "tools/list", json!({})).await;

    let token = mcp_settings::regenerate_token(&env.pool).await.unwrap();
    mcp.restart(port, &token).await.unwrap();
    let res = c.result().await;
    assert!(matches!(res, Err(BridgeError::Unauthorized)), "{res:?}");
    mcp.stop().await;
}

#[tokio::test]
async fn refuses_to_start_without_a_server() {
    let env = setup().await;
    let missing = env.root.join("nope").join("benchvault.db");
    assert!(matches!(mcp_bridge::open_db(&missing).await, Err(BridgeError::NoDatabase(p)) if p == missing));

    assert!(matches!(mcp_bridge::endpoint(&env.pool).await, Err(BridgeError::Disabled)));

    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    mcp_settings::set_enabled(&env.pool, true).await.unwrap();
    mcp_settings::set_port(&env.pool, free as i64).await.unwrap();
    let err = mcp_bridge::endpoint(&env.pool).await.unwrap_err();
    assert!(matches!(err, BridgeError::NotRunning(p) if p == free), "{err:?}");
    assert!(err.to_string().contains("not running"));

    let db = env.root.join("benchvault.db");
    env.pool.close().await;
    assert!(!env.root.join("benchvault.db-wal").exists(), "the app's pool left a WAL behind");
    let ro = mcp_bridge::open_db(&db).await.unwrap();
    assert!(matches!(mcp_bridge::endpoint(&ro).await, Err(BridgeError::NotRunning(p)) if p == free));
}

#[cfg(target_os = "linux")]
mod binary {
    use std::process::Stdio;

    use benchvault_lib::mcp_bridge::APP_IDENTIFIER;
    use tokio::io::AsyncReadExt;
    use tokio::process::{Child, ChildStdin, ChildStdout, Command};

    use super::*;

    /// `benchvault mcp` with its data dir pointed at the test library.
    fn spawn(xdg: &std::path::Path) -> (Child, ChildStdin, Lines<BufReader<ChildStdout>>) {
        let mut child = Command::new(env!("CARGO_BIN_EXE_benchvault"))
            .arg("mcp")
            .env("XDG_DATA_HOME", xdg)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap()).lines();
        (child, stdin, stdout)
    }

    async fn exit(child: &mut Child) -> (Option<i32>, String) {
        let status = tokio::time::timeout(WAIT, child.wait()).await.expect("process did not exit").unwrap();
        let mut err = String::new();
        child.stderr.take().unwrap().read_to_string(&mut err).await.unwrap();
        (status.code(), err)
    }

    async fn hello(stdin: &mut ChildStdin, stdout: &mut Lines<BufReader<ChildStdout>>) {
        let msgs = [
            init_body(),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
        ];
        for m in msgs {
            stdin.write_all(format!("{m}\n").as_bytes()).await.unwrap();
        }
        loop {
            let line = tokio::time::timeout(WAIT, stdout.next_line()).await.unwrap().unwrap().expect("stdout ended");
            let m: Value = serde_json::from_str(&line).unwrap();
            if m["id"] == 1 {
                assert_eq!(tool_names(&m), READ_TOOLS);
                return;
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn serves_stdio_and_exits_with_a_reason() {
        let env = setup().await;
        let xdg = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(&env.root, xdg.path().join(APP_IDENTIFIER)).unwrap();

        let (mut child, _stdin, _) = spawn(xdg.path());
        let (code, err) = exit(&mut child).await;
        assert_eq!(code, Some(1));
        assert!(err.contains("turned off"), "{err}");

        let (mcp, _) = serve(&env).await;
        let (mut child, mut stdin, mut stdout) = spawn(xdg.path());
        hello(&mut stdin, &mut stdout).await;
        drop(stdin);
        assert_eq!(exit(&mut child).await, (Some(0), String::new()));

        let (mut child, mut stdin, mut stdout) = spawn(xdg.path());
        hello(&mut stdin, &mut stdout).await;
        mcp.stop().await;
        let (code, err) = exit(&mut child).await;
        assert_eq!(code, Some(1));
        assert!(err.contains("BenchVault closed"), "{err}");
        drop(stdin);

        let (mut child, _stdin, _) = spawn(xdg.path());
        let (code, err) = exit(&mut child).await;
        assert_eq!(code, Some(1));
        assert!(err.contains("not running"), "{err}");
    }
}
