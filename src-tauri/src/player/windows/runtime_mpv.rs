//! Production Windows native backend: one libmpv owner, one Win32 pump.
//!
//! HTTP headers are handled by the existing loopback HeaderProxy. Media,
//! embedded tracks, and external subtitles are decoded/rendered by the bundled
//! libmpv/FFmpeg DLL in the native VideoWindow; no WebView playback is created.

#[path = "runtime/proxy.rs"]
mod proxy;

use super::mpv::{
    self, Mpv, END_FILE_REASON_EOF, END_FILE_REASON_ERROR, EVENT_END_FILE, EVENT_FILE_LOADED,
    EVENT_LOG_MESSAGE, EVENT_PLAYBACK_RESTART, EVENT_PROPERTY_CHANGE, EVENT_SHUTDOWN,
    EVENT_START_FILE, EVENT_VIDEO_RECONFIG, FORMAT_DOUBLE, FORMAT_FLAG, FORMAT_NODE, FORMAT_STRING,
};
use super::protocol::{self, HttpHeaders, PlayRequest, Rect, TrackRequest};
use super::subtitles::{self, LoadedSubtitle};
use super::tracks::{self, TrackInfo, TrackKind};
use super::window::{owner_sync_interval, VideoWindow};
use proxy::HeaderProxy;
use serde_json::{json, Map, Value};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};
use tempfile::TempDir;
use url::Url;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
};

const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(20);
const EVENT_POLL_INTERVAL: f64 = 0.016;
const TIMEUPDATE_INTERVAL: Duration = Duration::from_millis(120);
const BACKEND: &str = "windows-libmpv";
const LIBMPV_DLL: &str = "libmpv-2.dll";
const MAX_CANCELLED_PLAYS: usize = 128;

type Response = Result<Value, String>;
type ResponseSender = Sender<Response>;

static RUNTIME: OnceLock<Mutex<Option<PlayerHandle>>> = OnceLock::new();
static PENDING_CANCEL: OnceLock<Mutex<Option<Arc<AtomicBool>>>> = OnceLock::new();
static CANCELLED_PLAYS: OnceLock<Mutex<CancelledPlays>> = OnceLock::new();
static OPERATION_LOCK: Mutex<()> = Mutex::new(());

#[derive(Default)]
struct CancelledPlays(VecDeque<String>);

impl CancelledPlays {
    fn remember(&mut self, id: &str) {
        if !self.0.iter().any(|current| current == id) {
            self.0.push_back(id.to_owned());
        }
        while self.0.len() > MAX_CANCELLED_PLAYS {
            self.0.pop_front();
        }
    }

    fn contains(&self, id: &str) -> bool {
        self.0.iter().any(|current| current == id)
    }
}

struct PendingPlayGuard {
    cancel: Arc<AtomicBool>,
    armed: bool,
}

impl PendingPlayGuard {
    fn new(cancel: Arc<AtomicBool>, request_id: Option<&str>) -> Result<Self, String> {
        let mut pending = pending_cancel_lock();
        if request_id.is_some_and(|id| cancelled_play_lock().contains(id)) {
            return Err("native player play cancelled before startup".into());
        }
        *pending = Some(cancel.clone());
        Ok(Self {
            cancel,
            armed: true,
        })
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }

    fn disarm(&mut self) {
        if !self.armed {
            return;
        }
        let mut pending = pending_cancel_lock();
        if pending
            .as_ref()
            .is_some_and(|cancel| Arc::ptr_eq(cancel, &self.cancel))
        {
            pending.take();
        }
        self.armed = false;
    }
}

impl Drop for PendingPlayGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut pending = pending_cancel_lock();
        if pending
            .as_ref()
            .is_some_and(|cancel| Arc::ptr_eq(cancel, &self.cancel))
        {
            pending.take();
        }
    }
}

struct PlayerHandle {
    tx: Sender<WorkerCommand>,
    join: Option<JoinHandle<()>>,
    window_label: String,
    cancel: Arc<AtomicBool>,
}

impl PlayerHandle {
    fn sender(&self) -> Sender<WorkerCommand> {
        self.tx.clone()
    }
}

enum WorkerCommand {
    Play(PreparedPlay, ResponseSender),
    Action(String, Map<String, Value>, ResponseSender),
    Status(ResponseSender),
    Stop(ResponseSender),
}

pub fn play(app: AppHandle, request: PlayRequest) -> Response {
    let _operation = operation_lock();
    reject_cancelled_play(request.request_id.as_deref())?;
    let label = request.window_label.clone();
    let existing = runtime_snapshot();

    if let Some((_, current_label, finished)) = existing {
        if current_label == label && !finished {
            let cancel = Arc::new(AtomicBool::new(false));
            let reusable = {
                let mut runtime = runtime_lock();
                match runtime.as_mut() {
                    Some(handle) if handle.window_label == label => {
                        handle.cancel = cancel.clone();
                        true
                    }
                    _ => false,
                }
            };
            if !reusable {
                return Err("native player play cancelled before startup".into());
            }
            let prepared = prepare_play(request, cancel.clone())?;
            let (response_tx, response_rx) = response_channel();
            let sent = {
                let runtime = runtime_lock();
                match runtime.as_ref() {
                    Some(handle) if handle.window_label == label => handle
                        .tx
                        .send(WorkerCommand::Play(prepared, response_tx))
                        .map_err(|error| {
                            format!("native player worker stopped before load: {error}")
                        }),
                    _ => Err("native player play cancelled before load".into()),
                }
            };
            if sent.is_err() {
                if let Some(old) = runtime_lock().take() {
                    let _ = stop_handle(old);
                }
                return Err(sent
                    .err()
                    .unwrap_or_else(|| "native player play cancelled".into())
                    .to_string());
            }
            let result = receive(response_rx, "play");
            if result.is_err() {
                if let Some(old) = runtime_lock().take() {
                    let _ = stop_handle(old);
                }
            }
            return result;
        }
        let old = runtime_lock().take();
        if let Some(old) = old {
            let _ = stop_handle(old);
        }
    }

    let cancel = Arc::new(AtomicBool::new(false));
    let mut pending_play = PendingPlayGuard::new(cancel.clone(), request.request_id.as_deref())?;
    let dll = find_libmpv(&app)?;
    if pending_play.cancelled() {
        return Err("native player play cancelled before startup".into());
    }
    let worker_cancel = cancel.clone();
    let (tx, rx) = mpsc::channel::<WorkerCommand>();
    let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
    let worker_app = app.clone();
    let worker_label = label.clone();
    let join = thread::Builder::new()
        .name(format!("lampa-libmpv-{worker_label}"))
        .spawn(move || {
            let result = (|| -> Result<(), String> {
                let mut worker = Worker::new(
                    worker_app,
                    &worker_label,
                    &dll,
                    request.rect,
                    request.fullscreen,
                    worker_cancel,
                )?;
                ready_tx
                    .send(Ok(()))
                    .map_err(|_| "native player stopped during startup".to_string())?;
                worker.run(rx);
                Ok(())
            })();
            if let Err(error) = result {
                let _ = ready_tx.send(Err(error));
            }
        })
        .map_err(|error| format!("cannot start libmpv player thread: {error}"))?;

    let startup_deadline = Instant::now() + STARTUP_TIMEOUT;
    let ready = loop {
        if pending_play.cancelled() {
            let (response_tx, _response_rx) = response_channel();
            let _ = tx.send(WorkerCommand::Stop(response_tx));
            return Err("native player play cancelled during startup".into());
        }
        let now = Instant::now();
        if now >= startup_deadline {
            cancel.store(true, Ordering::Release);
            let (response_tx, _response_rx) = response_channel();
            let _ = tx.send(WorkerCommand::Stop(response_tx));
            return Err("native libmpv player startup timed out".into());
        }
        match ready_rx.recv_timeout((startup_deadline - now).min(Duration::from_millis(50))) {
            Ok(result) => break result,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err("native libmpv worker stopped during startup".into())
            }
        }
    };
    match ready {
        Ok(()) => {}
        Err(error) => return Err(error),
    }
    if pending_play.cancelled() {
        let (response_tx, _response_rx) = response_channel();
        let _ = tx.send(WorkerCommand::Stop(response_tx));
        if join.join().is_err() {
            return Err("native libmpv worker panicked during cancelled startup".into());
        }
        return Err("native player play cancelled during startup".into());
    }

    {
        let mut runtime = runtime_lock();
        *runtime = Some(PlayerHandle {
            tx: tx.clone(),
            join: Some(join),
            window_label: label.clone(),
            cancel: cancel.clone(),
        });
        pending_play.disarm();
    }
    let prepared = match prepare_play(request, cancel.clone()) {
        Ok(prepared) => prepared,
        Err(error) => {
            if let Some(handle) = runtime_lock().take() {
                let _ = stop_handle(handle);
            }
            return Err(error);
        }
    };
    let (response_tx, response_rx) = response_channel();
    let sent = {
        let runtime = runtime_lock();
        match runtime.as_ref() {
            Some(handle) if handle.window_label == label => handle
                .tx
                .send(WorkerCommand::Play(prepared, response_tx))
                .map_err(|error| format!("native player worker stopped before load: {error}")),
            _ => Err("native player play cancelled before load".into()),
        }
    };
    if sent.is_err() {
        if let Some(handle) = runtime_lock().take() {
            let _ = stop_handle(handle);
        }
        return Err(sent
            .err()
            .unwrap_or_else(|| "native player play cancelled".into())
            .to_string());
    }
    let result = receive(response_rx, "play");
    if result.is_err() {
        if let Some(handle) = runtime_lock().take() {
            let _ = stop_handle(handle);
        }
    }
    result
}

pub fn command(
    _app: AppHandle,
    expected_session: Option<String>,
    request_id: Option<String>,
    action: String,
    params: Map<String, Value>,
) -> Response {
    if action == "stop" {
        let cancel = {
            let mut pending = pending_cancel_lock();
            if let Some(id) = request_id.as_deref() {
                cancelled_play_lock().remember(id);
            }
            pending.take()
        };
        if let Some(cancel) = cancel {
            cancel.store(true, Ordering::Release);
        }
        let handle = runtime_lock().take();
        return match handle {
            Some(handle) => stop_handle(handle),
            None => Ok(json!({
                "sessionId": null,
                "state": "idle",
                "paused": true,
                "action": "stop",
                "stopped": true,
                "backend": "none"
            })),
        };
    }
    let _operation = operation_lock();
    let current = expected_session.as_ref().and_then(|_| {
        runtime_snapshot().and_then(|(tx, _, _)| {
            let (response_tx, response_rx) = response_channel();
            tx.send(WorkerCommand::Status(response_tx)).ok()?;
            receive(response_rx, "session validation")
                .ok()
                .and_then(|status| {
                    status
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned)
                })
        })
    });
    if let Some(expected) = expected_session.as_deref() {
        match current {
            Some(current) if current == expected => {}
            Some(_) => return Err("ERR_STALE_SESSION: player session has changed".into()),
            None => {
                return Err(format!(
                    "ERR_STALE_SESSION: native session {expected} is not active"
                ))
            }
        }
    }
    let tx = runtime_snapshot()
        .map(|(tx, _, _)| tx)
        .ok_or_else(|| "ERR_NO_SESSION: there is no active native player".to_string())?;
    let (response_tx, response_rx) = response_channel();
    tx.send(WorkerCommand::Action(action, params, response_tx))
        .map_err(|_| "ERR_PLAYER_STOPPED: native libmpv worker is unavailable".to_string())?;
    receive(response_rx, "command")
}

pub fn status(_app: AppHandle, expected_session: Option<String>) -> Response {
    let tx = runtime_snapshot().map(|(tx, _, _)| tx);
    let Some(tx) = tx else {
        if expected_session.is_some() {
            return Err("ERR_NO_SESSION: there is no active native player".into());
        }
        return Ok(idle_status());
    };
    let (response_tx, response_rx) = response_channel();
    tx.send(WorkerCommand::Status(response_tx))
        .map_err(|_| "ERR_PLAYER_STOPPED: native libmpv worker is unavailable".to_string())?;
    let mut result = receive(response_rx, "status")?;
    if let Some(expected) = expected_session {
        let current = result
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| "ERR_NO_SESSION: native player has no active session".to_string())?;
        if current != expected {
            return Err("ERR_STALE_SESSION: player session has changed".into());
        }
    }
    if let Some(object) = result.as_object_mut() {
        object.insert("stale".into(), Value::Bool(false));
    }
    Ok(result)
}

/// Load the actual bundled DLL and inspect its FFmpeg decoder list. A missing
/// or ABI-incompatible DLL is an explicit error, never a guessed capability.
pub fn capabilities(app: AppHandle) -> Response {
    let dll = find_libmpv(&app)?;
    let mut mpv = probe_mpv(&dll)?;
    let version = mpv.get_string("mpv-version");
    let ffmpeg_version = mpv.get_string("ffmpeg-version");
    let decoder_list = mpv
        .get("decoder-list")
        .and_then(|value| value.as_array().cloned())
        .ok_or_else(|| "ERR_LIBMPV_CAPABILITIES: cannot read libmpv decoder-list".to_string())?;
    let result = capabilities_data(version.as_deref(), ffmpeg_version.as_deref(), &decoder_list);
    mpv.destroy();
    Ok(result)
}

fn probe_mpv(dll: &Path) -> Result<Mpv, String> {
    let mpv = Mpv::load(dll)?;
    for (name, value) in [
        ("config", "no"),
        ("load-scripts", "no"),
        ("ytdl", "no"),
        ("idle", "yes"),
        ("vo", "null"),
        ("ao", "null"),
    ] {
        mpv.option(name, value)?;
    }
    mpv.initialize()?;
    Ok(mpv)
}

const CODECS: &[(&str, &str)] = &[
    ("dts", "audio/dts"),
    ("dts-hd", "audio/dts-hd"),
    ("truehd", "audio/truehd"),
    ("ac3", "audio/ac3"),
    ("eac3", "audio/eac3"),
    ("aac", "audio/mp4; codecs=\"mp4a.40.2\""),
    ("mp3", "audio/mpeg"),
    ("flac", "audio/flac"),
    ("opus", "audio/ogg; codecs=\"opus\""),
    ("vorbis", "audio/ogg; codecs=\"vorbis\""),
    ("pcm", "audio/pcm"),
    ("h264", "video/mp4; codecs=\"avc1.42E01E\""),
    ("hevc", "video/mp4; codecs=\"hvc1\""),
    ("av1", "video/mp4; codecs=\"av01\""),
    ("vp9", "video/webm; codecs=\"vp9\""),
    ("mpeg4", "video/mp4; codecs=\"mp4v.20.8\""),
    ("mpeg2video", "video/mpeg"),
];

fn capabilities_data(
    version: Option<&str>,
    ffmpeg_version: Option<&str>,
    decoder_list: &[Value],
) -> Value {
    let mut codecs = Map::new();
    let mut all_supported = true;
    for (name, mime) in CODECS {
        let matching = decoder_list
            .iter()
            .filter(|entry| {
                entry
                    .get("codec")
                    .and_then(Value::as_str)
                    .is_some_and(|codec| codec_matches(name, codec))
            })
            .collect::<Vec<_>>();
        // mpv exposes one decoder name per entry in `driver` (not `drivers`).
        // Names such as dca/truehd are FFmpeg's actual libavcodec decoder
        // names; `ffmpeg-version` confirms that this is an FFmpeg-linked build.
        let drivers = matching
            .iter()
            .filter_map(|entry| entry.get("driver").and_then(Value::as_str))
            .filter(|driver| !driver.is_empty())
            .map(ToOwned::to_owned)
            .collect::<Vec<_>>();
        let software = ffmpeg_version.is_some_and(|value| !value.trim().is_empty())
            && drivers.iter().any(|driver| is_software_driver(driver));
        if !software {
            all_supported = false;
        }
        let description = matching
            .iter()
            .find_map(|entry| entry.get("description").and_then(Value::as_str));
        let decoder = drivers
            .iter()
            .find(|driver| is_software_driver(driver))
            .map(|driver| Value::String(driver.clone()))
            .unwrap_or(Value::Null);
        codecs.insert(
            (*name).to_string(),
            json!({
                "mime": mime,
                "supported": software,
                "softwareDecode": software,
                "decoder": decoder,
                "description": description,
            }),
        );
    }
    let ffmpeg_software = codecs
        .values()
        .any(|codec| codec.get("softwareDecode").and_then(Value::as_bool) == Some(true));
    json!({
        "available": true,
        "supported": all_supported,
        "native": true,
        "platform": "windows",
        "source": BACKEND,
        "backend": BACKEND,
        "libmpvVersion": version,
        "ffmpegVersion": ffmpeg_version,
        "decoderProbe": "libmpv decoder-list",
        "softwareDecode": ffmpeg_software,
        "commands": [
            "play", "pause", "resume", "stop", "seek", "volume", "mute", "speed",
            "fullscreen", "rect", "audio_track", "subtitle_track", "subtitle"
        ],
        "events": [
            "timeupdate", "durationchange", "ended", "error", "tracks", "subtitle",
            "ready", "fullscreen"
        ],
        "headers": true,
        "httpRange": true,
        "nativeWindow": true,
        "embeddedTracks": true,
        "externalSubtitles": ["srt", "webvtt"],
        "codecs": codecs,
    })
}

fn codec_matches(requested: &str, actual: &str) -> bool {
    if requested.eq_ignore_ascii_case(actual) {
        return true;
    }
    // FFmpeg exposes DTS-HD MA through the same `dca` decoder as the DTS
    // core, and PCM variants use names such as pcm_s16le.
    (requested == "dts-hd" && actual.eq_ignore_ascii_case("dts"))
        || (requested == "pcm" && actual.to_ascii_lowercase().starts_with("pcm_"))
}

fn is_software_driver(driver: &str) -> bool {
    let driver = driver.to_ascii_lowercase();
    ![
        "d3d11",
        "dxva",
        "vaapi",
        "vdpau",
        "cuda",
        "nvdec",
        "qsv",
        "amf",
        "videotoolbox",
        "vulkan",
        "rkmpp",
        "mediacodec",
        "crystalhd",
        "spdif",
    ]
    .iter()
    .any(|hardware| driver.contains(hardware))
}

fn idle_status() -> Value {
    json!({
        "sessionId": null,
        "backend": "none",
        "source": "none",
        "state": "idle",
        "currentTime": 0,
        "duration": null,
        "paused": true,
        "ready": false,
        "fullscreen": false,
        "volume": 1,
        "muted": false,
        "playbackRate": 1,
        "audioOutput": null,
        "url": "",
        "title": "",
        "rect": null,
        "tracks": [],
        "audio": [],
        "video": [],
        "subtitles": [],
        "stale": false,
    })
}

fn response_channel() -> (ResponseSender, Receiver<Response>) {
    mpsc::channel()
}

fn receive(rx: Receiver<Response>, operation: &str) -> Response {
    rx.recv_timeout(RESPONSE_TIMEOUT)
        .map_err(|error| match error {
            RecvTimeoutError::Timeout => format!("native player {operation} timed out"),
            RecvTimeoutError::Disconnected => {
                format!("native player {operation} worker stopped")
            }
        })?
}

fn stop_handle(mut handle: PlayerHandle) -> Response {
    handle.cancel.store(true, Ordering::Release);
    let (response_tx, response_rx) = response_channel();
    let response = if handle.tx.send(WorkerCommand::Stop(response_tx)).is_ok() {
        receive(response_rx, "stop")
    } else {
        Err("native player worker stopped before shutdown".into())
    };
    if response.is_ok() || handle.join.as_ref().is_some_and(JoinHandle::is_finished) {
        if let Some(join) = handle.join.take() {
            if join.join().is_err() {
                return Err("native player worker panicked during shutdown".into());
            }
        }
    }
    response
}

fn runtime_snapshot() -> Option<(Sender<WorkerCommand>, String, bool)> {
    let finished = runtime_lock()
        .as_ref()
        .is_some_and(|handle| handle.join.as_ref().is_some_and(JoinHandle::is_finished));
    if finished {
        let dead = runtime_lock().take();
        drop(dead);
    }
    runtime_lock()
        .as_ref()
        .map(|handle| (handle.sender(), handle.window_label.clone(), false))
}

fn runtime_lock() -> MutexGuard<'static, Option<PlayerHandle>> {
    RUNTIME
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn pending_cancel_lock() -> MutexGuard<'static, Option<Arc<AtomicBool>>> {
    PENDING_CANCEL
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn cancelled_play_lock() -> MutexGuard<'static, CancelledPlays> {
    CANCELLED_PLAYS
        .get_or_init(|| Mutex::new(CancelledPlays::default()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn reject_cancelled_play(request_id: Option<&str>) -> Response {
    if request_id.is_some_and(|id| cancelled_play_lock().contains(id)) {
        return Err("native player play cancelled before startup".into());
    }
    Ok(Value::Null)
}

fn operation_lock() -> MutexGuard<'static, ()> {
    OPERATION_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn find_libmpv(app: &AppHandle) -> Result<PathBuf, String> {
    let mut candidates = Vec::new();
    if let Some(configured) = std::env::var_os("LAMPA_LIBMPV") {
        let configured = PathBuf::from(configured);
        if configured.is_dir() {
            push_dll_candidate(&mut candidates, configured.join(LIBMPV_DLL));
        } else {
            push_dll_candidate(&mut candidates, configured);
        }
    }
    if let Ok(executable) = std::env::current_exe() {
        if let Some(directory) = executable.parent() {
            push_dll_candidate(&mut candidates, directory.join(LIBMPV_DLL));
            push_dll_candidate(
                &mut candidates,
                directory.join("resources").join(LIBMPV_DLL),
            );
        }
    }
    if let Ok(resources) = app.path().resource_dir() {
        push_dll_candidate(&mut candidates, resources.join(LIBMPV_DLL));
        push_dll_candidate(
            &mut candidates,
            resources.join("resources").join(LIBMPV_DLL),
        );
    }
    #[cfg(debug_assertions)]
    {
        let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        push_dll_candidate(&mut candidates, manifest.join("resources").join(LIBMPV_DLL));
        for ancestor in manifest.ancestors().skip(1).take(6) {
            push_dll_candidate(&mut candidates, ancestor.join("resources").join(LIBMPV_DLL));
        }
    }
    for candidate in &candidates {
        if candidate.is_file() {
            return Ok(candidate.clone());
        }
    }
    let searched = candidates
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join("; ");
    Err(format!(
        "ERR_LIBMPV_UNAVAILABLE: cannot find {LIBMPV_DLL}; searched: {searched}. Set LAMPA_LIBMPV to the DLL or its directory."
    ))
}

fn push_dll_candidate(candidates: &mut Vec<PathBuf>, candidate: PathBuf) {
    if !candidates.contains(&candidate) {
        candidates.push(candidate);
    }
}

#[derive(Debug)]
struct SessionGuard {
    generation: u64,
    expected_playlist_id: Option<u64>,
    started: bool,
    file_loaded: bool,
    stopped: bool,
}

impl SessionGuard {
    fn new() -> Self {
        Self {
            generation: 0,
            expected_playlist_id: None,
            started: false,
            file_loaded: false,
            stopped: false,
        }
    }

    fn begin(&mut self, playlist_id: u64) {
        self.generation = self.generation.wrapping_add(1);
        self.expected_playlist_id = Some(playlist_id);
        self.started = false;
        self.file_loaded = false;
        self.stopped = false;
    }

    fn accepts(&self, event: &mpv::Event) -> bool {
        if self.stopped {
            return false;
        }
        match event.id {
            EVENT_START_FILE => {
                !self.started
                    && self.expected_playlist_id.is_some()
                    && event.start_file_id == self.expected_playlist_id
            }
            EVENT_END_FILE => {
                self.started
                    && event
                        .end_file
                        .is_some_and(|end| Some(end.playlist_entry_id) == self.expected_playlist_id)
            }
            EVENT_FILE_LOADED => self.started && !self.file_loaded,
            EVENT_PROPERTY_CHANGE | EVENT_VIDEO_RECONFIG | EVENT_PLAYBACK_RESTART => {
                self.file_loaded
            }
            EVENT_LOG_MESSAGE | EVENT_SHUTDOWN => true,
            _ => false,
        }
    }

    fn mark_started(&mut self) {
        self.started = true;
    }

    fn mark_file_loaded(&mut self) {
        self.file_loaded = true;
    }

    fn stop(&mut self) {
        self.stopped = true;
    }
}

struct ExternalSubtitleState {
    subtitle: LoadedSubtitle,
    mpv_id: Option<u32>,
}

struct PreparedPlay {
    request: PlayRequest,
    subtitle_temp: Option<TempDir>,
    external_subtitles: Vec<ExternalSubtitleState>,
    cancel: Arc<AtomicBool>,
}

fn prepare_play(request: PlayRequest, cancel: Arc<AtomicBool>) -> Result<PreparedPlay, String> {
    let deadline = Instant::now() + subtitles::DEFAULT_DOWNLOAD_TIMEOUT;
    let temp = if request.subtitles.is_empty() {
        None
    } else {
        Some(
            tempfile::Builder::new()
                .prefix("lampa-native-subtitles-")
                .tempdir()
                .map_err(|error| format!("cannot create subtitle TempDir: {error}"))?,
        )
    };
    let mut external = Vec::with_capacity(request.subtitles.len());
    for (index, definition) in request.subtitles.iter().cloned().enumerate() {
        let headers = request.headers.for_url(&request.url, &definition.url);
        let directory = temp
            .as_ref()
            .ok_or_else(|| "internal subtitle TempDir is unavailable".to_string())?
            .path();
        let subtitle = subtitles::load_with_headers_into_cancellable(
            definition, headers, directory, index, &cancel, deadline,
        )?;
        external.push(ExternalSubtitleState {
            subtitle,
            mpv_id: None,
        });
    }
    Ok(PreparedPlay {
        request,
        subtitle_temp: temp,
        external_subtitles: external,
        cancel,
    })
}

struct Worker {
    app: AppHandle,
    mpv: Mpv,
    video: Option<VideoWindow>,
    session: SessionGuard,
    session_id: String,
    url: String,
    source_headers: HttpHeaders,
    header_proxy: Option<HeaderProxy>,
    subtitle_temp: Option<TempDir>,
    external_subtitles: Vec<ExternalSubtitleState>,
    selected_external: Option<usize>,
    pending_audio: Option<TrackRequest>,
    pending_subtitle: Option<TrackRequest>,
    pending_seek: Option<f64>,
    pending_autoplay: bool,
    pending_subtitle_error: Option<String>,
    cancel: Arc<AtomicBool>,
    title: Option<String>,
    state: String,
    ready_emitted: bool,
    last_tracks: Vec<TrackInfo>,
    last_timeupdate: Option<Instant>,
}

impl Worker {
    fn new(
        app: AppHandle,
        window_label: &str,
        dll: &Path,
        rect: Option<Rect>,
        fullscreen: bool,
        cancel: Arc<AtomicBool>,
    ) -> Result<Self, String> {
        let video = VideoWindow::new(&app, window_label, rect, fullscreen)?;
        let mpv = create_player_mpv(dll, video.hwnd())?;
        Ok(Self {
            app,
            mpv,
            video: Some(video),
            session: SessionGuard::new(),
            session_id: next_session_id(),
            url: String::new(),
            source_headers: HttpHeaders::default(),
            header_proxy: None,
            subtitle_temp: None,
            external_subtitles: Vec::new(),
            selected_external: None,
            pending_audio: None,
            pending_subtitle: None,
            pending_seek: None,
            pending_autoplay: false,
            pending_subtitle_error: None,
            cancel,
            title: None,
            state: "idle".into(),
            ready_emitted: false,
            last_tracks: Vec::new(),
            last_timeupdate: None,
        })
    }

    fn run(&mut self, rx: Receiver<WorkerCommand>) {
        let mut last_sync = Instant::now();
        loop {
            let mut message = MSG::default();
            while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() } {
                unsafe {
                    let _ = TranslateMessage(&message);
                    let _ = DispatchMessageW(&message);
                }
            }
            if last_sync.elapsed() >= owner_sync_interval() {
                if let Some(video) = self.video.as_mut() {
                    let old_rect = video.rect();
                    match video.sync_owner() {
                        Ok(true) if video.rect() != old_rect => {}
                        Ok(true) => {}
                        _ => break,
                    }
                }
                last_sync = Instant::now();
            }

            let event = self.mpv.wait_event(EVENT_POLL_INTERVAL);
            if event.id != 0 {
                self.on_event(&event);
            }
            // Report real cache progress even when playback time is stationary.
            if self.session.started
                && !matches!(self.state.as_str(), "error" | "stopped" | "ended")
                && self
                    .last_timeupdate
                    .map_or(true, |last| last.elapsed() >= Duration::from_millis(500))
            {
                self.emit_timeupdate(true);
            }
            match rx.recv_timeout(Duration::from_millis(1)) {
                Ok(WorkerCommand::Play(prepared, response)) => {
                    let _ = response.send(self.play(prepared));
                }
                Ok(WorkerCommand::Action(action, params, response)) => {
                    let _ = response.send(self.action(&action, &params));
                }
                Ok(WorkerCommand::Status(response)) => {
                    let result = if self.session.started {
                        self.refresh_tracks().map(|()| self.snapshot())
                    } else {
                        self.last_tracks.clear();
                        Ok(self.snapshot())
                    }
                    .and_then(|mut snapshot| {
                        if let Some(object) = snapshot.as_object_mut() {
                            object
                                .insert("sessionGeneration".into(), json!(self.session.generation));
                            object.insert("stale".into(), Value::Bool(false));
                        }
                        Ok(snapshot)
                    });
                    let _ = response.send(result);
                }
                Ok(WorkerCommand::Stop(response)) => {
                    self.session.stop();
                    self.state = "stopped".into();
                    if let Some(video) = self.video.as_mut() {
                        video.hide();
                    }
                    let _ = self.mpv.set_property("pause", "yes");
                    let _ = response.send(Ok(self.snapshot()));
                    break;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
    }

    fn play(&mut self, prepared: PreparedPlay) -> Response {
        let PreparedPlay {
            request,
            subtitle_temp,
            external_subtitles,
            cancel,
        } = prepared;
        self.cancel = cancel;
        if self.cancel.load(Ordering::Acquire) {
            return Err("native player play cancelled".into());
        }

        let proxy = if request.headers.is_empty()
            || !Url::parse(&request.url)
                .ok()
                .and_then(|url| {
                    url.host_str()
                        .is_some_and(|host| !host.is_empty())
                        .then(|| url.scheme().to_owned())
                })
                .is_some_and(|scheme| matches!(scheme.as_str(), "http" | "https"))
        {
            // Local files and content/custom sources must reach mpv directly;
            // HeaderProxy is only an HTTP/HTTPS loopback transport.
            None
        } else {
            let upstream = Url::parse(&request.url)
                .map_err(|_| "ERR_PLAY_HEADERS: media URL is invalid".to_string())?;
            Some(HeaderProxy::start(upstream, &request.headers)?)
        };
        let source_url = proxy
            .as_ref()
            .map(HeaderProxy::url)
            .unwrap_or(&request.url)
            .to_string();

        if self.cancel.load(Ordering::Acquire) {
            return Err("native player play cancelled".into());
        }
        self.clear_external_subtitles();
        self.mpv.set_property("pause", "yes")?;
        self.mpv
            .set_property("volume", &format!("{:.3}", request.volume * 100.0))?;
        self.mpv
            .set_property("mute", if request.muted { "yes" } else { "no" })?;
        self.mpv
            .set_property("speed", &format!("{:.6}", request.rate))?;
        self.mpv.set_property("sub-delay", "0")?;

        if let Some(video) = self.video.as_mut() {
            video.hide();
            if let Some(rect) = request.rect {
                video.set_rect(rect)?;
            }
            video.set_fullscreen(request.fullscreen)?;
        }

        let options = if request.start > 0.0 {
            format!("start={:.6}", request.start)
        } else {
            String::new()
        };
        self.mpv
            .command(&["loadfile", &source_url, "replace", "-1", &options])?;
        let playlist_id = current_playlist_id(&self.mpv)?;

        self.session.begin(playlist_id);
        self.session_id = next_session_id();
        self.url = request.url;
        self.source_headers = request.headers.clone();
        self.header_proxy = proxy;
        self.subtitle_temp = subtitle_temp;
        self.external_subtitles = external_subtitles;
        self.selected_external = None;
        self.pending_audio = request.audio_track;
        // Lampa drives subtitle selection after the panel opens. Unless the
        // caller explicitly asks for a track, keep mpv from auto-selecting one.
        self.pending_subtitle = Some(request.subtitle_track.unwrap_or(TrackRequest::Off));
        self.pending_seek = (request.start > 0.0).then_some(request.start);
        self.pending_autoplay = request.autoplay;
        self.pending_subtitle_error = None;
        self.title = request.title;
        self.state = "loading".into();
        self.ready_emitted = false;
        self.last_tracks.clear();
        self.last_timeupdate = None;
        Ok(self.snapshot())
    }

    fn action(&mut self, action: &str, params: &Map<String, Value>) -> Response {
        let value = Value::Object(params.clone());
        match action {
            "play" | "resume" => {
                if !self.session.file_loaded {
                    self.pending_autoplay = true;
                } else {
                    if self.state == "ended" {
                        self.mpv.command(&["seek", "0", "absolute+exact"])?;
                    }
                    self.mpv.set_property("pause", "no")?;
                    self.state = "playing".into();
                }
            }
            "pause" => {
                self.pending_autoplay = false;
                self.mpv.set_property("pause", "yes")?;
                self.state = "paused".into();
            }
            "seek" => {
                let position = protocol::number_from_command(
                    &value,
                    &["position", "time", "currentTime", "startTime"],
                )?;
                if !position.is_finite() || position < 0.0 {
                    return Err("seek expects a finite non-negative position".into());
                }
                if self.session.file_loaded {
                    self.mpv
                        .command(&["seek", &format!("{position:.6}"), "absolute+exact"])?;
                    self.state = "seeking".into();
                } else {
                    self.pending_seek = Some(position);
                }
                self.emit_timeupdate(true);
            }
            "volume" => {
                let volume = finite_field(&value, "volume")?;
                if !(0.0..=1.0).contains(&volume) {
                    return Err("volume must be between 0 and 1".into());
                }
                self.mpv
                    .set_property("volume", &format!("{:.3}", volume * 100.0))?;
            }
            "mute" => {
                let muted = bool_field(&value, &["muted", "mute", "enabled"])?;
                self.mpv
                    .set_property("mute", if muted { "yes" } else { "no" })?;
            }
            "speed" | "rate" => {
                let rate =
                    finite_field(&value, "rate").or_else(|_| finite_field(&value, "speed"))?;
                if !(0.05..=16.0).contains(&rate) {
                    return Err("playback rate must be between 0.05 and 16".into());
                }
                self.mpv.set_property("speed", &format!("{:.6}", rate))?;
            }
            "fullscreen" => {
                let enabled = bool_field(&value, &["fullscreen", "enabled"])?;
                let video = self
                    .video
                    .as_mut()
                    .ok_or_else(|| "native video window is unavailable".to_string())?;
                video.set_fullscreen(enabled)?;
                self.emit("fullscreen", json!({"fullscreen": enabled}));
            }
            "set_rect" | "rect" => {
                let rect = protocol::parse_rect(&value)?;
                let video = self
                    .video
                    .as_mut()
                    .ok_or_else(|| "native video window is unavailable".to_string())?;
                video.set_rect(rect)?;
            }
            "audio_track" | "audio" => {
                let request =
                    TrackRequest::from_json(value.get("track").unwrap_or(&value), "audio_track")?
                        .ok_or_else(|| "audio_track expects a stream index".to_string())?;
                self.select_audio(&request)?;
                self.refresh_tracks()?;
                self.emit("tracks", self.track_data());
            }
            "subtitle_track" | "subtitle" => {
                if value.get("subtitles").is_some() || value.get("url").is_some() {
                    let definitions = if value.get("subtitles").is_some() {
                        protocol::parse_subtitles_with_base(
                            value.get("subtitles"),
                            Some(&self.url),
                        )?
                    } else {
                        protocol::parse_subtitles_with_base(Some(&json!([value])), Some(&self.url))?
                    };
                    if definitions.is_empty() {
                        if value.get("enabled") == Some(&Value::Bool(false)) {
                            self.clear_external_subtitles();
                            self.select_subtitle(&TrackRequest::Off)?;
                            self.refresh_tracks()?;
                            self.emit("tracks", self.track_data());
                            self.emit("subtitle", self.subtitle_data());
                            return Ok(self.snapshot());
                        }
                        return Err("subtitle command did not provide any subtitle files".into());
                    }
                    let temp = tempfile::Builder::new()
                        .prefix("lampa-native-subtitles-")
                        .tempdir()
                        .map_err(|error| format!("cannot create subtitle TempDir: {error}"))?;
                    let mut external = Vec::with_capacity(definitions.len());
                    let deadline = Instant::now() + subtitles::DEFAULT_DOWNLOAD_TIMEOUT;
                    for (index, definition) in definitions.into_iter().enumerate() {
                        let headers = self.source_headers.for_url(&self.url, &definition.url);
                        let subtitle = subtitles::load_with_headers_into_cancellable(
                            definition,
                            headers,
                            temp.path(),
                            index,
                            &self.cancel,
                            deadline,
                        )?;
                        external.push(ExternalSubtitleState {
                            subtitle,
                            mpv_id: None,
                        });
                    }
                    self.clear_external_subtitles();
                    self.subtitle_temp = Some(temp);
                    self.external_subtitles = external;
                    self.pending_subtitle_error = None;
                    if self.session.started {
                        self.add_external_subtitles()?;
                    }
                    let request = if value.get("enabled") == Some(&Value::Bool(false)) {
                        TrackRequest::Off
                    } else {
                        TrackRequest::from_json(
                            value.get("track").unwrap_or(&Value::Null),
                            "subtitle_track",
                        )?
                        .unwrap_or(TrackRequest::External(0))
                    };
                    self.select_subtitle(&request)?;
                } else if value.get("enabled") == Some(&Value::Bool(false)) {
                    self.select_subtitle(&TrackRequest::Off)?;
                } else {
                    let request = TrackRequest::from_json(
                        value
                            .get("track")
                            .or_else(|| value.get("index"))
                            .or_else(|| value.get("id"))
                            .unwrap_or(&value),
                        "subtitle_track",
                    )?
                    .ok_or_else(|| {
                        "subtitle expects a track/index/id, url, subtitles, or enabled".to_string()
                    })?;
                    self.select_subtitle(&request)?;
                }
                self.refresh_tracks()?;
                self.emit("tracks", self.track_data());
                self.emit("subtitle", self.subtitle_data());
            }
            "stop" => {
                return Err("stop must be executed through the runtime shutdown command".into())
            }
            other => return Err(format!("unsupported native player command '{other}'")),
        }
        Ok(self.snapshot())
    }

    fn select_audio(&mut self, request: &TrackRequest) -> Result<(), String> {
        let selected =
            tracks::validate_embedded_selection(&self.last_tracks, request, TrackKind::Audio)?;
        self.mpv
            .set_property("aid", &selected.index.to_string())
            .map_err(|error| format!("cannot select audio stream {}: {error}", selected.index))
    }

    fn select_subtitle(&mut self, request: &TrackRequest) -> Result<(), String> {
        match request {
            TrackRequest::External(index) => {
                if *index as usize >= self.external_subtitles.len() {
                    return Err(format!("external subtitle {index} is not available"));
                }
                self.add_external_subtitles()?;
                let state = self
                    .external_subtitles
                    .get(*index as usize)
                    .ok_or_else(|| "external subtitle is unavailable".to_string())?;
                let id = state
                    .mpv_id
                    .ok_or_else(|| "external subtitle was not registered with mpv".to_string())?;
                self.mpv
                    .set_property("sid", &id.to_string())
                    .map_err(|error| format!("cannot select external subtitle {index}: {error}"))?;
                self.mpv.set_property(
                    "sub-delay",
                    &format!("{:.6}", state.subtitle.definition.offset),
                )?;
                self.selected_external = Some(*index as usize);
            }
            TrackRequest::Embedded(index) => {
                let selected = tracks::validate_embedded_selection(
                    &self.last_tracks,
                    request,
                    TrackKind::Subtitle,
                )?;
                self.mpv
                    .set_property("sid", &selected.index.to_string())
                    .map_err(|error| format!("cannot select embedded subtitle {index}: {error}"))?;
                self.mpv.set_property("sub-delay", "0")?;
                self.selected_external = None;
            }
            TrackRequest::Off => {
                self.mpv
                    .set_property("sid", "no")
                    .map_err(|error| format!("cannot disable subtitles: {error}"))?;
                self.mpv.set_property("sub-delay", "0")?;
                self.selected_external = None;
            }
        }
        Ok(())
    }

    fn apply_pending_tracks(&mut self) -> Result<(), String> {
        self.refresh_tracks()?;
        let mut errors = Vec::new();
        if let Some(request) = self.pending_audio.take() {
            if let Err(error) = self.select_audio(&request) {
                errors.push(error);
            }
        }
        if let Some(request) = self.pending_subtitle.take() {
            if let Err(error) = self.select_subtitle(&request) {
                errors.push(error);
            }
        } else if let Some(index) = self
            .external_subtitles
            .iter()
            .position(|state| state.subtitle.definition.default)
            .or(if self.external_subtitles.is_empty() {
                None
            } else {
                Some(0)
            })
        {
            if let Err(error) = self.select_subtitle(&TrackRequest::External(index as u32)) {
                errors.push(error);
            }
        }
        if let Err(error) = self.refresh_tracks() {
            errors.push(error);
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    fn add_external_subtitles(&mut self) -> Result<(), String> {
        let mut errors = Vec::new();
        for state in &mut self.external_subtitles {
            if state.mpv_id.is_some() {
                continue;
            }
            let Some(path) = state.subtitle.temp_path.as_ref() else {
                errors.push("external subtitle has no temporary file".to_string());
                continue;
            };
            let path = path.to_string_lossy();
            let title = state.subtitle.definition.label.as_str();
            let language = state.subtitle.definition.language.as_deref().unwrap_or("");
            if let Err(error) = self.mpv.command(&["sub-add", &path, "", title, language]) {
                errors.push(format!("cannot add external subtitle: {error}"));
            }
        }
        let raw = self
            .mpv
            .get("track-list")
            .ok_or_else(|| "cannot read mpv track-list after sub-add".to_string())?;
        let entries = raw
            .as_array()
            .ok_or_else(|| "mpv track-list is not an array".to_string())?;
        for state in &mut self.external_subtitles {
            if state.mpv_id.is_some() {
                continue;
            }
            let Some(path) = state.subtitle.temp_path.as_ref() else {
                continue;
            };
            let expected = path.to_string_lossy();
            state.mpv_id = entries.iter().find_map(|entry| {
                let external = entry.get("external").and_then(Value::as_bool) == Some(true);
                let filename = entry
                    .get("external-filename")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let id = entry.get("id").and_then(Value::as_u64)?;
                (external && filename == expected && id <= u64::from(u32::MAX)).then_some(id as u32)
            });
            if state.mpv_id.is_none() {
                errors.push(format!(
                    "mpv did not expose external subtitle '{}' in track-list",
                    state.subtitle.definition.label
                ));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    fn clear_external_subtitles(&mut self) {
        for state in &self.external_subtitles {
            if let Some(id) = state.mpv_id {
                if let Err(error) = self.mpv.command(&["sub-remove", &id.to_string()]) {
                    tracing::warn!(%error, subtitle = id, "cannot remove external subtitle");
                }
            }
        }
        let _ = self.mpv.set_property("sid", "no");
        self.external_subtitles.clear();
        self.selected_external = None;
        // Drop only after sub-remove; TempDir remains alive for the full session.
        self.subtitle_temp.take();
        self.pending_subtitle_error = None;
    }

    fn refresh_tracks(&mut self) -> Result<(), String> {
        let raw = self
            .mpv
            .get("track-list")
            .ok_or_else(|| "cannot read mpv track-list".to_string())?;
        let entries = raw
            .as_array()
            .ok_or_else(|| "mpv track-list is not an array".to_string())?;
        self.last_tracks = entries
            .iter()
            .filter(|entry| entry.get("external").and_then(Value::as_bool) != Some(true))
            .filter_map(tracks::from_mpv)
            .collect();
        if self.selected_external.is_some() {
            for track in &mut self.last_tracks {
                if track.kind == TrackKind::Subtitle {
                    track.selected = false;
                }
            }
        }
        Ok(())
    }

    fn on_event(&mut self, event: &mpv::Event) {
        if !self.session.accepts(event) {
            return;
        }
        match event.id {
            EVENT_LOG_MESSAGE => {
                if let Some((prefix, level, text)) = event.log.as_ref() {
                    if !text.is_empty() {
                        match level.as_str() {
                            "error" | "fatal" => tracing::error!(target: "mpv", %prefix, %text),
                            "warn" => tracing::warn!(target: "mpv", %prefix, %text),
                            _ => tracing::debug!(target: "mpv", %prefix, %text),
                        }
                    }
                }
            }
            EVENT_START_FILE => {
                self.session.mark_started();
                self.state = "loading".into();
                if let Err(error) = self.add_external_subtitles() {
                    self.pending_subtitle_error = Some(error);
                }
            }
            EVENT_FILE_LOADED => {
                self.session.mark_file_loaded();
                self.on_file_loaded();
            }
            EVENT_PLAYBACK_RESTART => self.on_playback_restart(),
            EVENT_END_FILE => self.on_end_file(event.end_file),
            EVENT_VIDEO_RECONFIG => {
                if let Err(error) = self.refresh_tracks() {
                    self.emit_error("ERR_NATIVE_TRACKS", error, false);
                } else {
                    self.emit("tracks", self.track_data());
                }
            }
            EVENT_PROPERTY_CHANGE => {
                if let Some((name, value)) = event.property.as_ref() {
                    self.on_property(name, value);
                }
            }
            EVENT_SHUTDOWN => {
                self.state = "error".into();
                if let Some(video) = self.video.as_mut() {
                    video.hide();
                }
                self.emit_error(
                    "ERR_MPV_SHUTDOWN",
                    format!("libmpv {} stopped before end-file", event.name),
                    true,
                );
            }
            _ => {}
        }
    }

    fn on_file_loaded(&mut self) {
        let mut errors = Vec::new();
        if let Err(error) = self.add_external_subtitles() {
            self.pending_subtitle_error = Some(error);
        }
        if let Err(error) = self.apply_pending_tracks() {
            errors.push(error);
        }
        if let Some(error) = self.pending_subtitle_error.take() {
            errors.push(error);
        }
        if let Some(position) = self.pending_seek.take() {
            if let Err(error) =
                self.mpv
                    .command(&["seek", &format!("{position:.6}"), "absolute+exact"])
            {
                errors.push(format!("cannot set initial playback position: {error}"));
            }
        }
        if self.title.is_none() {
            self.title = self.mpv.get_string("media-title");
        }
        if errors.is_empty() {
            if self.pending_autoplay {
                self.pending_autoplay = false;
                if let Err(error) = self.mpv.set_property("pause", "no") {
                    errors.push(format!("cannot start playback: {error}"));
                }
            }
        }
        if !errors.is_empty() {
            let _ = self.mpv.set_property("pause", "yes");
            self.state = "error".into();
            if let Some(video) = self.video.as_mut() {
                video.hide();
            }
            self.emit_error("ERR_NATIVE_TRACK_SELECTION", errors.join("; "), true);
            self.emit("tracks", self.track_data());
            self.emit("subtitle", self.subtitle_data());
            return;
        }
        // FILE_LOADED is not proof that the video output has a frame yet.
        self.state = "loading".into();
        self.emit("tracks", self.track_data());
        self.emit("subtitle", self.subtitle_data());
    }

    fn on_playback_restart(&mut self) {
        if self.state == "error" || self.state == "stopped" || self.state == "ended" {
            return;
        }
        if self.ready_emitted {
            self.state = self.active_playback_state().into();
            self.emit_timeupdate(true);
            return;
        }
        if let Some(video) = self.video.as_mut() {
            if let Err(error) = video.show() {
                self.state = "error".into();
                video.hide();
                self.emit_error("ERR_NATIVE_WINDOW", error, true);
                return;
            }
        }
        self.state = self.active_playback_state().into();
        self.ready_emitted = true;
        self.emit("durationchange", self.playback_data());
        self.emit("ready", self.playback_data());
        self.emit_timeupdate(true);
    }

    fn on_end_file(&mut self, end: Option<mpv::EndFile>) {
        let end = end.unwrap_or(mpv::EndFile {
            reason: END_FILE_REASON_ERROR,
            error: -1,
            playlist_entry_id: 0,
        });
        let (reason, error) = (end.reason, end.error);
        self.state = if end_file_is_error(reason, error) {
            "error"
        } else if reason == END_FILE_REASON_EOF {
            "ended"
        } else {
            "stopped"
        }
        .into();
        if end_file_is_error(reason, error) || !self.ready_emitted || reason != END_FILE_REASON_EOF
        {
            if let Some(video) = self.video.as_mut() {
                video.hide();
            }
        }
        self.emit("durationchange", self.playback_data());
        self.emit_timeupdate(true);
        if end_file_is_error(reason, error) {
            let message = if error < 0 {
                self.mpv.error_string(error)
            } else {
                "libmpv end-file reported an error".to_string()
            };
            self.emit(
                "error",
                json!({
                    "code": "ERR_MPV_END_FILE",
                    "message": message,
                    "error": {"code": "ERR_MPV_END_FILE", "message": message},
                    "mediaErrorCode": "ERR_MPV_END_FILE",
                    "mpvError": error,
                    "endFileReason": reason,
                    "fatal": true,
                }),
            );
        } else if reason == END_FILE_REASON_EOF {
            self.emit("ended", self.playback_data());
        }
    }

    fn on_property(&mut self, name: &str, value: &Value) {
        if self.state == "error" || self.state == "stopped" {
            return;
        }
        if !self.ready_emitted
            && matches!(name, "time-pos" | "duration" | "pause" | "paused-for-cache")
        {
            return;
        }
        match name {
            "time-pos" => self.emit_timeupdate(false),
            "duration" => self.emit("durationchange", self.playback_data()),
            "pause" => {
                self.state = if self.paused_now() {
                    "paused"
                } else {
                    "playing"
                }
                .into();
                self.emit_timeupdate(true);
            }
            "paused-for-cache" => {
                if value.as_bool() == Some(true) {
                    self.state = "buffering".into();
                } else if self.paused_now() {
                    self.state = "paused".into();
                } else {
                    self.state = "playing".into();
                }
                self.emit_timeupdate(true);
            }
            "track-list" | "aid" | "sid" => {
                if let Err(error) = self.refresh_tracks() {
                    self.emit_error("ERR_NATIVE_TRACKS", error, false);
                    return;
                }
                if name == "sid" {
                    let sid = value
                        .as_u64()
                        .and_then(|id| u32::try_from(id).ok())
                        .or_else(|| value.as_str().and_then(|text| text.parse::<u32>().ok()));
                    self.selected_external = sid.and_then(|sid| {
                        self.external_subtitles
                            .iter()
                            .position(|state| state.mpv_id == Some(sid))
                    });
                }
                self.emit("tracks", self.track_data());
                self.emit("subtitle", self.subtitle_data());
            }
            "media-title" => {
                if self.title.is_none() {
                    self.title = value.as_str().map(ToOwned::to_owned);
                }
            }
            _ => {}
        }
    }

    fn paused_now(&self) -> bool {
        self.bool_property("pause").unwrap_or(true)
    }

    fn active_playback_state(&self) -> &'static str {
        if self.bool_property("seeking") == Some(true) {
            "seeking"
        } else if self.paused_now() {
            "paused"
        } else if self.bool_property("paused-for-cache") == Some(true) {
            "buffering"
        } else {
            "playing"
        }
    }

    fn number_property(&self, name: &str) -> Option<f64> {
        self.mpv
            .get(name)
            .and_then(|value| value.as_f64())
            .or_else(|| self.mpv.get_string(name).and_then(|text| text.parse().ok()))
            .filter(|value| value.is_finite())
    }

    fn bool_property(&self, name: &str) -> Option<bool> {
        self.mpv
            .get(name)
            .and_then(|value| value.as_bool())
            .or_else(|| {
                self.mpv
                    .get_string(name)
                    .and_then(|text| match text.as_str() {
                        "yes" | "true" | "1" => Some(true),
                        "no" | "false" | "0" => Some(false),
                        _ => None,
                    })
            })
    }

    fn playback_data(&self) -> Value {
        let current = finite(self.number_property("time-pos").unwrap_or(0.0))
            .filter(|value| *value >= 0.0)
            .unwrap_or(0.0);
        let duration = self
            .number_property("duration")
            .and_then(finite)
            .filter(|value| *value >= 0.0);
        let cache = if self.session.started {
            self.mpv.get("demuxer-cache-state").unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        let seeking = self.session.started && self.bool_property("seeking") == Some(true);
        let buffering =
            self.session.started && self.bool_property("paused-for-cache") == Some(true);
        // Never allow an early play command or cache event to imply first-frame readiness.
        let state = if matches!(self.state.as_str(), "error" | "stopped" | "ended") {
            self.state.as_str()
        } else if !self.ready_emitted {
            "loading"
        } else {
            self.active_playback_state()
        };
        let levels: Vec<Value> = self
            .header_proxy
            .as_ref()
            .map(HeaderProxy::hls_levels)
            .unwrap_or_default()
            .into_iter()
            .map(|(name, url)| json!({ "name": name, "url": url }))
            .collect();
        let levels = if levels.len() > 1 {
            Value::Array(levels)
        } else {
            Value::Null
        };
        json!({
            "currentTime": current,
            "duration": duration,
            "paused": self.paused_now(),
            "state": state,
            "fullscreen": self.video.as_ref().is_some_and(VideoWindow::is_fullscreen),
            "readyState": if !self.ready_emitted { 0 } else if seeking || buffering { 2 } else { 4 },
            "bufferedRanges": cache_ranges(&cache, duration),
            "cacheBytes": cache.get("fw-bytes").and_then(Value::as_u64),
            "cacheBufferingState": if self.session.started { self.number_property("cache-buffering-state").filter(|n| (0.0..=100.0).contains(n)) } else { None },
            "buffering": buffering,
            "seeking": seeking,
            "levels": levels,
        })
    }

    fn snapshot(&self) -> Value {
        let mut data = self.playback_data();
        if let Some(object) = data.as_object_mut() {
            object.insert("sessionId".into(), Value::String(self.session_id.clone()));
            object.insert("backend".into(), Value::String(BACKEND.into()));
            object.insert("source".into(), Value::String(BACKEND.into()));
            object.insert("url".into(), Value::String(self.url.clone()));
            object.insert(
                "title".into(),
                Value::String(self.title.clone().unwrap_or_default()),
            );
            object.insert(
                "volume".into(),
                json!(self.number_property("volume").unwrap_or(100.0) / 100.0),
            );
            object.insert(
                "muted".into(),
                Value::Bool(self.bool_property("mute").unwrap_or(false)),
            );
            object.insert(
                "playbackRate".into(),
                json!(self.number_property("speed").unwrap_or(1.0)),
            );
            object.insert(
                "audioOutput".into(),
                self.mpv.get_string("current-ao").unwrap_or_default().into(),
            );
            object.insert("ready".into(), Value::Bool(self.ready_emitted));
            object.insert(
                "rect".into(),
                self.video
                    .as_ref()
                    .and_then(VideoWindow::client_rect)
                    .map(Rect::to_json)
                    .unwrap_or(Value::Null),
            );
            object.insert(
                "hwdec".into(),
                self.mpv
                    .get_string("hwdec-current")
                    .unwrap_or_default()
                    .into(),
            );
            object.insert("sessionGeneration".into(), json!(self.session.generation));
            object.insert("stale".into(), Value::Bool(false));
        }
        let track_data = self.track_data();
        for key in ["tracks", "audio", "video", "subtitles"] {
            if let Some(value) = track_data.get(key) {
                data[key] = value.clone();
            }
        }
        data
    }

    fn track_data(&self) -> Value {
        let embedded = self
            .last_tracks
            .iter()
            .map(TrackInfo::to_json)
            .collect::<Vec<_>>();
        let audio = self
            .last_tracks
            .iter()
            .filter(|track| track.kind == TrackKind::Audio)
            .map(TrackInfo::to_json)
            .collect::<Vec<_>>();
        let video = self
            .last_tracks
            .iter()
            .filter(|track| track.kind == TrackKind::Video)
            .map(TrackInfo::to_json)
            .collect::<Vec<_>>();
        let mut subtitles = self
            .last_tracks
            .iter()
            .filter(|track| track.kind == TrackKind::Subtitle)
            .map(TrackInfo::to_json)
            .collect::<Vec<_>>();
        let mut all = embedded;
        for (index, state) in self.external_subtitles.iter().enumerate() {
            let value = state
                .subtitle
                .to_json(self.selected_external == Some(index));
            all.push(value.clone());
            subtitles.push(value);
        }
        json!({"tracks": all, "audio": audio, "video": video, "subtitles": subtitles})
    }

    fn subtitle_data(&self) -> Value {
        let selected = self
            .selected_external
            .and_then(|index| self.external_subtitles.get(index));
        let embedded = self
            .last_tracks
            .iter()
            .find(|track| track.kind == TrackKind::Subtitle && track.selected);
        json!({
            "enabled": selected.is_some() || embedded.is_some(),
            "track": selected.map(|state| Value::String(format!("external:{}", state.subtitle.index)))
                .or_else(|| embedded.map(|track| Value::String(track.id()))),
            "index": selected.map(|state| Value::from(state.subtitle.index))
                .or_else(|| embedded.map(|track| Value::from(track.index))),
            "url": selected.map(|state| Value::String(state.subtitle.definition.url.clone())),
            "subtitles": self.track_data()["subtitles"],
        })
    }

    fn emit_timeupdate(&mut self, force: bool) {
        if !self.session.started && self.state != "error" && self.state != "ended" {
            return;
        }
        if !force
            && self
                .last_timeupdate
                .is_some_and(|last| last.elapsed() < TIMEUPDATE_INTERVAL)
        {
            return;
        }
        self.last_timeupdate = Some(Instant::now());
        self.emit("timeupdate", self.playback_data());
    }

    fn emit_error(&self, code: &str, message: impl Into<String>, fatal: bool) {
        let message = message.into();
        self.emit(
            "error",
            json!({
                "code": code,
                "message": message,
                "error": {"code": code, "message": message},
                "fatal": fatal,
            }),
        );
    }

    fn emit(&self, event: &str, data: Value) {
        let envelope = event_envelope(&self.session_id, event, data);
        if let Err(error) = self.app.emit("native-player-event", envelope) {
            tracing::warn!(%error, event, "cannot emit native player event");
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.session.stop();
        let _ = self.mpv.command(&["stop"]);
        self.mpv.destroy();
        self.header_proxy.take();
        self.external_subtitles.clear();
        self.subtitle_temp.take();
        self.video.take();
    }
}

fn create_player_mpv(dll: &Path, hwnd: HWND) -> Result<Mpv, String> {
    let mut last_error = None;
    for vo in ["gpu-next", "gpu"] {
        match configured_mpv(dll, hwnd, vo) {
            Ok(mpv) => return Ok(mpv),
            Err(error) => {
                tracing::warn!(vo, %error, "libmpv video backend initialization failed");
                last_error = Some(error);
            }
        }
    }
    Err(last_error.unwrap_or_else(|| "cannot initialize libmpv".to_string()))
}

fn configured_mpv(dll: &Path, hwnd: HWND, vo: &str) -> Result<Mpv, String> {
    let mpv = Mpv::load(dll)?;
    let wid = (hwnd.0 as isize).to_string();
    for (name, value) in [
        ("wid", wid.as_str()),
        ("vo", vo),
        ("hwdec", "auto-safe"),
        ("config", "no"),
        ("load-scripts", "no"),
        ("ytdl", "no"),
        ("keep-open", "yes"),
        ("idle", "yes"),
        ("input-default-bindings", "no"),
        ("input-vo-keyboard", "no"),
        ("osc", "no"),
        ("terminal", "no"),
        ("network-timeout", "150"),
        ("volume-max", "100"),
    ] {
        mpv.option(name, value)?;
    }
    mpv.initialize()?;
    mpv.observe(&[
        ("time-pos", FORMAT_DOUBLE),
        ("duration", FORMAT_DOUBLE),
        ("pause", FORMAT_FLAG),
        ("paused-for-cache", FORMAT_FLAG),
        ("eof-reached", FORMAT_FLAG),
        ("track-list", FORMAT_NODE),
        ("aid", FORMAT_STRING),
        ("sid", FORMAT_STRING),
        ("media-title", FORMAT_STRING),
    ])?;
    mpv.request_log_messages("warn")?;
    Ok(mpv)
}

fn current_playlist_id(mpv: &Mpv) -> Result<u64, String> {
    let position = mpv
        .get("playlist-pos")
        .and_then(|value| value.as_i64())
        .ok_or_else(|| "cannot read mpv playlist position after loadfile".to_string())?;
    if position < 0 {
        return Err("mpv did not create a playlist entry for loadfile".into());
    }
    mpv.get(&format!("playlist/{position}/id"))
        .and_then(|value| value.as_u64())
        .ok_or_else(|| "cannot read mpv playlist entry id after loadfile".to_string())
}

fn end_file_is_error(reason: i32, error: i32) -> bool {
    reason == END_FILE_REASON_ERROR || error < 0
}

fn event_envelope(session_id: &str, event: &str, data: Value) -> Value {
    json!({
        "sessionId": session_id,
        "type": event,
        "data": data,
    })
}

fn next_session_id() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    format!(
        "windows-{}",
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}

fn finite(value: f64) -> Option<f64> {
    value.is_finite().then_some(value)
}

// mpv reports actual cached demuxer timestamp ranges, including disjoint
// ranges after a seek. Never synthesize coverage from the file duration.
fn cache_ranges(cache: &Value, duration: Option<f64>) -> Vec<[f64; 2]> {
    let mut ranges: Vec<[f64; 2]> = cache
        .get("seekable-ranges")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|range| {
            let start = finite(range.get("start")?.as_f64()?)?.max(0.0);
            let end = finite(range.get("end")?.as_f64()?)?;
            let end = duration.map_or(end, |limit| end.min(limit));
            (end > start).then_some([start, end])
        })
        .collect();
    ranges.sort_by(|a, b| a[0].total_cmp(&b[0]));
    let mut merged: Vec<[f64; 2]> = Vec::new();
    for range in ranges {
        if let Some(last) = merged.last_mut() {
            if range[0] <= last[1] {
                last[1] = last[1].max(range[1]);
                continue;
            }
        }
        merged.push(range);
    }
    merged
}

fn finite_field(value: &Value, name: &str) -> Result<f64, String> {
    value
        .get(name)
        .and_then(Value::as_f64)
        .filter(|number| number.is_finite())
        .ok_or_else(|| format!("{name} must be a finite number"))
}

fn bool_field(value: &Value, names: &[&str]) -> Result<bool, String> {
    for name in names {
        if let Some(value) = value.get(*name) {
            return value
                .as_bool()
                .ok_or_else(|| format!("{name} must be a boolean"));
        }
    }
    Err(format!("{} must be a boolean", names[0]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cache_ranges_are_real_sorted_disjoint_and_bounded() {
        let cache = json!({"seekable-ranges": [
            {"start": 80, "end": 110}, {"start": 0, "end": 4},
            {"start": 3, "end": 9}, {"start": 15, "end": 14},
            {"start": -4, "end": 2}, {"start": 50, "end": null}
        ]});
        assert_eq!(
            cache_ranges(&cache, Some(100.0)),
            vec![[0.0, 9.0], [80.0, 100.0]]
        );
        assert!(cache_ranges(&json!({"cache-duration": 50}), None).is_empty());
    }

    fn decoders() -> Vec<Value> {
        [
            ("dts", "dca"),
            ("truehd", "truehd"),
            ("ac3", "ac3"),
            ("eac3", "eac3"),
            ("aac", "aac"),
            ("mp3", "mp3"),
            ("flac", "flac"),
            ("opus", "opus"),
            ("vorbis", "vorbis"),
            ("pcm_s16le", "pcm_s16le"),
            ("h264", "h264"),
            ("hevc", "hevc"),
            ("av1", "av1"),
            ("vp9", "vp9"),
            ("mpeg4", "mpeg4"),
            ("mpeg2video", "mpeg2video"),
        ]
        .into_iter()
        .map(|(codec, driver)| json!({"codec": codec, "driver": driver}))
        .collect()
    }

    #[test]
    fn cancelled_plays_are_deduplicated_and_bounded() {
        let mut cancelled = CancelledPlays::default();
        for index in 0..=MAX_CANCELLED_PLAYS {
            cancelled.remember(&format!("request-{index}"));
        }
        cancelled.remember("request-1");
        assert!(!cancelled.contains("request-0"));
        assert!(cancelled.contains("request-1"));
        assert!(cancelled.contains(&format!("request-{MAX_CANCELLED_PLAYS}")));
        assert_eq!(cancelled.0.len(), MAX_CANCELLED_PLAYS);
    }

    fn bundled_libmpv_path() -> PathBuf {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        manifest
            .ancestors()
            .map(|directory| directory.join("resources").join(LIBMPV_DLL))
            .find(|candidate| candidate.is_file())
            .unwrap_or_else(|| manifest.join("resources").join(LIBMPV_DLL))
    }

    #[test]
    fn capabilities_match_the_contract_and_report_real_ffmpeg_decoders() {
        let capabilities = capabilities_data(Some("mpv test"), Some("FFmpeg test"), &decoders());
        assert_eq!(capabilities["backend"], BACKEND);
        assert_eq!(capabilities["source"], BACKEND);
        assert_eq!(capabilities["native"], true);
        assert_eq!(capabilities["supported"], true);
        assert_eq!(capabilities["headers"], true);
        assert_eq!(capabilities["httpRange"], true);
        assert_eq!(capabilities["nativeWindow"], true);
        assert_eq!(capabilities["embeddedTracks"], true);
        assert_eq!(capabilities["softwareDecode"], true);
        for (codec, decoder) in [
            ("dts", "dca"),
            ("dts-hd", "dca"),
            ("truehd", "truehd"),
            ("ac3", "ac3"),
            ("eac3", "eac3"),
        ] {
            assert_eq!(capabilities["codecs"][codec]["supported"], true);
            assert_eq!(capabilities["codecs"][codec]["softwareDecode"], true);
            assert_eq!(capabilities["codecs"][codec]["decoder"], decoder);
        }
        assert_eq!(capabilities["ffmpegVersion"], "FFmpeg test");
        assert_eq!(
            capabilities["commands"],
            json!([
                "play",
                "pause",
                "resume",
                "stop",
                "seek",
                "volume",
                "mute",
                "speed",
                "fullscreen",
                "rect",
                "audio_track",
                "subtitle_track",
                "subtitle"
            ])
        );
    }

    #[test]
    fn capabilities_fail_closed_when_a_required_decoder_is_absent() {
        let capabilities = capabilities_data(None, Some("FFmpeg test"), &decoders()[1..]);
        assert_eq!(capabilities["available"], true);
        assert_eq!(capabilities["supported"], false);
        assert_eq!(capabilities["codecs"]["dts"]["supported"], false);
        assert_eq!(capabilities["codecs"]["dts"]["softwareDecode"], false);
        assert_eq!(capabilities["codecs"]["dts-hd"]["softwareDecode"], false);
        assert_eq!(capabilities["codecs"]["truehd"]["softwareDecode"], true);
    }

    #[test]
    fn capabilities_fail_closed_without_confirmed_ffmpeg_linkage() {
        let capabilities = capabilities_data(Some("mpv test"), None, &decoders());
        assert_eq!(capabilities["available"], true);
        assert_eq!(capabilities["supported"], false);
        assert_eq!(capabilities["softwareDecode"], false);
        assert_eq!(capabilities["codecs"]["dts"]["supported"], false);
    }

    #[test]
    fn native_events_use_session_type_data_envelopes() {
        let event = event_envelope("windows-7", "timeupdate", json!({"currentTime": 12.5}));
        assert_eq!(event["sessionId"], "windows-7");
        assert_eq!(event["type"], "timeupdate");
        assert_eq!(event["data"]["currentTime"], 12.5);
        assert!(event.get("payload").is_none());
    }

    #[test]
    fn idle_status_has_the_complete_empty_contract() {
        let status = idle_status();
        assert_eq!(status["sessionId"], Value::Null);
        assert_eq!(status["backend"], "none");
        assert_eq!(status["state"], "idle");
        assert_eq!(status["ready"], false);
        assert_eq!(status["volume"], 1);
        assert_eq!(status["muted"], false);
        assert_eq!(status["playbackRate"], 1);
        assert_eq!(status["audioOutput"], Value::Null);
        for key in ["tracks", "audio", "video", "subtitles"] {
            assert_eq!(status[key], json!([]));
        }
    }

    #[test]
    fn session_guard_discards_late_events_from_the_previous_playlist_entry() {
        let mut guard = SessionGuard::new();
        guard.begin(41);
        let old_start = mpv::Event {
            id: EVENT_START_FILE,
            name: String::new(),
            log: None,
            property: None,
            end_file: None,
            start_file_id: Some(40),
        };
        assert!(!guard.accepts(&old_start));
        let old_end = mpv::Event {
            id: EVENT_END_FILE,
            end_file: Some(mpv::EndFile {
                reason: END_FILE_REASON_EOF,
                error: 0,
                playlist_entry_id: 40,
            }),
            ..old_start.clone()
        };
        assert!(!guard.accepts(&old_end));
        let current_end = mpv::Event {
            end_file: Some(mpv::EndFile {
                playlist_entry_id: 41,
                ..old_end.end_file.unwrap()
            }),
            ..old_end.clone()
        };
        let current_start = mpv::Event {
            start_file_id: Some(41),
            ..old_start.clone()
        };
        assert!(guard.accepts(&current_start));
        guard.mark_started();
        assert!(guard.accepts(&mpv::Event {
            id: EVENT_FILE_LOADED,
            ..old_start.clone()
        }));
        guard.mark_file_loaded();
        assert!(guard.accepts(&mpv::Event {
            id: EVENT_PROPERTY_CHANGE,
            ..old_start.clone()
        }));
        assert!(guard.accepts(&current_end));
        assert!(!guard.accepts(&old_end));

        let generation = guard.generation;
        guard.begin(99);
        assert_eq!(guard.generation, generation + 1);
        assert!(!guard.accepts(&old_end));
        assert!(!guard.accepts(&mpv::Event {
            id: EVENT_FILE_LOADED,
            ..old_start.clone()
        }));
        assert!(!guard.accepts(&mpv::Event {
            id: EVENT_PROPERTY_CHANGE,
            ..old_start.clone()
        }));
        guard.stop();
        assert!(!guard.accepts(&mpv::Event {
            id: EVENT_START_FILE,
            start_file_id: Some(99),
            ..old_start.clone()
        }));
    }

    #[test]
    #[ignore = "requires the bundled Windows x64 DLL; run explicitly"]
    fn bundled_decoder_probe_reports_ffmpeg_dolby_support() {
        let mut mpv = probe_mpv(&bundled_libmpv_path()).unwrap();
        let version = mpv.get_string("mpv-version");
        let ffmpeg_version = mpv.get_string("ffmpeg-version");
        let configuration = mpv.get_string("mpv-configuration");
        let decoder_list = mpv.get("decoder-list").unwrap();
        let entries = decoder_list.as_array().unwrap();
        for entry in entries.iter().filter(|entry| {
            entry
                .get("codec")
                .and_then(Value::as_str)
                .is_some_and(|codec| matches!(codec, "dts" | "dts-hd" | "truehd" | "ac3" | "eac3"))
        }) {
            eprintln!("bundled decoder: {entry}");
        }
        let capabilities =
            capabilities_data(version.as_deref(), ffmpeg_version.as_deref(), entries);
        eprintln!("bundled libmpv: {version:?}; FFmpeg: {ffmpeg_version:?}; configuration: {configuration:?}");
        assert_eq!(capabilities["supported"], true, "{capabilities}");
        assert_eq!(capabilities["codecs"]["dts"]["decoder"], "dca");
        assert_eq!(capabilities["codecs"]["dts-hd"]["decoder"], "dca");
        assert_eq!(capabilities["codecs"]["truehd"]["decoder"], "truehd");
        assert_eq!(capabilities["codecs"]["ac3"]["decoder"], "ac3");
        assert_eq!(capabilities["codecs"]["eac3"]["decoder"], "eac3");
        mpv.destroy();
    }

    #[test]
    #[ignore = "requires the bundled DLL and LAMPA_DTS_QA media; run explicitly"]
    fn bundled_libmpv_accepts_exact_seek_flags() -> Result<(), String> {
        let media =
            PathBuf::from(std::env::var_os("LAMPA_DTS_QA").ok_or_else(|| {
                "LAMPA_DTS_QA must point to the synthetic DTS QA media".to_owned()
            })?);
        assert!(
            media.is_file(),
            "QA media does not exist: {}",
            media.display()
        );
        let mut mpv = Mpv::load(&bundled_libmpv_path()).unwrap();
        for (name, value) in [
            ("config", "no"),
            ("load-scripts", "no"),
            ("ytdl", "no"),
            ("vo", "null"),
            ("ao", "null"),
            ("hwdec", "no"),
            ("untimed", "yes"),
            ("keep-open", "no"),
            ("idle", "yes"),
        ] {
            mpv.option(name, value).unwrap();
        }
        mpv.initialize().unwrap();
        mpv.command(&["loadfile", &media.to_string_lossy(), "replace"])
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            assert!(
                Instant::now() < deadline,
                "libmpv did not load the QA media"
            );
            match mpv.wait_event(0.05).id {
                EVENT_FILE_LOADED => break,
                EVENT_END_FILE => panic!("QA media ended before seeking"),
                EVENT_SHUTDOWN => panic!("libmpv shut down before seeking"),
                _ => {}
            }
        }
        mpv.command(&["seek", "5", "absolute+exact"]).unwrap();
        loop {
            assert!(
                Instant::now() < deadline,
                "libmpv did not seek to 5 seconds"
            );
            let position = mpv
                .get("time-pos")
                .and_then(|value| value.as_f64())
                .unwrap_or(0.0);
            if (position - 5.0).abs() < 0.5 {
                break;
            }
            let event = mpv.wait_event(0.05);
            assert_ne!(event.id, EVENT_END_FILE, "QA media ended while seeking");
            assert_ne!(event.id, EVENT_SHUTDOWN, "libmpv shut down while seeking");
        }
        mpv.destroy();
        Ok(())
    }

    #[test]
    #[ignore = "requires the bundled DLL and LAMPA_DTS_QA/LAMPA_DTSHD_QA/LAMPA_TRUEHD_QA media"]
    fn bundled_libmpv_decodes_dts_dtshd_and_truehd_qa_streams() {
        fn track_detail(value: &Value) -> usize {
            value
                .as_array()
                .map(|tracks| {
                    tracks
                        .iter()
                        .map(|track| {
                            usize::from(
                                track.get("selected").and_then(Value::as_bool) == Some(true),
                            ) * 100
                                + usize::from(
                                    track.get("decoder").and_then(Value::as_str).is_some(),
                                ) * 10
                                + usize::from(
                                    track.get("codec-profile").and_then(Value::as_str).is_some(),
                                )
                        })
                        .sum()
                })
                .unwrap_or(0)
        }

        fn decode(dll: &Path, path: &Path) -> Value {
            assert!(
                path.is_file(),
                "QA media does not exist: {}",
                path.display()
            );
            let mpv = Mpv::load(dll).unwrap();
            for (name, value) in [
                ("config", "no"),
                ("load-scripts", "no"),
                ("ytdl", "no"),
                ("vo", "null"),
                ("ao", "null"),
                ("hwdec", "no"),
                ("untimed", "yes"),
                ("keep-open", "no"),
                ("idle", "yes"),
            ] {
                mpv.option(name, value).unwrap();
            }
            mpv.initialize().unwrap();
            mpv.observe(&[
                ("track-list", FORMAT_NODE),
                ("audio-params", FORMAT_NODE),
                ("audio-codec", FORMAT_STRING),
                ("duration", FORMAT_DOUBLE),
            ])
            .unwrap();
            mpv.request_log_messages("warn").unwrap();
            let source = path.to_string_lossy();
            mpv.command(&["loadfile", &source, "replace"]).unwrap();
            let playlist_id = current_playlist_id(&mpv).unwrap();

            let deadline = Instant::now() + Duration::from_secs(30);
            let mut loaded: Option<Value> = None;
            let mut end = None;
            let mut errors = Vec::new();
            let mut max_time = 0.0_f64;
            let mut latest_tracks = Value::Null;
            let mut latest_params = Value::Null;
            let mut latest_audio_codec = Value::Null;
            let mut latest_duration = Value::Null;
            while Instant::now() < deadline && end.is_none() {
                if let Some(time) = mpv
                    .get("time-pos")
                    .and_then(|value| value.as_f64())
                    .filter(|time| time.is_finite() && *time >= 0.0)
                {
                    max_time = max_time.max(time);
                }
                if let Some(tracks) = mpv
                    .get("track-list")
                    .filter(|value| value.as_array().is_some_and(|tracks| !tracks.is_empty()))
                {
                    if latest_tracks.is_null()
                        || track_detail(&tracks) > track_detail(&latest_tracks)
                    {
                        latest_tracks = tracks;
                    }
                }
                if let Some(params) = mpv
                    .get("audio-params")
                    .filter(|value| value.as_object().is_some_and(|params| !params.is_empty()))
                {
                    latest_params = params;
                }
                if let Some(codec) = mpv.get_string("audio-codec") {
                    latest_audio_codec = Value::String(codec);
                }
                if let Some(duration) = mpv
                    .get("duration")
                    .filter(|value| value.as_f64().is_some_and(|duration| duration > 0.0))
                {
                    latest_duration = duration;
                }
                let event = mpv.wait_event(0.05);
                match event.id {
                    EVENT_LOG_MESSAGE => {
                        if let Some((prefix, level, text)) = event.log {
                            if matches!(level.as_str(), "error" | "fatal") {
                                errors.push(format!("{prefix}: {text}"));
                            }
                        }
                    }
                    EVENT_PROPERTY_CHANGE => {
                        if let Some((name, value)) = event.property {
                            match name.as_str() {
                                "track-list" => {
                                    if value.as_array().is_some_and(|tracks| !tracks.is_empty())
                                        && (latest_tracks.is_null()
                                            || track_detail(&value) > track_detail(&latest_tracks))
                                    {
                                        latest_tracks = value;
                                    }
                                }
                                "audio-params"
                                    if value
                                        .as_object()
                                        .is_some_and(|params| !params.is_empty()) =>
                                {
                                    latest_params = value
                                }
                                "audio-codec" if value.as_str().is_some() => {
                                    latest_audio_codec = value
                                }
                                "duration"
                                    if value.as_f64().is_some_and(|duration| duration > 0.0) =>
                                {
                                    latest_duration = value
                                }
                                _ => {}
                            }
                        }
                    }
                    EVENT_FILE_LOADED => {
                        loaded = Some(json!({
                            "audioCodec": latest_audio_codec,
                            "audioParams": latest_params,
                            "trackList": latest_tracks,
                            "duration": latest_duration,
                            "hwdecCurrent": mpv.get_string("hwdec-current"),
                        }));
                    }
                    EVENT_END_FILE => {
                        end = event.end_file;
                        break;
                    }
                    EVENT_SHUTDOWN => errors.push(format!("unexpected shutdown: {}", event.name)),
                    _ => {}
                }
            }
            let mut loaded =
                loaded.unwrap_or_else(|| panic!("file-loaded was not emitted for {source}"));
            if !latest_tracks.is_null() {
                loaded["trackList"] = latest_tracks;
            }
            if !latest_params.is_null() {
                loaded["audioParams"] = latest_params;
            }
            if !latest_audio_codec.is_null() {
                loaded["audioCodec"] = latest_audio_codec;
            }
            if !latest_duration.is_null() {
                loaded["duration"] = latest_duration;
            }
            eprintln!("QA decode state {source}: {loaded}; end={end:?}; maxTime={max_time}; errors={errors:?}");
            let end = end.unwrap_or_else(|| panic!("decode ended without end-file for {source}"));
            assert_eq!(
                end.reason, END_FILE_REASON_EOF,
                "decode failed for {source}: {errors:?}"
            );
            assert_eq!(end.error, 0, "decode failed for {source}: {errors:?}");
            assert_eq!(
                end.playlist_entry_id, playlist_id,
                "end-file belonged to another playlist entry for {source}"
            );
            assert!(
                errors.is_empty(),
                "libmpv reported decode errors for {source}: {errors:?}"
            );
            let params = loaded["audioParams"]
                .as_object()
                .expect("decoder produced no audio params");
            assert!(
                params
                    .get("channel-count")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    > 0
            );
            assert!(
                params
                    .get("samplerate")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    > 0
            );
            if loaded["trackList"]
                .as_array()
                .is_some_and(|tracks| tracks.iter().any(|track| track["type"] == "video"))
            {
                assert!(loaded["hwdecCurrent"].is_null() || loaded["hwdecCurrent"] == "no");
            }
            assert!(loaded["duration"].as_f64().unwrap_or(0.0) > 0.0);
            eprintln!("QA decode {source}: {loaded}; maxTime={max_time}");
            json!({
                "file": source,
                "loaded": loaded,
                "endFile": {
                    "reason": end.reason,
                    "error": end.error,
                    "playlistEntryId": end.playlist_entry_id
                },
                "maxTime": max_time
            })
        }

        let dll = bundled_libmpv_path();
        let cases = [
            ("DTS", "LAMPA_DTS_QA", "dts", "dca"),
            ("DTS-HD MA", "LAMPA_DTSHD_QA", "dts", "dca"),
            ("TrueHD", "LAMPA_TRUEHD_QA", "truehd", "truehd"),
        ];
        for (label, variable, codec, decoder) in cases {
            let path = std::env::var_os(variable)
                .map(PathBuf::from)
                .unwrap_or_else(|| panic!("set {variable} to a local {label} QA stream"));
            let proof = decode(&dll, &path);
            let audio = proof["loaded"]["trackList"]
                .as_array()
                .and_then(|tracks| {
                    tracks.iter().find(|track| {
                        track.get("type").and_then(Value::as_str) == Some("audio")
                            && track.get("selected").and_then(Value::as_bool) == Some(true)
                    })
                })
                .unwrap_or_else(|| panic!("{label} did not expose a selected audio track"));
            assert_eq!(audio["codec"], codec, "{label} codec mismatch");
            assert_eq!(audio["decoder"], decoder, "{label} decoder mismatch");
            match label {
                "DTS-HD MA" => assert_eq!(proof["loaded"]["audioParams"]["format"], "s32p"),
                "TrueHD" => assert_eq!(proof["loaded"]["audioParams"]["format"], "s32"),
                _ => {}
            }
            eprintln!("verified {label} software decode through bundled libmpv/FFmpeg");
        }
    }

    #[test]
    fn only_eof_produces_ended_and_error_reason_produces_error() {
        assert!(!end_file_is_error(END_FILE_REASON_EOF, 0));
        assert!(end_file_is_error(END_FILE_REASON_ERROR, -1));
        assert!(end_file_is_error(END_FILE_REASON_EOF, -14));
        assert!(!finite(f64::NAN).is_some());
    }

    /// End-to-end proof for header-gated HLS: an origin that answers 403 unless
    /// the Referer matches is played only when every manifest child URI is
    /// rewritten through the loopback header proxy.
    #[test]
    #[ignore = "requires the bundled DLL and LAMPA_HLS_QA media"]
    fn bundled_libmpv_plays_hls_through_the_header_proxy() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        let fixture = PathBuf::from(
            std::env::var_os("LAMPA_HLS_QA").expect("LAMPA_HLS_QA must point at the HLS QA folder"),
        );
        let segment = std::fs::read(fixture.join("seg1.ts")).expect("HLS QA segment is readable");
        let playlist = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:2.0,\nseg1.ts\n#EXT-X-ENDLIST\n".to_string();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let server_stop = Arc::clone(&stop);
        let server = thread::spawn(move || {
            for stream in listener.incoming() {
                if server_stop.load(Ordering::Acquire) {
                    break;
                }
                let Ok(mut stream) = stream else { break };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    request.push_str(&line);
                }
                let authorized = request
                    .lines()
                    .any(|line| line.eq_ignore_ascii_case("referer: https://player.test/"));
                let target = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/")
                    .to_string();
                let _ = if !authorized {
                    write!(
                        stream,
                        "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                } else if target.starts_with("/live/master.m3u8") {
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        playlist.len()
                    )
                    .and_then(|_| stream.write_all(playlist.as_bytes()))
                } else if target.starts_with("/live/seg1.ts") {
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        segment.len()
                    )
                    .and_then(|_| stream.write_all(&segment))
                } else {
                    write!(
                        stream,
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                };
                let _ = stream.flush();
            }
        });

        let proxy = proxy::HeaderProxy::start(
            Url::parse(&format!("http://{address}/live/master.m3u8")).unwrap(),
            &HttpHeaders(vec![protocol::HttpHeader {
                name: "Referer".into(),
                value: "https://player.test/".into(),
            }]),
        )
        .unwrap();

        let mut mpv = Mpv::load(&bundled_libmpv_path()).unwrap();
        for (name, value) in [
            ("config", "no"),
            ("load-scripts", "no"),
            ("ytdl", "no"),
            ("vo", "null"),
            ("ao", "null"),
            ("hwdec", "no"),
            ("idle", "yes"),
        ] {
            mpv.option(name, value).unwrap();
        }
        mpv.initialize().unwrap();
        mpv.command(&["loadfile", proxy.url(), "replace"]).unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            assert!(
                Instant::now() < deadline,
                "libmpv did not load the header-gated HLS manifest"
            );
            match mpv.wait_event(0.05).id {
                EVENT_FILE_LOADED => break,
                EVENT_END_FILE => panic!("header-gated HLS manifest failed to load"),
                EVENT_SHUTDOWN => panic!("libmpv shut down before loading HLS"),
                _ => {}
            }
        }
        let duration = mpv
            .get("duration")
            .and_then(|value| value.as_f64())
            .unwrap_or(0.0);
        assert!(duration >= 1.5, "HLS duration was {duration}");
        let has_video = mpv
            .get("track-list")
            .and_then(|value| value.as_array().cloned())
            .is_some_and(|tracks| {
                tracks.iter().any(|track| {
                    track.get("type").and_then(Value::as_str) == Some("video")
                        && track.get("selected").and_then(Value::as_bool) == Some(true)
                })
            });
        assert!(has_video, "HLS segment produced no selected video track");
        mpv.destroy();
        stop.store(true, Ordering::Release);
        let _ = std::net::TcpStream::connect(address);
        server.join().unwrap();
        drop(proxy);
    }
}
