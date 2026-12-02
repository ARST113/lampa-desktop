use crate::error::AppError;
use crate::state::AppState;
use crate::system::discovery::{discover_players, discover_players_with_saved};
use crate::system::models::{
    AvailablePlayer, Player, PlayerDetails, PlayerId, PlayerWithDefault, SaveDefaultResult,
    PLAYER_SPECS,
};
use crate::system::paths::display_path;
use crate::system::storage::{
    read_default_player_id, read_player_path, save_default_and_path, save_default_player,
};
use crate::system::validation::validate_player_executable;
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;
use tauri::{Manager, State, WebviewWindow};
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
use tauri_plugin_dialog::DialogExt;

fn json<T: Serialize>(value: T) -> Result<Value, AppError> {
    serde_json::to_value(value)
        .map_err(|error| AppError::new(format!("Не удалось сериализовать ответ: {error}")))
}

async fn discovered_with_saved(window: &WebviewWindow) -> (Vec<Player>, Option<PlayerId>) {
    let saved_path = match read_player_path(window).await {
        Ok(path) => path,
        Err(error) => {
            tracing::warn!(%error, "Не удалось прочитать сохранённый путь плеера");
            None
        }
    };
    let saved_id = saved_path
        .as_deref()
        .and_then(|path| validate_player_executable(path).ok())
        .map(|(spec, _)| spec.id);
    (
        discover_players_with_saved(discover_players(), saved_path.as_deref()),
        saved_id,
    )
}

fn preferred_player<'a>(
    players: &'a [Player],
    saved_id: Option<PlayerId>,
    default_id: Option<PlayerId>,
) -> Option<&'a Player> {
    // player_nw_path is the actual executable used by Lampa. It also covers
    // profiles migrated from Electron where defaultPlayer was not updated.
    [saved_id, default_id]
        .into_iter()
        .flatten()
        .find_map(|id| {
            players
                .iter()
                .find(|player| PlayerId::parse(&player.id) == Some(id))
        })
        .or_else(|| players.first())
}

async fn choose_default(
    window: &WebviewWindow,
    players: &[Player],
    saved_id: Option<PlayerId>,
) -> Option<Player> {
    let default_id = read_default_player_id(window).await.ok().flatten();
    let selected = preferred_player(players, saved_id, default_id)?.clone();
    let selected_id = PlayerId::parse(&selected.id).expect("discovered ID");
    if default_id != Some(selected_id) {
        if let Err(error) = save_default_player(window, selected_id).await {
            tracing::warn!(%error, "Не удалось сохранить defaultPlayer");
        }
    }
    Some(selected)
}

async fn players_with_default(window: &WebviewWindow) -> (Vec<Player>, Option<Player>) {
    let (players, saved_id) = discovered_with_saved(window).await;
    let default = choose_default(window, &players, saved_id).await;
    (players, default)
}

fn detailed_players(players: Vec<Player>, default: Option<Player>) -> Vec<PlayerWithDefault> {
    let default_id = default.map(|player| player.id);
    players
        .into_iter()
        .map(|player| PlayerWithDefault {
            is_default: default_id.as_deref() == Some(player.id.as_str()),
            player,
        })
        .collect()
}

#[tauri::command]
pub async fn player_get_all(
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    let (players, default) = players_with_default(&window).await;
    json(detailed_players(players, default))
}

#[tauri::command]
pub async fn player_get_default(
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Option<Value>, AppError> {
    state.require_trusted(&window)?;
    let (players, saved_id) = discovered_with_saved(&window).await;
    let Some(default) = choose_default(&window, &players, saved_id).await else {
        return Ok(None);
    };
    json(default).map(Some)
}

#[tauri::command]
pub async fn player_set_default(
    player_id: String,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<bool, AppError> {
    state.require_trusted(&window)?;
    let Some(id) = PlayerId::parse(&player_id) else {
        return Ok(false);
    };
    let Some(player) = discovered_with_saved(&window)
        .await
        .0
        .into_iter()
        .find(|player| PlayerId::parse(&player.id) == Some(id))
    else {
        return Ok(false);
    };
    Ok(save_default_and_path(&window, id, &player.path)
        .await
        .unwrap_or(false))
}

#[tauri::command]
pub async fn player_find(
    player_id: String,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Option<Value>, AppError> {
    state.require_trusted(&window)?;
    let Some(id) = PlayerId::parse(&player_id) else {
        return Ok(None);
    };
    let player = discovered_with_saved(&window)
        .await
        .0
        .into_iter()
        .find(|player| PlayerId::parse(&player.id) == Some(id));
    match player {
        Some(player) => json(player).map(Some),
        None => Ok(None),
    }
}

#[tauri::command]
pub async fn player_find_all(
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    let players = discovered_with_saved(&window)
        .await
        .0
        .into_iter()
        .map(|player| (player.id.clone(), player))
        .collect::<BTreeMap<_, _>>();
    json(players)
}

#[tauri::command]
pub async fn player_select_manual(
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Option<String>, AppError> {
    state.require_trusted(&window)?;
    #[cfg(target_os = "android")]
    {
        let _ = window;
        Ok(None)
    }
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    {
        let app = window.app_handle().clone();
        let dialog_window = window.clone();
        let selected = tokio::task::spawn_blocking(move || -> Result<Option<String>, AppError> {
            let mut dialog = app
                .dialog()
                .file()
                .set_title("Выберите медиа плеер")
                .set_parent(&dialog_window);
            #[cfg(windows)]
            {
                dialog = dialog.add_filter("Media Player", &["exe"]);
                let directory = std::env::var_os("ProgramFiles")
                    .filter(|value| !value.is_empty())
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Program Files"));
                if directory.is_dir() {
                    dialog = dialog.set_directory(directory);
                }
            }
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            {
                dialog = dialog.add_filter("Media Player", &["*"]);
                let directory = std::path::PathBuf::from("/usr/bin");
                if directory.is_dir() {
                    dialog = dialog.set_directory(directory);
                }
            }
            match dialog.blocking_pick_file() {
                Some(path) => path
                    .into_path()
                    .map(|path| path.to_string_lossy().into_owned())
                    .map(Some)
                    .map_err(|error| {
                        AppError::new(format!("Не удалось получить путь плеера: {error}"))
                    }),
                None => Ok(None),
            }
        })
        .await
        .map_err(|error| AppError::new(format!("Не удалось открыть диалог плеера: {error}")))??;

        let Some(selected) = selected else {
            return Ok(None);
        };
        let (spec, canonical) =
            validate_player_executable(&selected).map_err(AppError::invalid_argument)?;
        let path = display_path(&canonical);
        if let Err(error) = save_default_and_path(&window, spec.id, &path).await {
            tracing::warn!(%error, "Выбранный плеер не сохранён в localStorage");
        }
        Ok(Some(path))
    }
}

#[tauri::command]
pub async fn player_save_path(
    player_path: Option<String>,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<bool, AppError> {
    state.require_trusted(&window)?;
    let (id, path) = if let Some(path) = player_path {
        let (spec, canonical) =
            validate_player_executable(&path).map_err(AppError::invalid_argument)?;
        (spec.id, display_path(&canonical))
    } else {
        let (players, saved_id) = discovered_with_saved(&window).await;
        let Some(default) = choose_default(&window, &players, saved_id).await else {
            return Ok(false);
        };
        (
            PlayerId::parse(&default.id).expect("discovered ID"),
            default.path,
        )
    };
    Ok(save_default_and_path(&window, id, &path)
        .await
        .unwrap_or(false))
}

#[tauri::command]
pub async fn player_get_available(
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    let players = PLAYER_SPECS
        .iter()
        .map(|spec| AvailablePlayer {
            id: spec.id.as_str().to_owned(),
            name: spec.name.to_owned(),
            description: spec.description.to_owned(),
            supported: {
                #[cfg(target_os = "windows")]
                {
                    true
                }
                #[cfg(target_os = "android")]
                {
                    false
                }
                #[cfg(target_os = "macos")]
                {
                    spec.id == PlayerId::Vlc
                }
                #[cfg(target_os = "linux")]
                {
                    matches!(spec.id, PlayerId::Vlc | PlayerId::Mpv | PlayerId::MpcQt)
                }
            },
        })
        .collect::<Vec<_>>();
    json(players)
}

#[tauri::command]
pub async fn player_get_all_with_details(
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    let (players, default) = players_with_default(&window).await;
    json(PlayerDetails {
        success: true,
        players: detailed_players(players, default),
    })
}

#[tauri::command]
pub async fn player_set_default_and_save(
    player_id: String,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Value, AppError> {
    state.require_trusted(&window)?;
    let failure = || SaveDefaultResult {
        success: false,
        saved: None,
    };
    let Some(id) = PlayerId::parse(&player_id) else {
        return json(failure());
    };
    let Some(player) = discovered_with_saved(&window)
        .await
        .0
        .into_iter()
        .find(|player| PlayerId::parse(&player.id) == Some(id))
    else {
        return json(failure());
    };
    let saved = save_default_and_path(&window, id, &player.path)
        .await
        .unwrap_or(false);
    json(SaveDefaultResult {
        success: saved,
        saved: Some(saved),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn details_mark_only_the_selected_default() {
        let players = vec![
            Player::from_path(&PLAYER_SPECS[0], "vlc".to_owned()),
            Player::from_path(&PLAYER_SPECS[1], "mpv".to_owned()),
        ];
        let default = players[1].clone();
        let detailed = detailed_players(players, Some(default));
        assert!(!detailed[0].is_default);
        assert!(detailed[1].is_default);
        assert_eq!(serde_json::to_value(&detailed[1]).unwrap()["id"], "mpv");
    }

    #[test]
    fn manually_selected_player_takes_priority_over_stale_default_id() {
        let players = vec![
            Player::from_path(&PLAYER_SPECS[0], "installed vlc".to_owned()),
            Player::from_path(&PLAYER_SPECS[1], "portable mpv".to_owned()),
        ];
        let preferred = preferred_player(&players, Some(PlayerId::Mpv), Some(PlayerId::Vlc));
        assert_eq!(preferred.unwrap().path, "portable mpv");
        let fallback = preferred_player(&players, None, Some(PlayerId::Vlc));
        assert_eq!(fallback.unwrap().path, "installed vlc");
    }
}
