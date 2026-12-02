use crate::error::AppError;
use crate::state::AppState;
use serde_json::Value;
use tauri::{State, WebviewWindow};

#[tauri::command(rename = "subtitles_watch")]
pub async fn subtitles_watch_trusted(
    url: String,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    crate::subtitles::subtitles_watch(window.as_ref().window().clone(), url)
        .await
        .map_err(AppError::new)
}

#[tauri::command(rename = "subtitles_unwatch")]
pub async fn subtitles_unwatch_trusted(
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    crate::subtitles::subtitles_unwatch(window.as_ref().window().clone())
        .await
        .map_err(AppError::new)
}

#[tauri::command(rename = "subtitles_seek")]
pub async fn subtitles_seek_trusted(
    time: f64,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    crate::subtitles::subtitles_seek(window.as_ref().window().clone(), time)
        .await
        .map_err(AppError::new)
}

#[tauri::command(rename = "subtitles_probe")]
pub async fn subtitles_probe_trusted(
    request: Value,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    crate::subtitles::subtitles_probe(window.as_ref().window().clone(), request)
        .await
        .map_err(AppError::new)
}

#[tauri::command(rename = "subtitles_extract")]
pub async fn subtitles_extract_trusted(
    request: Value,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    crate::subtitles::subtitles_extract(window.as_ref().window().clone(), request)
        .await
        .map_err(AppError::new)
}

#[tauri::command(rename = "subtitles_cancel")]
pub async fn subtitles_cancel_trusted(
    id: Option<String>,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    crate::subtitles::subtitles_cancel(window.as_ref().window().clone(), id)
        .await
        .map_err(AppError::new)
}
