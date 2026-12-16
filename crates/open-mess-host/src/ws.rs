//! Module WebSockets (spec 8.3). The core holds the connections; each incoming text frame and the
//! close reach the module through its `events` export. Binary streams are polled by the guest.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{FutureExt, SinkExt, StreamExt};
use hyper_util::client::proxy::matcher::Matcher;
use rustls_platform_verifier::BuilderVerifierExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderName, HeaderValue, Uri, header};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream};

use crate::actor::{GuestEvent, Task};
use crate::hosts::HostList;
use crate::limits;
use crate::net::{HttpError, Net, blocked};

type Stream = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Frames the module sent that the connection has not written yet.
const SEND_QUEUE: usize = 16;
/// The status line and headers of a proxy's answer to CONNECT.
const MAX_PROXY_HEAD: usize = 8 * 1024;

fn network(e: impl ToString) -> HttpError {
    HttpError::Network(e.to_string())
}

/// A TCP connection to one of the checked addresses; all are tried at once and the first to
/// answer wins: trying them in turn would wait out an unreachable IPv6 address before IPv4
/// (localhost on Windows takes seconds).
async fn direct(addrs: &[SocketAddr]) -> Result<TcpStream, HttpError> {
    if addrs.is_empty() {
        return Err(network("no address"));
    }
    let attempts = addrs.iter().map(|addr| Box::pin(TcpStream::connect(*addr)));
    let (stream, _) = futures_util::future::select_ok(attempts).await.map_err(network)?;
    Ok(stream)
}

/// An HTTP CONNECT tunnel through the http:// `proxy` to `host:port`. The proxy's own address is
/// set by the system or the organisation and is not checked (spec 8.3, R5).
async fn tunnel(proxy: &Uri, auth: Option<&HeaderValue>, host: &str, port: u16) -> Result<TcpStream, HttpError> {
    let proxy_host = proxy.host().ok_or_else(|| network("the proxy has no host"))?.trim_matches(['[', ']']);
    let mut stream = TcpStream::connect((proxy_host, proxy.port_u16().unwrap_or(80))).await.map_err(network)?;
    let mut request = format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n");
    if let Some(auth) = auth {
        request.push_str(&format!("Proxy-Authorization: {}\r\n", auth.to_str().map_err(network)?));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).await.map_err(network)?;
    // The answer's head, a byte at a time so nothing of the tunnel is read past it.
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() >= MAX_PROXY_HEAD {
            return Err(network("the proxy's answer is too long"));
        }
        head.push(stream.read_u8().await.map_err(network)?);
    }
    if !(head.starts_with(b"HTTP/1.1 200") || head.starts_with(b"HTTP/1.0 200")) {
        let status = head.split(|&b| b == b'\r').next().unwrap_or_default();
        return Err(network(format!("the proxy refused: {}", String::from_utf8_lossy(status))));
    }
    Ok(stream)
}

/// Connects the way the system proxy settings say: through the proxy (HTTP CONNECT) when they
/// send this host through an http:// one, else directly to a checked address.
/// ponytail: the static settings, as for http.fetch; PAC/WPAD needs WinHTTP (see net.rs). An
/// https:// or SOCKS proxy is not spoken here and the socket is refused rather than sent around
/// the proxy the user set up; speak them if a network needs that.
async fn tcp(url: &url::Url, addrs: &[SocketAddr]) -> Result<TcpStream, HttpError> {
    let host = url.host_str().ok_or_else(|| blocked("the URL has no host"))?;
    let port = url.port_or_known_default().ok_or_else(|| blocked("the URL has no port"))?;
    // The settings know http and https; a WebSocket goes the way its handshake would.
    let scheme = if url.scheme() == "wss" { "https" } else { "http" };
    let target: Uri = format!("{scheme}://{host}:{port}/").parse().map_err(network)?;
    match Matcher::from_system().intercept(&target) {
        Some(proxy) if proxy.uri().scheme_str() == Some("http") => tunnel(proxy.uri(), proxy.basic_auth(), host, port).await,
        Some(_) => Err(network("the system proxy is not an http:// proxy, which WebSockets cannot use yet")),
        None => direct(addrs).await,
    }
}

/// Connects to a host on the module's list after the address check, with the system trust store.
async fn connect(net: &Net, hosts: &HostList, url: &str, headers: &[(String, String)]) -> Result<Stream, HttpError> {
    let url = url::Url::parse(url).map_err(|_| blocked("not a valid URL"))?;
    if !matches!(url.scheme(), "ws" | "wss") {
        return Err(blocked("only ws and wss URLs"));
    }
    let addrs = net.resolve(hosts, &url).await?;
    let mut request = url.as_str().into_client_request().map_err(network)?;
    for (name, value) in headers {
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| network("invalid header name"))?;
        if name == header::HOST {
            return Err(blocked("the Host header comes from the URL"));
        }
        request.headers_mut().append(name, HeaderValue::from_str(value).map_err(|_| network("invalid header value"))?);
    }
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .and_then(|builder| builder.with_platform_verifier())
        .map_err(|e| network(format!("TLS setup: {e}")))?
        .with_no_client_auth();
    let config = WebSocketConfig::default().max_message_size(Some(limits::MAX_WS_MESSAGE)).max_frame_size(Some(limits::MAX_WS_MESSAGE));
    #[cfg(any(test, feature = "test-support"))]
    if let Some(addr) = net.fake_sockets() {
        return fake(addr, request, config).await;
    }
    let handshake = async {
        let stream = tcp(&url, &addrs).await?;
        let connector = Connector::Rustls(Arc::new(tls));
        let (ws, _) = tokio_tungstenite::client_async_tls_with_config(request, stream, Some(config), Some(connector)).await.map_err(network)?;
        Ok(ws)
    };
    tokio::time::timeout(net.limits.connect_timeout, handshake).await.map_err(|_| HttpError::Timeout)?
}

/// Test support: the handshake with the loopback server at `addr` over plain ws; the request
/// keeps its `Host` and path (`Net::serving_websockets_from`).
#[cfg(any(test, feature = "test-support"))]
async fn fake(addr: SocketAddr, mut request: tungstenite::handshake::client::Request, config: WebSocketConfig) -> Result<Stream, HttpError> {
    let path = request.uri().path_and_query().map_or("/", |p| p.as_str()).to_string();
    *request.uri_mut() = format!("ws://{addr}{path}").parse().map_err(network)?;
    let stream = TcpStream::connect(addr).await.map_err(network)?;
    let (ws, _) = tokio_tungstenite::client_async_with_config(request, MaybeTlsStream::Plain(stream), Some(config)).await.map_err(network)?;
    Ok(ws)
}

/// Moves frames between one connection and the module until either side ends it.
async fn serve(conn: u32, mut ws: Stream, mut outgoing: mpsc::Receiver<String>, events: mpsc::Sender<GuestEvent>) {
    // A received frame waits here for room in the module's queue, without blocking the frames
    // the module sends meanwhile: a busy module that sends never waits on its own full queue.
    let mut waiting: Option<GuestEvent> = None;
    let reason = loop {
        tokio::select! {
            permit = events.reserve(), if waiting.is_some() => match (permit, waiting.take()) {
                (Ok(permit), Some(event)) => permit.send(event),
                _ => return,
            },
            frame = ws.next(), if waiting.is_none() => match frame {
                Some(Ok(Message::Text(text))) => waiting = Some(GuestEvent::WsMessage { conn, text: text.as_str().to_owned() }),
                Some(Ok(Message::Close(frame))) => break frame.map(|f| f.reason.as_str().to_owned()).unwrap_or_default(),
                // The contract carries text only; tungstenite answers pings itself.
                Some(Ok(_)) => {}
                Some(Err(tungstenite::Error::Capacity(_))) => break "message too large".to_string(),
                Some(Err(e)) => break e.to_string(),
                None => break "connection closed".to_string(),
            },
            text = outgoing.recv() => match text {
                Some(text) => {
                    if let Err(e) = ws.send(Message::text(text)).await {
                        break e.to_string();
                    }
                }
                None => return,
            },
        }
    };
    // Sends fail from here on instead of waiting for a socket that is gone. A frame that arrived
    // before the end still goes to the module, ahead of the close.
    drop(outgoing);
    if let Some(event) = waiting {
        events.send(event).await.ok();
    }
    events.send(GuestEvent::WsClosed { conn, reason }).await.ok();
}

enum Socket {
    Text { outgoing: mpsc::Sender<String>, _task: Task },
    Binary { stream: Box<Stream>, sign_in: bool },
}

const FAILED: &str = "WebSocket operation failed";
const CLOSED: &str = "the WebSocket is closed";
const WRONG_MODE: &str = "wrong WebSocket mode";

fn binary_error(error: tungstenite::Error) -> HttpError {
    use tungstenite::Error;
    match error {
        Error::Capacity(_) => HttpError::TooLarge,
        Error::AlreadyClosed | Error::ConnectionClosed | Error::Protocol(tungstenite::error::ProtocolError::ResetWithoutClosingHandshake) => {
            network(CLOSED)
        }
        Error::Io(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => network(CLOSED),
        _ => network(FAILED),
    }
}

/// One module instance's open WebSockets; dropping it closes them.
#[derive(Default)]
pub(crate) struct Sockets {
    open: HashMap<u32, Socket>,
    last: u32,
}

impl Sockets {
    fn check_capacity(&self) -> Result<(), HttpError> {
        if self.open.len() >= limits::MAX_SOCKETS {
            return Err(blocked(format!("at most {} open WebSockets", limits::MAX_SOCKETS)));
        }
        Ok(())
    }

    fn next_handle(&mut self) -> u32 {
        // At most MAX_SOCKETS live handles, even across a wrap.
        loop {
            self.last = self.last.wrapping_add(1).max(1);
            if !self.open.contains_key(&self.last) {
                return self.last;
            }
        }
    }

    pub(crate) async fn open(
        &mut self,
        net: &Net,
        hosts: &HostList,
        url: &str,
        headers: &[(String, String)],
        events: &mpsc::Sender<GuestEvent>,
    ) -> Result<u32, HttpError> {
        self.check_capacity()?;
        let ws = connect(net, hosts, url, headers).await?;
        let conn = self.next_handle();
        let (outgoing, queue) = mpsc::channel(SEND_QUEUE);
        let task = Task(tokio::spawn(serve(conn, ws, queue, events.clone())));
        self.open.insert(conn, Socket::Text { outgoing, _task: task });
        Ok(conn)
    }

    pub(crate) async fn send(&mut self, conn: u32, text: String) -> Result<(), HttpError> {
        if text.len() > limits::MAX_WS_MESSAGE {
            return Err(HttpError::TooLarge);
        }
        let socket = self.open.get(&conn).ok_or_else(|| network("no such WebSocket"))?;
        let Socket::Text { outgoing, .. } = socket else { return Err(blocked(WRONG_MODE)) };
        outgoing.send(text).await.map_err(|_| network(CLOSED))
    }

    pub(crate) async fn open_binary(
        &mut self,
        net: &Net,
        hosts: &HostList,
        url: &str,
        headers: &[(String, String)],
        sign_in: bool,
    ) -> Result<u32, HttpError> {
        self.check_capacity()?;
        let stream = connect(net, hosts, url, headers).await.map_err(|error| match error {
            HttpError::Network(_) => network(FAILED),
            other => other,
        })?;
        Ok(self.insert_binary(stream, sign_in))
    }

    fn insert_binary(&mut self, stream: Stream, sign_in: bool) -> u32 {
        let conn = self.next_handle();
        self.open.insert(conn, Socket::Binary { stream: Box::new(stream), sign_in });
        conn
    }

    fn binary(&mut self, conn: u32, sign_in: bool) -> Result<&mut Stream, HttpError> {
        match self.open.get_mut(&conn) {
            Some(Socket::Binary { sign_in: false, .. }) if sign_in => Err(blocked("WebSocket outside this sign-in")),
            Some(Socket::Binary { stream, .. }) => Ok(stream),
            Some(Socket::Text { .. }) => Err(blocked(WRONG_MODE)),
            None => Err(network("no such WebSocket")),
        }
    }

    pub(crate) async fn send_binary(&mut self, conn: u32, sign_in: bool, data: Vec<u8>) -> Result<(), HttpError> {
        let stream = self.binary(conn, sign_in)?;
        if data.len() > limits::MAX_WS_MESSAGE {
            return Err(HttpError::TooLarge);
        }
        if let Err(error) = stream.send(Message::binary(data)).await {
            self.close(conn);
            return Err(binary_error(error));
        }
        Ok(())
    }

    pub(crate) async fn receive_binary(&mut self, conn: u32, sign_in: bool, wait_ms: u32) -> Result<Option<Vec<u8>>, HttpError> {
        let next = self.binary(conn, sign_in)?.next();
        let frame = if wait_ms == 0 {
            next.now_or_never()
        } else {
            tokio::time::timeout(Duration::from_millis(u64::from(wait_ms.min(100))), next).await.ok()
        };
        let Some(frame) = frame else { return Ok(None) };
        let failure = match frame {
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => return Ok(None),
            Some(Ok(Message::Binary(data))) => return Ok(Some(data.to_vec())),
            None | Some(Ok(Message::Close(_))) => network(CLOSED),
            Some(Ok(_)) => network("expected a binary message"),
            Some(Err(error)) => binary_error(error),
        };
        self.close(conn);
        Err(failure)
    }

    pub(crate) fn guest_close(&mut self, conn: u32, sign_in: bool) {
        if sign_in && matches!(self.open.get(&conn), Some(Socket::Binary { sign_in: false, .. })) {
            return;
        }
        self.close(conn);
    }

    pub(crate) fn discard_write(&mut self, conn: u32, sign_in: bool) {
        if self.binary(conn, sign_in).is_ok() {
            self.close(conn);
        }
    }

    pub(crate) fn finish_sign_in(&mut self) {
        self.open.retain(|_, socket| !matches!(socket, Socket::Binary { sign_in: true, .. }));
    }

    /// Drops a connection: one the module closes, or one the server has closed.
    pub(crate) fn close(&mut self, conn: u32) {
        self.open.remove(&conn);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn wrapped_handles_skip_live_connections() {
        let mut sockets = Sockets { last: u32::MAX, ..Default::default() };
        assert_eq!(sockets.next_handle(), 1);
        assert_eq!(sockets.next_handle(), 2);
    }

    #[tokio::test]
    async fn binary_poll_preserves_bytes_and_never_exposes_peer_text() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let peer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            assert_eq!(socket.next().await.unwrap().unwrap(), Message::binary(vec![255, 0]));
            socket.send(Message::binary(Vec::new())).await.unwrap();
            socket.send(Message::text("untrusted")).await.unwrap();
        });
        let url = format!("ws://localhost:{}/", addr.port());
        let (stream, _) = tokio_tungstenite::client_async(url, MaybeTlsStream::Plain(TcpStream::connect(addr).await.unwrap())).await.unwrap();
        let mut sockets = Sockets::default();
        let id = sockets.insert_binary(stream, false);
        sockets.last = u32::MAX;
        assert_ne!(sockets.next_handle(), id);
        assert_eq!(sockets.receive_binary(id, true, 0).await, Err(blocked("WebSocket outside this sign-in")));
        sockets.guest_close(id, true);
        assert_eq!(sockets.receive_binary(id, false, 0).await.unwrap(), None);
        sockets.send_binary(id, false, vec![255, 0]).await.unwrap();
        peer.await.unwrap();
        assert_eq!(sockets.receive_binary(id, false, 100).await.unwrap(), Some(Vec::new()));
        assert_eq!(sockets.receive_binary(id, false, 100).await, Err(network("expected a binary message")));
        assert_eq!(sockets.receive_binary(id, false, 0).await, Err(network("no such WebSocket")));
    }

    /// A proxy that answers one CONNECT with `answer`, reports the request head and then relays
    /// bytes to `upstream`.
    async fn proxy(answer: &'static str, upstream: SocketAddr) -> (Uri, tokio::sync::oneshot::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri = format!("http://{}", listener.local_addr().unwrap()).parse().unwrap();
        let (report, head) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut client, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(client.read_u8().await.unwrap());
            }
            report.send(String::from_utf8(request).unwrap()).unwrap();
            client.write_all(answer.as_bytes()).await.unwrap();
            let mut server = TcpStream::connect(upstream).await.unwrap();
            tokio::io::copy_bidirectional(&mut client, &mut server).await.ok();
        });
        (uri, head)
    }

    #[tokio::test]
    async fn websocket_goes_through_an_http_proxy() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(message)) = ws.next().await {
                if message.is_text() {
                    ws.send(Message::text("pong")).await.unwrap();
                }
            }
        });
        let (uri, head) = proxy("HTTP/1.1 200 Connection established\r\n\r\n", server).await;
        let stream = tunnel(&uri, None, "chat.example.com", server.port()).await.unwrap();
        let url = format!("ws://chat.example.com:{}/", server.port());
        let (mut ws, _) = tokio_tungstenite::client_async(url, stream).await.unwrap();
        ws.send(Message::text("ping")).await.unwrap();
        assert_eq!(ws.next().await.unwrap().unwrap(), Message::text("pong"));
        assert!(head.await.unwrap().starts_with(&format!("CONNECT chat.example.com:{} HTTP/1.1\r\n", server.port())));
    }

    #[tokio::test]
    async fn proxy_refusal_is_a_network_error() {
        let (uri, _head) = proxy("HTTP/1.1 407 Proxy Authentication Required\r\n\r\n", "127.0.0.1:9".parse().unwrap()).await;
        let result = tunnel(&uri, None, "chat.example.com", 443).await;
        assert!(matches!(&result, Err(HttpError::Network(why)) if why.contains("407")), "{:?}", result.err());
    }
}
