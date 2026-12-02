use crate::commands::sync_state;
use crate::error::AppError;
use crate::state::AppState;
use serde_json::Value;
use tauri::{AppHandle, State, WebviewWindow};

#[tauri::command(rename = "settings_export_to_file")]
pub async fn settings_export_to_file_trusted(
    window: WebviewWindow,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    crate::settings::settings_export_to_file(app, window.clone())
        .await
        .map_err(AppError::new)
}

#[tauri::command(rename = "settings_import_from_file")]
pub async fn settings_import_from_file_trusted(
    window: WebviewWindow,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    let result = crate::settings::settings_import_from_file(app.clone(), window.clone())
        .await
        .map_err(AppError::new)?;
    let snapshot = crate::store::snapshot_app_settings(&app).map_err(AppError::new)?;
    sync_state(&state, &snapshot)?;
    Ok(result)
}
