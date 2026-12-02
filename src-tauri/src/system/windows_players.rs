use crate::system::models::{Player, PlayerId, PlayerSpec, PLAYER_SPECS};
use crate::system::paths::display_path;
use crate::system::validation::validate_player_executable;
use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use winreg::enums::{
    HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_32KEY, KEY_WOW64_64KEY,
};
use winreg::RegKey;

fn environment_path(variable: &str, fallback: &str) -> PathBuf {
    std::env::var_os(variable)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(fallback))
}

fn known_paths(spec: &PlayerSpec) -> Vec<PathBuf> {
    let program_files = environment_path("ProgramFiles", r"C:\Program Files");
    let program_files_x86 = environment_path("ProgramFiles(x86)", r"C:\Program Files (x86)");
    let program_w6432 = environment_path(
        "ProgramW6432",
        program_files.to_str().unwrap_or(r"C:\Program Files"),
    );
    let mut paths = Vec::new();
    match spec.id {
        PlayerId::Vlc => {
            for root in [&program_files, &program_files_x86, &program_w6432] {
                paths.push(root.join("VideoLAN").join("VLC").join("vlc.exe"));
            }
            if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|value| !value.is_empty())
            {
                paths.push(
                    PathBuf::from(local)
                        .join("VideoLAN")
                        .join("VLC")
                        .join("vlc.exe"),
                );
            }
        }
        PlayerId::Mpv => {
            for root in [&program_files, &program_files_x86, &program_w6432] {
                paths.push(root.join("mpv").join("mpv.exe"));
            }
            if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|value| !value.is_empty())
            {
                let local = PathBuf::from(local);
                paths.push(local.join("Programs").join("mpv").join("mpv.exe"));
                paths.push(local.join("mpv").join("mpv.exe"));
            }
            if let Some(profile) = std::env::var_os("USERPROFILE").filter(|value| !value.is_empty())
            {
                paths.push(
                    PathBuf::from(profile)
                        .join("scoop")
                        .join("apps")
                        .join("mpv")
                        .join("current")
                        .join("mpv.exe"),
                );
            }
            if let Some(program_data) =
                std::env::var_os("ProgramData").filter(|value| !value.is_empty())
            {
                paths.push(
                    PathBuf::from(program_data)
                        .join("chocolatey")
                        .join("bin")
                        .join("mpv.exe"),
                );
            }
        }
        PlayerId::MpcHc => {
            paths.push(program_files.join("MPC-HC").join("mpc-hc64.exe"));
            paths.push(program_files_x86.join("MPC-HC").join("mpc-hc.exe"));
            paths.push(program_w6432.join("MPC-HC").join("mpc-hc64.exe"));
        }
        PlayerId::MpcBe => {
            paths.push(program_files.join("MPC-BE").join("mpc-be64.exe"));
            paths.push(program_files_x86.join("MPC-BE").join("mpc-be.exe"));
            paths.push(program_w6432.join("MPC-BE").join("mpc-be64.exe"));
        }
        PlayerId::Kmplayer => {
            paths.push(program_files.join("KMPlayer 64X").join("KMPlayer64.exe"));
            paths.push(program_files.join("KMPlayer").join("KMPlayer.exe"));
            paths.push(program_files_x86.join("KMPlayer").join("KMPlayer.exe"));
            paths.push(
                program_files_x86
                    .join("KMPlayer 64X")
                    .join("KMPlayer64.exe"),
            );
        }
        PlayerId::MpcQt => {
            paths.push(program_files.join("MPC-QT").join("mpc-qt64.exe"));
            paths.push(program_files_x86.join("MPC-QT").join("mpc-qt.exe"));
            paths.push(program_w6432.join("MPC-QT").join("mpc-qt64.exe"));
        }
    }
    paths
}

fn expand_environment(value: &str) -> Option<String> {
    let mut expanded = String::with_capacity(value.len());
    let mut remaining = value;
    while let Some(start) = remaining.find('%') {
        expanded.push_str(&remaining[..start]);
        let after = &remaining[start + 1..];
        let end = after.find('%')?;
        let name = &after[..end];
        if name.is_empty()
            || !name.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'(' || byte == b')'
            })
        {
            return None;
        }
        expanded.push_str(&std::env::var(name).ok()?);
        remaining = &after[end + 1..];
    }
    expanded.push_str(remaining);
    Some(expanded)
}

fn clean_registry_location(value: &str) -> Option<PathBuf> {
    if value.len() > 32_767 || value.chars().any(char::is_control) {
        return None;
    }
    let expanded = expand_environment(value)?;
    let trimmed = expanded.trim();
    let unquoted = trimmed
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .unwrap_or(trimmed);
    if unquoted.is_empty() || unquoted.contains('"') {
        return None;
    }
    let path = PathBuf::from(unquoted);
    if !path.is_absolute() || path.file_name().is_none() {
        return None;
    }
    let normalized = path.to_string_lossy().replace('/', "\\");
    if normalized.starts_with("\\\\") {
        return None;
    }
    Some(path)
}

fn location_candidates(spec: &PlayerSpec, location: &Path) -> Vec<PathBuf> {
    if location.is_file() {
        return vec![location.to_path_buf()];
    }
    spec.executables
        .iter()
        .filter(|name| name.to_ascii_lowercase().ends_with(".exe"))
        .map(|name| location.join(name))
        .collect()
}

fn registry_locations(spec: &PlayerSpec) -> Vec<String> {
    let keys: &[&str] = match spec.id {
        PlayerId::Vlc => &[r"SOFTWARE\VideoLAN\VLC"],
        PlayerId::Mpv => &[r"SOFTWARE\mpv", r"SOFTWARE\mpv.net"],
        PlayerId::MpcHc => &[r"Software\MPC-HC", r"Software\MPC-HC\Software"],
        PlayerId::MpcBe => &[r"Software\MPC-BE"],
        PlayerId::Kmplayer => &[r"Software\KMPlayer", r"Software\KMPlayer\KMPlayer"],
        PlayerId::MpcQt => &[r"Software\MPC-QT"],
    };
    let mut paths = keys.iter().map(|key| (*key).to_owned()).collect::<Vec<_>>();
    for executable in spec
        .executables
        .iter()
        .filter(|name| name.ends_with(".exe"))
    {
        paths.push(format!(
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\{executable}"
        ));
    }
    paths
}

fn read_registry_locations(spec: &PlayerSpec) -> Vec<PathBuf> {
    let values = [
        "",
        "InstallDir",
        "InstallLocation",
        "InstallPath",
        "Path",
        "ExePath",
        "AppPath",
        "ProgramPath",
    ];
    let mut locations = Vec::new();
    for key_path in registry_locations(spec) {
        for hive in [HKEY_LOCAL_MACHINE, HKEY_CURRENT_USER] {
            for access in [
                KEY_READ,
                KEY_READ | KEY_WOW64_64KEY,
                KEY_READ | KEY_WOW64_32KEY,
            ] {
                let Ok(key) = RegKey::predef(hive).open_subkey_with_flags(&key_path, access) else {
                    continue;
                };
                for value_name in values {
                    if let Ok(value) = key.get_value::<String, _>(value_name) {
                        if let Some(location) = clean_registry_location(&value) {
                            locations.extend(location_candidates(spec, &location));
                        }
                    }
                }
            }
        }
    }
    locations
}

fn accepted_path(
    spec: &PlayerSpec,
    candidate: PathBuf,
    seen: &mut HashSet<PathBuf>,
) -> Option<PathBuf> {
    let value = candidate.to_str()?;
    let (found_spec, canonical) = validate_player_executable(value).ok()?;
    if found_spec.id != spec.id || !seen.insert(canonical.clone()) {
        return None;
    }
    Some(canonical)
}

pub(crate) fn discover() -> Vec<Player> {
    let mut players = Vec::new();
    for spec in PLAYER_SPECS {
        let mut seen = HashSet::new();
        let mut found = None;
        for candidate in known_paths(spec) {
            if let Some(path) = accepted_path(spec, candidate, &mut seen) {
                found = Some(path);
                break;
            }
        }
        if found.is_none() {
            for candidate in read_registry_locations(spec) {
                if let Some(path) = accepted_path(spec, candidate, &mut seen) {
                    found = Some(path);
                    break;
                }
            }
        }
        if found.is_none() {
            for executable in spec
                .executables
                .iter()
                .filter(|name| name.ends_with(".exe"))
            {
                if let Ok(resolved) = which::which(OsString::from(*executable)) {
                    if let Some(path) = accepted_path(spec, resolved, &mut seen) {
                        found = Some(path);
                        break;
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
    fn registry_directory_locations_are_joined_with_expected_executable() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("KMPlayer64.exe"), b"binary").unwrap();
        let spec = PlayerSpec::for_id(PlayerId::Kmplayer);
        let candidates = location_candidates(spec, temp.path());
        assert!(candidates
            .iter()
            .any(|path| path.ends_with("KMPlayer64.exe")));
        assert!(accepted_path(spec, candidates[0].clone(), &mut HashSet::new()).is_some());
    }

    #[test]
    fn registry_command_lines_and_network_locations_are_rejected() {
        assert!(
            clean_registry_location(r#""C:\Program Files\VLC\vlc.exe" --fullscreen"#).is_none()
        );
        assert!(clean_registry_location(r"\\server\share\vlc.exe").is_none());
        assert!(clean_registry_location("relative\\vlc.exe").is_none());
    }
}
