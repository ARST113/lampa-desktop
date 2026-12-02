pub mod app;
pub mod cloud;
#[cfg(target_os = "android")]
pub mod player_android;
pub mod player_windows;
pub mod settings;
pub mod store;
pub mod subtitles;
pub mod system;
pub mod torrserver;

pub const TORRSERVER_OUTPUT_EVENT: &str = "torrserver-output";
pub const SUBTITLES_STREAM_EVENT: &str = "desktop-subtitles-stream";
pub const SUBTITLES_DATA_EVENT: &str = "desktop-subtitles-data";
pub const NATIVE_PLAYER_EVENT: &str = "native-player-event";

use crate::error::AppError;
use crate::state::AppState;
use serde_json::Value;

/// Keep the trusted-origin state aligned with mutations made by the settings
/// store. AppState persists the same config file, so only changed values are
/// written to avoid replacing unrelated keys with an older snapshot.
pub(crate) fn sync_state(state: &AppState, snapshot: &Value) -> Result<(), AppError> {
    state.sync_from_snapshot(snapshot)
}
