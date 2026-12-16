//! WebSocket frames, timers and host events, against a local WebSocket server. The test-echo
//! module logs what its `events` export receives; the tests read those logs. Binary sockets (spec
//! 2026-12-16-binary-websocket) have no events: the module polls them, through its `steps` tool.

// clippy.toml allows unwrap in #[test] functions only; the server and log helpers are test code too.
#![allow(clippy::unwrap_used)]

mod common;

use std::net::SocketAddr;
use std::sync::{Mutex, Once};
use std::time::{Duration, Instant};

use common::{Peer, context_with_events, load, steps, wasm};
use futures_util::{SinkExt, StreamExt};
use open_mess_host::{Engine, HostError, HostEvent, ModuleHandle, ModuleState, SessionState, limits};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

static LOGS: Mutex<Vec<u8>> = Mutex::new(Vec::new());

struct Capture;

impl std::io::Write for Capture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        LOGS.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn capture_logs() {
    static INIT: Once = Once::new();
    INIT.call_once(|| tracing_subscriber::fmt().with_writer(|| Capture).with_max_level(tracing::Level::DEBUG).init());
}

fn logs() -> String {
    String::from_utf8_lossy(&LOGS.lock().unwrap()).into_owned()
}

async fn wait_for_log(needle: &str) -> bool {
    for _ in 0..100 {
        if logs().contains(needle) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

#[derive(Clone, Copy)]
enum Server {
    /// Answers every text frame with "pong-<port>".
    Pong,
    /// Answers every text frame with one 5 MiB frame.
    Big,
    /// Sends 100 frames as soon as a client connects, then reads.
    Flood,
}

async fn ws_server(kind: Server) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else { return };
                if let Server::Flood = kind {
                    for _ in 0..100 {
                        if ws.send(Message::text("flood")).await.is_err() {
                            return;
                        }
                    }
                }
                while let Some(Ok(message)) = ws.next().await {
                    let reply = match kind {
                        Server::Pong => format!("pong-{}", addr.port()),
                        Server::Big => "x".repeat(5 * 1024 * 1024),
                        Server::Flood => continue,
                    };
                    if message.is_text() && ws.send(Message::text(reply)).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    addr
}

async fn echo() -> ModuleHandle {
    capture_logs();
    load(&Engine::with_limits(limits::for_tests()).unwrap(), "open_mess_test_echo").await
}

async fn open(module: &ModuleHandle, url: String) -> String {
    module.call("a", "ws", &format!(r#"{{"url":"{url}"}}"#)).await.unwrap()
}

#[tokio::test]
async fn ws_frames_reach_the_module() {
    let addr = ws_server(Server::Pong).await;
    let module = echo().await;
    assert_eq!(open(&module, format!("ws://localhost:{}", addr.port())).await, r#"{"conn":1}"#);
    let line = format!("ws 1 message pong-{}", addr.port());
    assert!(wait_for_log(&line).await, "no {line:?} in:\n{}", logs());
}

#[tokio::test]
async fn ws_host_not_on_list_is_blocked() {
    let addr = ws_server(Server::Pong).await;
    let module = echo().await;
    // test-echo lists only "localhost".
    assert_eq!(open(&module, format!("ws://{addr}")).await, r#"{"error":"blocked"}"#);
    assert_eq!(open(&module, format!("http://localhost:{}", addr.port())).await, r#"{"error":"blocked"}"#);
}

#[tokio::test]
async fn fifth_socket_is_refused() {
    let addr = ws_server(Server::Pong).await;
    let module = echo().await;
    let url = format!("ws://localhost:{}", addr.port());
    for conn in 1..=limits::MAX_SOCKETS {
        assert_eq!(open(&module, url.clone()).await, format!(r#"{{"conn":{conn}}}"#));
    }
    assert_eq!(open(&module, url).await, r#"{"error":"blocked"}"#);
}

#[tokio::test]
async fn oversized_frame_closes_the_socket() {
    let addr = ws_server(Server::Big).await;
    let module = echo().await;
    assert_eq!(open(&module, format!("ws://localhost:{}", addr.port())).await, r#"{"conn":1}"#);
    assert!(wait_for_log("ws 1 closed message too large").await, "{}", logs());
}

#[tokio::test]
async fn a_busy_module_still_sends_when_its_events_pile_up() {
    // The server's 100 frames fill the module's event queue while it is busy; its 40 frames must
    // still go out instead of waiting for a socket that waits for the module.
    let addr = ws_server(Server::Flood).await;
    let module = echo().await;
    let url = format!("ws://localhost:{}", addr.port());
    assert_eq!(module.call("a", "ws-burst", &format!(r#"{{"url":"{url}"}}"#)).await.unwrap(), r#"{"sent":40}"#);
}

#[tokio::test]
async fn a_crash_closes_the_instances_sockets() {
    let addr = ws_server(Server::Pong).await;
    let module = echo().await;
    let url = format!("ws://localhost:{}", addr.port());
    for conn in 1..=limits::MAX_SOCKETS {
        assert_eq!(open(&module, url.clone()).await, format!(r#"{{"conn":{conn}}}"#));
    }
    assert!(matches!(module.call("a", "trap", "{}").await, Err(HostError::Crashed(_))));
    // A fresh instance: its sockets start over and the old ones no longer count.
    for conn in 1..=limits::MAX_SOCKETS {
        assert_eq!(open(&module, url.clone()).await, format!(r#"{{"conn":{conn}}}"#));
    }
}

#[tokio::test]
async fn the_manifest_call_logs_nothing() {
    // Its imports reach nothing (storage.rs), its log neither: a module waiting for approval never
    // writes the daemon's log file.
    // The manifest runs inside the load, so its log would be in by now.
    let _module = echo().await;
    assert!(!logs().contains("the manifest's log line"), "{}", logs());
}

#[tokio::test]
async fn timer_fires_once() {
    let module = echo().await;
    assert_eq!(module.call("a", "timer", "{}").await.unwrap(), "{}");
    assert!(wait_for_log("timer 7").await, "{}", logs());
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(logs().matches("timer 7").count(), 1, "{}", logs());
}

#[tokio::test]
async fn message_arrived_becomes_host_event() {
    let (context, mut events) = context_with_events();
    let engine = Engine::with_limits(limits::for_tests()).unwrap();
    let module = engine.load(&wasm("open_mess_test_echo"), context).await.unwrap();
    assert_eq!(module.call("a", "message", r#"{"text":"hi"}"#).await.unwrap(), "{}");
    let session = HostEvent::Session { module: "test-echo".to_string(), account: "a".to_string(), state: SessionState::Online };
    assert_eq!(events.recv().await, Some(session));
    let Some(HostEvent::MessageArrived(message)) = events.recv().await else { panic!("no message event") };
    assert_eq!((message.module.as_str(), message.account.as_str(), message.conversation.as_str()), ("test-echo", "a", "c"));
    assert_eq!((message.message.as_str(), message.sender.as_str()), ("hi", "p1"));
    assert!(message.mentions_me && !message.own && !message.direct);
    // An event larger than the cap is dropped: only the session event comes through.
    let huge = "x".repeat(limits::MAX_EVENT_TEXT + 1);
    assert_eq!(module.call("a", "message", &format!(r#"{{"text":"{huge}"}}"#)).await.unwrap(), "{}");
    assert!(matches!(events.recv().await, Some(HostEvent::Session { .. })));
    assert!(events.try_recv().is_err());
}

/// Whether the log has `needle` after waiting `ms` (for a thing that should not happen).
async fn log_after(needle: &str, ms: u64) -> bool {
    tokio::time::sleep(Duration::from_millis(ms)).await;
    logs().contains(needle)
}

#[tokio::test]
async fn paused_module_gets_no_timer_events() {
    let module = echo().await;
    module.pause_events().await.unwrap();
    assert_eq!(module.call("a", "timer-at", r#"{"id":21}"#).await.unwrap(), "{}");
    assert!(!log_after("timer 21", 500).await, "{}", logs());
    module.resume_events().await.unwrap();
}

#[tokio::test]
async fn resume_delivers_queued_events() {
    let module = echo().await;
    module.pause_events().await.unwrap();
    module.call("a", "timer-at", r#"{"id":22}"#).await.unwrap();
    assert!(!log_after("timer 22", 400).await, "{}", logs());
    module.resume_events().await.unwrap();
    assert!(wait_for_log("timer 22").await, "{}", logs());
    assert_eq!(logs().matches("timer 22").count(), 1, "{}", logs());
}

// Multi-threaded: the busy handler must not keep the test from looking at the log meanwhile.
#[tokio::test(flavor = "multi_thread")]
async fn pause_waits_for_a_running_event_handler() {
    let module = echo().await;
    module.call("a", "timer-at", r#"{"id":8}"#).await.unwrap();
    // The handler for timer 8 is busy for 1 s, under the tests' call limit; pausing must not
    // answer before it is done.
    assert!(wait_for_log("timer 8").await, "{}", logs());
    assert!(!logs().contains("timer 8 done"), "{}", logs());
    module.pause_events().await.unwrap();
    assert!(logs().contains("timer 8 done"), "{}", logs());
    module.resume_events().await.unwrap();
}

#[tokio::test]
async fn tool_calls_work_while_paused() {
    let module = echo().await;
    module.pause_events().await.unwrap();
    assert_eq!(module.call("a", "echo", "{}").await.unwrap(), "{}");
    module.resume_events().await.unwrap();
    assert_eq!(module.call("a", "echo", "{}").await.unwrap(), "{}");
}

#[tokio::test]
async fn crashes_since_load_survive_a_successful_call() {
    let module = echo().await;
    assert_eq!(module.crashes_since_load(), 0);
    assert!(matches!(module.call("a", "trap", "{}").await, Err(HostError::Crashed(_))));
    assert_eq!(module.crashes_since_load(), 1);
    // A good call resets the crashes in a row, not the count since load.
    assert_eq!(module.call("a", "echo", "{}").await.unwrap(), "{}");
    assert_eq!(module.state(), open_mess_host::ModuleState::Running);
    assert_eq!(module.crashes_since_load(), 1);
    assert!(matches!(module.call("a", "trap", "{}").await, Err(HostError::Crashed(_))));
    assert_eq!(module.crashes_since_load(), 2);
}

/// A binary socket from `module` to `peer`.
async fn binary(module: &ModuleHandle, peer: &Peer) -> u64 {
    let (trace, conn) = steps(module, json!([{"op": "open", "url": peer.url()}])).await;
    assert_eq!(trace, json!(["ok"]));
    conn
}

/// A step that polls `conn` until a message or an error, for a few seconds at most.
fn poll(conn: u64) -> Value {
    json!({"op": "receive", "conn": conn, "tries": 50})
}

/// A step that looks at `conn` once, without waiting.
fn peek(conn: u64) -> Value {
    json!({"op": "receive", "conn": conn, "wait": 0, "tries": 1})
}

const NO_SUCH: &str = "network: no such WebSocket";
const WRONG_MODE: &str = "blocked: wrong WebSocket mode";

#[tokio::test]
async fn a_stalled_binary_write_discards_the_stream() {
    // Complete the handshake, then keep the peer alive without reading a single frame.
    let listener = tokio::net::TcpSocket::new_v4().unwrap();
    listener.set_recv_buffer_size(4096).unwrap();
    listener.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let listener = listener.listen(1).unwrap();
    let url = format!("ws://localhost:{}", listener.local_addr().unwrap().port());
    let module = echo().await;
    let handshake = async {
        let (stream, _) = listener.accept().await.unwrap();
        tokio_tungstenite::accept_async(stream).await.unwrap()
    };
    let ((opened, conn), _peer) =
        tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(steps(&module, json!([{"op": "open", "url": url}])), handshake) })
            .await
            .unwrap();
    assert_eq!(opened, json!(["ok"]));
    // Allow room for the local TCP send buffer on systems that accept a full message.
    for _ in 0..4 {
        let (sent, _) = steps(&module, json!([{"op": "send", "conn": conn, "size": limits::MAX_WS_MESSAGE}])).await;
        if sent == json!(["timeout"]) {
            let (again, _) = steps(&module, json!([{"op": "send", "conn": conn, "data": [1]}])).await;
            assert_eq!(again, json!([NO_SUCH]));
            assert_eq!(module.crashes_since_load(), 0);
            return;
        }
        assert_eq!(sent, json!(["ok"]));
    }
    panic!("the peer never read but the writer never stalled");
}

#[tokio::test]
async fn binary_messages_go_both_ways_one_per_poll() {
    let mut peer = Peer::start().await;
    let module = echo().await;
    let conn = binary(&module, &peer).await;
    // Bytes no text frame could carry.
    let (trace, _) = steps(&module, json!([{"op": "send", "conn": conn, "data": [0, 255, 254, 128]}])).await;
    assert_eq!(trace, json!(["ok"]));
    assert_eq!(peer.heard().await, (0, Some(Message::binary(vec![0, 255, 254, 128]))));
    // Nothing came yet, which is not an empty message.
    assert_eq!(steps(&module, json!([peek(conn)])).await.0, json!([null]));
    peer.say(0, Message::binary(vec![255, 0, 128]));
    peer.say(0, Message::binary(Vec::new()));
    peer.say(0, Message::binary(vec![1]));
    // Nothing is lost after the empty poll: each poll gives one message, in the order sent.
    let trace = steps(&module, json!([poll(conn), poll(conn), poll(conn), peek(conn)])).await.0;
    assert_eq!(trace, json!([[255, 0, 128], [], [1], null]));
}

#[tokio::test]
async fn an_idle_poll_waits_100_ms_at_most() {
    let peer = Peer::start().await;
    let module = echo().await;
    let conn = binary(&module, &peer).await;
    let idle = |wait: u64| {
        let module = module.clone();
        async move {
            let started = Instant::now();
            let trace = steps(&module, json!([{"op": "receive", "conn": conn, "wait": wait, "tries": 1}])).await.0;
            assert_eq!(trace, json!([null]));
            started.elapsed()
        }
    };
    // A wait is a wait, and one longer than 100 ms is cut to that: far below the 8 s asked for.
    assert!(idle(100).await >= Duration::from_millis(50));
    assert!(idle(8000).await < Duration::from_secs(3));
    // The socket is as it was.
    peer.say(0, Message::binary(vec![1]));
    assert_eq!(steps(&module, json!([poll(conn)])).await.0, json!([[1]]));
}

#[tokio::test]
async fn a_ping_is_answered_and_is_no_message() {
    let mut peer = Peer::start().await;
    let module = echo().await;
    let conn = binary(&module, &peer).await;
    peer.say(0, Message::Ping("p".into()));
    peer.say(0, Message::binary(vec![1]));
    // The module sees only the message; its polls drive the answer to the ping.
    assert_eq!(steps(&module, json!([poll(conn), peek(conn), peek(conn)])).await.0, json!([[1], null, null]));
    assert_eq!(peer.heard().await, (0, Some(Message::Pong("p".into()))));
}

#[tokio::test]
async fn queued_binary_messages_come_before_the_close() {
    let peer = Peer::start().await;
    let module = echo().await;
    let conn = binary(&module, &peer).await;
    peer.say(0, Message::binary(vec![1]));
    peer.say(0, Message::binary(vec![2]));
    peer.say(0, Message::Close(None));
    let closed = "network: the WebSocket is closed";
    let send = json!({"op": "send", "conn": conn, "data": [3]});
    // After the close the socket is gone: its handle names nothing.
    let trace = steps(&module, json!([poll(conn), poll(conn), poll(conn), poll(conn), send])).await.0;
    assert_eq!(trace, json!([[1], [2], closed, NO_SUCH, NO_SUCH]));
    // And its place is free.
    for _ in 0..limits::MAX_SOCKETS {
        binary(&module, &peer).await;
    }
}

#[tokio::test]
async fn abrupt_eof_and_a_refused_handshake_use_fixed_errors() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let module = echo().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://localhost:{}", listener.local_addr().unwrap().port());
    let peer = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        drop(tokio_tungstenite::accept_async(stream).await.unwrap());
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") && request.len() < 8192 {
            request.push(stream.read_u8().await.unwrap());
        }
        stream.write_all(b"HTTP/1.1 403 Refused\r\nContent-Length: 9\r\n\r\nuntrusted").await.unwrap();
    });
    let open = json!({"op": "open", "url": url});
    let (trace, _) = steps(&module, json!([open, {"op": "receive"}, {"op": "receive"}, open])).await;
    assert_eq!(trace, json!(["ok", "network: the WebSocket is closed", NO_SUCH, "network: WebSocket operation failed"]));
    peer.await.unwrap();
}

#[tokio::test]
async fn a_text_frame_ends_a_binary_socket() {
    let peer = Peer::start().await;
    let module = echo().await;
    let conn = binary(&module, &peer).await;
    peer.say(0, Message::text("hello"));
    assert_eq!(steps(&module, json!([poll(conn), poll(conn)])).await.0, json!(["network: expected a binary message", NO_SUCH]));
}

#[tokio::test]
async fn oversized_binary_messages_are_refused_both_ways() {
    let mut peer = Peer::start().await;
    let module = echo().await;
    let conn = binary(&module, &peer).await;
    // Too large to send: refused before anything is written, so the socket still works.
    let large = json!({"op": "send", "conn": conn, "size": limits::MAX_WS_MESSAGE + 1});
    let small = json!({"op": "send", "conn": conn, "data": [1]});
    assert_eq!(steps(&module, json!([large, small])).await.0, json!(["too-large", "ok"]));
    assert_eq!(peer.heard().await, (0, Some(Message::binary(vec![1]))));
    // Too large to receive: the socket ends.
    peer.say(0, Message::binary(vec![0; limits::MAX_WS_MESSAGE + 1]));
    assert_eq!(steps(&module, json!([poll(conn), poll(conn)])).await.0, json!(["too-large", NO_SUCH]));
    assert_eq!(module.state(), ModuleState::Running);
}

#[tokio::test]
async fn the_wrong_mode_or_handle_fails_without_touching_a_socket() {
    let mut peer = Peer::start().await;
    let module = echo().await;
    // Connection 0 is a text socket, which says "ping" as it opens; connection 1 is binary.
    let opened: Value = serde_json::from_str(&open(&module, peer.url()).await).unwrap();
    let text = opened["conn"].as_u64().unwrap();
    assert_eq!(peer.heard().await, (0, Some(Message::text("ping"))));
    let conn = binary(&module, &peer).await;
    let unknown = u64::from(u32::MAX);
    let trace = steps(
        &module,
        json!([
            {"op": "send", "conn": text, "data": [1]},
            {"op": "receive", "conn": text, "tries": 1},
            {"op": "text", "conn": conn, "text": "x"},
            {"op": "send", "conn": unknown, "data": [1]},
            {"op": "receive", "conn": unknown, "tries": 1},
        ]),
    )
    .await
    .0;
    assert_eq!(trace, json!([WRONG_MODE, WRONG_MODE, WRONG_MODE, NO_SUCH, NO_SUCH]));
    // Both sockets work as before, and the peer got nothing of the refused sends.
    let trace = steps(&module, json!([{"op": "text", "conn": text, "text": "again"}, {"op": "send", "conn": conn, "data": [2]}])).await.0;
    assert_eq!(trace, json!(["ok", "ok"]));
    let mut heard = vec![peer.heard().await, peer.heard().await];
    heard.sort_by_key(|(connection, _)| *connection);
    assert_eq!(heard, [(0, Some(Message::text("again"))), (1, Some(Message::binary(vec![2])))]);
    assert!(peer.quiet());
}

#[tokio::test]
async fn text_and_binary_sockets_share_the_limit() {
    let peer = Peer::start().await;
    let module = echo().await;
    let full = format!("blocked: at most {} open WebSockets", limits::MAX_SOCKETS);
    let open_binary = json!({"op": "open", "url": peer.url()});
    let mut last = 0;
    for socket in 0..limits::MAX_SOCKETS {
        if socket % 2 == 0 {
            assert!(open(&module, peer.url()).await.starts_with(r#"{"conn":"#));
        } else {
            last = binary(&module, &peer).await;
        }
    }
    assert_eq!(steps(&module, json!([open_binary])).await.0, json!([full]));
    assert_eq!(open(&module, peer.url()).await, r#"{"error":"blocked"}"#);
    // Closing a binary socket frees its place; closing it again does nothing.
    let close = json!({"op": "close", "conn": last});
    assert_eq!(steps(&module, json!([close, close, open_binary, open_binary])).await.0, json!(["ok", "ok", "ok", full]));
}

#[tokio::test]
async fn binary_socket_to_a_host_not_on_the_list_is_blocked() {
    let mut peer = Peer::start().await;
    let module = echo().await;
    // test-echo lists only "localhost".
    for url in [peer.unlisted_url(), peer.url().replace("ws://", "http://")] {
        let trace = steps(&module, json!([{"op": "open", "url": url}])).await.0;
        assert!(trace[0].as_str().is_some_and(|outcome| outcome.starts_with("blocked: ")), "{trace}");
    }
    assert!(peer.quiet());
}

#[tokio::test]
async fn a_crash_closes_binary_sockets_too() {
    let mut peer = Peer::start().await;
    let module = echo().await;
    for _ in 0..limits::MAX_SOCKETS {
        binary(&module, &peer).await;
    }
    assert!(matches!(module.call("a", "trap", "{}").await, Err(HostError::Crashed(_))));
    // The old instance's streams went with it.
    for _ in 0..limits::MAX_SOCKETS {
        assert!(matches!(peer.heard().await, (_, None)));
    }
    for _ in 0..limits::MAX_SOCKETS {
        binary(&module, &peer).await;
    }
}

#[tokio::test]
async fn a_poll_that_uses_up_the_call_ends_as_timeout() {
    let peer = Peer::start().await;
    let module = echo().await;
    let conn = binary(&module, &peer).await;
    // A module that polls an idle socket without end is told to stop while it can still answer:
    // the call limit never has to stop it.
    assert_eq!(steps(&module, json!([{"op": "receive", "conn": conn}])).await.0, json!(["timeout"]));
    assert_eq!(module.crashes_since_load(), 0);
    assert_eq!(module.state(), ModuleState::Running);
}
