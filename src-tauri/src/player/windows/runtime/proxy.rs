//! A short-lived, loopback-only HTTP transport for native URL sources.
//!
//! libmpv URL sources receive the original URL through this proxy so arbitrary
//! request headers can be attached. HLS and DASH manifests are rewritten so
//! their segments, keys and nested playlists also travel through the proxy
//! instead of bypassing it. It authenticates local callers with a random path
//! token. Redirects are resolved internally; credentials are scoped to the
//! current origin and never exposed to the local player.

use super::super::protocol::{self, HttpHeaders};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
#[cfg(test)]
use reqwest::header::CONTENT_LENGTH;
use reqwest::header::{
    HeaderMap, HeaderName, HeaderValue, ACCEPT_ENCODING, AUTHORIZATION, CACHE_CONTROL, CONTENT_RANGE,
    CONTENT_TYPE, COOKIE, DATE, ETAG, EXPIRES, LAST_MODIFIED, LOCATION, RANGE, USER_AGENT,
};
use reqwest::{redirect::Policy, Client, Method, StatusCode};
use std::net::TcpListener as StdTcpListener;
#[cfg(test)]
use std::net::TcpStream as StdTcpStream;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
#[cfg(test)]
use std::thread::JoinHandle;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, Semaphore};
use tokio::time::timeout;
use url::Url;

// A single HLS/DASH rendition can keep a playlist refresh, several segments and
// a key request in flight at once, so the ceiling is well above one stream.
const MAX_CONNECTIONS: usize = 32;
const MAX_REQUEST_HEADERS: usize = 64;
const MAX_REQUEST_HEADER_BYTES: usize = 32 * 1024;
const MAX_REDIRECTS: usize = 10;
// HLS/DASH manifests are rewritten in memory so every child request (segments,
// keys, init sections, variant playlists) travels through this proxy and keeps
// the caller's headers. A playlist is a few kilobytes; anything larger is
// treated as opaque media and streamed untouched.
const MAX_MANIFEST_BYTES: usize = 4 * 1024 * 1024;
const MANIFEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_ABSOLUTE_TARGET_BYTES: usize = 8 * 1024;
const ABSOLUTE_ROUTE: &str = "u";
const SOURCE_ROUTE: &str = "media";
const CLIENT_HEADER_TIMEOUT: Duration = Duration::from_secs(10);
// TorrServer can need substantially more time to acquire initial pieces.
const UPSTREAM_HEADER_TIMEOUT: Duration = Duration::from_secs(120);
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
const CLIENT_WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(5);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

pub struct HeaderProxy {
    url: String,
    stop: Option<watch::Sender<bool>>,
    done: Option<Receiver<()>>,
    levels: Arc<Mutex<Vec<(String, String)>>>,
}

impl HeaderProxy {
    pub fn start(upstream: Url, headers: &HttpHeaders) -> Result<Self, String> {
        if !matches!(upstream.scheme(), "http" | "https") {
            return Err("ERR_PLAY_HEADERS: the header proxy only supports HTTP(S) URLs".into());
        }
        if upstream.host_str().is_none()
            || !upstream.username().is_empty()
            || upstream.password().is_some()
        {
            return Err("ERR_PLAY_HEADERS: the header proxy requires a credential-free URL".into());
        }
        if headers.is_empty() {
            return Err("ERR_PLAY_HEADERS: the header proxy requires at least one header".into());
        }
        let headers = header_map(headers)?;
        let client = Client::builder()
            .redirect(Policy::none())
            .no_proxy()
            .connect_timeout(Duration::from_secs(8))
            .tcp_keepalive(Duration::from_secs(15))
            .build()
            .map_err(|error| format!("ERR_PLAY_HEADERS: cannot create HTTP transport: {error}"))?;
        let listener = StdTcpListener::bind("127.0.0.1:0")
            .map_err(|error| format!("ERR_PLAY_HEADERS: cannot bind loopback proxy: {error}"))?;
        listener.set_nonblocking(true).map_err(|error| {
            format!("ERR_PLAY_HEADERS: cannot configure loopback proxy: {error}")
        })?;
        let port = listener
            .local_addr()
            .map_err(|error| {
                format!("ERR_PLAY_HEADERS: cannot read loopback proxy address: {error}")
            })?
            .port();
        let token = random_token()?;
        let url = format!("http://127.0.0.1:{port}/{token}/{SOURCE_ROUTE}");
        let base = format!("http://127.0.0.1:{port}/{token}");
        let host = format!("127.0.0.1:{port}");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("ERR_PLAY_HEADERS: cannot start proxy runtime: {error}"))?;
        let levels: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let state = Arc::new(ProxyState {
            client,
            upstream,
            headers,
            token,
            base,
            host,
            connections: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
            levels: Arc::clone(&levels),
        });
        let (stop, mut stopped) = watch::channel(false);
        let (ready_tx, ready_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let thread_ready_tx = ready_tx.clone();
        let join = thread::Builder::new()
            .name("lampa-native-player-header-proxy".into())
            .spawn(move || {
                let result = (|| -> Result<(), String> {
                    let listener = {
                        let _entered = runtime.enter();
                        TcpListener::from_std(listener)
                            .map_err(|error| format!("cannot register loopback proxy: {error}"))?
                    };
                    thread_ready_tx
                        .send(Ok(()))
                        .map_err(|_| "native player stopped during proxy startup".to_string())?;
                    runtime.block_on(serve(listener, Arc::clone(&state), &mut stopped));
                    drop(runtime);
                    Ok(())
                })();
                drop(state);
                let _ = done_tx.send(());
                if let Err(error) = result {
                    let _ = ready_tx.send(Err(error.clone()));
                    tracing::warn!(%error, "native player header proxy stopped");
                }
            })
            .map_err(|error| format!("ERR_PLAY_HEADERS: cannot start proxy thread: {error}"))?;
        match ready_rx.recv_timeout(STARTUP_TIMEOUT) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                drop(join);
                let _ = stop.send(true);
                let _ = done_rx.recv_timeout(SHUTDOWN_TIMEOUT);
                return Err(error);
            }
            Err(RecvTimeoutError::Timeout) => {
                drop(join);
                let _ = stop.send(true);
                let _ = done_rx.recv_timeout(SHUTDOWN_TIMEOUT);
                return Err("ERR_PLAY_HEADERS: loopback proxy startup timed out".into());
            }
            Err(RecvTimeoutError::Disconnected) => {
                drop(join);
                let _ = stop.send(true);
                let _ = done_rx.recv_timeout(SHUTDOWN_TIMEOUT);
                return Err("ERR_PLAY_HEADERS: loopback proxy stopped during startup".into());
            }
        }
        drop(join);
        Ok(Self {
            url,
            stop: Some(stop),
            done: Some(done_rx),
            levels,
        })
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    /// HLS variant levels discovered in a master playlist as `(name, url)`.
    /// Names come from `NAME=` or `RESOLUTION=` attributes; URLs are the
    /// original child playlists so a new session can attach the same headers.
    pub fn hls_levels(&self) -> Vec<(String, String)> {
        self.levels
            .lock()
            .map(|levels| levels.clone())
            .unwrap_or_default()
    }
}

impl Drop for HeaderProxy {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(true);
        }
        if let Some(done) = self.done.take() {
            if done.recv_timeout(SHUTDOWN_TIMEOUT).is_err() {
                tracing::warn!("native player header proxy shutdown timed out");
            }
        }
    }
}

struct ProxyState {
    client: Client,
    upstream: Url,
    headers: HeaderMap,
    token: String,
    /// `http://127.0.0.1:<port>/<token>` — the prefix every rewritten manifest
    /// URI is built from.
    base: String,
    host: String,
    connections: Arc<Semaphore>,
    levels: Arc<Mutex<Vec<(String, String)>>>,
}

// reqwest's request builder decodes URL userinfo, removes it from the URL,
// and creates Basic authorization. Resolve each hop ourselves so no custom
// header (including arbitrary API keys) crosses an origin boundary.
fn request_url(state: &ProxyState, target: &Target) -> Result<Url, RequestError> {
    match target {
        Target::Source => Ok(state.upstream.clone()),
        Target::Relative(path) => {
            let url = state
                .upstream
                .join(path)
                .map_err(|_| RequestError::new(404, "Not Found"))?;
            if url.origin() != state.upstream.origin() {
                return Err(RequestError::new(404, "Not Found"));
            }
            Ok(url)
        }
        Target::Absolute(base, child) => {
            let url = if child.is_empty() {
                base.clone()
            } else {
                base.join(child)
                    .map_err(|_| RequestError::new(404, "Not Found"))?
            };
            if !matches!(url.scheme(), "http" | "https")
                || !allowed_remote(&state.upstream, base)
                || !allowed_remote(&state.upstream, &url)
            {
                return Err(RequestError::new(404, "Not Found"));
            }
            Ok(url)
        }
    }
}

// Credentials stay on the origin the caller started with: a manifest may point
// at a CDN, but it must not receive the session cookie or API key.
fn scoped_headers(state: &ProxyState, url: &Url) -> HeaderMap {
    let mut headers = state.headers.clone();
    if url.origin() != state.upstream.origin() {
        headers.remove(COOKIE);
        headers.remove(AUTHORIZATION);
    }
    headers
}

async fn upstream_response(
    state: &ProxyState,
    local: &LocalRequest,
) -> Result<reqwest::Response, RequestError> {
    let mut url = request_url(state, &local.target)?;
    let mut headers = scoped_headers(state, &url);
    for hop in 0..=MAX_REDIRECTS {
        let explicit_auth = !url.username().is_empty() || url.password().is_some();
        if explicit_auth {
            headers.remove(AUTHORIZATION);
        }
        let mut request = state
            .client
            .request(
                if local.head {
                    Method::HEAD
                } else {
                    Method::GET
                },
                url.clone(),
            )
            .build()
            .map_err(|_| RequestError::new(502, "Bad Gateway"))?;
        if explicit_auth {
            if !request.url().username().is_empty() || request.url().password().is_some() {
                return Err(RequestError::new(502, "Bad Gateway"));
            }
            let auth = request
                .headers()
                .get(AUTHORIZATION)
                .cloned()
                .ok_or_else(|| RequestError::new(502, "Bad Gateway"))?;
            headers.insert(AUTHORIZATION, auth);
        }
        request.headers_mut().extend(headers.clone());
        request
            .headers_mut()
            .insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
        if !request.headers().contains_key(USER_AGENT) {
            request.headers_mut().insert(
                USER_AGENT,
                HeaderValue::from_static("LampaDesktopNativePlayer/1.0"),
            );
        }
        for (name, value) in [
            (RANGE, &local.range),
            (reqwest::header::IF_RANGE, &local.if_range),
        ] {
            if let Some(value) = value {
                request.headers_mut().insert(
                    name,
                    HeaderValue::from_str(value)
                        .map_err(|_| RequestError::new(400, "Bad Request"))?,
                );
            }
        }
        let response = state.client.execute(request).await.map_err(|error| {
            tracing::warn!(
                connect = error.is_connect(),
                timeout = error.is_timeout(),
                "native media upstream request failed"
            );
            RequestError::new(502, "Bad Gateway")
        })?;
        let status = response.status();
        if !matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
            return Ok(response);
        }
        let next = response
            .headers()
            .get(LOCATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| response.url().join(v).ok())
            .ok_or_else(|| RequestError::new(502, "Bad Gateway"))?;
        if hop == MAX_REDIRECTS
            || !matches!(next.scheme(), "http" | "https")
            || next.host_str().is_none()
            || (url.scheme() == "https" && next.scheme() != "https")
        {
            return Err(RequestError::new(502, "Bad Gateway"));
        }
        let changed = next.origin() != url.origin();
        if changed {
            let ua = headers.get(USER_AGENT).cloned();
            headers.clear();
            if let Some(ua) = ua {
                headers.insert(USER_AGENT, ua);
            }
        }
        // Never send redirect-provided credentials over cleartext except to
        // loopback (local TorrServer and regression fixtures).
        if (!next.username().is_empty() || next.password().is_some())
            && next.scheme() != "https"
            && !matches!(next.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
        {
            return Err(RequestError::new(502, "Bad Gateway"));
        }
        tracing::debug!(
            status = status.as_u16(),
            cross_origin = changed,
            "native media redirect"
        );
        url = next;
    }
    Err(RequestError::new(502, "Bad Gateway"))
}

async fn serve(listener: TcpListener, state: Arc<ProxyState>, stopped: &mut watch::Receiver<bool>) {
    loop {
        tokio::select! {
            changed = stopped.changed() => {
                if changed.is_err() || *stopped.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                let Ok((socket, _)) = accepted else {
                    break;
                };
                let Ok(permit) = Arc::clone(&state.connections).try_acquire_owned() else {
                    continue;
                };
                let state = Arc::clone(&state);
                tokio::spawn(async move {
                    let _permit = permit;
                    if let Err(error) = handle_connection(socket, state).await {
                        tracing::debug!(status = error.status, "native player proxy rejected a request");
                    }
                });
            }
        }
    }
}

#[derive(Debug)]
struct RequestError {
    status: u16,
    message: &'static str,
}

impl RequestError {
    fn new(status: u16, message: &'static str) -> Self {
        Self { status, message }
    }
}

#[derive(Debug)]
enum Target {
    /// `/<token>/media` — the exact upstream URL passed at startup.
    Source,
    /// `/<token>/<path>` — a path reference resolved against the upstream URL,
    /// exactly as a player would resolve it against the original media URL.
    Relative(String),
    /// `/<token>/u/<base64url>` — an absolute URI taken from a rewritten
    /// manifest, or `/<token>/u/<base64url>/<path>` for its own relative
    /// children (DASH `BaseURL` plus `SegmentTemplate`).
    Absolute(Url, String),
}

#[derive(Debug)]
struct LocalRequest {
    head: bool,
    range: Option<String>,
    if_range: Option<String>,
    target: Target,
}

async fn handle_connection(
    mut socket: TcpStream,
    state: Arc<ProxyState>,
) -> Result<(), RequestError> {
    let request = match timeout(
        CLIENT_HEADER_TIMEOUT,
        read_request(&mut socket, &state.token, &state.host),
    )
    .await
    {
        Ok(Ok(request)) => request,
        Ok(Err(error)) => {
            let _ = write_error(&mut socket, error.status, error.message, false).await;
            return Err(error);
        }
        Err(_) => {
            let error = RequestError::new(408, "Request Timeout");
            let _ = write_error(&mut socket, error.status, error.message, false).await;
            return Err(error);
        }
    };
    let head_only = request.head;
    let response = match timeout(UPSTREAM_HEADER_TIMEOUT, upstream_response(&state, &request)).await
    {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => {
            let _ = write_error(&mut socket, error.status, error.message, head_only).await;
            return Err(error);
        }
        Err(_) => {
            let error = RequestError::new(504, "Gateway Timeout");
            let _ = write_error(&mut socket, error.status, error.message, head_only).await;
            return Err(error);
        }
    };
    let status = response.status();
    let url = response.url().clone();
    tracing::debug!(status = status.as_u16(), "native media upstream response");
    if !head_only && status.is_success() {
        if let Some(kind) = manifest_kind(&response, &url) {
            if let Some(length) = response.content_length() {
                if length <= MAX_MANIFEST_BYTES as u64 {
                    let headers = response.headers().clone();
                    let mut response = response;
                    let body = match timeout(
                        MANIFEST_TIMEOUT,
                        read_manifest_body(&mut response, MAX_MANIFEST_BYTES),
                    )
                    .await
                    {
                        Ok(Ok(body)) => body,
                        Ok(Err(error)) => {
                            let _ = write_error(&mut socket, error.status, error.message, false)
                                .await;
                            return Err(error);
                        }
                        Err(_) => {
                            let error = RequestError::new(504, "Gateway Timeout");
                            let _ = write_error(&mut socket, error.status, error.message, false)
                                .await;
                            return Err(error);
                        }
                    };
                    if let Ok(text) = std::str::from_utf8(&body) {
                        if kind == ManifestKind::Hls {
                            // Only master playlists carry variants; a media
                            // playlist yields an empty list and is ignored.
                            let levels = hls_levels(text, &url);
                            if levels.len() > 1 {
                                if let Ok(mut slot) = state.levels.lock() {
                                    *slot = levels;
                                }
                            }
                        }
                        let rewritten = match kind {
                            ManifestKind::Hls => rewrite_hls(text, &url, &state.base),
                            ManifestKind::Dash => rewrite_dash(text, &url, &state.base),
                        };
                        let bytes = rewritten.into_bytes();
                        let head =
                            response_head(status, &headers, Some(bytes.len() as u64), false);
                        write_all(&mut socket, head.as_bytes()).await?;
                        write_all(&mut socket, &bytes).await?;
                        return Ok(());
                    }
                    let head = response_head(status, &headers, Some(body.len() as u64), false);
                    write_all(&mut socket, head.as_bytes()).await?;
                    write_all(&mut socket, &body).await?;
                    return Ok(());
                }
            }
        }
    }
    let bodyless = head_only
        || status == StatusCode::NO_CONTENT
        || status == StatusCode::NOT_MODIFIED
        || status.is_informational();
    // The response is streamed in bounded chunks with socket backpressure;
    // do not reject large remuxes on the basis of their file size.
    let length = response.content_length();
    let chunked = !bodyless && length.is_none();
    let head = response_head(status, &response.headers(), length, chunked);
    if let Err(error) = write_all(&mut socket, head.as_bytes()).await {
        return Err(error);
    }
    if bodyless {
        return Ok(());
    }

    let mut response = response;
    loop {
        let chunk = match timeout(STREAM_IDLE_TIMEOUT, response.chunk()).await {
            Ok(Ok(Some(chunk))) => chunk,
            Ok(Err(_)) | Err(_) => return Err(RequestError::new(502, "Bad Gateway")),
            Ok(Ok(None)) => break,
        };
        if chunked {
            let prefix = format!("{:X}\r\n", chunk.len());
            write_all(&mut socket, prefix.as_bytes()).await?;
        }
        write_all(&mut socket, &chunk).await?;
        if chunked {
            write_all(&mut socket, b"\r\n").await?;
        }
    }
    if chunked {
        write_all(&mut socket, b"0\r\n\r\n").await?;
    }
    Ok(())
}

async fn read_request(
    socket: &mut TcpStream,
    token: &str,
    host: &str,
) -> Result<LocalRequest, RequestError> {
    let mut bytes = Vec::with_capacity(4096);
    let mut buffer = [0u8; 4096];
    let header_end = loop {
        if let Some(index) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            break index + 4;
        }
        if bytes.len() >= MAX_REQUEST_HEADER_BYTES {
            return Err(RequestError::new(431, "Request Header Fields Too Large"));
        }
        let read = socket
            .read(&mut buffer)
            .await
            .map_err(|_| RequestError::new(400, "Bad Request"))?;
        if read == 0 {
            return Err(RequestError::new(400, "Bad Request"));
        }
        bytes.extend_from_slice(&buffer[..read]);
    };
    if header_end > MAX_REQUEST_HEADER_BYTES {
        return Err(RequestError::new(431, "Request Header Fields Too Large"));
    }
    let text = std::str::from_utf8(&bytes[..header_end])
        .map_err(|_| RequestError::new(400, "Bad Request"))?;
    parse_request(text, token, host)
}

fn parse_request(text: &str, token: &str, host: &str) -> Result<LocalRequest, RequestError> {
    if text.len() > MAX_REQUEST_HEADER_BYTES || text.contains('\0') {
        return Err(RequestError::new(431, "Request Header Fields Too Large"));
    }
    let mut lines = text.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| RequestError::new(400, "Bad Request"))?;
    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| RequestError::new(400, "Bad Request"))?;
    let target = parts
        .next()
        .ok_or_else(|| RequestError::new(400, "Bad Request"))?;
    let version = parts
        .next()
        .ok_or_else(|| RequestError::new(400, "Bad Request"))?;
    if parts.next().is_some() || !matches!(version, "HTTP/1.0" | "HTTP/1.1") {
        return Err(RequestError::new(400, "Bad Request"));
    }
    if !matches!(method, "GET" | "HEAD") {
        return Err(RequestError::new(405, "Method Not Allowed"));
    }
    let target = parse_target(target, token)?;
    let mut range = None;
    let mut if_range = None;
    let mut hosts = 0usize;
    let mut request_host = None;
    let mut count = 0usize;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        count += 1;
        if count > MAX_REQUEST_HEADERS {
            return Err(RequestError::new(431, "Request Header Fields Too Large"));
        }
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| RequestError::new(400, "Bad Request"))?;
        if name.is_empty()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
            || value
                .bytes()
                .any(|byte| byte < 0x20 && byte != b'\t' || byte == 0x7f)
        {
            return Err(RequestError::new(400, "Bad Request"));
        }
        let value = value.trim();
        if name.eq_ignore_ascii_case("host") {
            hosts += 1;
            request_host = Some(value);
        } else if name.eq_ignore_ascii_case("range") {
            if range.is_some() || value.len() > 256 || !value.starts_with("bytes=") {
                return Err(RequestError::new(400, "Bad Request"));
            }
            range = Some(value.to_string());
        } else if name.eq_ignore_ascii_case("if-range") {
            if if_range.is_some() || value.len() > 256 {
                return Err(RequestError::new(400, "Bad Request"));
            }
            if_range = Some(value.to_string());
        } else if name.eq_ignore_ascii_case("transfer-encoding")
            || name.eq_ignore_ascii_case("content-length") && value != "0"
        {
            return Err(RequestError::new(400, "Bad Request"));
        }
    }
    if hosts > 1
        || version == "HTTP/1.1" && hosts == 0
        || request_host.is_some_and(|request_host| !request_host.eq_ignore_ascii_case(host))
    {
        return Err(RequestError::new(400, "Bad Request"));
    }
    Ok(LocalRequest {
        head: method == "HEAD",
        range,
        if_range,
        target,
    })
}

/// Split `/<token>/<route>[/...][?query]` into the upstream reference the
/// request addresses. Only paths under the proxy token are reachable, so an
/// unrelated local process cannot use the proxy as an open relay.
fn parse_target(target: &str, token: &str) -> Result<Target, RequestError> {
    let prefix = format!("/{token}/");
    let rest = target
        .strip_prefix(&prefix)
        .ok_or_else(|| RequestError::new(404, "Not Found"))?;
    let (path, query) = match rest.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (rest, None),
    };
    if path.is_empty()
        || path.starts_with('/')
        || path
            .bytes()
            .any(|byte| byte < 0x21 || byte == 0x7f || byte == b'\\')
    {
        return Err(RequestError::new(404, "Not Found"));
    }
    if path == SOURCE_ROUTE {
        return Ok(Target::Source);
    }
    let route = match path.strip_prefix(ABSOLUTE_ROUTE) {
        Some(rest) => rest.strip_prefix('/'),
        None => None,
    };
    if let Some(rest) = route {
        let (encoded, child) = match rest.split_once('/') {
            Some((encoded, child)) => (encoded, child),
            None => (rest, ""),
        };
        let url = decode_absolute(encoded)?;
        if child.bytes().any(|byte| byte < 0x20 || byte == 0x7f) {
            return Err(RequestError::new(404, "Not Found"));
        }
        // DASH segment templates carry signed query parameters; dropping them
        // here makes every child request unsigned.
        let mut child = child.to_string();
        if let Some(query) = query {
            child.push('?');
            child.push_str(query);
        }
        return Ok(Target::Absolute(url, child));
    }
    let mut relative = path.to_string();
    if let Some(query) = query {
        relative.push('?');
        relative.push_str(query);
    }
    Ok(Target::Relative(relative))
}

fn decode_absolute(encoded: &str) -> Result<Url, RequestError> {
    if encoded.is_empty() {
        return Err(RequestError::new(404, "Not Found"));
    }
    let bytes = URL_SAFE_NO_PAD
        .decode(encoded.as_bytes())
        .map_err(|_| RequestError::new(404, "Not Found"))?;
    if bytes.len() > MAX_ABSOLUTE_TARGET_BYTES {
        return Err(RequestError::new(404, "Not Found"));
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| RequestError::new(404, "Not Found"))?;
    let url = Url::parse(text).map_err(|_| RequestError::new(404, "Not Found"))?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(RequestError::new(404, "Not Found"));
    }
    Ok(url)
}

fn encode_absolute(url: &Url) -> String {
    URL_SAFE_NO_PAD.encode(url.as_str().as_bytes())
}

/// A loopback or RFC1918 destination is only reachable when the media itself
/// came from such a host, so a remote playlist cannot make the proxy fetch a
/// local service with the caller's headers attached.
fn is_private_host(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if host.eq_ignore_ascii_case("localhost")
        || host.eq_ignore_ascii_case("localhost.localdomain")
        || host.ends_with(".localhost")
    {
        return true;
    }
    match host.parse::<std::net::IpAddr>() {
        Ok(address) => match address {
            std::net::IpAddr::V4(address) => {
                address.is_loopback()
                    || address.is_private()
                    || address.is_link_local()
                    || address.is_unspecified()
                    || address.is_broadcast()
            }
            std::net::IpAddr::V6(address) => {
                address.is_loopback()
                    || address.is_unspecified()
                    || address.is_unique_local()
                    || address.is_unicast_link_local()
            }
        },
        Err(_) => false,
    }
}

fn allowed_remote(upstream: &Url, target: &Url) -> bool {
    let target_host = target.host_str().unwrap_or_default();
    if is_private_host(target_host) {
        return upstream
            .host_str()
            .is_some_and(|host| is_private_host(host));
    }
    true
}

fn response_head(
    status: StatusCode,
    headers: &HeaderMap,
    length: Option<u64>,
    chunked: bool,
) -> String {
    let reason = status.canonical_reason().unwrap_or("Unknown");
    let mut head = format!("HTTP/1.1 {} {reason}\r\n", status.as_u16());
    for name in [
        &CONTENT_TYPE,
        &CONTENT_RANGE,
        &CACHE_CONTROL,
        &DATE,
        &ETAG,
        &EXPIRES,
        &LAST_MODIFIED,
        &reqwest::header::ACCEPT_RANGES,
    ] {
        for value in headers.get_all(name) {
            if let Ok(value) = value.to_str() {
                head.push_str(name.as_str());
                head.push_str(": ");
                head.push_str(value);
                head.push_str("\r\n");
            }
        }
    }
    if let Some(length) = length {
        head.push_str("Content-Length: ");
        head.push_str(&length.to_string());
        head.push_str("\r\n");
    } else if chunked {
        head.push_str("Transfer-Encoding: chunked\r\n");
    }
    head.push_str("Connection: close\r\n\r\n");
    head
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ManifestKind {
    Hls,
    Dash,
}

/// Read a manifest body without trusting the declared length: a server that
/// understates `Content-Length` must not be able to make the proxy buffer an
/// unbounded body.
async fn read_manifest_body(
    response: &mut reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, RequestError> {
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if body.len().saturating_add(chunk.len()) > limit {
                    return Err(RequestError::new(502, "Bad Gateway"));
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => return Ok(body),
            Err(_) => return Err(RequestError::new(502, "Bad Gateway")),
        }
    }
}

fn manifest_kind(response: &reqwest::Response, url: &Url) -> Option<ManifestKind> {
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if content_type.contains("mpegurl") {
        return Some(ManifestKind::Hls);
    }
    if content_type.contains("dash+xml") {
        return Some(ManifestKind::Dash);
    }
    let path = url.path().to_ascii_lowercase();
    if path.ends_with(".m3u8") {
        return Some(ManifestKind::Hls);
    }
    if path.ends_with(".mpd") {
        return Some(ManifestKind::Dash);
    }
    None
}

/// Rewrite one manifest URI so the player fetches it through this proxy. The
/// URI is resolved against the manifest that declared it, because a relative
/// reference there is relative to the playlist, not to the media source.
fn resolve_manifest_uri(uri: &str, playlist: &Url) -> Option<Url> {
    let uri = uri.trim();
    if uri.is_empty() || uri.len() > MAX_ABSOLUTE_TARGET_BYTES {
        return None;
    }
    let scheme = uri.split(':').next().unwrap_or_default().to_ascii_lowercase();
    if matches!(scheme.as_str(), "data" | "skd" | "file" | "blob" | "about") {
        return None;
    }
    let resolved = playlist.join(uri).ok()?;
    if !matches!(resolved.scheme(), "http" | "https")
        || resolved.host_str().is_none()
        || !resolved.username().is_empty()
        || resolved.password().is_some()
        || resolved.as_str().len() > MAX_ABSOLUTE_TARGET_BYTES
    {
        return None;
    }
    Some(resolved)
}

fn proxy_uri(uri: &str, playlist: &Url, base: &str) -> Option<String> {
    let resolved = resolve_manifest_uri(uri, playlist)?;
    Some(format!("{base}/{ABSOLUTE_ROUTE}/{}", encode_absolute(&resolved)))
}

fn proxy_base_uri(uri: &str, playlist: &Url, base: &str) -> Option<String> {
    let mut resolved = if uri.trim().is_empty() {
        playlist.clone()
    } else {
        resolve_manifest_uri(uri, playlist)?
    };
    if !resolved.path().ends_with('/') {
        let path = format!("{}/", resolved.path());
        resolved.set_path(&path);
    }
    // The literal trailing slash terminates the encoded route segment; the
    // resolved base URL itself keeps its own trailing slash.
    Some(format!(
        "{base}/{ABSOLUTE_ROUTE}/{}/",
        encode_absolute(&resolved)
    ))
}

fn split_line_ending(line: &str) -> (&str, &str) {
    if let Some(content) = line.strip_suffix("\r\n") {
        (content, "\r\n")
    } else if let Some(content) = line.strip_suffix('\n') {
        (content, "\n")
    } else {
        (line, "")
    }
}

/// Extract variant playlists from an HLS master playlist so the UI can offer
/// explicit quality levels. Returns the original child URLs (not proxy URLs):
/// a level switch starts a fresh session that attaches the same headers.
pub(crate) fn hls_levels(text: &str, playlist: &Url) -> Vec<(String, String)> {
    let mut levels: Vec<(String, String)> = Vec::new();
    let mut pending: Option<String> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(attributes) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            let mut name = None;
            let mut height = None;
            for attribute in attributes.split(',') {
                let attribute = attribute.trim();
                if let Some(value) = attribute.strip_prefix("NAME=") {
                    let value = value.trim().trim_matches('"');
                    if !value.is_empty() {
                        name = Some(value.to_string());
                    }
                } else if let Some(value) = attribute.strip_prefix("RESOLUTION=") {
                    height = value
                        .split(['x', 'X'])
                        .nth(1)
                        .and_then(|value| value.parse::<u32>().ok());
                }
            }
            pending = Some(name.unwrap_or_else(|| match height {
                Some(height) => format!("{height}p"),
                None => "auto".into(),
            }));
        } else if !line.starts_with('#') {
            if let Some(name) = pending.take() {
                if let Ok(url) = playlist.join(line) {
                    let url = url.to_string();
                    if !levels.iter().any(|(_, known)| *known == url) {
                        levels.push((name, url));
                    }
                }
            }
        }
    }
    levels
}

/// Rewrite an HLS playlist: every URI line and every `URI="..."` attribute of a
/// tag (keys, init sections, variant playlists, parts, hints) becomes a proxy
/// URL, so headers survive both on the manifest and on its children.
pub(crate) fn rewrite_hls(text: &str, playlist: &Url, base: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 3);
    for line in text.split_inclusive('\n') {
        let (content, ending) = split_line_ending(line);
        if content.trim().is_empty() {
            out.push_str(content);
        } else if content.starts_with('#') {
            out.push_str(&rewrite_uri_attributes(content, playlist, base));
        } else {
            match proxy_uri(content, playlist, base) {
                Some(uri) => out.push_str(&uri),
                None => out.push_str(content),
            }
        }
        out.push_str(ending);
    }
    out
}

fn rewrite_uri_attributes(line: &str, playlist: &Url, base: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    loop {
        let Some(start) = rest.find("URI=\"") else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..start + 5]);
        let after = &rest[start + 5..];
        let Some(end) = after.find('"') else {
            out.push_str(after);
            break;
        };
        match proxy_uri(&after[..end], playlist, base) {
            Some(uri) => out.push_str(&uri),
            None => out.push_str(&after[..end]),
        }
        out.push('"');
        rest = &after[end + 1..];
    }
    out
}

/// Rewrite DASH `<BaseURL>` elements so `SegmentTemplate`/`SegmentList`
/// references resolve through the proxy. When the manifest declares none, one
/// is inserted at MPD level, anchored on the manifest's final URL.
pub(crate) fn rewrite_dash(text: &str, mpd: &Url, base: &str) -> String {
    let mut out = String::with_capacity(text.len() + 128);
    let mut rest = text;
    let mut replaced = false;
    while let Some(start) = rest.find("<BaseURL") {
        let Some(open_end) = rest[start..].find('>') else {
            break;
        };
        let open_end = start + open_end + 1;
        let Some(close) = rest[open_end..].find("</BaseURL>") else {
            break;
        };
        let close = open_end + close;
        out.push_str(&rest[..open_end]);
        let inner = &rest[open_end..close];
        match proxy_base_uri(inner, mpd, base) {
            Some(uri) => {
                out.push_str(&uri);
                replaced = true;
            }
            None => out.push_str(inner),
        }
        out.push_str("</BaseURL>");
        rest = &rest[close + 10..];
    }
    out.push_str(rest);
    if !replaced {
        if let Some(anchor) = out.find("<MPD") {
            if let Some(offset) = out[anchor..].find('>') {
                let at = anchor + offset + 1;
                if let Some(uri) = proxy_base_uri("", mpd, base) {
                    out.insert_str(at, &format!("<BaseURL>{uri}</BaseURL>"));
                }
            }
        }
    }
    out
}

async fn write_error(
    socket: &mut TcpStream,
    status: u16,
    message: &str,
    head_only: bool,
) -> Result<(), RequestError> {
    let body = format!("{status} {message}\n");
    let head = format!(
        "HTTP/1.1 {status} {message}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    write_all(socket, head.as_bytes()).await?;
    if !head_only {
        write_all(socket, body.as_bytes()).await?;
    }
    Ok(())
}

async fn write_all(socket: &mut TcpStream, bytes: &[u8]) -> Result<(), RequestError> {
    timeout(CLIENT_WRITE_TIMEOUT, socket.write_all(bytes))
        .await
        .map_err(|_| RequestError::new(408, "Request Timeout"))?
        .map_err(|_| RequestError::new(400, "Bad Request"))
}

fn header_map(headers: &HttpHeaders) -> Result<HeaderMap, String> {
    if headers.0.len() > MAX_CONNECTIONS * 4 {
        return Err("ERR_PLAY_HEADERS: too many custom headers".into());
    }
    let mut result = HeaderMap::new();
    let mut total = 0usize;
    for header in &headers.0 {
        if protocol::is_forbidden_header(&header.name.to_ascii_lowercase()) {
            return Err("ERR_PLAY_HEADERS: a transport-controlled header is not allowed".into());
        }
        let name = HeaderName::from_bytes(header.name.as_bytes())
            .map_err(|_| "ERR_PLAY_HEADERS: invalid HTTP header name".to_string())?;
        let value = HeaderValue::from_str(&header.value)
            .map_err(|_| format!("ERR_PLAY_HEADERS: invalid value for header {}", header.name))?;
        total = total
            .saturating_add(header.name.len())
            .saturating_add(header.value.len());
        if header.value.len() > 8 * 1024 || total > 32 * 1024 {
            return Err("ERR_PLAY_HEADERS: custom headers exceed the transport limit".into());
        }
        result.append(name, value);
    }
    Ok(result)
}

fn random_token() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes)
        .map_err(|error| format!("ERR_PLAY_HEADERS: cannot create proxy token: {error}"))?;
    let mut token = String::with_capacity(bytes.len() * 2);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in bytes {
        token.push(HEX[(byte >> 4) as usize] as char);
        token.push(HEX[(byte & 0x0f) as usize] as char);
    }
    Ok(token)
}

#[cfg(test)]
mod tests {
    use super::super::protocol::HttpHeader;
    use super::*;
    use std::io::{Read, Write};

    fn has_header_line(head: &str, name: &str, value: &str) -> bool {
        head.lines().any(|line| {
            line.split_once(": ")
                .is_some_and(|(actual_name, actual_value)| {
                    actual_name.eq_ignore_ascii_case(name) && actual_value == value
                })
        })
    }

    fn start_server(
        status: &'static str,
        extra_headers: impl Into<String>,
        body: &'static [u8],
        expected_requests: usize,
    ) -> (String, JoinHandle<()>, mpsc::Receiver<String>) {
        let extra_headers = extra_headers.into();
        let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let (tx, rx) = mpsc::channel();
        let join = thread::spawn(move || {
            for _ in 0..expected_requests {
                loop {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            // An accept() on a non-blocking listener hands back a
                            // non-blocking socket, which would turn the first read
                            // of this fixture into a racy WouldBlock.
                            stream.set_nonblocking(false).unwrap();
                            stream
                                .set_read_timeout(Some(Duration::from_secs(5)))
                                .unwrap();
                            let mut request = Vec::new();
                            let mut buffer = [0u8; 4096];
                            loop {
                                let read = stream.read(&mut buffer).unwrap();
                                if read == 0 {
                                    break;
                                }
                                request.extend_from_slice(&buffer[..read]);
                                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                                    break;
                                }
                            }
                            tx.send(String::from_utf8_lossy(&request).into_owned())
                                .unwrap();
                            let response = format!(
                                "HTTP/1.1 {status}\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            stream.write_all(response.as_bytes()).unwrap();
                            stream.write_all(body).unwrap();
                            stream.flush().unwrap();
                            break;
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("test upstream accept failed: {error}"),
                    }
                }
            }
        });
        (format!("http://{address}"), join, rx)
    }

    #[test]
    fn rejects_non_http_sources_and_credential_urls() {
        let headers = HttpHeaders(vec![HttpHeader {
            name: "Referer".into(),
            value: "https://example.test".into(),
        }]);
        assert!(HeaderProxy::start(Url::parse("file:///D:/movie.mp4").unwrap(), &headers).is_err());
        assert!(HeaderProxy::start(Url::parse("film:///D:/movie.mp4").unwrap(), &headers).is_err());
        assert!(HeaderProxy::start(
            Url::parse("https://user:pass@example.test/movie.mp4").unwrap(),
            &headers
        )
        .is_err());
        assert!(header_map(&HttpHeaders(vec![HttpHeader {
            name: "Host".into(),
            value: "other.test".into(),
        }]))
        .is_err());
    }

    #[test]
    fn local_request_parser_rejects_absolute_targets_bodies_and_oversized_headers() {
        let token = "a".repeat(64);
        let host = "127.0.0.1:1234";
        let valid = parse_request(
            &format!("GET /{token}/media HTTP/1.1\r\nHost: {host}\r\nRange: bytes=0-99\r\n\r\n"),
            &token,
            host,
        )
        .unwrap();
        assert_eq!(valid.range.as_deref(), Some("bytes=0-99"));
        assert!(parse_request(
            &format!("GET http://example.test/{token}/media HTTP/1.1\r\nHost: {host}\r\n\r\n"),
            &token,
            host
        )
        .is_err());
        assert!(parse_request(
            &format!("POST /{token}/media HTTP/1.1\r\nHost: {host}\r\nContent-Length: 1\r\n\r\n"),
            &token,
            host
        )
        .is_err());
        assert!(parse_request(
            &format!(
                "GET /{token}/media HTTP/1.1\r\nHost: {host}\r\nX: {}\r\n\r\n",
                "a".repeat(MAX_REQUEST_HEADER_BYTES)
            ),
            &token,
            host
        )
        .is_err());
        assert!(parse_request(
            &format!("GET /{token}/media HTTP/1.1\r\nHost: other.test\r\n\r\n"),
            &token,
            host
        )
        .is_err());
        assert!(parse_request(
            &format!("GET /{token}/media HTTP/1.1\r\nHost: {host}\r\nHost: {host}\r\n\r\n"),
            &token,
            host
        )
        .is_err());
        assert!(parse_request(
            &format!("GET /wrong/media HTTP/1.1\r\nHost: {host}\r\n\r\n"),
            &token,
            host
        )
        .is_err());
    }

    #[tokio::test]
    async fn forwards_headers_and_ranges_and_closes_on_drop() {
        let (upstream, server, requests) = start_server(
            "206 Partial Content",
            "Content-Type: video/mp4\r\nContent-Range: bytes 2-5/10\r\nAccept-Ranges: bytes\r\nX-Upstream-Secret: hidden\r\n",
            b"2345",
            1,
        );
        let headers = HttpHeaders(vec![
            HttpHeader {
                name: "Authorization".into(),
                value: "Bearer test-token".into(),
            },
            HttpHeader {
                name: "Referer".into(),
                value: "https://example.test/".into(),
            },
        ]);
        let proxy = HeaderProxy::start(
            Url::parse(&format!("{upstream}/movie.mp4?x=1")).unwrap(),
            &headers,
        )
        .unwrap();
        let proxy_address = Url::parse(proxy.url())
            .unwrap()
            .socket_addrs(|| Some(80))
            .unwrap()[0];
        let client = Client::builder().no_proxy().build().unwrap();
        let response = client
            .get(proxy.url())
            .header(RANGE, "bytes=2-5")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.headers()[CONTENT_RANGE], "bytes 2-5/10");
        assert!(response.headers().get("x-upstream-secret").is_none());
        assert_eq!(response.bytes().await.unwrap().as_ref(), b"2345");
        let request = requests.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            has_header_line(&request, "Authorization", "Bearer test-token"),
            "{request:?}"
        );
        assert!(
            has_header_line(&request, "Referer", "https://example.test/"),
            "{request:?}"
        );
        assert!(
            has_header_line(&request, "Range", "bytes=2-5"),
            "{request:?}"
        );
        assert!(request.contains("GET /movie.mp4?x=1 HTTP/1.1\r\n"));
        server.join().unwrap();

        let rejected = client
            .get(format!("http://{proxy_address}/wrong"))
            .send()
            .await
            .unwrap();
        assert_eq!(rejected.status(), StatusCode::NOT_FOUND);
        drop(proxy);
        assert!(StdTcpStream::connect(proxy_address).is_err());
    }

    #[tokio::test]
    async fn accepts_large_stream_without_buffering_the_whole_file() {
        let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
        let upstream = listener.local_addr().unwrap();
        let length = 64_u64 * 1024 * 1024 * 1024;
        let (release_tx, release_rx) = mpsc::channel();
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            let mut buffer = [0u8; 1024];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let count = socket.read(&mut buffer).unwrap();
                assert!(count > 0);
                request.extend_from_slice(&buffer[..count]);
            }
            assert!(has_header_line(
                &String::from_utf8_lossy(&request),
                "Range",
                "bytes=0-"
            ));
            write!(socket, "HTTP/1.1 206 Partial Content\r\nContent-Type: video/x-matroska\r\nContent-Length: {length}\r\nContent-Range: bytes 0-{}/{length}\r\nConnection: close\r\n\r\ntest", length - 1).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(10));
        });
        let proxy = HeaderProxy::start(
            Url::parse(&format!("http://{upstream}/stream/movie.mkv?play")).unwrap(),
            &HttpHeaders(vec![HttpHeader {
                name: "Referer".into(),
                value: "https://example.test/".into(),
            }]),
        )
        .unwrap();
        let mut response = Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(proxy.url())
            .header(RANGE, "bytes=0-")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.content_length(), Some(length));
        assert_eq!(response.chunk().await.unwrap().unwrap().as_ref(), b"test");
        drop(response);
        let _ = release_tx.send(());
        drop(proxy);
        server.join().unwrap();
    }

    #[tokio::test]
    async fn unreachable_redirect_fails_without_exposing_location() {
        let (first, first_server, first_requests) = start_server(
            "302 Found",
            "Location: http://127.0.0.1:1/stolen\r\n",
            b"",
            1,
        );
        let proxy = HeaderProxy::start(
            Url::parse(&format!("{first}/movie.mp4")).unwrap(),
            &HttpHeaders(vec![HttpHeader {
                name: "Referer".into(),
                value: "https://example.test".into(),
            }]),
        )
        .unwrap();
        let client = Client::builder().no_proxy().build().unwrap();
        let response = client.get(proxy.url()).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert!(response.headers().get(reqwest::header::LOCATION).is_none());
        assert!(!response.text().await.unwrap().contains("stolen"));
        first_requests.recv_timeout(Duration::from_secs(5)).unwrap();
        first_server.join().unwrap();
    }

    #[tokio::test]
    async fn pidtor_redirect_uses_destination_basic_auth_and_preserves_range_without_leaking_headers(
    ) {
        let (third, third_server, third_requests) = start_server(
            "206 Partial Content",
            "Content-Range: bytes 2-5/10\r\n",
            b"2345",
            1,
        );
        let (second, second_server, second_requests) =
            start_server("302 Found", format!("Location: {third}/media\r\n"), b"", 1);
        let authenticated = second.replacen("http://", "http://test:p%40ss@", 1);
        let (first, first_server, first_requests) = start_server(
            "302 Found",
            format!("Location: {authenticated}/stream?play\r\n"),
            b"",
            1,
        );
        let headers = HttpHeaders(vec![
            HttpHeader {
                name: "Authorization".into(),
                value: "Bearer original".into(),
            },
            HttpHeader {
                name: "Cookie".into(),
                value: "session=private".into(),
            },
            HttpHeader {
                name: "X-Api-Key".into(),
                value: "private".into(),
            },
        ]);
        let proxy = HeaderProxy::start(
            Url::parse(&format!("{first}/lite/pidtor/stream")).unwrap(),
            &headers,
        )
        .unwrap();
        let response = Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(proxy.url())
            .header(RANGE, "bytes=2-5")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.bytes().await.unwrap().as_ref(), b"2345");
        let a = first_requests.recv_timeout(Duration::from_secs(5)).unwrap();
        let b = second_requests
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        let c = third_requests.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(has_header_line(&a, "Authorization", "Bearer original"));
        assert!(has_header_line(&b, "Authorization", "Basic dGVzdDpwQHNz"));
        assert!(!b.to_ascii_lowercase().contains("cookie:"));
        assert!(!b.to_ascii_lowercase().contains("x-api-key:"));
        assert!(!c.to_ascii_lowercase().contains("authorization:"));
        for req in [&a, &b, &c] {
            assert!(has_header_line(req, "Range", "bytes=2-5"));
        }
        first_server.join().unwrap();
        second_server.join().unwrap();
        third_server.join().unwrap();
    }

    #[test]
    fn response_header_allowlist_drops_hop_by_hop_and_location() {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("video/mp4"));
        headers.insert(CONTENT_LENGTH, HeaderValue::from_static("10"));
        headers.insert("connection", HeaderValue::from_static("keep-alive"));
        headers.insert(
            reqwest::header::LOCATION,
            HeaderValue::from_static("https://other.test/"),
        );
        let head = response_head(StatusCode::OK, &headers, Some(10), false);
        assert!(
            has_header_line(&head, "Content-Type", "video/mp4"),
            "{head:?}"
        );
        assert!(has_header_line(&head, "Content-Length", "10"), "{head:?}");
        assert!(!head.to_ascii_lowercase().contains("keep-alive"));
        assert!(!head.to_ascii_lowercase().contains("location:"));
    }

    #[test]
    fn proxy_thread_does_not_leave_a_listener_after_shutdown() {
        let (upstream, server, _) = start_server("200 OK", "Content-Type: video/mp4\r\n", b"x", 0);
        let proxy = HeaderProxy::start(
            Url::parse(&format!("{upstream}/movie.mp4")).unwrap(),
            &HttpHeaders(vec![HttpHeader {
                name: "Referer".into(),
                value: "https://example.test".into(),
            }]),
        )
        .unwrap();
        let address = Url::parse(proxy.url())
            .unwrap()
            .socket_addrs(|| Some(80))
            .unwrap()[0];
        assert!(StdTcpStream::connect(address).is_ok());
        drop(proxy);
        assert!(StdTcpStream::connect(address).is_err());
        server.join().unwrap();
    }

    #[test]
    fn hls_manifest_uris_are_rerouted_through_the_proxy() {
        let playlist = Url::parse("https://cdn.test/hls/master.m3u8").unwrap();
        let base = "http://127.0.0.1:7777/token";
        let source = concat!(
            "#EXTM3U\r\n",
            "#EXT-X-KEY:METHOD=AES-128,URI=\"keys/key.bin\"\r\n",
            "#EXT-X-STREAM-INF:BANDWIDTH=800000\r\n",
            "720p/index.m3u8\r\n",
            "https://other.test/live/abs.ts\r\n",
            "#EXT-X-MAP:URI=\"init.mp4\"\r\n",
        );
        let rewritten = rewrite_hls(source, &playlist, base);
        assert!(rewritten.contains("\r\n"), "line endings must survive");
        let lines: Vec<&str> = rewritten.lines().collect();
        assert_eq!(lines[0], "#EXTM3U");
        assert!(lines[1].starts_with("#EXT-X-KEY:"));
        assert!(lines[1].contains("URI=\"http://127.0.0.1:7777/token/u/"));
        assert!(lines[3].starts_with("http://127.0.0.1:7777/token/u/"));
        assert!(lines[4].starts_with("http://127.0.0.1:7777/token/u/"));
        assert!(lines[5].contains("URI=\"http://127.0.0.1:7777/token/u/"));

        let local_uri = |line: &str| -> Url {
            let start = line.find("/u/").unwrap() + 3;
            let end = line[start..]
                .find(|c: char| c == '"' || c == '/')
                .map(|offset| start + offset)
                .unwrap_or(line.len());
            decode_absolute(&line[start..end]).unwrap()
        };
        assert_eq!(
            local_uri(lines[3]).as_str(),
            "https://cdn.test/hls/720p/index.m3u8"
        );
        assert_eq!(
            local_uri(lines[4]).as_str(),
            "https://other.test/live/abs.ts"
        );
        assert_eq!(
            local_uri(lines[1]).as_str(),
            "https://cdn.test/hls/keys/key.bin"
        );
        assert_eq!(
            local_uri(lines[5]).as_str(),
            "https://cdn.test/hls/init.mp4"
        );
    }

    #[test]
    fn hls_master_levels_keep_original_variant_urls() {
        let playlist = Url::parse("https://cdn.test/hls/master.m3u8").unwrap();
        let source = "#EXTM3U\n\
#EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080\n\
1080/index.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=2500000,RESOLUTION=1280x720\n\
https://cdn.test/hls/720/index.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=1200000,NAME=\"480p\"\n\
low/index.m3u8\n";
        let levels = hls_levels(source, &playlist);
        assert_eq!(
            levels,
            vec![
                (
                    "1080p".to_string(),
                    "https://cdn.test/hls/1080/index.m3u8".to_string()
                ),
                (
                    "720p".to_string(),
                    "https://cdn.test/hls/720/index.m3u8".to_string()
                ),
                (
                    "480p".to_string(),
                    "https://cdn.test/hls/low/index.m3u8".to_string()
                ),
            ]
        );
        assert!(hls_levels("#EXTM3U\n#EXTINF:2.0,\nseg.ts\n", &playlist).is_empty());
    }

    #[test]
    fn dash_base_url_is_rerouted_and_injected_when_absent() {
        let mpd = Url::parse("https://cdn.test/dash/manifest.mpd").unwrap();
        let base = "http://127.0.0.1:7777/token";
        let with_base = rewrite_dash(
            "<MPD><Period><BaseURL>video/</BaseURL></Period></MPD>",
            &mpd,
            base,
        );
        assert!(with_base.contains("http://127.0.0.1:7777/token/u/"));
        assert!(with_base.contains("/</BaseURL>"), "{with_base}");
        let without_base = rewrite_dash("<MPD><Period/></MPD>", &mpd, base);
        assert!(
            without_base.starts_with("<MPD><BaseURL>http://127.0.0.1:7777/token/u/"),
            "{without_base}"
        );
    }

    #[test]
    fn absolute_child_requests_keep_signed_query_parameters() {
        let token = "a".repeat(64);
        let encoded = URL_SAFE_NO_PAD.encode("https://cdn.test/base/");
        match parse_target(
            &format!("/{token}/{ABSOLUTE_ROUTE}/{encoded}/seg.webm?ha=1&hc=2"),
            &token,
        )
        .unwrap()
        {
            Target::Absolute(url, child) => {
                assert_eq!(url.as_str(), "https://cdn.test/base/");
                assert_eq!(child, "seg.webm?ha=1&hc=2");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn routes_are_token_scoped_and_relative_paths_stay_on_the_upstream_origin() {
        let token = "a".repeat(64);
        assert!(matches!(
            parse_target(&format!("/{token}/media"), &token).unwrap(),
            Target::Source
        ));
        match parse_target(&format!("/{token}/seg.ts?x=1"), &token).unwrap() {
            Target::Relative(path) => assert_eq!(path, "seg.ts?x=1"),
            other => panic!("{other:?}"),
        }
        let absolute = Url::parse("https://cdn.test/a/b.ts").unwrap();
        match parse_target(&format!("/{token}/u/{}", encode_absolute(&absolute)), &token).unwrap() {
            Target::Absolute(url, child) => {
                assert_eq!(url, absolute);
                assert!(child.is_empty());
            }
            other => panic!("{other:?}"),
        }
        match parse_target(
            &format!("/{token}/u/{}/seg1.m4s", encode_absolute(&absolute)),
            &token,
        )
        .unwrap()
        {
            Target::Absolute(url, child) => {
                assert_eq!(url, absolute);
                assert_eq!(child, "seg1.m4s");
            }
            other => panic!("{other:?}"),
        }
        assert!(parse_target("/wrong/media", &token).is_err());
        assert!(parse_target(&format!("/{token}//evil.test/x"), &token).is_err());
        assert!(parse_target(&format!("/{token}/u/!!!!"), &token).is_err());
        let upstream = Url::parse("https://public.test/a.m3u8").unwrap();
        let local = Url::parse("http://127.0.0.1:8090/stream").unwrap();
        assert!(!allowed_remote(&upstream, &local));
        assert!(allowed_remote(&Url::parse("http://127.0.0.1:8090/a").unwrap(), &local));
    }

    #[tokio::test]
    async fn hls_segments_reach_the_origin_with_headers_but_without_credentials() {
        let (payload, payload_server, payload_requests) =
            start_server("200 OK", "Content-Type: video/mp2t\r\n", b"TS", 1);
        let playlist = format!("#EXTM3U\n#EXTINF:1.0,\n{payload}/live/seg1.ts\n").into_bytes();
        let (origin, origin_server, origin_requests) = start_server(
            "200 OK",
            "Content-Type: application/vnd.apple.mpegurl\r\n",
            Box::leak(playlist.into_boxed_slice()),
            1,
        );
        let headers = HttpHeaders(vec![
            HttpHeader {
                name: "Referer".into(),
                value: "https://player.test/".into(),
            },
            HttpHeader {
                name: "Cookie".into(),
                value: "session=private".into(),
            },
        ]);
        let proxy = HeaderProxy::start(
            Url::parse(&format!("{origin}/live/master.m3u8")).unwrap(),
            &headers,
        )
        .unwrap();
        let client = Client::builder().no_proxy().build().unwrap();
        let playlist = client.get(proxy.url()).send().await.unwrap();
        assert!(playlist.status().is_success());
        let text = playlist.text().await.unwrap();
        let segment = text
            .lines()
            .find(|line| line.starts_with("http://"))
            .expect("segment URI is rewritten")
            .to_string();
        assert_eq!(origin_requests.recv_timeout(Duration::from_secs(5)).unwrap().contains("GET /live/master.m3u8"), true);

        let segment = client.get(&segment).send().await.unwrap();
        assert_eq!(segment.status(), StatusCode::OK);
        assert_eq!(segment.bytes().await.unwrap().as_ref(), b"TS");
        let request = payload_requests
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        assert!(has_header_line(&request, "Referer", "https://player.test/"));
        assert!(!request.to_ascii_lowercase().contains("cookie:"));
        origin_server.join().unwrap();
        payload_server.join().unwrap();
    }
}
