use crate::error::AppError;
use crate::state::AppState;
use crate::system::discovery::discover_players;
use crate::system::models::{ExternalLaunchResult, PlayerId};
use crate::system::paths::canonical_roots;
use crate::system::storage::read_player_path;
use crate::system::validation::{
    parse_external_target, validate_mime_type, validate_player_executable, ExternalTarget,
};
use serde::Deserialize;
use serde_json::Value;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use tauri::{Manager, State, WebviewWindow};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ExternalLaunchRequest {
    url: String,
    #[serde(default)]
    player_id: Option<String>,
    #[serde(default)]
    share: bool,
    #[serde(default)]
    mime_type: Option<String>,
    // Position in seconds, matching the Lampa/native-player request contract.
    #[serde(default)]
    start_time: Option<f64>,
}

fn can_launch_in_player(target: &ExternalTarget) -> bool {
    match target {
        ExternalTarget::Http(_) | ExternalTarget::Local(_) => true,
        ExternalTarget::Link(url) => url.scheme() == "magnet",
        ExternalTarget::Content(_) => false,
    }
}

fn selected_player_path(
    player_id: Option<&str>,
    stored_path: Option<&str>,
    discovered: &[crate::system::models::Player],
) -> Result<Option<(PlayerId, PathBuf)>, String> {
    let saved = stored_path
        .and_then(|path| validate_player_executable(path).ok())
        .map(|(spec, path)| (spec.id, path));
    if let Some(player_id) = player_id {
        let id = PlayerId::parse(player_id).ok_or_else(|| "Неизвестный ID плеера".to_owned())?;
        if let Some((saved_id, path)) = saved {
            if saved_id == id {
                return Ok(Some((id, path)));
            }
        }
        let player = discovered
            .iter()
            .find(|player| PlayerId::parse(&player.id) == Some(id))
            .ok_or_else(|| "Плеер не найден".to_owned())?;
        return validate_player_executable(&player.path).map(|(_, path)| Some((id, path)));
    }
    Ok(saved)
}

const MAX_START_SECONDS: f64 = 604_800.0;

fn validated_start_time(value: Option<f64>) -> Result<Option<f64>, String> {
    match value {
        None | Some(0.0) => Ok(None),
        Some(value) if value.is_finite() && value > 0.0 && value <= MAX_START_SECONDS => {
            Ok(Some(value))
        }
        _ => Err("Некорректная начальная позиция воспроизведения".to_owned()),
    }
}

fn player_launch_args(
    id: PlayerId,
    target: &str,
    start_time: Option<f64>,
) -> Result<Vec<String>, String> {
    let Some(seconds) = validated_start_time(start_time)? else {
        return Ok(vec![target.to_owned()]);
    };
    let args = match id {
        PlayerId::Vlc => vec![format!("--start-time={seconds}"), target.to_owned()],
        PlayerId::Mpv => vec![format!("--start={seconds}"), target.to_owned()],
        PlayerId::MpcHc | PlayerId::MpcBe => {
            // MPC-HC/BE accept /startpos hh:mm:ss. Round to whole seconds;
            // their command-line parser does not promise fractional seconds.
            let position = seconds.round() as u64;
            let hh = position / 3600;
            let mm = (position / 60) % 60;
            let ss = position % 60;
            vec![
                target.to_owned(),
                "/startpos".to_owned(),
                format!("{hh:02}:{mm:02}:{ss:02}"),
            ]
        }
        _ => return Err("Этот плеер не поддерживает запуск с указанной позиции".to_owned()),
    };
    Ok(args)
}

fn launch_player(executable: PathBuf, args: &[String]) -> Result<(), String> {
    let mut command = Command::new(executable);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    CommandExt::creation_flags(&mut command, 0);
    command
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("Не удалось запустить плеер: {error}"))
}

#[tauri::command]
pub async fn external_player_launch(
    request: Value,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    let request = serde_json::from_value::<ExternalLaunchRequest>(request).map_err(|error| {
        AppError::invalid_argument(format!("Некорректный запрос плеера: {error}"))
    })?;
    if request.player_id.as_deref() == Some("") {
        return Err(AppError::invalid_argument("Неизвестный ID плеера"));
    }
    if let Some(mime) = &request.mime_type {
        validate_mime_type(mime).map_err(AppError::invalid_argument)?;
    }
    let start_time =
        validated_start_time(request.start_time).map_err(AppError::invalid_argument)?;
    let roots = canonical_roots(window.app_handle());
    let target = parse_external_target(&request.url, cfg!(target_os = "android"), &roots)
        .map_err(AppError::invalid_argument)?;

    #[cfg(target_os = "android")]
    {
        if start_time.is_some() {
            return Err(AppError::invalid_argument(
                "Системный Android-плеер не поддерживает запуск с указанной позиции",
            ));
        }
        if let Some(id) = &request.player_id {
            PlayerId::parse(id)
                .ok_or_else(|| AppError::invalid_argument("Неизвестный ID плеера"))?;
            // Android uses the system chooser; desktop executable IDs are not app package names.
        }
        crate::system::android::launch(&target, request.share, request.mime_type.as_deref())
            .map_err(AppError::new)?;
    }
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    {
        if request.share {
            return Err(AppError::invalid_argument(
                "Поделиться файлом через ACTION_SEND можно только на Android",
            ));
        }
        if can_launch_in_player(&target) {
            let stored_path = match read_player_path(&window).await {
                Ok(path) => path,
                Err(error) => {
                    tracing::warn!(%error, "Не удалось прочитать player_nw_path");
                    None
                }
            };
            let discovered = if request.player_id.is_some() {
                discover_players()
            } else {
                Vec::new()
            };
            let executable = match selected_player_path(
                request.player_id.as_deref(),
                stored_path.as_deref(),
                &discovered,
            ) {
                Ok(executable) => executable,
                Err(error) if request.player_id.is_none() => {
                    tracing::warn!(%error, "Сохранённый плеер недоступен; открываю URL в ОС");
                    None
                }
                Err(error) => return Err(AppError::invalid_argument(error)),
            };
            if let Some((id, executable)) = executable {
                let args = player_launch_args(id, &target.normalized(), start_time)
                    .map_err(AppError::invalid_argument)?;
                launch_player(executable, &args).map_err(AppError::new)?;
                return serde_json::to_value(ExternalLaunchResult { success: true })
                    .map_err(|error| AppError::new(format!("Ошибка ответа: {error}")));
            }
        }
        if start_time.is_some() {
            return Err(AppError::invalid_argument(
                "Для запуска с указанной позиции требуется выбранный внешний плеер",
            ));
        }
        let external = target.normalized();
        tokio::task::spawn_blocking(move || opener::open(external))
            .await
            .map_err(|error| AppError::new(format!("Не удалось открыть ссылку: {error}")))?
            .map_err(|error| AppError::new(format!("Не удалось открыть ссылку: {error}")))?;
    }
    serde_json::to_value(ExternalLaunchResult { success: true })
        .map_err(|error| AppError::new(format!("Ошибка ответа: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::validation::infer_mime_type;
    use std::path::Path;

    #[test]
    fn external_request_uses_the_documented_camel_case_shape() {
        let request: ExternalLaunchRequest = serde_json::from_value(serde_json::json!({
            "url": "https://example.com/video",
            "playerId": "vlc",
            "share": false,
            "mimeType": "video/mp4",
            "startTime": 67.5
        }))
        .unwrap();
        assert_eq!(request.player_id.as_deref(), Some("vlc"));
        assert!(!request.share);
        assert_eq!(request.start_time, Some(67.5));
        assert!(
            serde_json::from_value::<ExternalLaunchRequest>(serde_json::json!({
                "url": "https://example.com",
                "shell": true
            }))
            .is_err()
        );
    }

    #[test]
    fn telephone_links_never_go_to_a_media_player() {
        let target = parse_external_target("tel:+1234", false, &[]).unwrap();
        assert!(!can_launch_in_player(&target));
        let magnet = parse_external_target("magnet:?xt=urn:btih:abcdef", false, &[]).unwrap();
        assert!(can_launch_in_player(&magnet));
    }

    #[test]
    fn local_mime_inference_handles_media_and_subtitles() {
        assert_eq!(infer_mime_type(Path::new("movie.mkv")), "video/x-matroska");
        assert_eq!(
            infer_mime_type(Path::new("captions.srt")),
            "application/x-subrip"
        );
    }

    #[test]
    fn saved_portable_executable_is_used_for_matching_id() {
        let temporary = tempfile::tempdir().unwrap();
        let saved = temporary
            .path()
            .join(if cfg!(windows) { "mpv.exe" } else { "mpv" });
        std::fs::write(&saved, b"test executable").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&saved, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let players = vec![crate::system::models::Player::from_path(
            crate::system::models::PlayerSpec::for_id(PlayerId::Mpv),
            "obsolete mpv installation".to_owned(),
        )];
        let selected = selected_player_path(Some("mpv"), saved.to_str(), &players).unwrap();
        assert_eq!(
            selected,
            Some((PlayerId::Mpv, saved.canonicalize().unwrap()))
        );
        assert_eq!(
            selected_player_path(None, saved.to_str(), &[]).unwrap(),
            Some((PlayerId::Mpv, saved.canonicalize().unwrap()))
        );
        assert!(selected_player_path(Some("vlc"), saved.to_str(), &[]).is_err());
    }

    #[test]
    fn explicit_player_id_never_launches_a_different_saved_player() {
        let temporary = tempfile::tempdir().unwrap();
        let saved = temporary
            .path()
            .join(if cfg!(windows) { "mpv.exe" } else { "mpv" });
        let vlc = temporary
            .path()
            .join(if cfg!(windows) { "vlc.exe" } else { "vlc" });
        for executable in [&saved, &vlc] {
            std::fs::write(executable, b"test executable").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(executable, std::fs::Permissions::from_mode(0o700))
                    .unwrap();
            }
        }
        let installed = vec![crate::system::models::Player::from_path(
            crate::system::models::PlayerSpec::for_id(PlayerId::Vlc),
            vlc.to_string_lossy().into_owned(),
        )];
        assert_eq!(
            selected_player_path(Some("vlc"), saved.to_str(), &installed).unwrap(),
            Some((PlayerId::Vlc, vlc.canonicalize().unwrap()))
        );
    }

    #[test]
    fn external_launch_builds_supported_seek_arguments_without_shell_parsing() {
        let media = "https://example.com/my%20movie.mkv?token=a%26b";
        assert_eq!(
            player_launch_args(PlayerId::Vlc, media, Some(75.5)).unwrap(),
            vec!["--start-time=75.5", media]
        );
        assert_eq!(
            player_launch_args(PlayerId::Mpv, media, Some(75.5)).unwrap(),
            vec!["--start=75.5", media]
        );
        for id in [PlayerId::MpcHc, PlayerId::MpcBe] {
            assert_eq!(
                player_launch_args(id, media, Some(3723.8)).unwrap(),
                vec![media, "/startpos", "01:02:04"]
            );
        }
        assert_eq!(
            player_launch_args(PlayerId::Vlc, media, None).unwrap(),
            vec![media]
        );
        assert!(player_launch_args(PlayerId::Kmplayer, media, Some(30.0)).is_err());
    }

    #[test]
    fn invalid_seek_positions_cannot_be_passed_to_players() {
        for position in [-1.0, f64::NAN, f64::INFINITY, 604_800.01] {
            assert!(validated_start_time(Some(position)).is_err());
        }
        assert_eq!(validated_start_time(Some(0.0)).unwrap(), None);
    }
}
