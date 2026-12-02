//! Native Android playback bridge.
//!
//! JNI work is performed on Tauri's blocking pool. Kotlin serializes player
//! snapshots as JSON; no Android objects cross a thread boundary. A small
//! ContentProvider initializes the Kotlin lifecycle observer, which supplies
//! the JavaVM and application context through JNI once Rust has been loaded.

use serde_json::{json, Value};
use std::sync::OnceLock;
use tauri::{AppHandle, Emitter};

const PLAYER_CLASS: &str = "org/lampa/player/NativePlayer";
const EVENT_NAME: &str = "native-player-event";
const MAX_JSON_BYTES: usize = 256 * 1024;
const MAX_URL_BYTES: usize = 16_384;
const MAX_SUBTITLES: usize = 32;
const ALLOWED_URL_SCHEMES: &[&str] = &[
    "http",
    "https",
    "rtsp",
    "rtsps",
    "file",
    "content",
    "android.resource",
];

static APP_HANDLE: OnceLock<AppHandle> = OnceLock::new();

#[cfg(target_os = "android")]
struct AndroidBridge {
    vm: jni::JavaVM,
    context: jni::objects::GlobalRef,
    class: jni::objects::GlobalRef,
}

#[cfg(target_os = "android")]
static ANDROID_BRIDGE: OnceLock<AndroidBridge> = OnceLock::new();
#[cfg(target_os = "android")]
static ANDROID_BRIDGE_INIT: std::sync::Mutex<()> = std::sync::Mutex::new(());

const CONTROL_OPS: &[&str] = &[
    "pause",
    "resume",
    "play",
    "stop",
    "seek",
    "volume",
    "fullscreen",
    "select_audio",
    "audio",
    "select_text",
    "select_subtitle",
    "subtitle",
    "disable_subtitles",
    "enable_subtitles",
    "set_subtitles",
    "select_external_subtitle",
    "lifecycle",
    "release",
    "destroy",
    "set_speed",
];

fn android_unavailable() -> String {
    "Native Android player is only available on Android".to_string()
}

fn validate_json_size(value: &Value) -> Result<(), String> {
    let bytes =
        serde_json::to_vec(value).map_err(|error| format!("Invalid player JSON: {error}"))?;
    if bytes.len() > MAX_JSON_BYTES {
        return Err(format!(
            "Player JSON exceeds the {MAX_JSON_BYTES}-byte bridge limit"
        ));
    }
    Ok(())
}

fn optional_number(
    object: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<f64>, String> {
    let Some(value) = object.get(key).filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let number = value
        .as_f64()
        .ok_or_else(|| format!("Player field '{key}' must be a number"))?;
    if !number.is_finite() {
        return Err(format!("Player field '{key}' must be a finite number"));
    }
    Ok(Some(number))
}

fn non_negative_number(object: &serde_json::Map<String, Value>, key: &str) -> Result<(), String> {
    if let Some(number) = optional_number(object, key)? {
        if number < 0.0 || number >= i64::MAX as f64 {
            return Err(format!(
                "Player field '{key}' must be a finite non-negative number"
            ));
        }
    }
    Ok(())
}

fn seconds_to_ms(seconds: f64, label: &str) -> Result<i64, String> {
    let milliseconds = seconds * 1_000.0;
    if !milliseconds.is_finite() || milliseconds >= i64::MAX as f64 {
        return Err(format!("Player field '{label}' is too large"));
    }
    Ok(milliseconds.round() as i64)
}

fn offset_to_ms(milliseconds: f64, label: &str) -> Result<i64, String> {
    if !milliseconds.is_finite()
        || milliseconds < i64::MIN as f64
        || milliseconds >= i64::MAX as f64
    {
        return Err(format!(
            "Player field '{label}' is outside the supported range"
        ));
    }
    Ok(milliseconds.round() as i64)
}

fn validate_url(value: &str, label: &str) -> Result<(), String> {
    if value.is_empty() || value.len() > MAX_URL_BYTES || value.chars().any(char::is_control) {
        return Err(format!(
            "{label} is empty, too long, or contains control characters"
        ));
    }
    let scheme = value
        .split_once(':')
        .map(|(scheme, _)| scheme.to_ascii_lowercase())
        .ok_or_else(|| format!("{label} must include a URL scheme"))?;
    if !ALLOWED_URL_SCHEMES.contains(&scheme.as_str()) {
        return Err(format!(
            "{label} must use http, https, rtsp, rtsps, file, content or android.resource"
        ));
    }
    Ok(())
}

fn validate_thumbnail(value: &str) -> Result<(), String> {
    if value.is_empty() || value.len() > MAX_URL_BYTES || value.chars().any(char::is_control) {
        return Err(
            "Player field 'thumbnail' is empty, too long, or contains control characters"
                .to_string(),
        );
    }
    let url = url::Url::parse(value)
        .map_err(|_| "Player field 'thumbnail' must be a valid absolute HTTP(S) URL".to_string())?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().map_or(true, str::is_empty)
        || !url.username().is_empty()
        || url
            .password()
            .map_or(false, |password| !password.is_empty())
    {
        return Err(
            "Player field 'thumbnail' must be an absolute HTTP(S) URL without userinfo".to_string(),
        );
    }
    Ok(())
}

fn validate_play_config(config: &Value) -> Result<(), String> {
    validate_json_size(config)?;
    let object = config
        .as_object()
        .ok_or_else(|| "Player configuration must be a JSON object".to_string())?;

    let source = object
        .get("url")
        .or_else(|| object.get("uri"))
        .and_then(Value::as_str)
        .ok_or_else(|| {
            "Player configuration requires a non-empty string 'url' or 'uri'".to_string()
        })?;
    validate_url(source, "Player URL")?;

    if let Some(thumbnail) = object.get("thumbnail").filter(|value| !value.is_null()) {
        let thumbnail = thumbnail
            .as_str()
            .ok_or_else(|| "Player field 'thumbnail' must be a string".to_string())?;
        validate_thumbnail(thumbnail)?;
    }

    if let Some(headers) = object.get("headers").filter(|value| !value.is_null()) {
        let headers = headers
            .as_object()
            .ok_or_else(|| "Player field 'headers' must be an object of strings".to_string())?;
        if headers.len() > 64 {
            return Err("Player configuration contains too many HTTP headers".to_string());
        }
        for (name, value) in headers {
            if name.is_empty()
                || name.len() > 256
                || !name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
                || !value.is_string()
            {
                return Err(format!("Invalid HTTP header '{name}'"));
            }
            let value = value.as_str().expect("checked above");
            if value.len() > MAX_URL_BYTES || value.chars().any(char::is_control) {
                return Err(format!("HTTP header '{name}' has an invalid value"));
            }
        }
    }

    for key in [
        "startTime",
        "startTimeMs",
        "rangeStart",
        "rangeEnd",
        "subtitleScale",
    ] {
        non_negative_number(object, key)?;
    }
    optional_number(object, "subtitleOffset")?;
    optional_number(object, "subtitleOffsetMs")?;
    if let Some(range_start) = object.get("rangeStart").and_then(Value::as_u64) {
        if let Some(range_end) = object.get("rangeEnd").and_then(Value::as_u64) {
            if range_end < range_start {
                return Err(
                    "Player field 'rangeEnd' must not be smaller than 'rangeStart'".to_string(),
                );
            }
        }
    }
    if let Some(volume) = object.get("volume").filter(|value| !value.is_null()) {
        let volume = volume
            .as_f64()
            .ok_or_else(|| "Player field 'volume' must be a number".to_string())?;
        if !volume.is_finite() || !(0.0..=1.0).contains(&volume) {
            return Err("Player field 'volume' must be between 0 and 1".to_string());
        }
    }
    if object.contains_key("autoplay") && !object["autoplay"].is_boolean() {
        return Err("Player field 'autoplay' must be a boolean".to_string());
    }
    if object.contains_key("subtitlesEnabled") && !object["subtitlesEnabled"].is_boolean() {
        return Err("Player field 'subtitlesEnabled' must be a boolean".to_string());
    }
    if let Some(subtitle) = object
        .get("subtitleUrl")
        .or_else(|| object.get("subtitleUri"))
    {
        let subtitle = subtitle
            .as_str()
            .ok_or_else(|| "Subtitle URL must be a string".to_string())?;
        validate_url(subtitle, "Subtitle URL")?;
    }
    if let Some(subtitles) = object.get("subtitles").filter(|value| !value.is_null()) {
        let subtitles = subtitles
            .as_array()
            .ok_or_else(|| "Player field 'subtitles' must be an array".to_string())?;
        if subtitles.len() > MAX_SUBTITLES {
            return Err(format!(
                "Player configuration contains more than {MAX_SUBTITLES} subtitles"
            ));
        }
    }
    Ok(())
}

fn normalize_subtitle(
    value: &Value,
    index: usize,
    inherited_offset_ms: Option<i64>,
) -> Result<Value, String> {
    let object = if value.is_string() {
        let mut object = serde_json::Map::new();
        object.insert("url".to_string(), value.clone());
        object
    } else {
        value
            .as_object()
            .ok_or_else(|| format!("subtitles[{index}] must be a URL string or an object"))?
            .clone()
    };
    let source = object
        .get("url")
        .or_else(|| object.get("uri"))
        .and_then(Value::as_str)
        .ok_or_else(|| format!("subtitles[{index}] requires a non-empty string 'url'"))?;
    validate_url(source, &format!("subtitles[{index}].url"))?;

    let label = ["label", "title", "name"]
        .iter()
        .find_map(|key| {
            object
                .get(*key)
                .and_then(Value::as_str)
                .filter(|name| !name.trim().is_empty())
        })
        .map(str::to_string);
    let language = ["language", "lang"]
        .iter()
        .find_map(|key| object.get(*key).and_then(Value::as_str))
        .map(str::to_string);
    let mime_type = ["mimeType", "subtitleMimeType"]
        .iter()
        .find_map(|key| object.get(*key).and_then(Value::as_str))
        .map(str::to_string);
    let default = match object.get("default").filter(|value| !value.is_null()) {
        Some(Value::Bool(value)) => *value,
        Some(_) => return Err(format!("subtitles[{index}].default must be a boolean")),
        None => false,
    };
    let offset_ms = match optional_number(&object, "offsetMs")? {
        Some(value) => Some(offset_to_ms(
            value,
            &format!("subtitles[{index}].offsetMs"),
        )?),
        None => inherited_offset_ms,
    };
    let id = match object.get("id").and_then(Value::as_str) {
        Some(value)
            if !value.is_empty() && value.len() <= 256 && !value.chars().any(char::is_control) =>
        {
            value.to_string()
        }
        Some(_) => return Err(format!("subtitles[{index}].id is invalid")),
        None => format!("external:{index}"),
    };

    let mut result = serde_json::Map::new();
    result.insert("url".to_string(), Value::String(source.to_string()));
    result.insert("id".to_string(), Value::String(id));
    result.insert("externalIndex".to_string(), json!(index));
    result.insert("default".to_string(), Value::Bool(default));
    if let Some(label) = label.filter(|value| !value.is_empty() && value.len() <= 512) {
        result.insert("label".to_string(), Value::String(label));
    }
    if let Some(language) = language.filter(|value| !value.is_empty() && value.len() <= 64) {
        result.insert("language".to_string(), Value::String(language));
    }
    if let Some(mime_type) = mime_type.filter(|value| !value.is_empty() && value.len() <= 128) {
        result.insert("mimeType".to_string(), Value::String(mime_type));
    }
    if let Some(offset_ms) = offset_ms {
        result.insert("offsetMs".to_string(), json!(offset_ms));
    }
    Ok(Value::Object(result))
}

fn normalize_subtitles(
    values: &[Value],
    inherited_offset_ms: Option<i64>,
) -> Result<Vec<Value>, String> {
    if values.len() > MAX_SUBTITLES {
        return Err(format!(
            "Player configuration contains more than {MAX_SUBTITLES} subtitles"
        ));
    }
    let mut subtitles: Vec<Value> = values
        .iter()
        .enumerate()
        .map(|(index, value)| normalize_subtitle(value, index, inherited_offset_ms))
        .collect::<Result<_, _>>()?;
    if !subtitles
        .iter()
        .any(|value| value["default"] == Value::Bool(true))
    {
        if let Some(first) = subtitles.first_mut().and_then(Value::as_object_mut) {
            first.insert("default".to_string(), Value::Bool(true));
        }
    }
    Ok(subtitles)
}

fn subtitle_offset_ms(object: &serde_json::Map<String, Value>) -> Result<Option<i64>, String> {
    if let Some(value) = optional_number(object, "subtitleOffsetMs")? {
        return offset_to_ms(value, "subtitleOffsetMs").map(Some);
    }
    optional_number(object, "subtitleOffset")?
        .map(|value| offset_to_ms(value * 1_000.0, "subtitleOffset"))
        .transpose()
}

fn normalize_play_config(mut config: Value) -> Result<Value, String> {
    validate_play_config(&config)?;
    let object = config.as_object_mut().expect("validated above");
    let start_time_ms = match optional_number(object, "startTimeMs")? {
        Some(value) => value as i64,
        None => optional_number(object, "startTime")?
            .map(|value| seconds_to_ms(value, "startTime"))
            .transpose()?
            .unwrap_or(0),
    };
    let offset_ms = subtitle_offset_ms(object)?;
    let subtitles = if let Some(values) = object.get("subtitles").filter(|value| !value.is_null()) {
        values.as_array().expect("validated above").clone()
    } else if let Some(source) = object
        .get("subtitleUrl")
        .or_else(|| object.get("subtitleUri"))
        .cloned()
    {
        let mut legacy = object.clone();
        legacy.insert("url".to_string(), source);
        if !legacy.contains_key("label") {
            if let Some(label) = legacy.get("subtitleLabel").cloned() {
                legacy.insert("label".to_string(), label);
            }
        }
        if !legacy.contains_key("language") {
            if let Some(language) = legacy.get("subtitleLanguage").cloned() {
                legacy.insert("language".to_string(), language);
            }
        }
        if !legacy.contains_key("mimeType") {
            if let Some(mime_type) = legacy.get("subtitleMimeType").cloned() {
                legacy.insert("mimeType".to_string(), mime_type);
            }
        }
        vec![Value::Object(legacy)]
    } else {
        Vec::new()
    };
    let subtitles = normalize_subtitles(&subtitles, offset_ms)?;
    object.insert("startTimeMs".to_string(), json!(start_time_ms));
    object.insert("subtitles".to_string(), Value::Array(subtitles));
    object
        .entry("subtitlesEnabled")
        .or_insert_with(|| Value::Bool(true));
    for key in [
        "startTime",
        "subtitleUrl",
        "subtitleUri",
        "subtitleLanguage",
        "subtitleLabel",
        "subtitleMimeType",
        "subtitleOffset",
        "subtitleOffsetMs",
    ] {
        object.remove(key);
    }
    Ok(config)
}

fn validate_control_command(command: &Value) -> Result<(), String> {
    validate_json_size(command)?;
    let object = command
        .as_object()
        .ok_or_else(|| "Player command must be a JSON object".to_string())?;
    let operation = object
        .get("op")
        .and_then(Value::as_str)
        .ok_or_else(|| "Player command requires a string 'op'".to_string())?;
    if !CONTROL_OPS.contains(&operation) {
        return Err(format!("Unsupported native player operation '{operation}'"));
    }
    if let Some(session_id) = object.get("sessionId") {
        if !session_id.as_str().is_some_and(|id| !id.trim().is_empty()) {
            return Err("Player command field 'sessionId' must be a non-empty string".to_string());
        }
    }
    match operation {
        "play" => {
            let config = object
                .get("config")
                .ok_or_else(|| "Play operation requires a 'config' object".to_string())?;
            validate_play_config(config)?;
        }
        "seek" => {
            if !["positionMs", "position", "time"]
                .iter()
                .any(|key| object.get(*key).is_some_and(|value| !value.is_null()))
            {
                return Err("Seek command requires 'positionMs'".to_string());
            }
            for key in ["positionMs", "position", "time"] {
                if object.contains_key(key) {
                    non_negative_number(object, key)?;
                }
            }
        }
        "volume" => {
            let volume = object
                .get("volume")
                .and_then(Value::as_f64)
                .ok_or_else(|| "Volume command requires a numeric 'volume'".to_string())?;
            if !volume.is_finite() || !(0.0..=1.0).contains(&volume) {
                return Err("Player volume must be between 0 and 1".to_string());
            }
        }
        "fullscreen" => {
            if let Some(enabled) = object.get("enabled") {
                if !enabled.is_boolean() {
                    return Err("Fullscreen command field 'enabled' must be a boolean".to_string());
                }
            }
        }
        "set_speed" => {
            let speed = object
                .get("speed")
                .and_then(Value::as_f64)
                .ok_or_else(|| "Speed command requires a numeric 'speed'".to_string())?;
            if !speed.is_finite() || !(0.25..=4.0).contains(&speed) {
                return Err("Playback speed must be between 0.25 and 4".to_string());
            }
        }
        "select_audio" | "audio" | "select_text" | "select_subtitle" | "subtitle" => {
            let has_indexes =
                object.get("groupIndex").is_some() || object.get("trackIndex").is_some();
            if has_indexes {
                for key in ["groupIndex", "trackIndex"] {
                    let index = object
                        .get(key)
                        .ok_or_else(|| {
                            "Track selection requires 'groupIndex' and 'trackIndex'".to_string()
                        })?
                        .as_u64()
                        .ok_or_else(|| {
                            format!("Track field '{key}' must be a non-negative integer")
                        })?;
                    if index > u16::MAX as u64 {
                        return Err(format!("Track field '{key}' is too large"));
                    }
                }
            } else if !object
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| !id.trim().is_empty())
            {
                return Err("Track selection requires 'groupIndex' and 'trackIndex'".to_owned());
            }
        }
        "select_external_subtitle" => {
            let index = object.get("index").and_then(Value::as_u64).ok_or_else(|| {
                "External subtitle selection requires an integer 'index'".to_string()
            })?;
            if index >= MAX_SUBTITLES as u64 {
                return Err("External subtitle index is out of range".to_string());
            }
        }
        "set_subtitles" => {
            let subtitles = object
                .get("subtitles")
                .and_then(Value::as_array)
                .ok_or_else(|| "Set-subtitles command requires a 'subtitles' array".to_string())?;
            if subtitles.len() > MAX_SUBTITLES {
                return Err(format!(
                    "Player configuration contains more than {MAX_SUBTITLES} subtitles"
                ));
            }
            if object.contains_key("enabled") && !object["enabled"].is_boolean() {
                return Err("Set-subtitles command field 'enabled' must be a boolean".to_string());
            }
        }
        "lifecycle" => {
            let state = object
                .get("state")
                .and_then(Value::as_str)
                .ok_or_else(|| "Lifecycle command requires a string 'state'".to_string())?;
            if ![
                "pause",
                "resume",
                "background",
                "foreground",
                "destroy",
                "release",
            ]
            .contains(&state)
            {
                return Err(format!("Unsupported lifecycle state '{state}'"));
            }
        }
        _ => {}
    }
    Ok(())
}

fn normalize_operation(mut command: Value) -> Result<Value, String> {
    validate_control_command(&command)?;
    let object = command.as_object_mut().expect("validated above");
    match object["op"].as_str().expect("validated above") {
        "play" => {
            let config = normalize_play_config(object["config"].clone())?;
            object.insert("config".into(), config);
        }
        "set_subtitles" => {
            let offset = subtitle_offset_ms(object)?;
            let subtitles = normalize_subtitles(
                object["subtitles"].as_array().expect("validated above"),
                offset,
            )?;
            object.insert("subtitles".into(), Value::Array(subtitles));
        }
        "seek" => {
            // Kotlin's direct operation uses milliseconds for all three aliases.
            let position = ["positionMs", "position", "time"]
                .iter()
                .find_map(|key| object.get(*key).and_then(Value::as_f64))
                .expect("validated above");
            object.insert("positionMs".into(), json!(position as i64));
            object.remove("position");
            object.remove("time");
        }
        _ => {}
    }
    validate_json_size(&command)?;
    Ok(command)
}

fn normalize_command(command: Value) -> Result<Value, String> {
    validate_json_size(&command)?;
    let object = command
        .as_object()
        .ok_or_else(|| "Player command must be a JSON object".to_string())?;
    if object.get("op").is_some() {
        if object.get("action").is_some() {
            return Err("Player command must not contain both 'op' and 'action'".to_string());
        }
        return normalize_operation(command);
    }

    let action = object
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| "Player command requires a string 'action' or 'op'".to_string())?;
    let payload = object
        .get("payload")
        .filter(|value| !value.is_null())
        .cloned()
        .unwrap_or_else(|| json!({}));
    let payload = payload
        .as_object()
        .ok_or_else(|| "Player command payload must be an object".to_string())?;
    if let Some(session_id) = object.get("sessionId") {
        if !session_id.is_string() {
            return Err("Player command field 'sessionId' must be a string".to_string());
        }
    }

    let mut adapted = match action {
        "play" => json!({ "op": "resume" }),
        "pause" | "stop" => json!({ "op": action }),
        "seek" => {
            let position = optional_number(payload, "position")?.ok_or_else(|| {
                "Seek command requires a numeric 'position' in seconds".to_string()
            })?;
            if position < 0.0 {
                return Err("Seek position must be non-negative".to_string());
            }
            json!({ "op": "seek", "positionMs": seconds_to_ms(position, "position")? })
        }
        "volume" => json!({
            "op": "volume",
            "volume": payload.get("volume").cloned().unwrap_or(Value::Null)
        }),
        "speed" => json!({
            "op": "set_speed",
            "speed": payload.get("speed").cloned().unwrap_or(Value::Null)
        }),
        "fullscreen" => {
            let enabled = payload
                .get("fullscreen")
                .or_else(|| payload.get("enabled"))
                .cloned()
                .ok_or_else(|| "Fullscreen command requires a boolean".to_string())?;
            json!({ "op": "fullscreen", "enabled": enabled })
        }
        "subtitle" => {
            if payload
                .get("enabled")
                .is_some_and(|value| !value.is_boolean())
            {
                return Err("Subtitle command field 'enabled' must be a boolean".to_string());
            }
            if payload.get("enabled").and_then(Value::as_bool) == Some(false)
                && payload.get("subtitles").is_none()
                && payload.get("url").is_none()
            {
                json!({ "op": "disable_subtitles" })
            } else if payload.get("subtitles").is_some() || payload.get("url").is_some() {
                let values = if let Some(values) = payload.get("subtitles") {
                    values
                        .as_array()
                        .ok_or_else(|| {
                            "Subtitle command field 'subtitles' must be an array".to_string()
                        })?
                        .clone()
                } else {
                    vec![Value::Object(payload.clone())]
                };
                let enabled = payload
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let offset = subtitle_offset_ms(payload)?;
                let subtitles = normalize_subtitles(&values, offset)?;
                json!({ "op": "set_subtitles", "subtitles": subtitles, "enabled": enabled })
            } else if let Some(index) = payload.get("index") {
                json!({ "op": "select_external_subtitle", "index": index.clone() })
            } else if payload.contains_key("groupIndex") || payload.contains_key("trackIndex") {
                let mut selection = payload.clone();
                selection.insert("op".into(), json!("select_text"));
                Value::Object(selection)
            } else if let Some(id) = payload.get("id") {
                json!({ "op": "select_text", "id": id.clone() })
            } else if payload.get("enabled").and_then(Value::as_bool) == Some(true) {
                json!({ "op": "enable_subtitles" })
            } else {
                return Err(
                    "Subtitle command requires url, subtitles, index/id or enabled".to_string(),
                );
            }
        }
        "select_audio"
        | "audio"
        | "select_text"
        | "select_subtitle"
        | "set_subtitles"
        | "select_external_subtitle"
        | "disable_subtitles"
        | "enable_subtitles"
        | "lifecycle"
        | "release"
        | "destroy"
        | "resume"
        | "set_speed" => {
            let mut selection = payload.clone();
            selection.insert("op".into(), json!(action));
            Value::Object(selection)
        }
        _ => return Err(format!("Unsupported native player action '{action}'")),
    };
    if let Some(session_id) = object.get("sessionId") {
        adapted["sessionId"] = session_id.clone();
    }
    normalize_operation(adapted)
}

fn normalize_bridge_value(value: &mut Value) {
    let Some(object) = value.as_object_mut() else {
        return;
    };
    for (source, target) in [
        ("positionMs", "position_ms"),
        ("durationMs", "duration_ms"),
        ("bufferedPositionMs", "buffered_position_ms"),
    ] {
        if let Some(value) = object.get(source).cloned() {
            object.insert(target.to_string(), value);
        }
    }
    if let Some(playing) = object.get("playing").and_then(Value::as_bool) {
        object.insert("paused".to_string(), Value::Bool(!playing));
    }
}

fn normalize_capabilities(value: &mut Value) {
    normalize_bridge_value(value);
    let Some(object) = value.as_object_mut() else {
        return;
    };
    object.insert("available".to_string(), Value::Bool(true));
    object.insert("supported".to_string(), Value::Bool(true));
    object.insert("native".to_string(), Value::Bool(true));
    object.insert("source".to_string(), Value::String("tauri".to_string()));
    object.insert(
        "commands".to_string(),
        json!([
            "play",
            "pause",
            "stop",
            "seek",
            "volume",
            "speed",
            "fullscreen",
            "subtitle"
        ]),
    );
    object.insert(
        "events".to_string(),
        json!([
            "timeupdate",
            "durationchange",
            "ended",
            "error",
            "tracks",
            "subtitle",
            "ready",
            "fullscreen"
        ]),
    );
}

#[cfg(target_os = "android")]
fn jni_call(method: &str, payload: Option<Value>) -> Result<Value, String> {
    use jni::objects::{JClass, JString, JValue};

    fn jni_error(env: &jni::JNIEnv, error: jni::errors::Error) -> String {
        // A failed JNI call may leave a Java exception pending. Clear it before
        // dropping local references or returning to the next JNI operation.
        let _ = env.exception_clear();
        error.to_string()
    }

    let bridge = ANDROID_BRIDGE
        .get()
        .ok_or_else(|| "Android player JNI is not initialized; PlayerInitializer and MainActivity must run before the first player command".to_string())?;
    let mut env = bridge
        .vm
        .attach_current_thread()
        .map_err(|error| format!("Cannot attach Android JNI thread: {error}"))?;
    let context = &bridge.context;
    // The local reference is owned by this attached JNI environment and is
    // never sent to Kotlin asynchronously.
    let context = env.new_local_ref(context).map_err(|error| {
        format!(
            "Cannot access Android application context: {}",
            jni_error(&env, error)
        )
    })?;
    // FindClass on an arbitrary Rust thread uses the system class loader on
    // Android and cannot see application Kotlin classes. The Java callback
    // caches this class while the application class loader is in scope.
    let class = &bridge.class;
    let class = env.new_local_ref(class).map_err(|error| {
        format!(
            "Cannot access Kotlin player bridge: {}",
            jni_error(&env, error)
        )
    })?;
    let class = JClass::from(class);
    env.call_static_method(
        &class,
        "initialize",
        "(Landroid/content/Context;)V",
        &[JValue::Object(&context)],
    )
    .map_err(|error| {
        format!(
            "Kotlin player initialization failed: {}",
            jni_error(&env, error)
        )
    })?;

    let signature = if payload.is_some() {
        "(Ljava/lang/String;)Ljava/lang/String;"
    } else {
        "()Ljava/lang/String;"
    };
    let result = if let Some(payload) = payload {
        let payload = serde_json::to_string(&payload)
            .map_err(|error| format!("Cannot serialize player command: {error}"))?;
        let payload = env.new_string(payload).map_err(|error| {
            format!(
                "Cannot create JNI command string: {}",
                jni_error(&env, error)
            )
        })?;
        env.call_static_method(&class, method, signature, &[JValue::Object(&payload)])
            .map_err(|error| {
                format!(
                    "Kotlin method '{method}' failed: {}",
                    jni_error(&env, error)
                )
            })?
            .l()
            .map_err(|error| {
                format!(
                    "Kotlin method '{method}' returned no string: {}",
                    jni_error(&env, error)
                )
            })?
    } else {
        env.call_static_method(&class, method, signature, &[])
            .map_err(|error| {
                format!(
                    "Kotlin method '{method}' failed: {}",
                    jni_error(&env, error)
                )
            })?
            .l()
            .map_err(|error| {
                format!(
                    "Kotlin method '{method}' returned no string: {}",
                    jni_error(&env, error)
                )
            })?
    };
    if result.is_null() {
        return Err(format!("Kotlin method '{method}' returned null"));
    }
    let result = JString::from(result);
    let output: String = env
        .get_string(&result)
        .map_err(|error| format!("Cannot read Kotlin response: {}", jni_error(&env, error)))?
        .into();
    if output.len() > MAX_JSON_BYTES {
        return Err(format!(
            "Kotlin method '{method}' response exceeds the bridge size limit"
        ));
    }
    let mut value: Value = serde_json::from_str(&output)
        .map_err(|error| format!("Invalid JSON from Kotlin player: {error}"))?;
    if method == "capabilities" {
        normalize_capabilities(&mut value);
    } else {
        normalize_bridge_value(&mut value);
    }
    if let Some(object) = value.as_object_mut() {
        if object.get("ok").and_then(Value::as_bool) == Some(false) {
            let message = object
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("Android player operation failed");
            return Err(message.to_string());
        }
        object.remove("ok");
    }
    Ok(value)
}

#[cfg(not(target_os = "android"))]
fn jni_call(_method: &str, _payload: Option<Value>) -> Result<Value, String> {
    Err(android_unavailable())
}

/// Open or replace the current native Android media item.
#[tauri::command]
pub async fn native_player_play(app: AppHandle, config: Value) -> Result<Value, String> {
    #[cfg(not(target_os = "android"))]
    let _ = &app;
    let config = normalize_play_config(config)?;
    let _ = APP_HANDLE.set(app);
    let payload = json!({ "op": "play", "config": config });
    tauri::async_runtime::spawn_blocking(move || jni_call("command", Some(payload)))
        .await
        .map_err(|error| format!("Android player task failed: {error}"))?
}

/// Execute a validated player control operation.
#[tauri::command]
pub async fn native_player_command(app: AppHandle, command: Value) -> Result<Value, String> {
    #[cfg(not(target_os = "android"))]
    let _ = &app;
    let command = normalize_command(command)?;
    let _ = APP_HANDLE.set(app);
    tauri::async_runtime::spawn_blocking(move || jni_call("command", Some(command)))
        .await
        .map_err(|error| format!("Android player task failed: {error}"))?
}

/// Return a point-in-time snapshot without exposing request headers.
#[tauri::command]
pub async fn native_player_status(app: AppHandle) -> Result<Value, String> {
    #[cfg(not(target_os = "android"))]
    let _ = &app;
    let _ = APP_HANDLE.set(app);
    tauri::async_runtime::spawn_blocking(|| jni_call("status", None))
        .await
        .map_err(|error| format!("Android player task failed: {error}"))?
}

/// Report Android, decoder and native-player feature support.
#[tauri::command]
pub async fn native_player_capabilities(app: AppHandle) -> Result<Value, String> {
    #[cfg(not(target_os = "android"))]
    let _ = &app;
    let _ = APP_HANDLE.set(app);
    tauri::async_runtime::spawn_blocking(|| jni_call("capabilities", None))
        .await
        .map_err(|error| format!("Android player task failed: {error}"))?
}

/// Called from the first Tauri Activity resume, after Android has loaded Rust.
/// Keeping only a global application context and JavaVM avoids private Tauri
/// mobile APIs and does not retain an Activity across its lifecycle.
#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_org_lampa_player_NativePlayerBridge_onContext(
    mut env: jni::JNIEnv,
    _class: jni::objects::JClass,
    context: jni::objects::JObject,
) {
    if context.is_null() {
        return;
    }
    let _guard = ANDROID_BRIDGE_INIT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if ANDROID_BRIDGE.get().is_some() {
        return;
    }

    let initialized: jni::errors::Result<()> = (|| {
        let vm = env.get_java_vm()?;
        let context = env.new_global_ref(context)?;
        // This lookup runs inside a Java -> Rust JNI frame, where FindClass
        // uses the declaring NativePlayerBridge application class loader.
        let class = env.find_class(PLAYER_CLASS)?;
        let class = env.new_global_ref(class)?;
        let bridge = AndroidBridge { vm, context, class };
        let _ = ANDROID_BRIDGE.set(bridge);
        Ok(())
    })();
    if let Err(error) = initialized {
        // Never return to Java with a pending exception from this void
        // callback; a later Activity resume will retry initialization.
        let _ = env.exception_clear();
        tracing::warn!(%error, "Failed to initialize Android player JNI bridge");
    }
}

/// Called on the Android main thread by Kotlin. Only a JSON value is retained;
/// the JNI environment and Java references never leave this callback.
#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_org_lampa_player_NativePlayerBridge_onEvent(
    mut env: jni::JNIEnv,
    _class: jni::objects::JClass,
    payload: jni::objects::JString,
) {
    let payload = match env.get_string(&payload) {
        Ok(payload) => payload,
        Err(_) => {
            let _ = env.exception_clear();
            return;
        }
    };
    let payload: String = payload.into();
    if payload.len() > MAX_JSON_BYTES {
        return;
    }
    let Ok(mut payload) = serde_json::from_str::<Value>(&payload) else {
        return;
    };
    normalize_bridge_value(&mut payload);
    let Some(app) = APP_HANDLE.get().cloned() else {
        return;
    };
    tauri::async_runtime::spawn(async move {
        if let Err(error) = app.emit(EVENT_NAME, payload) {
            tracing::warn!(%error, "Failed to emit native Android player event");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validates_sources_and_headers() {
        assert!(validate_play_config(&json!({"url": "https://example.test/a.mp4"})).is_ok());
        assert!(validate_play_config(&json!({})).is_err());
        assert!(validate_play_config(&json!({"url": "x"})).is_err());
        assert!(validate_play_config(
            &json!({"url": "https://example.test/a.mp4", "headers": {"Range": "bytes=0-9\nX: y"}})
        )
        .is_err());
        assert!(
            validate_play_config(&json!({"url": "https://example.test/a.mp4", "volume": 1.1}))
                .is_err()
        );
        assert!(validate_play_config(&json!({"url": "rtsp://example.test/live"})).is_ok());
        assert!(validate_play_config(&json!({"url": "rtsps://example.test/live"})).is_ok());
    }

    #[test]
    fn preserves_https_thumbnail_with_signed_query() {
        let thumbnail = "https://example.test/Artwork%2fPoster.jpg?signature=abc%2B123&expires=1893456000&signature=final#preview";
        let config = normalize_play_config(json!({
            "url": "https://example.test/a.mp4",
            "thumbnail": thumbnail
        }))
        .unwrap();
        assert_eq!(config["thumbnail"], thumbnail);

        let command = normalize_command(json!({
            "op": "play",
            "config": {"url": "https://example.test/a.mp4", "thumbnail": thumbnail}
        }))
        .unwrap();
        assert_eq!(command["config"]["thumbnail"], thumbnail);
    }

    #[test]
    fn allows_missing_or_null_thumbnail() {
        let missing = normalize_play_config(json!({"url": "https://example.test/a.mp4"})).unwrap();
        assert!(missing.get("thumbnail").is_none());

        let null = normalize_play_config(json!({
            "url": "https://example.test/a.mp4",
            "thumbnail": null
        }))
        .unwrap();
        assert!(null["thumbnail"].is_null());
    }

    #[test]
    fn rejects_http_thumbnail_userinfo() {
        let thumbnail = "http://user:password@example.test/poster.jpg";
        assert!(validate_thumbnail(thumbnail).is_err());
        let error = validate_play_config(
            &json!({"url": "https://example.test/a.mp4", "thumbnail": thumbnail}),
        )
        .unwrap_err();
        assert!(error.contains("thumbnail"));
        assert!(!error.contains("example.test"));
        assert!(!error.contains("password"));
    }

    #[test]
    fn rejects_thumbnail_without_host() {
        let thumbnail = "https://";
        assert!(validate_thumbnail(thumbnail).is_err());
        assert!(validate_play_config(
            &json!({"url": "https://example.test/a.mp4", "thumbnail": thumbnail})
        )
        .is_err());
    }

    #[test]
    fn rejects_thumbnail_with_non_http_scheme() {
        let thumbnail = "file:///storage/poster.jpg";
        assert!(validate_thumbnail(thumbnail).is_err());
        assert!(validate_play_config(
            &json!({"url": "https://example.test/a.mp4", "thumbnail": thumbnail})
        )
        .is_err());
    }

    #[test]
    fn rejects_thumbnail_with_control_characters() {
        let thumbnail = "https://example.test/poster.jpg\n#preview";
        assert!(validate_thumbnail(thumbnail).is_err());
        assert!(validate_play_config(
            &json!({"url": "https://example.test/a.mp4", "thumbnail": thumbnail})
        )
        .is_err());
    }

    #[test]
    fn rejects_thumbnail_over_max_utf8_bytes() {
        let thumbnail = format!("https://example.test/{}", "é".repeat(MAX_URL_BYTES));
        assert!(thumbnail.len() > MAX_URL_BYTES);
        assert!(validate_thumbnail(&thumbnail).is_err());
        assert!(validate_play_config(
            &json!({"url": "https://example.test/a.mp4", "thumbnail": thumbnail})
        )
        .is_err());
    }

    #[test]
    fn rejects_non_string_thumbnail() {
        let error = validate_play_config(&json!({
            "url": "https://example.test/a.mp4",
            "thumbnail": 42
        }))
        .unwrap_err();
        assert_eq!(error, "Player field 'thumbnail' must be a string");
    }

    #[test]
    fn preserves_explicit_volume_and_speed_without_adding_defaults() {
        let defaults = normalize_play_config(json!({"url": "https://example.test/a.mp4"})).unwrap();
        assert!(defaults.get("volume").is_none());
        assert!(defaults.get("speed").is_none());

        let explicit = normalize_play_config(json!({
            "url": "https://example.test/a.mp4",
            "volume": 0.8,
            "speed": 1.25
        }))
        .unwrap();
        assert_eq!(explicit["volume"], 0.8);
        assert_eq!(explicit["speed"], 1.25);
    }

    #[test]
    fn rejects_unknown_operations() {
        assert!(validate_control_command(&json!({"op": "pause"})).is_ok());
        assert!(validate_control_command(&json!({"op": "teleport"})).is_err());
    }

    #[test]
    fn adapts_seconds_and_external_subtitles() {
        let config = normalize_play_config(json!({
            "url": "https://example.test/a.mp4",
            "startTime": 12.3456,
            "subtitleOffset": -0.25,
            "subtitles": [
                {"url": "https://example.test/en.srt", "title": "English"},
                {"url": "file:///storage/fr.srt", "lang": "fr", "offsetMs": 1500}
            ]
        }))
        .unwrap();
        assert_eq!(config["startTimeMs"], 12_346);
        assert!(config.get("startTime").is_none());
        assert_eq!(config["subtitles"][0]["default"], true);
        assert_eq!(config["subtitles"][0]["label"], "English");
        assert_eq!(config["subtitles"][0]["offsetMs"], -250);
        assert_eq!(config["subtitles"][1]["default"], false);
        assert_eq!(config["subtitles"][1]["offsetMs"], 1_500);
    }

    #[test]
    fn preserves_provider_subtitle_name_through_android_rust_bridge() {
        let config = normalize_play_config(json!({
            "url": "https://example.test/video.mp4",
            "subtitles": [{
                "url": "https://example.test/ru.vtt",
                "name": "Русские субтитры",
                "language": "ru"
            }]
        }))
        .unwrap();
        assert_eq!(config["subtitles"][0]["label"], "Русские субтитры");
        assert_eq!(config["subtitles"][0]["language"], "ru");
        let command = normalize_command(json!({
            "action": "subtitle",
            "payload": {"url": "https://example.test/en.vtt", "name": "English CC"}
        }))
        .unwrap();
        assert_eq!(command["subtitles"][0]["label"], "English CC");
    }

    #[test]
    fn adapts_compat_command_envelope() {
        let seek = normalize_command(json!({
            "action": "seek",
            "payload": {"position": 42.5},
            "sessionId": "lampa-native-test"
        }))
        .unwrap();
        assert_eq!(seek["op"], "seek");
        assert_eq!(seek["positionMs"], 42_500);
        assert_eq!(seek["sessionId"], "lampa-native-test");
        assert_eq!(
            normalize_command(json!({"action": "play", "payload": {}})).unwrap()["op"],
            "resume"
        );
        assert_eq!(
            normalize_command(json!({"action": "speed", "payload": {"speed": 1.5}})).unwrap()["op"],
            "set_speed"
        );
        assert!(normalize_command(json!({"action": "teleport", "payload": {}})).is_err());
    }

    #[test]
    fn adapts_subtitle_commands_and_bridge_snapshots() {
        let command = normalize_command(json!({
            "action": "subtitle",
            "payload": {"url": "https://example.test/en.vtt", "label": "English"}
        }))
        .unwrap();
        assert_eq!(command["op"], "set_subtitles");
        assert_eq!(command["subtitles"][0]["default"], true);
        assert_eq!(command["subtitles"][0]["label"], "English");

        let mut status = json!({"positionMs": 4200, "durationMs": 60000, "playing": false});
        normalize_bridge_value(&mut status);
        assert_eq!(status["position_ms"], 4_200);
        assert_eq!(status["duration_ms"], 60_000);
        assert_eq!(status["paused"], true);

        let mut capabilities = json!({"platform": "android"});
        normalize_capabilities(&mut capabilities);
        assert_eq!(capabilities["available"], true);
        assert_eq!(capabilities["supported"], true);
    }

    #[test]
    fn normalizes_direct_operations_and_preserves_native_units() {
        let play = normalize_command(json!({"op":"play","config":{
            "url":"https://example.test/video", "startTimeMs":1250,
            "subtitles":["https://example.test/sub.vtt"]
        }}))
        .unwrap();
        assert_eq!(play["config"]["startTimeMs"], 1250);
        assert_eq!(
            play["config"]["subtitles"][0]["url"],
            "https://example.test/sub.vtt"
        );
        let seek = normalize_command(json!({"op":"seek","position":1250,"sessionId":"android-2"}))
            .unwrap();
        assert_eq!(seek["positionMs"], 1250);
        assert_eq!(seek["sessionId"], "android-2");
        assert!(normalize_command(json!({"op":"seek","positionMs":null})).is_err());
        assert!(normalize_command(json!({"op":"stop","sessionId":3})).is_err());
        assert!(normalize_command(json!({"op":"set_subtitles","subtitles":["invalid"]})).is_err());
    }

    #[test]
    fn preserves_single_subtitle_metadata_and_requires_track_pair() {
        let command = normalize_command(json!({"action":"subtitle","payload":{
            "url":"https://example.test/sub.vtt","lang":"ru","label":"Russian",
            "id":"custom","mimeType":"text/vtt","offsetMs":-500
        }}))
        .unwrap();
        let track = &command["subtitles"][0];
        assert_eq!(track["language"], "ru");
        assert_eq!(track["label"], "Russian");
        assert_eq!(track["id"], "custom");
        assert_eq!(track["mimeType"], "text/vtt");
        assert_eq!(track["offsetMs"], -500);
        assert!(normalize_command(json!({"op":"select_audio","groupIndex":0})).is_err());
        assert!(
            normalize_command(json!({"action":"subtitle","payload":{"trackIndex":0}})).is_err()
        );
        assert!(normalize_command(
            json!({"action":"audio","payload":{"groupIndex":1,"trackIndex":0}})
        )
        .is_ok());
        assert!(normalize_command(json!({"op":"select_text","id":"text:1:0"})).is_ok());
    }
}
