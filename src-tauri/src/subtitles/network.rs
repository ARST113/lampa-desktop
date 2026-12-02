use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::sync::watch;
use tokio::time::{sleep_until, Instant};
use url::Url;

#[derive(Clone, Debug)]
pub(crate) struct CancellationToken {
    sender: std::sync::Arc<watch::Sender<bool>>,
    parent: Option<std::sync::Arc<CancellationToken>>,
}

impl CancellationToken {
    pub(crate) fn new() -> Self {
        Self {
            sender: std::sync::Arc::new(watch::channel(false).0),
            parent: None,
        }
    }

    pub(crate) fn child_token(&self) -> Self {
        Self {
            sender: std::sync::Arc::new(watch::channel(false).0),
            parent: Some(std::sync::Arc::new(self.clone())),
        }
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        *self.sender.subscribe().borrow()
            || self
                .parent
                .as_ref()
                .is_some_and(|parent| parent.is_cancelled())
    }

    pub(crate) fn cancel(&self) {
        self.sender.send_replace(true);
    }

    pub(crate) async fn cancelled(&self) {
        let mut receiver = self.sender.subscribe();
        if *receiver.borrow() {
            return;
        }
        tokio::select! {
            result = receiver.changed() => {
                if result.is_ok() {
                    Box::pin(self.cancelled()).await;
                }
            }
            _ = async {
                if let Some(parent) = &self.parent {
                    Box::pin(parent.cancelled()).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
}

pub const MAX_SUBTITLE_BYTES: usize = 4 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
const MAX_HEADER_TIMEOUT_MS: u64 = 30_000;
const MAX_TOTAL_TIMEOUT_MS: u64 = 120_000;
const MAX_REQUEST_HEADERS: usize = 64;
const MAX_REQUEST_HEADER_BYTES: usize = 16 * 1024;

#[derive(Clone, Debug)]
pub struct NetworkPolicy {
    pub allowed_hosts: HashSet<String>,
    pub loopback_ports: BTreeSet<u16>,
    pub cors_allowlist: HashSet<String>,
}

impl Default for NetworkPolicy {
    fn default() -> Self {
        Self::public()
    }
}

impl NetworkPolicy {
    pub fn public() -> Self {
        Self {
            allowed_hosts: HashSet::new(),
            loopback_ports: BTreeSet::new(),
            cors_allowlist: HashSet::new(),
        }
    }

    pub fn media() -> Self {
        let mut policy = Self::public();
        // The built-in TorrServer listener. Other local services require an
        // explicit host allowlist; this module is not an open local proxy.
        policy.loopback_ports.insert(8090);
        if let Some(value) = std::env::var_os("LAMPA_SUBTITLE_ALLOWED_HOSTS") {
            for host in value.to_string_lossy().split(',') {
                let host = host.trim();
                if !host.is_empty() {
                    policy.allowed_hosts.insert(host.to_ascii_lowercase());
                }
            }
        }
        policy
    }

    // The user's TorrServer port may differ from the built-in default 8090.
    // Grant only that configured loopback port, without allowing arbitrary
    // private-network or loopback services.
    pub(crate) fn media_with_port(port: Option<u16>) -> Self {
        let mut policy = Self::media();
        if let Some(port) = port.filter(|port| *port != 0) {
            policy.loopback_ports.insert(port);
        }
        policy
    }

    pub fn with_allowed_host(mut self, host: impl Into<String>) -> Self {
        self.allowed_hosts.insert(host.into().to_ascii_lowercase());
        self
    }

    pub fn with_cors_allowlist(mut self, host: impl Into<String>) -> Self {
        self.cors_allowlist.insert(host.into().to_ascii_lowercase());
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ByteRange {
    pub start: u64,
    pub end: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NetworkRequest {
    pub url: String,
    #[serde(default = "default_method")]
    pub method: String,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(default)]
    pub range: Option<ByteRange>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub max_bytes: Option<usize>,
    #[serde(default)]
    pub cors_reply: bool,
}

fn default_method() -> String {
    "GET".to_string()
}

impl NetworkRequest {
    pub fn get(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            method: "GET".to_string(),
            headers: HashMap::new(),
            range: None,
            timeout_ms: None,
            max_bytes: None,
            cors_reply: false,
        }
    }

    pub fn head(url: impl Into<String>) -> Self {
        Self {
            method: "HEAD".to_string(),
            ..Self::get(url)
        }
    }

    pub fn options(url: impl Into<String>) -> Self {
        Self {
            method: "OPTIONS".to_string(),
            ..Self::get(url)
        }
    }

    pub fn range(url: impl Into<String>, start: u64, end: Option<u64>) -> Self {
        Self {
            range: Some(ByteRange { start, end }),
            ..Self::get(url)
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct NetworkResponse {
    pub status: u16,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
    pub url: String,
}

#[derive(Clone, Debug)]
pub struct FetchedResource {
    pub url: String,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

#[derive(Clone, Debug)]
struct Target {
    url: Url,
    host: String,
    port: u16,
    address: Option<SocketAddr>,
}

fn host_port(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn forbidden_ipv4(address: Ipv4Addr) -> bool {
    let octets = address.octets();
    address.is_unspecified()
        || address.is_link_local()
        || address.is_multicast()
        || address.is_broadcast()
        || octets[0] == 0
        || octets[0] == 240
        || (octets[0] == 192 && octets[1] == 0 && octets[2] == 0)
        || (octets[0] == 192 && octets[1] == 0 && octets[2] == 2)
        || (octets[0] == 198 && (18..=19).contains(&octets[1]))
        || (octets[0] == 198 && octets[1] == 51 && octets[2] == 100)
        || (octets[0] == 203 && octets[1] == 0 && octets[2] == 113)
        || (octets[0] == 192 && octets[1] == 88 && octets[2] == 99)
}

fn embedded_ipv4(address: std::net::Ipv6Addr) -> Option<Ipv4Addr> {
    let segments = address.segments();
    if address.is_loopback() {
        return None;
    }
    if let Some(address) = address.to_ipv4_mapped() {
        return Some(address);
    }
    // Deprecated IPv4-compatible ::/96 addresses must not make loopback or
    // metadata literals look like global IPv6 targets.
    if segments[..6].iter().all(|segment| *segment == 0) {
        return Some(Ipv4Addr::new(
            (segments[6] >> 8) as u8,
            segments[6] as u8,
            (segments[7] >> 8) as u8,
            segments[7] as u8,
        ));
    }
    // NAT64 well-known prefix and 6to4 can otherwise hide a metadata or
    // private IPv4 target behind an apparently public IPv6 literal.
    if segments[0] == 0x0064
        && segments[1] == 0xff9b
        && segments[2..6].iter().all(|segment| *segment == 0)
    {
        return Some(Ipv4Addr::new(
            (segments[6] >> 8) as u8,
            segments[6] as u8,
            (segments[7] >> 8) as u8,
            segments[7] as u8,
        ));
    }
    if segments[0] == 0x2002 {
        return Some(Ipv4Addr::new(
            (segments[1] >> 8) as u8,
            segments[1] as u8,
            (segments[2] >> 8) as u8,
            segments[2] as u8,
        ));
    }
    None
}

fn forbidden_ip(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => forbidden_ipv4(address),
        IpAddr::V6(address) => {
            address.is_unspecified()
                || address.is_multicast()
                || (address.segments()[0] & 0xffc0) == 0xfe80
                || embedded_ipv4(address).is_some_and(forbidden_ipv4)
        }
    }
}

fn public_ip(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => {
            let octets = address.octets();
            let private = octets[0] == 10
                || (octets[0] == 172 && (16..=31).contains(&octets[1]))
                || (octets[0] == 192 && octets[1] == 168)
                || (octets[0] == 100 && (64..=127).contains(&octets[1]));
            !private && !address.is_loopback() && !forbidden_ipv4(address)
        }
        IpAddr::V6(address) => {
            if let Some(address) = embedded_ipv4(address) {
                return public_ip(IpAddr::V4(address));
            }
            let segments = address.segments();
            let non_public = segments[0] == 0x2001 && segments[1] == 0x0db8
                || (segments[0] & 0xfe00) == 0xfc00
                || (segments[0] & 0xffc0) == 0xfe80
                || (segments[0] & 0xffc0) == 0xfec0
                || segments[0] == 0x0100
                || (segments[0] == 0x2001 && segments[1] == 0)
                || (segments[0] == 0x2001 && (0x10..=0x1f).contains(&segments[1]))
                || (segments[0] == 0x0064 && segments[1] == 0xff9b && segments[2] == 1);
            !non_public && !address.is_loopback() && !forbidden_ip(IpAddr::V6(address))
        }
    }
}

fn validate_address(
    address: IpAddr,
    host: &str,
    port: u16,
    policy: &NetworkPolicy,
) -> Result<(), String> {
    if forbidden_ip(address) {
        return Err("Сетевой адрес запрещён политикой безопасности.".to_string());
    }
    let key = host_port(host, port);
    let explicit = policy.allowed_hosts.contains(host) || policy.allowed_hosts.contains(&key);
    let loopback = address.is_loopback()
        && matches!(host, "localhost" | "127.0.0.1" | "::1")
        && policy.loopback_ports.contains(&port);
    if explicit || loopback || public_ip(address) {
        Ok(())
    } else {
        Err("Локальные и частные сетевые адреса требуют явного allowlist.".to_string())
    }
}

pub(crate) fn parse_http_url(input: &str) -> Result<Url, String> {
    if input.len() > 16_384 || input.chars().any(char::is_control) {
        return Err("Некорректный URL субтитров.".to_string());
    }
    let mut url = Url::parse(input).map_err(|_| "Некорректный URL субтитров.".to_string())?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.host_str().is_none()
    {
        return Err("Поддерживаются только HTTP(S) URL без учётных данных.".to_string());
    }
    url.set_fragment(None);
    Ok(url)
}

async fn resolve_target(input: &str, policy: &NetworkPolicy) -> Result<Target, String> {
    let url = parse_http_url(input)?;
    let host = url
        .host_str()
        .ok_or_else(|| "URL не содержит хоста.".to_string())?
        .to_ascii_lowercase();
    let port = url
        .port_or_known_default()
        .ok_or_else(|| "URL не содержит порт.".to_string())?;
    let address = match host.parse::<IpAddr>() {
        Ok(address) => {
            validate_address(address, &host, port, policy)?;
            None
        }
        Err(_) => {
            let addresses: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
                .await
                .map_err(|_| "Не удалось разрешить имя сервера субтитров.".to_string())?
                .collect();
            if addresses.is_empty() {
                return Err("Сервер субтитров не разрешился в сетевой адрес.".to_string());
            }
            for address in &addresses {
                validate_address(address.ip(), &host, port, policy)?;
            }
            Some(addresses[0])
        }
    };
    Ok(Target {
        url,
        host,
        port,
        address,
    })
}

pub async fn validate_http_url_with_policy(
    input: &str,
    policy: &NetworkPolicy,
) -> Result<Url, String> {
    Ok(resolve_target(input, policy).await?.url)
}

pub async fn validate_http_url(input: &str) -> Result<Url, String> {
    validate_http_url_with_policy(input, &NetworkPolicy::public()).await
}

pub async fn validate_media_url(input: &str) -> Result<Url, String> {
    validate_http_url_with_policy(input, &NetworkPolicy::media()).await
}

pub(crate) fn parse_media_url_with_policy(
    input: &str,
    policy: &NetworkPolicy,
) -> Result<Url, String> {
    let url = parse_http_url(input)?;
    if let Some(host) = url.host_str() {
        let host = host.to_ascii_lowercase();
        if let Some(port) = url.port_or_known_default() {
            if let Ok(address) = host.parse::<IpAddr>() {
                validate_address(address, &host, port, policy)?;
            }
        }
    }
    Ok(url)
}

fn decoded_segment(segment: &str) -> Result<String, String> {
    let bytes = segment.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return Err("Некорректное экранирование file URL.".to_string());
            }
            let hex = |value: u8| -> Option<u8> {
                match value {
                    b'0'..=b'9' => Some(value - b'0'),
                    b'a'..=b'f' => Some(value - b'a' + 10),
                    b'A'..=b'F' => Some(value - b'A' + 10),
                    _ => None,
                }
            };
            let high = hex(bytes[index + 1]).ok_or_else(|| "Некорректный file URL.".to_string())?;
            let low = hex(bytes[index + 2]).ok_or_else(|| "Некорректный file URL.".to_string())?;
            output.push(high * 16 + low);
            index += 3;
        } else {
            output.push(bytes[index]);
            index += 1;
        }
    }
    let value =
        String::from_utf8(output).map_err(|_| "file URL не содержит UTF-8 путь.".to_string())?;
    if value.chars().any(char::is_control) || value.contains('/') || value.contains('\\') {
        return Err("Разделители пути в file URL должны быть явными.".to_string());
    }
    Ok(value)
}

pub fn validate_file_url_in_root(
    input: &str,
    extensions: &[&str],
    allowed_root: Option<&Path>,
) -> Result<PathBuf, String> {
    if input.len() > 16_384 || input.chars().any(char::is_control) {
        return Err("Некорректный file URL.".to_string());
    }
    let lower = input.to_ascii_lowercase();
    if !lower.starts_with("file:") {
        return Err("Локальные субтитры должны использовать file:// URL.".to_string());
    }
    let after_scheme = &input[5..];
    let slash = after_scheme
        .find('/')
        .ok_or_else(|| "file URL не содержит путь.".to_string())?;
    let authority = &after_scheme[..slash];
    if !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost") {
        return Err("UNC и сетевые file URL запрещены.".to_string());
    }
    let raw_path = &after_scheme[slash..];
    for segment in raw_path.split('/').filter(|segment| !segment.is_empty()) {
        let decoded = decoded_segment(segment)?;
        if decoded == ".." {
            return Err("Переход к родительскому каталогу в file URL запрещён.".to_string());
        }
    }
    let url = Url::parse(input).map_err(|_| "Некорректный file URL.".to_string())?;
    if url.scheme() != "file"
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path().starts_with("//")
    {
        return Err("Некорректный file URL.".to_string());
    }
    let path = url
        .to_file_path()
        .map_err(|_| "Некорректный файловый путь.".to_string())?;
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err("Переход к родительскому каталогу запрещён.".to_string());
    }
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !extensions
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(&extension))
    {
        return Err("Расширение локального файла не поддерживается.".to_string());
    }
    let canonical = std::fs::canonicalize(&path)
        .map_err(|_| "Локальный файл субтитров не найден.".to_string())?;
    let metadata = std::fs::metadata(&canonical)
        .map_err(|_| "Не удалось прочитать метаданные субтитров.".to_string())?;
    if !metadata.is_file() {
        return Err("Локальный субтитр должен быть обычным файлом.".to_string());
    }
    if let Some(root) = allowed_root {
        let root = std::fs::canonicalize(root)
            .map_err(|_| "Не удалось проверить разрешённый каталог.".to_string())?;
        if !canonical.starts_with(root) {
            return Err("Файл находится вне разрешённого каталога.".to_string());
        }
    }
    Ok(canonical)
}

pub fn validate_file_url(input: &str, extensions: &[&str]) -> Result<PathBuf, String> {
    validate_file_url_in_root(input, extensions, None)
}

/// Validate an Android SAF/ContentProvider URI without treating its opaque ID
/// as a filesystem path. Reading it requires a root-provided resolver with a
/// user-granted URI permission; the network and file loaders never open it.
pub fn validate_content_url(input: &str) -> Result<Url, String> {
    if input.len() > 16_384 || input.chars().any(char::is_control) {
        return Err("Некорректный content:// URL субтитров.".to_string());
    }
    let url =
        Url::parse(input).map_err(|_| "Некорректный content:// URL субтитров.".to_string())?;
    if !url.scheme().eq_ignore_ascii_case("content")
        || url.host_str().map_or(true, str::is_empty)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path().is_empty()
        || url.path() == "/"
    {
        return Err(
            "Поддерживается только content://authority/path без учётных данных.".to_string(),
        );
    }
    if let Some(raw_path) = input
        .split_once("://")
        .and_then(|(_, remainder)| remainder.find('/').map(|index| &remainder[index..]))
    {
        for segment in raw_path.split('/').filter(|segment| !segment.is_empty()) {
            let decoded = decoded_segment(segment)?;
            if matches!(decoded.as_str(), "." | "..") {
                return Err(
                    "Сегменты текущего и родительского каталога в content URL запрещены."
                        .to_string(),
                );
            }
        }
    }
    for segment in url.path_segments().into_iter().flatten() {
        let decoded = decoded_segment(segment)?;
        if decoded == ".." {
            return Err("Переход к родительскому каталогу в content URL запрещён.".to_string());
        }
    }
    Ok(url)
}

pub async fn load_file(
    path: &Path,
    token: &CancellationToken,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    if token.is_cancelled() {
        return Err("Запрос субтитров отменён.".to_string());
    }
    let max_bytes = max_bytes.min(MAX_SUBTITLE_BYTES);
    let metadata = tokio::fs::metadata(path)
        .await
        .map_err(|_| "Не удалось открыть локальные субтитры.".to_string())?;
    if !metadata.is_file() || metadata.len() > max_bytes as u64 {
        return Err("Слишком большой объём субтитров или неверный тип файла.".to_string());
    }
    let mut file = tokio::fs::File::open(path)
        .await
        .map_err(|_| "Не удалось открыть локальные субтитры.".to_string())?;
    let metadata = file
        .metadata()
        .await
        .map_err(|_| "Не удалось прочитать метаданные субтитров.".to_string())?;
    if !metadata.is_file() || metadata.len() > max_bytes as u64 {
        return Err("Слишком большой объём субтитров или неверный тип файла.".to_string());
    }
    let mut output = Vec::with_capacity(metadata.len() as usize);
    let read = async {
        (&mut file)
            .take(max_bytes as u64 + 1)
            .read_to_end(&mut output)
            .await
            .map_err(|_| "Не удалось прочитать локальные субтитры.".to_string())?;
        if output.len() > max_bytes {
            return Err("Слишком большой объём субтитров.".to_string());
        }
        Ok::<(), String>(())
    };
    tokio::select! {
        biased;
        _ = token.cancelled() => Err("Запрос субтитров отменён.".to_string()),
        _ = sleep_until(Instant::now() + Duration::from_secs(15)) => Err("Субтитры не загрузились вовремя.".to_string()),
        result = read => result,
    }?;
    Ok(output)
}

fn request_method(value: &str) -> Result<reqwest::Method, String> {
    if value.len() > 16 {
        return Err("Некорректный HTTP-метод.".to_string());
    }
    match value.to_ascii_uppercase().as_str() {
        "GET" => Ok(reqwest::Method::GET),
        "HEAD" => Ok(reqwest::Method::HEAD),
        "OPTIONS" => Ok(reqwest::Method::OPTIONS),
        _ => Err("Сетевой helper поддерживает только GET, HEAD и OPTIONS.".to_string()),
    }
}

fn request_headers(request: &NetworkRequest) -> Result<reqwest::header::HeaderMap, String> {
    const ALLOWED: &[&str] = &[
        "accept",
        "accept-encoding",
        "authorization",
        "if-range",
        "origin",
        "range",
        "access-control-request-method",
        "access-control-request-headers",
        "x-requested-with",
    ];
    if request.headers.len() > MAX_REQUEST_HEADERS {
        return Err("Слишком много HTTP-заголовков.".to_string());
    }
    let mut headers = reqwest::header::HeaderMap::new();
    let mut names = HashSet::new();
    let mut header_bytes = 0usize;
    for (name, value) in &request.headers {
        header_bytes = header_bytes
            .saturating_add(name.len())
            .saturating_add(value.len());
        if header_bytes > MAX_REQUEST_HEADER_BYTES {
            return Err("Слишком большой объём HTTP-заголовков.".to_string());
        }
        let lower = name.to_ascii_lowercase();
        if !names.insert(lower.clone()) {
            return Err("HTTP-заголовок задан дважды.".to_string());
        }
        if !ALLOWED.contains(&lower.as_str()) {
            return Err("HTTP-заголовок не разрешён сетевым helper.".to_string());
        }
        let name = reqwest::header::HeaderName::from_bytes(lower.as_bytes())
            .map_err(|_| "Некорректное имя HTTP-заголовка.".to_string())?;
        let value = reqwest::header::HeaderValue::from_str(value)
            .map_err(|_| "Некорректное значение HTTP-заголовка.".to_string())?;
        headers.insert(name, value);
    }
    if request.range.is_some() && headers.contains_key(reqwest::header::RANGE) {
        return Err("Range задан дважды.".to_string());
    }
    if !headers.contains_key(reqwest::header::ACCEPT_ENCODING) {
        headers.insert(
            reqwest::header::ACCEPT_ENCODING,
            reqwest::header::HeaderValue::from_static("identity"),
        );
    }
    if let Some(range) = &request.range {
        if range.end.is_some_and(|end| end < range.start) {
            return Err("Некорректный диапазон байтов.".to_string());
        }
        let value = match range.end {
            Some(end) => format!("bytes={}-{}", range.start, end),
            None => format!("bytes={}-", range.start),
        };
        headers.insert(
            reqwest::header::RANGE,
            reqwest::header::HeaderValue::from_str(&value)
                .map_err(|_| "Некорректный диапазон байтов.".to_string())?,
        );
    }
    Ok(headers)
}

fn response_headers(response: &reqwest::Response) -> HashMap<String, String> {
    response
        .headers()
        .iter()
        .filter(|(name, _)| {
            matches!(
                name.as_str(),
                "content-type"
                    | "content-length"
                    | "content-range"
                    | "accept-ranges"
                    | "last-modified"
                    | "etag"
                    | "cache-control"
                    | "expires"
                    | "vary"
                    | "access-control-allow-origin"
                    | "access-control-allow-methods"
                    | "access-control-allow-headers"
                    | "access-control-allow-credentials"
                    | "access-control-allow-private-network"
                    | "access-control-max-age"
                    | "access-control-expose-headers"
            )
        })
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|value| (name.as_str().to_ascii_lowercase(), value.to_string()))
        })
        .collect()
}

fn cors_response(url: &Url) -> NetworkResponse {
    let mut headers = HashMap::new();
    headers.insert("access-control-allow-origin".to_string(), "*".to_string());
    headers.insert(
        "access-control-allow-methods".to_string(),
        "GET, HEAD, OPTIONS".to_string(),
    );
    headers.insert(
        "access-control-allow-headers".to_string(),
        "Accept, Authorization, Content-Type, Range, If-Range, Origin, X-Requested-With, Access-Control-Request-Method, Access-Control-Request-Headers".to_string(),
    );
    headers.insert("access-control-max-age".to_string(), "86400".to_string());
    headers.insert("content-length".to_string(), "0".to_string());
    NetworkResponse {
        status: 200,
        headers,
        body: Vec::new(),
        url: url.to_string(),
    }
}

fn client_for(target: &Target) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .user_agent("LampaSubtitles/1.0");
    if let Some(address) = target.address {
        // Pin the validated DNS answer so a second resolver lookup cannot
        // rebind the hostname to a loopback or metadata address.
        builder = builder.resolve(&target.host, address);
    }
    builder
        .build()
        .map_err(|_| "Не удалось создать HTTP-клиент.".to_string())
}

fn validate_range_response(response: &reqwest::Response, range: &ByteRange) -> Result<(), String> {
    if response.status() != reqwest::StatusCode::PARTIAL_CONTENT {
        return Err("Сервер не поддерживает Range для этого ресурса.".to_string());
    }
    let content_range = response
        .headers()
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| "Ответ Range не содержит Content-Range.".to_string())?;
    let bytes = content_range
        .strip_prefix("bytes ")
        .ok_or_else(|| "Некорректный Content-Range.".to_string())?;
    let (start, remainder) = bytes
        .split_once('-')
        .ok_or_else(|| "Некорректный Content-Range.".to_string())?;
    let (end, total) = remainder
        .split_once('/')
        .ok_or_else(|| "Некорректный Content-Range.".to_string())?;
    let start = start
        .parse::<u64>()
        .map_err(|_| "Некорректный Content-Range.".to_string())?;
    let end = end
        .parse::<u64>()
        .map_err(|_| "Некорректный Content-Range.".to_string())?;
    if start != range.start || end < start {
        return Err("Сервер вернул неверный диапазон Range.".to_string());
    }
    if range.end.is_some_and(|requested| end > requested) {
        return Err("Сервер вернул Range больше запрошенного.".to_string());
    }
    if total != "*" {
        let total = total
            .parse::<u64>()
            .map_err(|_| "Некорректный Content-Range.".to_string())?;
        if total <= end {
            return Err("Некорректный общий размер Content-Range.".to_string());
        }
    }
    if let Some(length) = response.content_length() {
        if length != end.saturating_sub(start).saturating_add(1) {
            return Err("Content-Length не совпадает с Content-Range.".to_string());
        }
    }
    Ok(())
}

async fn read_response_body(
    mut response: reqwest::Response,
    token: &CancellationToken,
    deadline: Instant,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    if let Some(length) = response.content_length() {
        if length > max_bytes as u64 {
            return Err("Слишком большой объём субтитров.".to_string());
        }
    }
    if let Some(encoding) = response.headers().get(reqwest::header::CONTENT_ENCODING) {
        if !encoding
            .to_str()
            .is_ok_and(|value| value.eq_ignore_ascii_case("identity"))
        {
            return Err("Сжатые ответы не поддерживаются субтитрным helper.".to_string());
        }
    }
    let mut output = Vec::new();
    loop {
        let chunk = tokio::select! {
            biased;
            _ = token.cancelled() => return Err("Запрос субтитров отменён.".to_string()),
            _ = sleep_until(deadline) => return Err("Субтитры не загрузились вовремя.".to_string()),
            chunk = response.chunk() => chunk.map_err(|_| "Ошибка чтения ответа сервера.".to_string())?,
        };
        let Some(chunk) = chunk else { break };
        if output.len().saturating_add(chunk.len()) > max_bytes {
            return Err("Слишком большой объём субтитров.".to_string());
        }
        output.extend_from_slice(&chunk);
    }
    Ok(output)
}

pub(crate) struct OpenResponse {
    pub response: reqwest::Response,
    pub deadline: Instant,
    pub head: bool,
}

enum Dispatch {
    Open(OpenResponse),
    Cors(NetworkResponse),
}

async fn dispatch_cancellable(
    mut request: NetworkRequest,
    policy: &NetworkPolicy,
    token: &CancellationToken,
) -> Result<Dispatch, String> {
    if request.method.len() > 16 {
        return Err("Некорректный HTTP-метод.".to_string());
    }
    request.method = request.method.to_ascii_uppercase();
    let method = request_method(&request.method)?;
    let timeout_ms = request
        .timeout_ms
        .unwrap_or(MAX_HEADER_TIMEOUT_MS)
        .clamp(100, MAX_TOTAL_TIMEOUT_MS);
    let timeout = Duration::from_millis(timeout_ms);
    let deadline = Instant::now() + timeout;
    let mut headers = request_headers(&request)?;
    let mut redirects = 0usize;
    let mut current_url = parse_http_url(&request.url)?;

    loop {
        if token.is_cancelled() {
            return Err("Запрос субтитров отменён.".to_string());
        }
        let host = current_url
            .host_str()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let port = current_url.port_or_known_default().unwrap_or_default();
        if request.cors_reply
            && method == reqwest::Method::OPTIONS
            && (policy.cors_allowlist.contains(&host)
                || policy.cors_allowlist.contains(&host_port(&host, port)))
        {
            return Ok(Dispatch::Cors(cors_response(&current_url)));
        }
        let target = tokio::select! {
            biased;
            _ = token.cancelled() => return Err("Запрос субтитров отменён.".to_string()),
            _ = sleep_until(deadline) => return Err("Субтитры не загрузились вовремя.".to_string()),
            target = resolve_target(current_url.as_str(), policy) => target?,
        };
        let client = client_for(&target)?;
        let builder = client
            .request(method.clone(), target.url.clone())
            .headers(headers.clone());
        let send = async {
            tokio::select! {
                biased;
                _ = token.cancelled() => Err("Запрос субтитров отменён.".to_string()),
                _ = sleep_until(deadline) => Err("Субтитры не загрузились вовремя.".to_string()),
                response = builder.send() => response.map_err(|_| "Не удалось получить ответ сервера субтитров.".to_string()),
            }
        };
        let response = send.await?;
        let status = response.status();
        let response_url = response.url().clone();
        if status.is_redirection() {
            if let Some(location) = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
            {
                if redirects >= MAX_REDIRECTS {
                    return Err("Слишком много HTTP-перенаправлений.".to_string());
                }
                if location.len() > 16_384 {
                    return Err("Некорректный HTTP-редирект.".to_string());
                }
                let next = Url::join(&response_url, location)
                    .map_err(|_| "Некорректный HTTP-редирект.".to_string())?;
                if !matches!(next.scheme(), "http" | "https") {
                    return Err("Редирект на неподдерживаемую схему запрещён.".to_string());
                }
                if next.origin() != response_url.origin() {
                    headers.remove(reqwest::header::AUTHORIZATION);
                    headers.remove(reqwest::header::RANGE);
                    headers.remove(reqwest::header::IF_RANGE);
                    request.range = None;
                }
                current_url = next;
                redirects += 1;
                continue;
            }
        }
        if request.range.is_some() {
            validate_range_response(&response, request.range.as_ref().unwrap())?;
        }
        return Ok(Dispatch::Open(OpenResponse {
            response,
            deadline,
            head: method == reqwest::Method::HEAD,
        }));
    }
}

pub async fn fetch_cancellable(
    request: NetworkRequest,
    policy: &NetworkPolicy,
    token: &CancellationToken,
) -> Result<NetworkResponse, String> {
    let max_bytes = request
        .max_bytes
        .unwrap_or(MAX_SUBTITLE_BYTES)
        .clamp(1, MAX_SUBTITLE_BYTES);
    match dispatch_cancellable(request, policy, token).await? {
        Dispatch::Cors(response) => Ok(response),
        Dispatch::Open(open) => {
            let OpenResponse {
                response,
                deadline,
                head,
            } = open;
            let status = response.status();
            let headers = response_headers(&response);
            let url = response.url().to_string();
            let body = if head {
                Vec::new()
            } else {
                read_response_body(response, token, deadline, max_bytes).await?
            };
            Ok(NetworkResponse {
                status: status.as_u16(),
                headers,
                body,
                url,
            })
        }
    }
}

pub(crate) async fn open_stream_cancellable(
    request: NetworkRequest,
    policy: &NetworkPolicy,
    token: &CancellationToken,
) -> Result<OpenResponse, String> {
    match dispatch_cancellable(request, policy, token).await? {
        Dispatch::Open(response) => Ok(response),
        Dispatch::Cors(_) => Err("OPTIONS не поддерживается медиа-потоком.".to_string()),
    }
}

pub(crate) async fn detect_matroska_url(
    url: &str,
    token: &CancellationToken,
    policy: &NetworkPolicy,
) -> Result<bool, String> {
    let mut request = NetworkRequest::get(url);
    request.timeout_ms = Some(15_000);
    let OpenResponse {
        mut response,
        deadline,
        ..
    } = open_stream_cancellable(request, policy, token).await?;
    if !response.status().is_success() {
        return Err(format!(
            "Сервер субтитров вернул HTTP {}.",
            response.status().as_u16()
        ));
    }
    if response
        .headers()
        .get(reqwest::header::CONTENT_ENCODING)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| !value.eq_ignore_ascii_case("identity"))
    {
        return Err("Сжатые ответы не поддерживаются субтитрным helper.".to_string());
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if content_type.contains("matroska") || content_type.contains("webm") {
        return Ok(true);
    }
    if content_type.starts_with("text/")
        || content_type.contains("subrip")
        || content_type.contains("x-ssa")
        || content_type.contains("vtt")
    {
        return Ok(false);
    }
    let mut prefix = Vec::with_capacity(4);
    while prefix.len() < 4 {
        let chunk = tokio::select! {
            biased;
            _ = token.cancelled() => return Err("Запрос субтитров отменён.".to_string()),
            _ = sleep_until(deadline) => return Err("Субтитры не загрузились вовремя.".to_string()),
            chunk = response.chunk() => chunk.map_err(|_| "Ошибка чтения ответа сервера.".to_string())?,
        };
        let Some(chunk) = chunk else { break };
        prefix.extend_from_slice(&chunk[..chunk.len().min(4 - prefix.len())]);
    }
    Ok(prefix.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]))
}

pub async fn fetch(
    request: NetworkRequest,
    policy: &NetworkPolicy,
) -> Result<NetworkResponse, String> {
    fetch_cancellable(request, policy, &CancellationToken::new()).await
}

pub async fn load_http(
    url: &str,
    token: &CancellationToken,
    policy: &NetworkPolicy,
) -> Result<FetchedResource, String> {
    let response = fetch_cancellable(NetworkRequest::get(url), policy, token).await?;
    if !matches!(response.status, 200 | 206) {
        return Err(format!("Сервер субтитров вернул HTTP {}.", response.status));
    }
    let content_type = response
        .headers
        .get("content-type")
        .map(|value| value.to_ascii_lowercase())
        .unwrap_or_default();
    if content_type.contains("matroska") || content_type.contains("webm") {
        return Err("Этот URL указывает на контейнер MKV, а не текстовые субтитры.".to_string());
    }
    Ok(FetchedResource {
        url: response.url,
        headers: response.headers,
        body: response.body,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;

    #[test]
    fn configured_torrserver_port_is_allowed_without_exposing_other_local_services() {
        let policy = NetworkPolicy::media_with_port(Some(9100));
        assert!(validate_address("127.0.0.1".parse().unwrap(), "127.0.0.1", 9100, &policy).is_ok());
        assert!(
            validate_address("127.0.0.1".parse().unwrap(), "127.0.0.1", 9001, &policy).is_err()
        );
        assert!(
            validate_address("192.168.1.2".parse().unwrap(), "192.168.1.2", 9100, &policy).is_err()
        );
        assert!(validate_address("127.0.0.1".parse().unwrap(), "127.0.0.1", 8090, &policy).is_ok());
    }

    async fn read_request(socket: &mut tokio::net::TcpStream) -> String {
        let mut request = Vec::new();
        let mut buffer = [0u8; 2048];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            let count = socket.read(&mut buffer).await.unwrap();
            assert!(count > 0);
            request.extend_from_slice(&buffer[..count]);
        }
        String::from_utf8(request).unwrap()
    }

    #[tokio::test]
    async fn cancellation_wakes_child_tokens_without_completing_early() {
        let parent = CancellationToken::new();
        let child = parent.child_token();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), child.cancelled())
                .await
                .is_err()
        );
        parent.cancel();
        tokio::time::timeout(Duration::from_secs(1), child.cancelled())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn url_validation_blocks_ssrf_targets_and_credentials() {
        assert!(validate_http_url("https://93.184.216.34/sub.srt")
            .await
            .is_ok());
        for value in [
            "file:///C:/private.srt",
            "http://127.0.0.1:8080/sub.srt",
            "http://169.254.169.254/latest/meta-data",
            "http://10.0.0.2/sub.srt",
            "http://[::1]:8090/sub.srt",
            "http://user:password@example.org/sub.srt",
            "http://example.org/sub.srt\nHeader: injected",
        ] {
            assert!(
                validate_http_url(value).await.is_err(),
                "must reject {value}"
            );
        }
        let mut media = NetworkPolicy::public();
        media.loopback_ports.insert(8090);
        assert!(
            validate_http_url_with_policy("http://127.0.0.1:8090/stream/movie.srt", &media)
                .await
                .is_ok()
        );
        assert!(
            validate_http_url_with_policy("http://127.0.0.1:8080/private", &media)
                .await
                .is_err()
        );
    }

    #[test]
    fn ipv4_embedded_ipv6_and_content_uris_are_validated_without_path_confusion() {
        for value in [
            "::127.0.0.1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "64:ff9b::a9fe:a9fe",
        ] {
            assert!(!public_ip(value.parse().unwrap()), "must reject {value}");
        }
        assert!(public_ip("2606:4700:4700::1111".parse().unwrap()));
        let valid = validate_content_url("content://media.external.file/subtitle/42").unwrap();
        assert_eq!(valid.scheme(), "content");
        for value in [
            "content:///missing-authority",
            "content://authority/",
            "content://user:password@authority/item",
            "content://authority:80/item",
            "content://authority/item?token=secret",
            "content://authority/a%2fb",
            "content://authority/%2e%2e/item",
            "file:///C:/private.srt",
        ] {
            assert!(validate_content_url(value).is_err(), "must reject {value}");
        }
    }

    #[test]
    fn request_headers_are_allowlisted_bounded_and_never_echo_values() {
        let mut request = NetworkRequest::get("https://example.org/sub.srt");
        request
            .headers
            .insert("authorization".to_string(), "Bearer top-secret".to_string());
        request_headers(&request).unwrap();
        request
            .headers
            .insert("cookie".to_string(), "session=top-secret".to_string());
        let error = request_headers(&request).unwrap_err();
        assert!(!error.contains("top-secret"));
        request.headers.remove("cookie");
        request
            .headers
            .insert("range".to_string(), "bytes=0-1".to_string());
        request.range = Some(ByteRange {
            start: 0,
            end: Some(1),
        });
        assert!(request_headers(&request).is_err());
        request.range = None;
        request
            .headers
            .insert("accept".to_string(), "text/plain".to_string());
        request
            .headers
            .insert("Accept".to_string(), "text/vtt".to_string());
        assert!(request_headers(&request).is_err());
        request.headers.remove("Accept");
        request
            .headers
            .insert("accept".to_string(), "x".repeat(MAX_REQUEST_HEADER_BYTES));
        assert!(request_headers(&request).is_err());
    }

    #[tokio::test]
    async fn local_file_loading_enforces_limits_and_pre_cancellation() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("subtitle.srt");
        std::fs::write(&path, b"small").unwrap();
        let token = CancellationToken::new();
        assert_eq!(load_file(&path, &token, 5).await.unwrap(), b"small");
        assert!(load_file(&path, &token, 4).await.is_err());
        assert!(load_file(&path, &token, usize::MAX).await.unwrap() == b"small");
        token.cancel();
        assert!(load_file(&path, &token, 5)
            .await
            .unwrap_err()
            .contains("отменён"));
    }

    #[test]
    fn file_urls_reject_traversal_and_enforce_optional_root() {
        let directory = tempdir().unwrap();
        let allowed = directory.path().join("allowed");
        std::fs::create_dir(&allowed).unwrap();
        let inside = allowed.join("inside.srt");
        let outside = directory.path().join("outside.srt");
        std::fs::write(&inside, "1\n00:00:01,000 --> 00:00:02,000\nInside").unwrap();
        std::fs::write(&outside, "1\n00:00:01,000 --> 00:00:02,000\nOutside").unwrap();
        let inside_url = Url::from_file_path(&inside).unwrap().to_string();
        assert!(validate_file_url_in_root(&inside_url, &["srt"], Some(&allowed)).is_ok());
        let outside_url = Url::from_file_path(&outside).unwrap().to_string();
        assert!(validate_file_url_in_root(&outside_url, &["srt"], Some(&allowed)).is_err());
        let traversal = inside_url.replace("inside.srt", "nested/%2e%2e/inside.srt");
        assert!(validate_file_url(&traversal, &["srt"]).is_err());
    }

    #[tokio::test]
    async fn cancellation_aborts_an_in_flight_request() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (accepted_tx, accepted_rx) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.unwrap();
            let _ = accepted_tx.send(());
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        let policy = NetworkPolicy::public().with_allowed_host(format!("127.0.0.1:{port}"));
        let token = CancellationToken::new();
        let request_token = token.clone();
        let request = tokio::spawn(async move {
            fetch_cancellable(
                NetworkRequest::get(format!("http://127.0.0.1:{port}/wait")),
                &policy,
                &request_token,
            )
            .await
        });
        accepted_rx.await.unwrap();
        token.cancel();
        let result = tokio::time::timeout(Duration::from_secs(2), request)
            .await
            .unwrap()
            .unwrap();
        assert!(result.unwrap_err().contains("отменён"));
        server.abort();
    }

    #[tokio::test]
    async fn range_requires_a_matching_partial_response() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = [0u8; 2048];
            let _ = socket.read(&mut buffer).await.unwrap();
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfull")
                .await
                .unwrap();
        });
        let policy = NetworkPolicy::public().with_allowed_host(format!("127.0.0.1:{port}"));
        let error = fetch(
            NetworkRequest::range(format!("http://127.0.0.1:{port}/video"), 1, Some(2)),
            &policy,
        )
        .await
        .unwrap_err();
        assert!(error.contains("Range"));
        server.abort();
    }

    #[tokio::test]
    async fn cross_origin_redirects_strip_credentials_and_ranges() {
        let first_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let second_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let first_port = first_listener.local_addr().unwrap().port();
        let second_port = second_listener.local_addr().unwrap().port();
        let (first_tx, first_rx) = oneshot::channel();
        let (second_tx, second_rx) = oneshot::channel();
        let first = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let (mut socket, _) = first_listener.accept().await.unwrap();
            first_tx.send(read_request(&mut socket).await).unwrap();
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{second_port}/next\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        });
        let second = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let (mut socket, _) = second_listener.accept().await.unwrap();
            second_tx.send(read_request(&mut socket).await).unwrap();
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nSet-Cookie: session=top-secret\r\nX-Api-Key: top-secret\r\nConnection: close\r\n\r\nok",
                )
                .await
                .unwrap();
        });
        let policy = NetworkPolicy::public()
            .with_allowed_host(format!("127.0.0.1:{first_port}"))
            .with_allowed_host(format!("127.0.0.1:{second_port}"));
        let mut request =
            NetworkRequest::range(format!("http://127.0.0.1:{first_port}/start"), 0, Some(1));
        request
            .headers
            .insert("authorization".to_string(), "Bearer top-secret".to_string());
        request
            .headers
            .insert("if-range".to_string(), "\"etag\"".to_string());
        let response = fetch(request, &policy).await.unwrap();
        assert_eq!(response.body, b"ok");
        assert!(!response.headers.contains_key("set-cookie"));
        assert!(!response.headers.contains_key("x-api-key"));
        let initial = first_rx.await.unwrap().to_ascii_lowercase();
        assert!(initial.contains("authorization: bearer top-secret"));
        assert!(initial.contains("range: bytes=0-1"));
        let redirected = second_rx.await.unwrap().to_ascii_lowercase();
        assert!(!redirected.contains("authorization:"));
        assert!(!redirected.contains("range:"));
        assert!(!redirected.contains("if-range:"));
        first.abort();
        second.abort();
    }

    #[tokio::test]
    async fn response_limit_and_body_timeout_are_enforced() {
        let large_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let large_port = large_listener.local_addr().unwrap().port();
        let large = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let (mut socket, _) = large_listener.accept().await.unwrap();
            read_request(&mut socket).await;
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\n123456",
                )
                .await
                .unwrap();
        });
        let policy = NetworkPolicy::public().with_allowed_host(format!("127.0.0.1:{large_port}"));
        let mut request = NetworkRequest::get(format!("http://127.0.0.1:{large_port}/large"));
        request.max_bytes = Some(5);
        assert!(fetch(request, &policy)
            .await
            .unwrap_err()
            .contains("большой"));
        large.abort();

        let stalled_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stalled_port = stalled_listener.local_addr().unwrap().port();
        let stalled = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let (mut socket, _) = stalled_listener.accept().await.unwrap();
            read_request(&mut socket).await;
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\n1")
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        let policy = NetworkPolicy::public().with_allowed_host(format!("127.0.0.1:{stalled_port}"));
        let mut request = NetworkRequest::get(format!("http://127.0.0.1:{stalled_port}/stall"));
        request.timeout_ms = Some(100);
        let started = std::time::Instant::now();
        assert!(fetch(request, &policy)
            .await
            .unwrap_err()
            .contains("вовремя"));
        assert!(started.elapsed() < Duration::from_secs(2));
        stalled.abort();
    }

    #[tokio::test]
    async fn cors_reply_is_limited_to_explicit_allowlist() {
        let denied = NetworkPolicy::public();
        assert!(!denied.cors_allowlist.contains("127.0.0.1:3999"));
        let allowed = denied.with_cors_allowlist("127.0.0.1:3999");
        assert!(allowed.cors_allowlist.contains("127.0.0.1:3999"));
        let mut request = NetworkRequest::options("http://127.0.0.1:3999/");
        request.cors_reply = true;
        let response = fetch(request, &allowed).await.unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.headers["access-control-allow-origin"], "*");
    }

    #[tokio::test]
    async fn redirects_are_bounded() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            for _ in 0..8 {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buffer = [0u8; 2048];
                let _ = socket.read(&mut buffer).await.unwrap();
                socket
                    .write_all(b"HTTP/1.1 302 Found\r\nLocation: /again\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await
                    .unwrap();
            }
        });
        let policy = NetworkPolicy::public().with_allowed_host(format!("127.0.0.1:{port}"));
        let error = fetch(
            NetworkRequest::head(format!("http://127.0.0.1:{port}/start")),
            &policy,
        )
        .await
        .unwrap_err();
        assert!(error.contains("перенаправлений"));
        server.abort();
    }

    #[tokio::test]
    async fn head_requests_return_metadata_without_waiting_for_a_body() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (request_tx, request_rx) = oneshot::channel();
        let server = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let (mut socket, _) = listener.accept().await.unwrap();
            request_tx.send(read_request(&mut socket).await).unwrap();
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 99\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
        });
        let policy = NetworkPolicy::public().with_allowed_host(format!("127.0.0.1:{port}"));
        let response = fetch(
            NetworkRequest::head(format!("http://127.0.0.1:{port}/video")),
            &policy,
        )
        .await
        .unwrap();
        assert!(response.body.is_empty());
        assert_eq!(response.headers["content-length"], "99");
        assert!(request_rx.await.unwrap().starts_with("HEAD /video "));
        server.abort();
    }

    #[tokio::test]
    async fn partial_response_validation_rejects_wrong_bounds_and_lengths() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let replies = [
            b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 2-4/10\r\nContent-Length: 3\r\nConnection: close\r\n\r\ncde".as_slice(),
            b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 1-3/10\r\nContent-Length: 3\r\nConnection: close\r\n\r\nbcd".as_slice(),
            b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 2-5/10\r\nContent-Length: 4\r\nConnection: close\r\n\r\ncdef".as_slice(),
            b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 2-4/4\r\nContent-Length: 3\r\nConnection: close\r\n\r\ncde".as_slice(),
            b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 2-4/10\r\nContent-Length: 2\r\nConnection: close\r\n\r\ncd".as_slice(),
            b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 2-4/10\r\nContent-Length: 3\r\nConnection: close\r\n\r\ncde".as_slice(),
        ];
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            for reply in replies {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buffer = [0u8; 2048];
                let _ = socket.read(&mut buffer).await;
                let _ = socket.write_all(reply).await;
            }
        });
        let policy = NetworkPolicy::public().with_allowed_host(format!("127.0.0.1:{port}"));
        for (index, end) in [Some(4), Some(4), Some(4), Some(4), Some(4), None]
            .into_iter()
            .enumerate()
        {
            let result = fetch(
                NetworkRequest::range(format!("http://127.0.0.1:{port}/video"), 2, end),
                &policy,
            )
            .await;
            if index == 0 || index == 5 {
                assert_eq!(result.unwrap().body, b"cde");
            } else {
                assert!(result.is_err(), "malformed reply {index} was accepted");
            }
        }
        server.abort();
    }

    #[tokio::test]
    async fn cancellation_interrupts_a_stalled_response_body() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (sent_tx, sent_rx) = oneshot::channel();
        let server = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let (mut socket, _) = listener.accept().await.unwrap();
            read_request(&mut socket).await;
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\n1")
                .await
                .unwrap();
            sent_tx.send(()).unwrap();
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        let policy = NetworkPolicy::public().with_allowed_host(format!("127.0.0.1:{port}"));
        let token = CancellationToken::new();
        let request_token = token.clone();
        let request = tokio::spawn(async move {
            fetch_cancellable(
                NetworkRequest::get(format!("http://127.0.0.1:{port}/stalled-body")),
                &policy,
                &request_token,
            )
            .await
        });
        sent_rx.await.unwrap();
        token.cancel();
        let result = tokio::time::timeout(Duration::from_secs(2), request)
            .await
            .unwrap()
            .unwrap();
        assert!(result.unwrap_err().contains("отменён"));
        server.abort();
    }

    #[test]
    fn file_urls_reject_unc_queries_fragments_and_encoded_separators() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("subtitle.srt");
        std::fs::write(&path, b"text").unwrap();
        let valid = Url::from_file_path(&path).unwrap().to_string();
        for invalid in [
            "file://server/share/subtitle.srt".to_string(),
            format!("{valid}?token=secret"),
            format!("{valid}#fragment"),
            valid.replace("subtitle.srt", "nested%2fsubtitle.srt"),
            valid.replace("subtitle.srt", "nested%5csubtitle.srt"),
        ] {
            assert!(
                validate_file_url(&invalid, &["srt"]).is_err(),
                "must reject {invalid}"
            );
        }
    }

    #[tokio::test]
    async fn cors_preflight_without_an_allowlist_reaches_the_upstream() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (request_tx, request_rx) = oneshot::channel();
        let server = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let (mut socket, _) = listener.accept().await.unwrap();
            request_tx.send(read_request(&mut socket).await).unwrap();
            socket
                .write_all(
                    b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
        });
        let policy = NetworkPolicy::public().with_allowed_host(format!("127.0.0.1:{port}"));
        let mut request = NetworkRequest::options(format!("http://127.0.0.1:{port}/"));
        request.cors_reply = true;
        let response = fetch(request, &policy).await.unwrap();
        assert_eq!(response.status, 204);
        assert!(request_rx.await.unwrap().starts_with("OPTIONS / "));
        server.abort();
    }

    #[tokio::test]
    async fn redirect_targets_are_revalidated_against_ssrf_policy() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = [0u8; 2048];
            let _ = socket.read(&mut buffer).await.unwrap();
            socket
                .write_all(b"HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest/meta-data\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
        });
        let policy = NetworkPolicy::public().with_allowed_host(format!("127.0.0.1:{port}"));
        let error = fetch(
            NetworkRequest::get(format!("http://127.0.0.1:{port}/start")),
            &policy,
        )
        .await
        .unwrap_err();
        assert!(error.contains("запрещён"));
        server.abort();
    }
}
