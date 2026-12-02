//! Cloud exchange compatible with the real Lampa legacy protocol.
//!
//! The Electron implementation uses compact JSON -> UTF-16 code-unit XOR with
//! four PIN digits -> URI byte encoding -> standard Base64. It does not use AES,
//! PBKDF2, HMAC or CryptoJS. Using a different cipher would make backups
//! incompatible with existing Electron/plugin clients.

use crate::settings::{
    create_settings_backup, import_settings_payload, read_local_storage, IMPORT_LOCK,
};
use crate::store::snapshot_app_settings;
use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use reqwest::{redirect::Policy, Client};
use serde_json::{json, Value};
use std::time::Duration;
use tauri::{AppHandle, WebviewWindow};

const UPLOAD_URL: &str = "https://lampa.kolovatoff.ru/ei/upload";
const DOWNLOAD_URL: &str = "https://lampa.kolovatoff.ru/ei/download";
const MAX_CLOUD_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

fn normalize_pin(pin: &str) -> Result<String, String> {
    let pin = pin.trim();
    if pin.is_empty() || pin.len() > 4 || !pin.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("PIN-код должен содержать от одной до четырёх цифр".to_string());
    }
    Ok(format!("{pin:0>4}"))
}

pub fn validate_cloud_id(id: &str) -> Result<String, String> {
    let id = id.trim();
    if id.len() != 10 || !id.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("ID экспорта должен содержать 10 цифр".to_string());
    }
    Ok(id.to_string())
}

pub fn generate_pin() -> Result<String, String> {
    let mut bytes = [0_u8; 4];
    getrandom::getrandom(&mut bytes).map_err(|_| "Не удалось сгенерировать PIN-код".to_string())?;
    let number = u32::from_le_bytes(bytes) % 10_000;
    Ok(format!("{number:04}"))
}

/// Encrypt JSON using JavaScript UTF-16 code units, not UTF-8 bytes.
pub fn encrypt_json(value: &Value, pin: &str) -> Result<String, String> {
    let pin = normalize_pin(pin)?;
    let text = serde_json::to_string(value)
        .map_err(|_| "Не удалось сериализовать настройки".to_string())?;
    let pin_digits: Vec<u8> = pin.bytes().map(|digit| digit - b'0').collect();
    let mut encrypted = Vec::with_capacity(text.encode_utf16().count());
    for (index, unit) in text.encode_utf16().enumerate() {
        encrypted.push(unit ^ u16::from(pin_digits[index % 4]));
    }
    // encodeURIComponent(encrypted) followed by unescape() in Electron is the
    // UTF-8 byte representation of these code units. Lone surrogates would make
    // that legacy conversion throw URIError; reject them before network I/O.
    let bytes = String::from_utf16(&encrypted)
        .map_err(|_| "Настройки содержат неподдерживаемый Unicode-символ".to_string())?
        .into_bytes();
    Ok(BASE64_STANDARD.encode(bytes))
}

pub fn decrypt_json(encrypted: &str, pin: &str) -> Result<Value, String> {
    let pin = normalize_pin(pin)?;
    let bytes = BASE64_STANDARD
        .decode(encrypted.trim())
        .map_err(|_| "Неверный PIN или повреждённые данные".to_string())?;
    let encrypted =
        String::from_utf8(bytes).map_err(|_| "Неверный PIN или повреждённые данные".to_string())?;
    let pin_digits: Vec<u8> = pin.bytes().map(|digit| digit - b'0').collect();
    let mut decrypted = Vec::with_capacity(encrypted.encode_utf16().count());
    for (index, unit) in encrypted.encode_utf16().enumerate() {
        decrypted.push(unit ^ u16::from(pin_digits[index % 4]));
    }
    let text = String::from_utf16(&decrypted)
        .map_err(|_| "Неверный PIN или повреждённые данные".to_string())?;
    serde_json::from_str(&text).map_err(|_| "Неверный PIN или повреждённые данные".to_string())
}

fn cloud_client() -> Result<Client, String> {
    Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .redirect(Policy::limited(5))
        .build()
        .map_err(|_| "Не удалось подготовить сетевое подключение".to_string())
}

async fn read_response_json(response: reqwest::Response) -> Result<Value, String> {
    if !response.status().is_success() {
        return Err("Сервер обмена настройками вернул ошибку".to_string());
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_CLOUD_RESPONSE_BYTES as u64)
    {
        return Err("Ответ сервера слишком большой".to_string());
    }
    let mut response = response;
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "Не удалось получить ответ сервера".to_string())?
    {
        if bytes.len().saturating_add(chunk.len()) > MAX_CLOUD_RESPONSE_BYTES {
            return Err("Ответ сервера слишком большой".to_string());
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| "Сервер вернул некорректный ответ".to_string())
}

async fn upload_json(client: &Client, settings: Value, pin: &str) -> Result<String, String> {
    let encrypted = encrypt_json(&settings, pin)?;
    let response = client
        .post(UPLOAD_URL)
        .json(&json!({"data": encrypted}))
        .send()
        .await
        .map_err(|_| "Не удалось связаться с сервером обмена настройками".to_string())?;
    let result = read_response_json(response).await?;
    if result.get("success").and_then(Value::as_bool) == Some(false) {
        return Err("Сервер отклонил экспорт настроек".to_string());
    }
    let raw_id = result
        .get("id")
        .or_else(|| result.get("data").and_then(|data| data.get("id")))
        .ok_or_else(|| "Сервер не вернул ID экспорта".to_string())?;
    let id = match raw_id {
        Value::String(id) => id.clone(),
        Value::Number(number) => number
            .as_u64()
            .map(|number| number.to_string())
            .ok_or_else(|| "Сервер вернул некорректный ID".to_string())?,
        _ => return Err("Сервер вернул некорректный ID".to_string()),
    };
    validate_cloud_id(&id)
}

async fn download_json(client: &Client, id: &str, pin: &str) -> Result<Value, String> {
    let id = validate_cloud_id(id)?;
    let pin = normalize_pin(pin)?;
    let response = client
        .get(DOWNLOAD_URL)
        .query(&[("id", id.as_str())])
        .send()
        .await
        .map_err(|_| "Не удалось связаться с сервером обмена настройками".to_string())?;
    let result = read_response_json(response).await?;
    if result.get("success").and_then(Value::as_bool) != Some(true) {
        return Err("Сервер не вернул настройки".to_string());
    }
    let encrypted = result
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| "Сервер вернул некорректные данные".to_string())?;
    decrypt_json(encrypted, &pin)
}

fn js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|number| number != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

fn cloud_local_storage(mut lampa: Value) -> Value {
    if let Some(object) = lampa.as_object_mut() {
        for key in ["platform", "app.js", "testsize"] {
            if object.get(key).is_some_and(js_truthy) {
                object.remove(key);
            }
        }
    }
    lampa
}

#[tauri::command]
pub async fn export_settings_to_cloud(
    app: AppHandle,
    window: WebviewWindow,
) -> Result<Value, String> {
    let _import_guard = IMPORT_LOCK.lock().await;
    let app_settings = snapshot_app_settings(&app)?;
    let lampa = read_local_storage(&window).await?;
    let backup = create_settings_backup(&app, app_settings, cloud_local_storage(lampa))?;
    let pin = generate_pin()?;
    let client = cloud_client()?;
    let id = upload_json(&client, backup, &pin).await?;
    // The PIN is returned only to the caller so it can be displayed. It is never logged.
    Ok(json!({
        "success": true,
        "id": id,
        "pin": pin,
        "message": "Настройки успешно экспортированы. Копия хранится 1 час."
    }))
}

#[tauri::command]
pub async fn import_settings_from_cloud(
    app: AppHandle,
    window: WebviewWindow,
    id: String,
    pin: String,
) -> Result<Value, String> {
    let id = validate_cloud_id(&id)?;
    let pin = normalize_pin(&pin)?;
    let client = cloud_client()?;
    let backup = download_json(&client, &id, &pin).await?;
    import_settings_payload(&app, &window, backup).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_and_id_validation() {
        assert_eq!(normalize_pin("123").unwrap(), "0123");
        assert_eq!(normalize_pin("0000").unwrap(), "0000");
        assert_eq!(normalize_pin(" 9876 ").unwrap(), "9876");
        for invalid in ["", "12345", "12a4", "-123"] {
            assert!(normalize_pin(invalid).is_err());
        }
        assert_eq!(validate_cloud_id("0123456789").unwrap(), "0123456789");
        for invalid in ["", "123", "012345678", "01234567890", "01234x6789"] {
            assert!(validate_cloud_id(invalid).is_err());
        }
        assert_eq!(generate_pin().unwrap().len(), 4);
    }

    #[test]
    fn matches_electron_xor_base64_vector() {
        // Produced by src/modules/utils/encryption.js with PIN 0123.
        let value = json!({"n": 1, "text": "Привет 😀"});
        let encrypted = encrypt_json(&value, "0123").unwrap();
        assert_eq!(
            encrypted,
            "eyNsITowLiF0ZHp3Ijsg0JzRgNC50LDQttGCIfCfuIMifA=="
        );
        assert_eq!(decrypt_json(&encrypted, "0123").unwrap(), value);
    }

    #[test]
    fn wrong_pin_and_damaged_data_fail_safely() {
        let value = json!({"text": "secret"});
        let encrypted = encrypt_json(&value, "1234").unwrap();
        assert!(decrypt_json(&encrypted, "4321").is_err());
        assert!(decrypt_json("not base64!", "1234").is_err());
        assert!(decrypt_json("AA==", "1234").is_err());
    }

    #[test]
    fn cloud_export_removes_only_truthy_runtime_keys() {
        let lampa = cloud_local_storage(json!({
            "platform": "android",
            "app.js": "plugin",
            "testsize": true,
            "empty": "",
            "false": false,
            "zero": 0,
            "account": "kept"
        }));
        assert_eq!(lampa["account"], "kept");
        assert_eq!(lampa["empty"], "");
        assert_eq!(lampa["false"], false);
        assert_eq!(lampa["zero"], 0);
        assert!(lampa.get("platform").is_none());
        assert!(lampa.get("app.js").is_none());
        assert!(lampa.get("testsize").is_none());
    }
}
