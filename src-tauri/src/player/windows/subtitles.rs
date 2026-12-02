use super::protocol::{self, ExternalSubtitle, HttpHeader};
use serde_json::{json, Value};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use url::Url;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, COLORREF, HANDLE, HWND, RECT, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Graphics::Gdi::{
    CreateFontW, CreateSolidBrush, DeleteObject, DrawTextW, FillRect, GetDC, ReleaseDC,
    SelectObject, SetBkMode, SetTextColor, ValidateRect, ANTIALIASED_QUALITY, CLIP_DEFAULT_PRECIS,
    DEFAULT_CHARSET, DT_BOTTOM, DT_CENTER, DT_NOCLIP, DT_WORDBREAK, FW_BOLD, OUT_TT_PRECIS,
    TRANSPARENT,
};
use windows::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders,
    WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetStatusCallback,
    WinHttpSetTimeouts, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_ASYNC_RESULT,
    WINHTTP_FLAG_ASYNC, WINHTTP_FLAG_SECURE, WINHTTP_OPEN_REQUEST_FLAGS, WINHTTP_QUERY_FLAG_NUMBER,
    WINHTTP_QUERY_STATUS_CODE,
};
use windows::Win32::System::Threading::{CreateEventW, ResetEvent, SetEvent, WaitForSingleObject};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, GetClientRect, GetWindowRect, SetLayeredWindowAttributes,
    SetWindowPos, ShowWindow, HWND_TOP, LWA_COLORKEY, SWP_NOACTIVATE, SWP_NOZORDER, SW_HIDE,
    SW_SHOWNOACTIVATE, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
    WS_POPUP,
};

const MAX_SUBTITLE_BYTES: usize = 8 * 1024 * 1024;
const MAX_CUES: usize = 20_000;
const MAX_OVERLAY_TEXT_CHARS: usize = 16 * 1024;
const MAGENTA: COLORREF = COLORREF(0x00FF00FF);
pub const DEFAULT_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(20);
const CANCELLATION_POLL_INTERVAL: Duration = Duration::from_millis(25);
const ERROR_IO_PENDING: u32 = 997;
const WINHTTP_CALLBACK_STATUS_SENDREQUEST_COMPLETE: u32 = 0x0040_0000;
const WINHTTP_CALLBACK_STATUS_HEADERS_AVAILABLE: u32 = 0x0002_0000;
const WINHTTP_CALLBACK_STATUS_READ_COMPLETE: u32 = 0x0008_0000;
const WINHTTP_CALLBACK_STATUS_REQUEST_ERROR: u32 = 0x0020_0000;
const WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING: u32 = 0x0000_0800;
const WINHTTP_CALLBACK_FLAGS: u32 = WINHTTP_CALLBACK_STATUS_SENDREQUEST_COMPLETE
    | WINHTTP_CALLBACK_STATUS_HEADERS_AVAILABLE
    | WINHTTP_CALLBACK_STATUS_READ_COMPLETE
    | WINHTTP_CALLBACK_STATUS_REQUEST_ERROR
    | WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING;

#[derive(Clone, Debug)]
pub struct Cue {
    pub start: f64,
    pub end: f64,
    pub text: String,
}

#[derive(Clone, Debug)]
pub struct LoadedSubtitle {
    pub index: usize,
    pub definition: ExternalSubtitle,
    pub cues: Vec<Cue>,
    /// Present when the original bytes were materialized for libmpv `sub-add`.
    pub temp_path: Option<PathBuf>,
}

impl LoadedSubtitle {
    pub fn to_json(&self, selected: bool) -> Value {
        json!({
            "id": format!("external:{}", self.index),
            "label": self.definition.label,
            "language": self.definition.language,
            "mime": self.definition.mime,
            "url": self.definition.url,
            "selected": selected,
            "external": true,
        })
    }

    pub fn text_at(&self, seconds: f64) -> Option<&str> {
        let adjusted = seconds - self.definition.offset;
        if !adjusted.is_finite() {
            return None;
        }
        let index = self.cues.partition_point(|cue| cue.start <= adjusted);
        if index == 0 {
            return None;
        }
        let cue = &self.cues[index - 1];
        (adjusted < cue.end).then_some(cue.text.as_str())
    }
}

pub fn load(definition: ExternalSubtitle) -> Result<LoadedSubtitle, String> {
    load_with_headers(definition, Vec::new())
}

pub fn load_with_headers(
    definition: ExternalSubtitle,
    headers: Vec<HttpHeader>,
) -> Result<LoadedSubtitle, String> {
    load_internal(
        definition,
        headers,
        None,
        0,
        None,
        Instant::now() + DEFAULT_DOWNLOAD_TIMEOUT,
    )
}

/// Read once, validate, and preserve the original bytes for libmpv. The caller
/// owns the TempDir and must keep it alive until the subtitle is unloaded.
pub fn load_with_headers_into(
    definition: ExternalSubtitle,
    headers: Vec<HttpHeader>,
    directory: &Path,
    index: usize,
) -> Result<LoadedSubtitle, String> {
    load_internal(
        definition,
        headers,
        Some(directory),
        index,
        None,
        Instant::now() + DEFAULT_DOWNLOAD_TIMEOUT,
    )
}

/// Cancellable variant used by the worker. `deadline` is shared by every
/// subtitle in one play request, so a slow list cannot multiply the timeout.
pub fn load_with_headers_into_cancellable(
    definition: ExternalSubtitle,
    headers: Vec<HttpHeader>,
    directory: &Path,
    index: usize,
    cancelled: &AtomicBool,
    deadline: Instant,
) -> Result<LoadedSubtitle, String> {
    load_internal(
        definition,
        headers,
        Some(directory),
        index,
        Some(cancelled),
        deadline,
    )
}

fn load_internal(
    definition: ExternalSubtitle,
    headers: Vec<HttpHeader>,
    directory: Option<&Path>,
    index: usize,
    cancelled: Option<&AtomicBool>,
    deadline: Instant,
) -> Result<LoadedSubtitle, String> {
    check_download(cancelled, deadline)?;
    let bytes = read_source(&definition.url, &headers, cancelled, deadline)?;
    let format = definition
        .mime
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    let text = decode_text(&bytes);
    let is_vtt = format.contains("vtt")
        || looks_like_vtt(&definition.url)
        || text.trim_start().starts_with("WEBVTT");
    let cues = if is_vtt {
        parse_vtt(&text)?
    } else if format.contains("ttml") || looks_like_ttml(&definition.url) {
        return Err("external TTML subtitles are not supported; use SRT or WebVTT".into());
    } else if format.contains("ssa") || format.contains("ass") || looks_like_ass(&definition.url) {
        return Err("external ASS/SSA subtitles are not supported; use SRT or WebVTT".into());
    } else {
        parse_srt(&text)?
    };
    if cues.is_empty() {
        return Err("subtitle file contains no readable SRT/WebVTT cues".into());
    }
    let temp_path = match directory {
        Some(directory) => {
            let extension = if is_vtt { "vtt" } else { "srt" };
            let path = directory.join(format!("subtitle-{index}.{extension}"));
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .map_err(|error| format!("cannot create temporary subtitle file: {error}"))?;
            file.write_all(&bytes)
                .map_err(|error| format!("cannot write temporary subtitle file: {error}"))?;
            file.flush()
                .map_err(|error| format!("cannot flush temporary subtitle file: {error}"))?;
            Some(path)
        }
        None => None,
    };
    check_download(cancelled, deadline)?;
    Ok(LoadedSubtitle {
        index,
        definition,
        cues,
        temp_path,
    })
}

fn check_download(cancelled: Option<&AtomicBool>, deadline: Instant) -> Result<(), String> {
    if cancelled.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Err("subtitle download cancelled".into());
    }
    if Instant::now() >= deadline {
        return Err("subtitle download timed out".into());
    }
    Ok(())
}

fn read_source(
    url: &str,
    headers: &[HttpHeader],
    cancelled: Option<&AtomicBool>,
    deadline: Instant,
) -> Result<Vec<u8>, String> {
    let parsed = Url::parse(url).map_err(|_| "subtitle URL is invalid".to_string())?;
    match parsed.scheme() {
        "file" => {
            check_download(cancelled, deadline)?;
            let path = parsed
                .to_file_path()
                .map_err(|_| "only local file URLs are supported for file subtitles".to_string())?;
            let mut file =
                File::open(path).map_err(|error| format!("cannot open subtitle file: {error}"))?;
            let mut bytes = Vec::new();
            Read::by_ref(&mut file)
                .take((MAX_SUBTITLE_BYTES + 1) as u64)
                .read_to_end(&mut bytes)
                .map_err(|error| format!("cannot read subtitle file: {error}"))?;
            check_download(cancelled, deadline)?;
            if bytes.len() > MAX_SUBTITLE_BYTES {
                return Err("subtitle file exceeds the 8 MiB limit".into());
            }
            Ok(bytes)
        }
        "http" | "https" => read_http(&parsed, headers, cancelled, deadline),
        _ => Err("subtitle URL must use http, https, or file".into()),
    }
}

struct WinHttpHandle(*mut std::ffi::c_void);

impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

#[derive(Clone, Copy, Default)]
struct AsyncCompletion {
    status: u32,
    bytes: u32,
    error: u32,
}

struct AsyncState {
    completed: HANDLE,
    closed: HANDLE,
    completion: Mutex<AsyncCompletion>,
}

impl AsyncState {
    fn new() -> Result<Self, String> {
        let completed = unsafe { CreateEventW(None, true, false, None) }
            .map_err(|error| format!("cannot create WinHTTP completion event: {error}"))?;
        let closed = match unsafe { CreateEventW(None, true, false, None) } {
            Ok(handle) => handle,
            Err(error) => {
                unsafe {
                    let _ = CloseHandle(completed);
                }
                return Err(format!("cannot create WinHTTP close event: {error}"));
            }
        };
        Ok(Self {
            completed,
            closed,
            completion: Mutex::new(AsyncCompletion::default()),
        })
    }
}

impl Drop for AsyncState {
    fn drop(&mut self) {
        unsafe {
            if !self.completed.is_invalid() {
                let _ = CloseHandle(self.completed);
            }
            if !self.closed.is_invalid() {
                let _ = CloseHandle(self.closed);
            }
        }
    }
}

unsafe extern "system" fn winhttp_status_callback(
    _internet: *mut std::ffi::c_void,
    context: usize,
    status: u32,
    information: *mut std::ffi::c_void,
    information_length: u32,
) {
    if context == 0 {
        return;
    }
    // SAFETY: the request context points at AsyncState, which remains alive
    // until WinHTTP reports HANDLE_CLOSING (or is deliberately leaked).
    let state = &*(context as *const AsyncState);
    if status == WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING {
        let _ = SetEvent(state.closed);
        return;
    }
    if !matches!(
        status,
        WINHTTP_CALLBACK_STATUS_SENDREQUEST_COMPLETE
            | WINHTTP_CALLBACK_STATUS_HEADERS_AVAILABLE
            | WINHTTP_CALLBACK_STATUS_READ_COMPLETE
            | WINHTTP_CALLBACK_STATUS_REQUEST_ERROR
    ) {
        return;
    }
    let mut completion = state.completion.lock().unwrap_or_else(|e| e.into_inner());
    completion.status = status;
    completion.bytes = information_length;
    completion.error = 0;
    if status == WINHTTP_CALLBACK_STATUS_REQUEST_ERROR
        && !information.is_null()
        && information_length >= std::mem::size_of::<WINHTTP_ASYNC_RESULT>() as u32
    {
        completion.error = (*(information.cast::<WINHTTP_ASYNC_RESULT>())).dwError;
    }
    let _ = SetEvent(state.completed);
}

fn wait_for_async(
    state: &AsyncState,
    expected_status: u32,
    cancelled: Option<&AtomicBool>,
    deadline: Instant,
) -> Result<u32, String> {
    loop {
        check_download(cancelled, deadline)?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("subtitle download timed out".into());
        }
        let wait_ms = remaining
            .min(CANCELLATION_POLL_INTERVAL)
            .as_millis()
            .clamp(1, u32::MAX as u128) as u32;
        match unsafe { WaitForSingleObject(state.completed, wait_ms) } {
            WAIT_OBJECT_0 => {
                let completion = state
                    .completion
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                let current = *completion;
                let _ = unsafe { ResetEvent(state.completed) };
                if current.status == WINHTTP_CALLBACK_STATUS_REQUEST_ERROR {
                    return Err(format!(
                        "WinHTTP asynchronous request failed ({})",
                        current.error
                    ));
                }
                if current.status == expected_status {
                    return Ok(current.bytes);
                }
            }
            WAIT_TIMEOUT => {}
            _ => return Err("cannot wait for WinHTTP completion".into()),
        }
    }
}

fn accept_async_start(result: windows::core::Result<()>, operation: &str) -> Result<(), String> {
    let Err(error) = result else {
        return Ok(());
    };
    if std::io::Error::last_os_error().raw_os_error() == Some(ERROR_IO_PENDING as i32) {
        return Ok(());
    }
    Err(format!("{operation}: {error}"))
}

fn close_async_request(request: &mut WinHttpHandle, state: Box<AsyncState>) {
    unsafe {
        let _ = WinHttpCloseHandle(request.0);
    }
    request.0 = ptr::null_mut();
    if unsafe { WaitForSingleObject(state.closed, 1_000) } != WAIT_OBJECT_0 {
        // A late callback still owns the context pointer. Leak only this small
        // control block rather than risk a use-after-free during teardown.
        std::mem::forget(state);
    }
}

fn read_http(
    url: &Url,
    headers: &[HttpHeader],
    cancelled: Option<&AtomicBool>,
    deadline: Instant,
) -> Result<Vec<u8>, String> {
    if !url.username().is_empty() || url.password().is_some() {
        return Err("credentials in external subtitle URLs are not supported".into());
    }
    check_download(cancelled, deadline)?;
    let host = url
        .host_str()
        .ok_or_else(|| "subtitle HTTP URL has no host".to_string())?;
    let host = match url.host() {
        Some(url::Host::Ipv6(_)) => format!("[{host}]"),
        _ => host.to_string(),
    };
    let agent = wide("LampaDesktopNativePlayer/1.0");
    let session_ptr = unsafe {
        WinHttpOpen(
            PCWSTR(agent.as_ptr()),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            None,
            None,
            WINHTTP_FLAG_ASYNC,
        )
    };
    let session = WinHttpHandle(session_ptr);
    if session.0.is_null() {
        return Err(format!("WinHTTP session failed: {}", last_error()));
    }
    unsafe {
        WinHttpSetTimeouts(session.0, 5_000, 5_000, 5_000, 8_000)
            .map_err(|error| format!("cannot configure WinHTTP: {error}"))?;
    }
    let host = wide(&host);
    let port = url.port_or_known_default().unwrap_or(443);
    let connection =
        WinHttpHandle(unsafe { WinHttpConnect(session.0, PCWSTR(host.as_ptr()), port, 0) });
    if connection.0.is_null() {
        return Err(format!("WinHTTP connection failed: {}", last_error()));
    }
    check_download(cancelled, deadline)?;
    let mut object = url.path().to_string();
    if let Some(query) = url.query() {
        object.push('?');
        object.push_str(query);
    }
    let object = wide(&object);
    let method = wide("GET");
    let version = wide("HTTP/1.1");
    let flags = if url.scheme() == "https" {
        WINHTTP_FLAG_SECURE
    } else {
        WINHTTP_OPEN_REQUEST_FLAGS(0)
    };
    let mut request = WinHttpHandle(unsafe {
        WinHttpOpenRequest(
            connection.0,
            PCWSTR(method.as_ptr()),
            PCWSTR(object.as_ptr()),
            PCWSTR(version.as_ptr()),
            None,
            ptr::null(),
            flags,
        )
    });
    if request.0.is_null() {
        return Err(format!("WinHTTP request failed: {}", last_error()));
    }
    let mut header_text =
        String::from("Accept: text/plain, text/vtt, application/x-subrip\r\nRange: bytes=0-\r\n");
    header_text.push_str(&custom_header_block(headers)?);
    // WinHTTP's Rust binding uses the exact slice length as dwHeadersLength.
    // Including a trailing NUL here makes WinHttpSendRequest reject otherwise
    // valid requests with ERROR_INVALID_PARAMETER (0x80070057).
    let headers: Vec<u16> = header_text.encode_utf16().collect();
    let state = Box::new(AsyncState::new()?);
    unsafe {
        WinHttpSetStatusCallback(
            request.0,
            Some(winhttp_status_callback),
            WINHTTP_CALLBACK_FLAGS,
            0,
        );
    }
    let context = (&*state as *const AsyncState) as usize;
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 16 * 1024];
    let result = (|| -> Result<Vec<u8>, String> {
        accept_async_start(
            unsafe { WinHttpSendRequest(request.0, Some(&headers), None, 0, 0, context) },
            "subtitle request failed",
        )?;
        wait_for_async(
            &state,
            WINHTTP_CALLBACK_STATUS_SENDREQUEST_COMPLETE,
            cancelled,
            deadline,
        )?;
        accept_async_start(
            unsafe { WinHttpReceiveResponse(request.0, ptr::null_mut()) },
            "subtitle response failed",
        )?;
        wait_for_async(
            &state,
            WINHTTP_CALLBACK_STATUS_HEADERS_AVAILABLE,
            cancelled,
            deadline,
        )?;

        let mut status = 0u32;
        let mut length = std::mem::size_of::<u32>() as u32;
        let mut index = 0u32;
        check_download(cancelled, deadline)?;
        unsafe {
            WinHttpQueryHeaders(
                request.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                None,
                Some((&mut status as *mut u32).cast()),
                &mut length,
                &mut index,
            )
            .map_err(|error| format!("cannot read subtitle HTTP status: {error}"))?;
        }
        if !(200..300).contains(&status) {
            return Err(format!("subtitle server returned HTTP {status}"));
        }

        loop {
            check_download(cancelled, deadline)?;
            accept_async_start(
                unsafe {
                    WinHttpReadData(
                        request.0,
                        buffer.as_mut_ptr().cast(),
                        buffer.len() as u32,
                        ptr::null_mut(),
                    )
                },
                "cannot read subtitle response",
            )?;
            let read = wait_for_async(
                &state,
                WINHTTP_CALLBACK_STATUS_READ_COMPLETE,
                cancelled,
                deadline,
            )?;
            if read == 0 {
                break;
            }
            if read as usize > buffer.len() || bytes.len() + read as usize > MAX_SUBTITLE_BYTES {
                return Err("subtitle response exceeds the 8 MiB limit".into());
            }
            bytes.extend_from_slice(&buffer[..read as usize]);
        }
        check_download(cancelled, deadline)?;
        Ok(bytes)
    })();
    close_async_request(&mut request, state);
    result
}

fn custom_header_block(headers: &[HttpHeader]) -> Result<String, String> {
    if headers.len() > 32 {
        return Err("subtitle request contains too many custom headers".into());
    }
    let mut block = String::new();
    let mut total = 0usize;
    for header in headers {
        if header.name.is_empty()
            || header.name.len() > 128
            || !header
                .name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
            || !header.value.is_ascii()
            || header.value.len() > 8 * 1024
            || header.value.bytes().any(|byte| byte < 0x20 || byte == 0x7f)
        {
            return Err("subtitle request contains an invalid custom header".into());
        }
        if protocol::is_forbidden_header(&header.name.to_ascii_lowercase()) {
            return Err("subtitle request contains a transport-controlled header".into());
        }
        total = total
            .saturating_add(header.name.len())
            .saturating_add(header.value.len());
        if total > 32 * 1024 {
            return Err("subtitle request headers exceed 32 KiB".into());
        }
        block.push_str(&header.name);
        block.push_str(": ");
        block.push_str(&header.value);
        block.push_str("\r\n");
    }
    Ok(block)
}

fn last_error() -> String {
    windows::core::Error::from_win32().to_string()
}

fn decode_text(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    String::from_utf8_lossy(bytes).into_owned()
}

fn parse_srt(text: &str) -> Result<Vec<Cue>, String> {
    parse_cues(text, false)
}

fn parse_vtt(text: &str) -> Result<Vec<Cue>, String> {
    parse_cues(text, true)
}

fn parse_cues(text: &str, vtt: bool) -> Result<Vec<Cue>, String> {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut cues = Vec::new();
    for block in cue_blocks(&normalized) {
        let block = block.trim().trim_start_matches('\u{feff}').trim_start();
        let lines: Vec<_> = block.lines().map(str::trim_end).collect();
        if lines.is_empty() {
            continue;
        }
        if vtt && lines[0].trim().starts_with("WEBVTT")
            || lines[0].trim().starts_with("NOTE")
            || lines[0].trim().starts_with("STYLE")
            || lines[0].trim().starts_with("REGION")
        {
            continue;
        }
        let Some(timing_index) = lines.iter().position(|line| line.contains("-->")) else {
            continue;
        };
        let Some((start, end)) = parse_timing_line(lines[timing_index]) else {
            continue;
        };
        if end <= start {
            continue;
        }
        let mut cue_text = lines[timing_index + 1..].join("\n");
        cue_text = clean_markup(&cue_text);
        if cue_text.trim().is_empty() {
            continue;
        }
        if cue_text.chars().count() > 4096 {
            continue;
        }
        cues.push(Cue {
            start,
            end,
            text: cue_text,
        });
        if cues.len() > MAX_CUES {
            return Err("subtitle file contains more than 20000 cues".into());
        }
    }
    cues.sort_by(|left, right| {
        left.start
            .partial_cmp(&right.start)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    // The overlay paints one string. Merge simultaneous cues so a long cue is
    // not hidden by a later, shorter cue that happens to start most recently.
    let mut merged: Vec<Cue> = Vec::with_capacity(cues.len());
    for cue in cues {
        if let Some(previous) = merged
            .last_mut()
            .filter(|previous| cue.start < previous.end)
        {
            previous.end = previous.end.max(cue.end);
            let mut remaining =
                MAX_OVERLAY_TEXT_CHARS.saturating_sub(previous.text.chars().count());
            if remaining > 0 {
                previous.text.push('\n');
                remaining -= 1;
                for character in cue.text.chars().take(remaining) {
                    previous.text.push(character);
                }
            }
        } else {
            merged.push(cue);
        }
    }
    Ok(merged)
}

fn cue_blocks(text: &str) -> Vec<&str> {
    let mut blocks = Vec::new();
    let mut start = None;
    let mut offset = 0usize;
    for line in text.split_inclusive('\n') {
        let end = offset + line.len();
        if line.trim().is_empty() {
            if let Some(start) = start.take() {
                let block = text[start..end].trim();
                if !block.is_empty() {
                    blocks.push(block);
                }
            }
        } else if start.is_none() {
            start = Some(offset);
        }
        offset = end;
    }
    if let Some(start) = start {
        let block = text[start..].trim();
        if !block.is_empty() {
            blocks.push(block);
        }
    }
    blocks
}

fn parse_timing_line(line: &str) -> Option<(f64, f64)> {
    let (left, right) = line.split_once("-->")?;
    let start = parse_timestamp(left.trim())?;
    let end_token = right.split_whitespace().next()?;
    let end = parse_timestamp(end_token)?;
    Some((start, end))
}

fn parse_timestamp(text: &str) -> Option<f64> {
    let normalized = text.trim().replace(',', ".");
    let parts: Vec<_> = normalized.split(':').collect();
    if parts.len() < 2 || parts.len() > 3 {
        return None;
    }
    let minutes = parse_timestamp_component(parts[parts.len() - 2])?;
    let hours = if parts.len() == 3 {
        parse_timestamp_component(parts[0])?
    } else {
        0.0
    };
    let seconds_part = parts[parts.len() - 1];
    let mut decimal = seconds_part.split('.');
    let whole = decimal.next()?;
    let fraction = decimal.next();
    if decimal.next().is_some()
        || whole.len() != 2
        || !whole.bytes().all(|byte| byte.is_ascii_digit())
        || fraction.is_some_and(|fraction| {
            fraction.is_empty()
                || fraction.len() > 9
                || !fraction.bytes().all(|byte| byte.is_ascii_digit())
        })
    {
        return None;
    }
    let seconds = seconds_part.parse::<f64>().ok()?;
    if seconds < 0.0 || seconds >= 60.0 {
        return None;
    }
    let result = hours * 3600.0 + minutes * 60.0 + seconds;
    result.is_finite().then_some(result)
}

fn parse_timestamp_component(part: &str) -> Option<f64> {
    if part.len() != 2 || !part.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let value = part.parse::<f64>().ok()?;
    (value < 60.0).then_some(value)
}

fn clean_markup(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut inside_tag = false;
    for character in text.chars() {
        match character {
            '<' => inside_tag = true,
            '>' => inside_tag = false,
            _ if !inside_tag => result.push(character),
            _ => {}
        }
    }
    result
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ")
        .trim()
        .to_string()
}

fn looks_like_vtt(url: &str) -> bool {
    extension(url).is_some_and(|extension| extension == "vtt")
}

fn looks_like_ttml(url: &str) -> bool {
    extension(url).is_some_and(|extension| matches!(extension.as_str(), "ttml" | "dfxp"))
}

fn looks_like_ass(url: &str) -> bool {
    extension(url).is_some_and(|extension| matches!(extension.as_str(), "ass" | "ssa"))
}

fn extension(url: &str) -> Option<String> {
    Url::parse(url)
        .ok()?
        .path_segments()?
        .next_back()
        .and_then(|name| name.rsplit_once('.'))
        .map(|(_, extension)| extension.to_ascii_lowercase())
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

pub struct SubtitleOverlay {
    hwnd: HWND,
    owner: HWND,
    current: String,
}

impl SubtitleOverlay {
    pub fn new(parent: HWND, width: i32, height: i32) -> Result<Self, String> {
        let class = wide("STATIC");
        let title = wide("Lampa subtitles");
        let mut owner_rect = RECT::default();
        unsafe { GetWindowRect(parent, &mut owner_rect) }
            .map_err(|error| format!("cannot locate native video window: {error}"))?;
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_TRANSPARENT,
                PCWSTR(class.as_ptr()),
                PCWSTR(title.as_ptr()),
                WS_POPUP,
                owner_rect.left,
                owner_rect.top,
                width.max(1),
                height.max(1),
                Some(parent),
                None,
                None,
                None,
            )
        }
        .map_err(|error| format!("cannot create subtitle overlay: {error}"))?;
        let overlay = Self {
            hwnd,
            owner: parent,
            current: String::new(),
        };
        unsafe {
            if let Err(error) = SetLayeredWindowAttributes(hwnd, MAGENTA, 255, LWA_COLORKEY) {
                let _ = DestroyWindow(hwnd);
                return Err(format!("cannot configure subtitle overlay: {error}"));
            }
        }
        overlay.paint();
        Ok(overlay)
    }

    pub fn resize(&self, width: i32, height: i32) -> Result<(), String> {
        let mut owner_rect = RECT::default();
        unsafe { GetWindowRect(self.owner, &mut owner_rect) }
            .map_err(|error| format!("cannot locate native video window: {error}"))?;
        unsafe {
            SetWindowPos(
                self.hwnd,
                Some(HWND_TOP),
                owner_rect.left,
                owner_rect.top,
                width.max(1),
                height.max(1),
                SWP_NOACTIVATE | SWP_NOZORDER,
            )
            .map_err(|error| format!("cannot resize subtitle overlay: {error}"))?;
        }
        self.paint();
        Ok(())
    }

    pub fn set_text(&mut self, text: Option<&str>) {
        let next = text.unwrap_or("").to_string();
        if next == self.current {
            return;
        }
        self.current = next;
        if self.current.is_empty() {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
        } else {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
            self.paint();
        }
    }

    fn paint(&self) {
        if self.hwnd.is_invalid() {
            return;
        }
        let mut rect = RECT::default();
        unsafe {
            if GetClientRect(self.hwnd, &mut rect).is_err()
                || rect.right <= rect.left
                || rect.bottom <= rect.top
            {
                return;
            }
            let dc = GetDC(Some(self.hwnd));
            if dc.is_invalid() {
                return;
            }
            let brush = CreateSolidBrush(MAGENTA);
            FillRect(dc, &rect, brush);
            DeleteObject(brush.into());

            if !self.current.is_empty() {
                let font_size = ((rect.bottom - rect.top) / 20).clamp(16, 56);
                let face = wide("Segoe UI");
                let font = CreateFontW(
                    -font_size,
                    0,
                    0,
                    0,
                    FW_BOLD.0 as i32,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET,
                    OUT_TT_PRECIS,
                    CLIP_DEFAULT_PRECIS,
                    ANTIALIASED_QUALITY,
                    0,
                    PCWSTR(face.as_ptr()),
                );
                let previous = SelectObject(dc, font.into());
                SetBkMode(dc, TRANSPARENT);
                let horizontal_margin = ((rect.right - rect.left) / 20).max(12);
                let vertical_margin = ((rect.bottom - rect.top) / 16).max(8);
                let mut text_rect = RECT {
                    left: rect.left + horizontal_margin,
                    top: rect.top + vertical_margin,
                    right: rect.right - horizontal_margin,
                    bottom: rect.bottom - vertical_margin,
                };
                let format = DT_BOTTOM | DT_CENTER | DT_WORDBREAK | DT_NOCLIP;
                for (dx, dy) in [(-2, 0), (2, 0), (0, -2), (0, 2), (-2, -2), (2, 2)] {
                    let mut outline = text_rect;
                    outline.left += dx;
                    outline.right += dx;
                    outline.top += dy;
                    outline.bottom += dy;
                    SetTextColor(dc, COLORREF(0));
                    let mut text: Vec<u16> = self.current.encode_utf16().collect();
                    DrawTextW(dc, &mut text, &mut outline, format);
                }
                SetTextColor(dc, COLORREF(0x00FFFFFF));
                let mut text: Vec<u16> = self.current.encode_utf16().collect();
                DrawTextW(dc, &mut text, &mut text_rect, format);
                SelectObject(dc, previous);
                DeleteObject(font.into());
            }
            ReleaseDC(Some(self.hwnd), dc);
            ValidateRect(Some(self.hwnd), None);
        }
    }
}

impl Drop for SubtitleOverlay {
    fn drop(&mut self) {
        if !self.hwnd.is_invalid() {
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn parses_srt_and_vtt() {
        let srt = "1\n00:00:01,000 --> 00:00:03,500\nHello\nworld\n";
        let cues = parse_srt(srt).unwrap();
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].text, "Hello\nworld");
        let vtt = "WEBVTT\n\n00:01.000 --> 00:02.000\n<v Roger>Hi &amp; bye\n";
        let cues = parse_vtt(vtt).unwrap();
        assert_eq!(cues[0].start, 1.0);
        assert_eq!(cues[0].text, "Hi & bye");
    }

    #[test]
    fn accepts_whitespace_blank_lines_crlf_and_boms() {
        let utf8 = "\u{feff}WEBVTT\r\n\r\n00:01.000 --> 00:02.000\r\nOne\r\n \t\r\n00:03.000 --> 00:04.000\r\nTwo\r\n";
        let cues = parse_vtt(utf8).unwrap();
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[1].text, "Two");
        let mut utf16: Vec<u8> = vec![0xFF, 0xFE];
        utf16.extend(
            "1\n00:00:01,000 --> 00:00:02,000\nПривет\n"
                .encode_utf16()
                .flat_map(u16::to_le_bytes),
        );
        assert_eq!(
            decode_text(&utf16),
            "1\n00:00:01,000 --> 00:00:02,000\nПривет\n"
        );
        let mut big_endian: Vec<u8> = vec![0xFE, 0xFF];
        big_endian.extend("Hi".encode_utf16().flat_map(u16::to_be_bytes));
        assert_eq!(decode_text(&big_endian), "Hi");
    }

    #[test]
    fn rejects_malformed_timestamps() {
        assert_eq!(parse_timestamp("01:02:03.5"), Some(3723.5));
        assert_eq!(parse_timestamp("02:03"), Some(123.0));
        assert!(parse_timestamp("00:00:60").is_none());
        assert!(parse_timestamp("00:1.5").is_none());
        assert!(parse_timestamp("1:2:3:4").is_none());
        assert!(parse_timestamp("NaN").is_none());
    }

    #[test]
    fn overlapping_cues_remain_visible_and_offsets_shift_time() {
        let cues = parse_srt(
            "1\n00:00:01,000 --> 00:00:05,000\nLong\n\n2\n00:00:02,000 --> 00:00:03,000\nShort\n",
        )
        .unwrap();
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].end, 5.0);
        assert_eq!(cues[0].text, "Long\nShort");

        let definition = ExternalSubtitle::from_json(
            &json!({"url": "https://example.test/a.srt", "offset": 2}),
            0,
        )
        .unwrap();
        let subtitle = LoadedSubtitle {
            index: 0,
            definition,
            cues: cues.clone(),
            temp_path: None,
        };
        assert_eq!(subtitle.text_at(2.5), None);
        assert_eq!(subtitle.text_at(4.0), Some("Long\nShort"));
        assert_eq!(subtitle.text_at(7.5), None);
    }

    #[test]
    fn materializes_external_subtitles_without_changing_their_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source.vtt");
        let bytes = b"WEBVTT\n\n00:01.000 --> 00:02.000\nHello\n";
        std::fs::write(&source, bytes).unwrap();
        let definition = ExternalSubtitle::from_json(
            &json!({"url": Url::from_file_path(&source).unwrap().as_str()}),
            3,
        )
        .unwrap();
        let subtitle = load_with_headers_into(definition, Vec::new(), directory.path(), 3).unwrap();
        let path = subtitle.temp_path.as_ref().unwrap();
        assert_eq!(path, &directory.path().join("subtitle-3.vtt"));
        assert_eq!(std::fs::read(path).unwrap(), bytes);
        assert!(load_with_headers_into(
            subtitle.definition.clone(),
            Vec::new(),
            directory.path(),
            3,
        )
        .is_err());
    }

    #[test]
    fn subtitle_header_block_rejects_injection_and_transport_headers() {
        assert!(custom_header_block(&[HttpHeader {
            name: "Authorization".into(),
            value: "Bearer token".into(),
        }])
        .unwrap()
        .contains("Authorization: Bearer token\r\n"));
        assert!(custom_header_block(&[HttpHeader {
            name: "X-Test".into(),
            value: "ok\r\nInjected: yes".into(),
        }])
        .is_err());
        assert!(custom_header_block(&[HttpHeader {
            name: "Host".into(),
            value: "other.test".into(),
        }])
        .is_err());
    }

    #[test]
    fn winhttp_explicit_header_length_excludes_nul_terminator() {
        let header_text = "Accept: text/vtt\r\nAuthorization: Bearer test\r\n";
        let header_words: Vec<u16> = header_text.encode_utf16().collect();
        assert_eq!(header_words.len(), header_text.len());
        assert_eq!(header_words.last(), Some(&('\n' as u16)));
        assert!(!header_words.contains(&0));
    }

    fn serve_subtitle_once(
        body: &'static str,
        response_delay: Duration,
    ) -> (String, thread::JoinHandle<Vec<u8>>, Arc<AtomicBool>) {
        use std::io::ErrorKind;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicBool::new(false));
        let server_accepted = accepted.clone();
        let server = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline, "subtitle client did not connect");
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("cannot accept subtitle test request: {error}"),
                }
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut request = Vec::new();
            let mut buffer = [0u8; 1024];
            while !request.ends_with(b"\r\n\r\n") && request.len() < 16 * 1024 {
                let read = stream.read(&mut buffer).unwrap();
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
            }
            server_accepted.store(true, Ordering::Release);
            thread::sleep(response_delay);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/x-subrip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
            request
        });
        (format!("http://{address}/subtitle.srt"), server, accepted)
    }

    #[test]
    fn asynchronous_winhttp_downloads_and_parses_subtitles() {
        let body = "1\n00:00:01,000 --> 00:00:03,000\nNative subtitle\n";
        let (url, server, accepted) = serve_subtitle_once(body, Duration::ZERO);
        let directory = tempfile::tempdir().unwrap();
        let definition = ExternalSubtitle::from_json(&json!({"url": url}), 0).unwrap();
        let subtitle = load_with_headers_into_cancellable(
            definition,
            vec![HttpHeader {
                name: "X-Test".into(),
                value: "native".into(),
            }],
            directory.path(),
            0,
            &AtomicBool::new(false),
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();

        assert_eq!(subtitle.cues.len(), 1);
        assert_eq!(subtitle.cues[0].text, "Native subtitle");
        let request = server.join().unwrap();
        assert!(accepted.load(Ordering::Acquire));
        assert!(String::from_utf8_lossy(&request).contains("X-Test: native\r\n"));
    }

    #[test]
    fn asynchronous_winhttp_download_can_be_cancelled() {
        let (url, server, accepted) = serve_subtitle_once(
            "1\n00:00:01,000 --> 00:00:02,000\nLate\n",
            Duration::from_secs(2),
        );
        let directory = tempfile::tempdir().unwrap();
        let definition = ExternalSubtitle::from_json(&json!({"url": url}), 0).unwrap();
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = cancelled.clone();
        let worker = thread::spawn(move || {
            load_with_headers_into_cancellable(
                definition,
                Vec::new(),
                directory.path(),
                0,
                &worker_cancelled,
                Instant::now() + Duration::from_secs(5),
            )
        });
        let deadline = Instant::now() + Duration::from_secs(3);
        while !accepted.load(Ordering::Acquire) {
            assert!(
                Instant::now() < deadline,
                "subtitle request was not accepted"
            );
            thread::sleep(Duration::from_millis(10));
        }

        cancelled.store(true, Ordering::Release);
        let error = worker.join().unwrap().unwrap_err();
        assert_eq!(error, "subtitle download cancelled");
        server.join().unwrap();
    }
}
