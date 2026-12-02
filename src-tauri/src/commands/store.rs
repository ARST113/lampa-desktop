use crate::commands::sync_state;
use crate::error::AppError;
use crate::state::AppState;
use serde_json::Value;
use tauri::{AppHandle, State, WebviewWindow};

#[tauri::command(rename = "store_get")]
pub fn store_get_trusted(
    key: String,
    window: WebviewWindow,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<Option<Value>, AppError> {
    state.require_trusted(&window)?;
    let value = crate::store::get_app_settings(&app, &key).map_err(AppError::new)?;
    Ok((!value.is_null()).then_some(value))
}

#[tauri::command(rename = "store_set")]
pub fn store_set_trusted(
    key: String,
    value: Value,
    window: WebviewWindow,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<(), AppError> {
    state.require_trusted(&window)?;
    #[cfg(not(target_os = "android"))]
    if key == crate::state::LAMPA_URL_KEY {
        state.require_local_app(&window)?;
    }
    crate::store::set_app_settings(&app, &key, value).map_err(AppError::new)?;
    let snapshot = crate::store::snapshot_app_settings(&app).map_err(AppError::new)?;
    sync_state(&state, &snapshot)
}

#[tauri::command(rename = "store_has")]
pub fn store_has_trusted(
    key: String,
    window: WebviewWindow,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<bool, AppError> {
    state.require_trusted(&window)?;
    let snapshot = crate::store::snapshot_app_settings(&app).map_err(AppError::new)?;
    Ok(snapshot
        .as_object()
        .expect("settings snapshot is an object")
        .contains_key(&key))
}

#[tauri::command(rename = "store_delete")]
pub fn store_delete_trusted(
    key: String,
    window: WebviewWindow,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<bool, AppError> {
    state.require_trusted(&window)?;
    let deleted = crate::store::store_delete(app.clone(), key)
        .map_err(AppError::new)?
        .as_bool()
        .ok_or_else(|| AppError::new("Хранилище вернуло некорректный результат удаления"))?;
    let snapshot = crate::store::snapshot_app_settings(&app).map_err(AppError::new)?;
    sync_state(&state, &snapshot)?;
    Ok(deleted)
}

#[tauri::command(rename = "store_snapshot")]
pub fn store_snapshot_trusted(
    window: WebviewWindow,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    crate::store::snapshot_app_settings(&app).map_err(AppError::new)
}
