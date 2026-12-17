//! The sign-in imports: prompts reach the daemon's side of the window, the user's answer reaches
//! the module, and the wait has its own budget instead of the call limit (spec 8.3, R4). A sign-in
//! over a binary WebSocket polls its socket inside the one call, against a loopback peer (spec
//! 2026-12-16-binary-websocket).

// clippy.toml allows unwrap in #[test] functions only; the helpers here are test code too.
#![allow(clippy::unwrap_used)]

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use common::{Peer, context, context_in, steps, wasm};
use open_mess_host::{
    AccountInfo, Engine, HostError, ModuleContext, ModuleError, ModuleHandle, ModuleState, Prompt, SignInPrompts, SignInReply, SignInRequest, limits,
};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;

/// test-echo's `sign-in` tool running, with the prompts it sends.
async fn signing_in(budget: Duration) -> (JoinHandle<String>, mpsc::Receiver<Prompt>) {
    let engine = Engine::with_limits(limits::for_tests()).unwrap();
    let (sender, prompts) = mpsc::channel(8);
    let ctx = ModuleContext { sign_in: SignInPrompts::with_budget(sender, budget), ..context() };
    let echo: ModuleHandle = engine.load(&wasm("open_mess_test_echo"), ctx).await.unwrap();
    (tokio::spawn(async move { echo.call("a", "sign-in", "{}").await.unwrap() }), prompts)
}

/// test-echo asks for a scope its manifest does not declare.
const WAM: &str = r#"refused: scope \"scope\" is not in the module's manifest"#;

#[tokio::test]
async fn device_code_reaches_the_window() {
    let (call, mut prompts) = signing_in(Duration::from_secs(30)).await;
    let (code, _, _) = prompts.recv().await.unwrap();
    let url = "https://login.example.com/device".into();
    assert_eq!(code, SignInRequest::DeviceCode { module: "test-echo".into(), code: "ABCD-1234".into(), url });
    let (page, reply, _) = prompts.recv().await.unwrap();
    let (url, redirect_prefix) = ("https://login.example.com/".into(), "https://login.example.com/done".into());
    assert_eq!(page, SignInRequest::OpenPage { module: "test-echo".into(), url, redirect_prefix });
    // The user takes longer than the call limit: waiting for them does not count.
    tokio::time::sleep(limits::for_tests().call_timeout + Duration::from_millis(500)).await;
    reply.send(SignInReply::Done(Some("https://login.example.com/done?code=1".into()))).unwrap();
    assert_eq!(call.await.unwrap(), format!(r#"{{"open-page":"ok","wam-token":"{WAM}"}}"#));
}

#[tokio::test]
async fn cancel_reaches_the_module() {
    let (call, mut prompts) = signing_in(Duration::from_secs(10)).await;
    prompts.recv().await.unwrap();
    let (_, reply, _) = prompts.recv().await.unwrap();
    reply.send(SignInReply::Cancelled).unwrap();
    assert_eq!(call.await.unwrap(), format!(r#"{{"open-page":"cancelled","wam-token":"{WAM}"}}"#));
}

#[tokio::test]
async fn budget_expires_as_timed_out() {
    let (call, mut prompts) = signing_in(Duration::from_millis(300)).await;
    prompts.recv().await.unwrap();
    // Nobody answers the page.
    let (_unanswered, _reply, _) = prompts.recv().await.unwrap();
    assert_eq!(call.await.unwrap(), format!(r#"{{"open-page":"timed-out","wam-token":"{WAM}"}}"#));
}

/// test-echo signing in with a device code (in its own data folder), and its prompts.
async fn device_code(
    data_dir: &std::path::Path,
    budget: Duration,
) -> (ModuleHandle, JoinHandle<Result<AccountInfo, HostError>>, mpsc::Receiver<Prompt>) {
    sign_in_with(data_dir, "device-code", budget).await
}

/// The prompts that wait for the window at most.
const PROMPT_QUEUE: usize = 8;

/// test-echo in its own data folder, and its prompts.
async fn echo_in(data_dir: &std::path::Path, budget: Duration) -> (ModuleHandle, mpsc::Receiver<Prompt>) {
    let engine = Engine::with_limits(limits::for_tests()).unwrap();
    let (sender, prompts) = mpsc::channel(PROMPT_QUEUE);
    let ctx = ModuleContext { sign_in: SignInPrompts::with_budget(sender, budget), ..context_in(data_dir.to_path_buf()) };
    (engine.load(&wasm("open_mess_test_echo"), ctx).await.unwrap(), prompts)
}

/// test-echo signing in the way `how` names (its `sign-in-with` tool), in its own data folder.
async fn sign_in_with(
    data_dir: &std::path::Path,
    how: &str,
    budget: Duration,
) -> (ModuleHandle, JoinHandle<Result<AccountInfo, HostError>>, mpsc::Receiver<Prompt>) {
    let (echo, prompts) = echo_in(data_dir, budget).await;
    echo.call("a", "sign-in-with", &format!(r#"{{"how": "{how}"}}"#)).await.unwrap();
    let signing_in = tokio::spawn({
        let echo = echo.clone();
        async move { echo.sign_in().await }
    });
    (echo, signing_in, prompts)
}

#[tokio::test]
async fn code_on_screen_does_not_count_and_cancel_stops_it() {
    let dir = tempfile::tempdir().unwrap();
    let (echo, signing_in, mut prompts) = device_code(dir.path(), Duration::from_secs(30)).await;
    let (code, reply, _) = prompts.recv().await.unwrap();
    assert!(matches!(&code, SignInRequest::DeviceCode { code, .. } if code == "WXYZ-5678"), "{code:?}");
    // The module polls while the user takes longer than the call limit.
    tokio::time::sleep(limits::for_tests().call_timeout + Duration::from_secs(1)).await;
    assert!(!signing_in.is_finished());
    reply.send(SignInReply::Cancelled).unwrap();
    let result = signing_in.await.unwrap();
    assert!(matches!(&result, Err(HostError::Module(ModuleError::Platform(why))) if why == "sign-in cancelled"), "{result:?}");
    // Not a crash.
    assert_eq!(echo.state(), ModuleState::Running);
}

#[tokio::test]
async fn code_budget_expires_as_timed_out() {
    let dir = tempfile::tempdir().unwrap();
    let (echo, signing_in, mut prompts) = device_code(dir.path(), Duration::from_millis(500)).await;
    let (_code, _unanswered, _) = prompts.recv().await.unwrap();
    let result = signing_in.await.unwrap();
    assert!(matches!(&result, Err(HostError::Module(ModuleError::Platform(why))) if why == "sign-in timed out"), "{result:?}");
    assert_eq!(echo.state(), ModuleState::Running);
}

#[tokio::test]
async fn cancel_is_kept_when_the_code_is_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let (echo, signing_in, mut prompts) = sign_in_with(dir.path(), "qr-refresh", Duration::from_secs(30)).await;
    // The user cancels the first code before the module shows the second one.
    let (_, first, _) = prompts.recv().await.unwrap();
    first.send(SignInReply::Cancelled).unwrap();
    let (_second, _reply, _) = prompts.recv().await.unwrap();
    // The module's polls still learn of the cancel.
    let result = signing_in.await.unwrap();
    assert!(matches!(&result, Err(HostError::Module(ModuleError::Platform(why))) if why == "sign-in cancelled"), "{result:?}");
    assert_eq!(echo.state(), ModuleState::Running);
}

#[tokio::test]
async fn cancel_stops_a_module_that_keeps_showing_codes() {
    let dir = tempfile::tempdir().unwrap();
    let (_echo, signing_in, mut prompts) = sign_in_with(dir.path(), "qr-loop", Duration::from_secs(30)).await;
    let started = std::time::Instant::now();
    let cancel_at = limits::for_tests().call_timeout + Duration::from_secs(1);
    // As the window's side does: a newer code replaces the shown one, and once the user cancelled,
    // every later one is cancelled at once.
    let window = tokio::spawn(async move {
        let mut shown: Option<oneshot::Sender<SignInReply>> = None;
        while let Some((_, reply, _)) = prompts.recv().await {
            if let Some(old) = shown.take() {
                let _ = old.send(SignInReply::Cancelled);
            }
            if started.elapsed() < cancel_at {
                shown = Some(reply);
            } else {
                let _ = reply.send(SignInReply::Cancelled);
            }
        }
    });
    // Until the cancel the codes stop the clock; after it the call limit stops the module, which
    // would show codes forever.
    let result = signing_in.await.unwrap();
    assert!(matches!(result, Err(HostError::Timeout)), "{result:?}");
    assert!(started.elapsed() > cancel_at, "{:?}", started.elapsed());
    window.abort();
}

#[tokio::test]
async fn without_a_window_sign_in_is_refused() {
    // The common context's prompts go nowhere.
    let echo = Engine::with_limits(limits::for_tests()).unwrap().load(&wasm("open_mess_test_echo"), context()).await.unwrap();
    let refused = "refused: sign-in UI not available";
    assert_eq!(echo.call("a", "sign-in", "{}").await.unwrap(), format!(r#"{{"open-page":"{refused}","wam-token":"{WAM}"}}"#));
}

#[tokio::test]
async fn scope_patterns_cover_one_label_of_an_allowed_host() {
    // The fake stands for Windows: whatever reaches it is recorded.
    let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let fake: open_mess_host::FakeWam = {
        let asked = std::sync::Arc::clone(&asked);
        std::sync::Arc::new(move |scopes, _, _| {
            asked.lock().unwrap().extend(scopes.iter().cloned());
            Ok("token".to_string())
        })
    };
    let engine = Engine::with_limits(limits::for_tests()).unwrap().with_fake_wam(fake);
    let echo = engine.load(&wasm("open_mess_test_echo"), context()).await.unwrap();
    let token = |scope: &str| {
        let echo = echo.clone();
        let args = serde_json::json!({ "scopes": [scope] }).to_string();
        async move { echo.call("a", "wam-token", &args).await.unwrap() }
    };
    // Literal scopes as they are, and the manifest's `https://*.sharepoint.com/.default` for one
    // tenant's site.
    for good in ["https://ic3.teams.office.com/.default", "https://contoso-my.sharepoint.com/.default", "https://contoso.sharepoint.com/.default"] {
        assert_eq!(token(good).await, r#"{"token":"token"}"#, "{good}");
    }
    for bad in [
        "https://a.b.sharepoint.com/.default",
        "https://sharepoint.com/.default",
        "https://x.sharepoint.com.evil.example/.default",
        "https://x.sharepoint.com/AllSites.Read",
        "https://x.sharepoint.com:443/.default",
        "https://u@x.sharepoint.com/.default",
        "https://X.sharepoint.com/.default",
        "https://x.sharepoint.com/.default?x=1",
        "http://x.sharepoint.com/.default",
        "https://*.sharepoint.com/.default",
    ] {
        let refused = format!(r#"{{"error":"refused: scope \"{bad}\" is not in the module's manifest"}}"#);
        assert_eq!(token(bad).await, refused, "{bad}");
    }
    // None of the refused ones reached Windows.
    assert_eq!(asked.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn wam_available_follows_the_host() {
    let available = |engine: Engine| async move {
        let echo = engine.load(&wasm("open_mess_test_echo"), context()).await.unwrap();
        echo.call("a", "wam-available", "{}").await.unwrap()
    };
    // A real build has WAM on Windows only.
    let real = Engine::with_limits(limits::for_tests()).unwrap();
    assert_eq!(available(real).await, format!(r#"{{"available":{}}}"#, cfg!(windows)));
    let fake: open_mess_host::FakeWam = std::sync::Arc::new(|_, _, _| Ok("token".to_string()));
    let with_fake = Engine::with_limits(limits::for_tests()).unwrap().with_fake_wam(fake.clone());
    assert_eq!(available(with_fake).await, r#"{"available":true}"#);
    // `without_wam` drops a fake set before it, and a fake set after it brings WAM back.
    let without = Engine::with_limits(limits::for_tests()).unwrap().with_fake_wam(fake.clone()).without_wam();
    assert_eq!(available(without.clone()).await, r#"{"available":false}"#);
    // Nor does `wam-token` reach Windows' own WAM on a Windows test machine.
    let echo = without.load(&wasm("open_mess_test_echo"), context()).await.unwrap();
    let args = serde_json::json!({ "scopes": ["https://ic3.teams.office.com/.default"] }).to_string();
    assert_eq!(echo.call("a", "wam-token", &args).await.unwrap(), r#"{"error":"refused: Windows account sign-in exists only on Windows"}"#);
    let back = Engine::with_limits(limits::for_tests()).unwrap().without_wam().with_fake_wam(fake);
    assert_eq!(available(back).await, r#"{"available":true}"#);
}

type SigningIn = JoinHandle<Result<AccountInfo, HostError>>;

/// Starts test-echo's `binary` sign-in, which runs `steps`. With `succeed` the module reports
/// success whatever its steps met; `cancel` is the flag of the window's attempt, which a caller
/// without a window does not have.
async fn binary(echo: &ModuleHandle, steps: &Value, succeed: bool, cancel: Option<Arc<AtomicBool>>) -> SigningIn {
    let args = json!({"how": "binary", "steps": steps, "succeed": succeed});
    echo.call("a", "sign-in-with", &args.to_string()).await.unwrap();
    let echo = echo.clone();
    tokio::spawn(async move {
        match cancel {
            Some(cancel) => echo.sign_in_with_cancel(cancel).await,
            None => echo.sign_in().await,
        }
    })
}

/// The sign-in's result; it is long over before this gives up.
async fn result_of(signing_in: SigningIn) -> Result<AccountInfo, HostError> {
    tokio::time::timeout(Duration::from_secs(30), signing_in).await.unwrap().unwrap()
}

/// What each step of the last `binary` sign-in met.
async fn trace(echo: &ModuleHandle) -> Value {
    let result: Value = serde_json::from_str(&echo.call("a", "sign-in-trace", "{}").await.unwrap()).unwrap();
    result.get("trace").cloned().unwrap_or_default()
}

/// Whether the sign-in failed as the platform error `why`.
/// Failed for `why`, whether the module gave up or claimed a success the host did not take.
fn failed_as(result: &Result<AccountInfo, HostError>, why: &str) -> bool {
    match result {
        Err(HostError::Module(ModuleError::Platform(text))) | Err(HostError::SignInDiscarded { why: text, .. }) => text == why,
        _ => false,
    }
}

/// A success the host did not take: the reason, and the account the module reported.
fn discarded_as(result: &Result<AccountInfo, HostError>, reason: &str, id: &str) -> bool {
    matches!(result, Err(HostError::SignInDiscarded { why, account }) if why == reason && account.id == id)
}

fn account(id: &str) -> AccountInfo {
    AccountInfo { id: id.into(), display_name: "Binary".into() }
}

/// The steps of a sign-in by QR code: a socket to the peer, a first message, the code, then polling
/// for the peer's answer.
fn qr_steps(peer: &Peer) -> Value {
    json!([{"op": "open", "url": peer.url()}, {"op": "send", "data": [1]}, {"op": "qr", "data": QR}, {"op": "receive"}])
}

const QR: &str = "otpauth://open-mess-test/binary";
const CANCELLED: &str = "sign-in cancelled";
const TIMED_OUT: &str = "sign-in timed out";
const NO_WINDOW: &str = "sign-in UI not available";
const NO_FIT: &str = "QR code does not fit";
const REDIRECT: &str = "https://login.example.com/done?account=paged";

fn blocked(why: &str) -> String {
    format!("blocked: {why}")
}

#[tokio::test]
async fn qr_sign_in_completes_on_a_binary_message() {
    let dir = tempfile::tempdir().unwrap();
    let mut peer = Peer::start().await;
    let (echo, mut prompts) = echo_in(dir.path(), Duration::from_secs(30)).await;
    let signing_in = binary(&echo, &qr_steps(&peer), false, None).await;
    let (code, reply, attempt) = prompts.recv().await.unwrap();
    assert_eq!(code, SignInRequest::Qr { module: "test-echo".into(), data: QR.into() });
    // A caller without a window has no attempt to name.
    assert!(attempt.is_none());
    assert_eq!(peer.heard().await, (0, Some(Message::binary(vec![1]))));
    // The module polls its socket while the user takes longer than the call limit.
    tokio::time::sleep(limits::for_tests().call_timeout + Duration::from_secs(1)).await;
    assert!(!signing_in.is_finished());
    // The answer arrives in the same call: no event could reach a module that is signing in.
    peer.say(0, Message::binary("account=scanned"));
    assert_eq!(result_of(signing_in).await.unwrap(), account("scanned"));
    assert_eq!(trace(&echo).await, json!(["ok", "ok", "ok", b"account=scanned"]));
    assert_eq!(echo.state(), ModuleState::Running);
    // The sign-in's socket ended with it, and nothing waits for the code's answer any more.
    assert_eq!(peer.heard().await, (0, None));
    assert!(reply.is_closed());
}

#[tokio::test]
async fn cancel_wins_over_a_late_message_and_a_claimed_success() {
    let dir = tempfile::tempdir().unwrap();
    let mut peer = Peer::start().await;
    let (echo, mut prompts) = echo_in(dir.path(), Duration::from_secs(30)).await;
    let signing_in = binary(&echo, &qr_steps(&peer), true, None).await;
    let (_, reply, _) = prompts.recv().await.unwrap();
    assert_eq!(peer.heard().await, (0, Some(Message::binary(vec![1]))));
    // The user cancels, and the peer's answer comes right behind.
    reply.send(SignInReply::Cancelled).unwrap();
    peer.say(0, Message::binary("account=late"));
    let result = result_of(signing_in).await;
    // The module is told, and its success is not taken.
    assert!(failed_as(&result, CANCELLED), "{result:?}");
    assert_eq!(trace(&echo).await, json!(["ok", "ok", "ok", blocked(CANCELLED)]));
    assert_eq!(echo.state(), ModuleState::Running);
    assert_eq!(peer.heard().await, (0, None));
}

#[tokio::test]
async fn a_dropped_code_cancels_a_binary_sign_in() {
    let dir = tempfile::tempdir().unwrap();
    let mut peer = Peer::start().await;
    let (echo, mut prompts) = echo_in(dir.path(), Duration::from_secs(30)).await;
    let signing_in = binary(&echo, &qr_steps(&peer), false, None).await;
    let (_, reply, _) = prompts.recv().await.unwrap();
    assert_eq!(peer.heard().await, (0, Some(Message::binary(vec![1]))));
    // The window went away.
    drop(reply);
    let result = result_of(signing_in).await;
    assert!(failed_as(&result, CANCELLED), "{result:?}");
    assert_eq!(trace(&echo).await, json!(["ok", "ok", "ok", blocked(CANCELLED)]));
    assert_eq!(echo.state(), ModuleState::Running);
}

#[tokio::test]
async fn code_budget_ends_a_binary_sign_in_for_good() {
    let dir = tempfile::tempdir().unwrap();
    let mut peer = Peer::start().await;
    let (echo, mut prompts) = echo_in(dir.path(), Duration::from_millis(500)).await;
    // After its time is up the module shows another code and goes on with the socket.
    let steps = json!([
        {"op": "open", "url": peer.url()},
        {"op": "qr", "data": QR},
        {"op": "receive"},
        {"op": "qr", "data": "otpauth://open-mess-test/replacement"},
        {"op": "page"},
        {"op": "send", "data": [2]},
        {"op": "receive", "tries": 1},
    ]);
    let signing_in = binary(&echo, &steps, true, None).await;
    // Nobody answers the code.
    let (_code, _unanswered, _) = prompts.recv().await.unwrap();
    let result = result_of(signing_in).await;
    assert!(failed_as(&result, TIMED_OUT), "{result:?}");
    assert_eq!(trace(&echo).await, json!(["ok", "ok", blocked(TIMED_OUT), "ok", "timed-out", blocked(TIMED_OUT), blocked(TIMED_OUT)]));
    assert_eq!(echo.state(), ModuleState::Running);
    // Neither replacement reached the window and nothing went out.
    assert!(prompts.try_recv().is_err());
    assert_eq!(peer.heard().await, (0, None));
}

#[tokio::test]
async fn a_code_that_cannot_be_shown_fails_a_binary_sign_in() {
    let peer = Peer::start().await;
    let open = json!({"op": "open", "url": peer.url()});
    let qr = json!({"op": "qr", "data": QR});
    // No window takes the code, or its queue is full: codes nobody has taken fill it.
    for full in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (echo, prompts) = echo_in(dir.path(), Duration::from_secs(30)).await;
        let mut steps = vec![open.clone()];
        let window = if full {
            steps.extend(vec![qr.clone(); PROMPT_QUEUE]);
            Some(prompts)
        } else {
            drop(prompts);
            None
        };
        steps.extend([qr.clone(), json!({"op": "receive", "tries": 1})]);
        let result = result_of(binary(&echo, &json!(steps), true, None).await).await;
        assert!(failed_as(&result, NO_WINDOW), "{full}: {result:?}");
        assert_eq!(trace(&echo).await.as_array().unwrap().last(), Some(&json!(blocked(NO_WINDOW))), "{full}");
        assert_eq!(echo.state(), ModuleState::Running);
        drop(window);
    }
}

#[tokio::test]
async fn a_qr_code_that_does_not_fit_fails_a_binary_sign_in() {
    let dir = tempfile::tempdir().unwrap();
    let peer = Peer::start().await;
    let (echo, _prompts) = echo_in(dir.path(), Duration::from_secs(30)).await;
    let open = json!({"op": "open", "url": peer.url()});
    let once = json!({"op": "receive", "tries": 1});
    // 4096 letters are more than a QR code holds; over 8192 bytes no prompt is taken at all.
    for size in [4096, 8193] {
        let steps = json!([open, {"op": "qr", "size": size}, once]);
        let result = result_of(binary(&echo, &steps, true, None).await).await;
        assert!(failed_as(&result, NO_FIT), "{size}: {result:?}");
        assert_eq!(trace(&echo).await, json!(["ok", "ok", blocked(NO_FIT)]), "{size}");
    }
    // The same when the socket comes only after the code.
    let result = result_of(binary(&echo, &json!([{"op": "qr", "size": 4096}, open]), true, None).await).await;
    assert!(failed_as(&result, NO_FIT), "{result:?}");
    assert_eq!(trace(&echo).await, json!(["ok", blocked(NO_FIT)]));
    // Only that sign-in failed: the next one starts clean.
    assert_eq!(result_of(binary(&echo, &json!([open]), false, None).await).await.unwrap(), account("binary"));
    assert_eq!(echo.state(), ModuleState::Running);
}

#[tokio::test]
async fn a_cancelled_page_fails_binary_io_but_not_a_plain_sign_in() {
    let dir = tempfile::tempdir().unwrap();
    let mut peer = Peer::start().await;
    let (echo, mut prompts) = echo_in(dir.path(), Duration::from_secs(30)).await;
    // From a code to a page the user cancels, and only then to a socket.
    let steps = json!([{"op": "qr", "data": QR}, {"op": "page"}, {"op": "open", "url": peer.url()}]);
    let signing_in = binary(&echo, &steps, true, None).await;
    let (_code, _unanswered, _) = prompts.recv().await.unwrap();
    let (_, page, _) = prompts.recv().await.unwrap();
    page.send(SignInReply::Cancelled).unwrap();
    let result = result_of(signing_in).await;
    assert!(failed_as(&result, CANCELLED), "{result:?}");
    assert_eq!(trace(&echo).await, json!(["ok", "cancelled", blocked(CANCELLED)]));
    // Nothing reached the peer.
    assert!(peer.quiet());
    // A sign-in that uses no binary socket decides for itself what a cancelled page means, as before.
    let signing_in = binary(&echo, &json!([{"op": "qr", "data": QR}, {"op": "page"}]), true, None).await;
    let (_code, _unanswered, _) = prompts.recv().await.unwrap();
    let (_, page, _) = prompts.recv().await.unwrap();
    page.send(SignInReply::Cancelled).unwrap();
    assert_eq!(result_of(signing_in).await.unwrap(), account("binary"));
    assert_eq!(trace(&echo).await, json!(["ok", "cancelled"]));
}

#[tokio::test]
async fn a_page_nobody_answers_fails_later_binary_io() {
    let dir = tempfile::tempdir().unwrap();
    let mut peer = Peer::start().await;
    let (echo, mut prompts) = echo_in(dir.path(), Duration::from_millis(300)).await;
    let signing_in = binary(&echo, &json!([{"op": "page"}, {"op": "open", "url": peer.url()}]), true, None).await;
    let (_page, _unanswered, _) = prompts.recv().await.unwrap();
    let result = result_of(signing_in).await;
    assert!(failed_as(&result, TIMED_OUT), "{result:?}");
    assert_eq!(trace(&echo).await, json!(["timed-out", blocked(TIMED_OUT)]));
    assert_eq!(echo.state(), ModuleState::Running);
    assert!(peer.quiet());
}

#[tokio::test]
async fn a_page_that_outlasts_the_code_budget_leaves_no_time_for_binary_io() {
    let dir = tempfile::tempdir().unwrap();
    let mut peer = Peer::start().await;
    let (echo, mut prompts) = echo_in(dir.path(), Duration::from_secs(2)).await;
    // The code is on screen for 1.2 s of its 2 s; the page then takes 1.2 s of its own 2 s.
    let steps = json!([{"op": "qr", "data": QR}, {"op": "sleep", "ms": 1200}, {"op": "page"}, {"op": "open", "url": peer.url()}]);
    let signing_in = binary(&echo, &steps, true, None).await;
    let (_code, _unanswered, _) = prompts.recv().await.unwrap();
    let (_, page, _) = prompts.recv().await.unwrap();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    page.send(SignInReply::Done(Some(REDIRECT.into()))).unwrap();
    // The page was answered in time, yet the code's time is up though no code is on screen.
    let result = result_of(signing_in).await;
    assert!(failed_as(&result, TIMED_OUT), "{result:?}");
    assert_eq!(trace(&echo).await, json!(["ok", "ok", "ok", blocked(TIMED_OUT)]));
    assert_eq!(echo.state(), ModuleState::Running);
    assert!(peer.quiet());
}

#[tokio::test]
async fn a_binary_message_and_then_a_page_sign_in() {
    let dir = tempfile::tempdir().unwrap();
    let mut peer = Peer::start().await;
    let (echo, mut prompts) = echo_in(dir.path(), Duration::from_secs(30)).await;
    let mut steps = qr_steps(&peer);
    steps.as_array_mut().unwrap().extend([json!({"op": "page"}), json!({"op": "send", "data": [2]})]);
    let signing_in = binary(&echo, &steps, false, None).await;
    let (_code, _unanswered, _) = prompts.recv().await.unwrap();
    assert_eq!(peer.heard().await, (0, Some(Message::binary(vec![1]))));
    peer.say(0, Message::binary(vec![9]));
    let (_, page, _) = prompts.recv().await.unwrap();
    page.send(SignInReply::Done(Some(REDIRECT.into()))).unwrap();
    // Prompts that went well leave the socket usable.
    assert_eq!(result_of(signing_in).await.unwrap(), account("paged"));
    assert_eq!(trace(&echo).await, json!(["ok", "ok", "ok", [9], "ok", "ok"]));
    assert_eq!(peer.heard().await, (0, Some(Message::binary(vec![2]))));
}

#[tokio::test]
async fn a_sign_in_leaves_earlier_sockets_alone() {
    let dir = tempfile::tempdir().unwrap();
    let mut peer = Peer::start().await;
    let (echo, mut prompts) = echo_in(dir.path(), Duration::from_secs(30)).await;
    // The peer's connection 0: a socket from before the sign-in.
    let (opened, earlier) = steps(&echo, json!([{"op": "open", "url": peer.url()}])).await;
    assert_eq!(opened, json!(["ok"]));
    // The sign-in may not use it, and closing it, before or after being refused, does nothing.
    let close = json!({"op": "close", "conn": earlier});
    let mut signing =
        vec![close.clone(), json!({"op": "send", "conn": earlier, "data": [9]}), json!({"op": "receive", "conn": earlier, "tries": 1}), close];
    signing.extend(qr_steps(&peer).as_array().unwrap().iter().cloned());
    let signing = json!(signing);
    let outside = blocked("WebSocket outside this sign-in");

    // A sign-in that fails: its own socket (connection 1) ends with it.
    let signing_in = binary(&echo, &signing, true, None).await;
    let (_, reply, _) = prompts.recv().await.unwrap();
    assert_eq!(peer.heard().await, (1, Some(Message::binary(vec![1]))));
    reply.send(SignInReply::Cancelled).unwrap();
    let result = result_of(signing_in).await;
    assert!(failed_as(&result, CANCELLED), "{result:?}");
    assert_eq!(peer.heard().await, (1, None));

    // Let the guest handle the two expected refusals and return the account from connection 2.
    let signing_in = binary(&echo, &signing, true, None).await;
    let (_code, _unanswered, _) = prompts.recv().await.unwrap();
    assert_eq!(peer.heard().await, (2, Some(Message::binary(vec![1]))));
    peer.say(0, Message::binary(vec![5]));
    peer.say(2, Message::binary("account=again"));
    assert_eq!(result_of(signing_in).await.unwrap(), account("again"));
    assert_eq!(trace(&echo).await, json!(["ok", outside, outside, "ok", "ok", "ok", "ok", b"account=again"]));
    assert_eq!(peer.heard().await, (2, None));

    // The earlier socket is as it was: its message still waits, and the first bytes the peer gets
    // on it are the ones sent now.
    let poll = json!({"op": "receive", "conn": earlier, "tries": 50});
    assert_eq!(steps(&echo, json!([poll, {"op": "send", "conn": earlier, "data": [6]}])).await.0, json!([[5], "ok"]));
    assert_eq!(peer.heard().await, (0, Some(Message::binary(vec![6]))));
    assert_eq!(echo.state(), ModuleState::Running);
}

#[tokio::test]
async fn repeated_sign_ins_leave_no_socket_behind() {
    let dir = tempfile::tempdir().unwrap();
    let mut peer = Peer::start().await;
    let (echo, _prompts) = echo_in(dir.path(), Duration::from_secs(30)).await;
    let open = json!({"op": "open", "url": peer.url()});
    // More sign-ins than there are sockets, none of which closes its own; every other one fails.
    for attempt in 0..limits::MAX_SOCKETS + 2 {
        let fails = attempt % 2 == 1;
        let steps = if fails { json!([open, {"op": "fail"}]) } else { json!([open]) };
        let result = result_of(binary(&echo, &steps, false, None).await).await;
        assert_eq!(result.is_err(), fails, "{attempt}: {result:?}");
        assert_eq!(trace(&echo).await[0], "ok", "{attempt}");
        assert_eq!(peer.heard().await, (attempt, None));
    }
    // Every place is free.
    let all = vec![open.clone(); limits::MAX_SOCKETS];
    assert_eq!(steps(&echo, json!(all)).await.0, json!(vec!["ok"; limits::MAX_SOCKETS]));
    assert_eq!(steps(&echo, json!([open])).await.0, json!([format!("blocked: at most {} open WebSockets", limits::MAX_SOCKETS)]));
}

#[tokio::test]
async fn the_attempts_flag_stops_a_binary_sign_in() {
    let dir = tempfile::tempdir().unwrap();
    let mut peer = Peer::start().await;
    let (echo, _prompts) = echo_in(dir.path(), Duration::from_secs(30)).await;
    let open = json!({"op": "open", "url": peer.url()});
    // The window closed before the module asked for anything: nothing is tried.
    let cancel = Arc::new(AtomicBool::new(true));
    let result = result_of(binary(&echo, &json!([open]), true, Some(cancel)).await).await;
    assert!(failed_as(&result, CANCELLED), "{result:?}");
    assert_eq!(trace(&echo).await, json!([blocked(CANCELLED)]));
    assert!(peer.quiet());

    // A new attempt has a new flag; it is cancelled while the module polls, with no code on screen.
    let cancel = Arc::new(AtomicBool::new(false));
    let polling = json!([open, {"op": "send", "data": [1]}, {"op": "receive"}]);
    let signing_in = binary(&echo, &polling, true, Some(Arc::clone(&cancel))).await;
    assert_eq!(peer.heard().await, (0, Some(Message::binary(vec![1]))));
    cancel.store(true, Ordering::SeqCst);
    let result = result_of(signing_in).await;
    assert!(failed_as(&result, CANCELLED), "{result:?}");
    assert_eq!(trace(&echo).await, json!(["ok", "ok", blocked(CANCELLED)]));
    assert_eq!(peer.heard().await, (0, None));

    // Neither cancel carries over to the next attempt.
    let signing_in = binary(&echo, &polling, false, Some(Arc::default())).await;
    assert_eq!(peer.heard().await, (1, Some(Message::binary(vec![1]))));
    peer.say(1, Message::binary("account=fresh"));
    assert_eq!(result_of(signing_in).await.unwrap(), account("fresh"));
    assert_eq!(echo.state(), ModuleState::Running);
}

#[tokio::test]
async fn prompts_name_their_attempt_and_its_cancel_outlives_the_code() {
    let dir = tempfile::tempdir().unwrap();
    let peer = Peer::start().await;
    let (echo, mut prompts) = echo_in(dir.path(), Duration::from_secs(30)).await;
    let steps = json!([{"op": "open", "url": peer.url()}, {"op": "qr", "data": QR}, {"op": "page"}, {"op": "receive", "tries": 1}]);
    let cancel = Arc::new(AtomicBool::new(false));
    let signing_in = binary(&echo, &steps, true, Some(Arc::clone(&cancel))).await;
    // The code and the page both carry the attempt's own flag.
    let (_code, _unanswered, of_code) = prompts.recv().await.unwrap();
    let (_, page, of_page) = prompts.recv().await.unwrap();
    assert!(of_code.is_some_and(|flag| Arc::ptr_eq(&flag, &cancel)));
    assert!(of_page.is_some_and(|flag| Arc::ptr_eq(&flag, &cancel)));
    // The user cancels once the page has replaced the code; the page's own answer is a success.
    cancel.store(true, Ordering::SeqCst);
    page.send(SignInReply::Done(Some(REDIRECT.into()))).unwrap();
    let result = result_of(signing_in).await;
    assert!(failed_as(&result, CANCELLED), "{result:?}");
    assert_eq!(trace(&echo).await.as_array().unwrap().last(), Some(&json!(blocked(CANCELLED))));

    // A caller without a window: its prompts name no attempt, and the old flag means nothing.
    let signing_in = binary(&echo, &json!([{"op": "qr", "data": QR}, {"op": "page"}]), false, None).await;
    let (_code, _unanswered, of_code) = prompts.recv().await.unwrap();
    let (_, page, of_page) = prompts.recv().await.unwrap();
    assert!(of_code.is_none() && of_page.is_none());
    page.send(SignInReply::Done(Some(REDIRECT.into()))).unwrap();
    assert_eq!(result_of(signing_in).await.unwrap(), account("paged"));
}

#[tokio::test]
async fn a_cancelled_attempt_cannot_end_in_success() {
    let dir = tempfile::tempdir().unwrap();
    let (echo, _prompts) = echo_in(dir.path(), Duration::from_secs(30)).await;
    // The module tries a socket it may not open and reports success all the same.
    echo.call("a", "sign-in-with", r#"{"how": "binary-before"}"#).await.unwrap();
    assert_eq!(echo.sign_in().await.unwrap(), account("binary"));
    // Cancelled, that success is not taken, though the host never got as far as any I/O.
    let result = echo.sign_in_with_cancel(Arc::new(AtomicBool::new(true))).await;
    assert!(discarded_as(&result, CANCELLED, "binary"), "{result:?}");
    assert_eq!(result.unwrap_err().to_string(), format!("platform error: {CANCELLED}"));
    assert_eq!(echo.sign_in_with_cancel(Arc::default()).await.unwrap(), account("binary"));
    assert_eq!(echo.state(), ModuleState::Running);
}
