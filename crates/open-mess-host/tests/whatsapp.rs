//! The built WhatsApp module in the real host (spec 2026-12-17-whatsapp-sign-in, T12): it loads,
//! its tools answer `not-supported`, and a sign-in opens its binary socket against a loopback peer
//! and ends cleanly on an answer it cannot use. The production module pins WhatsApp's own
//! certificate root, so no peer here can finish its handshake: the pairing itself is tested inside
//! the module, against a fake server with a test root.

// clippy.toml allows unwrap in #[test] functions only; the helpers here are test code too.
#![allow(clippy::unwrap_used)]

mod common;

use std::net::SocketAddr;
use std::time::Duration;

use common::{Peer, context_in, load, wasm};
use open_mess_host::ip_policy::AddressPolicy;
use open_mess_host::{Engine, HostError, ModuleContext, ModuleError, ModuleHandle, ModuleState, Net, Prompt, SignInPrompts, limits};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

const NOT_SUPPORTED: &str = "WhatsApp messages are not supported yet";

fn not_supported<T: std::fmt::Debug>(result: &Result<T, HostError>) -> bool {
    matches!(result, Err(HostError::Module(ModuleError::NotSupported(why))) if why == NOT_SUPPORTED)
}

/// The module in its own data folder, with every WebSocket of its going to `peer`.
async fn whatsapp(engine: &Engine, data_dir: &std::path::Path, peer: &Peer) -> (ModuleHandle, mpsc::Receiver<Prompt>) {
    let port: u16 = peer.url().rsplit(':').next().unwrap().parse().unwrap();
    let net =
        Net::with_limits(AddressPolicy::AllowLoopbackForTests, limits::for_tests())
            .serving_hosts_from(SocketAddr::from(([127, 0, 0, 1], port)))
            .serving_websockets_from(SocketAddr::from(([127, 0, 0, 1], port)));
    let (sender, prompts) = mpsc::channel(8);
    let sign_in = SignInPrompts::with_budget(sender, Duration::from_secs(30));
    let ctx = ModuleContext { net, sign_in, ..context_in(data_dir.to_path_buf()) };
    (engine.load(&wasm("open_mess_whatsapp"), ctx).await.unwrap(), prompts)
}

#[tokio::test]
async fn loads_and_answers_not_supported() {
    let dir = tempfile::tempdir().unwrap();
    let mut peer = Peer::start().await;
    let engine = Engine::with_limits(limits::for_tests()).unwrap();
    let (module, _prompts) = whatsapp(&engine, dir.path(), &peer).await;
    let manifest = module.manifest().unwrap();
    assert_eq!((manifest.name.as_str(), manifest.platform.as_str()), ("whatsapp", "whatsapp"));
    assert_eq!(manifest.hosts, ["web.whatsapp.com"]);
    assert!(manifest.sign_in_hosts.is_empty() && manifest.wam.is_none() && manifest.media.is_none() && manifest.extra_tools.is_empty());

    for tool in ["list_conversations", "read_messages", "search", "send", "edit_message", "react", "set_status", "get_status", "no-such-tool"] {
        assert!(not_supported(&module.call("a", tool, "{}").await), "{tool}");
    }
    assert!(not_supported(&module.get_attachment("a", "c", "m", "x").await));
    assert!(not_supported(&module.describe_target("a", "c", None).await));
    assert!(not_supported(&module.describe_target("a", "c", Some("m")).await));

    // An account the module has no device for is asked to link again, and nothing is opened for it.
    let restored = module.restore("a").await;
    assert!(matches!(&restored, Err(HostError::Module(ModuleError::AuthRequired(_)))), "{restored:?}");
    module.sign_out("a").await.unwrap();
    module.end_sessions("a").await.unwrap();
    assert_eq!(module.state(), ModuleState::Running);
    assert!(peer.quiet());
}

#[tokio::test]
async fn sign_in_opens_its_socket_and_stops_on_an_answer_it_cannot_use() {
    let dir = tempfile::tempdir().unwrap();
    let mut peer = Peer::start().await;
    let engine = Engine::with_limits(limits::for_tests()).unwrap();
    let (module, mut prompts) = whatsapp(&engine, dir.path(), &peer).await;
    let signing_in = tokio::spawn({
        let module = module.clone();
        async move { module.sign_in().await }
    });
    // The first thing on the socket: the prologue `WA`, 6, 3, then one frame with its 3-byte length.
    let (connection, first) = peer.heard().await;
    let Some(Message::Binary(first)) = first else { panic!("{first:?}") };
    assert_eq!(connection, 0);
    assert_eq!(first[..4], [0x57, 0x41, 0x06, 0x03]);
    let length = usize::from(first[4]) << 16 | usize::from(first[5]) << 8 | usize::from(first[6]);
    assert_eq!(first.len(), 7 + length);

    // A frame that is no ServerHello ends the sign-in with an error, not a trap, and no code is shown.
    peer.say(0, Message::binary(vec![0, 0, 3, 1, 2, 3]));
    let result = signing_in.await.unwrap();
    let unusable = "WhatsApp answered in a way open_mess does not understand";
    assert!(matches!(&result, Err(HostError::Module(ModuleError::Incompatible(why))) if why == unusable), "{result:?}");
    assert!(prompts.try_recv().is_err());
    // Nothing more was sent, and the sign-in's socket ended with it.
    assert_eq!(peer.heard().await, (0, None));
    assert!(peer.quiet());
    assert_eq!(module.state(), ModuleState::Running);
    // Nothing was stored: the account still has to be linked.
    assert!(matches!(module.restore("a").await, Err(HostError::Module(ModuleError::AuthRequired(_)))));
    assert!(not_supported(&module.call("a", "read_messages", "{}").await));
}

#[tokio::test]
async fn another_modules_crash_leaves_whatsapp_running() {
    let dir = tempfile::tempdir().unwrap();
    let peer = Peer::start().await;
    let engine = Engine::with_limits(limits::for_tests()).unwrap();
    let (module, _prompts) = whatsapp(&engine, dir.path(), &peer).await;
    let hog = load(&engine, "open_mess_test_hog").await;
    assert!(matches!(hog.call("a", "hog", "{}").await, Err(HostError::Crashed(_))));
    assert!(not_supported(&module.call("a", "read_messages", "{}").await));
    assert_eq!(module.state(), ModuleState::Running);
}
