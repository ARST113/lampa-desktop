use std::path::{Path, PathBuf};
use tauri::{AppHandle, Manager, Runtime};

pub(crate) const MAX_PATH_LENGTH: usize = 32_767;

pub(crate) fn validate_path_text(value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err("Путь не указан".to_owned());
    }
    if value.len() > MAX_PATH_LENGTH {
        return Err("Путь слишком длинный".to_owned());
    }
    if value.chars().any(char::is_control) || value.contains("://") {
        return Err("Некорректный путь".to_owned());
    }
    #[cfg(windows)]
    {
        let normalized = value.replace('/', "\\");
        if normalized.starts_with("\\\\") {
            return Err("Сетевые и системные пути запрещены".to_owned());
        }
    }
    if !Path::new(value).is_absolute() {
        return Err("Нужен абсолютный путь".to_owned());
    }
    Ok(())
}

pub(crate) fn user_roots<R: Runtime>(app: &AppHandle<R>) -> Vec<PathBuf> {
    let resolver = app.path();
    let mut roots = Vec::new();
    macro_rules! add_root {
        ($method:ident) => {
            if let Ok(path) = resolver.$method() {
                roots.push(path);
            }
        };
    }
    add_root!(home_dir);
    #[cfg(not(target_os = "android"))]
    add_root!(desktop_dir);
    add_root!(document_dir);
    add_root!(download_dir);
    add_root!(video_dir);
    add_root!(audio_dir);
    add_root!(picture_dir);
    add_root!(app_config_dir);
    add_root!(app_data_dir);
    add_root!(app_local_data_dir);
    add_root!(app_cache_dir);
    add_root!(temp_dir);
    roots
}

pub(crate) fn canonical_roots<R: Runtime>(app: &AppHandle<R>) -> Vec<PathBuf> {
    user_roots(app)
        .into_iter()
        .filter_map(|path| path.canonicalize().ok())
        .collect()
}

pub(crate) fn path_within_roots(path: &Path, roots: &[PathBuf]) -> bool {
    roots.iter().any(|root| path.starts_with(root))
}

pub(crate) fn canonical_user_directory(value: &str, roots: &[PathBuf]) -> Result<PathBuf, String> {
    validate_path_text(value)?;
    let canonical = std::fs::canonicalize(value).map_err(|_| "Папка не существует".to_owned())?;
    if !canonical.is_dir() {
        return Err("Указанный путь не является папкой".to_owned());
    }
    if !path_within_roots(&canonical, roots) {
        return Err("Открытие этой папки запрещено".to_owned());
    }
    Ok(canonical)
}

pub(crate) fn canonical_user_file(value: &str, roots: &[PathBuf]) -> Result<PathBuf, String> {
    validate_path_text(value)?;
    let canonical = std::fs::canonicalize(value).map_err(|_| "Файл не существует".to_owned())?;
    if !canonical.is_file() {
        return Err("Указанный путь не является файлом".to_owned());
    }
    if !path_within_roots(&canonical, roots) {
        return Err("Доступ к этому файлу запрещён".to_owned());
    }
    Ok(canonical)
}

pub(crate) fn is_media_file(path: &Path) -> bool {
    let Some(extension) = path.extension() else {
        return false;
    };
    let extension = extension.to_string_lossy().to_ascii_lowercase();
    matches!(
        extension.as_str(),
        "mkv"
            | "mp4"
            | "m4v"
            | "avi"
            | "mov"
            | "webm"
            | "mpg"
            | "mpeg"
            | "ts"
            | "m2ts"
            | "3gp"
            | "mp3"
            | "flac"
            | "wav"
            | "m4a"
            | "aac"
            | "ogg"
            | "opus"
            | "wv"
            | "srt"
            | "ass"
            | "ssa"
            | "vtt"
    )
}

pub(crate) fn display_path(path: &Path) -> String {
    let value = path.to_string_lossy();
    #[cfg(windows)]
    {
        if let Some(stripped) = value.strip_prefix(r"\\?\") {
            if !stripped.starts_with("UNC\\") {
                return stripped.to_owned();
            }
        }
    }
    value.into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_validation_rejects_relative_control_and_url_values() {
        for value in [
            "",
            "relative/file",
            "https://example.com/a",
            "C:\\bad\0path",
        ] {
            assert!(validate_path_text(value).is_err(), "accepted {value:?}");
        }
    }

    #[test]
    fn directory_must_exist_and_be_a_directory() {
        let temp = tempfile::tempdir().unwrap();
        let roots = vec![temp.path().canonicalize().unwrap()];
        assert!(canonical_user_directory(temp.path().to_str().unwrap(), &roots).is_ok());
        assert_eq!(
            canonical_user_directory(temp.path().join("missing").to_str().unwrap(), &roots),
            Err("Папка не существует".to_owned())
        );
    }

    #[test]
    fn component_boundaries_do_not_allow_sibling_prefixes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("user");
        let sibling = temp.path().join("user-other");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&sibling).unwrap();
        let roots = vec![root.canonicalize().unwrap()];
        assert!(path_within_roots(&root.canonicalize().unwrap(), &roots));
        assert!(!path_within_roots(&sibling.canonicalize().unwrap(), &roots));
    }

    #[cfg(unix)]
    #[test]
    fn canonicalization_blocks_symlink_escape() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("allowed");
        let outside = temp.path().join("outside");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("escape")).unwrap();
        let roots = vec![root.canonicalize().unwrap()];
        assert!(canonical_user_directory(root.join("escape").to_str().unwrap(), &roots).is_err());
    }
}
