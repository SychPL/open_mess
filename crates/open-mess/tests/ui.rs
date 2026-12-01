//! The configuration window's commands, without a webview: accounts, modules and their approval,
//! and the trigger rules.

// Test helpers outside #[test] functions aren't covered by clippy.toml's test allowances.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

mod common;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::NaiveTime;
use common::{Daemon, ECHO, daemon, echo, echo_rebuilt, echo_with_another_host, info, install, scan, store};
use open_mess::approval;
use open_mess::events::{Bus, Event};
use open_mess::i18n::Lang;
use open_mess::pending::{Kind, Pending, Preview, State};
use open_mess::permissions::LOCAL;
use open_mess::recording::model::{Download, Models};
use open_mess::tools::ToolError;
use open_mess::triggers::Counters;
use open_mess::triggers::channel::Sessions;
use open_mess::triggers::engine::{self, Batch, Delivery, DeliveryResult};
use open_mess::triggers::rules::{self, Action, Condition, Rule, Spawn};
use open_mess::triggers::spawn::{RUN_TIMEOUT, Runs};
use open_mess::ui::UiState;
use open_mess::ui::commands::{self, LanguageDto, ModuleDto, RuleDto};
use open_mess::ui::sign_in::SignIns;
use open_mess_host::Engine;
use serde_json::{Value, json};
use tempfile::TempDir;

fn state(d: &Daemon) -> UiState {
    UiState {
        accounts: Arc::clone(&d.accounts),
        pending: Arc::clone(d.registry.pending().unwrap()),
        started: Instant::now(),
        port: 7341,
        token: "t0ken".into(),
        sign_ins: d.sign_ins.clone(),
        counters: d.registry.trigger_counters().clone(),
        sessions: d.registry.channel_sessions().clone(),
        gate: d.registry.gate().clone(),
        activity: Arc::default(),
        runs: Runs::new(d.dir.path().join("runs"), RUN_TIMEOUT, Counters::default()),
        host_events: tokio::sync::mpsc::channel(1).0,
        ui_ready: Arc::default(),
        exit: Arc::default(),
        probation: d.registry.pending().unwrap().probation().clone(),
        update: None,
        models: None,
        recorder: None,
        captions: None,
    }
}

fn modules(state: &UiState) -> Vec<ModuleDto> {
    commands::modules(state).unwrap()
}

fn module<'a>(list: &'a [ModuleDto], status: &str) -> &'a ModuleDto {
    list.iter().find(|module| module.status == status).unwrap_or_else(|| panic!("no {status} module in {list:?}"))
}

/// A daemon whose modules folder has `files`, none approved; its window speaks Polish.
async fn unapproved(files: &[(&str, Vec<u8>)]) -> (TempDir, UiState) {
    let dir = tempfile::tempdir().unwrap();
    for (file, bytes) in files {
        install(dir.path(), file, bytes);
    }
    let engine = Engine::new().unwrap();
    common::set_language(&store(dir.path()), "pl");
    let modules = scan(&store(dir.path()), &engine, dir.path()).await;
    let accounts = common::accounts(dir.path(), modules, keyring_core::mock::Store::new().unwrap());
    let pending = Arc::new(Pending::new(Arc::clone(&accounts)));
    let state = UiState {
        accounts,
        probation: pending.probation().clone(),
        pending,
        started: Instant::now(),
        port: 7341,
        token: "t0ken".into(),
        sign_ins: SignIns::default(),
        counters: Counters::default(),
        sessions: Sessions::default(),
        gate: Default::default(),
        activity: Arc::default(),
        runs: Runs::new(dir.path().join("runs"), RUN_TIMEOUT, Counters::default()),
        host_events: tokio::sync::mpsc::channel(1).0,
        ui_ready: Arc::default(),
        exit: Arc::default(),
        update: None,
        models: None,
        recorder: None,
        captions: None,
    };
    (dir, state)
}

#[tokio::test]
async fn module_dto_lists_hosts_and_identity() {
    let (_dir, state) = unapproved(&[("teams.wasm", std::fs::read(common::wasm("open_mess_teams")).unwrap())]).await;
    let list = modules(&state);
    assert_eq!(list.len(), 1);
    let teams = &list[0];
    assert_eq!((teams.name.as_str(), teams.status, teams.detail.as_str()), ("teams", "awaiting-approval", "czeka na zatwierdzenie: nowy moduł"));
    assert!(teams.hosts.contains(&"*.sharepoint.com".to_string()), "{:?}", teams.hosts);
    assert_eq!(teams.sign_in_hosts, ["login.microsoftonline.com"]);
    // Live captions' media peers are part of what the user approves (spec 2026-10-29-live-captions, 5.2).
    assert_eq!(teams.media, ["52.112.0.0/14", "52.122.0.0/15", "2603:1063::/38"]);
    let wam = teams.wam.as_ref().unwrap();
    assert_eq!(wam.client_id, "1fec8e78-bce4-4aaf-ab1b-5451cc387264");
    // With the recording resource the captions bot takes (spec 2026-11-04-captions-archive, 4.3)
    // and the presence service (spec 2026-11-27-set-status, 3.3).
    assert_eq!(wam.scopes.len(), 7);
    assert!(wam.scopes.iter().any(|s| s == "4580fd1d-e5a3-4f56-9ad1-aab0e3bf8f76/.default"), "{:?}", wam.scopes);
    assert!(wam.scopes.iter().any(|s| s == "https://presence.teams.microsoft.com/.default"), "{:?}", wam.scopes);
    assert!(teams.hosts.contains(&"presence.teams.microsoft.com".to_string()), "{:?}", teams.hosts);
    // The SharePoint pattern is shown with the trust it hands over (spec 2026-10-28-meetings-transcripts, 5.2).
    assert!(
        wam.scopes.iter().any(|s| s.starts_with("https://*.sharepoint.com/.default - ") && s.contains("Sites.FullControl.All")),
        "{:?}",
        wam.scopes
    );
    assert_eq!(teams.file_sha256.len(), 64);
    assert_eq!(teams.manifest_sha256.len(), 64);
    // A new module takes over nothing.
    assert!(!teams.takes_over);
    assert!(teams.changes.is_empty());
}

#[tokio::test]
async fn stale_module_approval_is_refused() {
    let (dir, state) = unapproved(&[("echo.wasm", echo())]).await;
    let shown = modules(&state)[0].clone();
    // The file changes after the window showed it.
    install(dir.path(), "echo.wasm", &echo_rebuilt());
    let refused = commands::approve_module(&state, "test-echo", &shown.file_sha256, &shown.manifest_sha256).await;
    assert_eq!(refused, Err("plik modułu się zmienił - odśwież".to_string()));
    assert_eq!(refused, Err(commands::module_changed().to_string()));
    assert!(state.accounts.modules().handle("test-echo").is_none());
    // Made-up hashes are refused the same way.
    assert_eq!(commands::approve_module(&state, "test-echo", "00", "00").await, Err(commands::module_changed().to_string()));

    // Refreshed, the window shows the new file, and approving that loads it.
    commands::rescan_modules(&state).await.unwrap();
    let fresh = modules(&state)[0].clone();
    assert_ne!(fresh.file_sha256, shown.file_sha256);
    commands::approve_module(&state, "test-echo", &fresh.file_sha256, &fresh.manifest_sha256).await.unwrap();
    assert_eq!(modules(&state)[0].status, "active");
    assert!(state.accounts.modules().handle("test-echo").is_some());

    // Turned off and on again without a restart.
    commands::set_module_enabled(&state, "test-echo", false).await.unwrap();
    assert_eq!(modules(&state)[0].status, "disabled");
    assert!(state.accounts.modules().handle("test-echo").is_none());
    commands::set_module_enabled(&state, "test-echo", true).await.unwrap();
    assert!(state.accounts.modules().handle("test-echo").is_some());
    assert!(commands::set_module_enabled(&state, "nope", true).await.is_err());
}

#[tokio::test]
async fn rescan_keeps_running_version_until_approved() {
    let d = daemon(&[ECHO]).await;
    d.accounts.add("test-echo", info("a")).unwrap();
    let state = state(&d);
    let waiting = state.pending.create(Kind::Send, "test-echo:a", "c1", json!({"conversation": "c1", "text": "hi"})).await.unwrap();

    // A rebuild that may reach one more host replaces the file.
    install(d.dir.path(), "echo.wasm", &echo_with_another_host());
    commands::rescan_modules(&state).await.unwrap();
    let running = d.accounts.modules().handle("test-echo").unwrap();
    assert_eq!(running.manifest().unwrap().hosts, ["localhost", "*.sharepoint.com"]);
    let list = modules(&state);
    assert_eq!(list.len(), 2);
    assert_eq!(module(&list, "active").hosts, ["localhost", "*.sharepoint.com"]);
    let replacement = module(&list, "replacement").clone();
    assert_eq!(replacement.hosts, ["localhost", "extra.example.com", "*.sharepoint.com"]);
    assert_eq!(replacement.changes, ["nowy host: extra.example.com"]);
    assert!(replacement.takes_over);
    // The account and its waiting action are untouched.
    assert_eq!(commands::accounts(&state).unwrap()[0].state, "online");
    assert_eq!(state.pending.state(&waiting.action).unwrap(), State::Waiting);
    // Another rescan changes nothing.
    commands::rescan_modules(&state).await.unwrap();
    assert_eq!(modules(&state).len(), 2);

    // Approved, the new file takes over; what the old one described for approval expires.
    commands::approve_module(&state, "test-echo", &replacement.file_sha256, &replacement.manifest_sha256).await.unwrap();
    let list = modules(&state);
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].status, "active");
    assert_eq!(d.accounts.modules().handle("test-echo").unwrap().manifest().unwrap().hosts, ["localhost", "extra.example.com", "*.sharepoint.com"]);
    assert_eq!(state.pending.state(&waiting.action).unwrap(), State::Expired);
    assert!(state.pending.waiting().is_empty());
    // test-echo restores only its "known" account; the account was asked again.
    assert_eq!(commands::accounts(&state).unwrap()[0].state, "auth-required");
}

#[tokio::test]
async fn remove_account_from_window() {
    let d = daemon(&[ECHO]).await;
    d.accounts.add("test-echo", info("a")).unwrap();
    d.accounts.add("test-echo", info("b")).unwrap();
    let state = state(&d);
    let accounts = commands::accounts(&state).unwrap();
    assert_eq!(
        accounts.iter().map(|account| (account.id.as_str(), account.platform.as_deref(), account.display_name.as_str())).collect::<Vec<_>>(),
        [("test-echo:a", Some("test"), "User a"), ("test-echo:b", Some("test"), "User b")]
    );

    commands::remove_account(&state, "test-echo:a").await.unwrap();
    let ids: Vec<String> = commands::accounts(&state).unwrap().into_iter().map(|account| account.id).collect();
    assert_eq!(ids, ["test-echo:b"]);
    assert!(commands::remove_account(&state, "test-echo:a").await.is_err());
}

#[tokio::test]
async fn status_and_mcp_command() {
    let d = daemon(&[ECHO]).await;
    install(d.dir.path(), "broken.wasm", b"not a component");
    d.accounts.add("test-echo", info("a")).unwrap();
    let state = state(&d);
    commands::rescan_modules(&state).await.unwrap();
    let status = commands::status(&state).unwrap();
    assert_eq!((status.accounts, status.accounts_online, status.modules, status.modules_active), (1, 1, 2, 1));
    assert_eq!(status.port, 7341);
    assert_eq!(status.problems.len(), 1);
    assert!(status.problems[0].starts_with("broken.wasm (broken.wasm): to nie jest prawidłowy moduł"), "{:?}", status.problems);
    let commands = commands::mcp_command(&state);
    assert_eq!(
        commands.claude,
        "claude mcp add --transport http --scope user open_mess http://127.0.0.1:7341/mcp --header \"Authorization: Bearer t0ken\""
    );
    // For Codex's config.toml: the token stays in Codex's own configuration, never in an environment
    // variable, which Codex hands on to the commands it runs, nor in a shell's history.
    assert_eq!(commands.codex, "[mcp_servers.open_mess]\nurl = \"http://127.0.0.1:7341/mcp\"\nhttp_headers = { Authorization = \"Bearer t0ken\" }");
    assert!(!commands.codex.contains("setx") && !commands.codex.contains("OPEN_MESS_TOKEN"));
}

#[tokio::test]
async fn set_and_clear_override() {
    let d = daemon(&[ECHO]).await;
    d.accounts.add("test-echo", info("a")).unwrap();
    let state = state(&d);
    let send = |conversation: &str| d.registry.call("send", json!({"account": "test-echo:a", "conversation": conversation, "text": "hi"}));

    let defaults = commands::permissions(&state, "test-echo:a").unwrap();
    assert_eq!((defaults.read, defaults.write.as_str(), defaults.overrides.len()), (true, "confirm", 0));

    commands::set_permissions(&state, "test-echo:a", None, false, "never").unwrap();
    commands::set_permissions(&state, "test-echo:a", Some("c1".into()), true, "autonomous").unwrap();
    let set = commands::permissions(&state, "test-echo:a").unwrap();
    assert_eq!((set.read, set.write.as_str()), (false, "never"));
    assert_eq!(set.overrides.iter().map(|o| (o.conversation.as_str(), o.read, o.write.as_str())).collect::<Vec<_>>(), [("c1", true, "autonomous")]);
    // The core enforces what the window set.
    assert_eq!(send("c1").await.unwrap()["state"], "done");
    assert!(matches!(send("c2").await, Err(ToolError::NotAllowed(_))));

    commands::clear_permission_override(&state, "test-echo:a", "c1").unwrap();
    assert!(commands::permissions(&state, "test-echo:a").unwrap().overrides.is_empty());
    assert!(matches!(send("c1").await, Err(ToolError::NotAllowed(_))));

    // Nonsense is refused, not stored.
    assert!(commands::set_permissions(&state, "test-echo:a", None, true, "sometimes").is_err());
    assert!(commands::set_permissions(&state, "test-echo:nobody", None, true, "never").is_err());
    assert!(commands::set_permissions(&state, "test-echo:a", Some(" ".into()), true, "never").is_err());
    assert!(commands::permissions(&state, "test-echo:nobody").is_err());
}

#[tokio::test]
async fn writing_set_to_never_in_the_window_stops_keep_active_also_past_its_until() {
    let d = daemon(&[ECHO]).await;
    d.accounts.add("test-echo", info("a")).unwrap();
    let state = state(&d);
    commands::set_permissions(&state, "test-echo:a", None, true, "autonomous").unwrap();
    let set = d.registry.call("set_status", json!({"account": "test-echo:a", "keep_active": true})).await.unwrap();
    assert_eq!(set["state"], "done");
    // The row's until has passed, but the clock has not deleted it yet.
    store(d.dir.path()).conn().execute("UPDATE keep_active SET until_ms = 1", []).unwrap();
    commands::set_permissions(&state, "test-echo:a", None, true, "never").unwrap();
    let handle = d.accounts.modules().handle("test-echo").unwrap();
    let mut last = Value::Null;
    for _ in 0..50 {
        let writes: Value = serde_json::from_str(&handle.call("a", "writes", "{}").await.unwrap()).unwrap();
        let calls: Vec<Value> = writes["items"].as_array().unwrap().iter().filter(|w| w["tool"] == "set_status").map(|w| w["args"].clone()).collect();
        if calls.len() == 2 {
            last = calls[1].clone();
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(last, json!({"keep_active": false}));
}

#[tokio::test]
async fn the_local_recordings_have_one_read_permission() {
    let d = daemon(&[]).await;
    let state = state(&d);
    let list = || d.registry.call("list_recordings", json!({}));
    // Shown with no account at all, readable until the window says otherwise.
    let defaults = commands::permissions(&state, "local").unwrap();
    assert!(defaults.read && defaults.overrides.is_empty());
    assert_eq!(list().await.unwrap()["items"], json!([]));

    commands::set_permissions(&state, "local", None, false, "autonomous").unwrap();
    let set = commands::permissions(&state, "local").unwrap();
    // Nothing to write there: whatever the window sends, writing stays never.
    assert_eq!((set.read, set.write.as_str()), (false, "never"));
    assert!(matches!(list().await, Err(ToolError::NotAllowed(_))));
    assert!(matches!(d.registry.call("get_recording_transcript", json!({"recording": "0".repeat(32)})).await, Err(ToolError::NotAllowed(_))));
    assert!(commands::set_permissions(&state, "local", Some("c1".into()), true, "never").is_err());

    commands::set_permissions(&state, "local", None, true, "never").unwrap();
    assert!(list().await.is_ok());
    // Nothing records in this daemon, as off Windows: nothing to stop, and `status` says so.
    assert!(matches!(d.registry.call("stop_recording", json!({})).await, Err(ToolError::Module(_))));
    assert!(matches!(d.registry.call("stop_recording", json!({"now": true})).await, Err(ToolError::InvalidArgs(_))));
    assert_eq!(d.registry.call("status", json!({})).await.unwrap()["recording"], json!(null));
}

#[tokio::test]
async fn decide_from_window_updates_state() {
    let d = daemon(&[ECHO]).await;
    d.accounts.add("test-echo", info("a")).unwrap();
    let state = state(&d);
    let changed = state.pending.subscribe();
    let text = format!("<img src=x onerror=alert(1)>\n{}", "line\n".repeat(3000));
    let sent = d.registry.call("send", json!({"account": "test-echo:a", "conversation": "c1", "text": text, "reply_to": "m7"})).await.unwrap();
    let action = sent["action"].as_str().unwrap().to_owned();
    assert!(changed.has_changed().unwrap());

    // The window gets all of it, as the toasts would show it.
    let waiting = commands::waiting(&state);
    assert_eq!(waiting.len(), 1);
    let preview = &waiting[0];
    assert_eq!((preview.action.as_str(), preview.kind.as_str()), (action.as_str(), "send"));
    assert_eq!(preview.account, "User a (test-echo:a)");
    assert_eq!(preview.conversation, "Echo c1");
    assert_eq!(preview.participants, ["Pat"]);
    assert_eq!(preview.text.as_deref(), Some(text.as_str()));
    assert_eq!(preview.target_text.as_deref(), Some("message m7"));

    assert_eq!(commands::decide(&state, &action, true).await.unwrap(), "done");
    assert!(commands::waiting(&state).is_empty());
    // A second click changes nothing.
    assert_eq!(commands::decide(&state, &action, false).await.unwrap(), "done");

    let rejected = d.registry.call("send", json!({"account": "test-echo:a", "conversation": "c1", "text": "no"})).await.unwrap();
    assert_eq!(commands::decide(&state, rejected["action"].as_str().unwrap(), false).await.unwrap(), "rejected");
    assert!(commands::decide(&state, "nope", true).await.is_err());
}

#[tokio::test]
async fn module_write_with_many_participants_is_approved_in_the_window() {
    let d = daemon(&[ECHO]).await;
    d.accounts.add("test-echo", info("a")).unwrap();
    let state = state(&d);
    // A meeting of 60: too many for a toast or the dialog, all of them in the window.
    let people: Vec<Value> = (1..=60).map(|n| json!([format!("p{n}"), format!("Person {n}")])).collect();
    let echo = d.accounts.modules().handle("test-echo").unwrap();
    echo.call("a", "set-target", &json!({"conversation": "c1", "participants": people}).to_string()).await.unwrap();
    let poked = d.registry.call("test_echo_poke", json!({"account": "test-echo:a", "conversation": "c1", "text": "hi"})).await.unwrap();
    let action = poked["action"].as_str().unwrap();
    let preview = &commands::waiting(&state)[0];
    assert_eq!((preview.kind.as_str(), preview.participants.len(), preview.target_cut), ("test_echo_poke", 60, false));
    assert_eq!(preview.description.as_deref(), Some("Pokes the conversation. It records its arguments as a write."));
    assert_eq!(preview.arguments, ["text: hi"]);
    assert_eq!(commands::decide(&state, action, true).await.unwrap(), "done");
}

#[tokio::test]
async fn long_target_can_only_be_rejected() {
    let d = daemon(&[ECHO]).await;
    d.accounts.add("test-echo", info("a")).unwrap();
    let state = state(&d);
    // The message replied to is longer than an approval shows.
    let echo = d.accounts.modules().handle("test-echo").unwrap();
    echo.call("a", "set-target", &json!({"conversation": "c1", "text": "x".repeat(28_001)}).to_string()).await.unwrap();
    let sent = d.registry.call("send", json!({"account": "test-echo:a", "conversation": "c1", "text": "ok", "reply_to": "m1"})).await.unwrap();
    let action = sent["action"].as_str().unwrap();
    assert!(commands::waiting(&state)[0].target_cut);

    assert_eq!(commands::decide(&state, action, true).await, Err(commands::target_cut().to_string()));
    assert!(commands::target_cut().starts_with("wiadomości, której dotyczy akcja"));
    assert_eq!(state.pending.state(action).unwrap(), State::Waiting);
    assert_eq!(commands::decide(&state, action, false).await.unwrap(), "rejected");
}

#[tokio::test]
async fn removing_account_clears_its_waiting_actions() {
    let d = daemon(&[ECHO]).await;
    d.accounts.add("test-echo", info("a")).unwrap();
    d.accounts.add("test-echo", info("b")).unwrap();
    let state = state(&d);
    let (shown, several, withdrawn) = (Arc::new(Mutex::new(Vec::new())), Arc::new(Mutex::new(0)), Arc::new(Mutex::new(0)));
    tokio::spawn(approval::run(
        Arc::clone(&state.pending),
        {
            let shown = Arc::clone(&shown);
            move |preview: &Preview| shown.lock().unwrap().push(preview.action.clone())
        },
        {
            let several = Arc::clone(&several);
            move |_| *several.lock().unwrap() += 1
        },
        {
            let withdrawn = Arc::clone(&withdrawn);
            move || *withdrawn.lock().unwrap() += 1
        },
    ));
    let send = |account: &str| d.registry.call("send", json!({"account": account, "conversation": "c1", "text": "hi"}));
    send("test-echo:a").await.unwrap();
    send("test-echo:a").await.unwrap();
    let b1 = send("test-echo:b").await.unwrap()["action"].as_str().unwrap().to_owned();
    // Three wait: one notice says so.
    wait_for(|| *several.lock().unwrap() == 1).await;
    let withdrawn_before = *withdrawn.lock().unwrap();

    commands::remove_account(&state, "test-echo:a").await.unwrap();
    // Gone from the list, the notice taken off the screen, and the one left shown on its own.
    assert_eq!(commands::waiting(&state).iter().map(|preview| preview.action.clone()).collect::<Vec<_>>(), std::slice::from_ref(&b1));
    wait_for(|| shown.lock().unwrap().last() == Some(&b1)).await;
    assert_eq!(*withdrawn.lock().unwrap(), withdrawn_before + 1);
    assert_eq!(*several.lock().unwrap(), 1);
}

async fn wait_for(done: impl Fn() -> bool) {
    for _ in 0..200 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out");
}

#[tokio::test]
async fn disabling_stops_a_module_whose_replacement_waits() {
    let d = daemon(&[ECHO]).await;
    d.accounts.add("test-echo", info("a")).unwrap();
    let state = state(&d);
    install(d.dir.path(), "echo.wasm", &echo_with_another_host());
    commands::rescan_modules(&state).await.unwrap();
    assert!(d.accounts.modules().handle("test-echo").is_some());

    commands::set_module_enabled(&state, "test-echo", false).await.unwrap();
    assert!(d.accounts.modules().handle("test-echo").is_none());
    assert_eq!(commands::accounts(&state).unwrap()[0].state, "offline");
}

#[tokio::test]
async fn unreadable_file_leaves_the_running_version() {
    let d = daemon(&[ECHO]).await;
    d.accounts.add("test-echo", info("known")).unwrap();
    let state = state(&d);
    // Read while it is being copied over, or broken.
    install(d.dir.path(), "echo.wasm", b"\0asm half a file");
    commands::rescan_modules(&state).await.unwrap();
    assert!(d.accounts.modules().handle("test-echo").is_some());
    let list = modules(&state);
    assert_eq!(module(&list, "active").name, "test-echo");
    assert_eq!(module(&list, "invalid").file, "echo.wasm");
    assert_eq!(commands::accounts(&state).unwrap()[0].state, "online");
    // So does a file that is gone.
    std::fs::remove_file(d.dir.path().join("modules").join("echo.wasm")).unwrap();
    commands::rescan_modules(&state).await.unwrap();
    assert!(d.accounts.modules().handle("test-echo").is_some());
}

#[tokio::test]
async fn crashed_module_restarts_only_when_asked() {
    let d = daemon(&[("hog.wasm", "open_mess_test_hog")]).await;
    d.accounts.add("test-hog", info("h")).unwrap();
    let state = state(&d);
    // The hog crashes on every call; after a few the host stops it.
    for _ in 0..open_mess_host::limits::MAX_CRASHES {
        let _ = d.registry.call("read_messages", json!({"account": "test-hog:h", "conversation": "c1"})).await;
    }
    assert_eq!(modules(&state)[0].status, "crashed");

    // Refreshing the folder does not bring it back by itself.
    commands::rescan_modules(&state).await.unwrap();
    assert_eq!(modules(&state)[0].status, "crashed");
    // The user does.
    commands::set_module_enabled(&state, "test-hog", true).await.unwrap();
    assert_eq!(modules(&state)[0].status, "active");
}

#[tokio::test]
async fn replacing_a_disabled_module_shows_what_changed() {
    let (dir, state) = unapproved(&[("echo.wasm", echo())]).await;
    let shown = modules(&state)[0].clone();
    commands::approve_module(&state, "test-echo", &shown.file_sha256, &shown.manifest_sha256).await.unwrap();
    commands::set_module_enabled(&state, "test-echo", false).await.unwrap();

    install(dir.path(), "echo.wasm", &echo_with_another_host());
    commands::rescan_modules(&state).await.unwrap();
    let replacement = modules(&state)[0].clone();
    assert_eq!(replacement.detail, "czeka na zatwierdzenie: zmieniony manifest");
    assert_eq!(replacement.changes, ["nowy host: extra.example.com"]);
    assert!(replacement.takes_over);
}

fn rule(id: &str, condition: Condition, action: Action) -> RuleDto {
    RuleDto { id: id.into(), account: "test-echo:a".into(), enabled: true, rule: Rule::new(id, "test-echo:a", condition, action) }
}

fn channel() -> Action {
    Action::Channel { fallback_spawn: None }
}

/// A daemon with test-echo's account "a" (the module is not loaded: rules need only the account).
async fn with_account() -> (Daemon, UiState) {
    let d = daemon(&[]).await;
    d.accounts.add("test-echo", info("a")).unwrap();
    let state = state(&d);
    (d, state)
}

#[tokio::test]
async fn put_rule_returns_autonomous_warning() {
    let (_d, state) = with_account().await;
    let direct = rule("r1", Condition::Direct, channel());
    assert_eq!(commands::put_rule(&state, direct.clone()).unwrap(), None);
    commands::set_permissions(&state, "test-echo:a", None, true, "autonomous").unwrap();
    assert_eq!(commands::put_rule(&state, direct).unwrap().as_deref(), Some(commands::autonomous_rule(Lang::Pl)));
    // Saved either way, and the window gets it back as it sends it.
    let listed = commands::rules(&state).unwrap();
    assert_eq!(listed.len(), 1);
    let sent = serde_json::to_value(&listed[0].rule).unwrap();
    assert_eq!(
        (sent["id"].as_str(), sent["condition"]["type"].as_str(), sent["action"]["type"].as_str()),
        (Some("r1"), Some("direct"), Some("channel"))
    );
    assert_eq!(serde_json::to_value(serde_json::from_value::<RuleDto>(sent.clone()).unwrap()).unwrap(), sent);

    commands::delete_rule(&state, "r1").unwrap();
    assert!(commands::rules(&state).unwrap().is_empty());
    assert!(commands::delete_rule(&state, "r1").is_err());
    // Only for an account open_mess has.
    let other = RuleDto { account: "test-echo:nobody".into(), ..rule("r2", Condition::Mention, channel()) };
    assert!(commands::put_rule(&state, other).is_err());
}

fn recording(failed: bool) -> Condition {
    Condition::Recording { min_minutes: 1, failed, since_ms: 0 }
}

#[tokio::test]
async fn a_recording_rule_takes_the_local_recordings_without_an_account() {
    let d = daemon(&[]).await;
    let state = state(&d);
    let local = |condition| RuleDto { id: "r".into(), account: LOCAL.into(), enabled: true, rule: Rule::new("r", LOCAL, condition, channel()) };
    // The local recordings are an account only for this condition.
    assert_eq!(commands::put_rule(&state, local(Condition::Direct)), Err("nie ma konta local".to_string()));
    let saved = commands::put_rule(&state, local(recording(false)));
    if open_mess::recording::SUPPORTED {
        assert_eq!(saved, Ok(None));
        let listed = commands::rules(&state).unwrap();
        assert_eq!((listed[0].rule.account.as_str(), listed[0].rule.rule.condition.name(), listed[0].supported), (LOCAL, "recording", true));
        // Audio recordings have no failed state to fire on.
        assert!(commands::put_rule(&state, local(recording(true))).is_err());
    } else {
        // Where no recordings are kept: the plain sentence the recording tools answer with.
        assert_eq!(saved, Err("not supported yet: local recording works on Windows only".to_string()));
        assert!(commands::rules(&state).unwrap().is_empty());
    }
}

#[tokio::test]
async fn a_recording_rule_that_cannot_fire_here_is_shown_so() {
    let (d, state) = with_account().await;
    commands::put_rule(&state, rule("m", Condition::Direct, channel())).unwrap();
    // Saved where recordings are kept, then the data folder moved: as the database has it.
    rules::put_with(&store(d.dir.path()), &Rule::new("r", "test-echo:a", recording(false), channel()), true).unwrap();
    let listed: Vec<(String, bool)> = commands::rules(&state).unwrap().into_iter().map(|view| (view.rule.id, view.supported)).collect();
    assert_eq!(listed, [("m".to_string(), true), ("r".to_string(), open_mess::recording::SUPPORTED)]);
    let unsupported: &[&str] = if open_mess::recording::SUPPORTED { &[] } else { &["r"] };
    assert_eq!(d.registry.status().unwrap()["triggers"]["unsupported_rules"], json!(unsupported));
}

#[tokio::test]
async fn relative_program_is_rejected_from_the_window() {
    let (_d, state) = with_account().await;
    let spawn =
        |program: &str| Action::Spawn(Spawn { program: program.into(), args: vec!["-p".into(), "check open_mess".into()], working_dir: None });
    assert!(commands::put_rule(&state, rule("r", Condition::Mention, spawn("claude"))).is_err());
    // As the window sends it.
    let sent = json!({
        "id": "r", "account": "test-echo:a", "enabled": true,
        "condition": {"type": "mention"},
        "action": {"type": "spawn", "program": "claude", "args": [], "working_dir": null},
        "quiet_hours": ["22:00:00", "07:00:00"], "max_per_hour": 6, "quiet_ms": 60000, "max_delay_ms": 300000,
    });
    assert!(commands::put_rule(&state, serde_json::from_value(sent).unwrap()).is_err());
    assert!(commands::rules(&state).unwrap().is_empty());
    // The full path of a program that exists is fine.
    let program = std::env::current_exe().unwrap();
    commands::put_rule(&state, rule("r", Condition::Mention, spawn(program.to_str().unwrap()))).unwrap();
}

struct Delivered;

impl Delivery for Delivered {
    async fn deliver(&self, _rule: Rule, _batch: Batch) -> DeliveryResult {
        DeliveryResult::Delivered
    }
}

#[tokio::test(start_paused = true)]
async fn counters_are_listed() {
    let (d, state) = with_account().await;
    commands::put_rule(&state, rule("r1", Condition::Direct, channel())).unwrap();
    let bus = Bus::default();
    let noon = || NaiveTime::from_hms_opt(12, 0, 0).unwrap();
    let _engine = engine::spawn(&bus, Arc::clone(&d.accounts), Arc::new(Delivered), state.counters.clone(), Arc::default(), noon);
    let message = |id: &str| Event::Message {
        account: "test-echo:a".into(),
        conversation: "c1".into(),
        message: id.into(),
        sender: "p1".into(),
        own: false,
        mentions_me: false,
        direct: true,
    };
    bus.publish(message("m1"));
    tokio::time::sleep(Duration::from_secs(61)).await;
    let listed = commands::rules(&state).unwrap();
    assert_eq!((listed[0].counters.delivered, listed[0].counters.failed_to_start), (1, 0));
}

#[tokio::test]
async fn channel_setup_names_the_bridge() {
    let (_d, state) = with_account().await;
    let setup = commands::channel_setup(&state).unwrap();
    let config: Value = serde_json::from_str(&setup.json).unwrap();
    assert_eq!(config["mcpServers"]["open_mess_channel"]["args"], json!(["mcp-stdio"]));
    // The bridge finds this daemon through its data folder, wherever the session starts.
    let data_dir = state.accounts.data_dir().display().to_string();
    assert_eq!(config["mcpServers"]["open_mess_channel"]["env"]["OPEN_MESS_DATA_DIR"], json!(data_dir));
    assert_eq!(std::fs::read_to_string(&setup.file).unwrap(), setup.json);
    assert_eq!(setup.command, format!(r#"claude --mcp-config "{}" --dangerously-load-development-channels server:open_mess_channel"#, setup.file));
    assert_eq!(setup.sessions, 0);
}

/// The window's language is a setting of its own: `auto`, `pl` or `en`, and nothing else.
#[tokio::test]
async fn window_language_is_saved_and_checked() {
    let d = daemon(&[]).await;
    let state = state(&d);
    assert_eq!(commands::language(&state), LanguageDto { setting: "pl", lang: "pl" });
    // Nonsense is refused, in the window's language, and nothing is stored.
    for nonsense in ["de", "PL", "", "auto "] {
        assert_eq!(commands::set_language(&state, nonsense), Err("nieznany język".to_string()), "{nonsense:?}");
    }
    assert_eq!(store(d.dir.path()).get_config("language").unwrap().as_deref(), Some("pl"));
    // What is stored is what the window shows as the setting; saving settles the language again.
    store(d.dir.path()).set_config("language", "auto").unwrap();
    assert_eq!(commands::language(&state).setting, "auto");
    assert_eq!(commands::set_language(&state, "pl"), Ok((Lang::Pl, false)));
    assert_eq!(commands::language(&state), LanguageDto { setting: "pl", lang: "pl" });
    assert_eq!(store(d.dir.path()).get_config("language").unwrap().as_deref(), Some("pl"));
}

/// Every window command in build.rs has its `allow-*` in the capability file and a handler in
/// window.rs, and nothing more: a command left out of either is refused by the window, or never
/// reached (spec 2026-10-27-self-update, 9).
#[test]
fn window_commands_are_registered() {
    let read = repo_file;
    let build = read("build.rs");
    let listed = build.split("const COMMANDS: &[&str] = &[").nth(1).unwrap().split("];").next().unwrap();
    let commands: Vec<&str> = listed.split(',').map(|item| item.trim().trim_matches('"')).filter(|item| !item.is_empty()).collect();
    for command in ["update_status", "check_update", "install_update", "cancel_update", "set_auto_install", "language", "set_language"] {
        assert!(commands.contains(&command), "{command} is not in build.rs");
    }
    let capability: Value = serde_json::from_str(&read("capabilities/main.json")).unwrap();
    let mut allowed: Vec<String> = capability["permissions"].as_array().unwrap().iter().map(|item| item.as_str().unwrap().to_owned()).collect();
    let mut expected: Vec<String> = commands.iter().map(|command| format!("allow-{}", command.replace('_', "-"))).collect();
    allowed.sort();
    expected.sort();
    assert_eq!(allowed, expected, "capabilities/main.json grants exactly the commands of build.rs");
    let window = read("src/ui/window.rs");
    let handlers = window.split("generate_handler![").nth(1).unwrap().split(']').next().unwrap();
    let mut handled: Vec<&str> = handlers.split(',').map(|item| item.trim().trim_start_matches("ipc::")).filter(|item| !item.is_empty()).collect();
    let mut commands = commands.clone();
    handled.sort_unstable();
    commands.sort_unstable();
    assert_eq!(handled, commands, "window.rs handles exactly the commands of build.rs");
    for command in &commands {
        assert!(window.contains(&format!("pub async fn {command}(")), "no handler fn {command}");
    }
}

#[tokio::test]
async fn the_model_is_handled_only_where_recording_is() {
    let d = daemon(&[]).await;
    let mut state = state(&d);
    assert!(commands::model_status(&state).is_err());
    assert!(commands::download_model(&state).is_err());
    let local = d.dir.path().join("local");
    let base = url::Url::parse("http://127.0.0.1:9/").unwrap();
    state.models = Some(Arc::new(Models::new(&local, base, tokio::runtime::Handle::current())));
    let view = commands::model_status(&state).unwrap();
    assert_eq!((view.installed, view.newer, view.download), (None, false, Download::Idle));
    assert!(view.size > 1_000_000_000);
    // Nothing to delete is no error.
    commands::delete_model(&state).unwrap();
}

/// Tells the owner nothing: the window's commands are under test, not the toasts.
struct Quiet;

impl open_mess::recording::recorder::Notices for Quiet {
    fn started(&self, _: &str, _: bool) {}
    fn not_recording(&self, _: &str) {}
    fn track_lost(&self, _: bool) {}
    fn agent_stopped(&self) {}
    fn clear(&self) {}
}

/// A recorder over `local` whose capture only waits for its stop, and whose transcriptions are
/// held, so the recordings stay as the test leaves them.
fn recorder(local: &std::path::Path) -> Arc<open_mess::recording::recorder::Recorder> {
    use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

    use open_mess::recording::queue::Queue;
    use open_mess::recording::recorder::{Hooks, Recorder, Settings};
    use open_mess::recording::stt::SttError;

    let engine = Arc::new(|_: &std::path::Path, _: Option<&str>, _: &AtomicBool, _: &AtomicU8| Err(SttError::Cancelled));
    let queue = Arc::new(Queue::start(local, engine, Arc::new(|| Err("held")), Arc::new(|| None), Arc::default()).unwrap());
    let hooks = Hooks {
        settings: Box::new(|| Settings { auto: true, microphone: false }),
        free_disk: Box::new(|| u64::MAX),
        model: Box::new(|| "ready"),
        capture: Box::new(|others, _, control| {
            std::thread::Builder::new().spawn(move || {
                while !control.stop.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(2));
                }
                others.finish(Duration::ZERO)
            })
        }),
        notices: Arc::new(Quiet),
    };
    Arc::new(Recorder::new(local, queue, Arc::new(AtomicBool::new(true)), hooks))
}

#[tokio::test]
async fn the_recording_section_manages_settings_and_recordings() {
    use open_mess::recording::detect::Observation;
    use open_mess::recording::{Cue, Meta, Reason, Speaker, State as RecordingState, Transcript, wav};

    let d = daemon(&[]).await;
    let mut state = state(&d);
    let recorder = recorder(&d.dir.path().join("local"));
    state.recorder = Some(Arc::clone(&recorder));

    // Settings: saved and checked.
    commands::set_recording_settings(&state, true, false, "pl").unwrap();
    let view = commands::recordings(&state).unwrap();
    assert_eq!((view.auto, view.microphone, view.language.as_str()), (true, false, "pl"));
    assert!(commands::set_recording_settings(&state, true, true, "../x").is_err());

    // A done recording is shown to the owner, also with agents refused; as text, untouched.
    let recordings = recorder.recordings();
    let done = recordings.create(1_000).unwrap();
    let cue = Cue { start_ms: 61_000, end_ms: 62_000, speaker: Speaker::Others, text: "<b>hej</b>".into() };
    recordings.finish_transcript(&done, &Transcript { language: Some("pl".into()), cues: vec![cue] }).unwrap();
    commands::set_permissions(&state, "local", None, false, "never").unwrap();
    let cues = commands::show_transcript(&state, &done).unwrap();
    assert_eq!((cues[0].start_ms, cues[0].text.as_str()), (61_000, "<b>hej</b>"));
    assert!(commands::show_transcript(&state, "../x").is_err());

    // A failed recording with its audio waits again; one without audio, or not failed, does not.
    let failed = recordings.create(2_000).unwrap();
    let mut track = wav::Writer::create(&recordings.path(&failed).unwrap().join("others.wav")).unwrap();
    track.write(&[1, 2, 3]).unwrap();
    track.finish().unwrap();
    recordings.set_meta(&failed, &Meta { state: RecordingState::Failed, reason: Some(Reason::Failed), ..recordings.meta(&failed).unwrap() }).unwrap();
    commands::retry_recording(&state, &failed).unwrap();
    let meta = recordings.meta(&failed).unwrap();
    assert_eq!((meta.state, meta.reason), (RecordingState::Waiting, None));
    assert!(commands::retry_recording(&state, &done).is_err());

    // While a call is recorded the model stays; deleting the recording stops it first.
    let call = Observation { works: true, call: true, active: true, speaker: Some("headset".into()), ..Observation::default() };
    recorder.observe(&call, Instant::now());
    let active = commands::recordings(&state).unwrap().active.unwrap();
    assert_eq!(commands::delete_model(&state).unwrap_err(), "trwa nagrywanie albo transkrypcja");
    commands::delete_recording(&state, &active).await.unwrap();
    assert!(recorder.active().is_none() && recordings.meta(&active).is_err());

    commands::delete_all_recordings(&state).await.unwrap();
    assert!(commands::recordings(&state).unwrap().recordings.is_empty());
}

#[tokio::test]
async fn the_recording_section_keeps_and_shows_calls_captions() {
    use open_mess::recording::archive::{self, CallState, Cue, Gap, GapReason, Gaps};
    use open_mess::recording::captions::{Archiver, Notices, Setup};
    use open_mess::recording::{Meta, Reason, Recordings, Source, State as RecordingState};

    struct Silent;
    impl Notices for Silent {
        fn started(&self, _: &str) {}
    }

    let d = daemon(&[ECHO]).await;
    d.accounts.add("test-echo", info("a")).unwrap();
    d.registry.ui_ready().store(true, std::sync::atomic::Ordering::SeqCst);
    let local = d.dir.path().join("local");
    let mut state = state(&d);
    state.recorder = Some(recorder(&local));
    // Without the archive (not on Windows) its settings are null and its commands refused.
    assert_eq!(commands::recordings(&state).unwrap().captions, Value::Null);
    assert!(commands::set_captions_settings(&state, true, "pl-pl").await.is_err());
    let setup = Setup {
        accounts: Arc::clone(&d.accounts),
        gate: d.registry.gate().clone(),
        probation: d.registry.pending().unwrap().probation().clone(),
        ui_ready: Arc::clone(d.registry.ui_ready()),
        notices: Arc::new(Silent),
        free_disk: Box::new(|| u64::MAX),
        threads: Arc::clone(d.registry.threads()),
        nudge: Arc::default(),
    };
    let archiver = Archiver::new(Recordings::new(&local), setup);
    state.captions = Some(Arc::clone(&archiver));

    // Off by default, with the default language; saved and checked.
    let view = commands::recordings(&state).unwrap();
    assert_eq!((view.captions_auto, view.captions_language.as_str(), &view.captions["auto"]), (false, "pl-pl", &json!(false)));
    assert!(commands::set_captions_settings(&state, true, "../x").await.is_err());
    commands::set_captions_settings(&state, true, "en-us").await.unwrap();
    let view = commands::recordings(&state).unwrap();
    assert_eq!((view.captions_auto, view.captions_language.as_str()), (true, "en-us"));

    // A call kept now: on the list with its source and coverage, shown as text with its gaps.
    let handle = d.accounts.modules().handle("test-echo").unwrap();
    let calls = json!({"items": [{"call": "c1", "conversation": "19:meeting_x@thread.v2"}]});
    handle.call("a", "set-calls", &calls.to_string()).await.unwrap();
    let start = open_mess::recording::captions::now_ms();
    archiver.pass(start).await;
    archiver.pass(start + 5000).await;
    let said = json!({"conversation": "19:meeting_x@thread.v2", "cues": [{"at": "2999-01-01T00:00:00Z", "speaker": "Ann", "text": "<b>hej</b>"}]});
    handle.call("a", "captions-say", &said.to_string()).await.unwrap();
    archiver.pass(start + 10_000).await;
    let view = commands::recordings(&state).unwrap();
    let item = view.recordings.iter().find(|item| item.source == Source::Captions).unwrap().clone();
    assert_eq!((item.state, item.coverage, item.gaps), ("recording", Some(50), Some(1)));
    assert_eq!(view.captions["active"], 1);
    // As text, untouched, also with agents refused.
    commands::set_permissions(&state, "local", None, false, "never").unwrap();
    let shown = commands::show_captions(&state, &item.id).unwrap();
    assert_eq!((shown.cues[0].speaker.as_str(), shown.cues[0].text.as_str(), shown.damaged, shown.more), ("Ann", "<b>hej</b>", 0, false));
    assert_eq!(shown.gaps, [Gap { from: 0, to: Some(5000), reason: GapReason::LateStart }]);
    assert!(commands::show_captions(&state, "../x").is_err());

    // Deleting it while it goes on stops it first and keeps the call from being kept again.
    commands::delete_recording(&state, &item.id).await.unwrap();
    let recordings = Recordings::new(&local);
    assert!(recordings.meta(&item.id).is_err());
    let calls = archive::load_calls(&local.join("recordings")).0;
    assert_eq!(calls.iter().find(|call| call.call == "c1").map(|call| call.state), Some(CallState::Blocked));
    archiver.pass(start + MINUTE_MS).await;
    assert!(recordings.list().is_empty());

    // "Zatrzymaj" of one recording of the window, and "Usuń wszystkie" of finished ones.
    let meta = Meta { source: Source::Captions, account: Some("test-echo:a".into()), call: Some("c9".into()), ..Meta::default() };
    let done = recordings.create_with(&Meta { state: RecordingState::Done, reason: Some(Reason::Stopped), ..meta }).unwrap();
    archive::append_cues(&recordings.path(&done).unwrap(), &[Cue::capped(0, "Bob", true, "x")]).unwrap();
    Gaps::default().save(&recordings.path(&done).unwrap()).unwrap();
    commands::stop_captions(&state, None).await.unwrap();
    commands::delete_all_recordings(&state).await.unwrap();
    assert!(commands::recordings(&state).unwrap().recordings.is_empty());
}

const MINUTE_MS: u64 = 60_000;

/// A file of this crate, as the repository has it.
fn repo_file(file: &str) -> String {
    std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(file)).unwrap()
}

fn polish(c: char) -> bool {
    "ąćęłńóśźżĄĆĘŁŃÓŚŹŻ".contains(c)
}

/// Every element of index.html with text of its own has the English one in `data-en`, and every
/// `aria-label` has `data-en-aria-label` (spec 2026-10-30-ui-languages, 7.3 and 10.8).
#[test]
fn every_text_of_the_page_has_its_english() {
    let html = repo_file("ui/index.html");
    let mut texts = 0;
    for part in html.split('<').skip(1) {
        let (tag, text) = part.split_once('>').unwrap_or_else(|| panic!("unclosed <{part}"));
        let text = text.trim();
        if tag.starts_with('!') {
            continue;
        }
        // Text after a closing tag belongs to an element with children: there is no place for it.
        if tag.starts_with('/') {
            assert!(text.is_empty(), "text {text:?} after <{tag}>");
            continue;
        }
        if !text.is_empty() {
            texts += 1;
            assert!(tag.contains("data-en=\""), "<{tag}> shows {text:?} without data-en");
        }
        if tag.contains(" aria-label=\"") {
            assert!(tag.contains("data-en-aria-label=\""), "<{tag}> has an aria-label without data-en-aria-label");
        }
    }
    assert!(texts >= 17, "{texts} texts in index.html");
}

/// Every line of app.js with a Polish letter has its English beside it: in `tr(...)`, or as a form
/// of `plural` (spec 2026-10-30-ui-languages, 7.2 and 10.8).
#[test]
fn every_polish_text_of_the_window_script_has_its_english() {
    let script = repo_file("ui/app.js");
    for (number, line) in script.lines().enumerate() {
        if line.chars().any(polish) {
            let plural_form = ["one:", "few:", "many:"].iter().any(|form| line.contains(form));
            assert!(line.contains("tr(") || plural_form, "app.js:{}: {line}", number + 1);
        }
    }
}

/// Every Polish literal of the daemon's code has its English beside it: on a line that picks the
/// language, or one of the 4 lines before it (rustfmt breaks long calls), spec 10.8. Tests and
/// comments aside.
#[test]
fn every_polish_literal_of_the_daemon_has_its_english() {
    fn files(dir: &Path, found: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                files(&path, found);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                found.push(path);
            }
        }
    }
    let mut sources = Vec::new();
    files(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut sources);
    assert!(sources.len() > 30, "{sources:?}");
    for source in sources {
        let text = std::fs::read_to_string(&source).unwrap();
        let lines: Vec<&str> = text.lines().take_while(|line| !line.contains("#[cfg(test)]")).collect();
        for (at, line) in lines.iter().enumerate() {
            if line.trim_start().starts_with("//") || !line.contains('"') || !line.chars().any(polish) {
                continue;
            }
            let picked =
                lines[at.saturating_sub(4)..=at].iter().any(|line| ["pick(", "Lang::Pl", "plural_pl("].iter().any(|mark| line.contains(mark)));
            assert!(picked, "{}:{}: {line}", source.display(), at + 1);
        }
    }
}

/// The warning about a rule whose agents write on their own quotes the window's labels of the write
/// permission and names its section, in each language as the window shows them.
#[test]
fn autonomous_warning_quotes_what_the_window_shows() {
    let (script, html) = (repo_file("ui/app.js"), repo_file("ui/index.html"));
    let menu = html.split("data-section=\"permissions\"").nth(1).unwrap().split("</button>").next().unwrap();
    let english = menu.split("data-en=\"").nth(1).unwrap().split('"').next().unwrap();
    let polish = menu.rsplit('>').next().unwrap();
    assert_eq!((polish, english), ("Uprawnienia agentów", "Agent permissions"));
    for (lang, section) in [(Lang::Pl, polish), (Lang::En, english)] {
        let warning = commands::autonomous_rule(lang);
        assert!(warning.contains(section), "{warning:?} does not name {section:?}");
        let quoted: Vec<&str> = warning.split('"').skip(1).step_by(2).collect();
        assert_eq!(quoted.len(), 2, "{warning:?}");
        for label in quoted {
            assert!(script.contains(&format!("\"{label}\"")), "app.js has no label {label:?}, which the {lang:?} warning quotes");
        }
    }
}
