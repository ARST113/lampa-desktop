//! Persistent application settings shared by store, settings and cloud modules.
//!
//! The JSON file deliberately remains compatible with the Electron `electron-store`
//! layout. Reads always go through the file so edits made by another Lampa process
//! are visible; a process-local lock makes read/modify/write operations atomic.

use serde_json::{json, Value};
use std::env;
use std::fs;
#[cfg(unix)]
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};
use tauri::{AppHandle, Manager};
use tempfile::NamedTempFile;
use url::Url;

pub const DEFAULT_LAMPA_URL: &str = "http://lampa.mx";
pub const CONFIG_FILE_NAME: &str = "config.json";
const CONFIG_MARKER: &str = ".config-migrated";
const DEV_PROFILE_NAME: &str = "Lampa-Dev";
const PORTABLE_DIR_NAME: &str = "LampaData";

static STORE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn store_lock() -> MutexGuard<'static, ()> {
    STORE_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Defaults are intentionally not normalized: Electron writes this exact URL on
/// first launch. A subsequently supplied URL is normalized by `normalize_http_url`.
pub fn default_app_settings() -> Value {
    json!({
        "lampaUrl": DEFAULT_LAMPA_URL,
        "fullscreenMode": "last",
        "webSecurity": true,
        "autoUpdate": true,
        "windowState": {},
        "tsVersion": null,
        "tsPath": null,
        "tsAutoStart": false,
        "tsPort": 8090,
        "tsUseGst": false,
        "defaultPlayer": "vlc"
    })
}

/// Validate and normalize an HTTP(S) URL exactly like the legacy navigation helper.
/// This checks syntax, not whether the server is currently reachable.
pub fn normalize_http_url(value: &str) -> Result<String, String> {
    let trimmed = value.trim();
    let parsed = Url::parse(trimmed).map_err(|_| "Некорректный URL Lampa".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("URL Lampa должен использовать HTTP или HTTPS".to_string());
    }
    if parsed.host_str().is_none() {
        return Err("URL Lampa должен содержать адрес сервера".to_string());
    }
    Ok(parsed.into())
}

/// Resolve the Windows portable root, if this process is in portable mode.
/// An explicitly supplied directory wins over the runtime EXE directory.
pub fn resolve_portable_root() -> Option<PathBuf> {
    if !cfg!(target_os = "windows") {
        return None;
    }

    if let Some(directory) = nonempty_env("PORTABLE_EXECUTABLE_DIR") {
        return Some(resolve_path(Path::new(&directory)).ok()?);
    }
    if let Some(file) = nonempty_env("PORTABLE_EXECUTABLE_FILE") {
        let file = resolve_path(Path::new(&file)).ok()?;
        return file.parent().map(Path::to_path_buf);
    }

    let executable = env::current_exe().ok()?;
    let parent = executable.parent()?;
    if parent.join("portable.flag").is_file() {
        return Some(parent.to_path_buf());
    }
    None
}

fn nonempty_env(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Lexically resolve a path without requiring the destination to exist.
fn resolve_path(path: &Path) -> Result<PathBuf, String> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()
            .map_err(|_| "Не удалось определить текущий каталог".to_string())?
            .join(path)
    };

    let mut result = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                result.pop();
            }
            other => result.push(other.as_os_str()),
        }
    }
    Ok(result)
}

pub fn is_dev_profile() -> bool {
    env::args().any(|argument| argument == "--dev")
        || env::var("NODE_ENV").is_ok_and(|value| value == "development")
}

fn profile_data_dir(base: PathBuf, portable: Option<PathBuf>, dev: bool) -> PathBuf {
    profile_data_dir_for(env::consts::OS, base, portable, dev)
}

fn profile_data_dir_for(
    platform: &str,
    base: PathBuf,
    portable: Option<PathBuf>,
    dev: bool,
) -> PathBuf {
    if platform == "android" {
        // Android never consults portable variables or host filesystem paths.
        return if dev { base.join("Dev") } else { base };
    }

    if dev {
        if let Some(root) = portable {
            // This mirrors Electron main.js: Lampa-Dev sits beside LampaData.
            return root.join(DEV_PROFILE_NAME);
        }
        return base.parent().unwrap_or(&base).join(DEV_PROFILE_NAME);
    }

    portable
        .map(|root| root.join(PORTABLE_DIR_NAME))
        .unwrap_or(base)
}

fn data_dir_path(app: &AppHandle) -> Result<PathBuf, String> {
    let base = app
        .path()
        .app_data_dir()
        .map_err(|_| "Не удалось определить каталог данных приложения".to_string())?;
    let portable = resolve_portable_root();
    Ok(profile_data_dir(base, portable, is_dev_profile()))
}

/// Return the profile data directory and create it, including the legacy Session folder.
pub fn data_dir(app: &AppHandle) -> Result<PathBuf, String> {
    let directory = data_dir_path(app)?;
    fs::create_dir_all(directory.join("Session"))
        .map_err(|error| format!("Не удалось создать каталог данных: {error}"))?;
    Ok(directory)
}

/// Alias with an explicit name for callers integrating Tauri state.
pub fn app_data_dir(app: &AppHandle) -> Result<PathBuf, String> {
    data_dir(app)
}

/// Return the active profile's `config.json` path without writing the file.
pub fn config_path(app: &AppHandle) -> Result<PathBuf, String> {
    Ok(data_dir_path(app)?.join(CONFIG_FILE_NAME))
}

fn electron_source_path(target: &Path, dev: bool, portable: bool) -> Option<PathBuf> {
    if cfg!(target_os = "android") || portable {
        // A portable profile must never inherit settings from the installed profile.
        return None;
    }
    let profile = if dev { DEV_PROFILE_NAME } else { "Lampa" };
    let source = dirs::config_dir()?.join(profile).join(CONFIG_FILE_NAME);
    if paths_equal(&source, target) || source.is_file() {
        Some(source)
    } else {
        None
    }
}

fn paths_equal(left: &Path, right: &Path) -> bool {
    match (left.canonicalize(), right.canonicalize()) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

fn marker_path(config: &Path) -> PathBuf {
    config.with_file_name(CONFIG_MARKER)
}

fn read_config_object(path: &Path) -> Result<Value, String> {
    let text = fs::read_to_string(path)
        .map_err(|error| format!("Не удалось прочитать настройки: {error}"))?;
    let value: Value =
        serde_json::from_str(&text).map_err(|_| "Файл настроек повреждён".to_string())?;
    if !value.is_object() {
        return Err("Файл настроек должен содержать JSON-объект".to_string());
    }
    Ok(value)
}

fn read_config(path: &Path) -> Result<Value, String> {
    let mut value = read_config_object(path)?;
    validate_app_settings(&mut value, true)?;
    Ok(value)
}

fn merge_defaults(mut settings: Value) -> Result<Value, String> {
    let object = settings
        .as_object_mut()
        .ok_or_else(|| "Настройки должны быть JSON-объектом".to_string())?;
    let defaults = default_app_settings();
    let default_object = defaults.as_object().expect("defaults are an object");
    for (key, value) in default_object {
        object.entry(key.clone()).or_insert_with(|| value.clone());
    }
    validate_app_settings(&mut settings, true)?;
    Ok(settings)
}

fn validate_app_settings(
    settings: &mut Value,
    preserve_default_spelling: bool,
) -> Result<(), String> {
    let object = settings
        .as_object_mut()
        .ok_or_else(|| "Настройки должны быть JSON-объектом".to_string())?;
    let url = object
        .get("lampaUrl")
        .and_then(Value::as_str)
        .ok_or_else(|| "Настройки должны содержать строковое поле lampaUrl".to_string())?;
    let normalized = normalize_http_url(url)?;
    if !(preserve_default_spelling && url == DEFAULT_LAMPA_URL && normalized != DEFAULT_LAMPA_URL) {
        object.insert("lampaUrl".into(), Value::String(normalized));
    }
    if let Some(value) = object.get("fullscreenMode") {
        if !matches!(value.as_str(), Some("always" | "never" | "last")) {
            return Err("fullscreenMode должен быть always, never или last".to_string());
        }
    }
    Ok(())
}

fn initialize_config(
    target: &Path,
    source: Option<&Path>,
) -> Result<(Value, bool, Option<PathBuf>), String> {
    let target_exists = target.is_file();
    if target_exists && marker_path(target).is_file() {
        return Ok((read_config(target)?, false, None));
    }

    let source_exists = source.filter(|path| path.is_file()).map(Path::to_path_buf);
    let loaded = if target_exists {
        read_config_object(target)?
    } else if let Some(source) = source_exists.as_deref() {
        read_config_object(source)?
    } else {
        default_app_settings()
    };
    let migrated = !target_exists && source_exists.is_some();
    let settings = merge_defaults(loaded)?;
    atomic_write_json(target, &settings)?;
    atomic_write_bytes(&marker_path(target), b"1\n")?;
    Ok((settings, migrated, source_exists.filter(|_| migrated)))
}

fn ensure_config(app: &AppHandle) -> Result<Value, String> {
    let _guard = store_lock();
    let target = config_path(app)?;
    let dev = is_dev_profile();
    let source = electron_source_path(
        &target,
        dev,
        cfg!(target_os = "windows") && resolve_portable_root().is_some(),
    );
    initialize_config(&target, source.as_deref()).map(|(settings, _, _)| settings)
}

/// Merge existing Electron settings into a newly created Rust config. This is
/// idempotent, never overwrites an existing destination, and never removes the source.
pub fn migrate_electron_config(app: &AppHandle) -> Result<Value, String> {
    let _guard = store_lock();
    let target = config_path(app)?;
    let dev = is_dev_profile();
    let portable = cfg!(target_os = "windows") && resolve_portable_root().is_some();
    let source = electron_source_path(&target, dev, portable);
    let (_, migrated, used_source) = initialize_config(&target, source.as_deref())?;
    Ok(json!({
        "success": true,
        "migrated": migrated,
        "dev": dev,
        "portable": portable,
        "source": used_source.map(|path| path.to_string_lossy().into_owned()),
        "destination": target.to_string_lossy().into_owned()
    }))
}

pub fn get_app_settings(app: &AppHandle, key: &str) -> Result<Value, String> {
    let settings = snapshot_app_settings(app)?;
    Ok(settings.get(key).cloned().unwrap_or(Value::Null))
}

pub fn get_app_setting(app: &AppHandle, key: &str) -> Result<Value, String> {
    get_app_settings(app, key)
}

pub fn set_app_settings(app: &AppHandle, key: &str, value: Value) -> Result<Value, String> {
    let _guard = store_lock();
    let target = config_path(app)?;
    let dev = is_dev_profile();
    let portable = cfg!(target_os = "windows") && resolve_portable_root().is_some();
    let source = electron_source_path(&target, dev, portable);
    let (mut settings, _, _) = initialize_config(&target, source.as_deref())?;

    let mut value = value;
    if key == "lampaUrl" {
        let url = value
            .as_str()
            .ok_or_else(|| "lampaUrl должен быть строкой".to_string())?;
        value = Value::String(normalize_http_url(url)?);
    } else if key == "fullscreenMode"
        && !matches!(value.as_str(), Some("always" | "never" | "last"))
    {
        return Err("fullscreenMode должен быть always, never или last".to_string());
    }
    settings
        .as_object_mut()
        .expect("settings are an object")
        .insert(key.to_string(), value);
    atomic_write_json(&target, &settings)?;
    Ok(Value::Null)
}

pub fn set_app_setting(app: &AppHandle, key: &str, value: Value) -> Result<Value, String> {
    set_app_settings(app, key, value)
}

pub fn snapshot_app_settings(app: &AppHandle) -> Result<Value, String> {
    ensure_config(app)
}

/// Return a snapshot of the complete app object.
pub fn app_settings_snapshot(app: &AppHandle) -> Result<Value, String> {
    snapshot_app_settings(app)
}

/// Merge a validated app object into the current settings. An omitted lampaUrl is
/// preserved, which makes this suitable for legacy LOCAL/cloud import semantics.
pub fn replace_app_settings(app: &AppHandle, replacement: Value) -> Result<Value, String> {
    let _guard = store_lock();
    let target = config_path(app)?;
    let dev = is_dev_profile();
    let portable = cfg!(target_os = "windows") && resolve_portable_root().is_some();
    let source = electron_source_path(&target, dev, portable);
    let (mut settings, _, _) = initialize_config(&target, source.as_deref())?;
    let replacement = replacement
        .as_object()
        .ok_or_else(|| "Поле app должно быть JSON-объектом".to_string())?;

    let current_url = settings.get("lampaUrl").cloned();
    let settings_object = settings.as_object_mut().expect("settings are an object");
    for (key, value) in replacement {
        settings_object.insert(key.clone(), value.clone());
    }
    if !replacement.contains_key("lampaUrl") {
        if let Some(url) = current_url {
            settings_object.insert("lampaUrl".into(), url);
        }
    }
    validate_app_settings(&mut settings, true)?;
    atomic_write_json(&target, &settings)?;
    Ok(settings)
}

/// Restore an exact in-memory snapshot if a settings import fails after persistence.
pub(crate) fn restore_app_settings_exact(app: &AppHandle, snapshot: Value) -> Result<(), String> {
    let _guard = store_lock();
    let target = config_path(app)?;
    let mut snapshot = snapshot;
    validate_app_settings(&mut snapshot, true)?;
    atomic_write_json(&target, &snapshot)
}

/// Write JSON atomically in the target directory. Temp files are cleaned up on error.
pub(crate) fn atomic_write_json(path: &Path, value: &Value) -> Result<(), String> {
    let mut bytes = serde_json::to_vec_pretty(value)
        .map_err(|_| "Не удалось сериализовать настройки".to_string())?;
    bytes.push(b'\n');
    atomic_write_bytes(path, &bytes)
}

fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "Некорректный путь файла настроек".to_string())?;
    fs::create_dir_all(parent)
        .map_err(|error| format!("Не удалось создать каталог настроек: {error}"))?;
    let mut temporary = NamedTempFile::new_in(parent)
        .map_err(|error| format!("Не удалось создать временный файл настроек: {error}"))?;
    temporary
        .write_all(bytes)
        .and_then(|_| temporary.flush())
        .and_then(|_| temporary.as_file().sync_all())
        .map_err(|error| format!("Не удалось записать настройки: {error}"))?;
    temporary
        .persist(path)
        .map_err(|error| format!("Не удалось заменить файл настроек: {error}"))?;

    // Best-effort directory fsync makes the rename durable on Unix. Windows does
    // not permit opening a directory with std::fs::File.
    #[cfg(unix)]
    if let Ok(directory) = OpenOptions::new().read(true).open(parent) {
        let _ = directory.sync_all();
    }
    Ok(())
}

#[tauri::command]
pub fn store_get(app: AppHandle, key: String) -> Result<Value, String> {
    get_app_settings(&app, &key)
}

#[tauri::command]
pub fn store_set(app: AppHandle, key: String, value: Value) -> Result<Value, String> {
    set_app_settings(&app, &key, value)
}

#[tauri::command]
pub fn store_has(app: AppHandle, key: String) -> Result<Value, String> {
    let settings = snapshot_app_settings(&app)?;
    Ok(Value::Bool(
        settings
            .as_object()
            .expect("settings are an object")
            .contains_key(&key),
    ))
}

#[tauri::command]
pub fn store_delete(app: AppHandle, key: String) -> Result<Value, String> {
    if key == "lampaUrl" {
        return Err("Параметр lampaUrl удалять нельзя".to_string());
    }
    let _guard = store_lock();
    let target = config_path(&app)?;
    let dev = is_dev_profile();
    let portable = cfg!(target_os = "windows") && resolve_portable_root().is_some();
    let source = electron_source_path(&target, dev, portable);
    let (mut settings, _, _) = initialize_config(&target, source.as_deref())?;
    let deleted = settings
        .as_object_mut()
        .expect("settings are an object")
        .remove(&key)
        .is_some();
    if deleted {
        atomic_write_json(&target, &settings)?;
    }
    Ok(Value::Bool(deleted))
}

#[tauri::command]
pub fn store_snapshot(app: AppHandle) -> Result<Value, String> {
    snapshot_app_settings(&app)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    #[test]
    fn defaults_match_electron() {
        let value = default_app_settings();
        assert_eq!(value["lampaUrl"], "http://lampa.mx");
        assert_eq!(value["fullscreenMode"], "last");
        assert_eq!(value["webSecurity"], true);
        assert_eq!(value["autoUpdate"], true);
        assert_eq!(value["windowState"], json!({}));
        assert_eq!(value["tsVersion"], Value::Null);
        assert_eq!(value["tsPath"], Value::Null);
        assert_eq!(value["tsAutoStart"], false);
        assert_eq!(value["tsPort"], 8090);
        assert_eq!(value["tsUseGst"], false);
        assert_eq!(value["defaultPlayer"], "vlc");
        assert_eq!(value.as_object().unwrap().len(), 11);
    }

    #[test]
    fn invalid_fullscreen_mode_cannot_enter_profile_config() {
        for invalid in [Value::Null, json!("dynamic"), json!(true), json!(0)] {
            let mut settings = default_app_settings();
            settings["fullscreenMode"] = invalid;
            assert!(validate_app_settings(&mut settings, true).is_err());
        }
        for valid in ["last", "always", "never"] {
            let mut settings = default_app_settings();
            settings["fullscreenMode"] = json!(valid);
            assert!(validate_app_settings(&mut settings, true).is_ok());
        }
    }

    #[test]
    fn normalizes_only_http_urls() {
        assert_eq!(
            normalize_http_url("  HTTP://127.0.0.1:1/path  ").unwrap(),
            "http://127.0.0.1:1/path"
        );
        assert_eq!(
            normalize_http_url("https://example.org").unwrap(),
            "https://example.org/"
        );
        for invalid in [
            "file:///C:/index.html",
            "javascript:alert(1)",
            "lampa.mx",
            "http://",
            "https://",
            "",
        ] {
            assert!(normalize_http_url(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn portable_directory_has_priority_and_requires_windows() {
        let root = tempdir().unwrap();
        let runtime = root.path().join("runtime");
        fs::create_dir_all(&runtime).unwrap();
        fs::write(runtime.join("portable.flag"), b"").unwrap();
        let explicit = root.path().join("explicit");

        let resolved = resolve_portable_root_for(
            "windows",
            Some(explicit.to_str().unwrap()),
            Some(runtime.join("Lampa.exe").to_str().unwrap()),
            &runtime.join("Lampa.exe"),
        );
        assert_eq!(resolved, Some(explicit));

        let resolved = resolve_portable_root_for(
            "windows",
            None,
            Some(runtime.join("Lampa.exe").to_str().unwrap()),
            &runtime.join("elsewhere").join("Lampa.exe"),
        );
        assert_eq!(resolved, Some(runtime.clone()));
        assert_eq!(
            resolve_portable_root_for("windows", None, None, &runtime.join("Lampa.exe")),
            Some(runtime.clone())
        );

        let resolved = resolve_portable_root_for(
            "android",
            Some("C:\\portable"),
            None,
            &runtime.join("Lampa.exe"),
        );
        assert_eq!(resolved, None);
    }

    fn resolve_portable_root_for(
        platform: &str,
        directory: Option<&str>,
        file: Option<&str>,
        executable: &Path,
    ) -> Option<PathBuf> {
        if platform != "windows" {
            return None;
        }
        if let Some(directory) = directory.filter(|value| !value.trim().is_empty()) {
            return resolve_path(Path::new(directory.trim())).ok();
        }
        if let Some(file) = file.filter(|value| !value.trim().is_empty()) {
            return resolve_path(Path::new(file.trim()))
                .ok()
                .and_then(|path| path.parent().map(Path::to_path_buf));
        }
        let parent = executable.parent()?;
        parent
            .join("portable.flag")
            .is_file()
            .then(|| parent.to_path_buf())
    }

    #[test]
    fn dev_profiles_do_not_mix_with_release_profiles() {
        let base = PathBuf::from("C:/Users/example/AppData/Roaming/com.lampa.desktop");
        assert_eq!(
            profile_data_dir_for("windows", base.clone(), None, false),
            base.clone()
        );
        assert_eq!(
            profile_data_dir_for("windows", base.clone(), None, true),
            PathBuf::from("C:/Users/example/AppData/Roaming/Lampa-Dev")
        );
        let portable = PathBuf::from("D:/Lampa");
        assert_eq!(
            profile_data_dir_for("windows", base.clone(), Some(portable.clone()), false),
            portable.join("LampaData")
        );
        assert_eq!(
            profile_data_dir_for("windows", base.clone(), Some(portable.clone()), true),
            portable.join("Lampa-Dev")
        );

        let android = PathBuf::from("/data/user/0/com.lampa.desktop/files");
        assert_eq!(
            profile_data_dir_for(
                "android",
                android.clone(),
                Some(PathBuf::from("C:/portable")),
                false
            ),
            android
        );
        assert_eq!(
            profile_data_dir_for("android", android.clone(), None, true),
            android.join("Dev")
        );
    }

    #[test]
    fn migration_is_idempotent_and_keeps_source() {
        let temporary = tempdir().unwrap();
        let source = temporary.path().join("electron/config.json");
        let target = temporary.path().join("rust/config.json");
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        let source_bytes = br#"{"lampaUrl":"https://example.org","custom":42}"#;
        fs::write(&source, source_bytes).unwrap();

        let (mut settings, migrated, used_source) =
            initialize_config(&target, Some(&source)).unwrap();
        assert!(migrated);
        assert_eq!(used_source, Some(source.clone()));
        assert_eq!(settings["custom"], 42);
        assert_eq!(settings["defaultPlayer"], "vlc");
        assert_eq!(settings["lampaUrl"], "https://example.org/");
        assert_eq!(fs::read(&source).unwrap(), source_bytes);

        settings
            .as_object_mut()
            .unwrap()
            .insert("custom".into(), json!(84));
        atomic_write_json(&target, &settings).unwrap();
        let (again, migrated, _) = initialize_config(&target, Some(&source)).unwrap();
        assert!(!migrated);
        assert_eq!(again["custom"], 84);
        assert_eq!(again["tsPort"], 8090);

        settings.as_object_mut().unwrap().remove("tsPort");
        atomic_write_json(&target, &settings).unwrap();
        let (third, migrated, _) = initialize_config(&target, Some(&source)).unwrap();
        assert!(!migrated);
        assert!(third.get("tsPort").is_none());
    }

    #[test]
    fn migration_preserves_partial_config_and_profile_keys() {
        let temporary = tempfile::tempdir_in(env::current_dir().unwrap()).unwrap();
        let source = temporary.path().join("electron/config.json");
        let target = temporary.path().join("rust/config.json");
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        let original = json!({"defaultPlayer": "mpv", "profiles": {"a": {"history": [1]}, "b": {"history": [2]}}, "custom": null});
        let bytes = serde_json::to_vec(&original).unwrap();
        fs::write(&source, &bytes).unwrap();
        let (settings, migrated, _) = initialize_config(&target, Some(&source)).unwrap();
        assert!(migrated);
        assert_eq!(settings["lampaUrl"], DEFAULT_LAMPA_URL);
        for (key, value) in original.as_object().unwrap() {
            assert_eq!(settings.get(key), Some(value));
        }
        assert_eq!(fs::read(&source).unwrap(), bytes);
        let existing = json!({"profiles": {"local": {"history": [3]}}});
        let other_target = temporary.path().join("existing/config.json");
        atomic_write_json(&other_target, &existing).unwrap();
        let (settings, migrated, _) = initialize_config(&other_target, Some(&source)).unwrap();
        assert!(!migrated);
        assert_eq!(settings["profiles"], existing["profiles"]);
        assert_eq!(settings["lampaUrl"], DEFAULT_LAMPA_URL);
        let invalid = temporary.path().join("invalid.json");
        fs::write(&invalid, br#"{"lampaUrl":null}"#).unwrap();
        let rejected = temporary.path().join("rejected/config.json");
        assert!(initialize_config(&rejected, Some(&invalid)).is_err());
        assert!(!rejected.exists());
        assert!(!marker_path(&rejected).exists());
    }

    #[test]
    fn invalid_electron_source_is_not_overwritten_or_partially_migrated() {
        let temporary = tempdir().unwrap();
        let source = temporary.path().join("electron/config.json");
        let target = temporary.path().join("rust/config.json");
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::write(&source, b"{broken").unwrap();
        assert!(initialize_config(&target, Some(&source)).is_err());
        assert!(!target.exists());
        assert_eq!(fs::read(&source).unwrap(), b"{broken");
    }

    #[test]
    fn atomic_write_replaces_file_and_cleans_temp_files() {
        let temporary = tempdir().unwrap();
        let target = temporary.path().join("config.json");
        atomic_write_json(&target, &json!({"lampaUrl": "http://lampa.mx", "n": 1})).unwrap();
        atomic_write_json(&target, &json!({"lampaUrl": "https://example.org", "n": 2})).unwrap();
        assert_eq!(read_config(&target).unwrap()["n"], 2);
        assert!(fs::read_to_string(&target).unwrap().ends_with('\n'));
        let files: Vec<_> = fs::read_dir(temporary.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(files, vec![std::ffi::OsString::from("config.json")]);
    }

    #[test]
    fn failed_atomic_write_does_not_leave_partial_files() {
        let temporary = tempdir().unwrap();
        let target = temporary.path().join("config.json");
        fs::create_dir(&target).unwrap();
        assert!(atomic_write_json(&target, &json!({"n": 1})).is_err());
        let files: Vec<_> = fs::read_dir(temporary.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(files, vec![std::ffi::OsString::from("config.json")]);
        assert!(target.is_dir());
    }

    #[test]
    fn missing_imported_lampa_url_preserves_current_url() {
        let current = json!({"lampaUrl": "https://current.example", "fullscreenMode": "always"});
        let mut merged = current.as_object().unwrap().clone();
        for (key, value) in json!({"defaultPlayer": "vlc"}).as_object().unwrap() {
            merged.insert(key.clone(), value.clone());
        }
        let mut value = Value::Object(merged);
        validate_app_settings(&mut value, true).unwrap();
        assert_eq!(value["lampaUrl"], "https://current.example/");
    }
}
