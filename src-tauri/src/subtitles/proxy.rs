use crate::subtitles::network::{
    open_stream_cancellable, ByteRange, CancellationToken, NetworkPolicy, NetworkRequest,
};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::timeout;

const MAX_REQUEST_HEADERS: usize = 32 * 1024;
const MAX_MEDIA_BYTES: u64 = 256 * 1024 * 1024;
const MAX_PROXY_CONNECTIONS: usize = 32;
const PROXY_BODY_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const PROXY_WRITE_TIMEOUT: Duration = Duration::from_secs(15);

pub(crate) struct MediaProxy {
    pub url: String,
    token: CancellationToken,
    task: JoinHandle<()>,
}

impl Drop for MediaProxy {
    fn drop(&mut self) {
        self.token.cancel();
        self.task.abort();
    }
}

pub(crate) async fn start_with_policy(
    upstream: &str,
    parent: &CancellationToken,
    policy: NetworkPolicy,
) -> Result<MediaProxy, String> {
    if parent.is_cancelled() {
        return Err("Запрос субтитров отменён.".to_string());
    }
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|_| "Не удалось создать локальный медиа-поток.".to_string())?;
    let address = listener
        .local_addr()
        .map_err(|_| "Не удалось создать локальный медиа-поток.".to_string())?;
    let token = parent.child_token();
    let budget = Arc::new(AtomicU64::new(0));
    let server_token = token.clone();
    let upstream = upstream.to_string();
    let task = tokio::spawn(async move {
        // Dropping JoinSet aborts every connection handler when the proxy is
        // dropped or its parent operation is cancelled.
        let mut handlers = JoinSet::new();
        loop {
            while handlers.try_join_next().is_some() {}
            let accepted = tokio::select! {
                biased;
                _ = server_token.cancelled() => break,
                accepted = listener.accept() => accepted,
            };
            let Ok((socket, _)) = accepted else { break };
            if handlers.len() >= MAX_PROXY_CONNECTIONS {
                continue;
            }
            let handler_token = server_token.clone();
            let handler_upstream = upstream.clone();
            let handler_policy = policy.clone();
            let handler_budget = budget.clone();
            handlers.spawn(async move {
                let _ = serve(
                    socket,
                    &handler_upstream,
                    &handler_token,
                    &handler_policy,
                    &handler_budget,
                )
                .await;
            });
        }
    });
    Ok(MediaProxy {
        url: format!("http://{address}/media.mkv"),
        token,
        task,
    })
}

struct LocalRequest {
    head: bool,
    range: Option<ByteRange>,
    if_range: Option<String>,
}

fn parse_range(value: &str) -> Option<ByteRange> {
    let value = value.trim().strip_prefix("bytes=")?;
    let (start, end) = value.split_once('-')?;
    let start = start.trim().parse::<u64>().ok()?;
    let end = if end.trim().is_empty() {
        None
    } else {
        Some(end.trim().parse::<u64>().ok()?)
    };
    if end.is_some_and(|end| end < start) {
        return None;
    }
    Some(ByteRange { start, end })
}

async fn read_local_request(socket: &mut TcpStream) -> Result<LocalRequest, ()> {
    let read = async {
        let mut bytes = Vec::with_capacity(4096);
        let mut buffer = [0u8; 4096];
        loop {
            let count = socket.read(&mut buffer).await.map_err(|_| ())?;
            if count == 0 {
                return Err(());
            }
            bytes.extend_from_slice(&buffer[..count]);
            if bytes.len() > MAX_REQUEST_HEADERS {
                return Err(());
            }
            if bytes.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        let text = std::str::from_utf8(&bytes).map_err(|_| ())?;
        let mut lines = text.split("\r\n");
        let request_line = lines.next().ok_or(())?;
        let mut parts = request_line.split_whitespace();
        let method = parts.next().ok_or(())?;
        let target = parts.next().ok_or(())?;
        let version = parts.next().ok_or(())?;
        if method != "GET" && method != "HEAD" {
            return Err(());
        }
        if target != "/media.mkv" || !version.starts_with("HTTP/1.") || parts.next().is_some() {
            return Err(());
        }
        let mut range = None;
        let mut if_range = None;
        for line in lines {
            if line.is_empty() {
                break;
            }
            let (name, value) = line.split_once(':').ok_or(())?;
            if name.is_empty()
                || !name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
                || value.chars().any(char::is_control)
            {
                return Err(());
            }
            if name.eq_ignore_ascii_case("range") {
                if range.is_some() {
                    return Err(());
                }
                range = Some(parse_range(value).ok_or(())?);
            } else if name.eq_ignore_ascii_case("if-range") {
                if if_range.is_some() {
                    return Err(());
                }
                if_range = Some(value.trim().to_string());
            }
        }
        Ok(LocalRequest {
            head: method == "HEAD",
            range,
            if_range,
        })
    };
    timeout(Duration::from_secs(10), read)
        .await
        .map_err(|_| ())?
}

async fn write_error(socket: &mut TcpStream) {
    let _ = timeout(
        PROXY_WRITE_TIMEOUT,
        socket.write_all(
            b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        ),
    )
    .await;
}

async fn serve(
    mut socket: TcpStream,
    upstream: &str,
    token: &CancellationToken,
    policy: &NetworkPolicy,
    budget: &AtomicU64,
) -> Result<(), ()> {
    let request = read_local_request(&mut socket).await?;
    let mut network_request = if request.head {
        NetworkRequest::head(upstream)
    } else {
        NetworkRequest::get(upstream)
    };
    network_request.range = request.range;
    network_request.timeout_ms = Some(30_000);
    if let Some(value) = request.if_range {
        network_request
            .headers
            .insert("if-range".to_string(), value);
    }
    let open = tokio::select! {
        biased;
        _ = token.cancelled() => return Err(()),
        open = open_stream_cancellable(network_request, policy, token) => open.map_err(|_| ())?,
    };
    let mut response = open.response;
    let status = response.status();
    if !status.is_success() && status.as_u16() != 416 {
        write_error(&mut socket).await;
        return Err(());
    }
    if response
        .headers()
        .get(reqwest::header::CONTENT_ENCODING)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| !value.eq_ignore_ascii_case("identity"))
    {
        write_error(&mut socket).await;
        return Err(());
    }
    if !request.head
        && response
            .content_length()
            .is_some_and(|length| length > MAX_MEDIA_BYTES)
    {
        write_error(&mut socket).await;
        return Err(());
    }
    let mut headers = format!(
        "HTTP/1.1 {} {}\r\nConnection: close\r\n",
        status.as_u16(),
        status.canonical_reason().unwrap_or("Status")
    );
    for name in [
        "content-type",
        "content-length",
        "content-range",
        "accept-ranges",
        "last-modified",
        "etag",
        "cache-control",
    ] {
        if let Some(value) = response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
        {
            headers.push_str(name);
            headers.push_str(": ");
            headers.push_str(value);
            headers.push_str("\r\n");
        }
    }
    headers.push_str("\r\n");
    timeout(PROXY_WRITE_TIMEOUT, socket.write_all(headers.as_bytes()))
        .await
        .map_err(|_| ())?
        .map_err(|_| ())?;
    if request.head {
        return Ok(());
    }
    loop {
        let chunk = tokio::select! {
            biased;
            _ = token.cancelled() => return Err(()),
            chunk = timeout(PROXY_BODY_IDLE_TIMEOUT, response.chunk()) => {
                chunk.map_err(|_| ())?.map_err(|_| ())?
            }
        };
        let Some(chunk) = chunk else { break };
        let total = budget.fetch_add(chunk.len() as u64, Ordering::Relaxed) + chunk.len() as u64;
        if total > MAX_MEDIA_BYTES {
            return Err(());
        }
        timeout(PROXY_WRITE_TIMEOUT, socket.write_all(&chunk))
            .await
            .map_err(|_| ())?
            .map_err(|_| ())?;
    }
    let _ = socket.shutdown().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subtitles::network::{fetch, NetworkResponse};
    use url::Url;

    async fn read_request(socket: &mut TcpStream) -> String {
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
    async fn fixed_upstream_proxy_forwards_validated_ranges_without_response_secrets() {
        let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_address = upstream_listener.local_addr().unwrap();
        let (request_tx, request_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let (mut socket, _) = upstream_listener.accept().await.unwrap();
            request_tx.send(read_request(&mut socket).await).unwrap();
            socket
                .write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Type: video/x-matroska\r\nContent-Range: bytes 1-3/6\r\nContent-Length: 3\r\nSet-Cookie: session=top-secret\r\nX-Api-Key: top-secret\r\nConnection: close\r\n\r\nbcd")
                .await
                .unwrap();
        });
        let upstream_policy = NetworkPolicy::public()
            .with_allowed_host(format!("127.0.0.1:{}", upstream_address.port()));
        let parent = CancellationToken::new();
        let proxy = start_with_policy(
            &format!("http://127.0.0.1:{}/movie.mkv", upstream_address.port()),
            &parent,
            upstream_policy,
        )
        .await
        .unwrap();
        let proxy_url = Url::parse(&proxy.url).unwrap();
        let downstream_policy = NetworkPolicy::public().with_allowed_host(format!(
            "127.0.0.1:{}",
            proxy_url.port_or_known_default().unwrap()
        ));
        let response: NetworkResponse = fetch(
            NetworkRequest::range(&proxy.url, 1, Some(3)),
            &downstream_policy,
        )
        .await
        .unwrap();
        assert_eq!(response.status, 206);
        assert_eq!(response.body, b"bcd");
        assert!(!response.headers.contains_key("set-cookie"));
        assert!(!response.headers.contains_key("x-api-key"));
        let upstream_request = request_rx.await.unwrap().to_ascii_lowercase();
        assert!(upstream_request.contains("range: bytes=1-3"));
        assert!(!upstream_request.contains("authorization:"));
        drop(proxy);
        server.abort();
    }

    #[test]
    fn local_ranges_are_bounded_and_reject_ambiguous_forms() {
        assert_eq!(
            parse_range("bytes=1-3").unwrap(),
            ByteRange {
                start: 1,
                end: Some(3)
            }
        );
        assert_eq!(
            parse_range("bytes=4-").unwrap(),
            ByteRange {
                start: 4,
                end: None
            }
        );
        for value in [
            "bytes=-3",
            "bytes=3-1",
            "bytes=1-2,4-5",
            "items=1-2",
            "bytes=1-18446744073709551616",
        ] {
            assert!(parse_range(value).is_none(), "must reject {value}");
        }
    }

    #[tokio::test]
    async fn dropping_proxy_aborts_handlers_waiting_for_local_headers() {
        let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_port = upstream_listener.local_addr().unwrap().port();
        let policy =
            NetworkPolicy::public().with_allowed_host(format!("127.0.0.1:{upstream_port}"));
        let parent = CancellationToken::new();
        let proxy = start_with_policy(
            &format!("http://127.0.0.1:{upstream_port}/movie.mkv"),
            &parent,
            policy,
        )
        .await
        .unwrap();
        let address = Url::parse(&proxy.url)
            .unwrap()
            .socket_addrs(|| None)
            .unwrap()[0];
        let mut downstream = TcpStream::connect(address).await.unwrap();
        downstream
            .write_all(b"GET /media.mkv HTTP/1.1\r\nHost: localhost\r\n")
            .await
            .unwrap();
        drop(proxy);
        let mut buffer = [0u8; 1];
        let result = timeout(Duration::from_secs(2), downstream.read(&mut buffer)).await;
        assert!(result.is_ok(), "a proxy handler survived Drop");
        assert!(result.unwrap().map_or(true, |count| count == 0));
    }
}
