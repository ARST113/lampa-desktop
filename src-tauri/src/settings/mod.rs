//! LOCAL settings export/import and the shared backup format used by cloud sync.

use crate::store::{
    atomic_write_json, normalize_http_url, replace_app_settings, restore_app_settings_exact,
    snapshot_app_settings,
};
use chrono::Utc;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tauri::{AppHandle, WebviewWindow};
use tauri_plugin_dialog::{DialogExt, FilePath};
use tokio::sync::{mpsc, Mutex};
use url::Url;

const MAX_SETTINGS_BYTES: usize = 32 * 1024 * 1024;
const EVAL_TIMEOUT: Duration = Duration::from_secs(15);
const IMPORT_BACKUP_KEY: &str = "__lampaDesktopSettingsImportBackup";
pub(crate) static IMPORT_LOCK: Mutex<()> = Mutex::const_new(());

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SettingsBackup {
    app_version: String,
    date_created: String,
    app: Value,
    lampa: Value,
}

pub fn create_settings_backup(
    app: &AppHandle,
    app_settings: Value,
    lampa: Value,
) -> Result<Value, String> {
    create_backup_value(app.package_info().version.to_string(), app_settings, lampa)
}

fn create_backup_value(
    app_version: String,
    app_settings: Value,
    lampa: Value,
) -> Result<Value, String> {
    let backup = SettingsBackup {
        app_version,
        date_created: format!("{}Z", Utc::now().format("%Y-%m-%dT%H:%M:%S%.3f")),
        app: app_settings,
        lampa,
    };
    serde_json::to_value(backup).map_err(|_| "Не удалось сформировать настройки".to_string())
}

#[derive(Debug)]
struct ParsedBackup {
    app: Value,
    lampa: BTreeMap<String, String>,
}

fn validate_backup(backup: &Value) -> Result<ParsedBackup, String> {
    let object = backup
        .as_object()
        .ok_or_else(|| "Файл настроек должен содержать JSON-объект".to_string())?;
    let mut app = object
        .get("app")
        .cloned()
        .ok_or_else(|| "В файле настроек отсутствует поле app".to_string())?;
    if !app.is_object() {
        return Err("Поле app должно быть JSON-объектом".to_string());
    }
    if let Some(value) = app.get("lampaUrl") {
        let url = value
            .as_str()
            .ok_or_else(|| "Поле lampaUrl должно быть строкой".to_string())?;
        let normalized = normalize_http_url(url)?;
        app.as_object_mut()
            .expect("app is an object")
            .insert("lampaUrl".into(), Value::String(normalized));
    }

    let lampa_value = object
        .get("lampa")
        .cloned()
        .ok_or_else(|| "В файле настроек отсутствует поле lampa".to_string())?;
    let lampa_object = lampa_value
        .as_object()
        .ok_or_else(|| "Поле lampa должно быть JSON-объектом".to_string())?;
    let mut lampa = BTreeMap::new();
    for (key, value) in lampa_object {
        let string = match value {
            Value::String(value) => value.clone(),
            Value::Number(value) => value.to_string(),
            Value::Bool(value) => value.to_string(),
            Value::Null => "null".to_string(),
            _ => return Err("Значения localStorage должны быть строками или числами".to_string()),
        };
        let string = filter_lampa_plugin_url(key, string);
        lampa.insert(key.clone(), string);
    }

    Ok(ParsedBackup { app, lampa })
}

/// Remove the obsolete cloud plugin URL, as the Electron settings importer does.
fn filter_lampa_plugin_url(key: &str, value: String) -> String {
    if key != "plugins" {
        return value;
    }
    let Ok(Value::Array(mut plugins)) = serde_json::from_str::<Value>(&value) else {
        return value;
    };
    let old_count = plugins.len();
    plugins.retain(|plugin| {
        plugin
            .get("url")
            .and_then(Value::as_str)
            .map(|url| {
                let candidate = if url.starts_with("//") {
                    format!("https:{url}")
                } else {
                    url.to_string()
                };
                Url::parse(&candidate)
                    .map(|parsed| {
                        !(parsed.host_str() == Some("lampa.kolovatoff.ru")
                            && parsed.path() == "/ei.js")
                    })
                    .unwrap_or(true)
            })
            .unwrap_or(true)
    });
    if plugins.len() == old_count {
        value
    } else {
        serde_json::to_string(&plugins).unwrap_or(value)
    }
}

fn file_path_to_path(path: FilePath) -> Result<PathBuf, String> {
    match path {
        FilePath::Path(path) => Ok(path),
        FilePath::Url(url) if url.scheme() == "file" => url
            .to_file_path()
            .map_err(|_| "Некорректный путь к файлу настроек".to_string()),
        FilePath::Url(_) => Err(
            "Android content:// требует tauri-plugin-fs для локального импорта/экспорта"
                .to_string(),
        ),
    }
}

fn read_settings_file(path: &Path) -> Result<Value, String> {
    let file =
        File::open(path).map_err(|error| format!("Не удалось открыть файл настроек: {error}"))?;
    let mut bytes = Vec::new();
    file.take(MAX_SETTINGS_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("Не удалось прочитать файл настроек: {error}"))?;
    if bytes.len() > MAX_SETTINGS_BYTES {
        return Err("Файл настроек слишком большой".to_string());
    }
    serde_json::from_slice(&bytes).map_err(|_| "Файл настроек повреждён".to_string())
}

pub(crate) async fn read_local_storage(window: &WebviewWindow) -> Result<Value, String> {
    let script = r#"
(() => {
    try {
        const value = (() => {
            const result = Object.create(null);
            for (let index = 0; index < localStorage.length; index++) {
                const key = localStorage.key(index);
                result[key] = localStorage.getItem(key);
            }
            return result;
        })();
        return JSON.stringify({ok: true, value});
    } catch (_) {
        return JSON.stringify({ok: false, error: 'operation_failed'});
    }
})()
"#;
    let value = eval_json(window, script).await?;
    if !value.is_object() {
        return Err("Не удалось прочитать localStorage".to_string());
    }
    Ok(value)
}

fn eval_json_sync_script(body: &str) -> String {
    format!(
        r#"(() => {{
    try {{
        const value = (() => {{{body}}})();
        return JSON.stringify({{ok: true, value}});
    }} catch (_) {{
        return JSON.stringify({{ok: false, error: 'operation_failed'}});
    }}
}})()"#
    )
}

async fn eval_json(window: &WebviewWindow, script: &str) -> Result<Value, String> {
    let (sender, mut receiver) = mpsc::unbounded_channel();
    window
        .eval_with_callback(script.to_string(), move |callback| {
            let _ = sender.send(callback);
        })
        .map_err(|_| "Не удалось выполнить операцию в webview".to_string())?;
    let callback = tokio::time::timeout(EVAL_TIMEOUT, receiver.recv())
        .await
        .map_err(|_| "Превышено время ожидания webview".to_string())?
        .ok_or_else(|| "Webview не вернул результат операции".to_string())?;

    decode_eval_json(&callback)
}

fn decode_eval_json(callback: &str) -> Result<Value, String> {
    // Tauri wraps the JS return value as a JSON string. Accept an unwrapped
    // object as well so this helper remains usable with older WebView bridges.
    let first: Value = serde_json::from_str(callback)
        .map_err(|_| "Webview вернул некорректный результат".to_string())?;
    let decoded = if let Some(text) = first.as_str() {
        serde_json::from_str::<Value>(text)
            .map_err(|_| "Webview вернул некорректный результат".to_string())?
    } else {
        first
    };
    if decoded.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err("Операция с localStorage завершилась ошибкой".to_string());
    }
    decoded
        .get("value")
        .cloned()
        .ok_or_else(|| "Webview не вернул данные операции".to_string())
}

async fn write_local_storage(
    window: &WebviewWindow,
    lampa: &BTreeMap<String, String>,
) -> Result<(), String> {
    let json = serde_json::to_string(lampa)
        .map_err(|_| "Не удалось сериализовать localStorage".to_string())?;
    let json_literal = serde_json::to_string(&json)
        .map_err(|_| "Не удалось сериализовать localStorage".to_string())?;
    let script = eval_json_sync_script(&format!(
        r#"
const backupKey = {backup_key:?};
const restore = (backup) => {{
    localStorage.clear();
    if (backup) {{
        const keys = Object.keys(backup);
        for (let index = 0; index < keys.length; index++) {{
            localStorage.setItem(keys[index], backup[keys[index]]);
        }}
    }}
}};
window[backupKey] = (() => {{
    const result = Object.create(null);
    for (let index = 0; index < localStorage.length; index++) {{
        const key = localStorage.key(index);
        result[key] = localStorage.getItem(key);
    }}
    return result;
}})();
try {{
    try {{
        if (window.Lampa && window.Lampa.Cache && typeof window.Lampa.Cache.clearAll === 'function') {{
            window.Lampa.Cache.clearAll();
        }}
    }} catch (_) {{}}
    localStorage.clear();
    const incoming = JSON.parse({json_literal});
    const keys = Object.keys(incoming);
    for (let index = 0; index < keys.length; index++) {{
        localStorage.setItem(keys[index], incoming[keys[index]]);
    }}
    return true;
}} catch (_) {{
    try {{
        restore(window[backupKey]);
        delete window[backupKey];
    }} catch (_) {{}}
    throw new Error('operation_failed');
}}
"#,
        backup_key = IMPORT_BACKUP_KEY
    ));
    eval_json(window, &script).await.map(|_| ())
}

async fn restore_local_storage(window: &WebviewWindow) {
    let script = eval_json_sync_script(&format!(
        r#"
const backup = window[{backup_key:?}];
if (!backup) throw new Error('operation_failed');
localStorage.clear();
const keys = Object.keys(backup);
for (let index = 0; index < keys.length; index++) {{
    localStorage.setItem(keys[index], backup[keys[index]]);
}}
delete window[{backup_key:?}];
return true;
"#,
        backup_key = IMPORT_BACKUP_KEY
    ));
    let _ = eval_json(window, &script).await;
}

async fn clear_local_storage_backup(window: &WebviewWindow) {
    let script = eval_json_sync_script(&format!(
        "delete window[{backup_key:?}]; return true;",
        backup_key = IMPORT_BACKUP_KEY
    ));
    let _ = eval_json(window, &script).await;
}

fn schedule_reload(window: &WebviewWindow, configured_url: Option<&str>) {
    let target = configured_url.and_then(|url| Url::parse(url).ok());
    let should_navigate = match (window.url(), target.as_ref()) {
        (Ok(current), Some(target)) => current.origin() != target.origin(),
        (Err(_), Some(_)) => true,
        _ => false,
    };
    let window = window.clone();
    tokio::spawn(async move {
        // Let the invoke response reach the renderer before destroying it.
        tokio::time::sleep(Duration::from_millis(150)).await;
        let result = if should_navigate {
            window.navigate(target.expect("navigation always has a target"))
        } else {
            window.reload()
        };
        let _ = result;
    });
}

pub(crate) async fn import_settings_payload(
    app: &AppHandle,
    window: &WebviewWindow,
    backup: Value,
) -> Result<Value, String> {
    let _import_guard = IMPORT_LOCK.lock().await;
    let parsed = validate_backup(&backup)?;
    let previous_app = snapshot_app_settings(app)?;
    let previous_url = previous_app
        .get("lampaUrl")
        .and_then(Value::as_str)
        .map(str::to_string);

    let settings = replace_app_settings(app, parsed.app)?;
    if let Err(error) = write_local_storage(window, &parsed.lampa).await {
        let _ = restore_local_storage(window).await;
        let _ = restore_app_settings_exact(app, previous_app);
        return Err(error);
    }
    clear_local_storage_backup(window).await;

    let configured_url = settings
        .get("lampaUrl")
        .and_then(Value::as_str)
        .map(str::to_string);
    schedule_reload(window, configured_url.as_deref());
    let url_changed = configured_url.is_some() && previous_url != configured_url;
    Ok(json!({
        "success": true,
        "urlChanged": url_changed,
        "message": "Настройки импортированы"
    }))
}

#[tauri::command]
pub async fn settings_export_to_file(
    app: AppHandle,
    window: WebviewWindow,
) -> Result<Value, String> {
    let selected = app
        .dialog()
        .file()
        .set_title("Экспорт настроек Lampa")
        .set_file_name("lampa-desktop-settings.json")
        .add_filter("JSON файлы", &["json"])
        .blocking_save_file();
    let Some(selected) = selected else {
        return Ok(json!({"success": true, "canceled": true}));
    };
    let path = file_path_to_path(selected)?;
    let _import_guard = IMPORT_LOCK.lock().await;
    let app_settings = snapshot_app_settings(&app)?;
    let lampa = read_local_storage(&window).await?;
    let backup = create_settings_backup(&app, app_settings, lampa)?;
    atomic_write_json(&path, &backup)?;
    Ok(json!({
        "success": true,
        "path": path.to_string_lossy(),
        "message": "Настройки экспортированы"
    }))
}

#[tauri::command]
pub async fn settings_import_from_file(
    app: AppHandle,
    window: WebviewWindow,
) -> Result<Value, String> {
    let selected = app
        .dialog()
        .file()
        .set_title("Импорт настроек Lampa")
        .add_filter("JSON файлы", &["json"])
        .blocking_pick_file();
    let Some(selected) = selected else {
        return Ok(json!({"success": true, "canceled": true}));
    };
    let path = file_path_to_path(selected)?;
    let backup = read_settings_file(&path)?;
    import_settings_payload(&app, &window, backup).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eval_callback_preserves_all_storage_keys() {
        let storage = json!({
            "value": "ordinary localStorage key",
            "account": "profile-a",
            "history": "[1,2]"
        });
        let payload = json!({"ok": true, "value": storage});
        let plain = payload.to_string();
        let wrapped = serde_json::to_string(&plain).unwrap();
        assert_eq!(decode_eval_json(&plain).unwrap(), storage);
        assert_eq!(decode_eval_json(&wrapped).unwrap(), storage);
        assert!(decode_eval_json(r#"{"ok":false}"#).is_err());
    }

    #[test]
    fn backup_has_legacy_top_level_fields() {
        let backup = create_backup_value(
            "1.6.0-ac3.24".to_string(),
            json!({"lampaUrl": "http://lampa.mx"}),
            json!({"account": "test"}),
        )
        .unwrap();
        assert_eq!(backup.as_object().unwrap().len(), 4);
        assert_eq!(backup["appVersion"], "1.6.0-ac3.24");
        assert!(backup["dateCreated"].as_str().unwrap().ends_with('Z'));
        assert_eq!(backup["app"]["lampaUrl"], "http://lampa.mx");
        assert_eq!(backup["lampa"]["account"], "test");
    }

    #[test]
    fn validates_and_coerces_local_storage_scalars() {
        let parsed = validate_backup(&json!({
            "app": {"lampaUrl": " https://example.org "},
            "lampa": {"number": 12, "boolean": true, "null": null, "text": "ok"}
        }))
        .unwrap();
        assert_eq!(parsed.app["lampaUrl"], "https://example.org/");
        assert_eq!(parsed.lampa["number"], "12");
        assert_eq!(parsed.lampa["boolean"], "true");
        assert_eq!(parsed.lampa["null"], "null");
        assert!(validate_backup(&json!({"app": {}, "lampa": {"nested": {}}})).is_err());
        assert!(validate_backup(&json!({"app": {"lampaUrl": 12}, "lampa": {}})).is_err());
        assert!(validate_backup(&json!({"app": {}, "lampa": {}, "extra": true})).is_ok());
    }

    #[test]
    fn filters_only_the_legacy_cloud_plugin() {
        let plugins = json!([
            {"name": "cloud", "url": "https://lampa.kolovatoff.ru/ei.js"},
            {"name": "other", "url": "https://example.org/ei.js"},
            {"name": "protocol-relative", "url": "//lampa.kolovatoff.ru/ei.js"}
        ])
        .to_string();
        let filtered = filter_lampa_plugin_url("plugins", plugins);
        let value: Value = serde_json::from_str(&filtered).unwrap();
        assert_eq!(value.as_array().unwrap().len(), 1);
        assert_eq!(value[0]["name"], "other");
    }
}
