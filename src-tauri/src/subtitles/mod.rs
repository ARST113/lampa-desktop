mod formats;
mod network;
mod proxy;
mod tools;

use formats::{parse_document, parse_vtt_offset, SubtitleKind, TimedCue};
use network::{detect_matroska_url, load_file, load_http, CancellationToken, MAX_SUBTITLE_BYTES};
pub use network::{
    fetch, fetch_cancellable, validate_file_url, validate_file_url_in_root, validate_http_url,
    ByteRange, NetworkPolicy, NetworkRequest, NetworkResponse,
};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Duration;
use tauri::{Emitter, Manager, Window};
use tools::{extract_collected, probe, ExtractionRequest, MediaSource, ToolError};

const STREAM_EVENT: &str = "desktop-subtitles-stream";
const DATA_EVENT: &str = "desktop-subtitles-data";
const MAX_CUES: usize = 20_000;
const MAX_CUE_BYTES: usize = 4 * 1024 * 1024;
const EXTRACTION_WINDOW: f64 = 90.0;
const MAX_SEEK_TIME: f64 = 604_800.0;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SubtitleTrack {
    pub track_number: u32,
    pub codec: String,
    pub language: String,
    pub label: String,
    pub supported: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SubtitleCue {
    pub track_number: u32,
    pub start: f64,
    pub end: f64,
    pub text: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WatchKind {
    Text,
    Matroska,
}

struct WatchState {
    id: String,
    kind: WatchKind,
    source: MediaSource,
    root: CancellationToken,
    operation: Option<(u64, CancellationToken)>,
    operation_serial: u64,
    tracks: Vec<SubtitleTrack>,
    cues: VecDeque<SubtitleCue>,
    cue_keys: HashSet<String>,
    cue_bytes: usize,
}

static WATCH: OnceLock<Mutex<Option<WatchState>>> = OnceLock::new();
static NEXT_WATCH_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
struct ActiveJob {
    serial: u64,
    token: CancellationToken,
}

static JOBS: OnceLock<Mutex<HashMap<String, ActiveJob>>> = OnceLock::new();
static NEXT_JOB_ID: AtomicU64 = AtomicU64::new(1);

fn watch_lock() -> MutexGuard<'static, Option<WatchState>> {
    WATCH
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

fn jobs_lock() -> MutexGuard<'static, HashMap<String, ActiveJob>> {
    JOBS.get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

fn cancel_watch(state: &mut Option<WatchState>) {
    if let Some(watch) = state.take() {
        watch.root.cancel();
        if let Some((_, operation)) = watch.operation {
            operation.cancel();
        }
    }
}

fn cancel_watch_id(id: &str) {
    let mut guard = watch_lock();
    if guard.as_ref().is_some_and(|watch| watch.id == id) {
        cancel_watch(&mut guard);
    }
}

struct WatchSetupGuard {
    id: String,
    committed: bool,
}

impl Drop for WatchSetupGuard {
    fn drop(&mut self) {
        if !self.committed {
            cancel_watch_id(&self.id);
        }
    }
}

fn watch_active(id: &str, token: &CancellationToken) -> bool {
    !token.is_cancelled()
        && watch_lock()
            .as_ref()
            .is_some_and(|watch| watch.id == id && !watch.root.is_cancelled())
}

fn cue_key(cue: &SubtitleCue) -> String {
    format!(
        "{}:{}:{}:{}",
        cue.track_number,
        cue.start.to_bits(),
        cue.end.to_bits(),
        cue.text
    )
}

fn merge_cues(watch: &mut WatchState, cues: Vec<SubtitleCue>) -> Vec<SubtitleCue> {
    let mut accepted = Vec::new();
    for cue in cues {
        let key = cue_key(&cue);
        if watch.cue_keys.contains(&key) {
            continue;
        }
        let bytes = cue.text.len().saturating_mul(2).saturating_add(128);
        watch.cue_keys.insert(key);
        watch.cues.push_back(cue.clone());
        watch.cue_bytes = watch.cue_bytes.saturating_add(bytes);
        accepted.push(cue);
        while watch.cues.len() > MAX_CUES || watch.cue_bytes > MAX_CUE_BYTES {
            if let Some(old) = watch.cues.pop_front() {
                watch.cue_keys.remove(&cue_key(&old));
                watch.cue_bytes = watch
                    .cue_bytes
                    .saturating_sub(old.text.len().saturating_mul(2).saturating_add(128));
            }
        }
    }
    accepted
}

fn merge_timed(watch: &mut WatchState, track_number: u32, cues: Vec<TimedCue>) -> Vec<SubtitleCue> {
    merge_cues(
        watch,
        cues.into_iter()
            .map(|cue| SubtitleCue {
                track_number,
                start: cue.start,
                end: cue.end,
                text: cue.text,
            })
            .collect(),
    )
}

fn emit_stream(window: &Window, id: &str, events: Vec<Value>) {
    if events.is_empty() {
        return;
    }
    let _ = window.emit(STREAM_EVENT, json!({ "id": id, "events": events }));
}

fn emit_tracks(window: &Window, id: &str, token: &CancellationToken, tracks: &[SubtitleTrack]) {
    if watch_active(id, token) {
        emit_stream(
            window,
            id,
            vec![json!({ "type": "tracks", "tracks": tracks })],
        );
    }
}

fn emit_cues(window: &Window, id: &str, token: &CancellationToken, cues: &[SubtitleCue]) {
    for batch in cues.chunks(128) {
        if !watch_active(id, token) {
            return;
        }
        emit_stream(
            window,
            id,
            batch
                .iter()
                .map(|cue| json!({ "type": "cue", "cue": cue }))
                .collect(),
        );
    }
}

fn emit_index(window: &Window, id: &str, token: &CancellationToken) {
    if watch_active(id, token) {
        emit_stream(window, id, vec![json!({ "type": "index" })]);
    }
}

fn finish_operation(id: &str, serial: u64) {
    let mut guard = watch_lock();
    if let Some(watch) = guard.as_mut() {
        if watch.id == id
            && watch
                .operation
                .as_ref()
                .is_some_and(|(value, _)| *value == serial)
        {
            watch.operation = None;
        }
    }
}

struct OperationGuard {
    id: String,
    serial: u64,
}

impl Drop for OperationGuard {
    fn drop(&mut self) {
        finish_operation(&self.id, self.serial);
    }
}

fn source_hint(source: &MediaSource) -> String {
    match source {
        MediaSource::Http(url) => url.path().to_string(),
        MediaSource::File(path) => path.to_string_lossy().into_owned(),
    }
}

fn text_track(kind: SubtitleKind) -> SubtitleTrack {
    SubtitleTrack {
        track_number: 1,
        codec: kind.codec().to_string(),
        language: "und".to_string(),
        label: kind.label().to_string(),
        supported: true,
    }
}

fn configured_torrserver_port(value: &Value) -> Option<u16> {
    let port = match value {
        Value::Number(value) => value.as_u64().and_then(|number| u16::try_from(number).ok()),
        Value::String(value)
            if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            value.parse::<u16>().ok()
        }
        _ => None,
    };
    port.filter(|value| *value != 0)
}

fn media_policy(window: &Window) -> NetworkPolicy {
    let port = crate::store::get_app_setting(window.app_handle(), "tsPort")
        .ok()
        .as_ref()
        .and_then(configured_torrserver_port);
    NetworkPolicy::media_with_port(port)
}

async fn load_text_watch(
    source: &MediaSource,
    token: &CancellationToken,
    policy: &NetworkPolicy,
) -> Result<(SubtitleTrack, Vec<TimedCue>), String> {
    let bytes = match source {
        MediaSource::Http(_) => load_http(&source.argument(), token, policy).await?.body,
        MediaSource::File(path) => load_file(path, token, MAX_SUBTITLE_BYTES).await?,
    };
    if bytes.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
        return Err("URL содержит контейнер EBML без расширения MKV/WebM.".to_string());
    }
    let (kind, cues) = parse_document(&bytes, &source_hint(source))?;
    let track = text_track(kind);
    Ok((track, cues))
}

fn tag<'a>(stream: &'a Value, name: &str) -> Option<&'a str> {
    stream
        .get("tags")
        .and_then(|tags| tags.get(name))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

fn supported_codec(codec: &str) -> bool {
    matches!(codec, "subrip" | "srt" | "ass" | "ssa" | "webvtt" | "text")
}

fn matroska_tracks(streams: &[Value]) -> Vec<SubtitleTrack> {
    streams
        .iter()
        .filter(|stream| {
            stream.get("codec_type").and_then(Value::as_str) == Some("subtitle")
                && stream.get("index").and_then(Value::as_u64).is_some()
        })
        .filter_map(|stream| {
            let index = stream.get("index")?.as_u64()?;
            let codec = stream
                .get("codec_name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            Some(SubtitleTrack {
                track_number: u32::try_from(index).ok()?,
                language: tag(stream, "language").unwrap_or("und").to_string(),
                label: tag(stream, "title")
                    .unwrap_or_else(|| {
                        if codec.is_empty() {
                            "Субтитры"
                        } else {
                            &codec
                        }
                    })
                    .to_string(),
                supported: supported_codec(&codec),
                codec,
            })
        })
        .collect()
}

async fn publish_matroska_cues(
    window: &Window,
    id: &str,
    token: &CancellationToken,
    source: &MediaSource,
    tracks: &[SubtitleTrack],
    start: f64,
    offset: f64,
    policy: &NetworkPolicy,
) {
    for track in tracks.iter().filter(|track| track.supported) {
        if !watch_active(id, token) {
            return;
        }
        let output = match extract_collected(
            source,
            track.track_number,
            start,
            EXTRACTION_WINDOW,
            token,
            policy,
        )
        .await
        {
            Ok(output) => output,
            Err(error) if error.cancelled => return,
            Err(_) => continue,
        };
        let timed = parse_vtt_offset(&output, offset);
        let accepted = {
            let mut guard = watch_lock();
            let Some(watch) = guard.as_mut() else {
                return;
            };
            if watch.id != id {
                return;
            }
            merge_timed(watch, track.track_number, timed)
        };
        emit_cues(window, id, token, &accepted);
    }
}

fn spawn_matroska_operation(
    window: &Window,
    id: &str,
    serial: u64,
    token: CancellationToken,
    source: &MediaSource,
    tracks: Vec<SubtitleTrack>,
    start: f64,
    emit_complete_index: bool,
    policy: NetworkPolicy,
) {
    let window = window.clone();
    let id = id.to_string();
    let source = source.clone();
    let cleanup = OperationGuard {
        id: id.clone(),
        serial,
    };
    tokio::spawn(async move {
        let _cleanup = cleanup;
        let publish = async {
            publish_matroska_cues(
                &window, &id, &token, &source, &tracks, start, start, &policy,
            )
            .await;
            if emit_complete_index {
                emit_index(&window, &id, &token);
            }
        };
        if tokio::time::timeout(Duration::from_secs(120), publish)
            .await
            .is_err()
        {
            token.cancel();
        }
    });
}

fn snapshot(watch: &WatchState) -> Value {
    json!({
        "id": watch.id,
        "tracks": watch.tracks,
        "cues": watch.cues.iter().cloned().collect::<Vec<_>>(),
    })
}

#[tauri::command]
pub async fn subtitles_watch(window: Window, url: String) -> Result<Value, String> {
    let policy = media_policy(&window);
    let source = MediaSource::parse_with_policy(&url, &policy).await?;
    let id = format!("watch-{}", NEXT_WATCH_ID.fetch_add(1, Ordering::Relaxed));
    let root = CancellationToken::new();
    let operation = root.child_token();
    let initial_kind = if source.is_matroska() {
        WatchKind::Matroska
    } else {
        WatchKind::Text
    };
    {
        let mut guard = watch_lock();
        cancel_watch(&mut guard);
        *guard = Some(WatchState {
            id: id.clone(),
            kind: initial_kind,
            source: source.clone(),
            root: root.clone(),
            operation: Some((1, operation.clone())),
            operation_serial: 1,
            tracks: Vec::new(),
            cues: VecDeque::new(),
            cue_keys: HashSet::new(),
            cue_bytes: 0,
        });
    }
    let mut setup = WatchSetupGuard {
        id: id.clone(),
        committed: false,
    };
    let kind = if source.is_matroska() {
        WatchKind::Matroska
    } else if source.is_text() {
        WatchKind::Text
    } else if matches!(&source, MediaSource::Http(_)) {
        if detect_matroska_url(&source.argument(), &operation, &policy).await? {
            WatchKind::Matroska
        } else {
            WatchKind::Text
        }
    } else {
        WatchKind::Text
    };
    if !watch_active(&id, &operation) {
        return Err("Запрос субтитров отменён.".to_string());
    }
    if kind == WatchKind::Matroska {
        tools::ensure_matroska_tools().map_err(|error| error.message)?;
    }
    {
        let mut guard = watch_lock();
        let watch = guard
            .as_mut()
            .filter(|watch| watch.id == id)
            .ok_or_else(|| "Запрос субтитров отменён.".to_string())?;
        watch.kind = kind;
    }
    if kind == WatchKind::Text {
        let (track, cues) = load_text_watch(&source, &operation, &policy).await?;
        if !watch_active(&id, &operation) {
            return Err("Запрос субтитров отменён.".to_string());
        }
        let accepted = {
            let mut guard = watch_lock();
            let watch = guard
                .as_mut()
                .filter(|watch| watch.id == id)
                .ok_or_else(|| "Запрос субтитров отменён.".to_string())?;
            watch.tracks = vec![track.clone()];
            merge_timed(watch, 1, cues)
        };
        finish_operation(&id, 1);
        emit_tracks(&window, &id, &operation, std::slice::from_ref(&track));
        emit_cues(&window, &id, &operation, &accepted);
        emit_index(&window, &id, &operation);
    } else {
        let streams = match tokio::time::timeout(
            Duration::from_secs(120),
            probe(&source, &operation, &policy),
        )
        .await
        {
            Ok(Ok(streams)) => streams,
            Ok(Err(error)) => {
                return Err(if error.cancelled {
                    "Запрос субтитров отменён.".to_string()
                } else {
                    error.message
                });
            }
            Err(_) => {
                operation.cancel();
                return Err("Субтитры не загрузились вовремя.".to_string());
            }
        };
        if !watch_active(&id, &operation) {
            return Err("Запрос субтитров отменён.".to_string());
        }
        let tracks = matroska_tracks(&streams);
        {
            let mut guard = watch_lock();
            let watch = guard
                .as_mut()
                .filter(|watch| watch.id == id)
                .ok_or_else(|| "Запрос субтитров отменён.".to_string())?;
            watch.tracks = tracks.clone();
        }
        emit_tracks(&window, &id, &operation, &tracks);
        spawn_matroska_operation(
            &window, &id, 1, operation, &source, tracks, 0.0, true, policy,
        );
    }
    setup.committed = true;
    let guard = watch_lock();
    let watch = guard
        .as_ref()
        .filter(|watch| watch.id == id)
        .ok_or_else(|| "Запрос субтитров отменён.".to_string())?;
    Ok(snapshot(watch))
}

#[tauri::command]
pub async fn subtitles_unwatch(_window: Window) -> Result<Value, String> {
    let mut guard = watch_lock();
    cancel_watch(&mut guard);
    Ok(Value::Null)
}

#[tauri::command]
pub async fn subtitles_seek(window: Window, time: f64) -> Result<Value, String> {
    if !time.is_finite() || !(0.0..=MAX_SEEK_TIME).contains(&time) {
        return Err("Некорректное время перемотки.".to_string());
    }
    let (id, source, root, serial, operation, tracks, active) = {
        let mut guard = watch_lock();
        let Some(watch) = guard.as_mut() else {
            return Ok(Value::Null);
        };
        // attachStream asks for a seek as soon as watch() resolves. Do not
        // cancel metadata discovery before the first tracks event arrives.
        if watch.tracks.is_empty() {
            return Ok(Value::Null);
        }
        if let Some((_, previous)) = watch.operation.take() {
            previous.cancel();
        }
        watch.operation_serial = watch.operation_serial.wrapping_add(1);
        let serial = watch.operation_serial;
        let active: Vec<SubtitleCue> = watch
            .cues
            .iter()
            .filter(|cue| cue.start <= time && cue.end > time)
            .cloned()
            .collect();
        let operation = (watch.kind == WatchKind::Matroska).then(|| watch.root.child_token());
        if let Some(token) = &operation {
            watch.operation = Some((serial, token.clone()));
        }
        (
            watch.id.clone(),
            watch.source.clone(),
            watch.root.clone(),
            serial,
            operation,
            watch.tracks.clone(),
            active,
        )
    };
    let Some(operation) = operation else {
        let token = root.child_token();
        emit_cues(&window, &id, &token, &active);
        return Ok(Value::Null);
    };
    emit_cues(&window, &id, &operation, &active);
    let start = (time.floor() - 10.0).max(0.0).min(MAX_SEEK_TIME);
    spawn_matroska_operation(
        &window,
        &id,
        serial,
        operation,
        &source,
        tracks,
        start,
        false,
        media_policy(&window),
    );
    Ok(Value::Null)
}

fn register_job(id: &str, token: CancellationToken) -> Result<u64, String> {
    let mut jobs = jobs_lock();
    if jobs.contains_key(id) {
        return Err("Запрос субтитров с таким ID уже выполняется.".to_string());
    }
    let serial = NEXT_JOB_ID.fetch_add(1, Ordering::Relaxed);
    jobs.insert(id.to_string(), ActiveJob { serial, token });
    Ok(serial)
}

fn finish_job(id: &str, serial: u64) {
    let mut jobs = jobs_lock();
    if jobs.get(id).is_some_and(|job| job.serial == serial) {
        jobs.remove(id);
    }
}

struct JobGuard {
    id: String,
    serial: u64,
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        finish_job(&self.id, self.serial);
    }
}

fn tool_failure(error: ToolError, start: Option<f64>) -> Value {
    let mut result = json!({
        "success": false,
        "cancelled": error.cancelled,
        "message": if error.cancelled { String::new() } else { error.message },
    });
    if let Some(start) = start {
        result["start"] = json!(start);
        result["end"] = json!(start + EXTRACTION_WINDOW);
    }
    result
}

#[tauri::command]
pub async fn subtitles_probe(window: Window, request: Value) -> Result<Value, String> {
    let policy = media_policy(&window);
    let request = ExtractionRequest::parse_with_policy(&request, false, &policy).await?;
    let token = CancellationToken::new();
    let serial = register_job(&request.id, token.clone())?;
    let cleanup = JobGuard {
        id: request.id.clone(),
        serial,
    };
    let task = tokio::spawn(async move {
        let _cleanup = cleanup;
        match probe(&request.source, &token, &policy).await {
            Ok(streams) => json!({ "success": true, "streams": streams }),
            Err(error) => tool_failure(error, None),
        }
    });
    task.await
        .map_err(|_| "Обработка субтитров завершилась неожиданно.".to_string())
}

#[tauri::command]
pub async fn subtitles_extract(window: Window, request: Value) -> Result<Value, String> {
    let policy = media_policy(&window);
    let request = ExtractionRequest::parse_with_policy(&request, true, &policy).await?;
    let token = CancellationToken::new();
    let serial = register_job(&request.id, token.clone())?;
    let id = request.id.clone();
    let cleanup = JobGuard {
        id: id.clone(),
        serial,
    };
    let start = request.start;
    let task_window = window.clone();
    let task = tokio::spawn(async move {
        let _cleanup = cleanup;
        match tools::extract(&request, &token, &policy, |text| {
            if !token.is_cancelled() {
                let _ = task_window.emit(DATA_EVENT, json!({ "id": id.clone(), "text": text }));
            }
        })
        .await
        {
            Ok(()) => json!({
                "success": true,
                "cancelled": false,
                "start": start,
                "end": start + EXTRACTION_WINDOW,
                "message": "",
            }),
            Err(error) => tool_failure(error, Some(start)),
        }
    });
    task.await
        .map_err(|_| "Обработка субтитров завершилась неожиданно.".to_string())
}

#[tauri::command]
pub async fn subtitles_cancel(_window: Window, id: Option<String>) -> Result<Value, String> {
    if let Some(id) = id.as_deref() {
        if id.len() > 96 {
            return Err("Некорректный ID запроса субтитров.".to_string());
        }
        let mut watch = watch_lock();
        if watch.as_ref().is_some_and(|state| state.id == id) {
            cancel_watch(&mut watch);
        }
        drop(watch);
        let mut jobs = jobs_lock();
        if let Some(job) = jobs.remove(id) {
            job.token.cancel();
        }
    } else {
        let mut watch = watch_lock();
        cancel_watch(&mut watch);
        drop(watch);
        let mut jobs = jobs_lock();
        for (_, job) in jobs.drain() {
            job.token.cancel();
        }
    }
    Ok(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    static TEST_WATCH_LOCK: Mutex<()> = Mutex::new(());

    fn test_watch(id: &str) -> WatchState {
        let root = CancellationToken::new();
        WatchState {
            id: id.to_string(),
            kind: WatchKind::Text,
            source: MediaSource::File(PathBuf::from("test.srt")),
            root: root.clone(),
            operation: Some((1, root.child_token())),
            operation_serial: 1,
            tracks: Vec::new(),
            cues: VecDeque::new(),
            cue_keys: HashSet::new(),
            cue_bytes: 0,
        }
    }

    #[test]
    fn configured_port_accepts_legacy_string_and_number_settings_without_trusting_invalid_values() {
        assert_eq!(configured_torrserver_port(&json!(9100)), Some(9100));
        assert_eq!(configured_torrserver_port(&json!("9100")), Some(9100));
        for invalid in [
            json!(0),
            json!(-1),
            json!(70000),
            json!("8090;cmd"),
            json!(""),
            json!(null),
        ] {
            assert_eq!(configured_torrserver_port(&invalid), None);
        }
    }

    #[test]
    fn unwatch_cancels_both_loading_and_seek_operations() {
        let _test_lock = TEST_WATCH_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut guard = watch_lock();
        cancel_watch(&mut guard);
        let watch = test_watch("watch-test");
        let root = watch.root.clone();
        let operation = watch.operation.as_ref().unwrap().1.clone();
        *guard = Some(watch);
        drop(guard);
        let mut guard = watch_lock();
        cancel_watch(&mut guard);
        assert!(root.is_cancelled());
        assert!(operation.is_cancelled());
        assert!(guard.is_none());
    }

    #[test]
    fn setup_cleanup_cannot_cancel_a_replacement_watch() {
        let _test_lock = TEST_WATCH_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let replacement = test_watch("replacement-watch");
        let root = replacement.root.clone();
        *watch_lock() = Some(replacement);
        let obsolete = WatchSetupGuard {
            id: "obsolete-watch".to_string(),
            committed: false,
        };
        drop(obsolete);
        assert!(!root.is_cancelled());
        assert!(watch_active("replacement-watch", &root));
        cancel_watch_id("replacement-watch");
    }

    #[test]
    fn operation_cleanup_preserves_a_newer_serial() {
        let _test_lock = TEST_WATCH_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut watch = test_watch("serial-watch");
        let newer = watch.root.child_token();
        watch.operation = Some((2, newer.clone()));
        *watch_lock() = Some(watch);
        let obsolete = OperationGuard {
            id: "serial-watch".to_string(),
            serial: 1,
        };
        drop(obsolete);
        let guard = watch_lock();
        let watch = guard.as_ref().unwrap();
        assert!(watch
            .operation
            .as_ref()
            .is_some_and(|(serial, _)| *serial == 2));
        assert!(!newer.is_cancelled());
        drop(guard);
        cancel_watch_id("serial-watch");
    }

    #[test]
    fn cue_merge_deduplicates_and_enforces_the_advertised_window() {
        let mut watch = test_watch("cue-window");
        let cue = SubtitleCue {
            track_number: 1,
            start: 1.0,
            end: 2.0,
            text: "same cue".to_string(),
        };
        assert_eq!(merge_cues(&mut watch, vec![cue.clone(), cue]).len(), 1);
        for index in 0..=MAX_CUES {
            merge_cues(
                &mut watch,
                vec![SubtitleCue {
                    track_number: 1,
                    start: index as f64,
                    end: index as f64 + 0.5,
                    text: format!("cue {index}"),
                }],
            );
        }
        assert_eq!(watch.cues.len(), MAX_CUES);
        assert!(watch.cue_bytes <= MAX_CUE_BYTES);
        assert_eq!(watch.cues.front().unwrap().start, 1.0);
        assert_eq!(watch.cue_keys.len(), MAX_CUES);
    }

    #[tokio::test]
    async fn job_cleanup_runs_when_a_worker_panics() {
        let id = format!("panic-test-{}", NEXT_JOB_ID.fetch_add(1, Ordering::Relaxed));
        let serial = register_job(&id, CancellationToken::new()).unwrap();
        let cleanup = JobGuard {
            id: id.clone(),
            serial,
        };
        let worker = tokio::spawn(async move {
            let _cleanup = cleanup;
            panic!("intentional worker cleanup test");
        });
        assert!(worker.await.is_err());
        assert!(!jobs_lock().contains_key(&id));
    }

    #[test]
    fn cancellation_by_job_id_removes_and_cancels_the_registration() {
        let id = format!(
            "cancel-test-{}",
            NEXT_JOB_ID.fetch_add(1, Ordering::Relaxed)
        );
        let token = CancellationToken::new();
        let serial = register_job(&id, token.clone()).unwrap();
        let job = jobs_lock().remove(&id).unwrap();
        assert_eq!(job.serial, serial);
        job.token.cancel();
        assert!(token.is_cancelled());
        assert!(!jobs_lock().contains_key(&id));
    }
}
