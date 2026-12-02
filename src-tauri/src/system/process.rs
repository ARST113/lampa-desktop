use crate::error::AppError;
use crate::state::AppState;
use crate::system::models::ProcessErrorEvent;
use crate::system::paths::canonical_roots;
use crate::system::validation::{
    resolve_tool, valid_process_id, validate_spawn_options, validate_tool_args, SpawnOptions,
};
use std::collections::HashSet;
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex};
use tauri::{Emitter, Manager, State, Webview, WebviewWindow};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

const MAX_CONCURRENT_PROCESSES: usize = 4;
const MAX_OUTPUT_BYTES: usize = 8 * 1024 * 1024;

static ACTIVE_IDS: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

struct ProcessSlot(String);

impl ProcessSlot {
    fn acquire(id: &str) -> Result<Self, String> {
        let mut active = ACTIVE_IDS.lock().unwrap_or_else(|error| error.into_inner());
        if active.len() >= MAX_CONCURRENT_PROCESSES {
            return Err("Слишком много одновременно запущенных процессов".to_owned());
        }
        if !active.insert(id.to_owned()) {
            return Err("Процесс с таким ID уже запущен".to_owned());
        }
        Ok(Self(id.to_owned()))
    }
}

impl Drop for ProcessSlot {
    fn drop(&mut self) {
        if let Ok(mut active) = ACTIVE_IDS.lock() {
            active.remove(&self.0);
        }
    }
}

fn event_name(kind: &str, id: &str) -> String {
    format!("child-process-spawn-{kind}-{id}")
}

fn emit_error(webview: &Webview, id: &str, message: impl Into<String>) {
    let payload = ProcessErrorEvent {
        name: "Error",
        message: message.into(),
    };
    if let Err(error) = webview.emit(&event_name("error", id), payload) {
        tracing::warn!(%error, %id, "Не удалось отправить событие ошибки процесса");
    }
}

async fn forward_output<R: AsyncRead + Unpin>(
    mut reader: R,
    webview: Webview,
    id: String,
    kind: &'static str,
    output_bytes: Arc<std::sync::atomic::AtomicUsize>,
    limit_reported: Arc<std::sync::atomic::AtomicBool>,
) {
    let mut buffer = vec![0_u8; 16 * 1024];
    loop {
        let read = match reader.read(&mut buffer).await {
            Ok(read) => read,
            Err(error) => {
                emit_error(&webview, &id, format!("Ошибка чтения {kind}: {error}"));
                return;
            }
        };
        if read == 0 {
            return;
        }
        let total = output_bytes.fetch_add(read, std::sync::atomic::Ordering::Relaxed) + read;
        if total > MAX_OUTPUT_BYTES {
            if !limit_reported.swap(true, std::sync::atomic::Ordering::AcqRel) {
                emit_error(
                    &webview,
                    &id,
                    "Превышен лимит вывода процесса; поток закрыт",
                );
            }
            return;
        }
        let text = String::from_utf8_lossy(&buffer[..read]).into_owned();
        if let Err(error) = webview.emit(&event_name(kind, &id), text) {
            tracing::warn!(%error, %id, kind, "Не удалось отправить вывод процесса");
        }
    }
}

#[tauri::command]
pub async fn child_process_spawn(
    id: String,
    command: String,
    args: Vec<String>,
    options: Option<serde_json::Value>,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), AppError> {
    state.require_trusted(&window)?;
    if !valid_process_id(&id) {
        return Err(AppError::invalid_argument("Некорректный ID процесса"));
    }
    let webview = window.as_ref().clone();
    #[cfg(target_os = "android")]
    {
        emit_error(
            &webview,
            &id,
            "Запуск локальных процессов недоступен на Android",
        );
        return Ok(());
    }

    let prepared = async {
        let options = match options {
            Some(value) => serde_json::from_value::<SpawnOptions>(value)
                .map_err(|error| format!("Некорректные options: {error}"))?,
            None => SpawnOptions::default(),
        };
        let roots = canonical_roots(window.app_handle());
        let cwd = validate_spawn_options(&options, &roots)?;
        let (executable, tool) = resolve_tool(&command)?;
        if matches!(tool.kind, crate::system::validation::ToolKind::Media) {
            return Err(
                "Внешние видеоплееры отключены. Используйте встроенный плеер Lampa.".to_owned(),
            );
        }
        validate_tool_args(&tool, &args, &roots)?;
        Ok::<_, String>((executable, args, options, cwd))
    }
    .await;

    let (executable, args, options, cwd) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            emit_error(&webview, &id, error);
            return Ok(());
        }
    };
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    {
        let slot = match ProcessSlot::acquire(&id) {
            Ok(slot) => slot,
            Err(error) => {
                emit_error(&webview, &id, error);
                return Ok(());
            }
        };
        let mut process = Command::new(executable);
        process
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(cwd) = cwd {
            process.current_dir(cwd);
        }
        for (name, value) in options.env {
            process.env(name, value);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let creation_flags = if options.windows_hide.unwrap_or(true) {
                0x0800_0000 // CREATE_NO_WINDOW
            } else {
                0
            };
            CommandExt::creation_flags(process.as_std_mut(), creation_flags);
        }

        let mut child = match process.spawn() {
            Ok(child) => child,
            Err(error) => {
                emit_error(
                    &webview,
                    &id,
                    format!("Не удалось запустить процесс: {error}"),
                );
                return Ok(());
            }
        };
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let output_bytes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let limit_reported = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut readers = Vec::new();
        if let Some(stdout) = stdout {
            readers.push(tokio::spawn(forward_output(
                stdout,
                webview.clone(),
                id.clone(),
                "stdout",
                output_bytes.clone(),
                limit_reported.clone(),
            )));
        }
        if let Some(stderr) = stderr {
            readers.push(tokio::spawn(forward_output(
                stderr,
                webview.clone(),
                id.clone(),
                "stderr",
                output_bytes.clone(),
                limit_reported.clone(),
            )));
        }

        tokio::spawn(async move {
            let _slot = slot;
            let status = child.wait().await;
            for reader in readers {
                let _ = reader.await;
            }
            match status {
                Ok(status) => {
                    if let Err(error) = webview.emit(&event_name("exit", &id), status.code()) {
                        tracing::warn!(%error, %id, "Не удалось отправить событие выхода процесса");
                    }
                }
                Err(error) => {
                    emit_error(&webview, &id, format!("Ошибка ожидания процесса: {error}"))
                }
            }
        });
        Ok(())
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        emit_error(
            &webview,
            &id,
            "Запуск локальных процессов не поддерживается",
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_event_names_are_stable() {
        assert_eq!(
            event_name("stdout", "abc123"),
            "child-process-spawn-stdout-abc123"
        );
        assert_eq!(
            event_name("stderr", "abc-123"),
            "child-process-spawn-stderr-abc-123"
        );
        assert_eq!(
            event_name("exit", "abc_123"),
            "child-process-spawn-exit-abc_123"
        );
        assert_eq!(
            event_name("error", "abc123"),
            "child-process-spawn-error-abc123"
        );
    }

    #[test]
    fn process_ids_are_unique_and_concurrency_is_bounded() {
        let mut slots = Vec::new();
        for index in 0..MAX_CONCURRENT_PROCESSES {
            slots.push(ProcessSlot::acquire(&format!("test-{index}")).unwrap());
        }
        assert!(ProcessSlot::acquire("test-overflow").is_err());
        assert!(ProcessSlot::acquire("test-0").is_err());
        slots.pop();
        assert!(ProcessSlot::acquire("test-overflow").is_ok());
    }
}
