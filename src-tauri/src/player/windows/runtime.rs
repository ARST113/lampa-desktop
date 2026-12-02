#[path = "runtime/proxy.rs"]
mod proxy;

use super::protocol::{self, HttpHeaders, PlayRequest, Rect, TrackRequest};
use super::subtitles::{self, LoadedSubtitle, SubtitleOverlay};
use super::tracks::{self, TrackInfo, TrackKind};
use super::window::{owner_sync_interval, VideoWindow};
use proxy::HeaderProxy;
use serde_json::{json, Map, Value};
use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};
use url::Url;
use windows::core::{IUnknown, IUnknown_Vtbl, Interface, BSTR, GUID, HRESULT};
use windows::Win32::Foundation::{HWND, LPARAM, RPC_E_CHANGED_MODE, WPARAM};
use windows::Win32::Media::MediaFoundation::{
    CLSID_MFMediaEngineClassFactory, IMFMediaEngine, IMFMediaEngineClassFactory,
    IMFMediaEngineNotify, IMFMediaEngineNotify_Vtbl, MFCreateAttributes, MFShutdown, MFStartup,
    MFSTARTUP_FULL, MF_MEDIA_ENGINE_AUDIOONLY, MF_MEDIA_ENGINE_CALLBACK, MF_MEDIA_ENGINE_CANPLAY,
    MF_MEDIA_ENGINE_CANPLAY_MAYBE, MF_MEDIA_ENGINE_CANPLAY_NOT_SUPPORTED,
    MF_MEDIA_ENGINE_CANPLAY_PROBABLY, MF_MEDIA_ENGINE_ERR_ABORTED, MF_MEDIA_ENGINE_ERR_DECODE,
    MF_MEDIA_ENGINE_ERR_ENCRYPTED, MF_MEDIA_ENGINE_ERR_NETWORK, MF_MEDIA_ENGINE_ERR_NOERROR,
    MF_MEDIA_ENGINE_ERR_SRC_NOT_SUPPORTED, MF_MEDIA_ENGINE_EVENT_BUFFERINGENDED,
    MF_MEDIA_ENGINE_EVENT_BUFFERINGSTARTED, MF_MEDIA_ENGINE_EVENT_DURATIONCHANGE,
    MF_MEDIA_ENGINE_EVENT_ENDED, MF_MEDIA_ENGINE_EVENT_ERROR,
    MF_MEDIA_ENGINE_EVENT_FIRSTFRAMEREADY, MF_MEDIA_ENGINE_EVENT_FORMATCHANGE,
    MF_MEDIA_ENGINE_EVENT_LOADEDMETADATA, MF_MEDIA_ENGINE_EVENT_PAUSE, MF_MEDIA_ENGINE_EVENT_PLAY,
    MF_MEDIA_ENGINE_EVENT_PLAYING, MF_MEDIA_ENGINE_EVENT_SEEKED, MF_MEDIA_ENGINE_EVENT_SEEKING,
    MF_MEDIA_ENGINE_EVENT_TIMEUPDATE, MF_MEDIA_ENGINE_EVENT_TRACKSCHANGE,
    MF_MEDIA_ENGINE_PLAYBACK_HWND, MF_MEDIA_ENGINE_READY_HAVE_METADATA, MF_VERSION,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, PeekMessageW, PostMessageW, TranslateMessage, MSG, PM_REMOVE, WM_APP,
};

const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(15);
const ENGINE_MESSAGE: u32 = WM_APP + 1;
const EVENT_LOADED_METADATA: u32 = MF_MEDIA_ENGINE_EVENT_LOADEDMETADATA.0 as u32;
const EVENT_DURATION_CHANGE: u32 = MF_MEDIA_ENGINE_EVENT_DURATIONCHANGE.0 as u32;
const EVENT_TIME_UPDATE: u32 = MF_MEDIA_ENGINE_EVENT_TIMEUPDATE.0 as u32;
const EVENT_SEEKED: u32 = MF_MEDIA_ENGINE_EVENT_SEEKED.0 as u32;
const EVENT_PLAYING: u32 = MF_MEDIA_ENGINE_EVENT_PLAYING.0 as u32;
const EVENT_PAUSE: u32 = MF_MEDIA_ENGINE_EVENT_PAUSE.0 as u32;
const EVENT_PLAY: u32 = MF_MEDIA_ENGINE_EVENT_PLAY.0 as u32;
const EVENT_ENDED: u32 = MF_MEDIA_ENGINE_EVENT_ENDED.0 as u32;
const EVENT_ERROR: u32 = MF_MEDIA_ENGINE_EVENT_ERROR.0 as u32;
const EVENT_TRACKS_CHANGE: u32 = MF_MEDIA_ENGINE_EVENT_TRACKSCHANGE.0 as u32;
const EVENT_FORMAT_CHANGE: u32 = MF_MEDIA_ENGINE_EVENT_FORMATCHANGE.0 as u32;
const EVENT_FIRST_FRAME_READY: u32 = MF_MEDIA_ENGINE_EVENT_FIRSTFRAMEREADY.0 as u32;
const EVENT_BUFFERING_STARTED: u32 = MF_MEDIA_ENGINE_EVENT_BUFFERINGSTARTED.0 as u32;
const EVENT_BUFFERING_ENDED: u32 = MF_MEDIA_ENGINE_EVENT_BUFFERINGENDED.0 as u32;
const EVENT_SEEKING: u32 = MF_MEDIA_ENGINE_EVENT_SEEKING.0 as u32;
const BACKEND: &str = "windows-media-foundation";

type Response = Result<Value, String>;
type ResponseSender = Sender<Response>;

static RUNTIME: OnceLock<Mutex<Option<PlayerHandle>>> = OnceLock::new();
static OPERATION_LOCK: Mutex<()> = Mutex::new(());

struct PlayerHandle {
    tx: Sender<WorkerCommand>,
    join: Option<JoinHandle<()>>,
    window_label: String,
}

impl PlayerHandle {
    fn sender(&self) -> Sender<WorkerCommand> {
        self.tx.clone()
    }
}

enum WorkerCommand {
    Play(PlayRequest, ResponseSender),
    Action(String, Map<String, Value>, ResponseSender),
    Status(ResponseSender),
    Stop(ResponseSender),
}

pub fn play(app: AppHandle, request: PlayRequest) -> Response {
    let _operation = operation_lock();
    let label = request.window_label.clone();
    let existing = runtime_snapshot();

    if let Some((tx, current_label, finished)) = existing {
        if current_label == label && !finished {
            let (response_tx, response_rx) = response_channel();
            if tx
                .send(WorkerCommand::Play(request.clone(), response_tx))
                .is_ok()
            {
                let result = receive(response_rx, "play");
                if result.is_err() {
                    // A partially configured source must not survive to make the
                    // frontend's old-session cleanup fail with ERR_STALE_SESSION.
                    if let Some(old) = runtime_lock().take() {
                        let _ = stop_handle(old);
                    }
                }
                return result;
            }
        }
        let old = runtime_lock().take();
        if let Some(old) = old {
            let _ = stop_handle(old);
        }
    }

    let (tx, rx) = mpsc::channel::<WorkerCommand>();
    let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
    let worker_app = app.clone();
    let worker_label = label.clone();
    let join = thread::Builder::new()
        .name(format!("lampa-native-player-{worker_label}"))
        .spawn(move || {
            let result = (|| -> Result<(), String> {
                let mut worker =
                    Worker::new(worker_app, &worker_label, request.rect, request.fullscreen)?;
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
        .map_err(|error| format!("cannot start native player thread: {error}"))?;

    match ready_rx.recv_timeout(STARTUP_TIMEOUT) {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            return Err(error);
        }
        Err(_) => {
            let (response_tx, _response_rx) = response_channel();
            let _ = tx.send(WorkerCommand::Stop(response_tx));
            return Err("native player startup timed out".into());
        }
    }

    let handle = PlayerHandle {
        tx: tx.clone(),
        join: Some(join),
        window_label: label,
    };
    *runtime_lock() = Some(handle);
    let (response_tx, response_rx) = response_channel();
    if tx.send(WorkerCommand::Play(request, response_tx)).is_err() {
        if let Some(handle) = runtime_lock().take() {
            let _ = stop_handle(handle);
        }
        return Err("native player worker stopped during startup".into());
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
    action: String,
    params: Map<String, Value>,
) -> Response {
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
    if action == "stop" {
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

    let tx = runtime_snapshot().map(|(tx, _, _)| tx);
    let tx = tx.ok_or_else(|| "ERR_NO_SESSION: there is no active native player".to_string())?;
    let (response_tx, response_rx) = response_channel();
    tx.send(WorkerCommand::Action(action, params, response_tx))
        .map_err(|_| "ERR_PLAYER_STOPPED: native player worker is unavailable".to_string())?;
    receive(response_rx, "command")
}

pub fn status(_app: AppHandle, expected_session: Option<String>) -> Response {
    let _operation = operation_lock();
    let tx = runtime_snapshot().map(|(tx, _, _)| tx);
    let Some(tx) = tx else {
        if expected_session.is_some() {
            return Err("ERR_NO_SESSION: there is no active native player".into());
        }
        return Ok(idle_status());
    };
    let (response_tx, response_rx) = response_channel();
    tx.send(WorkerCommand::Status(response_tx))
        .map_err(|_| "ERR_PLAYER_STOPPED: native player worker is unavailable".to_string())?;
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

pub fn capabilities() -> Response {
    let _com = ComApartment::new()?;
    let _mf = MediaFoundation::new()?;
    let generation = Arc::new(AtomicU64::new(1));
    let notify = EngineNotify::new(None, generation.clone());
    let (engine, _engine_ex) = create_engine(None, true, &notify)?;

    const CODECS: &[(&str, &str)] = &[
        ("h264", "video/mp4; codecs=\"avc1.42E01E\""),
        ("hevc", "video/mp4; codecs=\"hvc1\""),
        ("aac", "audio/mp4; codecs=\"mp4a.40.2\""),
        ("ac3", "audio/ac3"),
        ("eac3", "audio/eac3"),
        ("mp3", "audio/mpeg"),
        ("flac", "audio/flac"),
        ("opus", "audio/ogg; codecs=\"opus\""),
        ("vorbis", "audio/ogg; codecs=\"vorbis\""),
        ("vp9", "video/webm; codecs=\"vp9\""),
    ];
    let mut codecs = Map::new();
    for (name, mime) in CODECS {
        let answer = unsafe { engine.CanPlayType(&BSTR::from(*mime)) }
            .map_err(|error| format!("codec probe failed for {name}: {error}"))?;
        let supported = answer == MF_MEDIA_ENGINE_CANPLAY_PROBABLY;
        codecs.insert(
            (*name).to_string(),
            json!({
                "mime": mime,
                "supported": supported,
                "answer": canplay_name(answer),
            }),
        );
    }
    unsafe { engine.Shutdown() }
        .map_err(|error| format!("cannot shut down codec probe engine: {error}"))?;

    Ok(capabilities_data(codecs))
}

fn capabilities_data(codecs: Map<String, Value>) -> Value {
    json!({
        "available": true,
        "supported": true,
        "native": true,
        "platform": "windows",
        "source": BACKEND,
        "backend": BACKEND,
        "commands": ["play", "pause", "stop", "seek", "volume", "speed", "fullscreen", "subtitle"],
        "events": ["timeupdate", "durationchange", "ended", "error", "tracks", "subtitle", "ready", "fullscreen"],
        "headers": true,
        "httpRange": true,
        "nativeWindow": true,
        "embeddedTracks": true,
        "externalSubtitles": ["srt", "webvtt"],
        "codecs": codecs,
    })
}

fn canplay_name(answer: MF_MEDIA_ENGINE_CANPLAY) -> &'static str {
    match answer {
        MF_MEDIA_ENGINE_CANPLAY_PROBABLY => "probably",
        MF_MEDIA_ENGINE_CANPLAY_MAYBE => "maybe",
        MF_MEDIA_ENGINE_CANPLAY_NOT_SUPPORTED => "no",
        _ => "unknown",
    }
}

fn idle_status() -> Value {
    json!({
        "sessionId": null,
        "backend": "none",
        "state": "idle",
        "url": "",
        "currentTime": 0,
        "duration": null,
        "paused": true,
        "ready": false,
        "fullscreen": false,
        "tracks": [],
        "audio": [],
        "subtitles": [],
    })
}

fn response_channel() -> (ResponseSender, Receiver<Response>) {
    mpsc::channel()
}

fn receive(rx: Receiver<Response>, operation: &str) -> Response {
    rx.recv_timeout(RESPONSE_TIMEOUT)
        .map_err(|error| match error {
            RecvTimeoutError::Timeout => format!("native player {operation} timed out"),
            RecvTimeoutError::Disconnected => format!("native player {operation} worker stopped"),
        })?
}

fn stop_handle(mut handle: PlayerHandle) -> Response {
    let (response_tx, response_rx) = response_channel();
    let response = if handle.tx.send(WorkerCommand::Stop(response_tx)).is_ok() {
        receive(response_rx, "stop")
    } else {
        Err("native player worker stopped before shutdown".into())
    };
    // Join only after a completed handshake (or an already finished worker).
    // A timed-out COM operation must not block a Tauri command indefinitely.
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
    let finished = runtime_lock().as_ref().and_then(|handle| {
        handle
            .join
            .as_ref()
            .is_some_and(JoinHandle::is_finished)
            .then(|| (handle.sender(), handle.window_label.clone()))
    });
    if let Some((tx, label)) = finished {
        let dead = runtime_lock().take();
        drop(dead);
        return Some((tx, label, true));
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

fn operation_lock() -> MutexGuard<'static, ()> {
    OPERATION_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct ComApartment {
    initialized: bool,
}

impl ComApartment {
    fn new() -> Result<Self, String> {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr == RPC_E_CHANGED_MODE {
            return Err("native player requires a dedicated STA COM thread".into());
        }
        hr.ok()
            .map_err(|error| format!("cannot initialize COM: {error}"))?;
        Ok(Self { initialized: true })
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        if self.initialized {
            unsafe { CoUninitialize() };
        }
    }
}

struct MediaFoundation;

impl MediaFoundation {
    fn new() -> Result<Self, String> {
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }
            .map_err(|error| format!("cannot start Media Foundation: {error}"))?;
        Ok(Self)
    }
}

impl Drop for MediaFoundation {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
        }
    }
}

// Keep the callback on windows 0.61 even when Tauri pulls in windows-core 0.62.
// The vtable ABI is the standard IUnknown + IMFMediaEngineNotify ABI; using an
// explicit table avoids the cross-version trait generated by #[implement].
#[repr(C)]
struct EngineNotifyState {
    vtable: *const IMFMediaEngineNotify_Vtbl,
    references: AtomicU32,
    hwnd: Option<HWND>,
    generation: Arc<AtomicU64>,
}

static ENGINE_NOTIFY_VTABLE: IMFMediaEngineNotify_Vtbl = IMFMediaEngineNotify_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: query_engine_notify,
        AddRef: add_ref_engine_notify,
        Release: release_engine_notify,
    },
    EventNotify: notify_engine_event,
};

struct EngineNotify(IMFMediaEngineNotify);

impl EngineNotify {
    fn new(hwnd: Option<HWND>, generation: Arc<AtomicU64>) -> Self {
        let mut state = Box::new(EngineNotifyState {
            vtable: std::ptr::null(),
            references: AtomicU32::new(1),
            hwnd,
            generation,
        });
        state.vtable = &ENGINE_NOTIFY_VTABLE;
        let raw = Box::into_raw(state).cast::<c_void>();
        // SAFETY: raw points at a repr(C) object whose first field is its vtable.
        Self(unsafe { IMFMediaEngineNotify::from_raw(raw) })
    }
}

const S_OK: HRESULT = HRESULT(0);
const E_NOINTERFACE: HRESULT = HRESULT(0x8000_0402u32 as i32);
const E_POINTER: HRESULT = HRESULT(0x8000_0403u32 as i32);

unsafe extern "system" fn query_engine_notify(
    this: *mut c_void,
    iid: *const GUID,
    interface: *mut *mut c_void,
) -> HRESULT {
    if iid.is_null() || interface.is_null() {
        return E_POINTER;
    }
    let supported =
        *iid == <IUnknown as Interface>::IID || *iid == <IMFMediaEngineNotify as Interface>::IID;
    if !supported {
        return E_NOINTERFACE;
    }
    // SAFETY: the caller supplied a valid output pointer and retains this reference.
    unsafe {
        *interface = this;
        add_ref_engine_notify(this);
    }
    S_OK
}

unsafe extern "system" fn add_ref_engine_notify(this: *mut c_void) -> u32 {
    // SAFETY: every COM caller holds a live reference to this allocation.
    let state = unsafe { &*this.cast::<EngineNotifyState>() };
    state
        .references
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
            (count != u32::MAX).then_some(count + 1)
        })
        .unwrap_or(u32::MAX)
        .saturating_add(1)
}

unsafe extern "system" fn release_engine_notify(this: *mut c_void) -> u32 {
    // SAFETY: the caller relinquishes exactly one live reference. The state is
    // not touched after fetch_sub; only the thread dropping the last reference frees it.
    let state = unsafe { &*this.cast::<EngineNotifyState>() };
    let previous = state.references.fetch_sub(1, Ordering::AcqRel);
    debug_assert!(previous > 0);
    if previous == 1 {
        drop(unsafe { Box::from_raw(this as *mut EngineNotifyState) });
        0
    } else {
        previous - 1
    }
}

unsafe extern "system" fn notify_engine_event(
    this: *mut c_void,
    event: u32,
    _param1: usize,
    _param2: u32,
) -> HRESULT {
    if this.is_null() {
        return E_POINTER;
    }
    // SAFETY: Media Foundation invokes the callback while holding a COM reference.
    let state = unsafe { &*this.cast::<EngineNotifyState>() };
    let Some(hwnd) = state.hwnd else {
        return S_OK;
    };
    let generation = LPARAM(state.generation.load(Ordering::Acquire) as isize);
    let _ = unsafe {
        PostMessageW(
            Some(hwnd),
            ENGINE_MESSAGE,
            WPARAM(event as usize),
            generation,
        )
    };
    S_OK
}

fn create_engine(
    hwnd: Option<HWND>,
    audio_only: bool,
    notify: &EngineNotify,
) -> Result<
    (
        IMFMediaEngine,
        windows::Win32::Media::MediaFoundation::IMFMediaEngineEx,
    ),
    String,
> {
    let mut attributes = None;
    unsafe { MFCreateAttributes(&mut attributes, 4) }
        .map_err(|error| format!("cannot create Media Engine attributes: {error}"))?;
    let attributes =
        attributes.ok_or_else(|| "Media Foundation returned no attributes".to_string())?;
    unsafe {
        let callback = notify
            .0
            .cast::<IUnknown>()
            .map_err(|error| format!("cannot expose Media Engine callback: {error}"))?;
        attributes
            .SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &callback)
            .map_err(|error| format!("cannot set Media Engine callback: {error}"))?;
        if let Some(hwnd) = hwnd {
            attributes
                .SetUINT64(&MF_MEDIA_ENGINE_PLAYBACK_HWND, hwnd.0 as u64)
                .map_err(|error| format!("cannot set native video surface: {error}"))?;
        }
    }
    let factory = unsafe {
        CoCreateInstance::<_, IMFMediaEngineClassFactory>(
            &CLSID_MFMediaEngineClassFactory,
            None,
            CLSCTX_INPROC_SERVER,
        )
    }
    .map_err(|error| format!("cannot create Media Engine class factory: {error}"))?;
    let flags = if audio_only {
        MF_MEDIA_ENGINE_AUDIOONLY.0 as u32
    } else {
        0
    };
    let engine = unsafe { factory.CreateInstance(flags, &attributes) }
        .map_err(|error| format!("cannot create Media Engine: {error}"))?;
    let engine_ex = match engine.cast::<windows::Win32::Media::MediaFoundation::IMFMediaEngineEx>()
    {
        Ok(engine_ex) => engine_ex,
        Err(error) => {
            unsafe {
                let _ = engine.Shutdown();
            }
            return Err(format!(
                "Media Engine stream selection is unavailable: {error}"
            ));
        }
    };
    Ok((engine, engine_ex))
}

struct Worker {
    app: AppHandle,
    engine: IMFMediaEngine,
    engine_ex: windows::Win32::Media::MediaFoundation::IMFMediaEngineEx,
    notify: EngineNotify,
    video: Option<VideoWindow>,
    overlay: Option<SubtitleOverlay>,
    session_id: String,
    url: String,
    source_headers: HttpHeaders,
    header_proxy: Option<HeaderProxy>,
    pending_seek: Option<f64>,
    pending_autoplay: bool,
    title: Option<String>,
    state: String,
    ready_emitted: bool,
    last_tracks: Vec<TrackInfo>,
    subtitles: Vec<LoadedSubtitle>,
    selected_external: Option<usize>,
    pending_audio: Option<TrackRequest>,
    pending_subtitle: Option<TrackRequest>,
    generation: Arc<AtomicU64>,
    _com: ComApartment,
    _mf: MediaFoundation,
}

impl Worker {
    fn new(
        app: AppHandle,
        window_label: &str,
        rect: Option<Rect>,
        fullscreen: bool,
    ) -> Result<Self, String> {
        let _com = ComApartment::new()?;
        let _mf = MediaFoundation::new()?;
        let mut video = VideoWindow::new(&app, window_label, rect, fullscreen)?;
        let hwnd = video.hwnd();
        let overlay = SubtitleOverlay::new(hwnd, video.rect().width, video.rect().height)?;
        let generation = Arc::new(AtomicU64::new(1));
        let notify = EngineNotify::new(Some(hwnd), generation.clone());
        let (engine, engine_ex) = create_engine(Some(hwnd), false, &notify)?;
        unsafe { engine_ex.EnableTimeUpdateTimer(true) }
            .map_err(|error| format!("cannot enable playback time updates: {error}"))?;
        video
            .show()
            .map_err(|error| format!("cannot show native video window: {error}"))?;

        Ok(Self {
            app,
            engine,
            engine_ex,
            notify,
            video: Some(video),
            overlay: Some(overlay),
            session_id: next_session_id(),
            url: String::new(),
            source_headers: HttpHeaders::default(),
            header_proxy: None,
            pending_seek: None,
            pending_autoplay: false,
            title: None,
            state: "idle".into(),
            ready_emitted: false,
            last_tracks: Vec::new(),
            subtitles: Vec::new(),
            selected_external: None,
            pending_audio: None,
            pending_subtitle: None,
            generation,
            _com,
            _mf,
        })
    }

    fn run(&mut self, rx: Receiver<WorkerCommand>) {
        let mut last_sync = Instant::now();
        loop {
            let mut message = MSG::default();
            while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() } {
                unsafe {
                    if message.message == ENGINE_MESSAGE {
                        let event = message.wParam.0 as u32;
                        let generation = message.lParam.0 as u64;
                        if generation == self.generation.load(Ordering::Acquire) {
                            self.on_event(event);
                        }
                    }
                    let _ = TranslateMessage(&message);
                    let _ = DispatchMessageW(&message);
                }
            }
            if last_sync.elapsed() >= owner_sync_interval() {
                if let Some(video) = self.video.as_mut() {
                    let old_rect = video.rect();
                    match video.sync_owner() {
                        Ok(true) if video.rect() != old_rect => {
                            let rect = video.rect();
                            if let Some(overlay) = self.overlay.as_ref() {
                                let _ = overlay.resize(rect.width, rect.height);
                            }
                        }
                        Ok(true) => {}
                        _ => break,
                    }
                }
                last_sync = Instant::now();
            }

            match rx.recv_timeout(Duration::from_millis(16)) {
                Ok(WorkerCommand::Play(request, response)) => {
                    let result = self.play(request);
                    let _ = response.send(result);
                }
                Ok(WorkerCommand::Action(action, params, response)) => {
                    let result = self.action(&action, &params);
                    let _ = response.send(result);
                }
                Ok(WorkerCommand::Status(response)) => {
                    let _ = response.send(Ok(self.snapshot()));
                }
                Ok(WorkerCommand::Stop(response)) => {
                    self.state = "stopped".into();
                    self.paused_now();
                    let _ = response.send(Ok(self.snapshot()));
                    break;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
    }

    fn play(&mut self, request: PlayRequest) -> Response {
        let loaded_subtitles = request
            .subtitles
            .iter()
            .cloned()
            .enumerate()
            .map(|(index, definition)| {
                let headers = request.headers.for_url(&request.url, &definition.url);
                subtitles::load_with_headers(definition, headers).map(|mut subtitle| {
                    subtitle.index = index;
                    subtitle
                })
            })
            .collect::<Result<Vec<_>, _>>()?;

        unsafe { self.engine.Pause() }
            .map_err(|error| format!("cannot pause previous media source: {error}"))?;
        let proxy = if request.headers.is_empty() {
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
        self.generation.fetch_add(1, Ordering::Release);
        self.session_id = next_session_id();
        self.url = request.url;
        self.source_headers = request.headers.clone();
        self.header_proxy = proxy;
        self.pending_seek = (request.start > 0.0).then_some(request.start);
        self.pending_autoplay = false;
        self.title = request.title;
        self.state = "loading".into();
        self.ready_emitted = false;
        self.last_tracks.clear();
        self.subtitles = loaded_subtitles;
        self.selected_external = None;
        self.pending_audio = request.audio_track;
        self.pending_subtitle = request.subtitle_track;
        if let Some(overlay) = self.overlay.as_mut() {
            overlay.set_text(None);
        }

        if let Some(video) = self.video.as_mut() {
            if let Some(rect) = request.rect {
                video.set_rect(rect)?;
            }
            video.set_fullscreen(request.fullscreen)?;
            let rect = video.rect();
            if let Some(overlay) = self.overlay.as_ref() {
                overlay.resize(rect.width, rect.height)?;
            }
            video.show()?;
        }

        unsafe {
            self.engine
                .SetSource(&BSTR::from(source_url.as_str()))
                .map_err(|error| format!("cannot set media source: {error}"))?;
            self.engine
                .SetVolume(request.volume)
                .map_err(|error| format!("cannot set initial volume: {error}"))?;
            self.engine
                .SetMuted(request.muted)
                .map_err(|error| format!("cannot set initial mute state: {error}"))?;
            self.engine
                .SetPlaybackRate(request.rate)
                .map_err(|error| format!("cannot set initial playback rate: {error}"))?;
            self.engine
                .SetAutoPlay(false)
                .map_err(|error| format!("cannot configure autoplay: {error}"))?;
            self.engine
                .Load()
                .map_err(|error| format!("cannot load media source: {error}"))?;
            if request.autoplay {
                if self.pending_seek.is_some() {
                    self.pending_autoplay = true;
                } else {
                    self.engine
                        .Play()
                        .map_err(|error| format!("cannot start playback: {error}"))?;
                }
            }
        }
        Ok(self.snapshot())
    }

    fn action(&mut self, action: &str, params: &Map<String, Value>) -> Response {
        let value = Value::Object(params.clone());
        match action {
            "play" | "resume" => {
                if self.state == "ended" {
                    unsafe { self.engine.SetCurrentTime(0.0) }
                        .map_err(|error| format!("cannot restart playback: {error}"))?;
                }
                if unsafe { self.engine.GetReadyState() }
                    < MF_MEDIA_ENGINE_READY_HAVE_METADATA.0 as u16
                {
                    self.pending_autoplay = true;
                } else {
                    unsafe { self.engine.Play() }
                        .map_err(|error| format!("cannot resume playback: {error}"))?;
                    self.state = "playing".into();
                }
            }
            "pause" => {
                self.pending_autoplay = false;
                unsafe { self.engine.Pause() }
                    .map_err(|error| format!("cannot pause playback: {error}"))?;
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
                if unsafe { self.engine.GetReadyState() }
                    < MF_MEDIA_ENGINE_READY_HAVE_METADATA.0 as u16
                {
                    self.pending_seek = Some(position);
                } else {
                    unsafe { self.engine.SetCurrentTime(position) }
                        .map_err(|error| format!("cannot seek media source: {error}"))?;
                    self.state = "seeking".into();
                }
                self.emit("timeupdate", self.playback_data());
            }
            "volume" => {
                let volume = finite_field(&value, "volume")?;
                if !(0.0..=1.0).contains(&volume) {
                    return Err("volume must be between 0 and 1".into());
                }
                unsafe { self.engine.SetVolume(volume) }
                    .map_err(|error| format!("cannot set volume: {error}"))?;
            }
            "mute" => {
                let muted = bool_field(&value, &["muted", "mute", "enabled"])?;
                unsafe { self.engine.SetMuted(muted) }
                    .map_err(|error| format!("cannot set mute state: {error}"))?;
            }
            "speed" | "rate" => {
                let rate =
                    finite_field(&value, "rate").or_else(|_| finite_field(&value, "speed"))?;
                if !(0.05..=16.0).contains(&rate) {
                    return Err("playback rate must be between 0.05 and 16".into());
                }
                unsafe { self.engine.SetPlaybackRate(rate) }
                    .map_err(|error| format!("cannot set playback rate: {error}"))?;
            }
            "fullscreen" => {
                let enabled = bool_field(&value, &["fullscreen", "enabled"])?;
                let video = self
                    .video
                    .as_mut()
                    .ok_or_else(|| "native video window is unavailable".to_string())?;
                video.set_fullscreen(enabled)?;
                let rect = video.rect();
                if let Some(overlay) = self.overlay.as_ref() {
                    overlay.resize(rect.width, rect.height)?;
                }
                self.emit("fullscreen", json!({"fullscreen": enabled}));
            }
            "set_rect" | "rect" => {
                let rect = protocol::parse_rect(&value)?;
                let video = self
                    .video
                    .as_mut()
                    .ok_or_else(|| "native video window is unavailable".to_string())?;
                video.set_rect(rect)?;
                let rect = video.rect();
                if let Some(overlay) = self.overlay.as_ref() {
                    overlay.resize(rect.width, rect.height)?;
                }
            }
            "audio_track" | "audio" => {
                let request =
                    TrackRequest::from_json(value.get("track").unwrap_or(&value), "audio_track")?
                        .ok_or_else(|| "audio_track expects a stream index or off".to_string())?;
                self.select_track(TrackKind::Audio, &request)?;
                self.refresh_tracks()?;
                self.emit("tracks", self.track_data());
            }
            "subtitle_track" | "subtitle" => {
                if value.get("subtitles").is_some() || value.get("url").is_some() {
                    let definitions = if value.get("subtitles").is_some() {
                        protocol::parse_subtitles(value.get("subtitles"))?
                    } else {
                        protocol::parse_subtitles(Some(&json!([value])))?
                    };
                    let loaded = definitions
                        .into_iter()
                        .enumerate()
                        .map(|(index, definition)| {
                            let headers = self.source_headers.for_url(&self.url, &definition.url);
                            subtitles::load_with_headers(definition, headers).map(|mut subtitle| {
                                subtitle.index = index;
                                subtitle
                            })
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    if loaded.is_empty() {
                        if value.get("enabled") == Some(&Value::Bool(false)) {
                            self.subtitles.clear();
                            self.select_track(TrackKind::Subtitle, &TrackRequest::Off)?;
                            self.refresh_tracks()?;
                            self.emit("tracks", self.track_data());
                            self.emit("subtitle", self.subtitle_data());
                            return Ok(self.snapshot());
                        }
                        return Err("subtitle command did not provide any subtitle files".into());
                    }
                    self.subtitles = loaded;
                    let request = if value.get("enabled") == Some(&Value::Bool(false)) {
                        TrackRequest::Off
                    } else {
                        TrackRequest::from_json(
                            value.get("track").unwrap_or(&Value::Null),
                            "subtitle_track",
                        )?
                        .unwrap_or(TrackRequest::External(0))
                    };
                    self.select_track(TrackKind::Subtitle, &request)?;
                } else if value.get("enabled") == Some(&Value::Bool(false)) {
                    self.select_track(TrackKind::Subtitle, &TrackRequest::Off)?;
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
                    self.select_track(TrackKind::Subtitle, &request)?;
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

    fn select_track(&mut self, kind: TrackKind, request: &TrackRequest) -> Result<(), String> {
        if kind == TrackKind::Subtitle {
            match request {
                TrackRequest::External(index) => {
                    if *index as usize >= self.subtitles.len() {
                        return Err(format!("external subtitle {index} is not available"));
                    }
                    tracks::disable_kind(&self.engine_ex, &self.last_tracks, TrackKind::Subtitle)?;
                    self.selected_external = Some(*index as usize);
                }
                TrackRequest::Embedded(_) => {
                    tracks::select_embedded_of_kind(
                        &self.engine_ex,
                        &self.last_tracks,
                        request,
                        TrackKind::Subtitle,
                    )?;
                    self.selected_external = None;
                }
                TrackRequest::Off => {
                    tracks::disable_kind(&self.engine_ex, &self.last_tracks, TrackKind::Subtitle)?;
                    self.selected_external = None;
                }
            }
            if let Some(overlay) = self.overlay.as_mut() {
                overlay.set_text(None);
            }
        } else {
            tracks::select_embedded_of_kind(
                &self.engine_ex,
                &self.last_tracks,
                request,
                TrackKind::Audio,
            )?;
        }
        Ok(())
    }

    fn apply_pending_tracks(&mut self) -> Result<(), String> {
        // Stream metadata must exist before either selection is validated. Audio
        // and subtitle failures are collected independently so one bad default
        // cannot prevent the other track from being applied.
        self.refresh_tracks()?;
        let mut errors = Vec::new();
        if let Some(request) = self.pending_audio.take() {
            if let Err(error) = tracks::select_embedded_of_kind(
                &self.engine_ex,
                &self.last_tracks,
                &request,
                TrackKind::Audio,
            ) {
                errors.push(error);
            }
        }
        if let Some(request) = self.pending_subtitle.take() {
            if let Err(error) = self.select_track(TrackKind::Subtitle, &request) {
                errors.push(error);
            }
        } else if let Some(index) = self
            .subtitles
            .iter()
            .position(|subtitle| subtitle.definition.default)
            .or(if self.subtitles.is_empty() {
                None
            } else {
                Some(0)
            })
        {
            if let Err(error) =
                self.select_track(TrackKind::Subtitle, &TrackRequest::External(index as u32))
            {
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

    fn refresh_tracks(&mut self) -> Result<(), String> {
        self.last_tracks = tracks::enumerate(&self.engine_ex)?;
        if self.selected_external.is_some() {
            for track in &mut self.last_tracks {
                if track.kind == TrackKind::Subtitle {
                    track.selected = false;
                }
            }
        }
        Ok(())
    }

    fn on_event(&mut self, event: u32) {
        let result = match event {
            EVENT_LOADED_METADATA => self.apply_ready_metadata(),
            EVENT_DURATION_CHANGE => {
                self.emit("durationchange", self.playback_data());
                Ok(())
            }
            EVENT_TIME_UPDATE | EVENT_SEEKED | EVENT_PLAYING | EVENT_PAUSE | EVENT_PLAY => {
                if event == EVENT_PAUSE {
                    self.state = "paused".into();
                } else if event == EVENT_PLAYING || event == EVENT_PLAY {
                    self.state = "playing".into();
                }
                self.emit_ready(false);
                self.update_overlay();
                self.emit("timeupdate", self.playback_data());
                Ok(())
            }
            EVENT_ENDED => {
                self.state = "ended".into();
                self.update_overlay();
                self.emit("timeupdate", self.playback_data());
                self.emit("ended", self.playback_data());
                Ok(())
            }
            EVENT_ERROR => {
                self.state = "error".into();
                self.emit("error", self.error_data());
                Ok(())
            }
            EVENT_TRACKS_CHANGE | EVENT_FORMAT_CHANGE => {
                if unsafe { self.engine.GetReadyState() }
                    >= MF_MEDIA_ENGINE_READY_HAVE_METADATA.0 as u16
                {
                    match self.refresh_tracks() {
                        Ok(()) => self.emit("tracks", self.track_data()),
                        Err(error) => {
                            self.state = "error".into();
                            self.emit_error("ERR_NATIVE_TRACKS", error, true);
                        }
                    }
                }
                Ok(())
            }
            EVENT_FIRST_FRAME_READY => {
                self.emit_ready(true);
                self.emit("timeupdate", self.playback_data());
                Ok(())
            }
            EVENT_BUFFERING_STARTED => {
                self.state = "buffering".into();
                self.emit("timeupdate", self.playback_data());
                Ok(())
            }
            EVENT_BUFFERING_ENDED => {
                self.state = if self.paused_now() {
                    "paused"
                } else {
                    "playing"
                }
                .into();
                self.emit("timeupdate", self.playback_data());
                Ok(())
            }
            EVENT_SEEKING => {
                self.state = "seeking".into();
                self.emit("timeupdate", self.playback_data());
                Ok(())
            }
            _ => Ok(()),
        };
        if let Err(error) = result {
            self.state = "error".into();
            self.emit(
                "error",
                json!({
                    "code": "ERR_NATIVE_TRACKS",
                    "message": error,
                    "error": {"code": "ERR_NATIVE_TRACKS", "message": error},
                    "fatal": false,
                }),
            );
        }
    }

    fn apply_ready_metadata(&mut self) -> Result<(), String> {
        if let Err(error) = self.apply_pending_tracks() {
            self.state = "error".into();
            self.emit_error("ERR_NATIVE_TRACK_SELECTION", error, true);
            self.emit("tracks", self.track_data());
            self.emit("subtitle", self.subtitle_data());
            return Ok(());
        }
        if let Some(position) = self.pending_seek.take() {
            if let Err(error) = unsafe { self.engine.SetCurrentTime(position) } {
                self.state = "error".into();
                self.emit_error(
                    "ERR_NATIVE_SEEK",
                    format!("cannot set initial playback position: {error}"),
                    true,
                );
                return Ok(());
            }
        }
        if self.pending_autoplay {
            self.pending_autoplay = false;
            if let Err(error) = unsafe { self.engine.Play() } {
                self.state = "error".into();
                self.emit_error(
                    "ERR_NATIVE_PLAY",
                    format!("cannot start playback: {error}"),
                    true,
                );
                return Ok(());
            }
        }
        self.state = if self.paused_now() {
            "paused"
        } else {
            "playing"
        }
        .into();
        self.emit("tracks", self.track_data());
        self.emit("subtitle", self.subtitle_data());
        self.emit("durationchange", self.playback_data());
        self.emit_ready(false);
        self.update_overlay();
        self.emit("timeupdate", self.playback_data());
        Ok(())
    }

    fn emit_ready(&mut self, implicit: bool) {
        if self.ready_emitted || self.state == "ended" || self.state == "error" {
            return;
        }
        let ready =
            unsafe { self.engine.GetReadyState() } >= MF_MEDIA_ENGINE_READY_HAVE_METADATA.0 as u16;
        if !ready {
            return;
        }
        self.ready_emitted = true;
        let mut data = self.playback_data();
        if let Some(object) = data.as_object_mut() {
            object.insert("implicit".into(), Value::Bool(implicit));
        }
        self.emit("ready", data);
    }

    fn paused_now(&self) -> bool {
        unsafe { self.engine.IsPaused() }.as_bool()
    }

    fn playback_data(&self) -> Value {
        let current = nonnegative(unsafe { self.engine.GetCurrentTime() });
        let duration = nonnegative(unsafe { self.engine.GetDuration() });
        json!({
            "currentTime": current.unwrap_or(0.0),
            "duration": duration,
            "paused": self.paused_now(),
            "state": self.state,
            "fullscreen": self.video.as_ref().is_some_and(VideoWindow::is_fullscreen),
            "readyState": unsafe { self.engine.GetReadyState() },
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
                self.title.clone().unwrap_or_default().into(),
            );
            object.insert(
                "volume".into(),
                finite(unsafe { self.engine.GetVolume() })
                    .unwrap_or(0.0)
                    .into(),
            );
            object.insert(
                "muted".into(),
                unsafe { self.engine.GetMuted() }.as_bool().into(),
            );
            object.insert(
                "playbackRate".into(),
                finite(unsafe { self.engine.GetPlaybackRate() })
                    .unwrap_or(1.0)
                    .into(),
            );
            object.insert("ready".into(), Value::Bool(self.ready_emitted));
            if let Some(video) = self.video.as_ref() {
                object.insert("rect".into(), video.rect().to_json());
            }
        }
        let tracks = self.track_data();
        for key in ["tracks", "audio", "video", "subtitles"] {
            if let Some(value) = tracks.get(key) {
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
        let mut subtitle = self
            .last_tracks
            .iter()
            .filter(|track| track.kind == TrackKind::Subtitle)
            .map(TrackInfo::to_json)
            .collect::<Vec<_>>();
        let mut all = embedded;
        for (index, subtitle_track) in self.subtitles.iter().enumerate() {
            let value = subtitle_track.to_json(self.selected_external == Some(index));
            all.push(value.clone());
            subtitle.push(value);
        }
        json!({"tracks": all, "audio": audio, "video": video, "subtitles": subtitle})
    }

    fn subtitle_data(&self) -> Value {
        let selected = self
            .selected_external
            .and_then(|index| self.subtitles.get(index));
        let embedded = self
            .last_tracks
            .iter()
            .find(|track| track.kind == TrackKind::Subtitle && track.selected);
        json!({
            "enabled": selected.is_some() || embedded.is_some(),
            "track": selected.map(|track| Value::String(format!("external:{}", track.index)))
                .or_else(|| embedded.map(|track| Value::String(track.id()))),
            "index": selected.map(|track| Value::from(track.index))
                .or_else(|| embedded.map(|track| Value::from(track.index))),
            "url": selected.map(|track| Value::String(track.definition.url.clone())),
            "subtitles": self.track_data()["subtitles"],
        })
    }

    fn update_overlay(&mut self) {
        let text = self.selected_external.and_then(|index| {
            let subtitle = self.subtitles.get(index)?;
            subtitle
                .text_at(unsafe { self.engine.GetCurrentTime() })
                .map(ToOwned::to_owned)
        });
        if let Some(overlay) = self.overlay.as_mut() {
            overlay.set_text(text.as_deref());
        }
    }

    fn error_data(&self) -> Value {
        let (code, message, hresult) = match unsafe { self.engine.GetError() } {
            Ok(error) => {
                let code = unsafe { error.GetErrorCode() } as i32;
                let message = match code {
                    value if value == MF_MEDIA_ENGINE_ERR_ABORTED.0 => "media loading was aborted",
                    value if value == MF_MEDIA_ENGINE_ERR_NETWORK.0 => {
                        "media network request failed"
                    }
                    value if value == MF_MEDIA_ENGINE_ERR_DECODE.0 => "media decode failed",
                    value if value == MF_MEDIA_ENGINE_ERR_SRC_NOT_SUPPORTED.0 => {
                        "media source or codec is not supported"
                    }
                    value if value == MF_MEDIA_ENGINE_ERR_ENCRYPTED.0 => {
                        "encrypted media is not supported"
                    }
                    value if value == MF_MEDIA_ENGINE_ERR_NOERROR.0 => "unknown media error",
                    _ => "media playback failed",
                };
                let hresult = unsafe { error.GetExtendedErrorCode() }
                    .err()
                    .map(|error| format!("0x{:08X}", error.code().0 as u32));
                (code, message, hresult)
            }
            Err(_) => (-1, "media playback failed", None),
        };
        let code = format!("MF_MEDIA_ENGINE_ERR_{code}");
        json!({
            "code": code,
            "message": message,
            "error": {"code": code, "message": message},
            "mediaErrorCode": code,
            "hresult": hresult,
            "fatal": true,
        })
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
        self.generation.fetch_add(1, Ordering::Release);
        unsafe {
            let _ = self.engine.Pause();
        }
        self.header_proxy.take();
        unsafe {
            let _ = self.engine.Shutdown();
        }
        self.overlay.take();
        self.video.take();
    }
}

fn event_envelope(session_id: &str, event: &str, data: Value) -> Value {
    json!({
        "sessionId": session_id,
        "type": event,
        "data": data,
    })
}

fn next_session_id() -> String {
    use std::sync::atomic::AtomicU64;
    static NEXT: AtomicU64 = AtomicU64::new(1);
    format!("windows-{}", NEXT.fetch_add(1, Ordering::Relaxed))
}

fn finite(value: f64) -> Option<f64> {
    value.is_finite().then_some(value)
}

fn nonnegative(value: f64) -> Option<f64> {
    finite(value).filter(|value| *value >= 0.0)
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

    #[test]
    fn capabilities_match_the_frontend_contract_and_include_headers() {
        let capabilities = capabilities_data(Map::new());
        assert_eq!(capabilities["headers"], true);
        assert_eq!(capabilities["httpRange"], true);
        assert_eq!(
            capabilities["commands"],
            json!([
                "play",
                "pause",
                "stop",
                "seek",
                "volume",
                "speed",
                "fullscreen",
                "subtitle"
            ])
        );
        assert_eq!(
            capabilities["events"],
            json!([
                "timeupdate",
                "durationchange",
                "ended",
                "error",
                "tracks",
                "subtitle",
                "ready",
                "fullscreen"
            ])
        );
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
    fn idle_status_has_no_session_and_empty_tracks() {
        let status = idle_status();
        assert_eq!(status["sessionId"], Value::Null);
        assert_eq!(status["state"], "idle");
        assert_eq!(status["tracks"], json!([]));
    }
}
