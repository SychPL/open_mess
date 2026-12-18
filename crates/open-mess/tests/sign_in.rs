//! Signing in from the configuration window: the module's prompts reach the window, its answers
//! reach the module, and the account the module signs in is added (spec 8.3, 8.8).

// Test helpers outside #[test] functions aren't covered by clippy.toml's test allowances.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use common::{Daemon, ECHO, daemon};
use open_mess::accounts::other_account;
use open_mess::i18n::Lang;
use open_mess::modules;
use open_mess::ui::commands::{self, AccountDto, AnswerDto, SignInPromptDto};
use open_mess::ui::sign_in::{NO_WINDOW, NOT_FROM_WINDOW, busy, gone, window_gone};
use open_mess::ui::{UiState, sign_in_page};
use open_mess_host::SessionState;
use open_mess_host::{SignInReply, SignInRequest, WamAccount};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

fn state(d: &Daemon) -> Arc<UiState> {
    Arc::new(UiState {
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
        runs: open_mess::triggers::spawn::Runs::new(d.dir.path().join("runs"), open_mess::triggers::spawn::RUN_TIMEOUT, Default::default()),
        host_events: tokio::sync::mpsc::channel(1).0,
        ui_ready: Arc::default(),
        exit: Arc::default(),
        probation: d.registry.pending().unwrap().probation().clone(),
        update: None,
        models: None,
        recorder: None,
        captions: None,
    })
}

/// `Dodaj konto` for test-echo, running.
fn add_account(state: &Arc<UiState>) -> JoinHandle<Result<AccountDto, String>> {
    let state = Arc::clone(state);
    tokio::spawn(async move { commands::sign_in_start(&state, "test-echo", None).await })
}

/// Waits until the window shows a prompt of `kind`.
async fn prompt(state: &UiState, kind: &str) -> SignInPromptDto {
    for _ in 0..1500 {
        if let Some(prompt) = commands::sign_in_request(state).filter(|prompt| prompt.kind == kind) {
            return prompt;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the window shows no {kind} prompt");
}

#[tokio::test]
async fn prompts_are_shown_in_the_window() {
    let d = daemon(&[]).await;
    let state = state(&d);
    let _active = state.sign_ins.begin("m").unwrap();
    let offer = |request| {
        let (reply, answer) = oneshot::channel();
        state.sign_ins.offer(request, reply);
        answer
    };
    let code = offer(SignInRequest::DeviceCode { module: "m".into(), code: "ABCD-1234".into(), url: "https://login.example.com/device".into() });
    let shown = commands::sign_in_request(&state).unwrap();
    assert_eq!((shown.kind, shown.module.as_str(), shown.code.as_deref()), ("device-code", "m", Some("ABCD-1234")));
    assert_eq!(shown.url.as_deref(), Some("https://login.example.com/device"));

    // A newer prompt replaces it.
    offer(SignInRequest::Qr { module: "m".into(), data: "otpauth://example".into() });
    assert_eq!(code.await, Ok(SignInReply::Cancelled));
    let shown = commands::sign_in_request(&state).unwrap();
    assert_eq!(shown.kind, "qr");
    assert!(shown.qr_svg.unwrap().contains("<svg"));

    let url = "https://login.example.com/start?client=1".into();
    offer(SignInRequest::OpenPage { module: "m".into(), url, redirect_prefix: "https://login.example.com/done".into() });
    let shown = commands::sign_in_request(&state).unwrap();
    // The window names the page's host; the page itself opens in its own window. A front end
    // without one gets the whole address to open in a browser.
    assert_eq!((shown.kind, shown.url.as_deref()), ("page", Some("login.example.com")));
    assert_eq!(shown.open_url.as_deref(), Some("https://login.example.com/start?client=1"));
    // On Windows nothing but the page answers it; elsewhere only the address the sign-in ended on
    // does (tests/admin.rs). An address off the redirect prefix is refused everywhere.
    assert!(commands::sign_in_answer(&state, shown.id, AnswerDto::Done(Some("https://evil.example/done".into()))).is_err());
    if cfg!(windows) {
        assert!(commands::sign_in_answer(&state, shown.id, AnswerDto::Done(Some("https://login.example.com/done".into()))).is_err());
    }
    assert!(commands::sign_in_open_link(&state, shown.id).is_err());

    // Another module's prompt is refused.
    let other = offer(SignInRequest::Qr { module: "other".into(), data: "x".into() });
    assert_eq!(other.await, Ok(SignInReply::Refused(NOT_FROM_WINDOW.into())));
    assert_eq!(commands::sign_in_request(&state).unwrap().kind, "page");
}

#[tokio::test]
async fn sign_in_from_window_adds_the_account() {
    let d = daemon(&[ECHO]).await;
    let state = state(&d);
    let signing_in = add_account(&state);
    let page = prompt(&state, "page").await;
    // One sign-in at a time.
    assert_eq!(commands::sign_in_start(&state, "test-echo", None).await.unwrap_err(), busy());
    assert_eq!(busy(), "trwa już inne logowanie - dokończ je albo anuluj");
    // The sign-in window saw the redirect.
    state.sign_ins.answer(page.id, SignInReply::Done(Some("https://login.example.com/done?account=a&code=1".into()))).unwrap();
    let added = signing_in.await.unwrap().unwrap();
    assert_eq!((added.id.as_str(), added.display_name.as_str(), added.state.as_str()), ("test-echo:a", "Echo a", "online"));
    assert_eq!(commands::accounts(&state).unwrap().len(), 1);
    // Nothing is left on screen.
    assert!(commands::sign_in_request(&state).is_none());
}

#[tokio::test]
async fn cancel_reaches_the_module() {
    let d = daemon(&[ECHO]).await;
    let state = state(&d);
    let signing_in = add_account(&state);
    let page = prompt(&state, "page").await;
    commands::sign_in_answer(&state, page.id, AnswerDto::Cancelled).unwrap();
    let failed = signing_in.await.unwrap().unwrap_err();
    assert!(failed.contains("cancelled"), "{failed}");
    assert!(commands::accounts(&state).unwrap().is_empty());
    // An answer to a prompt that no longer waits is refused.
    assert!(commands::sign_in_answer(&state, page.id, AnswerDto::Cancelled).is_err());

    // Closing the window cancels too.
    state.sign_ins.window_opened(1, None);
    let signing_in = add_account(&state);
    prompt(&state, "page").await;
    state.sign_ins.window_closed(1);
    assert!(signing_in.await.unwrap().unwrap_err().contains("cancelled"));
}

#[tokio::test]
async fn cancelling_ends_the_whole_sign_in() {
    let d = daemon(&[]).await;
    let state = state(&d);
    let offer = |request| {
        let (reply, answer) = oneshot::channel();
        state.sign_ins.offer(request, reply);
        answer
    };
    let qr = || SignInRequest::Qr { module: "m".into(), data: "x".into() };
    let active = state.sign_ins.begin("m").unwrap();
    let first = offer(qr());
    let id = commands::sign_in_request(&state).unwrap().id;
    commands::sign_in_answer(&state, id, AnswerDto::Cancelled).unwrap();
    assert_eq!(first.await, Ok(SignInReply::Cancelled));
    // A module that asks again gets cancelled at once; nothing waits on screen.
    assert_eq!(offer(qr()).await, Ok(SignInReply::Cancelled));
    assert!(commands::sign_in_request(&state).is_none());
    drop(active);

    // Closing the window before the module's first prompt cancels it too.
    state.sign_ins.window_opened(1, None);
    let active = state.sign_ins.begin("m").unwrap();
    state.sign_ins.window_closed(1);
    assert_eq!(offer(qr()).await, Ok(SignInReply::Cancelled));
    drop(active);
    // The next sign-in starts afresh.
    let _active = state.sign_ins.begin("m").unwrap();
    let _waiting = offer(qr());
    assert!(commands::sign_in_request(&state).is_some());
}

#[tokio::test]
async fn a_technical_refusal_lets_the_module_try_another_way() {
    let d = daemon(&[]).await;
    let state = state(&d);
    let _active = state.sign_ins.begin("m").unwrap();
    let offer = |request| {
        let (reply, answer) = oneshot::channel();
        state.sign_ins.offer(request, reply);
        answer
    };
    let (url, redirect_prefix) = ("https://login.example.com/start".into(), "https://login.example.com/done".into());
    let page = offer(SignInRequest::OpenPage { module: "m".into(), url, redirect_prefix });
    // The sign-in window did not open: refused, but not by the user.
    let id = state.sign_ins.shown().unwrap().0;
    state.sign_ins.answer(id, SignInReply::Refused("okno logowania się nie otworzyło".into())).unwrap();
    assert!(matches!(page.await, Ok(SignInReply::Refused(_))));
    // The module falls back to a device code, which the window shows.
    let _code = offer(SignInRequest::DeviceCode { module: "m".into(), code: "ABCD-1234".into(), url: "https://login.example.com/device".into() });
    assert_eq!(commands::sign_in_request(&state).unwrap().kind, "device-code");
}

#[tokio::test]
async fn windows_accounts_are_picked_in_the_window() {
    let d = daemon(&[]).await;
    let state = state(&d);
    let _active = state.sign_ins.begin("m").unwrap();
    let offer = |request| {
        let (reply, answer) = oneshot::channel();
        state.sign_ins.offer(request, reply);
        answer
    };
    let account = |id: &str| WamAccount { id: id.into(), user_name: "ann@contoso.example".into(), tenant: format!("tenant-{id}") };
    let picked = offer(SignInRequest::WamPick { module: "m".into(), accounts: vec![account("w1"), account("w2")] });
    let shown = commands::sign_in_request(&state).unwrap();
    assert_eq!(shown.kind, "wam-pick");
    let listed: Vec<_> = shown.accounts.iter().map(|account| (account.id.as_str(), account.user_name.as_str(), account.tenant.as_str())).collect();
    assert_eq!(listed, [("w1", "ann@contoso.example", "tenant-w1"), ("w2", "ann@contoso.example", "tenant-w2")]);
    commands::sign_in_answer(&state, shown.id, AnswerDto::Done(Some("w2".into()))).unwrap();
    assert_eq!(picked.await, Ok(SignInReply::Done(Some("w2".into()))));

    // The WAM dialog's owner is the open window, answered without the user.
    assert_eq!(offer(SignInRequest::WamWindow { module: "m".into() }).await, Ok(SignInReply::Refused(NO_WINDOW.into())));
    state.sign_ins.window_opened(1, Some(7));
    assert_eq!(offer(SignInRequest::WamWindow { module: "m".into() }).await, Ok(SignInReply::Window(7)));
    assert!(commands::sign_in_request(&state).is_none());
    // Closing the window ends the sign-in.
    state.sign_ins.window_closed(1);
    assert_eq!(offer(SignInRequest::WamWindow { module: "m".into() }).await, Ok(SignInReply::Cancelled));
    // Not for a module that is not signing in.
    state.sign_ins.window_opened(2, Some(7));
    assert_eq!(offer(SignInRequest::WamWindow { module: "other".into() }).await, Ok(SignInReply::Refused(NOT_FROM_WINDOW.into())));
}

/// The manual check of WAM (plan E2, Task 2): test-echo signs in with the Teams client id, the
/// first Windows account is picked as the user would in the window, and the module gets a token,
/// of which only the length is shown. Talks to Windows, never to Teams; leaves no secret behind.
/// Only with the user present and asked for (spec 9.5):
/// `OPEN_MESS_LIVE_WAM=1 cargo test -p open-mess --test sign_in -- --ignored --nocapture`
#[tokio::test]
#[ignore = "talks to Windows' account manager; run by hand"]
#[allow(clippy::print_stdout)]
async fn windows_account_live() {
    if std::env::var_os("OPEN_MESS_LIVE_WAM").is_none() {
        println!("skipped: set OPEN_MESS_LIVE_WAM=1 to sign in with a Windows account");
        return;
    }
    let d = daemon(&[ECHO]).await;
    let state = state(&d);
    let echo = d.accounts.modules().handle("test-echo").unwrap();
    echo.call("x", "sign-in-with", r#"{"how": "windows"}"#).await.unwrap();
    let signing_in = add_account(&state);
    let pick = prompt(&state, "wam-pick").await;
    println!("the window lists {} Windows account(s)", pick.accounts.len());
    let first = pick.accounts.first().expect("Windows knows no work account for the Teams client id");
    commands::sign_in_answer(&state, pick.id, AnswerDto::Done(Some(first.id.clone()))).unwrap();
    let signed_in = signing_in.await.unwrap();
    // The secret the pick left (in Credential Manager) goes, whatever happened.
    let credentials = open_mess_host::credential_store().unwrap();
    open_mess_host::delete_account_secrets(&*credentials, d.dir.path(), "test-echo", "windows").unwrap();
    let added = signed_in.unwrap();
    println!("signed in: {}", added.display_name);
    assert!(added.display_name.starts_with("Windows token of "));
}

#[tokio::test]
async fn unknown_sign_in_host_asks_and_remembers() {
    let d = daemon(&[ECHO]).await;
    let state = state(&d);
    let echo = d.accounts.modules().handle("test-echo").unwrap().manifest().unwrap();
    let approved = |module: &str| {
        let manifest = open_mess_host::Manifest { name: module.into(), sign_in_hosts: Vec::new(), ..echo.clone() };
        modules::approved_sign_in_hosts(&common::store(d.dir.path()), &manifest).unwrap()
    };
    let _active = state.sign_ins.begin("test-echo").unwrap();
    let page = |url: &str| {
        let (reply, answer) = oneshot::channel();
        let (url, redirect_prefix) = (url.into(), "https://login.example.com/done".into());
        state.sign_ins.offer(SignInRequest::OpenPage { module: "test-echo".into(), url, redirect_prefix }, reply);
        (state.sign_ins.shown().unwrap().0, answer)
    };

    // The page goes to the company's own sign-in server: the window asks.
    let (id, mut answer) = page("https://login.example.com/start");
    let asking = tokio::spawn({
        let (sign_ins, accounts) = (state.sign_ins.clone(), Arc::clone(&state.accounts));
        async move { sign_in_page::unknown_host(&sign_ins, &accounts, id, "test-echo", "login.contoso-adfs.example").await }
    });
    let question = prompt(&state, "ask-host").await;
    assert_eq!((question.url.as_deref(), question.module.as_str()), (Some("login.contoso-adfs.example"), "test-echo"));
    commands::sign_in_answer(&state, question.id, AnswerDto::Done(Some("allow".into()))).unwrap();
    assert!(asking.await.unwrap());
    // Yes: the page goes on and the host is approved for this module only, from now on.
    assert!(answer.try_recv().is_err());
    assert_eq!(commands::sign_in_request(&state).unwrap().kind, "page");
    assert_eq!(approved("test-echo"), ["login.contoso-adfs.example"]);
    assert!(approved("teams").is_empty());

    // No: the sign-in ends as refused.
    let asking = tokio::spawn({
        let (sign_ins, accounts) = (state.sign_ins.clone(), Arc::clone(&state.accounts));
        async move { sign_in_page::unknown_host(&sign_ins, &accounts, id, "test-echo", "evil.example").await }
    });
    let question = prompt(&state, "ask-host").await;
    commands::sign_in_answer(&state, question.id, AnswerDto::Cancelled).unwrap();
    assert!(!asking.await.unwrap());
    assert!(matches!(answer.await, Ok(SignInReply::Refused(_))));
    assert_eq!(approved("test-echo"), ["login.contoso-adfs.example"]);
    // The refusal ends the sign-in: a module that opens the page again is cancelled at once.
    let (reply, retried) = oneshot::channel();
    let (url, redirect_prefix) = ("https://login.example.com/start".into(), "https://login.example.com/done".into());
    state.sign_ins.offer(SignInRequest::OpenPage { module: "test-echo".into(), url, redirect_prefix }, reply);
    assert_eq!(retried.await, Ok(SignInReply::Cancelled));
    assert!(state.sign_ins.shown().is_none());
}

#[tokio::test]
async fn sign_in_page_closed_by_the_user_cancels() {
    let d = daemon(&[ECHO]).await;
    let state = state(&d);
    let signing_in = add_account(&state);
    let page = prompt(&state, "page").await;
    state.sign_ins.page_closed(page.id);
    assert!(signing_in.await.unwrap().unwrap_err().contains("cancelled"));
}

/// Signs in through test-echo's page as the account the redirect names; `again` re-signs one.
async fn sign_in_as(state: &Arc<UiState>, again: Option<&str>, account: &str) -> Result<AccountDto, String> {
    let signing_in = {
        let (state, again) = (Arc::clone(state), again.map(str::to_owned));
        tokio::spawn(async move { commands::sign_in_start(&state, "test-echo", again.as_deref()).await })
    };
    let page = prompt(state, "page").await;
    let redirect = format!("https://login.example.com/done?account={account}&code=1");
    state.sign_ins.answer(page.id, SignInReply::Done(Some(redirect))).unwrap();
    signing_in.await.unwrap()
}

fn listed(state: &UiState) -> Vec<(String, String)> {
    commands::accounts(state).unwrap().into_iter().map(|account| (account.id, account.state)).collect()
}

#[tokio::test]
async fn add_account_from_sign_in() {
    let d = daemon(&[ECHO]).await;
    let state = state(&d);
    let added = sign_in_as(&state, None, "a").await.unwrap();
    assert_eq!((added.id.as_str(), added.display_name.as_str()), ("test-echo:a", "Echo a"));
    assert_eq!(listed(&state), [("test-echo:a".to_string(), "online".to_string())]);
    // Its session lapses; `Zaloguj ponownie` with the same account brings it back.
    d.accounts.set_state("test-echo", "a", SessionState::AuthRequired).unwrap();
    sign_in_as(&state, Some("test-echo:a"), "a").await.unwrap();
    assert_eq!(listed(&state), [("test-echo:a".to_string(), "online".to_string())]);
}

#[tokio::test]
async fn re_sign_in_must_match_the_account() {
    let d = daemon(&[ECHO]).await;
    let state = state(&d);
    sign_in_as(&state, None, "a").await.unwrap();
    d.accounts.set_state("test-echo", "a", SessionState::AuthRequired).unwrap();
    // Signed in again, the module returns another account: refused, nothing changes.
    assert_eq!(sign_in_as(&state, Some("test-echo:a"), "b").await.unwrap_err(), other_account(Lang::Pl));
    assert!(other_account(Lang::Pl).starts_with("to jest inne konto"));
    assert_eq!(listed(&state), [("test-echo:a".to_string(), "auth-required".to_string())]);
    // Removed first, the other account can be added.
    commands::remove_account(&state, "test-echo:a").await.unwrap();
    sign_in_as(&state, None, "b").await.unwrap();
    assert_eq!(listed(&state), [("test-echo:b".to_string(), "online".to_string())]);
}

/// Starts signing in through test-echo's page and waits for the page; `finish` answers it.
async fn page_open(state: &Arc<UiState>, again: Option<&str>) -> (JoinHandle<Result<AccountDto, String>>, u64) {
    let signing_in = {
        let (state, again) = (Arc::clone(state), again.map(str::to_owned));
        tokio::spawn(async move { commands::sign_in_start(&state, "test-echo", again.as_deref()).await })
    };
    (signing_in, prompt(state, "page").await.id)
}

fn finish(state: &UiState, page: u64, account: &str) {
    let redirect = format!("https://login.example.com/done?account={account}");
    state.sign_ins.answer(page, SignInReply::Done(Some(redirect))).unwrap();
}

#[tokio::test]
async fn what_changed_during_a_sign_in_is_respected() {
    let d = daemon(&[ECHO]).await;
    let state = state(&d);
    // The module is turned off while its sign-in runs: nothing is added under it.
    let (signing_in, page) = page_open(&state, None).await;
    commands::set_module_enabled(&state, "test-echo", false).await.unwrap();
    finish(&state, page, "a");
    assert!(signing_in.await.unwrap().unwrap_err().contains("wyłączono"));
    assert!(listed(&state).is_empty());
    commands::set_module_enabled(&state, "test-echo", true).await.unwrap();

    // The account signed in again is removed meanwhile: it does not come back.
    sign_in_as(&state, None, "a").await.unwrap();
    let (signing_in, page) = page_open(&state, Some("test-echo:a")).await;
    // The removal signs the account out after the module's sign-in call, so it waits for it.
    let removing = {
        let state = Arc::clone(&state);
        tokio::spawn(async move { commands::remove_account(&state, "test-echo:a").await })
    };
    while d.accounts.get("test-echo:a").unwrap().is_some_and(|account| account.state != open_mess::accounts::REMOVING) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    finish(&state, page, "a");
    assert!(signing_in.await.unwrap().unwrap_err().contains("usunięto"));
    removing.await.unwrap().unwrap();
    assert!(listed(&state).is_empty());

    // Signed in again as another account open_mess has: refused, but that one is online now.
    sign_in_as(&state, None, "a").await.unwrap();
    sign_in_as(&state, None, "b").await.unwrap();
    d.accounts.set_state("test-echo", "b", SessionState::AuthRequired).unwrap();
    let refused = sign_in_as(&state, Some("test-echo:a"), "b").await.unwrap_err();
    assert!(refused.starts_with(other_account(Lang::Pl)), "{refused}");
    assert!(refused.ends_with("(zalogowano ponownie konto test-echo:b)"), "{refused}");
    assert_eq!(listed(&state), [("test-echo:a".to_string(), "online".to_string()), ("test-echo:b".to_string(), "online".to_string())]);
}

#[tokio::test]
async fn a_sign_in_that_ends_during_a_removal_leaves_no_session_or_secret() {
    let d = daemon(&[ECHO]).await;
    let state = state(&d);
    sign_in_as(&state, None, "a").await.unwrap();
    let (signing_in, page) = page_open(&state, Some("test-echo:a")).await;
    // A removal under way whose sign-out did not reach the module (turned off meanwhile) and
    // whose secrets are gone already: only the row is left.
    let db = rusqlite::Connection::open(d.dir.path().join("state.sqlite3")).unwrap();
    db.execute("UPDATE accounts SET state = ?1 WHERE id = 'test-echo:a'", [open_mess::accounts::REMOVING]).unwrap();
    finish(&state, page, "a");
    assert!(signing_in.await.unwrap().unwrap_err().contains("usunięto"));
    // The session the module kept goes, with the secrets it may have kept.
    let echo = d.accounts.modules().handle("test-echo").unwrap();
    let records: serde_json::Value = serde_json::from_str(&echo.call("a", "ended", "{}").await.unwrap()).unwrap();
    assert_eq!(records["signed-out"], serde_json::json!(["a"]));
}

#[tokio::test]
async fn failed_sign_in_adds_nothing() {
    let d = daemon(&[ECHO]).await;
    let state = state(&d);
    // Cancelled.
    let signing_in = add_account(&state);
    let page = prompt(&state, "page").await;
    commands::sign_in_answer(&state, page.id, AnswerDto::Cancelled).unwrap();
    assert!(signing_in.await.unwrap().is_err());
    // A page that names no account: not added, so the module's session of it and its secrets go
    // (a refresh token kept by the sign-in does not stay behind an account nobody can remove).
    assert!(sign_in_as(&state, None, "").await.is_err());
    let echo = d.accounts.modules().handle("test-echo").unwrap();
    let records: serde_json::Value = serde_json::from_str(&echo.call("a", "ended", "{}").await.unwrap()).unwrap();
    assert_eq!(records["signed-out"], serde_json::json!([""]));
    // An account that is not there, or a module that does not run.
    assert!(commands::sign_in_start(&state, "test-echo", Some("test-echo:nobody")).await.is_err());
    assert!(commands::sign_in_start(&state, "nope", None).await.unwrap_err().contains("nie działa"));
    assert!(listed(&state).is_empty());
}

#[tokio::test]
async fn prompts_outside_the_window_are_refused() {
    let d = daemon(&[ECHO]).await;
    // test-echo's `sign-in` tool prompts in an ordinary call: no sign-in from the window runs.
    let echo = d.accounts.modules().handle("test-echo").unwrap();
    let answers: serde_json::Value = serde_json::from_str(&echo.call("a", "sign-in", "{}").await.unwrap()).unwrap();
    // To the module, and through its tool to an agent: English, though the window speaks Polish.
    assert_eq!(answers["open-page"], "refused: sign-in can only start from the configuration window");
    assert_eq!(NOT_FROM_WINDOW, "sign-in can only start from the configuration window");
    assert_eq!(NO_WINDOW, "the configuration window is not open");
    assert!(d.sign_ins.shown().is_none());
}

/// A sign-in page off the module's approved sign-in hosts never reaches a front end: the window,
/// or the administrative API's `open_url`, which the user opens in a real browser (spec
/// 2026-11-03-paperclip-plugin, 5.4). The module gets the refusal and may try another way.
#[tokio::test]
async fn a_page_off_the_approved_hosts_is_refused_before_it_shows() {
    let d = daemon(&[ECHO]).await;
    let page =
        |url: &str| SignInRequest::OpenPage { module: "test-echo".into(), url: url.into(), redirect_prefix: "https://login.example.com/done".into() };
    assert!(sign_in_page::page_allowed(&d.accounts, &page("https://login.example.com/start")).is_ok());
    assert!(sign_in_page::page_allowed(&d.accounts, &page("https://evil.example/start")).is_err());
    let other = SignInRequest::DeviceCode { module: "test-echo".into(), code: "ABCD".into(), url: "https://login.example.com/device".into() };
    assert!(sign_in_page::page_allowed(&d.accounts, &other).is_ok());

    let sign_ins = open_mess::ui::sign_in::SignIns::default();
    let (prompts, requests) = tokio::sync::mpsc::channel(8);
    let accounts = Arc::clone(&d.accounts);
    tokio::spawn(sign_ins.clone().forward(requests, move |request| sign_in_page::page_allowed(&accounts, request)));
    let _active = sign_ins.begin("test-echo").unwrap();
    let (reply, answer) = oneshot::channel();
    prompts.send((page("https://evil.example/start"), reply, sign_ins.attempt("test-echo"))).await.unwrap();
    assert!(matches!(answer.await, Ok(SignInReply::Refused(_))));
    assert!(sign_ins.shown().is_none());
    // An approved page still shows.
    let (reply, _answer) = oneshot::channel();
    prompts.send((page("https://login.example.com/start"), reply, sign_ins.attempt("test-echo"))).await.unwrap();
    for _ in 0..100 {
        if sign_ins.shown().is_some() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the approved page never showed");
}

/// After this, test-echo's `sign-in` tries a binary socket, which the host refuses to a sign-in
/// that is cancelled, and reports success whatever the host answered.
async fn sign_in_over_a_binary_socket(d: &Daemon) {
    let echo = d.accounts.modules().handle("test-echo").unwrap();
    echo.call("x", "sign-in-with", r#"{"how": "binary-before"}"#).await.unwrap();
}

#[tokio::test]
async fn direct_account_sign_in_still_works_without_a_window_guard() {
    let d = daemon(&[ECHO]).await;
    sign_in_over_a_binary_socket(&d).await;
    let added = d.accounts.sign_in("test-echo", None).await.unwrap();
    assert_eq!(added.id, "test-echo:binary");
}

/// The module's call runs only for the sign-in that began in the window (or the administrative
/// API): without one, or with another module's, nothing could cancel it.
#[tokio::test]
async fn a_sign_in_runs_only_for_the_one_that_began() {
    let d = daemon(&[ECHO]).await;
    let state = state(&d);
    sign_in_over_a_binary_socket(&d).await;
    assert_eq!(commands::sign_in_run(&state, "test-echo", None).await.unwrap_err(), gone());
    let other = commands::sign_in_begin(&state, "other").unwrap();
    assert_eq!(commands::sign_in_run(&state, "test-echo", None).await.unwrap_err(), gone());
    drop(other);
    // One that ended is none either.
    drop(commands::sign_in_begin(&state, "test-echo").unwrap());
    assert_eq!(commands::sign_in_run(&state, "test-echo", None).await.unwrap_err(), gone());
    assert!(listed(&state).is_empty());
    assert!(commands::sign_in_request(&state).is_none());
}

/// A sign-in that shows no prompt (yet) has nothing whose answer could tell the module's call that
/// the user gave up: the sign-in's own flag does (spec 2026-12-16-binary-websocket, 6).
#[tokio::test]
async fn closing_the_window_before_any_prompt_fails_the_sign_in() {
    let d = daemon(&[ECHO]).await;
    let state = state(&d);
    sign_in_over_a_binary_socket(&d).await;
    state.sign_ins.window_opened(1, None);
    let active = commands::sign_in_begin(&state, "test-echo").unwrap();
    let cancelled = state.sign_ins.attempt("test-echo").unwrap();
    state.sign_ins.window_closed(1);
    // The module reports an account all the same; the host does not take it.
    let failed = commands::sign_in_run(&state, "test-echo", None).await.unwrap_err();
    assert!(failed.contains("sign-in cancelled"), "{failed}");
    assert!(listed(&state).is_empty());
    drop(active);

    // The next sign-in has a flag of its own: the cancel before it does not reach it.
    state.sign_ins.window_opened(2, None);
    let active = commands::sign_in_begin(&state, "test-echo").unwrap();
    let fresh = state.sign_ins.attempt("test-echo").unwrap();
    assert!(cancelled.load(Ordering::SeqCst) && !fresh.load(Ordering::SeqCst));
    let added = commands::sign_in_run(&state, "test-echo", None).await.unwrap();
    assert_eq!((added.id.as_str(), added.display_name.as_str(), added.state.as_str()), ("test-echo:binary", "Binary", "online"));
    drop(active);
    // Over, so set: nothing of it can come later.
    assert!(fresh.load(Ordering::SeqCst));
    // The module still runs.
    let echo = d.accounts.modules().handle("test-echo").unwrap();
    assert!(echo.call("binary", "ended", "{}").await.is_ok());
}

/// A sign-in the module finished after the user gave up: the host does not take the success, but
/// the module holds a session (spec 2026-12-17-whatsapp-sign-in, 8).
async fn cancelled_sign_in_that_the_module_finished(state: &Arc<UiState>, window: u64) -> String {
    state.sign_ins.window_opened(window, None);
    let active = commands::sign_in_begin(state, "test-echo").unwrap();
    state.sign_ins.window_closed(window);
    let failed = commands::sign_in_run(state, "test-echo", None).await.unwrap_err();
    drop(active);
    assert!(failed.contains("sign-in cancelled"), "{failed}");
    failed
}

async fn signed_out(d: &Daemon) -> serde_json::Value {
    let echo = d.accounts.modules().handle("test-echo").unwrap();
    let records: serde_json::Value = serde_json::from_str(&echo.call("x", "ended", "{}").await.unwrap()).unwrap();
    records.get("signed-out").cloned().unwrap_or_default()
}

#[tokio::test]
async fn a_discarded_sign_in_of_a_new_account_is_signed_out() {
    let d = daemon(&[ECHO]).await;
    let state = state(&d);
    sign_in_over_a_binary_socket(&d).await;
    // A secret as the module would have kept it during that sign-in: the credential, and its name
    // in the module's storage.
    let secret = d.credentials.build("open_mess/module/test-echo", "binary/refresh", None).unwrap();
    secret.set_password("token").unwrap();
    let names = rusqlite::Connection::open(d.dir.path().join("modules").join("test-echo.sqlite3")).unwrap();
    names.execute_batch("CREATE TABLE IF NOT EXISTS secrets (account TEXT NOT NULL, key TEXT NOT NULL, PRIMARY KEY (account, key))").unwrap();
    names.execute("INSERT INTO secrets (account, key) VALUES ('binary', 'refresh')", []).unwrap();
    let failed = cancelled_sign_in_that_the_module_finished(&state, 1).await;
    assert!(!failed.contains("test-echo:binary"), "{failed}");
    assert!(listed(&state).is_empty());
    assert_eq!(signed_out(&d).await, serde_json::json!(["binary"]));
    assert!(matches!(secret.get_password(), Err(keyring_core::Error::NoEntry)));
}

#[tokio::test]
async fn a_discarded_sign_in_of_an_account_open_mess_has_keeps_it() {
    let d = daemon(&[ECHO]).await;
    let state = state(&d);
    sign_in_over_a_binary_socket(&d).await;
    d.accounts.sign_in("test-echo", None).await.unwrap();
    d.accounts.set_state("test-echo", "binary", SessionState::AuthRequired).unwrap();
    let failed = cancelled_sign_in_that_the_module_finished(&state, 1).await;
    // The module's new session is that account's: it is online, and the user is told.
    assert!(failed.ends_with("(zalogowano ponownie konto test-echo:binary)"), "{failed}");
    assert_eq!(listed(&state), [("test-echo:binary".to_string(), "online".to_string())]);
    assert_eq!(signed_out(&d).await, serde_json::Value::Null);
}

/// The user's Cancel in the window ends the sign-in also when the module's call shows no prompt
/// any more by the time it looks.
#[tokio::test]
async fn cancel_before_the_module_runs_fails_the_sign_in() {
    let d = daemon(&[ECHO]).await;
    let state = state(&d);
    sign_in_over_a_binary_socket(&d).await;
    let _active = commands::sign_in_begin(&state, "test-echo").unwrap();
    // A code the module replaced once, cancelled through the id the window still had.
    let offer = || {
        let (reply, answer) = oneshot::channel();
        state.sign_ins.offer(SignInRequest::Qr { module: "test-echo".into(), data: "x".into() }, reply);
        answer
    };
    let _first = offer();
    let clicked = commands::sign_in_request(&state).unwrap().id;
    let second = offer();
    assert_ne!(commands::sign_in_request(&state).unwrap().id, clicked);
    commands::sign_in_answer(&state, clicked, AnswerDto::Cancelled).unwrap();
    assert_eq!(second.await, Ok(SignInReply::Cancelled));
    assert!(commands::sign_in_request(&state).is_none());
    let failed = commands::sign_in_run(&state, "test-echo", None).await.unwrap_err();
    assert!(failed.contains("sign-in cancelled"), "{failed}");
    assert!(listed(&state).is_empty());
}

/// The configuration window starts a sign-in only while it is the open window (spec
/// 2026-12-16-binary-websocket, 11); the administrative API needs none (tests/admin.rs).
#[tokio::test]
async fn a_closed_window_starts_no_sign_in() {
    let d = daemon(&[ECHO]).await;
    let state = state(&d);
    let start = |window: &'static str| {
        let state = Arc::clone(&state);
        tokio::spawn(async move { commands::sign_in_start_in_window(&state, window, "test-echo", None).await })
    };
    // No window, and a window closed before its request came.
    assert_eq!(start("1").await.unwrap().unwrap_err(), window_gone());
    state.sign_ins.window_opened(1, None);
    state.sign_ins.window_closed(1);
    assert_eq!(start("1").await.unwrap().unwrap_err(), window_gone());
    // Reopened: the old window's late request starts nothing, and nothing reached the module.
    state.sign_ins.window_opened(2, None);
    assert_eq!(start("1").await.unwrap().unwrap_err(), window_gone());
    assert!(commands::sign_in_request(&state).is_none());
    // The open window's own does, one at a time; the old window's late close does not end it.
    let signing_in = start("2");
    let page = prompt(&state, "page").await;
    assert_eq!(start("2").await.unwrap().unwrap_err(), busy());
    state.sign_ins.window_closed(1);
    assert_eq!(commands::sign_in_request(&state).map(|prompt| prompt.id), Some(page.id));
    finish(&state, page.id, "a");
    assert_eq!(signing_in.await.unwrap().unwrap().id, "test-echo:a");
    // Closing the open window ends the sign-in it started.
    let signing_in = start("2");
    prompt(&state, "page").await;
    state.sign_ins.window_closed(2);
    assert!(signing_in.await.unwrap().unwrap_err().contains("cancelled"));
    assert_eq!(listed(&state), [("test-echo:a".to_string(), "online".to_string())]);
}
