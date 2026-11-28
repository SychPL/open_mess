//! `get_status` and `set_status` through the tool registry, and the `keep_active` clock (spec
//! 2026-11-27-set-status), against test-echo.

// Test helpers outside #[test] functions aren't covered by clippy.toml's test allowances.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod common;

use std::sync::Arc;

use common::{Daemon, ECHO, daemon, info};
use open_mess::pending::{Pending, State};
use open_mess::permissions::{self, Write};
use open_mess::tools::ToolError;
use open_mess_host::SessionState;
use serde_json::{Value, json};

const ACCOUNT: &str = "test-echo:a";

fn pending(d: &Daemon) -> &Arc<Pending> {
    d.registry.pending().unwrap()
}

fn set_write(d: &Daemon, write: Write) {
    permissions::set(&common::store(d.dir.path()), ACCOUNT, None, true, write).unwrap();
}

/// test-echo's tool directly, bypassing the core.
async fn echo(d: &Daemon, tool: &str, args: Value) -> Value {
    let handle = d.accounts.modules().handle("test-echo").unwrap();
    serde_json::from_str(&handle.call("a", tool, &args.to_string()).await.unwrap()).unwrap()
}

/// The `set_status` calls test-echo got, in order: their arguments.
async fn status_calls(d: &Daemon) -> Vec<Value> {
    let writes = echo(d, "writes", json!({})).await["items"].as_array().unwrap().clone();
    writes.into_iter().filter(|w| w["tool"] == "set_status").map(|w| w["args"].clone()).collect()
}

fn in_minutes(minutes: i64) -> String {
    (chrono::Utc::now() + chrono::TimeDelta::minutes(minutes)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

async fn set(d: &Daemon, args: Value) -> Result<Value, ToolError> {
    let mut args = args;
    args["account"] = json!(ACCOUNT);
    d.registry.call("set_status", args).await
}

async fn daemon_with_account() -> Daemon {
    let d = daemon(&[ECHO]).await;
    d.accounts.add("test-echo", info("a")).unwrap();
    d
}

#[tokio::test]
async fn set_status_follows_the_account_write_permission() {
    let d = daemon_with_account().await;
    // confirm (the default): waits, the module not called until approved.
    let waiting = set(&d, json!({"availability": "busy", "message": "Back at 3"})).await.unwrap();
    assert_eq!(waiting["state"], "waiting");
    assert!(status_calls(&d).await.is_empty());
    let preview = pending(&d).waiting().into_iter().find(|p| p.action == waiting["action"]).unwrap();
    assert_eq!(preview.text.as_deref(), Some("availability: busy\nmessage: Back at 3"));
    assert!(preview.conversation_title.is_empty() && preview.participants.is_empty());
    assert_eq!(pending(&d).decide(waiting["action"].as_str().unwrap(), true).await.unwrap(), State::Done);
    assert_eq!(status_calls(&d).await, [json!({"availability": "busy", "message": "Back at 3"})]);
    // Rejected: never called.
    let rejected = set(&d, json!({"availability": "auto"})).await.unwrap();
    assert_eq!(pending(&d).decide(rejected["action"].as_str().unwrap(), false).await.unwrap(), State::Rejected);
    assert_eq!(status_calls(&d).await.len(), 1);
    // A conversation's own permissions don't count either way.
    let store = common::store(d.dir.path());
    permissions::set(&store, ACCOUNT, Some("c1"), true, Write::Autonomous).unwrap();
    assert_eq!(set(&d, json!({"availability": "away"})).await.unwrap()["state"], "waiting");
    // autonomous: at once.
    set_write(&d, Write::Autonomous);
    permissions::set(&store, ACCOUNT, Some("c1"), true, Write::Never).unwrap();
    assert_eq!(set(&d, json!({"availability": "auto"})).await.unwrap()["state"], "done");
    assert_eq!(status_calls(&d).await.last(), Some(&json!({"availability": "auto"})));
    // never: refused, no action.
    set_write(&d, Write::Never);
    let refused = set(&d, json!({"availability": "busy"})).await;
    assert!(matches!(&refused, Err(ToolError::NotAllowed(why)) if why == "changing this account's status is not allowed"), "{refused:?}");
    let listed = d.registry.call("pending", json!({"account": ACCOUNT})).await.unwrap();
    assert!(listed["items"].as_array().unwrap().iter().all(|item| item["conversation"] == ""));
    assert_eq!(listed["items"][0]["kind"], "set_status");
}

#[tokio::test]
async fn writing_turned_off_or_until_passed_voids_a_waiting_status() {
    let d = daemon_with_account().await;
    let waiting = set(&d, json!({"availability": "busy"})).await.unwrap();
    set_write(&d, Write::Never);
    assert_eq!(pending(&d).decide(waiting["action"].as_str().unwrap(), true).await.unwrap(), State::Voided);
    assert!(status_calls(&d).await.is_empty());
}

#[tokio::test]
async fn set_status_arguments_are_checked_before_any_action() {
    let d = daemon_with_account().await;
    let past = (chrono::Utc::now() - chrono::TimeDelta::minutes(1)).to_rfc3339();
    let far = (chrono::Utc::now() + chrono::TimeDelta::days(32)).to_rfc3339();
    for args in [
        json!({}),
        json!({"availability": "focusing"}),
        json!({"availability": "busy", "until": past}),
        json!({"availability": "busy", "until": far}),
        json!({"availability": "busy", "until": "tomorrow"}),
        json!({"message": "x".repeat(281)}),
        json!({"message": "two\nlines"}),
        json!({"message": "rev\u{202e}ersed"}),
        json!({"message": "sep\u{2028}arated"}),
        json!({"availability": "auto", "until": in_minutes(5)}),
        json!({"availability": "auto", "message": "", "until": in_minutes(5)}),
        json!({"keep_active": false, "until": in_minutes(5)}),
        json!({"keep_active": true, "availability": "available"}),
        json!({"keep_active": true, "message": "hi"}),
        json!({"availability": "busy", "approved": true}),
    ] {
        let result = set(&d, args.clone()).await;
        assert!(matches!(result, Err(ToolError::InvalidArgs(_))), "{args}: {result:?}");
    }
    assert!(d.registry.call("pending", json!({})).await.unwrap()["items"].as_array().unwrap().is_empty());
    // An until with an offset goes to the module in UTC.
    set_write(&d, Write::Autonomous);
    let local = (chrono::Utc::now() + chrono::TimeDelta::hours(1)).with_timezone(&chrono::FixedOffset::east_opt(3600).unwrap());
    set(&d, json!({"availability": "busy", "until": local.to_rfc3339()})).await.unwrap();
    let until = status_calls(&d).await[0]["until"].as_str().unwrap().to_owned();
    assert!(until.ends_with('Z'), "{until}");
}

#[tokio::test]
async fn an_approval_after_its_own_until_changes_nothing() {
    let d = daemon_with_account().await;
    let until = (chrono::Utc::now() + chrono::TimeDelta::milliseconds(1500)).to_rfc3339();
    let waiting = set(&d, json!({"availability": "busy", "until": until})).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(1600)).await;
    assert_eq!(pending(&d).decide(waiting["action"].as_str().unwrap(), true).await.unwrap(), State::Voided);
    assert!(status_calls(&d).await.is_empty());
}

#[tokio::test]
async fn get_status_reads_the_account_and_cleans_the_result() {
    let d = daemon_with_account().await;
    set_write(&d, Write::Autonomous);
    let until = in_minutes(30);
    set(&d, json!({"availability": "busy", "message": "Back at 3", "until": until})).await.unwrap();
    let status = d.registry.call("get_status", json!({"account": ACCOUNT})).await.unwrap();
    assert_eq!(status["availability"], "busy");
    assert_eq!(status["forced"], true);
    assert_eq!(status["message"], "Back at 3");
    // The module's activity, cut to identifier characters.
    assert_eq!(status["activity"], "InACall");
    assert_eq!(status["keep_active"], false);
    assert_eq!(status["account"], ACCOUNT);
    // Read permission of the account itself, not of any conversation.
    let store = common::store(d.dir.path());
    permissions::set(&store, ACCOUNT, Some("c1"), false, Write::Never).unwrap();
    assert!(d.registry.call("get_status", json!({"account": ACCOUNT})).await.is_ok());
    permissions::set(&store, ACCOUNT, None, false, Write::Autonomous).unwrap();
    permissions::set(&store, ACCOUNT, Some("c1"), true, Write::Never).unwrap();
    let refused = d.registry.call("get_status", json!({"account": ACCOUNT})).await;
    assert!(matches!(refused, Err(ToolError::NotAllowed(_))), "{refused:?}");
    // A result with an unknown field or value is refused.
    for odd in ["odd", "odd-value"] {
        d.accounts.add("test-echo", info(odd)).unwrap();
        let result = d.registry.call("get_status", json!({"account": format!("test-echo:{odd}")})).await;
        assert!(matches!(&result, Err(ToolError::Module(why)) if why == "module returned an invalid result"), "{odd}: {result:?}");
    }
}

#[tokio::test]
async fn keep_active_beats_until_turned_off() {
    let d = daemon_with_account().await;
    set_write(&d, Write::Autonomous);
    let until = in_minutes(30);
    assert_eq!(set(&d, json!({"keep_active": true, "until": until})).await.unwrap()["state"], "done");
    assert_eq!(pending(&d).keep_active(ACCOUNT).unwrap().map(|until| until.is_some()), Some(true));
    let status = d.registry.call("get_status", json!({"account": ACCOUNT})).await.unwrap();
    assert_eq!(status["keep_active"], true);
    assert!(status["keep_active_until"].is_string());
    let accounts = d.registry.call("accounts", json!({})).await.unwrap();
    assert_eq!(accounts["items"][0]["keep_active"], true);
    // Each round of the clock beats the module once; a keep_active call never changes the status.
    pending(&d).beat().await;
    pending(&d).beat().await;
    let calls = status_calls(&d).await;
    assert_eq!(calls.len(), 3);
    assert!(calls[1..].iter().all(|c| *c == json!({"keep_active": true})));
    assert_eq!(d.registry.call("get_status", json!({"account": ACCOUNT})).await.unwrap()["availability"], "unknown");
    // Off: no row and no more beats, whatever the module says.
    assert_eq!(set(&d, json!({"keep_active": false})).await.unwrap()["state"], "done");
    assert_eq!(pending(&d).keep_active(ACCOUNT).unwrap(), None);
    pending(&d).beat().await;
    assert_eq!(status_calls(&d).await.len(), 4);
    assert_eq!(d.registry.call("accounts", json!({})).await.unwrap()["items"][0]["keep_active"], false);
}

#[tokio::test]
async fn keep_active_skips_accounts_that_cannot_beat_and_stops_when_writing_goes() {
    let d = daemon_with_account().await;
    set_write(&d, Write::Autonomous);
    set(&d, json!({"keep_active": true})).await.unwrap();
    // An account that needs signing in keeps its row and gets no beat; back online, it beats again.
    d.accounts.set_state("test-echo", "a", SessionState::AuthRequired).unwrap();
    pending(&d).beat().await;
    assert_eq!(status_calls(&d).await.len(), 1);
    assert!(pending(&d).keep_active(ACCOUNT).unwrap().is_some());
    d.accounts.set_state("test-echo", "a", SessionState::Online).unwrap();
    pending(&d).beat().await;
    assert_eq!(status_calls(&d).await.len(), 2);
    // While the modules change no beat goes out.
    {
        let _block = d.accounts.module_writes().block();
        pending(&d).beat().await;
        set_write(&d, Write::Never);
    }
    assert_eq!(status_calls(&d).await.len(), 2);
    // Writing set to never removed the row in the same step: no more beats.
    assert_eq!(pending(&d).keep_active(ACCOUNT).unwrap(), None);
    pending(&d).beat().await;
    assert_eq!(status_calls(&d).await.len(), 2);
    // The window tells the module at once, so the status comes back without waiting.
    pending(&d).keep_active_off(ACCOUNT);
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert_eq!(status_calls(&d).await.last(), Some(&json!({"keep_active": false})));
    // Readable accounts only show the mode.
    permissions::set(&common::store(d.dir.path()), ACCOUNT, None, false, Write::Never).unwrap();
    assert!(d.registry.call("accounts", json!({})).await.unwrap()["items"][0].get("keep_active").is_none());
}

#[tokio::test]
async fn writing_turned_off_while_keep_active_starts_leaves_it_off() {
    let d = daemon_with_account().await;
    set_write(&d, Write::Autonomous);
    echo(&d, "status-slow", json!({})).await;
    // Writing given back before the module answers does not approve the action again.
    let (started, ()) = tokio::join!(set(&d, json!({"keep_active": true})), async {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        set_write(&d, Write::Never);
        set_write(&d, Write::Autonomous);
    });
    let started = started.unwrap();
    assert_eq!(started["state"], "voided", "{started}");
    assert_eq!(pending(&d).keep_active(ACCOUNT).unwrap(), None);
    assert_eq!(status_calls(&d).await.last(), Some(&json!({"keep_active": false})));
}

#[tokio::test]
async fn a_failed_keep_active_leaves_it_off() {
    let d = daemon_with_account().await;
    set_write(&d, Write::Autonomous);
    set(&d, json!({"keep_active": true})).await.unwrap();
    // Turned on again, with an until, and failing: the earlier mode does not go on beating.
    echo(&d, "status-fail", json!({})).await;
    assert_eq!(set(&d, json!({"keep_active": true, "until": in_minutes(30)})).await.unwrap()["state"], "failed");
    assert_eq!(pending(&d).keep_active(ACCOUNT).unwrap(), None);
    assert_eq!(status_calls(&d).await.last(), Some(&json!({"keep_active": false})));
    let calls = status_calls(&d).await.len();
    pending(&d).beat().await;
    assert_eq!(status_calls(&d).await.len(), calls);
}

#[tokio::test]
async fn a_removed_account_does_not_pass_keep_active_on() {
    let d = daemon_with_account().await;
    set_write(&d, Write::Autonomous);
    set(&d, json!({"keep_active": true})).await.unwrap();
    // Signing the same account in again keeps it.
    d.accounts.add("test-echo", info("a")).unwrap();
    assert!(pending(&d).keep_active(ACCOUNT).unwrap().is_some());
    d.accounts.remove(ACCOUNT).await.unwrap();
    d.accounts.add("test-echo", info("a")).unwrap();
    assert_eq!(pending(&d).keep_active(ACCOUNT).unwrap(), None);
}

#[tokio::test]
async fn a_failed_status_call_is_failed_or_uncertain() {
    let d = daemon_with_account().await;
    set_write(&d, Write::Autonomous);
    assert_eq!(set(&d, json!({"message": "fail"})).await.unwrap()["state"], "failed");
    let uncertain = set(&d, json!({"message": "uncertain"})).await.unwrap();
    assert_eq!(uncertain["state"], "uncertain");
    assert!(uncertain["detail"].as_str().unwrap().contains("get_status"), "{uncertain}");
}
