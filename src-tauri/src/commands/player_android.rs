use crate::error::AppError;
use crate::state::AppState;
use serde_json::Value;
use tauri::{AppHandle, State, WebviewWindow};

#[tauri::command(rename = "native_player_play")]
pub async fn native_player_play_trusted(
    request: Value,
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    crate::player::android::native_player_play(app, request)
        .await
        .map_err(AppError::new)
}

#[tauri::command(rename = "native_player_command")]
pub async fn native_player_command_trusted(
    request: Value,
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    crate::player::android::native_player_command(app, request)
        .await
        .map_err(AppError::new)
}

#[tauri::command(rename = "native_player_status")]
pub async fn native_player_status_trusted(
    _request: Option<Value>,
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    crate::player::android::native_player_status(app)
        .await
        .map_err(AppError::new)
}

#[tauri::command(rename = "native_player_capabilities")]
pub async fn native_player_capabilities_trusted(
    _request: Option<Value>,
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    crate::player::android::native_player_capabilities(app)
        .await
        .map_err(AppError::new)
}
