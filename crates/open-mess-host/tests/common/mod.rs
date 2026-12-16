//! Helpers shared by the host's integration tests.

// clippy.toml allows unwrap in #[test] functions only; these helpers are test code too. Each test
// binary compiles this module and uses only some of it.
#![allow(clippy::unwrap_used, clippy::panic, dead_code)]

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use open_mess_host::ip_policy::AddressPolicy;
use open_mess_host::{Engine, HostEvent, ModuleContext, ModuleHandle, Net, SignInPrompts, limits};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

/// A module built by `cargo xtask ci` (the wasm build runs before the tests), found from this test
/// binary so a custom `CARGO_TARGET_DIR` or `CARGO_BUILD_TARGET` works too: the binary is
/// `<target>[/<triple>]/<profile>/deps/<test>.exe`, or with the build-dir layout of Cargo 1.100
/// `<target>/<profile>/build/<package>/<hash>/out/<test>`; the module is
/// `<target>/wasm32-wasip2/<profile>/<name>.wasm`. The profile is the first folder above the binary
/// that has such a module beside it.
pub fn wasm(name: &str) -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let file = format!("{name}.wasm");
    let found = exe.ancestors().skip(1).find_map(|profile| {
        let relative = PathBuf::from("wasm32-wasip2").join(profile.file_name()?).join(&file);
        profile.ancestors().map(|dir| dir.join(&relative)).find(|path| path.exists())
    });
    found.unwrap_or_else(|| panic!("wasm32-wasip2/<profile>/{file} is missing; build the modules first (cargo xtask ci)"))
}

/// A context whose network allows loopback, so modules can reach the tests' local servers, and
/// the receiving end of its host events.
pub fn context_with_events() -> (ModuleContext, mpsc::Receiver<HostEvent>) {
    let (events, receiver) = mpsc::channel(8);
    let net = Net::with_limits(AddressPolicy::AllowLoopbackForTests, limits::for_tests());
    // Sign-in prompts go nowhere: the imports answer that no window takes them.
    let sign_in = SignInPrompts::new(mpsc::channel(1).0);
    (ModuleContext { data_dir: std::env::temp_dir(), events, net, sign_in }, receiver)
}

pub fn context() -> ModuleContext {
    context_with_events().0
}

/// A context with its own data folder, for tests that use module storage.
pub fn context_in(data_dir: PathBuf) -> ModuleContext {
    ModuleContext { data_dir, ..context() }
}

pub async fn load(engine: &Engine, name: &str) -> ModuleHandle {
    engine.load(&wasm(name), context()).await.unwrap()
}

/// Runs test-echo's `steps` tool: the outcome of each step, and the socket the steps opened last.
pub async fn steps(module: &ModuleHandle, steps: Value) -> (Value, u64) {
    let result = module.call("a", "steps", &json!({ "steps": steps }).to_string()).await.unwrap();
    let result: Value = serde_json::from_str(&result).unwrap();
    (result.get("trace").cloned().unwrap_or_default(), result.get("conn").and_then(Value::as_u64).unwrap_or_default())
}

/// A loopback WebSocket server the test drives: it reports what each connection sent and sends
/// what the test says, so nothing here waits for a guessed time. Connections count from 0 in the
/// order they arrive.
pub struct Peer {
    addr: SocketAddr,
    heard: mpsc::UnboundedReceiver<(usize, Option<Message>)>,
    say: Arc<Mutex<Vec<mpsc::UnboundedSender<Message>>>>,
}

impl Peer {
    pub async fn start() -> Peer {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (events, heard) = mpsc::unbounded_channel();
        let say: Arc<Mutex<Vec<mpsc::UnboundedSender<Message>>>> = Arc::default();
        let connections = Arc::clone(&say);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                // Known before the handshake ends, so a test may speak as soon as its client is open.
                let (sender, mut outgoing) = mpsc::unbounded_channel();
                let number = {
                    let mut connections = connections.lock().unwrap();
                    connections.push(sender);
                    connections.len() - 1
                };
                let events = events.clone();
                tokio::spawn(async move {
                    if let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await {
                        loop {
                            tokio::select! {
                                frame = ws.next() => match frame {
                                    Some(Ok(frame)) => {
                                        events.send((number, Some(frame))).ok();
                                    }
                                    _ => break,
                                },
                                message = outgoing.recv() => {
                                    let Some(message) = message else { break };
                                    if ws.send(message).await.is_err() {
                                        break;
                                    }
                                },
                            }
                        }
                    }
                    events.send((number, None)).ok();
                });
            }
        });
        Peer { addr, heard, say }
    }

    /// The peer's address under the host name test-echo's manifest lists.
    pub fn url(&self) -> String {
        format!("ws://localhost:{}", self.addr.port())
    }

    /// The same address without the host name, which no manifest lists.
    pub fn unlisted_url(&self) -> String {
        format!("ws://{}", self.addr)
    }

    /// Sends `message` on a connection.
    pub fn say(&self, connection: usize, message: Message) {
        self.say.lock().unwrap().get(connection).unwrap().send(message).unwrap();
    }

    /// What a connection did next: a frame it sent, or None when it ended. Close frames are left
    /// out: a connection that says goodbye and one that is dropped both just end.
    pub async fn heard(&mut self) -> (usize, Option<Message>) {
        loop {
            let event = tokio::time::timeout(Duration::from_secs(10), self.heard.recv()).await.unwrap().unwrap();
            if !matches!(event, (_, Some(Message::Close(_)))) {
                return event;
            }
        }
    }

    /// Whether no connection has sent anything or ended that `heard` has not reported.
    pub fn quiet(&mut self) -> bool {
        self.heard.try_recv().is_err()
    }
}
