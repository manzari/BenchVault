//! Embedded MCP server: Streamable HTTP on `127.0.0.1:<port>/mcp`, bearer-token protected.
//! Free of Tauri types so integration tests can run it; `lib.rs` wires it into the app.

mod auth;
pub mod dto;
mod server;
mod write;

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::serve::ListenerExt;
use rmcp::transport::streamable_http_server::{
    session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
};
use sqlx::SqlitePool;
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::library::Library;
use server::BenchServer;

pub const MCP_PATH: &str = "/mcp";
const MIN_TOKEN_LEN: usize = 32;
const STOP_TIMEOUT: Duration = Duration::from_secs(3);

/// Called after a successful write so the UI and USB auto-sync pick up the change.
pub type ChangeNotifier = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone)]
pub struct McpDeps {
    pub pool: SqlitePool,
    pub library: Arc<Library>,
    /// Write tools are listed and callable only while this is set.
    pub write_enabled: Arc<AtomicBool>,
    pub on_change: ChangeNotifier,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpRuntimeStatus {
    pub running: bool,
    pub addr: Option<SocketAddr>,
    pub error: Option<String>,
}

struct Running {
    requested_port: u16,
    addr: SocketAddr,
    token: String,
    ct: CancellationToken,
    join: JoinHandle<std::io::Result<()>>,
}

impl Running {
    async fn shutdown(self) {
        self.ct.cancel();
        let abort = self.join.abort_handle();
        if tokio::time::timeout(STOP_TIMEOUT, self.join).await.is_err() {
            abort.abort();
        }
    }
}

#[derive(Default)]
struct State {
    running: Option<Running>,
    error: Option<String>,
}

pub struct McpController {
    shared: Arc<server::Shared>,
    state: Mutex<State>,
}

impl McpController {
    pub fn new(deps: McpDeps) -> Self {
        Self { shared: Arc::new(server::Shared::new(deps)), state: Mutex::new(State::default()) }
    }

    /// Binds `127.0.0.1:port` (0 picks a free port), replacing any running instance. A failure is
    /// also kept in `status().error`.
    pub async fn start(&self, port: u16, token: &str) -> Result<SocketAddr, String> {
        let mut st = self.state.lock().await;
        if let Some(r) = st.running.take() {
            r.shutdown().await;
        }
        self.shared.clear_peers();
        match self.spawn(port, token).await {
            Ok(r) => {
                let addr = r.addr;
                st.running = Some(r);
                st.error = None;
                Ok(addr)
            }
            Err(e) => {
                st.error = Some(e.clone());
                Err(e)
            }
        }
    }

    pub async fn stop(&self) {
        let mut st = self.state.lock().await;
        if let Some(r) = st.running.take() {
            r.shutdown().await;
        }
        st.error = None;
        self.shared.clear_peers();
    }

    pub async fn restart(&self, port: u16, token: &str) -> Result<SocketAddr, String> {
        self.start(port, token).await
    }

    /// Starts or restarts unless already running with this port and token.
    pub async fn ensure_running(&self, port: u16, token: &str) -> Result<SocketAddr, String> {
        {
            let mut st = self.state.lock().await;
            reap(&mut st);
            if let Some(r) = &st.running {
                if r.requested_port == port && r.token == token {
                    return Ok(r.addr);
                }
            }
        }
        self.start(port, token).await
    }

    pub async fn status(&self) -> McpRuntimeStatus {
        let mut st = self.state.lock().await;
        reap(&mut st);
        McpRuntimeStatus {
            running: st.running.is_some(),
            addr: st.running.as_ref().map(|r| r.addr),
            error: st.error.clone(),
        }
    }

    pub fn write_enabled(&self) -> bool {
        self.shared.deps.write_enabled.load(Ordering::SeqCst)
    }

    /// Flips write access live and tells connected clients to re-list tools.
    pub async fn set_write_enabled(&self, enabled: bool) {
        if self.shared.deps.write_enabled.swap(enabled, Ordering::SeqCst) != enabled {
            self.shared.notify_tools_changed().await;
        }
    }

    async fn spawn(&self, port: u16, token: &str) -> Result<Running, String> {
        if token.len() < MIN_TOKEN_LEN {
            return Err("MCP token is missing or too short".into());
        }
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))
            .await
            .map_err(|e| format!("cannot listen on 127.0.0.1:{port}: {e}"))?;
        let addr = listener.local_addr().map_err(|e| format!("cannot read bound address: {e}"))?;

        let ct = CancellationToken::new();
        // The rmcp token must be a child of ours, or open SSE streams keep graceful shutdown waiting.
        let config = StreamableHttpServerConfig::default()
            .with_allowed_hosts([format!("127.0.0.1:{}", addr.port()), format!("localhost:{}", addr.port())])
            .enforce_origin_validation()
            .with_cancellation_token(ct.child_token());
        let shared = Arc::clone(&self.shared);
        let service: StreamableHttpService<BenchServer, LocalSessionManager> = StreamableHttpService::new(
            move || Ok(BenchServer::new(Arc::clone(&shared))),
            Arc::new(LocalSessionManager::default()),
            config,
        );
        let app = auth::require_token(axum::Router::new().nest_service(MCP_PATH, service), token);
        // SSE replies go out in several small writes; without NODELAY each one waits on a delayed ACK.
        let listener = listener.tap_io(|tcp| {
            let _ = tcp.set_nodelay(true);
        });

        let shutdown = ct.clone();
        let join = tokio::spawn(async move {
            axum::serve(listener, app).with_graceful_shutdown(shutdown.cancelled_owned()).await
        });
        Ok(Running { requested_port: port, addr, token: token.to_string(), ct, join })
    }
}

fn reap(st: &mut State) {
    if st.running.as_ref().is_some_and(|r| r.join.is_finished()) {
        st.running = None;
        st.error = Some("MCP server stopped unexpectedly".into());
    }
}
