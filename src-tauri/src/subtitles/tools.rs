use crate::subtitles::network::CancellationToken;
use crate::subtitles::{network, proxy};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, BufReader};
use tokio::process::Command;
use tokio::task::JoinHandle;
use tokio::time::{sleep_until, Instant};
use url::Url;

const TEXT_EXTENSIONS: &[&str] = &["srt", "vtt", "ass", "ssa"];
const MATROSKA_EXTENSIONS: &[&str] = &["mkv", "webm"];
const MAX_URL_BYTES: usize = 8192;
const MAX_TOOL_OUTPUT: usize = 2 * 1024 * 1024;
const MAX_PROBE_OUTPUT: usize = 1024 * 1024;

#[derive(Clone, Debug)]
pub enum MediaSource {
    Http(Url),
    File(PathBuf),
}

impl MediaSource {
    pub async fn parse(input: &str) -> Result<Self, String> {
        Self::parse_with_policy(input, &network::NetworkPolicy::media()).await
    }

    pub async fn parse_with_policy(
        input: &str,
        policy: &network::NetworkPolicy,
    ) -> Result<Self, String> {
        if input.len() > 16_384 || input.chars().any(char::is_control) {
            return Err("Некорректный URL субтитров.".to_string());
        }
        let url = Url::parse(input).map_err(|_| "Некорректный URL субтитров.".to_string())?;
        match url.scheme() {
            "http" | "https" => Ok(Self::Http(network::parse_media_url_with_policy(
                input, policy,
            )?)),
            "file" => {
                let mut extensions =
                    Vec::with_capacity(TEXT_EXTENSIONS.len() + MATROSKA_EXTENSIONS.len());
                extensions.extend_from_slice(TEXT_EXTENSIONS);
                extensions.extend_from_slice(MATROSKA_EXTENSIONS);
                Ok(Self::File(network::validate_file_url(input, &extensions)?))
            }
            "content" => {
                network::validate_content_url(input)?;
                Err("content:// субтитры требуют resolver с разрешением пользователя в root wrapper.".to_string())
            }
            _ => Err("Поддерживаются HTTP(S) и file:// субтитры.".to_string()),
        }
    }

    pub fn is_matroska(&self) -> bool {
        match self {
            Self::Http(url) => has_extension(url.path(), MATROSKA_EXTENSIONS),
            Self::File(path) => path
                .extension()
                .and_then(|value| value.to_str())
                .is_some_and(|extension| {
                    MATROSKA_EXTENSIONS
                        .iter()
                        .any(|allowed| allowed.eq_ignore_ascii_case(extension))
                }),
        }
    }

    pub fn is_text(&self) -> bool {
        match self {
            Self::Http(url) => has_extension(url.path(), TEXT_EXTENSIONS),
            Self::File(path) => path
                .extension()
                .and_then(|value| value.to_str())
                .is_some_and(|extension| {
                    TEXT_EXTENSIONS
                        .iter()
                        .any(|allowed| allowed.eq_ignore_ascii_case(extension))
                }),
        }
    }

    pub fn argument(&self) -> String {
        match self {
            Self::Http(url) => url.to_string(),
            Self::File(path) => path.to_string_lossy().into_owned(),
        }
    }

    fn protocol_whitelist(&self) -> &'static str {
        match self {
            Self::Http(_) => "http,https,tcp,tls",
            Self::File(_) => "file",
        }
    }
}

fn has_extension(path: &str, extensions: &[&str]) -> bool {
    let extension = path
        .rsplit_once('.')
        .map(|(_, value)| value)
        .unwrap_or_default();
    extensions
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(extension))
}

#[derive(Clone, Debug)]
pub struct ExtractionRequest {
    pub id: String,
    pub source: MediaSource,
    pub stream_index: u32,
    pub start: f64,
}

pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 96
        && id
            .bytes()
            .all(|value| value.is_ascii_alphanumeric() || value == b'-')
}

impl ExtractionRequest {
    pub async fn parse(value: &Value, require_stream: bool) -> Result<Self, String> {
        Self::parse_with_policy(value, require_stream, &network::NetworkPolicy::media()).await
    }

    pub async fn parse_with_policy(
        value: &Value,
        require_stream: bool,
        policy: &network::NetworkPolicy,
    ) -> Result<Self, String> {
        let object = value
            .as_object()
            .ok_or_else(|| "Запрос субтитров должен быть объектом.".to_string())?;
        let id = object
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| "Не указан ID запроса субтитров.".to_string())?;
        if !valid_id(id) {
            return Err("Некорректный ID запроса субтитров.".to_string());
        }
        let url = object
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| "Не указан URL субтитров.".to_string())?;
        if url.len() > MAX_URL_BYTES || url.chars().any(char::is_control) {
            return Err("Некорректный URL субтитров.".to_string());
        }
        let stream_index = if require_stream {
            let index = object
                .get("streamIndex")
                .and_then(Value::as_u64)
                .ok_or_else(|| "Некорректный индекс потока субтитров.".to_string())?;
            if index > 255 {
                return Err("Некорректный индекс потока субтитров.".to_string());
            }
            index as u32
        } else {
            0
        };
        let start = if require_stream {
            let start = object
                .get("start")
                .and_then(Value::as_f64)
                .ok_or_else(|| "Некорректное время начала субтитров.".to_string())?;
            if !start.is_finite() || !(0.0..=604_800.0).contains(&start) {
                return Err("Некорректное время начала субтитров.".to_string());
            }
            start
        } else {
            0.0
        };
        let source = MediaSource::parse_with_policy(url, policy).await?;
        // HTTP extraction is explicitly forced to Matroska with -f matroska,
        // so extensionless TorrServer stream URLs remain compatible.
        if !source.is_matroska() && matches!(&source, MediaSource::File(_)) {
            return Err("FFmpeg-обработка поддерживает только контейнеры MKV/WebM.".to_string());
        }
        Ok(Self {
            id: id.to_string(),
            source,
            stream_index,
            start,
        })
    }
}

#[derive(Clone, Debug)]
pub struct ToolError {
    pub message: String,
    pub cancelled: bool,
}

impl ToolError {
    fn message(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            cancelled: false,
        }
    }

    fn cancelled() -> Self {
        Self {
            message: String::new(),
            cancelled: true,
        }
    }
}

#[cfg(windows)]
fn validated_tool_path(path: PathBuf, expected: &str) -> Result<PathBuf, String> {
    let canonical = std::fs::canonicalize(&path)
        .map_err(|_| format!("{expected} не найден в ресурсах subtitle-tools."))?;
    let metadata = std::fs::metadata(&canonical)
        .map_err(|_| format!("{expected} не найден в ресурсах subtitle-tools."))?;
    let name = canonical
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or_default();
    if !metadata.is_file() || !name.eq_ignore_ascii_case(expected) {
        return Err(format!("{expected} не найден в ресурсах subtitle-tools."));
    }
    Ok(canonical)
}

#[cfg(windows)]
fn find_tool(expected: &str) -> Result<PathBuf, ToolError> {
    let tool = expected.strip_suffix(".exe").unwrap_or(expected);
    if let Some(path) = std::env::var_os(format!("LAMPA_{}_PATH", tool.to_ascii_uppercase())) {
        return validated_tool_path(PathBuf::from(path), expected).map_err(ToolError::message);
    }
    let mut candidates = Vec::new();
    if let Ok(executable) = std::env::current_exe() {
        if let Some(parent) = executable.parent() {
            candidates.push(parent.join("subtitle-tools").join(expected));
            candidates.push(
                parent
                    .join("resources")
                    .join("subtitle-tools")
                    .join(expected),
            );
            candidates.push(
                parent
                    .join("Resources")
                    .join("subtitle-tools")
                    .join(expected),
            );
        }
    }
    if let Ok(current) = std::env::current_dir() {
        candidates.push(current.join(".cache").join("subtitle-tools").join(expected));
    }
    for candidate in candidates {
        if candidate.is_file() {
            return validated_tool_path(candidate, expected).map_err(ToolError::message);
        }
    }
    Err(ToolError::message(format!(
        "{expected} не найден. Поместите инструмент в resources/subtitle-tools."
    )))
}

#[cfg(not(windows))]
fn find_tool(expected: &str) -> Result<PathBuf, ToolError> {
    let message = if cfg!(target_os = "android") {
        "На Android ffmpeg/ffprobe не поставляются: встроенные субтитры MKV недоступны.".to_string()
    } else {
        format!("{expected} доступен только в Windows-сборке с bundled subtitle-tools.")
    };
    Err(ToolError::message(message))
}

pub(crate) fn ensure_matroska_tools() -> Result<(), ToolError> {
    find_tool("ffprobe.exe")?;
    find_tool("ffmpeg.exe")?;
    Ok(())
}

async fn tool_argument(
    source: &MediaSource,
    token: &CancellationToken,
    policy: &network::NetworkPolicy,
) -> Result<(String, Option<proxy::MediaProxy>), ToolError> {
    match source {
        MediaSource::Http(url) => {
            let proxy = proxy::start_with_policy(url.as_str(), token, policy.clone())
                .await
                .map_err(ToolError::message)?;
            Ok((proxy.url.clone(), Some(proxy)))
        }
        MediaSource::File(_) => Ok((source.argument(), None)),
    }
}

fn base_arguments(source: &MediaSource) -> Vec<String> {
    vec![
        "-nostdin".to_string(),
        "-hide_banner".to_string(),
        "-loglevel".to_string(),
        "error".to_string(),
        "-protocol_whitelist".to_string(),
        source.protocol_whitelist().to_string(),
        "-rw_timeout".to_string(),
        "15000000".to_string(),
    ]
}

#[cfg(windows)]
fn configure_command(command: &mut Command) {
    command.creation_flags(0x0800_0000);
}

#[cfg(not(windows))]
fn configure_command(_command: &mut Command) {}

async fn terminate(child: &mut tokio::process::Child, stderr_task: &mut JoinHandle<()>) {
    let _ = child.start_kill();
    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
    stderr_task.abort();
}

fn emit_utf8<F>(pending: &mut Vec<u8>, on_data: &mut F)
where
    F: FnMut(String),
{
    loop {
        match std::str::from_utf8(pending) {
            Ok(text) => {
                if !text.is_empty() {
                    on_data(text.to_string());
                }
                pending.clear();
                return;
            }
            Err(error) => {
                if let Some(_) = error.error_len() {
                    on_data(String::from_utf8_lossy(pending).into_owned());
                    pending.clear();
                    return;
                }
                let valid = error.valid_up_to();
                if valid > 0 {
                    on_data(std::str::from_utf8(&pending[..valid]).unwrap().to_string());
                    pending.drain(..valid);
                }
                return;
            }
        }
    }
}

async fn run_process<F>(
    executable: &Path,
    arguments: Vec<String>,
    token: &CancellationToken,
    timeout: Duration,
    max_output: usize,
    mut on_data: F,
) -> Result<(), ToolError>
where
    F: FnMut(String),
{
    if token.is_cancelled() {
        return Err(ToolError::cancelled());
    }
    let mut command = Command::new(executable);
    configure_command(&mut command);
    for name in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ] {
        command.env_remove(name);
    }
    command
        .env("NO_PROXY", "*")
        .env("no_proxy", "*")
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .map_err(|_| ToolError::message("Не удалось запустить обработку субтитров."))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| ToolError::message("Не удалось открыть поток субтитров."))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| ToolError::message("Не удалось открыть поток ошибок."))?;
    let mut stderr_task = tokio::spawn(async move {
        let mut reader = BufReader::new(stderr);
        let mut buffer = [0u8; 4096];
        while reader.read(&mut buffer).await.is_ok_and(|count| count > 0) {}
    });
    let mut reader = BufReader::new(stdout);
    let mut buffer = [0u8; 16 * 1024];
    let mut pending = Vec::new();
    let mut output_bytes = 0usize;
    let deadline = Instant::now() + timeout;
    loop {
        let count = tokio::select! {
            biased;
            _ = token.cancelled() => {
                terminate(&mut child, &mut stderr_task).await;
                return Err(ToolError::cancelled());
            }
            _ = sleep_until(deadline) => {
                terminate(&mut child, &mut stderr_task).await;
                return Err(ToolError::message("Субтитры не загрузились вовремя."));
            }
            count = reader.read(&mut buffer) => match count {
                Ok(count) => count,
                Err(_) => {
                    terminate(&mut child, &mut stderr_task).await;
                    return Err(ToolError::message("Не удалось прочитать ответ FFmpeg."));
                }
            },
        };
        if count == 0 {
            break;
        }
        output_bytes = output_bytes.saturating_add(count);
        if output_bytes > max_output {
            terminate(&mut child, &mut stderr_task).await;
            return Err(ToolError::message("Слишком большой объём субтитров."));
        }
        pending.extend_from_slice(&buffer[..count]);
        emit_utf8(&mut pending, &mut on_data);
    }
    if !pending.is_empty() {
        on_data(String::from_utf8_lossy(&pending).into_owned());
    }
    let status = tokio::select! {
        biased;
        _ = token.cancelled() => {
            terminate(&mut child, &mut stderr_task).await;
            return Err(ToolError::cancelled());
        }
        _ = sleep_until(deadline) => {
            terminate(&mut child, &mut stderr_task).await;
            return Err(ToolError::message("Субтитры не загрузились вовремя."));
        }
        status = child.wait() => match status {
            Ok(status) => status,
            Err(_) => {
                terminate(&mut child, &mut stderr_task).await;
                return Err(ToolError::message("Ошибка ожидания FFmpeg."));
            }
        },
    };
    stderr_task.abort();
    if !status.success() {
        return Err(ToolError::message(
            "Не удалось прочитать текстовые субтитры из MKV. Повторно выберите дорожку.",
        ));
    }
    Ok(())
}

pub async fn probe(
    source: &MediaSource,
    token: &CancellationToken,
    policy: &network::NetworkPolicy,
) -> Result<Vec<Value>, ToolError> {
    let executable = find_tool("ffprobe.exe")?;
    let (argument, _proxy) = tool_argument(source, token, policy).await?;
    let mut arguments = base_arguments(source);
    arguments.extend([
        "-f".to_string(),
        "matroska".to_string(),
        "-select_streams".to_string(),
        "s".to_string(),
        "-show_entries".to_string(),
        "stream=index,codec_name,codec_type:stream_tags=language,title".to_string(),
        "-of".to_string(),
        "json".to_string(),
        argument,
    ]);
    let mut output = String::new();
    run_process(
        &executable,
        arguments,
        token,
        Duration::from_secs(30),
        MAX_PROBE_OUTPUT,
        |text| output.push_str(&text),
    )
    .await?;
    let value: Value = serde_json::from_str(&output)
        .map_err(|_| ToolError::message("FFprobe вернул некорректный ответ."))?;
    Ok(value
        .get("streams")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default())
}

pub async fn extract<F>(
    request: &ExtractionRequest,
    token: &CancellationToken,
    policy: &network::NetworkPolicy,
    mut on_data: F,
) -> Result<(), ToolError>
where
    F: FnMut(String),
{
    extract_window(
        &request.source,
        request.stream_index,
        request.start,
        90.0,
        token,
        policy,
        &mut on_data,
    )
    .await
}

pub async fn extract_collected(
    source: &MediaSource,
    stream_index: u32,
    start: f64,
    window: f64,
    token: &CancellationToken,
    policy: &network::NetworkPolicy,
) -> Result<String, ToolError> {
    let mut output = String::new();
    extract_window(
        source,
        stream_index,
        start,
        window,
        token,
        policy,
        &mut |text| {
            output.push_str(&text);
        },
    )
    .await?;
    Ok(output)
}

async fn extract_window<F>(
    source: &MediaSource,
    stream_index: u32,
    start: f64,
    window: f64,
    token: &CancellationToken,
    policy: &network::NetworkPolicy,
    on_data: &mut F,
) -> Result<(), ToolError>
where
    F: FnMut(String),
{
    let executable = find_tool("ffmpeg.exe")?;
    let (argument, _proxy) = tool_argument(source, token, policy).await?;
    let mut arguments = base_arguments(source);
    arguments.extend([
        "-ss".to_string(),
        format!("{start:.3}"),
        "-f".to_string(),
        "matroska".to_string(),
        "-i".to_string(),
        argument,
        "-t".to_string(),
        format!("{window:.3}"),
        "-map".to_string(),
        format!("0:{stream_index}"),
        "-vn".to_string(),
        "-an".to_string(),
        "-c:s".to_string(),
        "webvtt".to_string(),
        "-flush_packets".to_string(),
        "1".to_string(),
        "-f".to_string(),
        "webvtt".to_string(),
        "pipe:1".to_string(),
    ]);
    run_process(
        &executable,
        arguments,
        token,
        Duration::from_secs(120),
        MAX_TOOL_OUTPUT,
        on_data,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn extraction_request_rejects_injection_and_unbounded_fields() {
        let base = json!({
            "id": "request-1",
            "url": "https://93.184.216.34/movie.mkv",
            "streamIndex": 3,
            "start": 100
        });
        assert!(ExtractionRequest::parse(&base, true).await.is_ok());
        for patch in [
            json!({"id": "bad\nrequest"}),
            json!({"url": "http://93.184.216.34/movie.mkv\n-y"}),
            json!({"url": "concat:http://93.184.216.34/a|http://93.184.216.34/b"}),
            json!({"streamIndex": "0 -x"}),
            json!({"streamIndex": 256}),
            json!({"start": -1}),
        ] {
            let mut value = base.clone();
            for (key, item) in patch.as_object().unwrap() {
                value[key] = item.clone();
            }
            assert!(ExtractionRequest::parse(&value, true).await.is_err());
        }
    }

    #[test]
    fn request_ids_are_safe_and_bounded() {
        assert!(valid_id("123-abc"));
        assert!(valid_id(&"a".repeat(96)));
        assert!(!valid_id(""));
        assert!(!valid_id("bad id"));
        assert!(!valid_id(&"a".repeat(97)));
    }

    #[tokio::test]
    async fn local_and_content_sources_fail_closed_without_a_root_resolver() {
        let directory = tempfile::tempdir().unwrap();
        let subtitle = directory.path().join("subtitle.SRT");
        std::fs::write(&subtitle, b"1\n00:00:01,000 --> 00:00:02,000\nText").unwrap();
        let url = url::Url::from_file_path(&subtitle).unwrap().to_string();
        assert!(matches!(
            MediaSource::parse(&url).await.unwrap(),
            MediaSource::File(_)
        ));
        let request = json!({"id": "local-1", "url": url, "streamIndex": 0, "start": 0});
        assert!(ExtractionRequest::parse(&request, true).await.is_err());

        let container = directory.path().join("movie.MKV");
        std::fs::write(&container, b"not opened by validation").unwrap();
        let url = url::Url::from_file_path(&container).unwrap().to_string();
        let request = json!({"id": "local-2", "url": url, "streamIndex": 0, "start": 0});
        assert!(ExtractionRequest::parse(&request, true).await.is_ok());
        let error = MediaSource::parse("content://media.external.file/subtitle/42")
            .await
            .unwrap_err();
        assert!(error.contains("resolver"));
    }

    #[test]
    fn utf8_chunks_are_emitted_only_after_a_complete_sequence() {
        let mut pending = Vec::new();
        let mut output = String::new();
        for byte in "Привет".as_bytes() {
            pending.push(*byte);
            emit_utf8(&mut pending, &mut |text| output.push_str(&text));
        }
        assert!(pending.is_empty());
        assert_eq!(output, "Привет");
    }
}
