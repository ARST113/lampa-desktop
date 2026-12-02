use crate::error::AppError;
use crate::state::AppState;
use serde_json::Value;
use tauri::{AppHandle, State, WebviewWindow};

#[tauri::command(rename = "torrserver_start")]
pub async fn torrserver_start_trusted(
    args: Option<Vec<String>>,
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    Ok(crate::torrserver::torrserver_start(app, args).await)
}

#[tauri::command(rename = "torrserver_stop")]
pub async fn torrserver_stop_trusted(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    Ok(crate::torrserver::torrserver_stop(app).await)
}

#[tauri::command(rename = "torrserver_restart")]
pub async fn torrserver_restart_trusted(
    args: Option<Vec<String>>,
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    Ok(crate::torrserver::torrserver_restart(app, args).await)
}

#[tauri::command(rename = "torrserver_reinstall")]
pub async fn torrserver_reinstall_trusted(
    args: Option<Vec<String>>,
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    Ok(crate::torrserver::torrserver_reinstall(app, args).await)
}

#[tauri::command(rename = "torrserver_status")]
pub async fn torrserver_status_trusted(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    Ok(crate::torrserver::torrserver_status(app).await)
}

#[tauri::command(rename = "torrserver_server_info")]
pub async fn torrserver_server_info_trusted(
    port: Option<Value>,
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    Ok(crate::torrserver::torrserver_server_info(app, port).await)
}

#[tauri::command(rename = "torrserver_check_gst")]
pub async fn torrserver_check_gst_trusted(
    port: Option<Value>,
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    Ok(crate::torrserver::torrserver_check_gst(app, port).await)
}

#[tauri::command(rename = "torrserver_download")]
pub async fn torrserver_download_trusted(
    version: Option<String>,
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    Ok(crate::torrserver::torrserver_download(app, version).await)
}

#[tauri::command(rename = "torrserver_check_update")]
pub async fn torrserver_check_update_trusted(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    Ok(crate::torrserver::torrserver_check_update(app).await)
}

#[tauri::command(rename = "torrserver_update")]
pub async fn torrserver_update_trusted(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    Ok(crate::torrserver::torrserver_update(app).await)
}

#[tauri::command(rename = "torrserver_uninstall")]
pub async fn torrserver_uninstall_trusted(
    options: Option<Value>,
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    Ok(crate::torrserver::torrserver_uninstall(app, options).await)
}

#[tauri::command(rename = "torrserver_is_installed")]
pub async fn torrserver_is_installed_trusted(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    Ok(crate::torrserver::torrserver_is_installed(app).await)
}
