use sqlx::SqlitePool;
use tauri::State;

use crate::mcp::McpController;
use crate::service::mcp_settings::{self, McpAccess, McpStatus};
use crate::service::{AppError, ServiceResult};
use crate::AppState;

/// Brings the running server in line with the stored settings and returns the resulting status.
pub async fn sync_server(db: &SqlitePool, mcp: &McpController) -> ServiceResult<McpStatus> {
    let mut settings = mcp_settings::load(db).await?;
    mcp.set_write_enabled(settings.access == McpAccess::Write).await;
    if settings.enabled {
        let token = mcp_settings::ensure_token(db).await?;
        let _ = mcp.ensure_running(settings.port, &token).await;
        settings.token = Some(token);
    } else {
        mcp.stop().await;
    }
    let rt = mcp.status().await;
    Ok(McpStatus::new(&settings, rt.running, rt.error))
}

#[tauri::command]
#[specta::specta]
pub async fn get_mcp_status(state: State<'_, AppState>) -> Result<McpStatus, AppError> {
    let settings = mcp_settings::load(&state.db).await?;
    let rt = state.mcp.status().await;
    Ok(McpStatus::new(&settings, rt.running, rt.error))
}

#[tauri::command]
#[specta::specta]
pub async fn set_mcp_enabled(state: State<'_, AppState>, enabled: bool) -> Result<McpStatus, AppError> {
    mcp_settings::set_enabled(&state.db, enabled).await?;
    Ok(sync_server(&state.db, &state.mcp).await?)
}

#[tauri::command]
#[specta::specta]
pub async fn set_mcp_port(state: State<'_, AppState>, port: i64) -> Result<McpStatus, AppError> {
    mcp_settings::set_port(&state.db, port).await?;
    Ok(sync_server(&state.db, &state.mcp).await?)
}

#[tauri::command]
#[specta::specta]
pub async fn set_mcp_access(
    state: State<'_, AppState>,
    access: McpAccess,
) -> Result<McpStatus, AppError> {
    mcp_settings::set_access(&state.db, access).await?;
    Ok(sync_server(&state.db, &state.mcp).await?)
}

/// New token; a running server restarts so the old token stops working at once.
#[tauri::command]
#[specta::specta]
pub async fn regenerate_mcp_token(state: State<'_, AppState>) -> Result<McpStatus, AppError> {
    mcp_settings::regenerate_token(&state.db).await?;
    Ok(sync_server(&state.db, &state.mcp).await?)
}
