use crate::error::AppError;
use crate::state::AppState;
use serde_json::Value;
use tauri::{State, WebviewWindow};

#[tauri::command(rename = "folder_open")]
pub async fn folder_open_trusted(
    path: String,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    let result = crate::system::folder_open(path, window, state).await?;
    serde_json::to_value(result)
        .map_err(|error| AppError::new(format!("Не удалось сериализовать результат: {error}")))
}

#[tauri::command(rename = "fs_exists_sync")]
pub fn fs_exists_sync_trusted(
    file_path: String,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<bool, AppError> {
    state.require_trusted(&window)?;
    crate::system::fs_exists_sync(file_path, window, state)
}

#[tauri::command(rename = "child_process_spawn")]
pub async fn child_process_spawn_trusted(
    id: String,
    command: String,
    args: Vec<String>,
    options: Option<Value>,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), AppError> {
    state.require_trusted(&window)?;
    crate::system::child_process_spawn(id, command, args, options, window, state).await
}
