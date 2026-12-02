#[cfg(target_os = "android")]
use crate::commands::player_android;
use crate::commands::{app, cloud, player_windows, settings, store, subtitles, system, torrserver};
use crate::error::AppError;
use crate::state::{is_local_app_url, parse_url, same_origin, AppState};
use std::sync::Arc;
use tauri::ipc::CapabilityBuilder;
use tauri::{generate_context, Manager, WebviewWindowBuilder};
use url::Url;

pub fn run() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .try_init()?;

    let tauri_app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .invoke_handler(tauri::generate_handler![
            app::app_close_app,
            app::app_toggle_fullscreen,
            app::app_get_fullscreen_mode,
            app::app_set_fullscreen_mode,
            app::app_load_url,
            #[cfg(not(target_os = "android"))]
            app::app_open_address_editor,
            app::app_check_updates,
            app::app_open_dev_tools,
            app::app_get_app_version,
            store::store_get_trusted,
            store::store_set_trusted,
            store::store_has_trusted,
            store::store_delete_trusted,
            store::store_snapshot_trusted,
            settings::settings_export_to_file_trusted,
            settings::settings_import_from_file_trusted,
            torrserver::torrserver_start_trusted,
            torrserver::torrserver_stop_trusted,
            torrserver::torrserver_restart_trusted,
            torrserver::torrserver_reinstall_trusted,
            torrserver::torrserver_status_trusted,
            torrserver::torrserver_server_info_trusted,
            torrserver::torrserver_check_gst_trusted,
            torrserver::torrserver_download_trusted,
            torrserver::torrserver_check_update_trusted,
            torrserver::torrserver_update_trusted,
            torrserver::torrserver_uninstall_trusted,
            torrserver::torrserver_is_installed_trusted,
            system::folder_open_trusted,
            system::fs_exists_sync_trusted,
            system::child_process_spawn_trusted,
            #[cfg(target_os = "windows")]
            player_windows::native_player_play_trusted,
            #[cfg(target_os = "windows")]
            player_windows::native_player_command_trusted,
            #[cfg(target_os = "windows")]
            player_windows::native_player_status_trusted,
            #[cfg(target_os = "windows")]
            player_windows::native_player_capabilities_trusted,
            #[cfg(target_os = "android")]
            player_android::native_player_play_trusted,
            #[cfg(target_os = "android")]
            player_android::native_player_command_trusted,
            #[cfg(target_os = "android")]
            player_android::native_player_status_trusted,
            #[cfg(target_os = "android")]
            player_android::native_player_capabilities_trusted,
            subtitles::subtitles_watch_trusted,
            subtitles::subtitles_unwatch_trusted,
            subtitles::subtitles_seek_trusted,
            subtitles::subtitles_probe_trusted,
            subtitles::subtitles_extract_trusted,
            subtitles::subtitles_cancel_trusted,
            cloud::export_settings_to_cloud_trusted,
            cloud::import_settings_from_cloud_trusted,
        ])
        .setup(|app| {
            let handle = app.handle().clone();
            // Initialise the shared store before loading root state so imports,
            // portable profiles and legacy settings use the same config file.
            crate::store::snapshot_app_settings(&handle).map_err(AppError::new)?;
            let state_path = crate::store::config_path(&handle).map_err(AppError::new)?;
            let state = Arc::new(AppState::load(state_path)?);
            let lampa_url = state.lampa_url();
            let mut remote_origin = parse_url(&lampa_url)?;
            remote_origin.set_path("");
            remote_origin.set_query(None);
            remote_origin.set_fragment(None);

            app.manage(state.as_ref().clone());
            allow_remote_ipc(&handle, &remote_origin)?;

            let config = app
                .config()
                .app
                .windows
                .iter()
                .find(|window| window.label == "main")
                .cloned()
                .ok_or_else(|| AppError::new("В конфигурации нет окна main"))?;
            let navigation_state = state.clone();
            let mut builder = WebviewWindowBuilder::from_config(app, &config)?
                .initialization_script(include_str!("../../src/compat/electron-api.js"))
                .initialization_script(include_str!("../../src/compat/player/contract.js"))
                .initialization_script(include_str!("../../src/compat/player/native-player.js"))
                .initialization_script(if cfg!(target_os = "windows") {
                    "window.__LAMPA_WINDOWS_TUBE__ = true;"
                } else {
                    ""
                })
                .initialization_script(include_str!("../../src/compat/player/lampa-init.js"))
                .initialization_script(include_str!("../../src/compat/plugins/managed-plugins.js"))
                .on_navigation(move |url| allow_navigation(url, &navigation_state));

            #[cfg(target_os = "windows")]
            {
                builder = builder
                    .background_color(tauri::window::Color(0, 0, 0, 0))
                    .initialization_script(include_str!("../../src/compat/player/windows-tube.js"));
            }

            #[cfg(target_os = "android")]
            {
                builder = builder.user_agent(concat!(
                    "Mozilla/5.0 (Linux; Android; wv) AppleWebKit/537.36 (KHTML, like Gecko) ",
                    "Version/4.0 Chrome/158.0.0.0 Mobile Safari/537.36 Lampa_Client/",
                    env!("CARGO_PKG_VERSION")
                ));
            }

            #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
            {
                builder = builder
                    .initialization_script(include_str!("../../src/compat/desktop-settings.js"));
                builder = builder.on_new_window(move |url, _| {
                    open_external(&url);
                    tauri::webview::NewWindowResponse::Deny
                });
                if initial_fullscreen(&state.fullscreen_mode(), state.get("windowState").as_ref()) {
                    builder = builder.fullscreen(true);
                }
            }

            let window = builder.build()?;
            window.show()?;
            window.set_focus()?;
            let target = parse_url(&lampa_url)?;
            let startup_window = window.clone();
            tauri::async_runtime::spawn(async move {
                let _guard = state.navigation_lock().lock().await;
                if startup_window.url().is_ok_and(|url| {
                    is_local_app_url(&url)
                        && url
                            .query_pairs()
                            .any(|(key, value)| key == "mode" && value == "settings")
                }) {
                    return;
                }
                if let Err(error) = load_remote(&startup_window, target.clone()).await {
                    show_recovery(&startup_window, &target, &error.to_string());
                }
            });
            Ok(())
        })
        .build(generate_context!())?;

    let mut shutdown_started = false;
    tauri_app.run(move |handle, event| {
        if let tauri::RunEvent::ExitRequested { code, api, .. } = event {
            if shutdown_started {
                return;
            }
            shutdown_started = true;
            api.prevent_exit();
            let handle = handle.clone();
            let exit_code = code.unwrap_or(0);
            tauri::async_runtime::spawn(async move {
                let result = crate::torrserver::shared_manager().shutdown(&handle).await;
                if result.get("success").and_then(serde_json::Value::as_bool) != Some(true) {
                    tracing::warn!(?result, "TorrServer завершился с ошибкой при выходе");
                }
                handle.exit(exit_code);
            });
        }
    });
    Ok(())
}

pub(crate) fn allow_remote_ipc(app: &tauri::AppHandle, url: &Url) -> tauri::Result<()> {
    let origin = url.origin().ascii_serialization();
    app.add_capability(
        CapabilityBuilder::new(format!("lampa-remote-{}", origin))
            .window("main")
            .remote(format!("{origin}/*"))
            .local(false)
            .permission("allow-lampa-api")
            .permission("core:event:allow-listen")
            .permission("core:event:allow-unlisten"),
    )
}

fn initial_fullscreen(mode: &str, saved: Option<&serde_json::Value>) -> bool {
    match mode {
        "always" => true,
        "last" => saved
            .and_then(|v| v.get("fullscreen"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        _ => false,
    }
}

pub(crate) async fn load_remote(
    window: &tauri::WebviewWindow,
    target: Url,
) -> Result<(), AppError> {
    // Finished is also emitted for WebView2 error documents. Check connectivity
    // before replacing the local editor; this is not a proof of UI readiness.
    let response = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(12))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| AppError::new(e.to_string()))?
        .get(target.clone())
        .send()
        .await
        .map_err(|e| AppError::new(format!("Не удалось подключиться: {e}")))?;
    if !response.status().is_success() {
        return Err(AppError::new(format!(
            "Сервер вернул HTTP {}",
            response.status()
        )));
    }
    window
        .navigate(target)
        .map_err(|e| AppError::new(e.to_string()))
}

pub(crate) fn show_recovery(window: &tauri::WebviewWindow, target: &Url, error: &str) {
    #[cfg(any(target_os = "windows", target_os = "android"))]
    let base = "https://tauri.localhost/recovery.html";
    #[cfg(not(any(target_os = "windows", target_os = "android")))]
    let base = "tauri://localhost/recovery.html";
    if let Ok(mut url) = Url::parse(base) {
        url.query_pairs_mut()
            .append_pair("url", target.as_str())
            .append_pair("error", error);
        if let Err(error) = window.navigate(url) {
            tracing::warn!(%error, "Не удалось открыть страницу восстановления");
        }
    }
}

#[cfg(not(target_os = "android"))]
pub(crate) fn open_address_editor(
    window: &tauri::WebviewWindow,
    state: &AppState,
) -> Result<(), AppError> {
    #[cfg(target_os = "windows")]
    let base = "https://tauri.localhost/recovery.html";
    #[cfg(not(target_os = "windows"))]
    let base = "tauri://localhost/recovery.html";
    let mut url = parse_url(base)?;
    url.query_pairs_mut()
        .append_pair("url", &state.lampa_url())
        .append_pair("mode", "settings");
    window
        .navigate(url)
        .map_err(|error| AppError::new(error.to_string()))
}

#[cfg(test)]
mod startup_tests {
    use super::initial_fullscreen;
    use serde_json::json;
    #[test]
    fn fullscreen_respects_saved_mode() {
        let saved = json!({"fullscreen": true});
        assert!(initial_fullscreen("last", Some(&saved)));
        assert!(!initial_fullscreen("never", Some(&saved)));
        assert!(!initial_fullscreen("last", None));
        assert!(initial_fullscreen("always", None));
    }
}

fn allow_navigation(url: &Url, state: &AppState) -> bool {
    if url.as_str() == "about:blank" || is_local_app_url(url) {
        return true;
    }

    if let Ok(configured) = parse_url(&state.lampa_url()) {
        if same_origin(url, &configured) {
            return true;
        }
    }

    if matches!(url.scheme(), "http" | "https" | "mailto") {
        open_external(url);
    }
    false
}

fn open_external(url: &Url) {
    if !matches!(url.scheme(), "http" | "https" | "mailto") {
        return;
    }

    let target = url.to_string();
    std::thread::spawn(move || {
        if let Err(error) = opener::open(target) {
            tracing::warn!(%error, "Не удалось открыть внешнюю ссылку");
        }
    });
}
