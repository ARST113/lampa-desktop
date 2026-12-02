#[path = "../../../windows/protocol.rs"]
mod protocol;
#[path = "../../../windows/mpv.rs"]
mod mpv;
#[path = "../../../windows/runtime_mpv.rs"]
mod runtime_mpv;
#[path = "../../../windows/subtitles.rs"]
mod subtitles;
#[path = "../../../windows/tracks.rs"]
mod tracks;
#[path = "../../../windows/window.rs"]
mod window;

pub async fn native_player_play(
    app: tauri::AppHandle,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let request = protocol::PlayRequest::from_json(&payload)?;
    tauri::async_runtime::spawn_blocking(move || runtime_mpv::play(app, request))
        .await
        .map_err(|error| format!("native player play task failed: {error}"))?
}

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

pub async fn native_player_capabilities(
    app: tauri::AppHandle,
    _payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    tauri::async_runtime::spawn_blocking(move || runtime_mpv::capabilities(app))
        .await
        .map_err(|error| format!("native player capabilities task failed: {error}"))?
}
