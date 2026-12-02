use crate::error::AppError;
use crate::state::{is_configured_url, normalize_http_url, parse_url, AppState};
use serde::Deserialize;
use serde_json::json;
use std::time::Duration;
use tauri::{AppHandle, State, WebviewWindow};

#[tauri::command]
pub fn app_close_app(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), AppError> {
    state.require_trusted(&window)?;
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    app.exit(0);
    #[cfg(target_os = "android")]
    window
        .close()
        .map_err(|error| AppError::new(format!("Не удалось закрыть приложение: {error}")))?;
    Ok(())
}

#[tauri::command]
pub fn app_toggle_fullscreen(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), AppError> {
    state.require_trusted(&window)?;
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    {
        let fullscreen = window
            .is_fullscreen()
            .map_err(|error| AppError::new(format!("Не удалось проверить fullscreen: {error}")))?;
        let next = !fullscreen;
        window
            .set_fullscreen(next)
            .map_err(|error| AppError::new(format!("Не удалось изменить fullscreen: {error}")))?;
        remember_fullscreen(&app, &state, next)?;
        return Ok(());
    }
    #[cfg(target_os = "android")]
    {
        let _ = window;
        Err(AppError::new(
            "Fullscreen окна не поддерживается на Android",
        ))
    }
}

#[tauri::command]
pub fn app_get_fullscreen_mode(
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<String, AppError> {
    state.require_trusted(&window)?;
    Ok(state.fullscreen_mode())
}

#[tauri::command]
pub fn app_set_fullscreen_mode(
    mode: String,
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<serde_json::Value, AppError> {
    state.require_trusted(&window)?;
    if !matches!(mode.as_str(), "always" | "never" | "last") {
        return Err(AppError::invalid_argument(
            "fullscreenMode должен быть always, never или last",
        ));
    }
    crate::store::set_app_settings(&app, "fullscreenMode", json!(mode)).map_err(AppError::new)?;
    let snapshot = crate::store::snapshot_app_settings(&app).map_err(AppError::new)?;
    crate::commands::sync_state(&state, &snapshot)?;
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if mode != "last" {
        window
            .set_fullscreen(mode == "always")
            .map_err(|error| AppError::new(format!("Не удалось изменить fullscreen: {error}")))?;
        remember_fullscreen(&app, &state, mode == "always")?;
    }
    Ok(json!({ "success": true, "mode": mode }))
}

#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
fn remember_fullscreen(
    app: &AppHandle,
    state: &AppState,
    fullscreen: bool,
) -> Result<(), AppError> {
    let old = crate::store::get_app_settings(app, "windowState").map_err(AppError::new)?;
    let mut saved = old.as_object().cloned().unwrap_or_default();
    saved.insert("fullscreen".to_owned(), json!(fullscreen));
    crate::store::set_app_settings(app, "windowState", serde_json::Value::Object(saved))
        .map_err(AppError::new)?;
    let snapshot = crate::store::snapshot_app_settings(app).map_err(AppError::new)?;
    crate::commands::sync_state(state, &snapshot)
}

#[tauri::command]
pub async fn app_load_url(
    url: String,
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), AppError> {
    let _navigation = state.navigation_lock().lock().await;
    state.require_trusted(&window)?;
    let url = normalize_http_url(&url)?;
    let target = parse_url(&url)?;
    if !crate::state::same_origin(&target, &parse_url(&state.lampa_url())?) {
        // Desktop changes remain local-only. Android's native address dialog
        // invokes this command from the already trusted remote Lampa page.
        #[cfg(not(target_os = "android"))]
        state.require_local_app(&window)?;
        crate::app::allow_remote_ipc(&app, &target).map_err(|e| AppError::new(e.to_string()))?;
    }
    if state.lampa_url() != url {
        crate::store::set_app_settings(&app, "lampaUrl", json!(url)).map_err(AppError::new)?;
        state.update_lampa_url_memory(&url)?;
    }
    let result = crate::app::load_remote(&window, target.clone()).await;
    #[cfg(target_os = "android")]
    if let Err(error) = result {
        crate::app::show_recovery(&window, &target, &error.to_string());
        return Ok(());
    }
    #[cfg(not(target_os = "android"))]
    result?;
    Ok(())
}

#[cfg(not(target_os = "android"))]
#[tauri::command]
pub async fn app_open_address_editor(
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), AppError> {
    let _navigation = state.navigation_lock().lock().await;
    state.require_trusted(&window)?;
    crate::app::open_address_editor(&window, &state)
}

#[tauri::command]
pub async fn app_check_updates(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<serde_json::Value, AppError> {
    state.require_trusted(&window)?;
    if crate::store::resolve_portable_root().is_some() {
        return Ok(json!({
            "status": "manual",
            "url": APP_RELEASES_URL,
            "message": "Portable-версия обновляется вручную. Скачайте новый ZIP или EXE на странице GitHub Releases; папку LampaData сохраняйте."
        }));
    }
    if crate::store::is_dev_profile() {
        return Ok(json!({
            "status": "unavailable",
            "message": "Обновления доступны в установленной версии Lampa."
        }));
    }
    #[cfg(target_os = "android")]
    {
        let _ = app;
        return Ok(json!({
            "status": "unavailable",
            "message": "Автоматическое обновление Android-сборки не настроено."
        }));
    }

    let current = app.package_info().version.to_string();
    let current_version = parse_ac3_version(&current).ok_or_else(|| {
        AppError::new(format!(
            "Неподдерживаемый формат версии приложения: {current}"
        ))
    })?;
    let latest = match latest_ac3_release().await {
        Ok(release) => release,
        Err(error) => {
            tracing::warn!(%error, "Не удалось проверить обновления Lampa");
            return Ok(json!({
                "status": "error",
                "message": "Не удалось проверить обновления. Проверьте подключение и повторите позже."
            }));
        }
    };
    let latest_version = parse_ac3_version(&latest.tag_name).ok_or_else(|| {
        AppError::new(format!(
            "GitHub вернул неподдерживаемую версию Lampa: {}",
            latest.tag_name
        ))
    })?;

    if latest_version > current_version {
        Ok(json!({
            "status": "manual",
            "version": latest.tag_name,
            "url": APP_RELEASES_URL,
            "message": "Доступна новая версия Lampa. Автоматическая установка в Rust-сборке не настроена; скачайте установщик на странице GitHub Releases."
        }))
    } else {
        Ok(json!({
            "status": "up-to-date",
            "version": current,
            "message": "Установлена последняя версия Lampa."
        }))
    }
}

#[tauri::command]
pub fn app_open_dev_tools(
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), AppError> {
    state.require_trusted(&window)?;
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    {
        window.open_devtools();
        Ok(())
    }
    #[cfg(target_os = "android")]
    {
        let _ = window;
        Err(AppError::new("DevTools не поддерживаются на Android"))
    }
}

#[tauri::command]
pub fn app_get_app_version(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<String, AppError> {
    state.require_trusted(&window)?;
    Ok(app.package_info().version.to_string())
}

const APP_RELEASES_URL: &str = "https://github.com/ARST113/lampa-desktop/releases";
const APP_RELEASES_API: &str =
    "https://api.github.com/repos/ARST113/lampa-desktop/releases?per_page=100";

type Ac3Version = (u64, u64, u64, u64);

#[derive(Deserialize)]
struct GithubRelease {
    tag_name: String,
    draft: bool,
}

async fn latest_ac3_release() -> Result<GithubRelease, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent("Lampa-Desktop-Updater")
        .build()
        .map_err(|error| format!("Не удалось создать HTTP-клиент: {error}"))?;
    let response = client
        .get(APP_RELEASES_API)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|error| format!("Запрос GitHub Releases не выполнен: {error}"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("GitHub Releases вернул HTTP {status}"));
    }
    let releases: Vec<GithubRelease> = response
        .json()
        .await
        .map_err(|error| format!("Некорректный ответ GitHub Releases: {error}"))?;
    releases
        .into_iter()
        .filter(|release| !release.draft)
        .filter_map(|release| {
            parse_ac3_version(&release.tag_name).map(|version| (version, release))
        })
        .max_by(|left, right| left.0.cmp(&right.0))
        .map(|(_, release)| release)
        .ok_or_else(|| "В GitHub Releases нет опубликованных сборок канала ac3".to_owned())
}

fn parse_ac3_version(value: &str) -> Option<Ac3Version> {
    let value = value.strip_prefix('v').unwrap_or(value);
    let (core, prerelease) = value.split_once('-')?;
    let mut core = core.split('.');
    let major = parse_version_number(core.next()?)?;
    let minor = parse_version_number(core.next()?)?;
    let patch = parse_version_number(core.next()?)?;
    if core.next().is_some() {
        return None;
    }

    let mut prerelease = prerelease.split('.');
    if prerelease.next()? != "ac3" {
        return None;
    }
    let build = parse_version_number(prerelease.next()?)?;
    if prerelease.next().is_some() {
        return None;
    }
    Some((major, minor, patch, build))
}

fn parse_version_number(value: &str) -> Option<u64> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::parse_ac3_version;

    #[test]
    fn parses_and_orders_ac3_versions() {
        let current = parse_ac3_version("1.6.0-ac3.24").unwrap();
        assert_eq!(current, parse_ac3_version("v1.6.0-ac3.24").unwrap());
        assert!(parse_ac3_version("1.6.0-ac3.25").unwrap() > current);
        assert!(parse_ac3_version("1.10.0-ac3.1").unwrap() > current);
        assert!(parse_ac3_version("2.0.0-ac3.0").unwrap() > current);
    }

    #[test]
    fn rejects_versions_outside_the_ac3_channel() {
        for value in [
            "1.6.0",
            "1.6.0-ac4.24",
            "1.6.0-ac3",
            "1.6.0-ac3.24.extra",
            "1.6-ac3.24",
            "v1.6.0-ac3.x",
        ] {
            assert!(parse_ac3_version(value).is_none(), "{value}");
        }
    }
}
