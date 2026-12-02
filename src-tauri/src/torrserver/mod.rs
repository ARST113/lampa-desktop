mod config;
mod install;
mod network;
mod process;
mod release;

use config::{
    parse_keep_data, parse_port_value, parse_start_arguments, path_string,
    reset_installation_settings, Directories, Settings, StartArguments, StatusView,
};
use install::{download_and_install, remove_installation_files};
use network::{fetch_release, probe_client, probe_gst, probe_server_info, probe_version};
use process::{forward_output, spawn_process, stop_process, try_wait, ManagedProcess, ProcessExit};
use release::{select_asset, windows_target, AssetTarget, Release, SelectedAsset};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};
use tokio::sync::Mutex;
use tokio::time::{sleep, timeout};
use url::{Host, Url};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Default)]
struct RuntimeState {
    process: Option<Arc<ManagedProcess>>,
    phase: String,
    gst_supported: Option<bool>,
    server_version: Option<String>,
    last_error: Option<String>,
}

pub struct TorrServerManager {
    operation: Mutex<()>,
    state: Mutex<RuntimeState>,
    shutting_down: AtomicBool,
}

impl Default for TorrServerManager {
    fn default() -> Self {
        Self {
            operation: Mutex::new(()),
            state: Mutex::new(RuntimeState {
                phase: "stopped".to_string(),
                ..RuntimeState::default()
            }),
            shutting_down: AtomicBool::new(false),
        }
    }
}

static SHARED: OnceLock<Arc<TorrServerManager>> = OnceLock::new();

pub fn shared_manager() -> Arc<TorrServerManager> {
    SHARED
        .get_or_init(|| Arc::new(TorrServerManager::default()))
        .clone()
}

#[derive(Debug)]
struct InstalledInfo {
    version: String,
    use_gst: bool,
    path: String,
    warning: Option<&'static str>,
}

fn failure(message: impl Into<String>) -> Value {
    json!({ "success": false, "message": message.into() })
}

fn needs_update(
    directories: &Directories,
    current: Option<&str>,
    latest: &str,
) -> Result<bool, String> {
    Ok(!directories.executable_exists_safely()? || current != Some(latest))
}

fn probe_port(
    requested: Option<&Value>,
    running_port: Option<u16>,
    configured_port: u16,
) -> Result<u16, String> {
    parse_port_value(
        requested.unwrap_or(&Value::Null),
        running_port.unwrap_or(configured_port),
    )
}

fn local_unavailable(operation: &str) -> Value {
    failure(format!(
        "Локальная операция TorrServer ({operation}) поддерживается только в Windows. На Android используйте tsRemoteUrl"
    ))
}

fn remote_host(base: &Url) -> String {
    match base.host() {
        Some(Host::Ipv6(address)) => format!("[{address}]"),
        Some(host) => host.to_string(),
        None => "localhost".to_string(),
    }
}

fn server_info_error(message: impl Into<String>) -> Value {
    json!({
        "version": null,
        "gstSupported": false,
        "gstDetails": null,
        "gstreamerVersion": null,
        "error": message.into(),
    })
}

fn empty_status(message: impl Into<String>) -> Value {
    StatusView {
        installed: false,
        running: false,
        pid: None,
        version: None,
        path: None,
        host: "localhost".to_string(),
        port: config::DEFAULT_PORT,
        use_gst: false,
        gst_supported: None,
        server_version: None,
        gst_mismatch: false,
        data_dir: None,
        executable_dir: None,
        status: "error".to_string(),
        remote: false,
        remote_configured: false,
        local_supported: cfg!(windows),
        error: Some(message.into()),
    }
    .into_json()
}

impl TorrServerManager {
    async fn refresh_process(&self) -> Result<Option<Arc<ManagedProcess>>, String> {
        let current = self.state.lock().await.process.clone();
        let Some(process) = current else {
            return Ok(None);
        };
        if let Some(exit) = try_wait(&process).await? {
            self.apply_exit(&process, exit).await;
            Ok(None)
        } else {
            Ok(Some(process))
        }
    }

    async fn apply_exit(&self, process: &Arc<ManagedProcess>, exit: ProcessExit) -> bool {
        let mut state = self.state.lock().await;
        if state
            .process
            .as_ref()
            .map_or(true, |current| !Arc::ptr_eq(current, process))
        {
            return false;
        }
        state.process = None;
        if exit.code.unwrap_or(0) == 0 {
            state.phase = "stopped".to_string();
            state.last_error = None;
        } else {
            state.phase = "error".to_string();
            state.last_error = Some("TorrServer завершился с ошибкой".to_string());
        }
        true
    }

    async fn clear_if_current(&self, process: &Arc<ManagedProcess>, phase: &str) {
        let mut state = self.state.lock().await;
        if state
            .process
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, process))
        {
            state.process = None;
            state.phase = phase.to_string();
            if phase == "stopped" {
                state.last_error = None;
            }
        }
    }

    async fn fail_if_current(&self, process: &Arc<ManagedProcess>, error: impl Into<String>) {
        let mut state = self.state.lock().await;
        if state
            .process
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, process))
        {
            state.process = None;
            state.phase = "error".to_string();
            state.last_error = Some(error.into());
        }
    }

    async fn set_error(&self, error: impl Into<String>) {
        let mut state = self.state.lock().await;
        state.phase = "error".to_string();
        state.last_error = Some(error.into());
    }

    /// A failed stop blocks replacement/removal even when process inspection
    /// itself fails; continuing in that state could race a live executable.
    async fn failed_stop_blocks(&self, result: &Value) -> bool {
        if result["success"].as_bool().unwrap_or(false) {
            return false;
        }
        match self.refresh_process().await {
            Ok(running) => running.is_some(),
            Err(_) => true,
        }
    }

    async fn monitor_process(self: &Arc<Self>, process: Arc<ManagedProcess>, app: AppHandle) {
        loop {
            sleep(Duration::from_millis(200)).await;
            let exit = match try_wait(&process).await {
                Ok(Some(exit)) => exit,
                Ok(None) => continue,
                Err(_) => {
                    let mut state = self.state.lock().await;
                    if state
                        .process
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(current, &process))
                    {
                        state.last_error =
                            Some("Не удалось проверить состояние процесса TorrServer".to_string());
                    }
                    continue;
                }
            };
            // Update state before notifying renderer listeners so status seen
            // immediately after the exit event cannot resurrect a dead PID.
            self.apply_exit(&process, exit).await;
            let event = json!({
                "type": "exit",
                "data": exit.into_data(),
                "timestamp": chrono::Utc::now().timestamp_millis(),
            });
            let _ = app.emit("torrserver-output", event);
            break;
        }
    }

    async fn install_release(
        &self,
        app: &AppHandle,
        release: &Release,
        asset: SelectedAsset,
        target: AssetTarget,
    ) -> Result<InstalledInfo, String> {
        let directories = Directories::load(app)?;
        let use_gst = asset.use_gst;
        let warning = asset.warning;
        let path = download_and_install(asset, &directories, target).await?;
        let version = release.tag_name.clone();
        config::write_installation_settings(app, &path, &version, use_gst)?;
        Ok(InstalledInfo {
            version,
            use_gst,
            path: path_string(&path),
            warning,
        })
    }

    async fn install_latest(
        &self,
        app: &AppHandle,
        use_gst: bool,
    ) -> Result<InstalledInfo, String> {
        let release = fetch_release(None).await?;
        let target = windows_target()?;
        let asset = select_asset(&release, target, use_gst, true)?;
        self.install_release(app, &release, asset, target).await
    }

    async fn start_remote(&self, settings: &Settings) -> Value {
        let Some(base) = settings.remote_url.as_ref() else {
            return local_unavailable("запуск");
        };
        let client = match probe_client() {
            Ok(client) => client,
            Err(error) => return failure(error),
        };
        match probe_version(base, &client).await {
            Ok(version) => json!({
                "success": true,
                "message": "Используется удалённый TorrServer",
                "pid": null,
                "port": base.port_or_known_default().unwrap_or(config::DEFAULT_PORT),
                "version": version,
                "gstSupported": null,
                "gstreamerVersion": null,
                "remote": true,
            }),
            Err(_) => failure("Удалённый TorrServer недоступен"),
        }
    }

    async fn start_local(
        self: &Arc<Self>,
        app: &AppHandle,
        settings: &Settings,
        args: Option<Vec<String>>,
    ) -> Value {
        if !cfg!(windows) {
            return local_unavailable("запуск");
        }
        if self.shutting_down.load(Ordering::Acquire) {
            return failure("Приложение завершает работу");
        }
        if let Some(error) = settings.remote_error {
            return failure(error);
        }
        if settings.remote_url.is_some() {
            return local_unavailable("запуск");
        }
        match self.refresh_process().await {
            Ok(Some(_)) => return failure("TorrServer уже запущен"),
            Ok(None) => {}
            Err(error) => return failure(error),
        }
        let directories = match Directories::load(app) {
            Ok(directories) => directories,
            Err(error) => return failure(error),
        };
        if let Err(error) = directories.ensure() {
            return failure(error);
        }
        let parsed: StartArguments =
            match parse_start_arguments(&args.unwrap_or_default(), settings.port) {
                Ok(parsed) => parsed,
                Err(error) => return failure(error),
            };
        let installed = match directories.executable_exists_safely() {
            Ok(installed) => installed && settings.version.is_some(),
            Err(error) => return failure(error),
        };
        if !installed || settings.gst_mismatch(installed) {
            if let Err(error) = self.install_latest(app, settings.use_gst).await {
                return failure(error);
            }
        }
        if self.shutting_down.load(Ordering::Acquire) {
            return failure("Приложение завершает работу");
        }
        // Settings may have switched to remote mode while an install was in
        // progress. Re-check immediately before creating a local process.
        let current_settings = match Settings::load(app) {
            Ok(settings) => settings,
            Err(error) => return failure(error),
        };
        if let Some(error) = current_settings.remote_error {
            return failure(error);
        }
        if current_settings.remote_url.is_some() {
            return local_unavailable("запуск");
        }
        let spawned = match spawn_process(
            &directories.executable,
            &directories.data,
            &directories.root,
            parsed.port,
            &parsed.extra,
        ) {
            Ok(spawned) => spawned,
            Err(error) => {
                let event = json!({
                    "type": "error",
                    "data": error,
                    "timestamp": chrono::Utc::now().timestamp_millis(),
                });
                let _ = app.emit("torrserver-output", event);
                self.set_error("Не удалось запустить TorrServer").await;
                return failure("Не удалось запустить TorrServer");
            }
        };
        let process = spawned.process;
        {
            let mut state = self.state.lock().await;
            state.process = Some(Arc::clone(&process));
            state.phase = "starting".to_string();
            state.gst_supported = None;
            state.server_version = None;
            state.last_error = None;
        }
        if self.shutting_down.load(Ordering::Acquire) {
            let _ = stop_process(&process).await;
            self.fail_if_current(&process, "Приложение завершает работу")
                .await;
            return failure("Приложение завершает работу");
        }
        let stdout_app = app.clone();
        let stderr_app = app.clone();
        tokio::spawn(forward_output(spawned.stdout, stdout_app, "stdout"));
        tokio::spawn(forward_output(spawned.stderr, stderr_app, "stderr"));
        tokio::spawn({
            let manager = Arc::clone(self);
            let process = Arc::clone(&process);
            let app = app.clone();
            async move { manager.monitor_process(process, app).await }
        });

        let client = match probe_client() {
            Ok(client) => client,
            Err(error) => {
                let _ = stop_process(&process).await;
                self.fail_if_current(&process, error.clone()).await;
                return failure(error);
            }
        };
        let base = match config::local_base_url(parsed.port) {
            Ok(base) => base,
            Err(error) => {
                let _ = stop_process(&process).await;
                self.fail_if_current(&process, error.clone()).await;
                return failure(error);
            }
        };
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        let version = loop {
            if let Some(exit) = match try_wait(&process).await {
                Ok(exit) => exit,
                Err(error) => {
                    self.fail_if_current(&process, error.clone()).await;
                    return failure(error);
                }
            } {
                let error = format!(
                    "TorrServer завершился сразу после запуска (код {})",
                    exit.code.unwrap_or(-1)
                );
                self.fail_if_current(&process, error.clone()).await;
                return failure(error);
            }
            match timeout(Duration::from_millis(800), probe_version(&base, &client)).await {
                Ok(Ok(version)) => break version,
                _ => {}
            }
            if Instant::now() >= deadline {
                let _ = stop_process(&process).await;
                let error = "TorrServer запущен, но HTTP API не ответил".to_string();
                self.fail_if_current(&process, error.clone()).await;
                return failure(error);
            }
            sleep(Duration::from_millis(200)).await;
        };
        let gst = probe_gst(&base, &client).await;
        if let Some(exit) = match try_wait(&process).await {
            Ok(exit) => exit,
            Err(error) => {
                self.fail_if_current(&process, error.clone()).await;
                return failure(error);
            }
        } {
            let error = format!(
                "TorrServer завершился во время запуска (код {})",
                exit.code.unwrap_or(-1)
            );
            self.fail_if_current(&process, error.clone()).await;
            return failure(error);
        }
        {
            let mut state = self.state.lock().await;
            if state
                .process
                .as_ref()
                .map_or(true, |current| !Arc::ptr_eq(current, &process))
            {
                return failure("TorrServer завершился во время запуска");
            }
            process
                .ready
                .store(true, std::sync::atomic::Ordering::Release);
            state.phase = "running".to_string();
            state.server_version = Some(version.clone());
            state.gst_supported = Some(gst.supported);
        }
        json!({
            "success": true,
            "message": "TorrServer запущен",
            "pid": process.pid,
            "port": parsed.port,
            "version": version,
            "gstSupported": gst.supported,
            "gstreamerVersion": gst.gstreamer_version,
        })
    }

    async fn ensure_local_stopped(&self) -> Result<(), Value> {
        match self.refresh_process().await {
            Ok(None) => Ok(()),
            Ok(Some(_)) => {
                let stopped = self.stop_locked().await;
                if self.failed_stop_blocks(&stopped).await {
                    Err(stopped)
                } else {
                    Ok(())
                }
            }
            Err(error) => Err(failure(error)),
        }
    }

    async fn start_impl(self: &Arc<Self>, app: &AppHandle, args: Option<Vec<String>>) -> Value {
        let _operation = self.operation.lock().await;
        if self.shutting_down.load(Ordering::Acquire) {
            return failure("Приложение завершает работу");
        }
        let settings = match Settings::load(app) {
            Ok(settings) => settings,
            Err(error) => return failure(error),
        };
        if let Some(error) = settings.remote_error {
            return failure(error);
        }
        if settings.remote_url.is_some() {
            if let Err(error) = self.ensure_local_stopped().await {
                return error;
            }
            return self.start_remote(&settings).await;
        }
        self.start_local(app, &settings, args).await
    }

    async fn stop_locked(&self) -> Value {
        let process = match self.refresh_process().await {
            Ok(process) => process,
            Err(error) => return failure(error),
        };
        let Some(process) = process else {
            let mut state = self.state.lock().await;
            state.phase = "stopped".to_string();
            state.last_error = None;
            return failure("TorrServer не запущен");
        };
        match stop_process(&process).await {
            Ok(_) => {
                self.clear_if_current(&process, "stopped").await;
                json!({ "success": true, "message": "TorrServer остановлен" })
            }
            Err(error) => {
                let mut state = self.state.lock().await;
                if state
                    .process
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, &process))
                {
                    state.last_error = Some(error.clone());
                }
                failure(error)
            }
        }
    }

    async fn stop_impl(&self, app: &AppHandle) -> Value {
        let _operation = self.operation.lock().await;
        // A managed local child must remain stoppable even if config.json has
        // become corrupt or a remote URL has been configured since startup.
        match self.refresh_process().await {
            Ok(Some(_)) => return self.stop_locked().await,
            Ok(None) => {}
            Err(error) => return failure(error),
        }
        let settings = match Settings::load(app) {
            Ok(settings) => settings,
            Err(error) => return failure(error),
        };
        if settings.remote_url.is_some() {
            return failure("Удалённый TorrServer не управляется приложением");
        }
        self.stop_locked().await
    }

    async fn restart_impl(self: &Arc<Self>, app: &AppHandle, args: Option<Vec<String>>) -> Value {
        let _operation = self.operation.lock().await;
        if self.shutting_down.load(Ordering::Acquire) {
            return failure("Приложение завершает работу");
        }
        let settings = match Settings::load(app) {
            Ok(settings) => settings,
            Err(error) => return failure(error),
        };
        if let Some(error) = settings.remote_error {
            return failure(error);
        }
        if settings.remote_url.is_some() {
            if let Err(error) = self.ensure_local_stopped().await {
                return error;
            }
            return self.start_remote(&settings).await;
        }
        let stopped = self.stop_locked().await;
        if self.failed_stop_blocks(&stopped).await {
            return stopped;
        }
        self.start_local(app, &settings, args).await
    }

    async fn download_impl(&self, app: &AppHandle, version: Option<String>) -> Value {
        let _operation = self.operation.lock().await;
        if self.shutting_down.load(Ordering::Acquire) {
            return failure("Приложение завершает работу");
        }
        if !cfg!(windows) {
            return local_unavailable("установка");
        }
        match self.refresh_process().await {
            Ok(Some(_)) => return failure("Остановите TorrServer перед установкой"),
            Ok(None) => {}
            Err(error) => return failure(error),
        }
        let settings = match Settings::load(app) {
            Ok(settings) => settings,
            Err(error) => return failure(error),
        };
        if let Some(error) = settings.remote_error {
            return failure(error);
        }
        if settings.remote_url.is_some() {
            return local_unavailable("установка");
        }
        let version = match version.as_deref().map(str::trim) {
            None | Some("") | Some("latest") => None,
            Some(tag) => Some(tag),
        };
        let result = async {
            let release = fetch_release(version).await?;
            let target = windows_target()?;
            let asset = select_asset(&release, target, settings.use_gst, true)?;
            self.install_release(app, &release, asset, target).await
        }
        .await;
        match result {
            Ok(info) => json!({
                "success": true,
                "path": info.path,
                "version": info.version,
                "useGst": info.use_gst,
                "warning": info.warning,
            }),
            Err(error) => failure(error),
        }
    }

    async fn reinstall_impl(self: &Arc<Self>, app: &AppHandle, args: Option<Vec<String>>) -> Value {
        let _operation = self.operation.lock().await;
        if self.shutting_down.load(Ordering::Acquire) {
            return failure("Приложение завершает работу");
        }
        if !cfg!(windows) {
            return local_unavailable("переустановка");
        }
        let settings = match Settings::load(app) {
            Ok(settings) => settings,
            Err(error) => return failure(error),
        };
        if let Some(error) = settings.remote_error {
            return failure(error);
        }
        if settings.remote_url.is_some() {
            return local_unavailable("переустановка");
        }
        let stopped = self.stop_locked().await;
        if self.failed_stop_blocks(&stopped).await {
            return stopped;
        }
        if let Err(error) = self.install_latest(app, settings.use_gst).await {
            return failure(error);
        }
        let settings = match Settings::load(app) {
            Ok(settings) => settings,
            Err(error) => return failure(error),
        };
        self.start_local(app, &settings, args).await
    }

    async fn check_update_impl(&self, app: &AppHandle) -> Value {
        let settings = match Settings::load(app) {
            Ok(settings) => settings,
            Err(error) => {
                return json!({
                    "hasUpdate": false,
                    "message": error,
                    "useGst": false,
                })
            }
        };
        if let Some(error) = settings.remote_error {
            return json!({
                "hasUpdate": false,
                "current": settings.version,
                "latest": null,
                "useGst": settings.use_gst,
                "message": error,
                "error": error,
            });
        }
        if !cfg!(windows) || settings.remote_url.is_some() {
            return json!({
                "hasUpdate": false,
                "current": settings.version,
                "latest": null,
                "useGst": settings.use_gst,
                "message": "Локальные обновления TorrServer недоступны на этой платформе",
                "error": "Локальные обновления TorrServer недоступны на этой платформе",
            });
        }
        let release = match fetch_release(None).await {
            Ok(release) => release,
            Err(error) => {
                return json!({
                    "hasUpdate": false,
                    "message": error,
                    "useGst": settings.use_gst,
                })
            }
        };
        let current = settings.version;
        let target = match windows_target() {
            Ok(target) => target,
            Err(error) => {
                return json!({
                    "hasUpdate": false,
                    "current": current,
                    "latest": release.tag_name,
                    "useGst": settings.use_gst,
                    "error": error,
                })
            }
        };
        if let Err(error) = select_asset(&release, target, settings.use_gst, false) {
            return json!({
                "hasUpdate": false,
                "current": current,
                "latest": release.tag_name,
                "useGst": settings.use_gst,
                "error": error,
            });
        }
        let has_update = match Directories::load(app).and_then(|directories| {
            needs_update(&directories, current.as_deref(), &release.tag_name)
        }) {
            Ok(has_update) => has_update,
            Err(error) => {
                return json!({
                    "hasUpdate": false,
                    "current": current,
                    "latest": release.tag_name,
                    "useGst": settings.use_gst,
                    "error": error,
                })
            }
        };
        json!({
            "hasUpdate": has_update,
            "current": current,
            "latest": release.tag_name,
            "useGst": settings.use_gst,
        })
    }

    async fn update_impl(self: &Arc<Self>, app: &AppHandle) -> Value {
        let _operation = self.operation.lock().await;
        if self.shutting_down.load(Ordering::Acquire) {
            return failure("Приложение завершает работу");
        }
        if !cfg!(windows) {
            return local_unavailable("обновление");
        }
        let settings = match Settings::load(app) {
            Ok(settings) => settings,
            Err(error) => return failure(error),
        };
        if let Some(error) = settings.remote_error {
            return failure(error);
        }
        if settings.remote_url.is_some() {
            return local_unavailable("обновление");
        }
        let release = match fetch_release(None).await {
            Ok(release) => release,
            Err(error) => return failure(error),
        };
        let target = match windows_target() {
            Ok(target) => target,
            Err(error) => return failure(error),
        };
        let asset = match select_asset(&release, target, settings.use_gst, false) {
            Ok(asset) => asset,
            Err(error) => return failure(error),
        };
        let has_update = match Directories::load(app).and_then(|directories| {
            needs_update(&directories, settings.version.as_deref(), &release.tag_name)
        }) {
            Ok(has_update) => has_update,
            Err(error) => return failure(error),
        };
        if !has_update {
            return json!({
                "success": false,
                "message": "Уже установлена последняя версия",
                "current": settings.version,
                "latest": release.tag_name,
                "useGst": settings.use_gst,
            });
        }
        let restart_args = match self.refresh_process().await {
            Ok(running) => running.map(|process| process.restart_args()),
            Err(error) => return failure(error),
        };
        if restart_args.is_some() {
            let stopped = self.stop_locked().await;
            if self.failed_stop_blocks(&stopped).await {
                return stopped;
            }
        }
        let installed = match self.install_release(app, &release, asset, target).await {
            Ok(installed) => installed,
            Err(error) => return failure(error),
        };
        if let Some(args) = restart_args {
            let settings = match Settings::load(app) {
                Ok(settings) => settings,
                Err(error) => {
                    return json!({
                        "success": true,
                        "message": "TorrServer обновлен, но не удалось прочитать настройки для запуска",
                        "version": installed.version,
                        "useGst": installed.use_gst,
                        "startError": error,
                    })
                }
            };
            let started = self.start_local(app, &settings, Some(args)).await;
            if !started["success"].as_bool().unwrap_or(false) {
                return json!({
                    "success": true,
                    "message": "TorrServer обновлен, но не удалось автоматически запустить",
                    "version": installed.version,
                    "useGst": installed.use_gst,
                    "startError": started["message"],
                });
            }
            return json!({
                "success": true,
                "message": "TorrServer успешно обновлен и запущен",
                "version": installed.version,
                "useGst": installed.use_gst,
            });
        }
        json!({
            "success": true,
            "message": "TorrServer успешно обновлен",
            "version": installed.version,
            "useGst": installed.use_gst,
        })
    }

    async fn remote_status(settings: &Settings) -> Value {
        let Some(base) = settings.remote_url.as_ref() else {
            return empty_status("Некорректный удалённый URL TorrServer");
        };
        let remote_version = match probe_client() {
            Ok(client) => probe_version(base, &client).await.ok(),
            Err(_) => None,
        };
        let running = remote_version.is_some();
        StatusView {
            installed: false,
            running,
            pid: None,
            version: remote_version.clone(),
            path: None,
            host: remote_host(base),
            port: base.port_or_known_default().unwrap_or(config::DEFAULT_PORT),
            use_gst: settings.use_gst,
            gst_supported: None,
            server_version: remote_version,
            gst_mismatch: false,
            data_dir: None,
            executable_dir: None,
            status: if running { "running" } else { "stopped" }.to_string(),
            remote: true,
            remote_configured: true,
            local_supported: cfg!(windows),
            error: (!running).then(|| "Удалённый TorrServer недоступен".to_string()),
        }
        .into_json()
    }

    async fn status_impl(&self, app: &AppHandle) -> Value {
        let settings = match Settings::load(app) {
            Ok(settings) => settings,
            Err(error) => return empty_status(error),
        };
        if settings.remote_url.is_some() {
            return Self::remote_status(&settings).await;
        }
        if !cfg!(windows) {
            let mut status =
                empty_status(settings.remote_error.unwrap_or(
                    "Локальный TorrServer недоступен в Android; используйте tsRemoteUrl",
                ));
            status["remoteConfigured"] = Value::Bool(settings.remote_configured);
            status["useGst"] = Value::Bool(settings.use_gst);
            status["port"] = json!(settings.port);
            return status;
        }
        let directories = match Directories::load(app) {
            Ok(directories) => directories,
            Err(error) => return empty_status(error),
        };
        let mut status_error = settings.remote_error.map(ToOwned::to_owned);
        match self.refresh_process().await {
            Ok(_) => {}
            Err(error) => status_error = Some(error),
        }
        let executable_exists = match directories.executable_exists_safely() {
            Ok(exists) => exists,
            Err(error) => {
                status_error = Some(error);
                false
            }
        };
        let installed = executable_exists && settings.version.is_some();
        let (current, running, pid, server_version, gst_supported, phase, last_error) = {
            let state = self.state.lock().await;
            let current = state.process.clone();
            (
                current.clone(),
                current.is_some(),
                current.as_ref().map(|process| process.pid),
                state.server_version.clone(),
                state.gst_supported,
                state.phase.clone(),
                state.last_error.clone(),
            )
        };
        if status_error.is_none() {
            status_error = last_error;
        }
        StatusView {
            installed,
            running,
            pid,
            version: settings.version.clone(),
            path: Some(path_string(&directories.executable)),
            host: "localhost".to_string(),
            port: current.map_or(settings.port, |process| process.port),
            use_gst: settings.use_gst,
            gst_supported,
            server_version,
            gst_mismatch: settings.gst_mismatch(installed),
            data_dir: Some(path_string(&directories.data)),
            executable_dir: Some(path_string(&directories.root)),
            status: phase,
            remote: false,
            remote_configured: settings.remote_configured,
            local_supported: true,
            error: status_error,
        }
        .into_json()
    }

    async fn server_info_impl(&self, app: &AppHandle, port: Option<Value>) -> Value {
        let settings = match Settings::load(app) {
            Ok(settings) => settings,
            Err(error) => return server_info_error(error),
        };
        if let Some(error) = settings.remote_error {
            return server_info_error(error);
        }
        let base = if let Some(remote) = settings.remote_url.as_ref() {
            remote.clone()
        } else {
            if !cfg!(windows) {
                return server_info_error("Удалённый TorrServer не настроен");
            }
            let running_port = match self.refresh_process().await {
                Ok(process) => process.map(|process| process.port),
                Err(error) => return server_info_error(error),
            };
            let port = match probe_port(port.as_ref(), running_port, settings.port) {
                Ok(port) => port,
                Err(error) => return server_info_error(error),
            };
            match config::local_base_url(port) {
                Ok(base) => base,
                Err(error) => return server_info_error(error),
            }
        };
        let client = match probe_client() {
            Ok(client) => client,
            Err(error) => return server_info_error(error),
        };
        probe_server_info(&base, &client).await
    }

    async fn check_gst_impl(&self, app: &AppHandle, port: Option<Value>) -> Value {
        let settings = match Settings::load(app) {
            Ok(settings) => settings,
            Err(error) => return json!({ "supported": false, "error": error }),
        };
        if let Some(error) = settings.remote_error {
            return json!({ "supported": false, "error": error });
        }
        let base = if let Some(remote) = settings.remote_url.as_ref() {
            remote.clone()
        } else {
            if !cfg!(windows) {
                return json!({
                    "supported": false,
                    "error": "Удалённый TorrServer не настроен",
                });
            }
            let running_port = match self.refresh_process().await {
                Ok(process) => process.map(|process| process.port),
                Err(error) => return json!({ "supported": false, "error": error }),
            };
            let port = match probe_port(port.as_ref(), running_port, settings.port) {
                Ok(port) => port,
                Err(error) => return json!({ "supported": false, "error": error }),
            };
            match config::local_base_url(port) {
                Ok(base) => base,
                Err(error) => return json!({ "supported": false, "error": error }),
            }
        };
        let client = match probe_client() {
            Ok(client) => client,
            Err(error) => return json!({ "supported": false, "error": error }),
        };
        probe_gst(&base, &client).await.into_json()
    }

    async fn is_installed_impl(&self, app: &AppHandle) -> Value {
        let settings = match Settings::load(app) {
            Ok(settings) => settings,
            Err(error) => {
                return json!({
                    "installed": false,
                    "executableExists": false,
                    "version": null,
                    "path": null,
                    "dataDir": null,
                    "useGst": false,
                    "gstMismatch": false,
                    "error": error,
                })
            }
        };
        if settings.remote_url.is_some() || (!cfg!(windows) && settings.remote_configured) {
            return json!({
                "installed": false,
                "executableExists": false,
                "version": null,
                "path": null,
                "dataDir": null,
                "useGst": settings.use_gst,
                "gstMismatch": false,
                "remote": settings.remote_url.is_some(),
                "remoteConfigured": settings.remote_configured,
                "localSupported": cfg!(windows),
                "error": settings.remote_error,
            });
        }
        if !cfg!(windows) {
            return json!({
                "installed": false,
                "executableExists": false,
                "version": null,
                "path": null,
                "dataDir": null,
                "useGst": settings.use_gst,
                "gstMismatch": false,
                "remote": false,
                "remoteConfigured": false,
                "localSupported": false,
                "error": "Локальный TorrServer недоступен в Android; используйте tsRemoteUrl",
            });
        }
        let directories = match Directories::load(app) {
            Ok(directories) => directories,
            Err(error) => {
                return json!({
                    "installed": false,
                    "executableExists": false,
                    "version": null,
                    "path": null,
                    "dataDir": null,
                    "useGst": settings.use_gst,
                    "gstMismatch": false,
                    "error": error,
                })
            }
        };
        let mut inspection_error = settings.remote_error.map(ToOwned::to_owned);
        let executable_exists = match directories.executable_exists_safely() {
            Ok(exists) => exists,
            Err(error) => {
                inspection_error = Some(error);
                false
            }
        };
        let installed = executable_exists && settings.version.is_some();
        json!({
            "installed": installed,
            "executableExists": executable_exists,
            "version": settings.version,
            "path": Some(path_string(&directories.executable)),
            "dataDir": Some(path_string(&directories.data)),
            "useGst": settings.use_gst,
            "gstMismatch": settings.gst_mismatch(installed),
            "remote": false,
            "remoteConfigured": settings.remote_configured,
            "localSupported": true,
            "error": inspection_error,
        })
    }

    async fn uninstall_impl(&self, app: &AppHandle, options: Option<Value>) -> Value {
        if !cfg!(windows) {
            return local_unavailable("удаление");
        }
        let keep_data = match parse_keep_data(&options) {
            Ok(keep_data) => keep_data,
            Err(error) => return failure(error),
        };
        let _operation = self.operation.lock().await;
        if self.shutting_down.load(Ordering::Acquire) {
            return failure("Приложение завершает работу");
        }
        let settings = match Settings::load_for_removal(app) {
            Ok(settings) => settings,
            Err(error) => return failure(error),
        };
        if let Some(error) = settings.remote_error {
            return failure(error);
        }
        if settings.remote_url.is_some() {
            return local_unavailable("удаление");
        }
        let directories = match Directories::load(app) {
            Ok(directories) => directories,
            Err(error) => return failure(error),
        };
        let stopped = self.stop_locked().await;
        if self.failed_stop_blocks(&stopped).await {
            return stopped;
        }
        let files_result = remove_installation_files(&directories, keep_data);
        let executable_remains = match directories.executable_exists_safely() {
            Ok(exists) => exists,
            Err(_) => true,
        };
        let settings_result = if executable_remains {
            Ok(())
        } else {
            // On a partial data-removal failure keep the GST preference, but
            // always clear installation metadata once the executable is gone.
            let preserve_use_gst = if keep_data || files_result.is_err() {
                Some(settings.use_gst)
            } else {
                None
            };
            reset_installation_settings(app, preserve_use_gst)
        };
        match (files_result, settings_result) {
            (Ok(deleted_items), Ok(())) => {
                let mut state = self.state.lock().await;
                state.phase = "stopped".to_string();
                state.gst_supported = None;
                state.server_version = None;
                state.last_error = None;
                json!({
                    "success": true,
                    "message": if keep_data { "TorrServer удален (данные сохранены)" } else { "TorrServer полностью удален" },
                    "deletedItems": deleted_items,
                    "keepData": keep_data,
                    "useGst": if keep_data { settings.use_gst } else { false },
                })
            }
            (Ok(deleted_items), Err(error)) => {
                self.set_error(error.clone()).await;
                let mut result = failure(error);
                result["deletedItems"] = json!(deleted_items);
                result["keepData"] = json!(keep_data);
                result
            }
            (Err(error), settings_result) => {
                let error = match settings_result {
                    Ok(()) => error,
                    Err(settings_error) => format!("{error}; {settings_error}"),
                };
                self.set_error(error.clone()).await;
                failure(error)
            }
        }
    }

    /// Optional application-exit hook for the root module. It is intentionally
    /// not a renderer command, never reads settings and never stops a remote
    /// server. The bounded lock wait prevents a long download from blocking exit.
    pub async fn shutdown(self: &Arc<Self>, _app: &AppHandle) -> Value {
        self.shutting_down.store(true, Ordering::Release);
        let _operation = match timeout(Duration::from_secs(15), self.operation.lock()).await {
            Ok(operation) => operation,
            Err(_) => {
                let process = self.state.lock().await.process.clone();
                let Some(process) = process else {
                    return json!({ "success": true, "message": "TorrServer не запущен" });
                };
                return match stop_process(&process).await {
                    Ok(_) => {
                        self.clear_if_current(&process, "stopped").await;
                        json!({ "success": true, "message": "TorrServer остановлен" })
                    }
                    Err(error) => failure(error),
                };
            }
        };
        match self.refresh_process().await {
            Ok(Some(_)) => self.stop_locked().await,
            Ok(None) => json!({ "success": true, "message": "TorrServer не запущен" }),
            Err(error) => failure(error),
        }
    }
}

// Domain API for the trusted root command wrappers. Keeping command attributes
// here as well would generate duplicate Tauri command symbols.
pub async fn torrserver_start(app: AppHandle, args: Option<Vec<String>>) -> Value {
    shared_manager().start_impl(&app, args).await
}

pub async fn torrserver_stop(app: AppHandle) -> Value {
    shared_manager().stop_impl(&app).await
}

pub async fn torrserver_restart(app: AppHandle, args: Option<Vec<String>>) -> Value {
    shared_manager().restart_impl(&app, args).await
}

pub async fn torrserver_reinstall(app: AppHandle, args: Option<Vec<String>>) -> Value {
    shared_manager().reinstall_impl(&app, args).await
}

pub async fn torrserver_status(app: AppHandle) -> Value {
    shared_manager().status_impl(&app).await
}

pub async fn torrserver_server_info(app: AppHandle, port: Option<Value>) -> Value {
    shared_manager().server_info_impl(&app, port).await
}

pub async fn torrserver_check_gst(app: AppHandle, port: Option<Value>) -> Value {
    shared_manager().check_gst_impl(&app, port).await
}

pub async fn torrserver_download(app: AppHandle, version: Option<String>) -> Value {
    shared_manager().download_impl(&app, version).await
}

pub async fn torrserver_check_update(app: AppHandle) -> Value {
    shared_manager().check_update_impl(&app).await
}

pub async fn torrserver_update(app: AppHandle) -> Value {
    shared_manager().update_impl(&app).await
}

pub async fn torrserver_uninstall(app: AppHandle, options: Option<Value>) -> Value {
    shared_manager().uninstall_impl(&app, options).await
}

pub async fn torrserver_is_installed(app: AppHandle) -> Value {
    shared_manager().is_installed_impl(&app).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_binary_requires_update_even_with_latest_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let directories = Directories::from_app_data(temp.path().to_path_buf());
        assert!(needs_update(&directories, Some("MatriX.140"), "MatriX.140").unwrap());
        directories.ensure().unwrap();
        std::fs::write(&directories.executable, b"fixture").unwrap();
        assert!(!needs_update(&directories, Some("MatriX.140"), "MatriX.140").unwrap());
        assert!(needs_update(&directories, Some("MatriX.139"), "MatriX.140").unwrap());
        assert!(needs_update(&directories, None, "MatriX.140").unwrap());
    }

    #[test]
    fn probe_port_prefers_explicit_then_live_then_configured() {
        assert_eq!(probe_port(None, Some(18090), 8090).unwrap(), 18090);
        assert_eq!(
            probe_port(Some(&Value::Null), Some(18090), 8090).unwrap(),
            18090
        );
        assert_eq!(probe_port(None, None, 8090).unwrap(), 8090);
        assert_eq!(
            probe_port(Some(&json!(19090)), Some(18090), 8090).unwrap(),
            19090
        );
        assert!(probe_port(Some(&json!(0)), Some(18090), 8090).is_err());
    }

    #[test]
    fn remote_ipv6_host_remains_a_usable_legacy_host_field() {
        let base = normalize_remote_url_for_test("http://[::1]:8090/base");
        assert_eq!(remote_host(&base), "[::1]");
    }

    fn normalize_remote_url_for_test(value: &str) -> Url {
        config::normalize_remote_url(value).unwrap()
    }

    #[test]
    fn failures_keep_the_legacy_success_and_message_shape() {
        let result = failure("test");
        assert_eq!(result["success"], false);
        assert_eq!(result["message"], "test");
    }
}
