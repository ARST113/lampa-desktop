use serde_json::{json, Map, Value};
use std::path::Path;
use url::Url;

const MAX_URL_LEN: usize = 16 * 1024;
const MAX_SUBTITLES: usize = 32;
const MAX_TRACK_INDEX: i64 = u32::MAX as i64;
const MAX_HEADERS: usize = 32;
const MAX_HEADER_NAME_LEN: usize = 128;
const MAX_HEADER_VALUE_LEN: usize = 8 * 1024;
const MAX_HEADERS_LEN: usize = 32 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    pub fn to_json(self) -> Value {
        json!({
            "x": self.x,
            "y": self.y,
            "width": self.width,
            "height": self.height,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HttpHeader {
    pub name: String,
    pub value: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HttpHeaders(pub Vec<HttpHeader>);

impl HttpHeaders {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Subtitle hosts do not inherit media credentials unless their origin matches.
    pub fn for_url(&self, media_url: &str, subtitle_url: &str) -> Vec<HttpHeader> {
        let (Ok(media), Ok(subtitle)) = (Url::parse(media_url), Url::parse(subtitle_url)) else {
            return Vec::new();
        };
        (media.origin() == subtitle.origin())
            .then(|| self.0.clone())
            .unwrap_or_default()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TrackRequest {
    Embedded(u32),
    External(u32),
    Off,
}

impl TrackRequest {
    pub fn from_json(value: &Value, field: &str) -> Result<Option<Self>, String> {
        if value.is_null() {
            return Ok(None);
        }
        if let Some(index) = value.as_i64() {
            return parse_index(index);
        }
        if let Some(text) = value.as_str() {
            let text = text.trim();
            if text.eq_ignore_ascii_case("off") || text.eq_ignore_ascii_case("none") {
                return Ok(Some(Self::Off));
            }
            if let Some(rest) = text.strip_prefix("external:") {
                let index = rest
                    .parse::<u32>()
                    .map_err(|_| format!("{field} contains an invalid external track index"))?;
                return Ok(Some(Self::External(index)));
            }
            for prefix in ["audio:", "subtitle:", "video:", "embedded:"] {
                if let Some(rest) = text.strip_prefix(prefix) {
                    let index = rest
                        .parse::<u32>()
                        .map_err(|_| format!("{field} contains an invalid stream index"))?;
                    return Ok(Some(Self::Embedded(index)));
                }
            }
            let index = text
                .parse::<i64>()
                .map_err(|_| format!("{field} must be a stream index, external:N, or off"))?;
            return parse_index(index);
        }
        Err(format!("{field} must be a number or string"))
    }

    pub fn as_json(&self) -> Value {
        match self {
            Self::Embedded(index) => json!(index),
            Self::External(index) => json!(format!("external:{index}")),
            Self::Off => Value::Null,
        }
    }
}

fn parse_index(index: i64) -> Result<Option<TrackRequest>, String> {
    match index {
        -1 => Ok(Some(TrackRequest::Off)),
        0..=MAX_TRACK_INDEX => Ok(Some(TrackRequest::Embedded(index as u32))),
        _ => Err("track index is outside the u32 range".into()),
    }
}

#[derive(Clone, Debug)]
pub struct ExternalSubtitle {
    pub url: String,
    pub label: String,
    pub language: Option<String>,
    pub mime: Option<String>,
    pub default: bool,
    pub offset: f64,
}

impl ExternalSubtitle {
    pub fn from_json(value: &Value, index: usize) -> Result<Self, String> {
        Self::from_json_with_base(value, index, None)
    }

    pub fn from_json_with_base(
        value: &Value,
        index: usize,
        base_url: Option<&str>,
    ) -> Result<Self, String> {
        let source = value
            .as_str()
            .map(ToOwned::to_owned)
            .or_else(|| string_field(value, &["url", "source", "src"]))
            .ok_or_else(|| format!("subtitles[{index}] must contain url/source"))?;
        let url = normalize_subtitle_url(&source, base_url)?;
        let label = string_field(value, &["label", "title", "name"])
            .unwrap_or_else(|| format!("Subtitle {}", index + 1));
        let language = string_field(value, &["language", "lang"]);
        let mime = string_field(value, &["mime", "type"]);
        let default = value
            .get("default")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let offset = number_field(
            value,
            &["offset", "offset_sec", "offsetSeconds"],
            0.0,
            false,
        )?;
        if !offset.is_finite() || !(-3600.0..=3600.0).contains(&offset) {
            return Err(format!(
                "subtitles[{index}].offset must be between -3600 and 3600"
            ));
        }
        Ok(Self {
            url,
            label,
            language,
            mime,
            default,
            offset,
        })
    }

    pub fn to_json(&self) -> Value {
        json!({
            "url": self.url,
            "label": self.label,
            "language": self.language,
            "mime": self.mime,
            "default": self.default,
            "offset": self.offset,
        })
    }
}

#[derive(Clone, Debug)]
pub struct PlayRequest {
    pub request_id: Option<String>,
    pub url: String,
    pub headers: HttpHeaders,
    pub title: Option<String>,
    pub start: f64,
    pub autoplay: bool,
    pub volume: f64,
    pub muted: bool,
    pub rate: f64,
    pub rect: Option<Rect>,
    pub fullscreen: bool,
    pub window_label: String,
    pub audio_track: Option<TrackRequest>,
    pub subtitle_track: Option<TrackRequest>,
    pub subtitles: Vec<ExternalSubtitle>,
}

impl PlayRequest {
    pub fn from_json(payload: &Value) -> Result<Self, String> {
        let object = payload
            .as_object()
            .ok_or_else(|| "native_player_play expects an object".to_string())?;
        let source = string_field(payload, &["url", "source", "src"])
            .ok_or_else(|| "native_player_play expects a non-empty url".to_string())?;
        let url = normalize_url(&source)?;
        let headers = parse_headers(object.get("headers"))?;
        if !headers.is_empty()
            && !matches!(
                Url::parse(&url).ok().as_ref().map(Url::scheme),
                Some("http" | "https")
            )
        {
            return Err("ERR_PLAY_HEADERS: custom headers require an HTTP(S) URL".into());
        }
        let start = number_field(
            payload,
            &["start", "startTime", "position", "timecode", "position_sec"],
            0.0,
            false,
        )?;
        if !start.is_finite() || start < 0.0 {
            return Err("start time must be a finite non-negative number of seconds".into());
        }
        let volume = number_field(payload, &["volume"], 1.0, false)?;
        if !volume.is_finite() || !(0.0..=1.0).contains(&volume) {
            return Err("volume must be between 0 and 1".into());
        }
        let rate = number_field(payload, &["rate", "speed", "playbackRate"], 1.0, false)?;
        if !rate.is_finite() || !(0.05..=16.0).contains(&rate) {
            return Err("playback rate must be between 0.05 and 16".into());
        }

        let rect = match payload.get("rect") {
            None | Some(Value::Null) => None,
            Some(value) => Some(parse_rect(value)?),
        };
        let subtitles = parse_subtitles_with_base(payload.get("subtitles"), Some(&url))?;
        let audio_track = TrackRequest::from_json(
            payload
                .get("audio_track")
                .or_else(|| payload.get("audioTrack"))
                .unwrap_or(&Value::Null),
            "audio_track",
        )?;
        let subtitle_track = TrackRequest::from_json(
            payload
                .get("subtitle_track")
                .or_else(|| payload.get("subtitleTrack"))
                .unwrap_or(&Value::Null),
            "subtitle_track",
        )?;
        if let Some(TrackRequest::External(index)) = subtitle_track {
            if index as usize >= subtitles.len() {
                return Err(
                    "subtitle_track references an external subtitle that was not provided".into(),
                );
            }
        }

        Ok(Self {
            request_id: parse_request_id(payload)?,
            url,
            headers,
            title: string_field(payload, &["title"]),
            start,
            autoplay: bool_field(payload, &["autoplay", "autoPlay"], true)?,
            volume,
            muted: bool_field(payload, &["muted", "mute"], false)?,
            rate,
            rect,
            fullscreen: bool_field(payload, &["fullscreen"], false)?,
            window_label: string_field(payload, &["window_label", "windowLabel"])
                .unwrap_or_else(|| "main".to_string()),
            audio_track,
            subtitle_track,
            subtitles,
        })
    }
}

pub fn parse_subtitles(value: Option<&Value>) -> Result<Vec<ExternalSubtitle>, String> {
    parse_subtitles_with_base(value, None)
}

pub fn parse_subtitles_with_base(
    value: Option<&Value>,
    base_url: Option<&str>,
) -> Result<Vec<ExternalSubtitle>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let entries = value
        .as_array()
        .ok_or_else(|| "subtitles must be an array".to_string())?;
    if entries.len() > MAX_SUBTITLES {
        return Err(format!(
            "subtitles may contain at most {MAX_SUBTITLES} entries"
        ));
    }
    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| ExternalSubtitle::from_json_with_base(entry, index, base_url))
        .collect()
}

pub fn parse_rect(value: &Value) -> Result<Rect, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "rect must be an object".to_string())?;
    let x = number_field(value, &["x", "left"], 0.0, false)?;
    let y = number_field(value, &["y", "top"], 0.0, false)?;
    let width = number_field(value, &["width", "w"], 0.0, false)?;
    let height = number_field(value, &["height", "h"], 0.0, false)?;
    if !x.is_finite()
        || !y.is_finite()
        || x < i32::MIN as f64
        || x > i32::MAX as f64
        || y < i32::MIN as f64
        || y > i32::MAX as f64
    {
        return Err("rect x/y must be finite i32 coordinates".into());
    }
    if !width.is_finite()
        || !height.is_finite()
        || width < 1.0
        || height < 1.0
        || width > 16_384.0
        || height > 16_384.0
        || width.fract() != 0.0
        || height.fract() != 0.0
    {
        return Err("rect width/height must be whole numbers between 1 and 16384".into());
    }
    let _ = object;
    Ok(Rect {
        x: x.round() as i32,
        y: y.round() as i32,
        width: width as i32,
        height: height as i32,
    })
}

pub fn number_from_command(value: &Value, names: &[&str]) -> Result<f64, String> {
    number_field(value, names, 0.0, true)
}

pub fn command_parts(payload: &Value) -> Result<(String, Map<String, Value>), String> {
    let object = payload
        .as_object()
        .ok_or_else(|| "native_player_command expects an object".to_string())?;
    let action = string_field(payload, &["action", "op", "command"])
        .ok_or_else(|| "native_player_command expects action".to_string())?
        .to_ascii_lowercase();
    let mut params = match payload.get("payload").or_else(|| payload.get("params")) {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => return Err("command payload/params must be an object".into()),
    };
    for (key, value) in object {
        if !matches!(
            key.as_str(),
            "action"
                | "op"
                | "command"
                | "payload"
                | "params"
                | "sessionId"
                | "session_id"
                | "requestId"
                | "request_id"
        ) {
            params.entry(key.clone()).or_insert_with(|| value.clone());
        }
    }
    Ok((action, params))
}

pub fn validate_session(payload: &Value, current: &str) -> Result<(), String> {
    if let Some(expected) = string_field(payload, &["sessionId", "session_id"]) {
        if expected != current {
            return Err("ERR_STALE_SESSION: player session has changed".into());
        }
    }
    Ok(())
}

pub fn normalize_url(input: &str) -> Result<String, String> {
    let input = input.trim();
    if input.is_empty() || input.len() > MAX_URL_LEN {
        return Err("url must be non-empty and at most 16 KiB".into());
    }
    if input.chars().any(char::is_control) {
        return Err("url must not contain control characters".into());
    }

    let url = if looks_like_absolute_path(input) {
        let path = Path::new(input);
        Url::from_file_path(path).map_err(|_| "file path must be absolute".to_string())?
    } else {
        Url::parse(input).map_err(|_| "url is not a valid absolute URL".to_string())?
    };
    normalize_parsed_url(url)
}

fn normalize_subtitle_url(input: &str, base_url: Option<&str>) -> Result<String, String> {
    let input = input.trim();
    if input.is_empty() || input.len() > MAX_URL_LEN {
        return Err("subtitle url must be non-empty and at most 16 KiB".into());
    }
    if input.chars().any(char::is_control) {
        return Err("subtitle url must not contain control characters".into());
    }
    let windows_path = input.starts_with("\\\\")
        || (input.len() >= 3
            && input.as_bytes()[0].is_ascii_alphabetic()
            && input.as_bytes()[1] == b':'
            && matches!(input.as_bytes()[2], b'/' | b'\\'));
    if windows_path {
        return normalize_url(input);
    }
    let url = match Url::parse(input) {
        Ok(url) => url,
        Err(_) => {
            let base = base_url.ok_or_else(|| {
                "relative subtitle url requires an absolute media url".to_string()
            })?;
            Url::parse(base)
                .map_err(|_| "media url is invalid".to_string())?
                .join(input)
                .map_err(|_| "relative subtitle url is invalid".to_string())?
        }
    };
    normalize_parsed_url(url)
}

fn normalize_parsed_url(url: Url) -> Result<String, String> {
    match url.scheme() {
        "http" | "https" => {
            if url.host_str().is_none() {
                return Err("HTTP URL must contain a host".into());
            }
        }
        "file" => {
            if !url.path().starts_with('/') {
                return Err("file URL must be absolute".into());
            }
        }
        scheme => {
            return Err(format!(
                "unsupported URL scheme '{scheme}'; use http, https, or file"
            ))
        }
    }
    Ok(url.to_string())
}

fn looks_like_absolute_path(input: &str) -> bool {
    let bytes = input.as_bytes();
    let drive_path = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\');
    drive_path || input.starts_with('/') || input.starts_with("\\\\") || input.starts_with("//")
}

pub fn string_field(value: &Value, names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| {
        value
            .get(*name)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(ToOwned::to_owned)
    })
}

pub fn parse_request_id(value: &Value) -> Result<Option<String>, String> {
    match value.get("requestId").or_else(|| value.get("request_id")) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(id)) => {
            let id = id.trim();
            if id.is_empty() || id.len() > 128 || id.chars().any(char::is_control) {
                return Err(
                    "requestId must be a non-empty string of at most 128 characters".into(),
                );
            }
            Ok(Some(id.to_owned()))
        }
        Some(_) => Err("requestId must be a string".into()),
    }
}

fn bool_field(value: &Value, names: &[&str], default: bool) -> Result<bool, String> {
    match names.iter().find_map(|name| value.get(*name)) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(format!("{} must be a boolean", names[0])),
    }
}

fn number_field(value: &Value, names: &[&str], default: f64, strict: bool) -> Result<f64, String> {
    for name in names {
        let Some(raw) = value.get(*name) else {
            continue;
        };
        if raw.is_null() {
            continue;
        }
        if strict {
            return raw
                .as_f64()
                .ok_or_else(|| format!("{name} must be a finite number"));
        }
        if let Some(number) = raw.as_f64() {
            return Ok(number);
        }
        if let Some(text) = raw.as_str() {
            if let Ok(number) = text.trim().parse::<f64>() {
                return Ok(number);
            }
            if let Some(seconds) = parse_timecode(text) {
                return Ok(seconds);
            }
        }
        return Err(format!("{name} must be a number of seconds or HH:MM:SS"));
    }
    Ok(default)
}

fn parse_timecode(text: &str) -> Option<f64> {
    let parts: Vec<_> = text.trim().split(':').collect();
    if parts.is_empty() || parts.len() > 3 {
        return None;
    }
    let mut seconds = 0.0;
    for part in parts {
        let value = part.trim().parse::<f64>().ok()?;
        if !value.is_finite() || value < 0.0 {
            return None;
        }
        seconds = seconds * 60.0 + value;
    }
    seconds.is_finite().then_some(seconds)
}

fn parse_headers(value: Option<&Value>) -> Result<HttpHeaders, String> {
    let Some(value) = value else {
        return Ok(HttpHeaders::default());
    };
    if value.is_null() {
        return Ok(HttpHeaders::default());
    }
    let mut headers = Vec::new();
    match value {
        Value::Object(object) => {
            for (name, value) in object {
                push_header(&mut headers, name, value)?;
            }
        }
        Value::Array(entries) => {
            for (index, entry) in entries.iter().enumerate() {
                let object = entry.as_object().ok_or_else(|| {
                    format!("ERR_PLAY_HEADERS: headers[{index}] must be an object")
                })?;
                let name = object.get("name").and_then(Value::as_str).ok_or_else(|| {
                    format!("ERR_PLAY_HEADERS: headers[{index}] must contain a name")
                })?;
                push_header(
                    &mut headers,
                    name,
                    object.get("value").unwrap_or(&Value::Null),
                )?;
            }
        }
        _ => return Err("ERR_PLAY_HEADERS: headers must be an object or array".into()),
    }
    Ok(HttpHeaders(headers))
}

fn push_header(headers: &mut Vec<HttpHeader>, name: &str, value: &Value) -> Result<(), String> {
    if name.is_empty()
        || name.len() > MAX_HEADER_NAME_LEN
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
    {
        return Err("ERR_PLAY_HEADERS: invalid HTTP header name".into());
    }
    if matches!(value, Value::Array(_) | Value::Object(_)) {
        return Err(format!(
            "ERR_PLAY_HEADERS: header {name} must have a scalar value"
        ));
    }
    let Some(value) = scalar_header_value(value) else {
        return Ok(());
    };
    if value.len() > MAX_HEADER_VALUE_LEN
        || !value.is_ascii()
        || value.bytes().any(|byte| byte < 0x20 || byte == 0x7f)
    {
        return Err(format!(
            "ERR_PLAY_HEADERS: header {name} must contain at most 8 KiB of visible ASCII"
        ));
    }
    let lowercase = name.to_ascii_lowercase();
    if is_forbidden_header(&lowercase) {
        return Err(format!(
            "ERR_PLAY_HEADERS: header {name} is controlled by the native transport"
        ));
    }
    if headers.len() >= MAX_HEADERS {
        return Err(format!(
            "ERR_PLAY_HEADERS: headers may contain at most {MAX_HEADERS} entries"
        ));
    }
    let total = headers
        .iter()
        .fold(name.len() + value.len(), |total, header| {
            total
                .saturating_add(header.name.len())
                .saturating_add(header.value.len())
        });
    if total > MAX_HEADERS_LEN {
        return Err("ERR_PLAY_HEADERS: combined headers exceed 32 KiB".into());
    }
    headers.push(HttpHeader {
        name: name.to_string(),
        value,
    });
    Ok(())
}

fn scalar_header_value(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(value) => Some(value.clone()),
        Value::Bool(value) => Some(value.to_string()),
        Value::Number(value) => Some(value.to_string()),
        Value::Array(_) | Value::Object(_) => None,
    }
}

pub(crate) fn is_forbidden_header(name: &str) -> bool {
    matches!(
        name,
        "host"
            | "content-length"
            | "transfer-encoding"
            | "connection"
            | "keep-alive"
            | "proxy-connection"
            | "proxy-authorization"
            | "proxy-authenticate"
            | "te"
            | "trailer"
            | "upgrade"
            | "expect"
            | "accept-encoding"
            | "range"
            | "if-range"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn accepts_only_supported_url_schemes() {
        assert!(normalize_url("https://example.test/a.mp4").is_ok());
        assert!(normalize_url("file:///D:/movie.mp4").is_ok());
        assert!(normalize_url("javascript:alert(1)").is_err());
        assert!(normalize_url("https://example.test/\r\nX: y").is_err());
    }

    #[test]
    fn parses_request_ids_without_accepting_invalid_values() {
        assert_eq!(
            parse_request_id(&json!({"requestId": " session-1 "})),
            Ok(Some("session-1".into()))
        );
        assert_eq!(
            parse_request_id(&json!({"request_id": "session-2"})),
            Ok(Some("session-2".into()))
        );
        assert_eq!(parse_request_id(&json!({})), Ok(None));
        assert_eq!(parse_request_id(&json!({"requestId": null})), Ok(None));
        for value in [
            json!({"requestId": ""}),
            json!({"requestId": "   "}),
            json!({"requestId": "a\nb"}),
            json!({"requestId": "x".repeat(129)}),
            json!({"requestId": 42}),
        ] {
            assert!(parse_request_id(&value).is_err());
        }
    }

    #[test]
    fn parses_frontend_contract() {
        let request = PlayRequest::from_json(&json!({
            "requestId": "play-1",
            "url": "https://example.test/a.mp4",
            "startTime": "00:01:30",
            "headers": {},
            "subtitles": [{"url": "https://example.test/a.srt", "title": "RU"}]
        }))
        .unwrap();
        assert_eq!(request.request_id.as_deref(), Some("play-1"));
        assert_eq!(request.start, 90.0);
        assert_eq!(request.subtitles[0].label, "RU");
    }

    #[test]
    fn resolves_relative_subtitles_against_the_media_url() {
        let request = PlayRequest::from_json(&json!({
            "url": "https://example.test/media/movie.mkv",
            "subtitles": [{
                "url": "../subtitles/ru.srt",
                "offset": -1.5,
                "default": true,
                "mime": "application/x-subrip"
            }],
            "audio_track": 2,
            "subtitle_track": "external:0",
            "volume": 0.4,
            "rate": 1.25,
            "rect": {"x": 10, "y": 20, "width": 640, "height": 360},
            "window_label": "main"
        }))
        .unwrap();
        assert_eq!(
            request.subtitles[0].url,
            "https://example.test/subtitles/ru.srt"
        );
        assert_eq!(request.subtitles[0].offset, -1.5);
        assert!(request.subtitles[0].default);
        assert_eq!(request.audio_track, Some(TrackRequest::Embedded(2)));
        assert_eq!(request.subtitle_track, Some(TrackRequest::External(0)));
        assert_eq!(request.volume, 0.4);
        assert_eq!(request.rate, 1.25);
        assert_eq!(request.window_label, "main");
        assert_eq!(
            request.rect,
            Some(Rect {
                x: 10,
                y: 20,
                width: 640,
                height: 360
            })
        );
        assert!(parse_subtitles(Some(&json!([{"url": "../ru.srt"}]))).is_err());
        assert_eq!(
            normalize_subtitle_url("D:\\media\\ru.srt", None).unwrap(),
            "file:///D:/media/ru.srt"
        );
    }

    #[test]
    fn rejects_remote_schemes_and_bad_rects() {
        assert!(PlayRequest::from_json(&json!({"url": "ftp://example.test/a.mp4"})).is_err());
        assert!(parse_rect(&json!({"width": 0, "height": 100})).is_err());
    }

    #[test]
    fn parses_contract_header_objects_and_arrays() {
        let request = PlayRequest::from_json(&json!({
            "url": "https://example.test/a.mp4",
            "headers": {"Authorization": "Bearer token", "X-Count": 3, "X-Enabled": true}
        }))
        .unwrap();
        assert_eq!(request.headers.0.len(), 3);
        assert!(request
            .headers
            .0
            .iter()
            .any(|header| { header.name == "X-Count" && header.value == "3" }));
        let request = PlayRequest::from_json(&json!({
            "url": "https://example.test/a.mp4",
            "headers": [{"name": "Referer", "value": "https://example.test/"}]
        }))
        .unwrap();
        assert_eq!(request.headers.0[0].name, "Referer");
    }

    #[test]
    fn rejects_unsafe_or_unbounded_headers() {
        for headers in [
            json!({"Host": "example.test"}),
            json!({"Range": "bytes=0-1"}),
            json!({"X-Bad": "value\r\nInjected: yes"}),
            json!({"X-Bad": {"nested": true}}),
            json!({"Bad Name": "value"}),
        ] {
            assert!(PlayRequest::from_json(&json!({
                "url": "https://example.test/a.mp4",
                "headers": headers
            }))
            .is_err());
        }
        let mut too_many = Map::new();
        for index in 0..=MAX_HEADERS {
            too_many.insert(format!("X-{index}"), Value::String("x".into()));
        }
        assert!(parse_headers(Some(&Value::Object(too_many))).is_err());
        let too_large = json!({
            "X-0": "x".repeat(MAX_HEADER_VALUE_LEN),
            "X-1": "x".repeat(MAX_HEADER_VALUE_LEN),
            "X-2": "x".repeat(MAX_HEADER_VALUE_LEN),
            "X-3": "x".repeat(MAX_HEADER_VALUE_LEN),
            "X-4": "x".repeat(MAX_HEADER_VALUE_LEN),
        });
        assert!(parse_headers(Some(&too_large)).is_err());
        assert!(PlayRequest::from_json(&json!({
            "url": "file:///D:/a.mp4",
            "headers": {"Referer": "https://example.test/"}
        }))
        .is_err());
    }

    #[test]
    fn subtitle_headers_are_limited_to_the_media_origin() {
        let headers = parse_headers(Some(&json!({"Authorization": "Bearer secret"}))).unwrap();
        assert_eq!(
            headers
                .for_url(
                    "https://example.test/a.mp4",
                    "https://example.test/sub/a.srt"
                )
                .len(),
            1
        );
        assert!(headers
            .for_url("https://example.test/a.mp4", "https://other.test/sub/a.srt")
            .is_empty());
        assert!(headers
            .for_url(
                "https://example.test/a.mp4",
                "http://example.test/sub/a.srt"
            )
            .is_empty());
        assert!(headers
            .for_url(
                "https://example.test/a.mp4",
                "https://example.test:444/sub/a.srt"
            )
            .is_empty());
    }
}
