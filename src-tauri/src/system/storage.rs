use crate::error::AppError;
use crate::system::models::PlayerId;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::Value;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tauri::{Listener, WebviewWindow};

const EVAL_TIMEOUT: Duration = Duration::from_secs(5);
static RESPONSE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Deserialize)]
struct EvalResponse {
    ok: bool,
    value: Option<Value>,
    error: Option<String>,
}

pub(crate) fn js_string_literal(value: &str) -> String {
    serde_json::to_string(value)
        .expect("serializing a string cannot fail")
        .replace('&', "\\u0026")
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

fn response_event_name() -> String {
    format!(
        "lampa-storage-response-{}",
        RESPONSE_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    )
}

fn response_script(expression: &str, event: &str, window_label: &str) -> String {
    let event = js_string_literal(event);
    let window_label = js_string_literal(window_label);
    format!(
        r#"(async function() {{
            try {{
                const value = await ({expression});
                await window.__TAURI_INTERNALS__.invoke('plugin:event|emit_to', {{
                    target: {{ kind: 'WebviewWindow', label: {window_label} }},
                    event: {event},
                    payload: {{ ok: true, value: value === undefined ? null : value }}
                }});
            }} catch (error) {{
                await window.__TAURI_INTERNALS__.invoke('plugin:event|emit_to', {{
                    target: {{ kind: 'WebviewWindow', label: {window_label} }},
                    event: {event},
                    payload: {{ ok: false, error: String(error && error.message || error) }}
                }});
            }}
        }})()"#
    )
}

async fn eval_value<T: DeserializeOwned>(
    window: &WebviewWindow,
    script: String,
) -> Result<T, AppError> {
    // Tauri v2 eval has no callback. The built-in event IPC carries the response;
    // the remote capability must include core:event:allow-emit-to.
    let event = response_event_name();
    let (sender, receiver) = tokio::sync::oneshot::channel::<String>();
    let listener_event = event.clone();
    let listener = window.once(listener_event, move |response| {
        let _ = sender.send(response.payload().to_owned());
    });
    let script = response_script(&script, &event, window.label());

    if let Err(error) = window.eval(script) {
        window.unlisten(listener);
        return Err(AppError::new(format!(
            "Не удалось обратиться к Lampa: {error}"
        )));
    }

    let payload = tokio::time::timeout(EVAL_TIMEOUT, receiver)
        .await
        .map_err(|_| {
            window.unlisten(listener);
            AppError::new("Lampa не ответила при сохранении настроек плеера")
        })?
        .map_err(|_| AppError::new("Не удалось получить настройки плеера"))?;
    let response: EvalResponse = serde_json::from_str(&payload)
        .map_err(|error| AppError::new(format!("Некорректный ответ Lampa: {error}")))?;
    if !response.ok {
        return Err(AppError::new(response.error.unwrap_or_else(|| {
            "Lampa отклонила сохранение настроек".to_owned()
        })));
    }
    serde_json::from_value(response.value.unwrap_or(Value::Null))
        .map_err(|error| AppError::new(format!("Некорректный ответ Lampa: {error}")))
}

async fn read_storage(window: &WebviewWindow, key: &str) -> Result<Option<String>, AppError> {
    let literal = js_string_literal(key);
    let script = format!(
        "(function(){{try{{return localStorage.getItem({literal})}}catch(_){{return null}}}})()"
    );
    eval_value(window, script).await
}

pub(crate) async fn read_default_player_id(
    window: &WebviewWindow,
) -> Result<Option<PlayerId>, AppError> {
    let stored = read_storage(window, "defaultPlayer").await?;
    Ok(stored.as_deref().and_then(PlayerId::parse))
}

pub(crate) async fn read_player_path(window: &WebviewWindow) -> Result<Option<String>, AppError> {
    read_storage(window, "player_nw_path").await
}

fn storage_script(body: &str) -> String {
    format!(
        r#"(function(){{
            try {{
                const set = (key, value) => {{
                    localStorage.setItem(key, value);
                    if (window.Lampa && window.Lampa.Storage && typeof window.Lampa.Storage.set === 'function') {{
                        try {{
                            const result = window.Lampa.Storage.set(key, value);
                            if (result && typeof result.catch === 'function') result.catch(() => {{}});
                        }} catch (_) {{}}
                    }}
                }};
                {body}
                return true;
            }} catch (_) {{ return false; }}
        }})()"#
    )
}

pub(crate) async fn save_default_player(
    window: &WebviewWindow,
    id: PlayerId,
) -> Result<bool, AppError> {
    let id = js_string_literal(id.as_str());
    let script = storage_script(&format!("set('defaultPlayer', {id});"));
    eval_value(window, script).await
}

pub(crate) async fn save_default_and_path(
    window: &WebviewWindow,
    id: PlayerId,
    path: &str,
) -> Result<bool, AppError> {
    let id = js_string_literal(id.as_str());
    let path = js_string_literal(path);
    let script = storage_script(&format!(
        "set('defaultPlayer', {id}); set('player_nw_path', {path}); set('player_torrent', 'other');"
    ));
    eval_value(window, script).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn javascript_strings_cannot_break_out_of_the_literal() {
        let input = "C:\\Players\\');alert(1);//\n</script>\u{2028}";
        let literal = js_string_literal(input);
        assert!(!literal.contains("</script>"));
        assert!(!literal.contains('\n'));
        assert!(!literal.contains('\u{2028}'));
        assert_eq!(serde_json::from_str::<String>(&literal).unwrap(), input);
    }

    #[test]
    fn storage_script_updates_both_lampa_and_local_storage() {
        let script = storage_script("set('player_nw_path', 'C:\\\\vlc.exe');");
        assert!(script.contains("localStorage.setItem"));
        assert!(script.contains("window.Lampa.Storage.set"));
        assert!(!script.contains("player_torrent"));
    }

    #[test]
    fn response_bridge_targets_only_the_requesting_window() {
        let first = response_event_name();
        let second = response_event_name();
        assert_ne!(first, second);
        let script = response_script("localStorage.getItem('defaultPlayer')", &first, "main'\";");
        assert!(script.contains("plugin:event|emit_to"));
        assert!(script.contains("kind: 'WebviewWindow'"));
        assert!(script.contains("lampa-storage-response-"));
        assert!(!script.contains("main'\";"));
    }
}
