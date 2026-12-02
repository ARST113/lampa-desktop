//! Native Windows playback for the Tauri/WebView2 frontend.
//!
//! The production backend is bundled libmpv/FFmpeg rendering into an owned
//! Win32 surface. One worker owns Mpv and the message pump; Tauri IPC only
//! queues work through `spawn_blocking`. The old Media Foundation runtime is
//! retained as reference source in `runtime.rs`, but is not a playback path.

#[cfg(windows)]
mod mpv;
#[cfg(windows)]
mod protocol;
#[cfg(windows)]
mod runtime_mpv;
#[cfg(windows)]
mod subtitles;
#[cfg(windows)]
mod tracks;
#[cfg(windows)]
mod window;

/// Load a validated HTTP(S)/file URL and return the initial playback snapshot.
#[cfg(windows)]
pub async fn native_player_play(
    app: tauri::AppHandle,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let request = protocol::PlayRequest::from_json(&payload)?;
    tauri::async_runtime::spawn_blocking(move || runtime_mpv::play(app, request))
        .await
        .map_err(|error| format!("native player play task failed: {error}"))?
}

/// Execute a playback command. The payload is `{action, payload, sessionId}`.
#[cfg(windows)]
pub async fn native_player_command(
    app: tauri::AppHandle,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let (mut action, params) = protocol::command_parts(&payload)?;
    match action.as_str() {
        "resume" => action = "play".into(),
        "subtitles" => action = "subtitle".into(),
        "play" | "pause" | "stop" | "seek" | "volume" | "mute" | "speed" | "rate"
        | "fullscreen" | "subtitle" | "subtitle_track" | "audio_track" | "audio" | "set_rect"
        | "rect" => {}
        other => return Err(format!("unsupported native player command '{other}'")),
    }
    let expected_session = protocol::string_field(&payload, &["sessionId", "session_id"]);
    let request_id = protocol::parse_request_id(&payload)?;
    tauri::async_runtime::spawn_blocking(move || {
        runtime_mpv::command(app, expected_session, request_id, action, params)
    })
    .await
    .map_err(|error| format!("native player command task failed: {error}"))?
}

/// Read a synchronized snapshot for `{sessionId}`.
#[cfg(windows)]
pub async fn native_player_status(
    app: tauri::AppHandle,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    if !payload.is_null() && !payload.is_object() {
        return Err("native_player_status expects an object".into());
    }
    let expected_session = protocol::string_field(&payload, &["sessionId", "session_id"]);
    tauri::async_runtime::spawn_blocking(move || runtime_mpv::status(app, expected_session))
        .await
        .map_err(|error| format!("native player status task failed: {error}"))?
}

/// Probe the bundled libmpv/FFmpeg decoders without starting playback.
#[cfg(windows)]
pub async fn native_player_capabilities(
    app: tauri::AppHandle,
    _payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    tauri::async_runtime::spawn_blocking(move || runtime_mpv::capabilities(app))
        .await
        .map_err(|error| format!("native player capabilities task failed: {error}"))?
}

#[cfg(not(windows))]
pub async fn native_player_play(
    _app: tauri::AppHandle,
    _payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    Err("native Windows player is available only on Windows".into())
}

#[cfg(not(windows))]
pub async fn native_player_command(
    _app: tauri::AppHandle,
    _payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    Err("native Windows player is available only on Windows".into())
}

#[cfg(not(windows))]
pub async fn native_player_status(
    _app: tauri::AppHandle,
    _payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    Err("native Windows player is available only on Windows".into())
}

#[cfg(not(windows))]
pub async fn native_player_capabilities(
    _app: tauri::AppHandle,
    _payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    Err("native Windows player is available only on Windows".into())
}
