use crate::commands::sync_state;
use crate::error::AppError;
use crate::state::AppState;
use serde_json::Value;
use tauri::{AppHandle, State, WebviewWindow};

#[tauri::command(rename = "export_settings_to_cloud")]
pub async fn export_settings_to_cloud_trusted(
    window: WebviewWindow,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    crate::cloud::export_settings_to_cloud(app, window.clone())
        .await
        .map_err(AppError::new)
}

#[tauri::command(rename = "import_settings_from_cloud")]
pub async fn import_settings_from_cloud_trusted(
    id: String,
    pin: String,
    window: WebviewWindow,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    let result = crate::cloud::import_settings_from_cloud(app.clone(), window.clone(), id, pin)
        .await
        .map_err(AppError::new)?;
    let snapshot = crate::store::snapshot_app_settings(&app).map_err(AppError::new)?;
    sync_state(&state, &snapshot)?;
    Ok(result)
}
