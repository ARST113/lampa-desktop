use crate::system::models::{PlayerId, PlayerSpec, PLAYER_SPECS};
use crate::system::paths::{
    canonical_user_directory, canonical_user_file, display_path, is_media_file, validate_path_text,
};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use url::Url;

const MAX_ARGS: usize = 128;
const MAX_ARG_LENGTH: usize = 16_384;
const MAX_TOTAL_ARGS_LENGTH: usize = 131_072;
const MAX_URL_LENGTH: usize = 8192;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SubtitleTool {
    Ffmpeg,
    Ffprobe,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolKind {
    Media,
    Subtitle(SubtitleTool),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AllowedTool {
    pub(crate) name: String,
    pub(crate) kind: ToolKind,
}

impl AllowedTool {
    pub(crate) fn from_name(value: &str) -> Option<Self> {
        let name = normalize_executable_name(value)?;
        let kind = match name.as_str() {
            "ffmpeg" => ToolKind::Subtitle(SubtitleTool::Ffmpeg),
            "ffprobe" => ToolKind::Subtitle(SubtitleTool::Ffprobe),
            "vlc" | "mpv" | "mpc-hc" | "mpc-hc64" | "mpc-be" | "mpc-be64" | "mpc-qt"
            | "mpc-qt64" | "kmplayer" | "kmplayer64" | "potplayer" | "potplayermini"
            | "potplayermini64" | "smplayer" | "kodi" | "gom" | "gom64" | "wmplayer" | "iina"
            | "elmedia player" | "movist" | "infuse" | "senplayer" | "celluloid" | "haruna"
            | "dragon" | "parole" | "5kplayer" | "zplayer" | "quicktime player" => ToolKind::Media,
            _ => return None,
        };
        Some(Self { name, kind })
    }

    pub(crate) fn from_path(path: &Path) -> Option<Self> {
        Self::from_name(&path.file_name()?.to_string_lossy())
    }
}

fn normalize_executable_name(value: &str) -> Option<String> {
    if value.is_empty() || value.len() > 256 || value.chars().any(char::is_control) {
        return None;
    }
    let lower = value.to_ascii_lowercase();
    let name = lower.strip_suffix(".exe").unwrap_or(&lower);
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains(['/', '\\', ':'])
        || name.chars().any(char::is_whitespace)
            && !matches!(name, "quicktime player" | "elmedia player")
    {
        return None;
    }
    Some(name.to_owned())
}

pub(crate) fn valid_process_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 96
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

pub(crate) fn player_spec_for_executable(path: &Path) -> Option<&'static PlayerSpec> {
    let name = path.file_name()?.to_string_lossy();
    PLAYER_SPECS.iter().find(|spec| {
        spec.executables.iter().any(|candidate| {
            let matches = candidate.eq_ignore_ascii_case(&name);
            #[cfg(windows)]
            {
                matches && candidate.to_ascii_lowercase().ends_with(".exe")
            }
            #[cfg(not(windows))]
            {
                matches && !candidate.to_ascii_lowercase().ends_with(".exe")
            }
        })
    })
}

pub(crate) fn validate_player_executable(
    value: &str,
) -> Result<(&'static PlayerSpec, PathBuf), String> {
    validate_path_text(value)?;
    let path = std::fs::canonicalize(value).map_err(|_| "Плеер не найден".to_owned())?;
    if !path.is_file() {
        return Err("Указанный путь не является файлом плеера".to_owned());
    }
    let spec = player_spec_for_executable(&path)
        .ok_or_else(|| "Разрешены только известные исполняемые файлы плееров".to_owned())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let executable = std::fs::metadata(&path)
            .map_err(|_| "Не удалось проверить плеер".to_owned())?
            .permissions()
            .mode()
            & 0o111
            != 0;
        if !executable {
            return Err("Файл плеера не является исполняемым".to_owned());
        }
    }
    Ok((spec, path))
}

pub(crate) fn validate_tool_command(value: &str) -> Result<(), String> {
    if value.is_empty() || value.len() > 32_767 || value.chars().any(char::is_control) {
        return Err("Некорректная команда".to_owned());
    }
    if Path::new(value).is_absolute() {
        validate_path_text(value)?;
        let path = std::fs::canonicalize(value).map_err(|_| "Инструмент не найден".to_owned())?;
        if !path.is_file() || AllowedTool::from_path(&path).is_none() {
            return Err("Команда не входит в список разрешённых инструментов".to_owned());
        }
        return Ok(());
    }
    if value.contains(['/', '\\']) || value.contains("://") {
        return Err("Нужно имя инструмента или абсолютный путь".to_owned());
    }
    AllowedTool::from_name(value)
        .map(|_| ())
        .ok_or_else(|| "Команда не входит в список разрешённых инструментов".to_owned())
}

pub(crate) fn resolve_tool(value: &str) -> Result<(PathBuf, AllowedTool), String> {
    validate_tool_command(value)?;
    let path = if Path::new(value).is_absolute() {
        std::fs::canonicalize(value).map_err(|_| "Инструмент не найден".to_owned())?
    } else {
        let resolved = which::which(value).map_err(|_| "Инструмент не найден".to_owned())?;
        std::fs::canonicalize(resolved).map_err(|_| "Инструмент не найден".to_owned())?
    };
    if !path.is_file() {
        return Err("Инструмент не является файлом".to_owned());
    }
    let tool = AllowedTool::from_path(&path)
        .ok_or_else(|| "Исполняемый файл не входит в allowlist".to_owned())?;
    Ok((path, tool))
}

pub(crate) fn validate_http_url(value: &str) -> Result<Url, String> {
    if value.is_empty() || value.len() > MAX_URL_LENGTH {
        return Err("Некорректная длина URL".to_owned());
    }
    if value
        .chars()
        .any(|character| character.is_control() || character.is_whitespace())
    {
        return Err("URL содержит недопустимые символы".to_owned());
    }
    let has_authority = value.split_once("://").is_some_and(|(_, rest)| {
        rest.split(['/', '?', '#'])
            .next()
            .is_some_and(|part| !part.is_empty())
    });
    if !has_authority {
        return Err("HTTP(S)-URL должен содержать адрес сервера".to_owned());
    }
    let url = Url::parse(value).map_err(|_| "Некорректный URL".to_owned())?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("Разрешены только HTTP(S)-адреса без логина и пароля".to_owned());
    }
    Ok(url)
}

pub(crate) fn validate_media_target(value: &str, roots: &[PathBuf]) -> Result<(), String> {
    if value.starts_with("http://") || value.starts_with("https://") {
        validate_http_url(value).map(|_| ())
    } else if Path::new(value).is_absolute() {
        let path = canonical_user_file(value, roots)?;
        if !is_media_file(&path) {
            return Err("Разрешены только медиафайлы и субтитры".to_owned());
        }
        Ok(())
    } else {
        Err("Нужен HTTP(S)-URL или абсолютный путь к медиафайлу".to_owned())
    }
}

fn validate_nonnegative_number(value: &str, maximum: f64) -> Result<(), String> {
    let number = value
        .parse::<f64>()
        .map_err(|_| "Некорректное число".to_owned())?;
    if !number.is_finite() || number < 0.0 || number > maximum {
        return Err("Число вне допустимого диапазона".to_owned());
    }
    Ok(())
}

fn validate_media_option(name: &str, value: Option<&str>, roots: &[PathBuf]) -> Result<(), String> {
    match name {
        "--fullscreen"
        | "--no-fullscreen"
        | "--quiet"
        | "--mute"
        | "--no-mute"
        | "--loop"
        | "--no-loop"
        | "--play-and-exit"
        | "--no-playlist-enqueue"
        | "--no-one-instance"
        | "--one-instance"
        | "--no-video-title-show"
        | "--video-title-show" => {
            if value.is_some() {
                return Err("Этот параметр не принимает значение".to_owned());
            }
            Ok(())
        }
        "--start" | "--start-time" | "--stop" | "--length" => {
            let value = value.ok_or_else(|| "Отсутствует значение параметра".to_owned())?;
            validate_nonnegative_number(value, 604_800.0)
        }
        "--volume" => {
            let value = value.ok_or_else(|| "Отсутствует значение параметра".to_owned())?;
            let volume = value
                .parse::<u32>()
                .map_err(|_| "Некорректная громкость".to_owned())?;
            if volume > 200 {
                return Err("Громкость вне допустимого диапазона".to_owned());
            }
            Ok(())
        }
        "--speed" => {
            let value = value.ok_or_else(|| "Отсутствует значение параметра".to_owned())?;
            let speed = value
                .parse::<f64>()
                .map_err(|_| "Некорректная скорость".to_owned())?;
            if !speed.is_finite() || !(0.1..=4.0).contains(&speed) {
                return Err("Скорость вне допустимого диапазона".to_owned());
            }
            Ok(())
        }
        "--aspect-ratio" => {
            let value = value.ok_or_else(|| "Отсутствует значение параметра".to_owned())?;
            let mut parts = value.split(':');
            let width = parts.next().and_then(|part| part.parse::<u32>().ok());
            let height = parts.next().and_then(|part| part.parse::<u32>().ok());
            if width.unwrap_or(0) == 0 || height.unwrap_or(0) == 0 || parts.next().is_some() {
                return Err("Некорректное соотношение сторон".to_owned());
            }
            Ok(())
        }
        "--sub-file" => {
            let value = value.ok_or_else(|| "Отсутствует путь к субтитрам".to_owned())?;
            validate_media_target(value, roots)
        }
        _ => Err("Параметр плеера не входит в allowlist".to_owned()),
    }
}

#[cfg(windows)]
fn validate_mpc_start_position(value: &str) -> Result<(), String> {
    let components = value.split(':').collect::<Vec<_>>();
    if components.len() != 3
        || components
            .iter()
            .any(|part| part.is_empty() || !part.bytes().all(|ch| ch.is_ascii_digit()))
    {
        return Err("Начальная позиция должна иметь формат hh:mm:ss".to_owned());
    }
    let hours = components[0]
        .parse::<u32>()
        .map_err(|_| "Некорректные часы".to_owned())?;
    let minutes = components[1]
        .parse::<u32>()
        .map_err(|_| "Некорректные минуты".to_owned())?;
    let seconds = components[2]
        .parse::<u32>()
        .map_err(|_| "Некорректные секунды".to_owned())?;
    if minutes >= 60
        || seconds >= 60
        || (hours as u64 * 3600 + minutes as u64 * 60 + seconds as u64) > 604_800
    {
        return Err("Начальная позиция вне допустимого диапазона".to_owned());
    }
    Ok(())
}

fn validate_media_args(
    tool: &AllowedTool,
    args: &[String],
    roots: &[PathBuf],
) -> Result<(), String> {
    let mut index = 0;
    while index < args.len() {
        let argument = &args[index];
        if argument.is_empty() {
            return Err("Пустые аргументы запрещены".to_owned());
        }
        if let Some(rest) = argument.strip_prefix("--") {
            if rest.is_empty() || rest == "-" {
                return Err("Некорректный параметр".to_owned());
            }
            if let Some((name, value)) = rest.split_once('=') {
                if name == "start-time" && tool.name != "vlc" {
                    return Err("--start-time разрешён только для VLC".to_owned());
                }
                validate_media_option(&format!("--{name}"), Some(value), roots)?;
            } else {
                let name = format!("--{rest}");
                if name == "--start-time" && tool.name != "vlc" {
                    return Err("--start-time разрешён только для VLC".to_owned());
                }
                let inline_value = matches!(
                    name.as_str(),
                    "--start"
                        | "--start-time"
                        | "--stop"
                        | "--length"
                        | "--volume"
                        | "--speed"
                        | "--aspect-ratio"
                        | "--sub-file"
                );
                let value = if inline_value {
                    index += 1;
                    args.get(index).map(String::as_str)
                } else {
                    None
                };
                validate_media_option(&name, value, roots)?;
            }
        } else if argument.starts_with('-') {
            return Err("Короткие параметры плеера не входят в allowlist".to_owned());
        } else {
            #[cfg(windows)]
            if argument == "/startpos" {
                if !matches!(
                    tool.name.as_str(),
                    "mpc-hc" | "mpc-hc64" | "mpc-be" | "mpc-be64"
                ) {
                    return Err("/startpos разрешён только для MPC-HC/MPC-BE".to_owned());
                }
                index += 1;
                validate_mpc_start_position(
                    args.get(index)
                        .ok_or_else(|| "Не указана позиция /startpos".to_owned())?,
                )?;
                index += 1;
                continue;
            }
            #[cfg(windows)]
            if matches!(argument.as_str(), "/play" | "/fullscreen" | "/close") {
                index += 1;
                continue;
            }
            validate_media_target(argument, roots)?;
        }
        index += 1;
    }
    Ok(())
}

fn valid_stream_map(value: &str) -> bool {
    let mut parts = value.split(':');
    let first = parts.next();
    let second = parts.next();
    let third = parts.next();
    if parts.next().is_some() {
        return false;
    }
    let valid_index = |value: &str| {
        !value.is_empty()
            && value.len() <= 3
            && value.bytes().all(|byte| byte.is_ascii_digit())
            && value.parse::<u16>().is_ok_and(|number| number <= 255)
    };
    match (first, second, third) {
        (Some("0"), Some(index), None) => valid_index(index),
        (Some("0"), Some("s"), Some(index)) => valid_index(index),
        (Some("s"), Some(index), None) => valid_index(index),
        _ => false,
    }
}

fn validate_protocol_whitelist(value: &str) -> Result<(), String> {
    if value.is_empty() || value.len() > 128 {
        return Err("Некорректный список протоколов".to_owned());
    }
    let protocols = value.split(',').collect::<Vec<_>>();
    if protocols.is_empty()
        || !protocols
            .iter()
            .any(|protocol| matches!(*protocol, "http" | "https"))
        || !protocols
            .iter()
            .all(|protocol| matches!(*protocol, "http" | "https" | "tcp" | "tls"))
    {
        return Err("Разрешены только HTTP(S), TCP и TLS".to_owned());
    }
    Ok(())
}

fn validate_show_entries(value: &str) -> Result<(), String> {
    if value.is_empty()
        || value.len() > 256
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'=' | b',' | b':'))
    {
        return Err("Некорректный список полей".to_owned());
    }
    Ok(())
}

fn subtitle_option(
    tool: SubtitleTool,
    name: &str,
    value: Option<&str>,
    state: &mut SubtitleState,
) -> Result<(), String> {
    let is_flag = match name {
        "-nostdin" | "-hide_banner" | "-vn" | "-an" => true,
        "-show_streams" | "-show_format" | "-count_frames" => tool == SubtitleTool::Ffprobe,
        _ => false,
    };
    if is_flag {
        return if value.is_none() {
            Ok(())
        } else {
            Err("Этот параметр не принимает значение".to_owned())
        };
    }

    let value = value.ok_or_else(|| "Отсутствует значение параметра".to_owned())?;
    match name {
        "-v" | "-loglevel" => {
            if !matches!(value, "quiet" | "error" | "warning") {
                return Err("Недопустимый уровень журнала".to_owned());
            }
        }
        "-protocol_whitelist" => {
            validate_protocol_whitelist(value)?;
            state.protocol_whitelist = true;
        }
        "-rw_timeout" => {
            let timeout = value
                .parse::<u32>()
                .map_err(|_| "Некорректный тайм-аут".to_owned())?;
            if timeout == 0 || timeout > 60_000_000 {
                return Err("Тайм-аут вне допустимого диапазона".to_owned());
            }
        }
        "-ss" | "-t" => validate_nonnegative_number(value, 604_800.0)?,
        "-f" => {
            if !matches!(value, "matroska" | "webm" | "webvtt" | "json" | "null") {
                return Err("Недопустимый формат".to_owned());
            }
        }
        "-i" => {
            validate_http_url(value)?;
            state.inputs += 1;
        }
        "-map" => {
            if !valid_stream_map(value) {
                return Err("Недопустимая дорожка".to_owned());
            }
        }
        "-c:s" => {
            if !matches!(value, "webvtt" | "srt" | "ass") {
                return Err("Недопустимый кодек субтитров".to_owned());
            }
        }
        "-of" => {
            if !matches!(value, "json" | "default") {
                return Err("Недопустимый формат вывода".to_owned());
            }
        }
        "-select_streams" => {
            if !matches!(value, "s" | "s:0" | "v:0" | "a:0") {
                return Err("Недопустимый выбор дорожки".to_owned());
            }
        }
        "-show_entries" => validate_show_entries(value)?,
        "-flush_packets" => {
            if !matches!(value, "0" | "1") {
                return Err("Недопустимое значение".to_owned());
            }
        }
        _ => return Err("Параметр ffmpeg/ffprobe не входит в allowlist".to_owned()),
    }
    Ok(())
}

#[derive(Default)]
struct SubtitleState {
    protocol_whitelist: bool,
    inputs: usize,
    outputs: usize,
}

fn validate_subtitle_args(tool: SubtitleTool, args: &[String]) -> Result<(), String> {
    let mut state = SubtitleState::default();
    let mut index = 0;
    while index < args.len() {
        let argument = &args[index];
        if argument == "pipe:1" {
            state.outputs += 1;
            if state.outputs > 1 {
                return Err("Разрешён только вывод pipe:1".to_owned());
            }
        } else if argument.starts_with('-') {
            let (name, inline) = argument
                .split_once('=')
                .map_or((argument.as_str(), None), |(name, value)| {
                    (name, Some(value))
                });
            let takes_value = matches!(
                name,
                "-v" | "-loglevel"
                    | "-protocol_whitelist"
                    | "-rw_timeout"
                    | "-ss"
                    | "-t"
                    | "-f"
                    | "-i"
                    | "-map"
                    | "-c:s"
                    | "-of"
                    | "-select_streams"
                    | "-show_entries"
                    | "-flush_packets"
            );
            let value = if let Some(value) = inline {
                Some(value)
            } else if takes_value {
                index += 1;
                args.get(index).map(String::as_str)
            } else {
                None
            };
            subtitle_option(tool, name, value, &mut state)?;
        } else {
            return Err(
                "ffmpeg/ffprobe принимают только проверенные параметры и pipe:1".to_owned(),
            );
        }
        index += 1;
    }
    if !state.protocol_whitelist || state.inputs != 1 {
        return Err("Нужен один HTTP(S)-вход и безопасный protocol_whitelist".to_owned());
    }
    if tool == SubtitleTool::Ffmpeg && state.outputs != 1 {
        return Err("Вывод ffmpeg разрешён только в pipe:1".to_owned());
    }
    if tool == SubtitleTool::Ffprobe && state.outputs != 0 {
        return Err("ffprobe не принимает файл вывода".to_owned());
    }
    Ok(())
}

pub(crate) fn validate_tool_args(
    tool: &AllowedTool,
    args: &[String],
    roots: &[PathBuf],
) -> Result<(), String> {
    if args.len() > MAX_ARGS {
        return Err("Слишком много аргументов".to_owned());
    }
    let total = args
        .iter()
        .try_fold(0usize, |total, argument| total.checked_add(argument.len()));
    if total.map_or(true, |length| length > MAX_TOTAL_ARGS_LENGTH) {
        return Err("Слишком большой объём аргументов".to_owned());
    }
    for argument in args {
        if argument.is_empty()
            || argument.len() > MAX_ARG_LENGTH
            || argument.chars().any(|character| character.is_control())
        {
            return Err("Некорректный аргумент".to_owned());
        }
    }
    match tool.kind {
        ToolKind::Media => validate_media_args(tool, args, roots),
        ToolKind::Subtitle(tool) => validate_subtitle_args(tool, args),
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SpawnOptions {
    #[serde(default)]
    pub(crate) shell: Option<bool>,
    #[serde(default)]
    pub(crate) detached: Option<bool>,
    #[serde(default)]
    pub(crate) cwd: Option<String>,
    #[serde(default)]
    pub(crate) windows_hide: Option<bool>,
    #[serde(default)]
    pub(crate) stdio: Option<Vec<String>>,
    #[serde(default)]
    pub(crate) env: BTreeMap<String, String>,
}

impl Default for SpawnOptions {
    fn default() -> Self {
        Self {
            shell: None,
            detached: None,
            cwd: None,
            windows_hide: None,
            stdio: None,
            env: BTreeMap::new(),
        }
    }
}

pub(crate) fn validate_spawn_options(
    options: &SpawnOptions,
    roots: &[PathBuf],
) -> Result<Option<PathBuf>, String> {
    if options.shell == Some(true) || options.detached == Some(true) {
        return Err("shell и detached запрещены".to_owned());
    }
    if let Some(stdio) = &options.stdio {
        if stdio.len() != 3
            || !matches!(stdio[0].as_str(), "ignore" | "pipe")
            || !matches!(stdio[1].as_str(), "pipe")
            || !matches!(stdio[2].as_str(), "pipe")
        {
            return Err("stdout и stderr должны использовать pipe".to_owned());
        }
    }
    let cwd = options
        .cwd
        .as_deref()
        .map(|path| canonical_user_directory(path, roots))
        .transpose()?;
    for (name, value) in &options.env {
        let allowed = matches!(
            name.to_ascii_uppercase().as_str(),
            "HTTP_PROXY" | "HTTPS_PROXY" | "NO_PROXY" | "LANG" | "LC_ALL" | "LC_CTYPE"
        );
        if !allowed || value.len() > 4096 || value.chars().any(char::is_control) {
            return Err("Переопределение этой переменной среды запрещено".to_owned());
        }
        if matches!(
            name.to_ascii_uppercase().as_str(),
            "HTTP_PROXY" | "HTTPS_PROXY"
        ) {
            validate_http_url(value)?;
        }
    }
    Ok(cwd)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExternalTarget {
    Http(Url),
    Link(Url),
    Content(String),
    Local(PathBuf),
}

impl ExternalTarget {
    pub(crate) fn normalized(&self) -> String {
        match self {
            Self::Http(url) | Self::Link(url) => url.to_string(),
            Self::Content(uri) => uri.clone(),
            Self::Local(path) => display_path(path),
        }
    }

    pub(crate) fn is_content(&self) -> bool {
        matches!(self, Self::Content(_))
    }
}

pub(crate) fn parse_external_target(
    value: &str,
    android: bool,
    roots: &[PathBuf],
) -> Result<ExternalTarget, String> {
    let value = value.trim();
    if value.len() > MAX_URL_LENGTH && !Path::new(value).is_absolute() {
        return Err("Слишком длинный URL".to_owned());
    }
    if Path::new(value).is_absolute() {
        if android {
            return Err("На Android передайте content:// URI, выбранный пользователем".to_owned());
        }
        let path = canonical_user_file(value, roots)?;
        if !is_media_file(&path) {
            return Err("Разрешены только медиафайлы и субтитры".to_owned());
        }
        return Ok(ExternalTarget::Local(path));
    }
    if value
        .chars()
        .any(|character| character.is_control() || character.is_whitespace())
    {
        return Err("URL содержит недопустимые символы".to_owned());
    }
    if value.starts_with("content://") {
        if !android {
            return Err("content:// поддерживается только на Android".to_owned());
        }
        let uri = Url::parse(value).map_err(|_| "Некорректный content URI".to_owned())?;
        if uri.scheme() != "content"
            || uri.host_str().is_none()
            || !uri.username().is_empty()
            || uri.password().is_some()
            || uri.port().is_some()
            || uri.path().is_empty()
            || uri.path() == "/"
            || uri.fragment().is_some()
        {
            return Err("Некорректный content URI".to_owned());
        }
        return Ok(ExternalTarget::Content(value.to_owned()));
    }
    let url = Url::parse(value).map_err(|_| "Нужен URL или абсолютный путь".to_owned())?;
    match url.scheme() {
        "http" | "https" => validate_http_url(value).map(ExternalTarget::Http),
        "mailto" => {
            if url.path().is_empty() || url.host_str().is_some() {
                return Err("Некорректный mailto URL".to_owned());
            }
            Ok(ExternalTarget::Link(url))
        }
        "tel" | "sms" => {
            if url.path().is_empty()
                || !url
                    .path()
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || matches!(byte, b'+' | b'-' | b',' | b';'))
            {
                return Err("Некорректный телефонный URL".to_owned());
            }
            Ok(ExternalTarget::Link(url))
        }
        "magnet" => {
            let valid = url.query_pairs().any(|(key, value)| {
                key == "xt"
                    && (value.starts_with("urn:btih:") || value.starts_with("urn:sha1:"))
                    && value.len() > 9
            });
            if !valid {
                return Err("Некорректный magnet URL".to_owned());
            }
            Ok(ExternalTarget::Link(url))
        }
        _ => Err("Эта схема URL запрещена".to_owned()),
    }
}

pub(crate) fn validate_mime_type(value: &str) -> Result<(), String> {
    if value.len() > 127 || !value.is_ascii() {
        return Err("Некорректный MIME-тип".to_owned());
    }
    let allowed = matches!(
        value,
        "video/*"
            | "video/mp4"
            | "video/x-matroska"
            | "video/webm"
            | "video/mpeg"
            | "video/quicktime"
            | "video/3gpp"
            | "audio/*"
            | "audio/mpeg"
            | "audio/mp4"
            | "audio/ogg"
            | "audio/wav"
            | "audio/flac"
            | "application/x-subrip"
            | "text/vtt"
            | "text/plain"
            | "application/octet-stream"
    );
    if !allowed {
        return Err("Этот MIME-тип запрещён".to_owned());
    }
    Ok(())
}

pub(crate) fn infer_mime_type(path: &Path) -> &'static str {
    let extension = path
        .extension()
        .map(|value| value.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "m4v" | "mp4" | "mov" => "video/mp4",
        "mpeg" | "mpg" => "video/mpeg",
        "srt" => "application/x-subrip",
        "vtt" => "text/vtt",
        "mp3" => "audio/mpeg",
        "m4a" | "aac" => "audio/mp4",
        "ogg" | "opus" => "audio/ogg",
        "wav" => "audio/wav",
        "flac" => "audio/flac",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEGACY_SUBTITLE_ARGS: &[&str] = &[
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "error",
        "-protocol_whitelist",
        "http,https,tcp,tls",
        "-rw_timeout",
        "15000000",
        "-ss",
        "12.5",
        "-f",
        "matroska",
        "-i",
        "https://media.example/video.mkv",
        "-t",
        "90",
        "-map",
        "0:2",
        "-vn",
        "-an",
        "-c:s",
        "webvtt",
        "-flush_packets",
        "1",
        "-f",
        "webvtt",
        "pipe:1",
    ];

    #[test]
    fn process_ids_cannot_inject_event_names() {
        for value in ["abc123", "sub-title_1", "a", &"x".repeat(96)] {
            assert!(valid_process_id(value));
        }
        for value in ["", "a/b", "a b", "a\0b", "событие", &"x".repeat(97)] {
            assert!(!valid_process_id(value));
        }
    }

    #[test]
    fn only_known_media_and_subtitle_tools_are_allowed() {
        for value in [
            "vlc",
            "mpv",
            "mpc-hc64.exe",
            "ffmpeg",
            "ffprobe.exe",
            "iina",
        ] {
            assert!(AllowedTool::from_name(value).is_some(), "rejected {value}");
        }
        for value in [
            "cmd",
            "cmd.exe",
            "powershell",
            "pwsh",
            "sh",
            "bash",
            "node",
            "python",
            "torrserver",
            "vlc.bat",
        ] {
            assert!(AllowedTool::from_name(value).is_none(), "accepted {value}");
        }
        assert!(validate_tool_command("C:\\Tools\\vlc.exe --help").is_err());
    }

    #[test]
    fn legacy_subtitle_argument_list_is_accepted() {
        let args = LEGACY_SUBTITLE_ARGS
            .iter()
            .map(|value| (*value).to_owned())
            .collect::<Vec<_>>();
        assert!(validate_tool_args(&AllowedTool::from_name("ffmpeg").unwrap(), &args, &[]).is_ok());
    }

    #[test]
    fn subtitle_tools_cannot_read_local_files_or_write_arbitrary_outputs() {
        let cases = [
            vec![
                "-protocol_whitelist",
                "file,http",
                "-i",
                "https://example.com/a",
                "pipe:1",
            ],
            vec![
                "-protocol_whitelist",
                "http",
                "-i",
                "file:///etc/passwd",
                "pipe:1",
            ],
            vec![
                "-protocol_whitelist",
                "http",
                "-i",
                "https://example.com/a",
                "C:\\out.srt",
            ],
            vec![
                "-protocol_whitelist",
                "http",
                "-i",
                "https://example.com/a",
                "-y",
                "pipe:1",
            ],
            vec![
                "-protocol_whitelist",
                "http",
                "-i",
                "https://example.com/a",
                "-filter_complex",
                "script",
                "pipe:1",
            ],
        ];
        for case in cases {
            let args = case.into_iter().map(str::to_owned).collect::<Vec<_>>();
            assert!(
                validate_tool_args(&AllowedTool::from_name("ffmpeg").unwrap(), &args, &[]).is_err()
            );
        }
    }

    #[test]
    fn media_player_arguments_reject_scripts_and_unknown_options() {
        let tool = AllowedTool::from_name("mpv").unwrap();
        for argument in [
            "--script=evil.lua",
            "--config=evil.conf",
            "--plugin-path=x",
            "--input-ipc-server=x",
            "-bad",
        ] {
            assert!(validate_tool_args(&tool, &[argument.to_owned()], &[]).is_err());
        }
        assert!(validate_tool_args(
            &tool,
            &[
                "--fullscreen".to_owned(),
                "--volume".to_owned(),
                "50".to_owned(),
                "https://example.com/a".to_owned()
            ],
            &[]
        )
        .is_ok());
    }

    #[test]
    fn vlc_seek_argument_is_allowed_only_with_valid_seconds() {
        let vlc = AllowedTool::from_name("vlc").unwrap();
        let mpv = AllowedTool::from_name("mpv").unwrap();
        let media = "https://example.com/media.mkv".to_owned();
        for start in ["--start-time=42.5", "--start-time=604800"] {
            assert!(validate_tool_args(&vlc, &[media.clone(), start.into()], &[]).is_ok());
            assert!(validate_tool_args(&mpv, &[media.clone(), start.into()], &[]).is_err());
        }
        for bad in [
            "--start-time=-1",
            "--start-time=NaN",
            "--start-time=604801",
            "--start-time=;cmd",
        ] {
            assert!(validate_tool_args(&vlc, &[media.clone(), bad.into()], &[]).is_err());
        }
    }

    #[cfg(windows)]
    #[test]
    fn mpc_start_position_accepts_hms_and_rejects_malformed_or_non_mpc_flags() {
        let media = "https://example.com/media.mkv".to_owned();
        for name in ["mpc-hc64", "mpc-be"] {
            let mpc = AllowedTool::from_name(name).unwrap();
            assert!(validate_tool_args(
                &mpc,
                &[media.clone(), "/startpos".into(), "01:02:03".into()],
                &[]
            )
            .is_ok());
            for bad in ["01:02:60", "1:2", "999:59:59", "-1:00:00"] {
                assert!(validate_tool_args(
                    &mpc,
                    &[media.clone(), "/startpos".into(), bad.into()],
                    &[]
                )
                .is_err());
            }
        }
        let vlc = AllowedTool::from_name("vlc").unwrap();
        assert!(validate_tool_args(
            &vlc,
            &[media.clone(), "/startpos".into(), "00:00:42".into()],
            &[]
        )
        .is_err());
    }

    #[test]
    fn spawn_options_do_not_accept_node_shell_features() {
        let roots = Vec::new();
        let shell: SpawnOptions =
            serde_json::from_value(serde_json::json!({"shell": true})).unwrap();
        assert!(validate_spawn_options(&shell, &roots).is_err());
        let detached: SpawnOptions =
            serde_json::from_value(serde_json::json!({"detached": true})).unwrap();
        assert!(validate_spawn_options(&detached, &roots).is_err());
        let environment: SpawnOptions =
            serde_json::from_value(serde_json::json!({"env": {"PATH": "C:\\evil"}})).unwrap();
        assert!(validate_spawn_options(&environment, &roots).is_err());
        let safe: SpawnOptions = serde_json::from_value(serde_json::json!({
            "shell": false,
            "windowsHide": true,
            "stdio": ["ignore", "pipe", "pipe"],
            "env": {"HTTPS_PROXY": "http://127.0.0.1:8080"}
        }))
        .unwrap();
        assert!(validate_spawn_options(&safe, &roots).is_ok());
    }

    #[test]
    fn http_urls_require_host_and_reject_credentials_and_controls() {
        assert!(validate_http_url("https://example.com/media?a=1&b=2").is_ok());
        for value in [
            "https:///missing",
            "file:///tmp/a",
            "javascript:alert(1)",
            "https://user:pass@example.com",
            "https://example.com/\nfoo",
        ] {
            assert!(validate_http_url(value).is_err(), "accepted {value:?}");
        }
    }

    #[test]
    fn external_protocols_are_allowlisted_and_content_is_android_only() {
        let roots = Vec::new();
        for value in [
            "https://example.com",
            "mailto:user@example.com",
            "tel:+1234",
            "magnet:?xt=urn:btih:abcdef",
        ] {
            assert!(
                parse_external_target(value, false, &roots).is_ok(),
                "rejected {value}"
            );
        }
        for value in [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "data:text/html,x",
            "ms-msdt:",
            "custom:run",
        ] {
            assert!(
                parse_external_target(value, false, &roots).is_err(),
                "accepted {value}"
            );
        }
        assert!(
            parse_external_target("content://media/external/video/media/1", false, &roots).is_err()
        );
        assert!(
            parse_external_target("content://media/external/video/media/1", true, &roots).is_ok()
        );
        assert!(parse_external_target("content:///missing-authority", true, &roots).is_err());
    }

    #[test]
    fn external_local_files_must_be_media_inside_user_roots() {
        let temp = tempfile::tempdir().unwrap();
        let roots = vec![temp.path().canonicalize().unwrap()];
        let media = temp.path().join("my movie.mkv");
        std::fs::write(&media, b"not read by validation").unwrap();
        let text = temp.path().join("secret.txt");
        std::fs::write(&text, b"secret").unwrap();
        assert!(matches!(
            parse_external_target(media.to_str().unwrap(), false, &roots),
            Ok(ExternalTarget::Local(_))
        ));
        assert!(parse_external_target(text.to_str().unwrap(), false, &roots).is_err());
        assert!(parse_external_target(media.to_str().unwrap(), true, &roots).is_err());
    }

    #[test]
    fn player_id_validation_rejects_paths_and_case_variants() {
        assert_eq!(PlayerId::parse("mpv"), Some(PlayerId::Mpv));
        assert_eq!(PlayerId::parse("mpc-hc"), None);
        assert_eq!(PlayerId::parse("../vlc"), None);
    }
}
