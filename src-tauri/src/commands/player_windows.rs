use crate::error::AppError;
use crate::state::AppState;
use serde_json::Value;
use tauri::{AppHandle, State, WebviewWindow};

#[tauri::command(rename = "player_get_all")]
pub async fn player_get_all_trusted(
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    crate::system::player_get_all(window, state).await
}

#[tauri::command(rename = "player_get_default")]
pub async fn player_get_default_trusted(
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Option<Value>, AppError> {
    state.require_trusted(&window)?;
    crate::system::player_get_default(window, state).await
}

#[tauri::command(rename = "player_set_default")]
pub async fn player_set_default_trusted(
    player_id: String,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<bool, AppError> {
    state.require_trusted(&window)?;
    crate::system::player_set_default(player_id, window, state).await
}

#[tauri::command(rename = "player_find")]
pub async fn player_find_trusted(
    player_id: String,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Option<Value>, AppError> {
    state.require_trusted(&window)?;
    crate::system::player_find(player_id, window, state).await
}

#[tauri::command(rename = "player_find_all")]
pub async fn player_find_all_trusted(
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    crate::system::player_find_all(window, state).await
}

#[tauri::command(rename = "player_select_manual")]
pub async fn player_select_manual_trusted(
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Option<String>, AppError> {
    state.require_trusted(&window)?;
    crate::system::player_select_manual(window, state).await
}

#[tauri::command(rename = "player_save_path")]
pub async fn player_save_path_trusted(
    player_path: Option<String>,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<bool, AppError> {
    state.require_trusted(&window)?;
    crate::system::player_save_path(player_path, window, state).await
}

#[tauri::command(rename = "player_get_available")]
pub async fn player_get_available_trusted(
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    crate::system::player_get_available(window, state).await
}

#[tauri::command(rename = "player_get_all_with_details")]
pub async fn player_get_all_with_details_trusted(
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    crate::system::player_get_all_with_details(window, state).await
}

#[tauri::command(rename = "player_set_default_and_save")]
pub async fn player_set_default_and_save_trusted(
    player_id: String,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    crate::system::player_set_default_and_save(player_id, window, state).await
}

#[tauri::command(rename = "external_player_launch")]
pub async fn external_player_launch_trusted(
    request: Value,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    crate::system::external_player_launch(request, window, state).await
}

#[cfg(windows)]
#[tauri::command(rename = "native_player_play")]
pub async fn native_player_play_trusted(
    request: Value,
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    crate::player::windows::native_player_play(app, request)
        .await
        .map_err(AppError::new)
}

#[cfg(windows)]
#[tauri::command(rename = "native_player_command")]
pub async fn native_player_command_trusted(
    request: Value,
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    crate::player::windows::native_player_command(app, request)
        .await
        .map_err(AppError::new)
}

#[cfg(windows)]
#[tauri::command(rename = "native_player_status")]
pub async fn native_player_status_trusted(
    request: Option<Value>,
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    crate::player::windows::native_player_status(app, request.unwrap_or(Value::Null))
        .await
        .map_err(AppError::new)
}

#[cfg(windows)]
#[tauri::command(rename = "native_player_capabilities")]
pub async fn native_player_capabilities_trusted(
    request: Option<Value>,
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    crate::player::windows::native_player_capabilities(app, request.unwrap_or(Value::Null))
        .await
        .map_err(AppError::new)
}
