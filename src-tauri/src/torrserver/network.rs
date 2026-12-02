use crate::torrserver::config::endpoint;
use crate::torrserver::release::{validate_official_url, OfficialKind, Release};
use reqwest::redirect::Policy;
use reqwest::{Client, StatusCode};
use serde_json::{json, Value};
use std::sync::OnceLock;
use std::time::Duration;
use url::Url;

const USER_AGENT: &str = "Lampa-TorrServer-Manager";
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const API_TIMEOUT: Duration = Duration::from_secs(20);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const MAX_JSON_SIZE: usize = 2 * 1024 * 1024;
const MAX_ECHO_SIZE: usize = 4096;

pub fn probe_client() -> Result<Client, String> {
    Client::builder()
        .user_agent(USER_AGENT)
        .timeout(PROBE_TIMEOUT)
        .connect_timeout(CONNECT_TIMEOUT)
        .redirect(Policy::none())
        .build()
        .map_err(|_| "Не удалось создать HTTP-клиент TorrServer".to_string())
}

pub fn official_client(download: bool) -> Result<Client, String> {
    Client::builder()
        .user_agent(USER_AGENT)
        .timeout(if download {
            DOWNLOAD_TIMEOUT
        } else {
            API_TIMEOUT
        })
        .connect_timeout(CONNECT_TIMEOUT)
        .redirect(Policy::none())
        .build()
        .map_err(|_| "Не удалось создать HTTP-клиент GitHub".to_string())
}

pub async fn official_request(
    client: &Client,
    initial: Url,
    kind: OfficialKind,
) -> Result<reqwest::Response, String> {
    let mut current = initial;
    for _ in 0..6 {
        validate_official_url(&current, kind)?;
        let response =
            client.get(current.clone()).send().await.map_err(|_| {
                "Ошибка сети при обращении к официальному ресурсу GitHub".to_string()
            })?;
        if response.status().is_redirection() {
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| "GitHub вернул некорректное перенаправление".to_string())?;
            current = current
                .join(location)
                .map_err(|_| "GitHub вернул некорректное перенаправление".to_string())?;
            continue;
        }
        if !response.status().is_success() {
            return Err(format!("HTTP {}", response.status().as_u16()));
        }
        return Ok(response);
    }
    Err("Слишком много перенаправлений GitHub".to_string())
}

pub async fn fetch_release(version: Option<&str>) -> Result<Release, String> {
    let url = match version {
        None => crate::torrserver::release::latest_release_url()?,
        Some(tag) => crate::torrserver::release::tagged_release_url(tag)?,
    };
    let response = official_request(&official_client(false)?, url, OfficialKind::Api).await?;
    let bytes = read_capped(response, MAX_JSON_SIZE).await?;
    let release: Release = serde_json::from_slice(&bytes)
        .map_err(|_| "GitHub вернул некорректные данные релиза".to_string())?;
    crate::torrserver::release::validate_release(&release)?;
    Ok(release)
}

pub async fn read_capped(
    mut response: reqwest::Response,
    maximum: usize,
) -> Result<Vec<u8>, String> {
    if response
        .content_length()
        .is_some_and(|length| length > maximum as u64)
    {
        return Err("HTTP-ответ превышает допустимый размер".to_string());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "Ошибка получения ответа TorrServer".to_string())?
    {
        if bytes.len().saturating_add(chunk.len()) > maximum {
            return Err("HTTP-ответ превышает допустимый размер".to_string());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn matrix_version() -> &'static regex::Regex {
    static VERSION: OnceLock<regex::Regex> = OnceLock::new();
    VERSION.get_or_init(|| {
        regex::Regex::new(r"\AMatriX\.([0-9]+(?:\.[0-9]+)*)\z")
            .expect("static MatriX version expression")
    })
}

pub fn parse_echo_version(text: &str) -> Result<String, String> {
    let text = text.trim();
    if text.len() > MAX_ECHO_SIZE || text.is_empty() {
        return Err("TorrServer вернул некорректную версию".to_string());
    }
    if let Some(captures) = matrix_version().captures(text) {
        return captures
            .get(1)
            .map(|value| value.as_str().to_string())
            .ok_or_else(|| "TorrServer вернул некорректную версию".to_string());
    }
    if text == "MatriX" || text.starts_with("MatriX.") {
        return Err("TorrServer вернул некорректную версию".to_string());
    }
    let valid = text
        .chars()
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic())
        && text
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | '+'));
    if valid {
        Ok(text.to_string())
    } else {
        Err("TorrServer вернул некорректную версию".to_string())
    }
}

pub async fn probe_version(base: &Url, client: &Client) -> Result<String, String> {
    let url = endpoint(base, "echo")?;
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|_| "TorrServer недоступен".to_string())?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status().as_u16()));
    }
    let bytes = read_capped(response, MAX_ECHO_SIZE).await?;
    let text = String::from_utf8_lossy(&bytes);
    parse_echo_version(&text)
}

#[derive(Debug)]
pub struct GstProbe {
    pub supported: bool,
    pub details: Option<Value>,
    pub gstreamer_version: Option<String>,
    pub error: Option<String>,
}

impl GstProbe {
    pub fn into_json(self) -> Value {
        let mut value = json!({ "supported": self.supported });
        if let Some(details) = self.details {
            value["details"] = details;
        }
        if let Some(version) = self.gstreamer_version {
            value["gstreamerVersion"] = Value::String(version);
        }
        if let Some(error) = self.error {
            value["error"] = Value::String(error);
        }
        value
    }
}

pub fn evaluate_gst(data: Value) -> GstProbe {
    let supported = data
        .pointer("/gst_discoverer/works")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        && data
            .pointer("/gstreamer/works")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let gstreamer_version = data
        .pointer("/gstreamer/version")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    GstProbe {
        supported,
        details: Some(data),
        gstreamer_version,
        error: None,
    }
}

pub async fn probe_gst(base: &Url, client: &Client) -> GstProbe {
    let url = match endpoint(base, "gst/echo") {
        Ok(url) => url,
        Err(_) => {
            return GstProbe {
                supported: false,
                details: None,
                gstreamer_version: None,
                error: Some("Некорректный URL TorrServer".to_string()),
            }
        }
    };
    let response = match client.get(url).send().await {
        Ok(response) => response,
        Err(_) => {
            return GstProbe {
                supported: false,
                details: None,
                gstreamer_version: None,
                error: Some("TorrServer недоступен".to_string()),
            }
        }
    };
    if response.status() == StatusCode::NOT_FOUND {
        return GstProbe {
            supported: false,
            details: None,
            gstreamer_version: None,
            error: None,
        };
    }
    if !response.status().is_success() {
        return GstProbe {
            supported: false,
            details: None,
            gstreamer_version: None,
            error: Some(format!("HTTP {}", response.status().as_u16())),
        };
    }
    let bytes = match read_capped(response, MAX_JSON_SIZE).await {
        Ok(bytes) => bytes,
        Err(error) => {
            return GstProbe {
                supported: false,
                details: None,
                gstreamer_version: None,
                error: Some(error),
            }
        }
    };
    match serde_json::from_slice(&bytes) {
        Ok(data) => evaluate_gst(data),
        Err(_) => GstProbe {
            supported: false,
            details: None,
            gstreamer_version: None,
            error: Some("TorrServer вернул некорректные данные GST".to_string()),
        },
    }
}

pub async fn probe_server_info(base: &Url, client: &Client) -> Value {
    let version = probe_version(base, client).await.ok();
    let gst = probe_gst(base, client).await;
    json!({
        "version": version,
        "gstSupported": gst.supported,
        "gstDetails": gst.details,
        "gstreamerVersion": gst.gstreamer_version,
    })
}

/// Returns false when the endpoint is unsupported. Network/HTTP errors are
/// reported without URLs, headers or other potentially sensitive data.
pub async fn request_shutdown(base: &Url, client: &Client) -> Result<bool, String> {
    let url = endpoint(base, "shutdown")?;
    let response = client
        .post(url)
        .timeout(Duration::from_secs(2))
        .send()
        .await
        .map_err(|_| "TorrServer не ответил на запрос остановки".to_string())?;
    match response.status() {
        status if status.is_success() => Ok(true),
        StatusCode::NOT_FOUND => Ok(false),
        status => Err(format!("HTTP {}", status.as_u16())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn echo_requires_a_plausible_torrserver_version() {
        assert_eq!(parse_echo_version("MatriX.142.2\n").unwrap(), "142.2");
        assert_eq!(parse_echo_version("Silo.3").unwrap(), "Silo.3");
        assert_eq!(parse_echo_version("v1.2.3_beta").unwrap(), "v1.2.3_beta");
        for invalid in [
            "",
            "<html>login</html>",
            "<html>MatriX.142</html>",
            "prefix MatriX.142",
            "MatriX.142 suffix",
            "MatriX.",
            "token secret",
            "123",
        ] {
            assert!(parse_echo_version(invalid).is_err(), "accepted {invalid}");
        }
    }

    #[test]
    fn gst_requires_both_working_components() {
        let supported = evaluate_gst(json!({
            "gst_discoverer": { "works": true },
            "gstreamer": { "works": true, "version": "1.24.0" }
        }));
        assert!(supported.supported);
        assert_eq!(supported.gstreamer_version.as_deref(), Some("1.24.0"));
        let partial = evaluate_gst(json!({
            "gst_discoverer": { "works": true },
            "gstreamer": { "works": false }
        }));
        assert!(!partial.supported);
        assert!(!evaluate_gst(json!({})).supported);
    }
}
