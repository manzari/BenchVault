//! `benchvault mcp`: a stdio MCP server for clients that can only launch one. It relays
//! newline-delimited JSON-RPC to the running app's Streamable HTTP endpoint, using the port and
//! token from the settings table. Messages pass through unchanged; the app does all the work.

use std::fmt;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::{header, Client, RequestBuilder, Response, StatusCode};
use serde_json::{json, Value};
use sqlx::SqlitePool;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet};

use crate::service::mcp_settings;

/// Must match `identifier` in `tauri.conf.json`; Tauri's app data dir is `<data dir>/<identifier>`.
pub const APP_IDENTIFIER: &str = "dev.manzari.benchvault";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const RECONNECT_DELAY: Duration = Duration::from_millis(500);
const DELETE_TIMEOUT: Duration = Duration::from_secs(2);
const SESSION_HEADER: &str = "mcp-session-id";
const VERSION_HEADER: &str = "mcp-protocol-version";
const PARSE_ERROR: i64 = -32700;
const SERVER_ERROR: i64 = -32000;

#[derive(Debug)]
pub enum BridgeError {
    NoDatabase(PathBuf),
    Disabled,
    NotRunning(u16),
    Closed,
    Unauthorized,
    SessionEnded,
    Other(String),
}

impl fmt::Display for BridgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoDatabase(p) => write!(
                f,
                "BenchVault has no library here yet ({} is missing). Start BenchVault once and enable \
                 the MCP server under Settings → AI access (MCP).",
                p.display()
            ),
            Self::Disabled => f.write_str(
                "the MCP server is turned off. Enable it in BenchVault under Settings → AI access (MCP), \
                 then restart your MCP client.",
            ),
            Self::NotRunning(port) => write!(
                f,
                "BenchVault is not running (nothing answers on 127.0.0.1:{port}). Start BenchVault, \
                 then restart your MCP client."
            ),
            Self::Closed => f.write_str(
                "BenchVault closed, or its MCP server was turned off or moved to another port. \
                 Restart your MCP client once BenchVault is running again.",
            ),
            Self::Unauthorized => f.write_str(
                "BenchVault rejected the access token; it was probably regenerated. Restart your MCP client.",
            ),
            Self::SessionEnded => f.write_str(
                "BenchVault restarted its MCP server and this session ended. Restart your MCP client.",
            ),
            Self::Other(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for BridgeError {}

#[derive(Debug, Clone)]
pub struct Endpoint {
    pub url: String,
    pub token: String,
}

/// Runs `benchvault mcp` and returns the exit code. `args` are the arguments after `mcp`.
pub fn main(args: &[String]) -> i32 {
    if !args.is_empty() {
        eprintln!("usage: benchvault mcp\n\nServes MCP over stdio by relaying to the running BenchVault app.");
        return 2;
    }
    let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("benchvault mcp: cannot start: {e}");
            return 1;
        }
    };
    let result = rt.block_on(serve_stdio());
    // Tokio reads stdin on a blocking thread that would otherwise hold up shutdown.
    rt.shutdown_background();
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("benchvault mcp: {e}");
            1
        }
    }
}

async fn serve_stdio() -> Result<(), BridgeError> {
    let db = default_db_path()
        .ok_or_else(|| BridgeError::Other("cannot find the user data directory".into()))?;
    let pool = open_db(&db).await?;
    let ep = endpoint(&pool).await;
    pool.close().await;
    run(ep?, tokio::io::stdin(), tokio::io::stdout()).await
}

pub fn default_db_path() -> Option<PathBuf> {
    dirs::data_dir().map(|d| d.join(APP_IDENTIFIER).join(crate::db::DB_FILE))
}

pub async fn open_db(path: &Path) -> Result<SqlitePool, BridgeError> {
    if !path.is_file() {
        return Err(BridgeError::NoDatabase(path.to_path_buf()));
    }
    crate::db::open_read_only(path)
        .await
        .map_err(|e| BridgeError::Other(format!("cannot open {}: {e}", path.display())))
}

/// Reads the stored settings and probes the port, so a closed app fails before the client says hello.
pub async fn endpoint(pool: &SqlitePool) -> Result<Endpoint, BridgeError> {
    let s = mcp_settings::load(pool)
        .await
        .map_err(|e| BridgeError::Other(format!("cannot read the MCP settings: {e}")))?;
    let token = match (s.enabled, s.token) {
        (true, Some(t)) => t,
        _ => return Err(BridgeError::Disabled),
    };
    match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((Ipv4Addr::LOCALHOST, s.port))).await {
        Ok(Ok(_)) => Ok(Endpoint { url: mcp_settings::endpoint_url(s.port), token }),
        _ => Err(BridgeError::NotRunning(s.port)),
    }
}

/// Relays until `input` ends (`Ok`) or the app goes away (`Err`). Replies to requests already
/// sent are awaited before returning `Ok`.
pub async fn run<R, W>(ep: Endpoint, input: R, output: W) -> Result<(), BridgeError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let http = Client::builder()
        .no_proxy()
        .connect_timeout(CONNECT_TIMEOUT)
        .build()
        .map_err(|e| BridgeError::Other(format!("cannot create the HTTP client: {e}")))?;
    let (out_tx, out_rx) = mpsc::unbounded_channel();
    let writer = tokio::spawn(write_lines(out_rx, output));
    let (fatal_tx, mut fatal_rx) = mpsc::unbounded_channel();
    let link = Arc::new(Link {
        http,
        ep,
        session: Mutex::new(None),
        version: Mutex::new(None),
        out: out_tx,
        fatal: fatal_tx,
    });

    let mut requests = JoinSet::new();
    let mut listener: Option<JoinHandle<()>> = None;
    let mut lines = BufReader::new(input).lines();
    let mut result = loop {
        tokio::select! {
            biased;
            Some(e) = fatal_rx.recv() => break Err(e),
            Some(_) = requests.join_next(), if !requests.is_empty() => {}
            line = lines.next_line() => match line {
                Ok(Some(line)) => {
                    let Some(msg) = link.parse(&line) else { continue };
                    if runs_concurrently(&msg) {
                        requests.spawn(Arc::clone(&link).post(msg));
                    } else {
                        let opens_stream = method(&msg) == Some("notifications/initialized");
                        if Arc::clone(&link).post(msg).await && opens_stream && listener.is_none() {
                            listener = Some(tokio::spawn(Arc::clone(&link).listen()));
                        }
                    }
                }
                Ok(None) => break Ok(()),
                Err(e) => break Err(BridgeError::Other(format!("cannot read stdin: {e}"))),
            },
        }
    };

    if result.is_ok() {
        result = loop {
            tokio::select! {
                biased;
                Some(e) = fatal_rx.recv() => break Err(e),
                next = requests.join_next() => if next.is_none() { break Ok(()) },
            }
        };
    }
    requests.shutdown().await;
    if let Some(l) = listener {
        l.abort();
        let _ = l.await;
    }
    if result.is_ok() {
        link.end_session().await;
    }
    drop(link);
    let _ = writer.await;
    result
}

struct Link {
    http: Client,
    ep: Endpoint,
    session: Mutex<Option<String>>,
    version: Mutex<Option<String>>,
    out: mpsc::UnboundedSender<String>,
    fatal: mpsc::UnboundedSender<BridgeError>,
}

impl Link {
    fn parse(&self, line: &str) -> Option<Value> {
        let line = line.trim();
        if line.is_empty() {
            return None;
        }
        match serde_json::from_str(line) {
            Ok(v) => Some(v),
            Err(e) => {
                self.reply_error(&Value::Null, PARSE_ERROR, &format!("parse error: {e}"));
                None
            }
        }
    }

    /// Sends one message and relays the reply. True when the server accepted it.
    async fn post(self: Arc<Self>, msg: Value) -> bool {
        let mut pending = request_ids(&msg);
        let is_init = method(&msg) == Some("initialize");
        let rb = self
            .http
            .post(&self.ep.url)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .body(msg.to_string());
        let resp = match self.authed(rb).send().await {
            Ok(r) => r,
            Err(e) if e.is_connect() => return self.fail(&pending, BridgeError::Closed),
            Err(e) => {
                self.reply_errors(&pending, &format!("request to BenchVault failed: {e}"));
                return false;
            }
        };

        let status = resp.status();
        if status == StatusCode::UNAUTHORIZED {
            return self.fail(&pending, BridgeError::Unauthorized);
        }
        if status == StatusCode::NOT_FOUND && self.session.lock().unwrap().is_some() {
            return self.fail(&pending, BridgeError::SessionEnded);
        }
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            let msg = format!("BenchVault answered HTTP {}: {}", status.as_u16(), first_line(&body));
            if pending.is_empty() {
                eprintln!("benchvault mcp: {msg}");
            }
            self.reply_errors(&pending, &msg);
            return false;
        }
        if is_init {
            if let Some(id) = resp.headers().get(SESSION_HEADER).and_then(|v| v.to_str().ok()) {
                *self.session.lock().unwrap() = Some(id.to_string());
            }
        }
        if status == StatusCode::ACCEPTED {
            return true;
        }

        let is_sse = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.starts_with("text/event-stream"));
        let clean = if is_sse {
            self.relay_sse(resp, is_init, &mut pending).await
        } else {
            match resp.text().await {
                Ok(body) => {
                    if !body.trim().is_empty() {
                        self.forward(&body, is_init, &mut pending);
                    }
                    true
                }
                Err(_) => false,
            }
        };
        if !pending.is_empty() {
            self.reply_errors(&pending, "BenchVault closed the connection before answering");
        }
        if !clean {
            let _ = self.fatal.send(BridgeError::Closed);
        }
        true
    }

    /// Relays server-initiated messages (e.g. `tools/list_changed`) from the session's GET stream.
    async fn listen(self: Arc<Self>) {
        loop {
            let rb = self.http.get(&self.ep.url).header(header::ACCEPT, "text/event-stream");
            let resp = match self.authed(rb).send().await {
                Ok(r) => r,
                Err(_) => {
                    let _ = self.fatal.send(BridgeError::Closed);
                    return;
                }
            };
            match resp.status() {
                StatusCode::UNAUTHORIZED => {
                    let _ = self.fatal.send(BridgeError::Unauthorized);
                    return;
                }
                StatusCode::NOT_FOUND => {
                    let _ = self.fatal.send(BridgeError::SessionEnded);
                    return;
                }
                s if !s.is_success() => {
                    eprintln!("benchvault mcp: no notification stream (HTTP {})", s.as_u16());
                    return;
                }
                _ => {
                    self.relay_sse(resp, false, &mut Vec::new()).await;
                }
            }
            tokio::time::sleep(RECONNECT_DELAY).await;
        }
    }

    /// Forwards every event's data. False when the stream broke off rather than ended.
    async fn relay_sse(&self, mut resp: Response, is_init: bool, pending: &mut Vec<Value>) -> bool {
        let mut sse = Sse::default();
        let mut events = Vec::new();
        loop {
            match resp.chunk().await {
                Ok(Some(bytes)) => {
                    sse.feed(&bytes, &mut events);
                    for data in events.drain(..) {
                        self.forward(&data, is_init, pending);
                    }
                }
                Ok(None) => return true,
                Err(_) => return false,
            }
        }
    }

    fn forward(&self, raw: &str, is_init: bool, pending: &mut Vec<Value>) {
        let Ok(v) = serde_json::from_str::<Value>(raw) else {
            eprintln!("benchvault mcp: dropped a malformed message from BenchVault");
            return;
        };
        if v.get("method").is_none() {
            if let Some(id) = v.get("id") {
                pending.retain(|p| p != id);
            }
        }
        if is_init {
            if let Some(ver) = v.pointer("/result/protocolVersion").and_then(Value::as_str) {
                *self.version.lock().unwrap() = Some(ver.to_string());
            }
        }
        let _ = self.out.send(v.to_string());
    }

    fn authed(&self, rb: RequestBuilder) -> RequestBuilder {
        let mut rb = rb.bearer_auth(&self.ep.token);
        if let Some(id) = self.session.lock().unwrap().as_deref() {
            rb = rb.header(SESSION_HEADER, id);
        }
        if let Some(v) = self.version.lock().unwrap().as_deref() {
            rb = rb.header(VERSION_HEADER, v);
        }
        rb
    }

    fn fail(&self, pending: &[Value], err: BridgeError) -> bool {
        self.reply_errors(pending, &err.to_string());
        let _ = self.fatal.send(err);
        false
    }

    fn reply_errors(&self, ids: &[Value], message: &str) {
        for id in ids {
            self.reply_error(id, SERVER_ERROR, message);
        }
    }

    fn reply_error(&self, id: &Value, code: i64, message: &str) {
        let reply = json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}});
        let _ = self.out.send(reply.to_string());
    }

    async fn end_session(&self) {
        let Some(id) = self.session.lock().unwrap().clone() else { return };
        let rb = self.http.delete(&self.ep.url).header(SESSION_HEADER, id).timeout(DELETE_TIMEOUT);
        let _ = self.authed(rb).send().await;
    }
}

async fn write_lines<W: AsyncWrite + Unpin>(mut rx: mpsc::UnboundedReceiver<String>, mut out: W) {
    while let Some(line) = rx.recv().await {
        let ok = out.write_all(line.as_bytes()).await.is_ok()
            && out.write_all(b"\n").await.is_ok()
            && out.flush().await.is_ok();
        if !ok {
            break;
        }
    }
}

fn method(msg: &Value) -> Option<&str> {
    msg.get("method").and_then(Value::as_str)
}

/// Requests other than `initialize` may run long, so they don't hold up later messages.
fn runs_concurrently(msg: &Value) -> bool {
    msg.get("id").is_some() && method(msg).is_some_and(|m| m != "initialize")
}

/// Ids of the requests in a message (or batch) that expect a reply.
fn request_ids(msg: &Value) -> Vec<Value> {
    let one = |m: &Value| m.get("method").is_some().then(|| m.get("id").cloned()).flatten();
    match msg {
        Value::Array(items) => items.iter().filter_map(one).collect(),
        m => one(m).into_iter().collect(),
    }
}

fn first_line(s: &str) -> String {
    let line = s.lines().next().unwrap_or("").trim();
    line.chars().take(200).collect()
}

/// Minimal Server-Sent Events decoder that yields each event's `data`.
#[derive(Default)]
struct Sse {
    line: Vec<u8>,
    data: Option<String>,
}

impl Sse {
    fn feed(&mut self, bytes: &[u8], out: &mut Vec<String>) {
        for &b in bytes {
            if b != b'\n' {
                self.line.push(b);
                continue;
            }
            let mut line = std::mem::take(&mut self.line);
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            self.end_line(&line, out);
        }
    }

    fn end_line(&mut self, line: &[u8], out: &mut Vec<String>) {
        if line.is_empty() {
            if let Some(d) = self.data.take().filter(|d| !d.is_empty()) {
                out.push(d);
            }
            return;
        }
        let Some(rest) = line.strip_prefix(b"data:") else { return };
        let rest = String::from_utf8_lossy(rest.strip_prefix(b" ").unwrap_or(rest));
        match &mut self.data {
            Some(d) => {
                d.push('\n');
                d.push_str(&rest);
            }
            None => self.data = Some(rest.into_owned()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn events(chunks: &[&str]) -> Vec<String> {
        let mut sse = Sse::default();
        let mut out = Vec::new();
        for c in chunks {
            sse.feed(c.as_bytes(), &mut out);
        }
        out
    }

    #[test]
    fn decodes_sse_across_chunks() {
        assert_eq!(
            events(&["id: 0\nretry: 3000\ndata:\n\n", "event: message\nda", "ta: {\"a\":1}\r\n\r\n: ping\n\n"]),
            vec![r#"{"a":1}"#]
        );
        assert_eq!(events(&["data: a\ndata: b\n\n", "data: c\n"]), vec!["a\nb"]);
    }

    #[test]
    fn finds_request_ids() {
        assert_eq!(request_ids(&json!({"id": 3, "method": "tools/list"})), vec![json!(3)]);
        assert!(request_ids(&json!({"method": "notifications/initialized"})).is_empty());
        assert!(request_ids(&json!({"id": 3, "result": {}})).is_empty());
        assert_eq!(
            request_ids(&json!([{"id": "a", "method": "ping"}, {"method": "x"}])),
            vec![json!("a")]
        );
    }

    #[test]
    fn only_long_requests_run_concurrently() {
        assert!(runs_concurrently(&json!({"id": 1, "method": "tools/call"})));
        assert!(!runs_concurrently(&json!({"id": 0, "method": "initialize"})));
        assert!(!runs_concurrently(&json!({"method": "notifications/initialized"})));
        assert!(!runs_concurrently(&json!({"id": 1, "result": {}})));
    }

    #[test]
    fn identifier_matches_tauri_config() {
        let conf: Value = serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        assert_eq!(conf["identifier"], APP_IDENTIFIER);
    }
}
