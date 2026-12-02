use crate::system::models::{Player, PlayerId, PLAYER_SPECS};
use crate::system::paths::display_path;
use crate::system::validation::validate_player_executable;
use std::collections::HashSet;

#[cfg(target_os = "windows")]
use crate::system::windows_players;

pub(crate) fn discover_players() -> Vec<Player> {
    #[cfg(target_os = "android")]
    {
        Vec::new()
    }
    #[cfg(target_os = "windows")]
    {
        windows_players::discover()
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        discover_unix()
    }
}

// A manually selected portable player is an installation just as valid as one
// found in Program Files or PATH. Keep a single entry per player ID, preferring
// the executable explicitly selected by the user.
pub(crate) fn discover_players_with_saved(
    mut players: Vec<Player>,
    saved_path: Option<&str>,
) -> Vec<Player> {
    let Some((spec, canonical)) = saved_path.and_then(|path| validate_player_executable(path).ok())
    else {
        return players;
    };
    let portable = Player::from_path(spec, display_path(&canonical));
    if let Some(installed) = players.iter_mut().find(|player| player.id == portable.id) {
        *installed = portable;
    } else {
        players.push(portable);
    }
    players
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn known_unix_paths(id: PlayerId) -> &'static [&'static str] {
    match id {
        PlayerId::Vlc => &[
            "/Applications/VLC.app/Contents/MacOS/VLC",
            "/usr/bin/vlc",
            "/usr/local/bin/vlc",
            "/snap/bin/vlc",
        ],
        PlayerId::Mpv => &[
            "/opt/homebrew/bin/mpv",
            "/usr/local/bin/mpv",
            "/usr/bin/mpv",
            "/snap/bin/mpv",
        ],
        PlayerId::MpcQt => &[
            "/usr/bin/mpc-qt",
            "/usr/local/bin/mpc-qt",
            "/snap/bin/mpc-qt",
        ],
        _ => &[],
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn discover_unix() -> Vec<Player> {
    let mut players = Vec::new();
    for spec in PLAYER_SPECS {
        let mut seen = HashSet::new();
        let mut found = None;
        for candidate in known_unix_paths(spec.id) {
            if let Ok((_, canonical)) = validate_player_executable(candidate) {
                if seen.insert(canonical.clone()) {
                    found = Some(canonical);
                    break;
                }
            }
        }
        if found.is_none() {
            for executable in spec
                .executables
                .iter()
                .filter(|name| !name.ends_with(".exe"))
            {
                if let Ok(resolved) = which::which(*executable) {
                    if let Ok((_, canonical)) =
                        validate_player_executable(resolved.to_str().unwrap_or_default())
                    {
                        if seen.insert(canonical.clone()) {
                            found = Some(canonical);
                            break;
                        }
                    }
                }
            }
        }
        if let Some(path) = found {
            players.push(Player::from_path(spec, display_path(&path)));
        }
    }
    players
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_never_returns_duplicate_player_ids() {
        let players = discover_players();
        let ids = players
            .iter()
            .map(|player| player.id.as_str())
            .collect::<HashSet<_>>();
        assert_eq!(ids.len(), players.len());
        for player in players {
            assert!(PlayerId::parse(&player.id).is_some());
            assert!(validate_player_executable(&player.path).is_ok());
        }
    }

    #[test]
    fn unix_catalog_has_no_windows_only_known_paths() {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            assert!(known_unix_paths(PlayerId::MpcHc).is_empty());
            assert!(!known_unix_paths(PlayerId::Vlc).is_empty());
        }
    }

    #[test]
    fn saved_portable_player_replaces_a_same_id_standard_install() {
        let temporary = tempfile::tempdir().unwrap();
        let executable = temporary
            .path()
            .join(if cfg!(windows) { "vlc.exe" } else { "vlc" });
        std::fs::write(&executable, b"test executable").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let players = vec![
            Player::from_path(&PLAYER_SPECS[0], "stale default VLC".to_owned()),
            Player::from_path(&PLAYER_SPECS[1], "mpv".to_owned()),
        ];
        let merged = discover_players_with_saved(players, executable.to_str());
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].id, "vlc");
        assert_eq!(
            merged[0].path,
            display_path(&executable.canonicalize().unwrap())
        );
        assert_eq!(merged[1].id, "mpv");
    }

    #[test]
    fn saved_portable_player_is_discovered_without_installation_and_invalid_path_is_ignored() {
        let temporary = tempfile::tempdir().unwrap();
        let executable = temporary
            .path()
            .join(if cfg!(windows) { "mpv.exe" } else { "mpv" });
        std::fs::write(&executable, b"test executable").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let merged = discover_players_with_saved(vec![], executable.to_str());
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].id, "mpv");
        assert!(discover_players_with_saved(vec![], Some("missing-player")).is_empty());
    }
}
