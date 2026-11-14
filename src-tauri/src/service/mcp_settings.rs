//! Settings of the embedded MCP server (`crate::mcp`), stored as strings in `app_settings`.

use serde::{Deserialize, Serialize};
use specta::Type;
use sqlx::SqlitePool;

use crate::repository::settings::{self, keys};

use super::{ServiceError, ServiceResult};

pub const DEFAULT_PORT: u16 = 47821;
pub const MIN_PORT: u16 = 1024;
const TOKEN_BYTES: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum McpAccess {
    Read,
    Write,
}

impl McpAccess {
    pub fn as_str(self) -> &'static str {
        match self {
            McpAccess::Read => "read",
            McpAccess::Write => "write",
        }
    }
}

#[derive(Debug, Clone)]
pub struct McpSettings {
    pub enabled: bool,
    pub port: u16,
    pub token: Option<String>,
    pub access: McpAccess,
}

/// What the Settings UI shows: stored settings plus the server's runtime state.
#[derive(Debug, Clone, Serialize, Type)]
pub struct McpStatus {
    pub enabled: bool,
    pub running: bool,
    pub port: u16,
    pub access: McpAccess,
    pub token: Option<String>,
    pub url: String,
    /// Executable a stdio MCP client should launch with the `mcp` argument, if known.
    pub stdio_command: Option<String>,
    pub error: Option<String>,
}

impl McpStatus {
    pub fn new(s: &McpSettings, running: bool, error: Option<String>) -> Self {
        Self {
            enabled: s.enabled,
            running,
            port: s.port,
            access: s.access,
            token: s.token.clone(),
            url: endpoint_url(s.port),
            stdio_command: stdio_command(),
            error,
        }
    }
}

pub fn endpoint_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/mcp")
}

/// The AppImage itself rather than its temporary mount; an upgraded binary's " (deleted)" is dropped.
fn stdio_command() -> Option<String> {
    let exe = std::env::var_os("APPIMAGE")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::current_exe().ok())?;
    let exe = exe.to_str()?;
    Some(exe.strip_suffix(" (deleted)").unwrap_or(exe).to_string())
}

pub async fn load(pool: &SqlitePool) -> ServiceResult<McpSettings> {
    Ok(McpSettings {
        enabled: settings::get(pool, keys::MCP_ENABLED).await?.as_deref() == Some("1"),
        port: settings::get(pool, keys::MCP_PORT)
            .await?
            .and_then(|v| v.parse::<u16>().ok())
            .filter(|p| *p >= MIN_PORT)
            .unwrap_or(DEFAULT_PORT),
        token: settings::get(pool, keys::MCP_TOKEN).await?.filter(|t| !t.is_empty()),
        access: match settings::get(pool, keys::MCP_ACCESS).await?.as_deref() {
            Some("write") => McpAccess::Write,
            _ => McpAccess::Read,
        },
    })
}

/// Enabling creates the token on first use.
pub async fn set_enabled(pool: &SqlitePool, enabled: bool) -> ServiceResult<()> {
    if enabled {
        ensure_token(pool).await?;
    }
    settings::put(pool, keys::MCP_ENABLED, if enabled { "1" } else { "0" }).await?;
    Ok(())
}

pub async fn set_port(pool: &SqlitePool, port: i64) -> ServiceResult<u16> {
    let port = u16::try_from(port)
        .ok()
        .filter(|p| *p >= MIN_PORT)
        .ok_or_else(|| {
            ServiceError::Validation(format!("port must be between {MIN_PORT} and {}", u16::MAX))
        })?;
    settings::put(pool, keys::MCP_PORT, &port.to_string()).await?;
    Ok(port)
}

pub async fn set_access(pool: &SqlitePool, access: McpAccess) -> ServiceResult<()> {
    settings::put(pool, keys::MCP_ACCESS, access.as_str()).await?;
    Ok(())
}

pub async fn ensure_token(pool: &SqlitePool) -> ServiceResult<String> {
    match settings::get(pool, keys::MCP_TOKEN).await?.filter(|t| !t.is_empty()) {
        Some(t) => Ok(t),
        None => regenerate_token(pool).await,
    }
}

pub async fn regenerate_token(pool: &SqlitePool) -> ServiceResult<String> {
    let token = generate_token()?;
    settings::put(pool, keys::MCP_TOKEN, &token).await?;
    Ok(token)
}

/// 32 bytes from the OS CSPRNG, hex encoded.
fn generate_token() -> ServiceResult<String> {
    let mut bytes = [0u8; TOKEN_BYTES];
    getrandom::fill(&mut bytes)
        .map_err(|e| ServiceError::Other(format!("could not generate a token: {e}")))?;
    Ok(hex::encode(bytes))
}

#[cfg(test)]
mod tests {
    use super::generate_token;

    #[test]
    fn tokens_are_64_hex_chars_and_distinct() {
        let a = generate_token().unwrap();
        let b = generate_token().unwrap();
        assert_eq!(a.len(), 64);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }
}
