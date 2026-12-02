use crate::torrserver::config::local_base_url;
use crate::torrserver::network::{probe_client, request_shutdown};
use serde::Serialize;
use serde_json::{json, Value};
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;
#[cfg(any(windows, test))]
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tauri::{AppHandle, Emitter};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Child;
#[cfg(any(windows, test))]
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio::time::{sleep, timeout};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

pub struct ManagedProcess {
    pub child: Mutex<Child>,
    pub pid: u32,
    pub port: u16,
    pub extra_args: Vec<String>,
    pub ready: AtomicBool,
    exit: OnceLock<ProcessExit>,
}

impl ManagedProcess {
    pub fn restart_args(&self) -> Vec<String> {
        let mut args = vec!["--port".to_string(), self.port.to_string()];
        args.extend(self.extra_args.iter().cloned());
        args
    }
}

pub struct SpawnedProcess {
    pub process: Arc<ManagedProcess>,
    pub stdout: tokio::process::ChildStdout,
    pub stderr: tokio::process::ChildStderr,
}

#[cfg(windows)]
pub fn spawn_process(
    executable: &std::path::Path,
    data_dir: &std::path::Path,
    working_dir: &std::path::Path,
    port: u16,
    extra_args: &[String],
) -> Result<SpawnedProcess, String> {
    let mut command = Command::new(executable);
    command
        .arg("--port")
        .arg(port.to_string())
        .arg("--path")
        .arg(data_dir)
        .args(extra_args)
        .current_dir(working_dir)
        .env("HOME", working_dir)
        .env("USERPROFILE", working_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .creation_flags(CREATE_NO_WINDOW);
    let mut child = command
        .spawn()
        .map_err(|_| "Не удалось запустить TorrServer".to_string())?;
    let pid = child
        .id()
        .ok_or_else(|| "TorrServer запущен без идентификатора процесса".to_string())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "Не удалось получить stdout TorrServer".to_string())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "Не удалось получить stderr TorrServer".to_string())?;
    Ok(SpawnedProcess {
        process: Arc::new(ManagedProcess {
            child: Mutex::new(child),
            pid,
            port,
            extra_args: extra_args.to_vec(),
            ready: AtomicBool::new(false),
            exit: OnceLock::new(),
        }),
        stdout,
        stderr,
    })
}

#[cfg(not(windows))]
pub fn spawn_process(
    _executable: &std::path::Path,
    _data_dir: &std::path::Path,
    _working_dir: &std::path::Path,
    _port: u16,
    _extra_args: &[String],
) -> Result<SpawnedProcess, String> {
    Err("Локальный запуск TorrServer поддерживается только в Windows".to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ProcessExit {
    pub code: Option<i32>,
    pub signal: Option<i32>,
}

impl ProcessExit {
    pub fn into_data(self) -> Value {
        json!({ "code": self.code, "signal": self.signal })
    }
}

fn from_exit(status: std::process::ExitStatus) -> ProcessExit {
    #[cfg(unix)]
    let signal = status.signal();
    #[cfg(not(unix))]
    let signal = None;
    ProcessExit {
        code: status.code(),
        signal,
    }
}

fn record_exit(process: &Arc<ManagedProcess>, status: std::process::ExitStatus) -> ProcessExit {
    let exit = from_exit(status);
    // Child::try_wait/wait reap the process only once. Cache the result so the
    // monitor, readiness probe and stop path all observe the same exit.
    let _ = process.exit.set(exit);
    exit
}

pub async fn try_wait(process: &Arc<ManagedProcess>) -> Result<Option<ProcessExit>, String> {
    if let Some(exit) = process.exit.get() {
        return Ok(Some(*exit));
    }
    let mut child = process.child.lock().await;
    if let Some(exit) = process.exit.get() {
        return Ok(Some(*exit));
    }
    child
        .try_wait()
        .map(|status| status.map(|status| record_exit(process, status)))
        .map_err(|_| "Не удалось проверить состояние процесса TorrServer".to_string())
}

pub async fn wait_for_exit(
    process: &Arc<ManagedProcess>,
    duration: Duration,
) -> Result<Option<ProcessExit>, String> {
    let wait = async {
        loop {
            if let Some(status) = try_wait(process).await? {
                return Ok(Some(status));
            }
            sleep(Duration::from_millis(100)).await;
        }
    };
    match timeout(duration, wait).await {
        Ok(result) => result,
        Err(_) => Ok(None),
    }
}

async fn kill_and_wait(process: &Arc<ManagedProcess>) -> Result<ProcessExit, String> {
    {
        let mut child = process.child.lock().await;
        if let Some(exit) = process.exit.get() {
            return Ok(*exit);
        }
        if let Some(status) = child
            .try_wait()
            .map_err(|_| "Не удалось проверить состояние процесса TorrServer".to_string())?
        {
            return Ok(record_exit(process, status));
        }
        if let Err(_) = child.start_kill() {
            // The process may exit between try_wait and start_kill. Reap that
            // normal exit instead of reporting a spurious kill failure.
            if let Some(status) = child
                .try_wait()
                .map_err(|_| "Не удалось проверить состояние процесса TorrServer".to_string())?
            {
                return Ok(record_exit(process, status));
            }
            return Err("Не удалось принудительно остановить TorrServer".to_string());
        }
    }
    if let Some(status) = wait_for_exit(process, STOP_TIMEOUT).await? {
        return Ok(status);
    }
    let mut child = process.child.lock().await;
    if let Some(exit) = process.exit.get() {
        return Ok(*exit);
    }
    let status = timeout(STOP_TIMEOUT, child.wait())
        .await
        .map_err(|_| "TorrServer не завершился после принудительной остановки".to_string())?
        .map_err(|_| "Не удалось дождаться завершения TorrServer".to_string())?;
    Ok(record_exit(process, status))
}

/// Windows has no portable graceful Child::kill. A ready, verified local
/// server is asked to shut down through its own API; kill() is the fallback.
pub async fn stop_process(process: &Arc<ManagedProcess>) -> Result<ProcessExit, String> {
    if let Some(status) = try_wait(process).await? {
        return Ok(status);
    }
    if process.ready.load(Ordering::Acquire) {
        let client = probe_client()?;
        let base = local_base_url(process.port)?;
        if request_shutdown(&base, &client).await.unwrap_or(false) {
            if let Some(status) = wait_for_exit(process, STOP_TIMEOUT).await? {
                return Ok(status);
            }
        }
    }
    kill_and_wait(process).await
}

pub async fn forward_output<R>(mut reader: R, app: AppHandle, kind: &'static str)
where
    R: AsyncRead + Unpin + Send + 'static,
{
    let mut buffer = vec![0_u8; 8192];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) => break,
            Ok(read) => {
                let data = String::from_utf8_lossy(&buffer[..read]).into_owned();
                let event = json!({
                    "type": kind,
                    "data": data,
                    "timestamp": chrono::Utc::now().timestamp_millis(),
                });
                let _ = app.emit("torrserver-output", event);
            }
            Err(_) => {
                let event = json!({
                    "type": "error",
                    "data": "Ошибка чтения вывода TorrServer",
                    "timestamp": chrono::Utc::now().timestamp_millis(),
                });
                let _ = app.emit("torrserver-output", event);
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn exit_is_cached_for_every_observer() {
        // Run the test harness, not TorrServer. It exits cleanly on --list and
        // gives us a real Child without performing any installation operation.
        let child = Command::new(std::env::current_exe().unwrap())
            .arg("--list")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = child.id().unwrap();
        let process = Arc::new(ManagedProcess {
            child: Mutex::new(child),
            pid,
            port: 18090,
            extra_args: vec!["--rdb".to_string(), "--webdav".to_string()],
            ready: AtomicBool::new(false),
            exit: OnceLock::new(),
        });

        let args = process.restart_args();
        let parsed = crate::torrserver::config::parse_start_arguments(&args, 8090).unwrap();
        assert_eq!(parsed.port, 18090);
        assert_eq!(parsed.extra, ["--rdb", "--webdav"]);

        let first = stop_process(&process).await.unwrap();
        assert_eq!(try_wait(&process).await.unwrap(), Some(first));
        assert_eq!(
            wait_for_exit(&process, Duration::ZERO).await.unwrap(),
            Some(first)
        );
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn non_windows_never_executes_a_local_server() {
        let result = spawn_process(
            std::path::Path::new("does-not-exist"),
            std::path::Path::new("data"),
            std::path::Path::new("."),
            8090,
            &[],
        );
        assert!(result.is_err());
    }
}
