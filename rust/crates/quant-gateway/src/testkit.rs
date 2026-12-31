//! Test-only mock WebSocket and HTTP servers for deterministic adapter tests.
//!
//! Enabled via the `testkit` feature. Both servers bind `127.0.0.1:0` so tests
//! never touch public networks or require credentials.

use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

type BoxedWsHandlerFuture = std::pin::Pin<Box<dyn Future<Output = ()> + Send>>;
type BoxedWsHandler = Arc<dyn Fn(WsSession) -> BoxedWsHandlerFuture + Send + Sync>;

/// A scripted WebSocket server that accepts any number of connections.
#[derive(Debug)]
pub struct MockWsServer {
    /// `ws://127.0.0.1:<port>/ws`
    pub url: String,
    handle: JoinHandle<()>,
}

impl MockWsServer {
    /// Start a server; `handler` is invoked once per accepted connection.
    pub async fn start<F, Fut>(handler: F) -> std::io::Result<Self>
    where
        F: Fn(WsSession) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let handler: BoxedWsHandler = Arc::new(move |session| Box::pin(handler(session)));
        let handle = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let Ok(ws) = tokio_tungstenite::accept_async(stream).await else {
                        return;
                    };
                    handler(WsSession::new(ws)).await;
                });
            }
        });
        Ok(Self {
            url: format!("ws://{addr}/ws"),
            handle,
        })
    }

    /// Stop accepting connections and abort the accept loop.
    pub fn shutdown(self) {
        self.handle.abort();
    }
}

/// Server-side view of one accepted WebSocket connection.
#[derive(Debug)]
pub struct WsSession {
    ws: WebSocketStream<TcpStream>,
}

impl WsSession {
    fn new(ws: WebSocketStream<TcpStream>) -> Self {
        Self { ws }
    }

    /// Send a text frame. Returns `false` when the peer is gone.
    pub async fn send_text(&mut self, text: impl Into<String>) -> bool {
        self.ws
            .send(Message::Text(text.into().into()))
            .await
            .is_ok()
    }

    /// Send a JSON-serializable payload as a text frame.
    pub async fn send_json<T: Serialize>(&mut self, value: &T) -> bool {
        match serde_json::to_string(value) {
            Ok(text) => self.send_text(text).await,
            Err(_) => false,
        }
    }

    /// Send a protocol-level ping frame.
    pub async fn send_ping(&mut self, payload: &'static [u8]) -> bool {
        self.ws
            .send(Message::Ping(payload.to_vec().into()))
            .await
            .is_ok()
    }

    /// Send a close frame.
    pub async fn close(&mut self) {
        let _ = self.ws.close(None).await;
    }

    /// Receive the next text/binary message within `timeout`.
    ///
    /// Control frames (ping/pong) are handled transparently; `None` means the
    /// timeout elapsed or the peer closed the connection.
    pub async fn recv_text(&mut self, timeout: Duration) -> Option<String> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let next = tokio::time::timeout(remaining, self.ws.next()).await.ok()?;
            match next {
                Some(Ok(Message::Text(text))) => return Some(text.to_string()),
                Some(Ok(Message::Binary(bytes))) => {
                    return Some(String::from_utf8_lossy(&bytes).into_owned());
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                Some(Ok(Message::Close(_))) | None => return None,
                Some(Err(_)) => return None,
                Some(Ok(Message::Frame(_))) => continue,
            }
        }
    }

    /// Receive and parse one JSON message within `timeout`.
    pub async fn recv_json(&mut self, timeout: Duration) -> Option<serde_json::Value> {
        let text = self.recv_text(timeout).await?;
        serde_json::from_str(&text).ok()
    }
}

/// Minimal HTTP request captured by [`MockHttpServer`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: String,
    pub path: String,
    pub query: String,
    pub headers: HashMap<String, String>,
    pub body: String,
}

impl HttpRequest {
    /// Query parameter value by key (no percent-decoding; mock URLs are ASCII).
    #[must_use]
    pub fn query_param(&self, key: &str) -> Option<&str> {
        self.query.split('&').find_map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            (name == key).then_some(value)
        })
    }
}

/// Minimal HTTP response returned by [`MockHttpServer`].
#[derive(Clone, Debug)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl HttpResponse {
    /// JSON response with `Content-Type: application/json`.
    pub fn json<T: Serialize>(status: u16, body: &T) -> Self {
        let body = serde_json::to_string(body).unwrap_or_else(|_| "null".into());
        Self {
            status,
            headers: vec![("Content-Type".into(), "application/json".into())],
            body,
        }
    }

    /// Plain text response.
    pub fn text(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".into(), "text/plain".into())],
            body: body.into(),
        }
    }

    /// Add a response header.
    #[must_use]
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
}

/// Tiny HTTP/1.1 server for scripted REST responses (one request per connection).
#[derive(Debug)]
pub struct MockHttpServer {
    /// Base URL without trailing slash, e.g. `http://127.0.0.1:34567`.
    pub base_url: String,
    handle: JoinHandle<()>,
}

impl MockHttpServer {
    /// Start a server; `handler` maps every request to a response.
    pub async fn start<F>(handler: F) -> std::io::Result<Self>
    where
        F: Fn(HttpRequest) -> HttpResponse + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr: SocketAddr = listener.local_addr()?;
        let handle_arc: Arc<dyn Fn(HttpRequest) -> HttpResponse + Send + Sync> = Arc::new(handler);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let handler = Arc::clone(&handle_arc);
                tokio::spawn(async move {
                    serve_http_connection(stream, handler).await;
                });
            }
        });
        Ok(Self {
            base_url: format!("http://{addr}"),
            handle,
        })
    }

    /// Stop accepting connections.
    pub fn shutdown(self) {
        self.handle.abort();
    }
}

async fn serve_http_connection(
    mut stream: TcpStream,
    handler: Arc<dyn Fn(HttpRequest) -> HttpResponse + Send + Sync>,
) {
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 4096];
    let header_end = loop {
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
        }
        if let Some(pos) = find_subslice(&buffer, b"\r\n\r\n") {
            break pos;
        }
        if buffer.len() > 64 * 1024 {
            return;
        }
    };

    let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let target = parts.next().unwrap_or_default().to_owned();
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path.to_owned(), query.to_owned()),
        None => (target, String::new()),
    };
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    let content_length: usize = headers
        .get("content-length")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let mut body_bytes = buffer[header_end + 4..].to_vec();
    while body_bytes.len() < content_length {
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => body_bytes.extend_from_slice(&chunk[..n]),
        }
    }
    body_bytes.truncate(content_length);

    let request = HttpRequest {
        method,
        path,
        query,
        headers,
        body: String::from_utf8_lossy(&body_bytes).into_owned(),
    };
    let response = handler(request);

    let reason = match response.status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        418 => "I'm a teapot",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        _ => "Status",
    };
    let mut raw = format!(
        "HTTP/1.1 {} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
        response.status,
        response.body.len()
    );
    for (name, value) in &response.headers {
        raw.push_str(&format!("{name}: {value}\r\n"));
    }
    raw.push_str("\r\n");
    raw.push_str(&response.body);
    let _ = stream.write_all(raw.as_bytes()).await;
    let _ = stream.shutdown().await;
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}
