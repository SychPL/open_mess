//! The built WhatsApp module in the daemon (spec 2026-12-17-whatsapp-sign-in, T12): its tools
//! answer `not-supported` through the tool registry, a write never reaches an approval, and
//! another module's tools are unchanged beside it. Nothing here signs in or restores a device, so
//! the module opens no connection.

// Test helpers outside #[test] functions aren't covered by clippy.toml's test allowances.
#![allow(clippy::unwrap_used)]

mod common;

use common::{Daemon, ECHO, daemon, info};
use open_mess::pending::State;
use open_mess::permissions::{self, Write};
use open_mess::tools::ToolError;
use serde_json::{Value, json};

const WHATSAPP: (&str, &str) = ("whatsapp.wasm", "open_mess_whatsapp");
const ACCOUNT: &str = "whatsapp:a";

fn not_supported(result: &Result<Value, ToolError>) -> bool {
    matches!(result, Err(ToolError::Module(why)) if why.contains("WhatsApp messages are not supported yet"))
}

async fn daemon_with_accounts() -> Daemon {
    let d = daemon(&[ECHO, WHATSAPP]).await;
    d.accounts.add("whatsapp", info("a")).unwrap();
    d.accounts.add("test-echo", info("a")).unwrap();
    d
}

fn writes() -> [(&'static str, Value); 3] {
    [
        ("send", json!({"account": ACCOUNT, "conversation": "c1", "text": "hi"})),
        ("edit_message", json!({"account": ACCOUNT, "conversation": "c1", "message": "m1", "text": "fixed"})),
        ("react", json!({"account": ACCOUNT, "conversation": "c1", "message": "m1", "reaction": "like"})),
    ]
}

#[tokio::test]
async fn reads_answer_not_supported() {
    let d = daemon_with_accounts().await;
    for (tool, args) in [
        ("list_conversations", json!({"account": ACCOUNT})),
        ("read_messages", json!({"account": ACCOUNT, "conversation": "c1"})),
        ("search", json!({"account": ACCOUNT, "query": "x"})),
        ("get_status", json!({"account": ACCOUNT})),
    ] {
        let result = d.registry.call(tool, args).await;
        assert!(not_supported(&result), "{tool}: {result:?}");
    }
}

#[tokio::test]
async fn a_write_answers_not_supported_before_any_approval() {
    let d = daemon_with_accounts().await;
    // "with confirmation" (the default): the core asks the module to describe the target first.
    for (tool, args) in writes() {
        let result = d.registry.call(tool, args).await;
        assert!(not_supported(&result), "{tool}: {result:?}");
    }
    assert!(d.registry.pending().unwrap().waiting().is_empty());
    // Alone: the action runs at once and fails with the module's answer.
    let store = common::store(d.dir.path());
    permissions::set(&store, ACCOUNT, None, true, Write::Autonomous).unwrap();
    let status = ("set_status", json!({"account": ACCOUNT, "availability": "busy"}));
    for (tool, args) in writes().into_iter().chain([status]) {
        let result = d.registry.call(tool, args).await.unwrap();
        assert_eq!(result["state"], "failed", "{tool}");
        assert_eq!(result["detail"], "module whatsapp: not supported: WhatsApp messages are not supported yet", "{tool}");
    }
}

#[tokio::test]
async fn a_status_waits_like_any_other_and_fails_when_approved() {
    let d = daemon_with_accounts().await;
    // The core shows a status change without asking the module, so only the approved call fails.
    let waiting = d.registry.call("set_status", json!({"account": ACCOUNT, "availability": "busy"})).await.unwrap();
    assert_eq!(waiting["state"], "waiting");
    let decided = d.registry.pending().unwrap().decide(waiting["action"].as_str().unwrap(), true).await.unwrap();
    assert_eq!(decided, State::Failed);
}

#[tokio::test]
async fn another_modules_tools_are_unchanged_beside_it() {
    let d = daemon_with_accounts().await;
    let sent = d.registry.call("send", json!({"account": "test-echo:a", "conversation": "c1", "text": "hi"})).await.unwrap();
    assert_eq!(sent["state"], "waiting");
    assert_eq!(d.registry.pending().unwrap().waiting().len(), 1);
    // A tool over every account still answers for the others, and names the one that could not.
    let listed = d.registry.call("list_conversations", json!({})).await;
    assert!(listed.is_ok(), "{listed:?}");
    let accounts = d.registry.call("accounts", json!({})).await.unwrap();
    assert!(accounts.to_string().contains(ACCOUNT) && accounts.to_string().contains("test-echo:a"), "{accounts}");
}
