use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use tauri::AppHandle;
use url::Url;

pub const DEFAULT_PORT: u16 = 8090;
pub const REMOTE_URL_KEY: &str = "tsRemoteUrl";

pub fn write_setting(app: &AppHandle, key: &str, value: Value) -> Result<(), String> {
    crate::store::set_app_settings(app, key, value).map(|_| ())
}

pub fn delete_setting(app: &AppHandle, key: &str) -> Result<(), String> {
    crate::store::store_delete(app.clone(), key.to_owned()).map(|_| ())
}

fn delete_installation_metadata(app: &AppHandle) -> Result<(), String> {
    let mut errors = Vec::new();
    for key in ["tsVersion", "tsPath", "tsGstEnabled"] {
        if let Err(error) = delete_setting(app, key) {
            errors.push(error);
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// Publish the version last. If any store write fails, clear all installation
/// metadata so a newly replaced executable is never used under stale metadata.
pub fn write_installation_settings(
    app: &AppHandle,
    path: &Path,
    version: &str,
    use_gst: bool,
) -> Result<(), String> {
    let result = (|| {
        delete_setting(app, "tsVersion")?;
        write_setting(app, "tsPath", Value::String(path_string(path)))?;
        write_setting(app, "tsGstEnabled", Value::Bool(use_gst))?;
        write_setting(app, "tsVersion", Value::String(version.to_owned()))
    })();
    if let Err(error) = result {
        let cleanup = delete_installation_metadata(app);
        return Err(match cleanup {
            Ok(()) => error,
            Err(cleanup) => format!("{error}; {cleanup}"),
        });
    }
    Ok(())
}

/// Attempt every key even after a failure, making retries and partial cleanup
/// deterministic. `Some(value)` preserves the user's GST preference with data.
pub fn reset_installation_settings(
    app: &AppHandle,
    preserve_use_gst: Option<bool>,
) -> Result<(), String> {
    let mut errors = Vec::new();
    if let Err(error) = delete_installation_metadata(app) {
        errors.push(error);
    }
    if let Some(use_gst) = preserve_use_gst {
        for (key, value) in [
            ("tsUseGst", Value::Bool(use_gst)),
            ("tsGstEnabled", Value::Bool(use_gst)),
        ] {
            if let Err(error) = write_setting(app, key, value) {
                errors.push(error);
            }
        }
    } else if let Err(error) = delete_setting(app, "tsUseGst") {
        errors.push(error);
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

#[derive(Clone, Debug)]
pub struct Directories {
    pub root: PathBuf,
    pub executable: PathBuf,
    pub data: PathBuf,
}

impl Directories {
    pub fn from_app_data(app_data: PathBuf) -> Self {
        let root = app_data.join("torrserver");
        Self {
            executable: root.join(if cfg!(windows) {
                "torrserver.exe"
            } else {
                "torrserver"
            }),
            data: root.join("data"),
            root,
        }
    }

    pub fn load(app: &AppHandle) -> Result<Self, String> {
        crate::store::app_data_dir(app)
            .map(Self::from_app_data)
            .map_err(|_| "Не удалось определить каталог данных Lampa".to_string())
    }

    pub fn ensure(&self) -> Result<(), String> {
        std::fs::create_dir_all(&self.root)
            .map_err(|_| "Не удалось создать каталог TorrServer".to_string())?;
        if !self.root_is_safe()? {
            return Err("Не удалось создать безопасный каталог TorrServer".to_string());
        }
        match std::fs::symlink_metadata(&self.data) {
            Ok(metadata) if metadata.file_type().is_dir() => {}
            Ok(_) => return Err("Небезопасный каталог данных TorrServer".to_string()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir_all(&self.data)
                    .map_err(|_| "Не удалось создать каталог данных TorrServer".to_string())?;
            }
            Err(_) => return Err("Не удалось проверить каталог данных TorrServer".to_string()),
        }
        if !self.root_is_safe()?
            || !self.data_dir_is_safe()?
            || std::fs::symlink_metadata(&self.data)
                .map(|metadata| metadata.file_type().is_symlink())
                .unwrap_or(true)
        {
            return Err("Небезопасный каталог данных TorrServer".to_string());
        }
        Ok(())
    }

    /// The store-provided root itself must be a real directory. In particular,
    /// uninstall must never follow a symlink or junction to an external tree.
    pub fn root_is_safe(&self) -> Result<bool, String> {
        let metadata = match std::fs::symlink_metadata(&self.root) {
            Ok(value) => value,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(_) => return Err("Не удалось проверить каталог TorrServer".to_string()),
        };
        if !metadata.file_type().is_dir() || metadata.file_type().is_symlink() {
            return Err("Небезопасный каталог TorrServer".to_string());
        }
        let root = std::fs::canonicalize(&self.root)
            .map_err(|_| "Не удалось проверить каталог TorrServer".to_string())?;
        let parent = self
            .root
            .parent()
            .ok_or_else(|| "Небезопасный каталог TorrServer".to_string())?;
        let parent = std::fs::canonicalize(parent)
            .map_err(|_| "Не удалось проверить родительский каталог TorrServer".to_string())?;
        if root.parent() == Some(parent.as_path())
            && root.file_name().and_then(|name| name.to_str()) == Some("torrserver")
        {
            Ok(true)
        } else {
            Err("Небезопасный каталог TorrServer".to_string())
        }
    }

    /// Never trust tsPath: only the canonical file directly inside the current
    /// store-provided directory may be executed or removed.
    pub fn executable_exists_safely(&self) -> Result<bool, String> {
        if !self.root_is_safe()? {
            return Ok(false);
        }
        let metadata = match std::fs::symlink_metadata(&self.executable) {
            Ok(value) => value,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(_) => return Err("Не удалось проверить исполняемый файл TorrServer".to_string()),
        };
        if !metadata.file_type().is_file() {
            return Ok(false);
        }
        let executable = std::fs::canonicalize(&self.executable)
            .map_err(|_| "Не удалось проверить путь TorrServer".to_string())?;
        let root = std::fs::canonicalize(&self.root)
            .map_err(|_| "Не удалось проверить каталог TorrServer".to_string())?;
        let expected_name = self
            .executable
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| "Небезопасный путь TorrServer".to_string())?;
        Ok(executable.parent() == Some(root.as_path())
            && executable.file_name().and_then(|name| name.to_str()) == Some(expected_name))
    }

    /// A data symlink is safe only for unlink-during-uninstall. `ensure`
    /// rejects it before any process is started or installation is attempted.
    pub fn data_dir_is_safe(&self) -> Result<bool, String> {
        if !self.root_is_safe()? {
            return Ok(false);
        }
        let metadata = match std::fs::symlink_metadata(&self.data) {
            Ok(value) => value,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(_) => return Err("Не удалось проверить каталог данных TorrServer".to_string()),
        };
        if metadata.file_type().is_symlink() {
            return Ok(true);
        }
        if !metadata.file_type().is_dir() {
            return Err("Небезопасный каталог данных TorrServer".to_string());
        }
        let data = std::fs::canonicalize(&self.data)
            .map_err(|_| "Не удалось проверить каталог данных TorrServer".to_string())?;
        let root = std::fs::canonicalize(&self.root)
            .map_err(|_| "Не удалось проверить каталог TorrServer".to_string())?;
        if data.parent() == Some(root.as_path())
            && data.file_name().and_then(|name| name.to_str()) == Some("data")
        {
            Ok(true)
        } else {
            Err("Небезопасный каталог данных TorrServer".to_string())
        }
    }
}

#[derive(Clone, Debug)]
pub struct Settings {
    pub port: u16,
    pub use_gst: bool,
    pub version: Option<String>,
    pub installed_gst: Option<bool>,
    pub remote_url: Option<Url>,
    pub remote_configured: bool,
    pub remote_error: Option<&'static str>,
}

impl Settings {
    pub fn load(app: &AppHandle) -> Result<Self, String> {
        let snapshot = crate::store::app_settings_snapshot(app)?;
        Self::from_snapshot(&snapshot)
    }

    /// Removal does not execute anything, so a corrupt port must not prevent
    /// cleaning files and metadata. Remote URL validation remains fail-closed.
    pub fn load_for_removal(app: &AppHandle) -> Result<Self, String> {
        let snapshot = crate::store::app_settings_snapshot(app)?;
        Self::from_snapshot_for_removal(snapshot)
    }

    fn from_snapshot_for_removal(mut snapshot: Value) -> Result<Self, String> {
        if let Some(settings) = snapshot.as_object_mut() {
            settings.insert("tsPort".to_string(), json!(DEFAULT_PORT));
        }
        Self::from_snapshot(&snapshot)
    }

    fn from_snapshot(snapshot: &Value) -> Result<Self, String> {
        let port = snapshot.get("tsPort").cloned().unwrap_or(Value::Null);
        let use_gst = snapshot.get("tsUseGst").cloned().unwrap_or(Value::Null);
        let version = snapshot.get("tsVersion").cloned().unwrap_or(Value::Null);
        let installed_gst = snapshot.get("tsGstEnabled").cloned().unwrap_or(Value::Null);
        let remote_url = snapshot.get(REMOTE_URL_KEY).cloned().unwrap_or(Value::Null);

        let port = parse_port_value(&port, DEFAULT_PORT)?;
        let use_gst = use_gst.as_bool().unwrap_or(false);
        let version = version
            .as_str()
            .and_then(stored_version)
            .map(ToOwned::to_owned);
        let installed_gst = installed_gst.as_bool();
        let remote_configured = !matches!(remote_url, Value::Null)
            && !matches!(&remote_url, Value::String(value) if value.is_empty());
        let (remote_url, remote_error) = match remote_url {
            Value::Null => (None, None),
            Value::String(value) if value.is_empty() => (None, None),
            Value::String(value) => match normalize_remote_url(&value) {
                Ok(url) => (Some(url), None),
                Err(_) => (None, Some("Некорректный удалённый URL TorrServer")),
            },
            _ => (None, Some("Некорректный удалённый URL TorrServer")),
        };

        Ok(Self {
            port,
            use_gst,
            version,
            installed_gst,
            remote_url,
            remote_configured,
            remote_error,
        })
    }

    pub fn gst_mismatch(&self, installed: bool) -> bool {
        installed
            && self
                .installed_gst
                .is_some_and(|installed| installed != self.use_gst)
    }
}

fn stored_version(value: &str) -> Option<&str> {
    let value = value.trim();
    if value.is_empty()
        || value.len() > 128
        || !value
            .chars()
            .next()
            .is_some_and(|first| first.is_ascii_alphanumeric())
        || !value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | '+'))
    {
        return None;
    }
    Some(value)
}

pub fn parse_port_value(value: &Value, default: u16) -> Result<u16, String> {
    match value {
        Value::Null => Ok(default),
        Value::Number(number) => number
            .as_u64()
            .and_then(|port| u16::try_from(port).ok())
            .filter(|port| *port != 0)
            .ok_or_else(|| "Некорректный порт TorrServer".to_string()),
        Value::String(value) => parse_port_str(value),
        _ => Err("Некорректный порт TorrServer".to_string()),
    }
}

pub fn parse_port_str(value: &str) -> Result<u16, String> {
    let value = value.trim();
    if value.is_empty()
        || !value.bytes().all(|byte| byte.is_ascii_digit())
        || value
            .parse::<u16>()
            .ok()
            .filter(|port| *port != 0)
            .is_none()
    {
        return Err("Некорректный порт TorrServer".to_string());
    }
    Ok(value.parse().expect("port was validated"))
}

pub fn normalize_remote_url(value: &str) -> Result<Url, String> {
    let value = value.trim();
    if value.is_empty()
        || value.len() > 2048
        || value.chars().any(char::is_control)
        || value.chars().any(char::is_whitespace)
    {
        return Err("invalid remote URL".to_string());
    }
    let mut url = Url::parse(value).map_err(|_| "invalid remote URL")?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || !url.password().is_none()
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.port_or_known_default().is_some_and(|port| port != 0)
    {
        return Err("invalid remote URL".to_string());
    }
    if !url.path().ends_with('/') {
        url.set_path(&format!("{}/", url.path()));
    }
    Ok(url)
}

pub fn local_base_url(port: u16) -> Result<Url, String> {
    if port == 0 {
        return Err("invalid local URL".to_string());
    }
    Url::parse(&format!("http://127.0.0.1:{port}/")).map_err(|_| "invalid local URL".to_string())
}

pub fn endpoint(base: &Url, path: &str) -> Result<Url, String> {
    if path.is_empty()
        || path.starts_with('/')
        || path.starts_with('\\')
        || path.contains(['\\', '?', '#'])
        || path.split('/').any(|part| part == "..")
    {
        return Err("invalid TorrServer endpoint".to_string());
    }
    let endpoint = base
        .join(path)
        .map_err(|_| "invalid TorrServer endpoint".to_string())?;
    if endpoint.origin() != base.origin() || !endpoint.path().starts_with(base.path()) {
        return Err("invalid TorrServer endpoint".to_string());
    }
    Ok(endpoint)
}

#[derive(Debug)]
pub struct StartArguments {
    pub port: u16,
    pub extra: Vec<String>,
}

/// The renderer may choose a port and a few non-destructive flags. Paths,
/// bind addresses, authentication, TLS and arbitrary flags are deliberately not
/// accepted. Command::arg is used later, never a shell command string.
pub fn parse_start_arguments(
    args: &[String],
    configured_port: u16,
) -> Result<StartArguments, String> {
    let mut result = StartArguments {
        port: configured_port,
        extra: Vec::new(),
    };
    let mut port_seen = false;
    let mut index = 0;
    while index < args.len() {
        let argument = args[index].as_str();
        if matches!(argument, "--port" | "-p") {
            if port_seen {
                return Err("Порт TorrServer указан несколько раз".to_string());
            }
            let value = args
                .get(index + 1)
                .ok_or_else(|| "Не указано значение порта TorrServer".to_string())?;
            result.port = parse_port_str(value)?;
            port_seen = true;
            index += 2;
            continue;
        }
        if matches!(argument, "--rdb" | "--searchwa" | "--webdav") {
            result.extra.push(argument.to_string());
            index += 1;
            continue;
        }
        return Err("Недопустимый аргумент запуска TorrServer".to_string());
    }
    Ok(result)
}

#[derive(Debug)]
pub struct StatusView {
    pub installed: bool,
    pub running: bool,
    pub pid: Option<u32>,
    pub version: Option<String>,
    pub path: Option<String>,
    pub host: String,
    pub port: u16,
    pub use_gst: bool,
    pub gst_supported: Option<bool>,
    pub server_version: Option<String>,
    pub gst_mismatch: bool,
    pub data_dir: Option<String>,
    pub executable_dir: Option<String>,
    pub status: String,
    pub remote: bool,
    pub remote_configured: bool,
    pub local_supported: bool,
    pub error: Option<String>,
}

impl StatusView {
    pub fn into_json(self) -> Value {
        json!({
            "status": self.status,
            "running": self.running,
            "pid": self.pid,
            "version": self.version,
            "path": self.path,
            "host": self.host,
            "port": self.port,
            "dataDir": self.data_dir,
            "executableDir": self.executable_dir,
            "installed": self.installed,
            "useGst": self.use_gst,
            "gstSupported": self.gst_supported,
            "serverVersion": self.server_version,
            "gstMismatch": self.gst_mismatch,
            "remote": self.remote,
            "remoteConfigured": self.remote_configured,
            "localSupported": self.local_supported,
            "error": self.error,
        })
    }
}

pub fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

pub fn parse_keep_data(options: &Option<Value>) -> Result<bool, String> {
    match options.as_ref() {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(Value::Object(value)) => match value.get("keepData") {
            None | Some(Value::Null) => Ok(false),
            Some(Value::Bool(value)) => Ok(*value),
            Some(_) => Err("Некорректный параметр keepData TorrServer".to_string()),
        },
        Some(_) => Err("Некорректные параметры удаления TorrServer".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ports_accept_numbers_and_digits_only_strings() {
        assert_eq!(parse_port_value(&json!(8090), DEFAULT_PORT).unwrap(), 8090);
        assert_eq!(parse_port_str(" 65535 ").unwrap(), 65535);
        for invalid in ["0", "65536", "-1", "8090; calc", "", "8.5"] {
            assert!(parse_port_str(invalid).is_err(), "accepted {invalid}");
        }
        for invalid in [json!(true), json!(0), json!(65536), json!(8090.5)] {
            assert!(parse_port_value(&invalid, DEFAULT_PORT).is_err());
        }
    }

    #[test]
    fn remote_urls_require_http_and_no_credentials_or_query() {
        let url = normalize_remote_url("http://192.168.1.2:8090/base").unwrap();
        assert_eq!(url.as_str(), "http://192.168.1.2:8090/base/");
        assert_eq!(url.port_or_known_default(), Some(8090));
        assert_eq!(endpoint(&url, "echo").unwrap().path(), "/base/echo");
        assert_eq!(
            normalize_remote_url("https://torr.example/")
                .unwrap()
                .port_or_known_default(),
            Some(443)
        );
        for invalid in [
            "file:///tmp/torrserver",
            "ftp://example.com",
            "http://user:secret@example.com",
            "http://example.com?token=secret",
            "http://example.com/#secret",
            "http://example.com:0/",
            "http://example.com/\npath",
            "not a url",
        ] {
            assert!(normalize_remote_url(invalid).is_err(), "accepted {invalid}");
        }
        for endpoint in [
            "//evil.example/echo",
            "../echo",
            "/echo",
            "echo?x=1",
            "echo\\x",
        ] {
            assert!(endpoint_is_rejected(&url, endpoint));
        }
        assert!(local_base_url(0).is_err());
    }

    fn endpoint_is_rejected(base: &Url, path: &str) -> bool {
        endpoint(base, path).is_err()
    }

    #[test]
    fn settings_are_parsed_from_one_snapshot() {
        let settings = Settings::from_snapshot(&json!({
            "tsPort": "9100",
            "tsUseGst": true,
            "tsVersion": "MatriX.151",
            "tsGstEnabled": false,
            "tsRemoteUrl": "https://torr.example/base",
            "unrelated": { "preserved": true }
        }))
        .unwrap();
        assert_eq!(settings.port, 9100);
        assert!(settings.use_gst);
        assert_eq!(settings.version.as_deref(), Some("MatriX.151"));
        assert_eq!(settings.installed_gst, Some(false));
        assert!(settings.gst_mismatch(true));
        assert_eq!(
            settings.remote_url.as_ref().unwrap().as_str(),
            "https://torr.example/base/"
        );
        assert!(settings.remote_configured);
        assert_eq!(settings.remote_error, None);
    }

    #[test]
    fn start_arguments_reject_shells_and_path_overrides() {
        let parsed = parse_start_arguments(
            &["--port".into(), "9000".into(), "--rdb".into()],
            DEFAULT_PORT,
        )
        .unwrap();
        assert_eq!(parsed.port, 9000);
        assert_eq!(parsed.extra, ["--rdb"]);
        for invalid in [
            vec!["--path".into(), "../outside".into()],
            vec!["--port".into(), "8090; calc.exe".into()],
            vec!["--port".into(), "8090".into(), "-p".into(), "8091".into()],
            vec!["--tgtoken".into(), "secret".into()],
            vec!["--dontkill".into()],
        ] {
            assert!(parse_start_arguments(&invalid, DEFAULT_PORT).is_err());
        }
    }

    #[test]
    fn directories_never_use_saved_executable_paths() {
        let directories = Directories::from_app_data(PathBuf::from("profile"));
        let executable_name = if cfg!(windows) {
            "torrserver.exe"
        } else {
            "torrserver"
        };
        assert_eq!(
            directories.executable,
            PathBuf::from("profile/torrserver").join(executable_name)
        );
        assert_eq!(directories.data, PathBuf::from("profile/torrserver/data"));
    }

    #[test]
    fn status_keeps_electron_shape_and_explicit_remote_fields() {
        let status = StatusView {
            installed: false,
            running: true,
            pid: None,
            version: Some("Silo.3".into()),
            path: None,
            host: "torr.example".into(),
            port: 443,
            use_gst: false,
            gst_supported: None,
            server_version: Some("Silo.3".into()),
            gst_mismatch: false,
            data_dir: None,
            executable_dir: None,
            status: "running".into(),
            remote: true,
            remote_configured: true,
            local_supported: false,
            error: None,
        }
        .into_json();
        for key in [
            "installed",
            "running",
            "version",
            "host",
            "port",
            "useGst",
            "executableDir",
            "path",
            "pid",
            "dataDir",
            "gstSupported",
            "serverVersion",
            "gstMismatch",
        ] {
            assert!(status.get(key).is_some(), "missing {key}");
        }
        assert_eq!(status["remote"], true);
        assert_eq!(status["installed"], false);
        assert_eq!(status["host"], "torr.example");
    }

    #[test]
    fn keep_data_accepts_legacy_boolean_and_object_forms() {
        assert!(parse_keep_data(&Some(json!(true))).unwrap());
        assert!(parse_keep_data(&Some(json!({ "keepData": true }))).unwrap());
        assert!(!parse_keep_data(&Some(json!({ "keepData": false }))).unwrap());
        assert!(!parse_keep_data(&None).unwrap());
        assert!(!parse_keep_data(&Some(json!(null))).unwrap());
        assert!(parse_keep_data(&Some(json!({ "keepData": "true" }))).is_err());
        assert!(parse_keep_data(&Some(json!({ "keepData": 1 }))).is_err());
        assert!(parse_keep_data(&Some(json!("true"))).is_err());
    }

    #[test]
    fn existing_root_and_data_must_not_be_links() {
        let temp = tempfile::tempdir().unwrap();
        let directories = Directories::from_app_data(temp.path().to_path_buf());
        directories.ensure().unwrap();
        std::fs::write(&directories.executable, b"not executed").unwrap();
        assert!(directories.executable_exists_safely().unwrap());

        std::fs::remove_dir(&directories.data).unwrap();
        let outside = temp.path().join("outside-data");
        std::fs::create_dir(&outside).unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, &directories.data).unwrap();
            assert!(directories.ensure().is_err());
            std::fs::remove_file(&directories.data).unwrap();

            std::fs::remove_file(&directories.executable).unwrap();
            std::fs::remove_dir(&directories.root).unwrap();
            std::os::unix::fs::symlink(&outside, &directories.root).unwrap();
            assert!(directories.root_is_safe().is_err());
            assert!(directories.executable_exists_safely().is_err());
        }
    }

    #[test]
    fn removal_tolerates_a_corrupt_port_but_not_an_invalid_remote_url() {
        let settings = Settings::from_snapshot_for_removal(json!({
            "tsPort": "not-a-port",
            "tsUseGst": true,
            "tsRemoteUrl": "https://torr.example/base"
        }))
        .unwrap();
        assert_eq!(settings.port, DEFAULT_PORT);
        assert!(settings.use_gst);
        assert!(settings.remote_url.is_some());

        let invalid_remote = Settings::from_snapshot_for_removal(json!({
            "tsPort": 0,
            "tsRemoteUrl": "file:///tmp/torrserver"
        }))
        .unwrap();
        assert_eq!(invalid_remote.port, DEFAULT_PORT);
        assert!(invalid_remote.remote_url.is_none());
        assert!(invalid_remote.remote_configured);
        assert!(invalid_remote.remote_error.is_some());
    }

    #[test]
    fn stored_versions_cannot_contain_paths_or_commands() {
        assert_eq!(stored_version(" MatriX.151 "), Some("MatriX.151"));
        assert_eq!(stored_version("1.2.80_beta7.3"), Some("1.2.80_beta7.3"));
        for invalid in ["", "../TorrServer", "v1; calc", "v1/2", "v1\\2"] {
            assert!(stored_version(invalid).is_none());
        }
    }
}
