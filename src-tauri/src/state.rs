use crate::error::AppError;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tauri::{Manager, WebviewWindow};
use url::Url;

pub const DEFAULT_LAMPA_URL: &str = "http://lampa.mx/";
pub const LAMPA_URL_KEY: &str = "lampaUrl";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedState {
    #[serde(rename = "lampaUrl")]
    lampa_url: String,
    #[serde(rename = "fullscreenMode")]
    fullscreen_mode: String,
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
}

impl Default for PersistedState {
    fn default() -> Self {
        Self {
            lampa_url: DEFAULT_LAMPA_URL.to_owned(),
            fullscreen_mode: "last".to_owned(),
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Clone)]
pub struct AppState {
    path: PathBuf,
    data: Arc<Mutex<PersistedState>>,
    navigation_lock: Arc<tokio::sync::Mutex<()>>,
}

impl AppState {
    pub fn load(path: PathBuf) -> Result<Self, AppError> {
        let data = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice::<PersistedState>(&bytes).map_err(|error| {
                AppError::new(format!("Не удалось прочитать config.json: {error}"))
            })?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => PersistedState::default(),
            Err(error) => {
                return Err(AppError::new(format!(
                    "Не удалось открыть config.json: {error}"
                )))
            }
        };

        normalize_http_url(&data.lampa_url)?;
        if !matches!(data.fullscreen_mode.as_str(), "always" | "never" | "last") {
            return Err(AppError::new("Некорректный fullscreenMode в config.json"));
        }

        Ok(Self {
            path,
            data: Arc::new(Mutex::new(data)),
            navigation_lock: Arc::new(tokio::sync::Mutex::new(())),
        })
    }

    pub fn lampa_url(&self) -> String {
        self.data.lock().lampa_url.clone()
    }

    pub(crate) fn navigation_lock(&self) -> &tokio::sync::Mutex<()> {
        &self.navigation_lock
    }

    pub(crate) fn update_lampa_url_memory(&self, value: &str) -> Result<(), AppError> {
        self.data.lock().lampa_url = normalize_http_url(value)?;
        Ok(())
    }

    /// Refresh the origin guard from the authoritative store without writing
    /// an older in-memory copy over other profile and history keys.
    pub(crate) fn sync_from_snapshot(&self, snapshot: &serde_json::Value) -> Result<(), AppError> {
        let mut fresh: PersistedState = serde_json::from_value(snapshot.clone())
            .map_err(|error| AppError::new(format!("Некорректный снимок настроек: {error}")))?;
        fresh.lampa_url = normalize_http_url(&fresh.lampa_url)?;
        if !matches!(fresh.fullscreen_mode.as_str(), "always" | "never" | "last") {
            return Err(AppError::invalid_argument(
                "Некорректный fullscreenMode в снимке настроек",
            ));
        }
        *self.data.lock() = fresh;
        Ok(())
    }

    pub fn fullscreen_mode(&self) -> String {
        self.data.lock().fullscreen_mode.clone()
    }

    pub fn set_fullscreen_mode(&self, mode: &str) -> Result<(), AppError> {
        if !matches!(mode, "always" | "never" | "last") {
            return Err(AppError::invalid_argument(
                "fullscreenMode должен быть always, never или last",
            ));
        }
        self.data.lock().fullscreen_mode = mode.to_owned();
        self.persist()
    }

    pub fn set_lampa_url(&self, value: &str) -> Result<(), AppError> {
        let normalized = normalize_http_url(value)?;
        self.data.lock().lampa_url = normalized;
        self.persist()
    }

    pub fn require_trusted(&self, window: &WebviewWindow) -> Result<(), AppError> {
        let current = window.url().map_err(|error| {
            AppError::new(format!("Не удалось получить адрес текущего окна: {error}"))
        })?;
        if is_local_app_url(&current) {
            return Ok(());
        }

        let lampa = parse_url(&self.lampa_url())?;
        if same_origin(&current, &lampa) {
            Ok(())
        } else {
            Err(AppError::new("Команда разрешена только странице Lampa"))
        }
    }

    pub fn require_local_app(&self, window: &WebviewWindow) -> Result<(), AppError> {
        let current = window.url().map_err(|error| {
            AppError::new(format!("Не удалось получить адрес текущего окна: {error}"))
        })?;
        if is_local_app_url(&current) {
            Ok(())
        } else {
            Err(AppError::new(
                "Команда разрешена только локальной странице приложения",
            ))
        }
    }

    pub fn get(&self, key: &str) -> Option<serde_json::Value> {
        let data = self.data.lock();
        match key {
            LAMPA_URL_KEY => Some(serde_json::Value::String(data.lampa_url.clone())),
            "fullscreenMode" => Some(serde_json::Value::String(data.fullscreen_mode.clone())),
            _ => data.extra.get(key).cloned(),
        }
    }

    pub fn set(&self, key: &str, value: serde_json::Value) -> Result<(), AppError> {
        match key {
            LAMPA_URL_KEY => {
                let url = value
                    .as_str()
                    .ok_or_else(|| AppError::invalid_argument("lampaUrl должен быть строкой"))?;
                self.set_lampa_url(url)
            }
            "fullscreenMode" => {
                let mode = value.as_str().ok_or_else(|| {
                    AppError::invalid_argument("fullscreenMode должен быть строкой")
                })?;
                self.set_fullscreen_mode(mode)
            }
            _ => {
                self.data.lock().extra.insert(key.to_owned(), value);
                self.persist()
            }
        }
    }

    pub fn has(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    pub fn delete(&self, key: &str) -> Result<bool, AppError> {
        if key == LAMPA_URL_KEY {
            return Err(AppError::invalid_argument("lampaUrl нельзя удалить"));
        }
        if key == "fullscreenMode" {
            return Err(AppError::invalid_argument("fullscreenMode нельзя удалить"));
        }
        let deleted = self.data.lock().extra.remove(key).is_some();
        if deleted {
            self.persist()?;
        }
        Ok(deleted)
    }

    pub fn snapshot(&self) -> serde_json::Value {
        let data = self.data.lock();
        let mut result: serde_json::Map<String, serde_json::Value> =
            data.extra.clone().into_iter().collect();
        result.insert(
            LAMPA_URL_KEY.to_owned(),
            serde_json::Value::String(data.lampa_url.clone()),
        );
        result.insert(
            "fullscreenMode".to_owned(),
            serde_json::Value::String(data.fullscreen_mode.clone()),
        );
        serde_json::Value::Object(result)
    }

    fn persist(&self) -> Result<(), AppError> {
        let data = self.data.lock();
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| {
                AppError::new(format!("Не удалось создать каталог настроек: {error}"))
            })?;
        }

        let bytes = serde_json::to_vec_pretty(&*data).map_err(|error| {
            AppError::new(format!("Не удалось сериализовать настройки: {error}"))
        })?;
        let mut temporary =
            tempfile::NamedTempFile::new_in(self.path.parent().unwrap_or_else(|| Path::new(".")))
                .map_err(|error| {
                AppError::new(format!("Не удалось создать временный файл: {error}"))
            })?;
        std::io::Write::write_all(&mut temporary, &bytes)
            .map_err(|error| AppError::new(format!("Не удалось записать настройки: {error}")))?;
        temporary
            .persist(&self.path)
            .map_err(|error| AppError::new(format!("Не удалось сохранить настройки: {error}")))?;
        Ok(())
    }
}

pub fn parse_url(value: &str) -> Result<Url, AppError> {
    Url::parse(value).map_err(|error| AppError::invalid_argument(format!("Неверный URL: {error}")))
}

pub fn normalize_http_url(value: &str) -> Result<String, AppError> {
    let value = value.trim();
    if value.is_empty() {
        return Err(AppError::invalid_argument("Укажите адрес сайта"));
    }
    let url = parse_url(value)?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(AppError::invalid_argument(
            "Нужен полный HTTP(S)-адрес без логина и пароля",
        ));
    }
    Ok(url.into())
}

pub fn same_origin(left: &Url, right: &Url) -> bool {
    left.scheme() == right.scheme()
        && left.host_str() == right.host_str()
        && left.port_or_known_default() == right.port_or_known_default()
}

pub fn is_local_app_url(url: &Url) -> bool {
    let scheme = url.scheme();
    let local_scheme = scheme == "tauri"
        || (scheme == "https" && url.port_or_known_default() == Some(443))
        || (scheme == "http" && url.port_or_known_default() == Some(80));
    let local_host = url.host_str() == Some("tauri.localhost")
        || (scheme == "tauri" && url.host_str() == Some("localhost"));
    if !local_scheme || !local_host || !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    matches!(
        url.path(),
        "" | "/" | "/index.html" | "/recovery.html" | "/app.html"
    )
}

pub fn is_configured_url(value: &str, configured: &str) -> Result<bool, AppError> {
    let value = parse_url(value)?;
    let configured = parse_url(configured)?;
    if same_origin(&value, &configured) {
        Ok(true)
    } else {
        Err(AppError::invalid_argument(
            "Внутренняя навигация разрешена только на настроенный адрес Lampa",
        ))
    }
}

pub fn load_state<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> Result<AppState, AppError> {
    let path = app
        .path()
        .app_config_dir()
        .map_err(|error| AppError::new(format!("Не удалось получить каталог настроек: {error}")))?
        .join("config.json");
    AppState::load(path)
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sync_uses_authoritative_snapshot_without_overwriting_disk() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.json");
        std::fs::write(
            &path,
            json!({
                "lampaUrl": "http://lampa.mx/", "fullscreenMode": "last",
                "profile": {"history": ["old"]}
            })
            .to_string(),
        )
        .unwrap();
        let state = AppState::load(path.clone()).unwrap();
        let next = json!({
            "lampaUrl": "https://example.test/catalog",
            "fullscreenMode": "never",
            "profile": {"history": ["old", "new"], "secret": "keep"},
            "unrelated": [1, 2, 3]
        });
        let bytes = serde_json::to_vec(&next).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        state.sync_from_snapshot(&next).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(state.lampa_url(), "https://example.test/catalog");
        assert_eq!(state.fullscreen_mode(), "never");
        assert_eq!(state.get("profile").unwrap(), next["profile"]);
        assert_eq!(state.get("unrelated").unwrap(), next["unrelated"]);
    }

    #[test]
    fn invalid_snapshot_leaves_current_guard_unchanged() {
        let temp = tempfile::tempdir().unwrap();
        let state = AppState::load(temp.path().join("config.json")).unwrap();
        let before = state.snapshot();
        assert!(state
            .sync_from_snapshot(&json!({
                "lampaUrl": "file:///etc/passwd", "fullscreenMode": "last"
            }))
            .is_err());
        assert_eq!(state.snapshot(), before);
    }
}
