//! Sign-in imports (spec 8.3, 9.1). A module's sign-in prompts (a device code, a QR code, a sign-in
//! page, the choice of a Windows account) go to the daemon as [`SignInRequest`]s, which it shows in
//! the configuration window; the answer comes back on a oneshot. An import that waits for the user
//! runs with the call deadline paused, so the user's time never counts against the call limit; it
//! has [`SIGN_IN_BUDGET`] instead, and the user can cancel (spec 8.3, R4). Codes, URLs, account
//! names and tokens are never logged.
//!
//! `wam-token` gets tokens from Windows (wam.rs) for the identity the module's approved manifest
//! declares, never another client id or scope. In the module's `sign-in` the user picks the
//! Windows account in the window (or in the WAM dialog); once the sign-in succeeds, the account's
//! WAM id is kept as the module account's secret [`WAM_ACCOUNT`], and every later call for that
//! account gets its tokens silently with it.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use keyring_core::api::CredentialStore;
use tokio::sync::{mpsc, oneshot};

use crate::actor::Deadline;
use crate::bindings::open_mess::module::sign_in::{Host, SignInError};
use crate::bindings::open_mess::module::types;
use crate::error::HostError;
use crate::hosts::{self, HostList};
use crate::limits;
use crate::net::{HttpError, blocked};
use crate::runtime::{HostState, WamIdentity};
use crate::storage::Storage;
use crate::wam::{self, TokenRequest, WamAccount};

/// Test support: answers `wam-token` in place of Windows. It gets the scopes, whether the call is
/// interactive and the claims asked for, and returns a token or the reason it refuses
/// (`sign-in-error::refused`).
#[cfg(any(test, feature = "test-support"))]
pub type FakeWam = std::sync::Arc<dyn Fn(&[String], bool, Option<&str>) -> Result<String, String> + Send + Sync>;

/// The longest an import waits for the user's answer.
pub const SIGN_IN_BUDGET: Duration = Duration::from_secs(10 * 60);
/// The longest code, URL or QR text a module may show; a longer one is refused.
const MAX_PROMPT_TEXT: usize = 8 * 1024;
/// The answer when the daemon takes no prompts (no window, or the module is loading).
pub(crate) const UNAVAILABLE: &str = "sign-in UI not available";
/// The module secret that keeps the WAM id of a module account's Windows account.
pub const WAM_ACCOUNT: &str = "wam-account";
/// Why `wam-token` refuses the WAM dialog outside a sign-in from the window.
const DIALOG_ONLY_IN_SIGN_IN: &str = "the Windows sign-in dialog opens only when the user signs in from the configuration window";

/// What a module asks the user during sign-in, for the configuration window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SignInRequest {
    /// A device code to enter at `url`; nothing waits for an answer.
    DeviceCode { module: String, code: String, url: String },
    /// A QR code to scan; nothing waits for an answer.
    Qr { module: String, data: String },
    /// A sign-in page for the sign-in window; the answer is the URL of the first navigation that
    /// starts with `redirect_prefix`.
    OpenPage { module: String, url: String, redirect_prefix: String },
    /// The Windows account to sign in with: `Done(Some(id))` picks one of `accounts`,
    /// `Done(None)` asks for the WAM dialog instead (another account).
    WamPick { module: String, accounts: Vec<WamAccount> },
    /// The window that owns the WAM dialog, answered with [`SignInReply::Window`] by the daemon
    /// itself, not the user.
    WamWindow { module: String },
}

impl SignInRequest {
    /// The module that asks.
    pub fn module(&self) -> &str {
        match self {
            SignInRequest::DeviceCode { module, .. }
            | SignInRequest::Qr { module, .. }
            | SignInRequest::OpenPage { module, .. }
            | SignInRequest::WamPick { module, .. }
            | SignInRequest::WamWindow { module } => module,
        }
    }
}

/// The window's answer to a [`SignInRequest`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SignInReply {
    /// Done; for a sign-in page, the URL it redirected to; for a WAM pick, the account's id.
    Done(Option<String>),
    Cancelled,
    Refused(String),
    /// The configuration window's handle (`HWND`), for [`SignInRequest::WamWindow`].
    Window(isize),
}

/// A request, where its answer goes and the identity of the originating window attempt.
pub type Prompt = (SignInRequest, oneshot::Sender<SignInReply>, Option<Arc<AtomicBool>>);

/// Where a module's sign-in prompts go: the daemon's side of the configuration window.
#[derive(Clone)]
pub struct SignInPrompts {
    sender: mpsc::Sender<Prompt>,
    budget: Duration,
    cancel: Option<Arc<AtomicBool>>,
}

impl SignInPrompts {
    pub fn new(sender: mpsc::Sender<Prompt>) -> SignInPrompts {
        SignInPrompts { sender, budget: SIGN_IN_BUDGET, cancel: None }
    }

    /// Prompts with a shorter budget, for tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_budget(sender: mpsc::Sender<Prompt>, budget: Duration) -> SignInPrompts {
        SignInPrompts { sender, budget, cancel: None }
    }

    /// Shows a prompt the user only acts on (a code): the answer comes only when they cancel it.
    fn show(&self, request: SignInRequest) -> Option<oneshot::Receiver<SignInReply>> {
        let (reply, answer) = oneshot::channel();
        match self.sender.try_send((request, reply, self.cancel.clone())) {
            Ok(()) => Some(answer),
            Err(_) => {
                tracing::debug!("sign-in prompt not shown: {UNAVAILABLE}");
                None
            }
        }
    }

    /// Asks the user and waits for the answer, at most the budget.
    async fn ask(&self, request: SignInRequest) -> Result<SignInReply, SignInError> {
        let (reply, answer) = oneshot::channel();
        self.sender.send((request, reply, self.cancel.clone())).await.map_err(|_| SignInError::Refused(UNAVAILABLE.to_string()))?;
        match tokio::time::timeout(self.budget, answer).await {
            Err(_) => Err(SignInError::TimedOut),
            // The daemon dropped the request: it stopped, or the window went away.
            Ok(Err(_)) => Err(SignInError::Cancelled),
            Ok(Ok(reply)) => Ok(reply),
        }
    }
}

/// Device or QR codes shown in a `sign-in` call, which the module polls for (with `http.fetch`)
/// while the user uses them elsewhere: the call's clock stops meanwhile, up to one budget for all
/// of them. Kept for the rest of the call.
struct CodeShown {
    /// The answer to the code on screen, answered (or dropped) once the user cancels or the
    /// sign-in ends; None while the clock runs.
    answer: Option<oneshot::Receiver<SignInReply>>,
    /// When the budget runs out.
    until: Instant,
    /// Why the code wait ended (cancelled, timed out), for every later fetch of the call.
    ended: Option<&'static str>,
}

/// After a code's budget, a module that still polls (fetch is refused by then) has this long
/// before the call is stopped.
const CODE_GRACE: Duration = Duration::from_secs(60);

const CANCELLED: &str = "sign-in cancelled";
const TIMED_OUT: &str = "sign-in timed out";
const QR_TOO_LARGE: &str = "QR code does not fit";

impl CodeShown {
    fn cancelled(&mut self) -> bool {
        self.answer.as_mut().is_some_and(|answer| !matches!(answer.try_recv(), Err(oneshot::error::TryRecvError::Empty)))
    }
}

/// One export may change prompt kinds, or first select binary I/O after a prompt failed.
/// Remember failures from the start, but only enforce them on binary flows.
#[derive(Default)]
pub(crate) struct Attempt {
    pub(crate) cancel: Option<Arc<AtomicBool>>,
    code: Option<CodeShown>,
    binary: bool,
    failure: Option<&'static str>,
}

impl Attempt {
    fn code_done(&mut self, deadline: &Deadline) {
        if let Some(shown) = &mut self.code
            && shown.answer.take().is_some()
        {
            deadline.resume();
        }
    }

    fn code_abandoned(&mut self, deadline: &Deadline) -> Option<&'static str> {
        let shown = self.code.as_mut()?;
        if shown.ended.is_some() {
            return shown.ended;
        }
        let why = if shown.cancelled() {
            CANCELLED
        } else if shown.answer.is_some() && Instant::now() >= shown.until {
            TIMED_OUT
        } else {
            return None;
        };
        shown.ended = Some(why);
        self.code_done(deadline);
        self.failure.get_or_insert(why);
        Some(why)
    }

    fn check(&mut self, deadline: &Deadline) -> Option<&'static str> {
        if self.failure.is_none() {
            if self.cancel.as_ref().is_some_and(|flag| flag.load(Ordering::SeqCst)) || self.code.as_mut().is_some_and(CodeShown::cancelled) {
                self.failure = Some(CANCELLED);
            } else if self.code.as_ref().is_some_and(|shown| Instant::now() >= shown.until) {
                // A page or WAM may have replaced the QR and taken its receiver.
                self.failure = Some(TIMED_OUT);
            }
        }
        if self.binary && self.failure.is_some() {
            self.code_done(deadline);
        }
        self.failure
    }

    /// Once the binary attempt has failed, no further interaction can make it succeed.
    fn before_prompt(&mut self, deadline: &Deadline) -> Result<(), SignInError> {
        let failure = self.check(deadline);
        if !self.binary {
            return Ok(());
        }
        match failure {
            Some(CANCELLED) => Err(SignInError::Cancelled),
            Some(TIMED_OUT) => Err(SignInError::TimedOut),
            Some(why) => Err(SignInError::Refused(why.into())),
            None => Ok(()),
        }
    }

    fn prompt_error(&mut self, deadline: &Deadline, error: &SignInError) {
        if matches!(error, SignInError::Cancelled) {
            self.failure.get_or_insert(CANCELLED);
        }
        self.check(deadline);
        self.failure.get_or_insert(if matches!(error, SignInError::TimedOut) { TIMED_OUT } else { UNAVAILABLE });
    }

    /// Keep a single operation in flight while checking for cancellation. A paused
    /// deadline still bounds the whole operation, including DNS and the handshake.
    pub(crate) async fn binary_io<T>(
        &mut self,
        deadline: &Deadline,
        limit: Duration,
        operation: impl Future<Output = Result<T, HttpError>>,
    ) -> Result<T, HttpError> {
        self.binary = true;
        if let Some(why) = self.check(deadline) {
            return Err(blocked(why));
        }
        let budget = deadline.remaining().unwrap_or_default().saturating_sub(limits::FETCH_MARGIN).min(limit);
        if budget.is_zero() {
            return Err(HttpError::Timeout);
        }
        let operation = tokio::time::timeout(budget, operation);
        tokio::pin!(operation);
        loop {
            let result = tokio::time::timeout(Duration::from_millis(100), &mut operation).await;
            if let Some(why) = self.check(deadline) {
                return Err(blocked(why));
            }
            if let Ok(result) = result {
                return result.unwrap_or(Err(HttpError::Timeout));
            }
        }
    }
}

/// Runs a sign-in step that waits for the user, with the call deadline paused meanwhile.
pub(crate) async fn wait_for_user<T>(deadline: &Deadline, step: impl Future<Output = T>) -> T {
    let _paused = deadline.pause();
    step.await
}

fn too_long(texts: &[&str]) -> bool {
    texts.iter().any(|text| text.len() > MAX_PROMPT_TEXT)
}

/// Whose call runs, which decides the Windows account of `wam-token`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum Caller {
    /// An event (a timer, a socket frame) or the manifest: no account named.
    #[default]
    Event,
    /// The module's `sign-in` export.
    SignIn,
    /// A call for one of the module's accounts.
    Account(String),
}

/// What the WAM dialog gives: a token and the account the user chose.
type DialogResult = Result<(String, WamAccount), SignInError>;

/// The Windows token calls of wam.rs; tests replace them.
#[derive(Clone, Copy)]
pub(crate) struct WamCalls {
    pub(crate) accounts: fn(&str) -> Result<Vec<WamAccount>, SignInError>,
    pub(crate) silent: fn(&TokenRequest, &str) -> Result<String, SignInError>,
    pub(crate) interactive: fn(isize, &TokenRequest, Duration) -> DialogResult,
}

const WINDOWS: WamCalls = WamCalls { accounts: wam::accounts, silent: wam::token_silent, interactive: wam::token_interactive };

/// Runs a blocking WAM call off the async threads.
async fn blocking<T: Send + 'static>(call: impl FnOnce() -> Result<T, SignInError> + Send + 'static) -> Result<T, SignInError> {
    tokio::task::spawn_blocking(call).await.unwrap_or_else(|e| Err(SignInError::Refused(format!("Windows account call failed: {e}"))))
}

/// The manifest's WAM identity, if it covers every scope asked for: a module gets tokens only for
/// the client id and scopes the user approved (spec 8.3, R3).
fn allowed<'a>(identity: Option<&'a WamIdentity>, hosts: &HostList, scopes: &[String]) -> Result<&'a WamIdentity, SignInError> {
    let identity = identity.ok_or_else(|| SignInError::Refused("the module's manifest declares no Windows account identity".to_string()))?;
    if scopes.is_empty() {
        return Err(SignInError::Refused("no scope asked for".to_string()));
    }
    match scopes.iter().find(|scope| !identity.scopes.iter().any(|approved| covers(approved, scope, hosts))) {
        Some(scope) => Err(SignInError::Refused(format!("scope {scope:?} is not in the module's manifest"))),
        None => Ok(identity),
    }
}

/// The base of a scope pattern `https://*.<base>/.default`, else None.
fn pattern_base(scope: &str) -> Option<&str> {
    scope.strip_prefix("https://*.")?.strip_suffix("/.default")
}

/// Whether an approved scope covers one asked for. A scope without `*` is compared as it is (its
/// audience may be outside the host list, like `https://api.spaces.skype.com`); a pattern
/// `https://*.<base>/.default` covers `https://<label>.<base>/.default` with one lowercase DNS
/// label, no port, user, query or fragment, on a host the module's host list allows (spec
/// 2026-10-28-meetings-transcripts, 5.2).
fn covers(approved: &str, asked: &str, hosts: &HostList) -> bool {
    let Some(base) = pattern_base(approved) else { return approved == asked };
    let Some(host) = asked.strip_prefix("https://").and_then(|rest| rest.strip_suffix("/.default")) else { return false };
    let Some(label) = host.strip_suffix(base).and_then(|label| label.strip_suffix('.')) else { return false };
    (1..=63).contains(&label.len()) && label.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') && hosts.allows(host)
}

/// Checks the manifest's scopes at load: a `*` only as `https://*.<base>/.default`, with `<base>`
/// lowercase and below a registrable domain, like a host pattern.
pub(crate) fn check_scopes(identity: Option<&WamIdentity>) -> Result<(), HostError> {
    for scope in identity.map(|identity| identity.scopes.as_slice()).unwrap_or_default().iter().filter(|scope| scope.contains('*')) {
        let refuse = || HostError::Load(format!("WAM scope pattern {scope:?} must be https://*.<domain>/.default"));
        let base = pattern_base(scope).ok_or_else(refuse)?;
        if hosts::pattern_base(scope, base)? != base {
            return Err(refuse());
        }
    }
    Ok(())
}

/// What `wam-token` works with, besides the call's own state.
pub(crate) struct Wam<'a> {
    pub(crate) module: &'a str,
    pub(crate) identity: Option<&'a WamIdentity>,
    /// The module's host list, which a scope pattern's audience must be on.
    pub(crate) hosts: &'a HostList,
    pub(crate) prompts: &'a SignInPrompts,
    pub(crate) deadline: &'a Deadline,
    pub(crate) store: &'a CredentialStore,
    pub(crate) calls: WamCalls,
}

impl Wam<'_> {
    /// A token for `scopes` (and `claims`, a CAE challenge). In a sign-in the user picks the
    /// account (once; `pick` keeps it for the rest of the call), or the WAM dialog runs when
    /// `interactive`; any other call uses the account's stored one, silently. `named` is the module
    /// account the token is for: a call may name only its own, an event any account of the module
    /// (spec 2026-10-29-live-captions, 5.2). `windows_accounts` are the module accounts with a
    /// stored Windows account, which an event that names none uses.
    #[allow(clippy::too_many_arguments)]
    async fn token(
        &self,
        windows_accounts: &[String],
        caller: &Caller,
        named: Option<&str>,
        pick: &mut Option<WamAccount>,
        scopes: &[String],
        interactive: bool,
        claims: Option<&str>,
        attempt: &mut Attempt,
    ) -> Result<String, SignInError> {
        let client_id = allowed(self.identity, self.hosts, scopes)?.client_id.clone();
        let asked = TokenRequest { client_id, scopes: scopes.to_vec(), claims: claims.map(str::to_owned) };
        let account = match (caller, named) {
            (Caller::SignIn, Some(_)) => return Err(SignInError::Refused("a sign-in names no account".to_string())),
            (Caller::Account(own), Some(account)) if account != own.as_str() => {
                return Err(SignInError::Refused("a call may ask for its own account's token only".to_string()));
            }
            (Caller::SignIn, None) => match pick {
                Some(account) if !interactive => account.id.clone(),
                _ => {
                    // Listing accounts is silent. Only a failure of the ensuing prompt ends
                    // the user's attempt. The silent token request below can also fail independently.
                    let accounts = if interactive {
                        None
                    } else {
                        let (list, id) = (self.calls.accounts, asked.client_id.clone());
                        Some(blocking(move || list(&id)).await?)
                    };
                    let (account, token) =
                        self.choose(&asked, accounts, attempt).await.inspect_err(|error| attempt.prompt_error(self.deadline, error))?;
                    let id = account.id.clone();
                    *pick = Some(account);
                    if let Some(token) = token {
                        return Ok(token);
                    }
                    id
                }
            },
            _ if interactive => return Err(SignInError::Refused(DIALOG_ONLY_IN_SIGN_IN.to_string())),
            (Caller::Account(account), _) => self.stored(account)?,
            (Caller::Event, Some(account)) => self.stored(account)?,
            // An event that names no account: the module's only Windows account.
            (Caller::Event, None) => match windows_accounts {
                [account] => self.stored(account)?,
                [] => return Err(SignInError::Refused("no account of this module signed in with Windows".to_string())),
                _ => return Err(SignInError::Refused("several Windows accounts: ask for a token in a call for one of them".to_string())),
            },
        };
        let silent = self.calls.silent;
        blocking(move || silent(&asked, &account)).await
    }

    /// The WAM id stored for a module account.
    fn stored(&self, account: &str) -> Result<String, SignInError> {
        crate::secrets::get(self.store, self.module, account, WAM_ACCOUNT)
            .ok_or_else(|| SignInError::Refused("this account has no Windows account; sign in again".to_string()))
    }

    /// The Windows account of a sign-in: one the user picks in the window from those Windows knows
    /// for the client id, or through the WAM dialog, which gives a token too.
    async fn choose(
        &self,
        asked: &TokenRequest,
        accounts: Option<Vec<WamAccount>>,
        attempt: &mut Attempt,
    ) -> Result<(WamAccount, Option<String>), SignInError> {
        let module = self.module.to_string();
        if let Some(accounts) = accounts {
            attempt.before_prompt(self.deadline)?;
            let request = SignInRequest::WamPick { module: module.clone(), accounts: accounts.clone() };
            match wait_for_user(self.deadline, self.prompts.ask(request)).await? {
                SignInReply::Done(Some(id)) => {
                    let picked = accounts.into_iter().find(|account| account.id == id);
                    return picked.map(|account| (account, None)).ok_or_else(|| SignInError::Refused("no such Windows account".to_string()));
                }
                // Another account: the WAM dialog.
                SignInReply::Done(None) => {}
                SignInReply::Refused(why) => return Err(SignInError::Refused(why)),
                SignInReply::Cancelled | SignInReply::Window(_) => return Err(SignInError::Cancelled),
            }
        }
        attempt.before_prompt(self.deadline)?;
        let window = match self.prompts.ask(SignInRequest::WamWindow { module }).await? {
            SignInReply::Window(window) => window,
            SignInReply::Refused(why) => return Err(SignInError::Refused(why)),
            _ => return Err(SignInError::Cancelled),
        };
        attempt.before_prompt(self.deadline)?;
        let (dialog, asked) = (self.calls.interactive, asked.clone());
        // The dialog has the sign-in budget too: WAM cancels one left open past it, and the wait
        // here ends then too, whatever WAM does.
        let budget = self.prompts.budget;
        let waiting = tokio::time::timeout(budget, blocking(move || dialog(window, &asked, budget)));
        let (token, account) = wait_for_user(self.deadline, waiting).await.map_err(|_| SignInError::TimedOut)??;
        Ok((account, Some(token)))
    }
}

/// Keeps the Windows account the user picked in a sign-in as the secret of the module account the
/// sign-in returned.
fn remember(store: &CredentialStore, storage: &mut Storage, module: &str, account: &str, picked: &WamAccount) -> Result<(), String> {
    crate::secrets::set(store, storage, module, account, WAM_ACCOUNT, &picked.id)
}

impl HostState {
    /// The module's prompts; none while the manifest is read at load (the module has no name).
    fn prompts(&self) -> Result<SignInPrompts, SignInError> {
        if self.env.name.is_empty() {
            return Err(SignInError::Refused(UNAVAILABLE.to_string()));
        }
        Ok(SignInPrompts { cancel: self.attempt.cancel.clone(), ..self.env.sign_in.clone() })
    }

    /// Shows a device or QR code. In a sign-in the clock stops until the user cancels it, the
    /// budget runs out or the module moves on (spec 8.3, R4).
    fn show_code(&mut self, request: SignInRequest) {
        if self.attempt.check(&self.deadline).is_some() && self.attempt.binary {
            return;
        }
        // The budget is the code wait's, not each code's: a module that shows code after code gets
        // no more time, and none at all once the user cancelled.
        let now = Instant::now();
        let ended = self.code_abandoned();
        self.attempt.code_done(&self.deadline);
        let Ok(prompts) = self.prompts() else {
            self.attempt.failure.get_or_insert(UNAVAILABLE);
            return;
        };
        let until = match &self.attempt.code {
            _ if ended.is_some() => now,
            Some(shown) => shown.until,
            None => now + prompts.budget,
        };
        let answer = prompts.show(request);
        if answer.is_none() {
            self.attempt.failure.get_or_insert(UNAVAILABLE);
        }
        let answer = answer.filter(|_| self.caller == Caller::SignIn && until > now);
        if answer.is_some() {
            self.deadline.pause_until(until + CODE_GRACE);
        }
        self.attempt.code = Some(CodeShown { answer, until, ended });
    }

    fn leave_code(&mut self) -> Result<(), SignInError> {
        self.attempt.before_prompt(&self.deadline)?;
        self.attempt.code_done(&self.deadline);
        Ok(())
    }

    /// Why the module should stop polling for its codes: the user cancelled (or the sign-in
    /// ended), or the budget ran out. The clock runs again from then on, and the answer stays for
    /// the rest of the call.
    pub(crate) fn code_abandoned(&mut self) -> Option<&'static str> {
        if self.attempt.binary { self.attempt.check(&self.deadline) } else { self.attempt.code_abandoned(&self.deadline) }
    }

    /// Ends a `sign-in` call: the Windows account picked in it becomes the secret of the account
    /// it signed in. A sign-in whose pick cannot be kept fails, since later calls could not get
    /// tokens.
    ///
    /// The outer error is a success that is not taken, because the attempt was cancelled or ran
    /// out of time: the reason, and the account the module says it signed in.
    pub(crate) fn signed_in(
        &mut self,
        result: Result<types::AccountInfo, types::ModuleError>,
    ) -> Result<Result<types::AccountInfo, types::ModuleError>, (&'static str, types::AccountInfo)> {
        let mut attempt = std::mem::take(&mut self.attempt);
        if attempt.binary
            && let Some(why) = attempt.check(&self.deadline)
        {
            self.pick = None;
            return match result {
                Ok(info) => Err((why, info)),
                Err(_) => Ok(Err(types::ModuleError::Platform(why.to_string()))),
            };
        }
        attempt.code_done(&self.deadline);
        let (Ok(info), Some(picked)) = (&result, self.pick.take()) else { return Ok(result) };
        let keep = |state: &mut HostState| {
            let store = state.secret_store()?;
            let module = state.env.name.clone();
            let storage = state.storage().map_err(|e| format!("{e:?}"))?;
            remember(&*store, storage, &module, &info.id, &picked)
        };
        match keep(self) {
            Ok(()) => Ok(result),
            Err(why) => Ok(Err(types::ModuleError::Platform(format!("cannot keep the Windows account: {why}")))),
        }
    }
}

impl Host for HostState {
    async fn show_device_code(&mut self, code: String, verification_url: String) {
        if too_long(&[&code, &verification_url]) {
            self.attempt.check(&self.deadline);
            self.attempt.failure.get_or_insert(UNAVAILABLE);
            tracing::warn!(module = %self.env.name, "device code not shown: over {MAX_PROMPT_TEXT} bytes");
            return;
        }
        self.show_code(SignInRequest::DeviceCode { module: self.env.name.clone(), code, url: verification_url });
    }

    async fn show_qr(&mut self, data: String) {
        if self.attempt.check(&self.deadline).is_some() && self.attempt.binary {
            return;
        }
        if too_long(&[&data]) {
            self.attempt.failure.get_or_insert(QR_TOO_LARGE);
            tracing::warn!(module = %self.env.name, "QR code not shown: over {MAX_PROMPT_TEXT} bytes");
            return;
        }
        if qrcode::QrCode::new(data.as_bytes()).is_err() {
            self.attempt.check(&self.deadline);
            self.attempt.failure.get_or_insert(QR_TOO_LARGE);
        }
        self.show_code(SignInRequest::Qr { module: self.env.name.clone(), data });
    }

    async fn wam_available(&mut self) -> bool {
        #[cfg(any(test, feature = "test-support"))]
        if self.env.without_wam {
            return false;
        }
        #[cfg(any(test, feature = "test-support"))]
        if self.env.fake_wam.is_some() {
            return true;
        }
        cfg!(windows)
    }

    async fn open_page(&mut self, url: String, redirect_prefix: String) -> Result<String, SignInError> {
        self.leave_code()?;
        let result = self.page(url, redirect_prefix).await;
        if let Err(error) = &result {
            self.attempt.prompt_error(&self.deadline, error);
        }
        result
    }

    async fn wam_token(
        &mut self,
        scopes: Vec<String>,
        interactive: bool,
        claims: Option<String>,
        account: Option<String>,
    ) -> Result<String, SignInError> {
        self.leave_code()?;
        self.windows_token(scopes, interactive, claims, account).await
    }
}

impl HostState {
    async fn page(&mut self, url: String, redirect_prefix: String) -> Result<String, SignInError> {
        if too_long(&[&url, &redirect_prefix]) {
            return Err(SignInError::Refused(format!("the URL is over {MAX_PROMPT_TEXT} bytes")));
        }
        let request = SignInRequest::OpenPage { module: self.env.name.clone(), url, redirect_prefix };
        let prompts = self.prompts()?;
        match wait_for_user(&self.deadline, prompts.ask(request)).await? {
            SignInReply::Done(Some(url)) => Ok(url),
            SignInReply::Refused(why) => Err(SignInError::Refused(why)),
            SignInReply::Done(None) | SignInReply::Cancelled | SignInReply::Window(_) => Err(SignInError::Cancelled),
        }
    }

    /// A token from Windows for the manifest's identity; `interactive` opens the WAM dialog,
    /// which only a sign-in from the window may do. A silent request that needs the dialog fails
    /// with `refused("interaction required")`.
    async fn windows_token(
        &mut self,
        scopes: Vec<String>,
        interactive: bool,
        claims: Option<String>,
        account: Option<String>,
    ) -> Result<String, SignInError> {
        let long = |text: &Option<String>| text.as_ref().is_some_and(|text| text.len() > MAX_PROMPT_TEXT);
        if scopes.iter().map(String::len).sum::<usize>() > MAX_PROMPT_TEXT || long(&claims) || long(&account) {
            return Err(SignInError::Refused(format!("the scopes, claims or account are over {MAX_PROMPT_TEXT} bytes")));
        }
        // Refused before anything touches Windows (or the tests' fake) or the credential store.
        allowed(self.env.wam.as_ref(), &self.env.hosts, &scopes)?;
        // A host without WAM in the tests never reaches Windows' own.
        #[cfg(any(test, feature = "test-support"))]
        if self.env.without_wam {
            return Err(SignInError::Refused("Windows account sign-in exists only on Windows".to_string()));
        }
        #[cfg(any(test, feature = "test-support"))]
        if let Some(wam) = &self.env.fake_wam {
            return wam(&scopes, interactive, claims.as_deref()).map_err(SignInError::Refused);
        }
        let prompts = self.prompts()?;
        let store = self.secret_store().map_err(SignInError::Refused)?;
        let windows_accounts = match (&self.caller, &account) {
            (Caller::Event, None) => {
                self.storage().and_then(|storage| storage.secret_accounts(WAM_ACCOUNT)).map_err(|e| SignInError::Refused(format!("{e:?}")))?
            }
            _ => Vec::new(),
        };
        let (env, deadline, caller, mut pick) = (std::sync::Arc::clone(&self.env), self.deadline.clone(), self.caller.clone(), self.pick.take());
        let wam = Wam {
            module: &env.name,
            identity: env.wam.as_ref(),
            hosts: &env.hosts,
            prompts: &prompts,
            deadline: &deadline,
            store: &*store,
            calls: WINDOWS,
        };
        let token =
            wam.token(&windows_accounts, &caller, account.as_deref(), &mut pick, &scopes, interactive, claims.as_deref(), &mut self.attempt).await;
        self.pick = pick;
        token
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_code_wins_over_expiry_and_stays_cancelled_after_a_page() {
        let deadline = Deadline::default();
        let (reply, answer) = oneshot::channel();
        let code = CodeShown { answer: Some(answer), until: Instant::now(), ended: None };
        let mut attempt = Attempt { code: Some(code), ..Default::default() };
        reply.send(SignInReply::Cancelled).unwrap();
        assert_eq!(attempt.check(&deadline), Some(CANCELLED));
        attempt.code_done(&deadline);
        // The extra check must not change the legacy HTTP result after a page took over.
        assert_eq!(attempt.code_abandoned(&deadline), None);
        attempt.prompt_error(&deadline, &SignInError::TimedOut);
        attempt.binary = true;
        assert_eq!(attempt.check(&deadline), Some(CANCELLED));
    }

    #[test]
    fn binary_sign_in_keeps_the_first_prompt_failure() {
        let deadline = Deadline::default();
        for (error, why) in [(SignInError::TimedOut, TIMED_OUT), (SignInError::Refused("detail".into()), UNAVAILABLE)] {
            let mut attempt = Attempt::default();
            attempt.prompt_error(&deadline, &error);
            attempt.cancel = Some(Arc::new(AtomicBool::new(true)));
            attempt.binary = true;
            assert_eq!(attempt.check(&deadline), Some(why));
        }
    }

    const CLIENT: &str = "client-x";
    const SCOPE: &str = "https://chat.example.com/.default";

    fn identity() -> WamIdentity {
        WamIdentity { client_id: CLIENT.into(), scopes: vec![SCOPE.into()] }
    }

    fn scopes() -> Vec<String> {
        vec![SCOPE.into()]
    }

    fn account(id: &str) -> WamAccount {
        WamAccount { id: id.into(), user_name: format!("{id}@contoso.example"), tenant: "t1".into() }
    }

    /// Windows with accounts w1 and w2; a token names its client id, scopes and account.
    const FAKE: WamCalls = WamCalls {
        accounts: |_| Ok(vec![account("w1"), account("w2")]),
        silent: |asked, account| {
            let claims = asked.claims.as_deref().map(|claims| format!(" claims {claims}")).unwrap_or_default();
            Ok(format!("token {} {} {account}{claims}", asked.client_id, asked.scopes.join(" ")))
        },
        interactive: |window, asked, _| Ok((format!("dialog {window} {}", asked.client_id), account("w3"))),
    };

    struct Setup {
        _dir: tempfile::TempDir,
        store: Arc<CredentialStore>,
        storage: Storage,
        prompts: SignInPrompts,
        asked: mpsc::Receiver<Prompt>,
        deadline: Deadline,
        identity: WamIdentity,
        hosts: HostList,
    }

    fn setup() -> Setup {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open(dir.path(), "m").unwrap();
        let (sender, asked) = mpsc::channel(8);
        let prompts = SignInPrompts::with_budget(sender, Duration::from_secs(5));
        Setup {
            _dir: dir,
            store: keyring_core::mock::Store::new().unwrap(),
            storage,
            prompts,
            asked,
            deadline: Deadline::default(),
            identity: identity(),
            hosts: HostList::parse(&["*.sharepoint.com".to_string()]).unwrap(),
        }
    }

    impl Setup {
        fn wam(&self, calls: WamCalls) -> Wam<'_> {
            Wam {
                module: "m",
                identity: Some(&self.identity),
                hosts: &self.hosts,
                prompts: &self.prompts,
                deadline: &self.deadline,
                store: &*self.store,
                calls,
            }
        }

        async fn token(&self, caller: &Caller, pick: &mut Option<WamAccount>, interactive: bool) -> Result<String, SignInError> {
            self.named(caller, None, pick, interactive).await
        }

        async fn named(&self, caller: &Caller, named: Option<&str>, pick: &mut Option<WamAccount>, interactive: bool) -> Result<String, SignInError> {
            let windows_accounts = self.storage.secret_accounts(WAM_ACCOUNT).unwrap();
            self.wam(FAKE).token(&windows_accounts, caller, named, pick, &scopes(), interactive, None, &mut Attempt::default()).await
        }
    }

    fn refused(result: Result<String, SignInError>) -> String {
        match result {
            Err(SignInError::Refused(why)) => why,
            other => panic!("not refused: {other:?}"),
        }
    }

    #[tokio::test]
    async fn wam_is_limited_to_the_manifest() {
        let mut t = setup();
        let no_wam = WamCalls { accounts: |_| panic!("listed"), silent: |_, _| panic!("asked"), interactive: |_, _, _| panic!("dialog") };
        let mut pick = Some(account("w1"));
        // A scope the user did not approve never reaches Windows, nor does a module without a
        // WAM identity.
        for scopes in [vec!["https://graph.example.com/.default".to_string()], vec![SCOPE.into(), "openid".into()], Vec::new()] {
            assert!(
                refused(t.wam(no_wam).token(&[], &Caller::SignIn, None, &mut pick, &scopes, false, None, &mut Attempt::default()).await)
                    .contains("scope")
            );
        }
        t.identity.scopes.clear();
        assert!(t.wam(no_wam).token(&[], &Caller::SignIn, None, &mut pick, &scopes(), false, None, &mut Attempt::default()).await.is_err());
        let mut wam = t.wam(no_wam);
        wam.identity = None;
        assert!(
            refused(wam.token(&[], &Caller::SignIn, None, &mut pick, &scopes(), false, None, &mut Attempt::default()).await)
                .contains("no Windows account identity")
        );
        // The client id is always the manifest's: the module has no way to name another.
        let t = setup();
        assert_eq!(t.token(&Caller::SignIn, &mut pick, false).await.unwrap(), format!("token {CLIENT} {SCOPE} w1"));
    }

    #[test]
    fn scope_patterns_are_checked_at_load() {
        let with = |scope: &str| check_scopes(Some(&WamIdentity { client_id: CLIENT.into(), scopes: vec![SCOPE.into(), scope.into()] }));
        assert!(with("https://*.sharepoint.com/.default").is_ok());
        assert!(check_scopes(None).is_ok());
        for bad in [
            "https://*.com/.default",
            "https://*.co.uk/.default",
            "https://*.*.sharepoint.com/.default",
            "https://a.*.sharepoint.com/.default",
            "https://*.SharePoint.com/.default",
            "https://*.sharepoint.com/AllSites.Read",
            "https://*.sharepoint.com:443/.default",
            "http://*.sharepoint.com/.default",
            "https://*./.default",
            "*",
        ] {
            assert!(matches!(with(bad), Err(HostError::Load(_))), "{bad}");
        }
    }

    #[tokio::test]
    async fn literal_scopes_need_no_host() {
        // The literal audiences of the Teams manifest are outside its host list and still pass.
        let mut t = setup();
        t.hosts = HostList::default();
        let mut pick = Some(account("w1"));
        assert_eq!(t.token(&Caller::SignIn, &mut pick, false).await.unwrap(), format!("token {CLIENT} {SCOPE} w1"));
        t.identity.scopes.push("https://*.sharepoint.com/.default".into());
        let site = vec!["https://contoso-my.sharepoint.com/.default".to_string()];
        // A pattern's audience must be on the host list too.
        assert!(
            refused(t.wam(FAKE).token(&[], &Caller::SignIn, None, &mut pick, &site, false, None, &mut Attempt::default()).await).contains("scope")
        );
        t.hosts = HostList::parse(&["*.sharepoint.com".to_string()]).unwrap();
        assert!(t.wam(FAKE).token(&[], &Caller::SignIn, None, &mut pick, &site, false, None, &mut Attempt::default()).await.is_ok());
    }

    #[tokio::test]
    async fn stored_account_is_reused() {
        let mut t = setup();
        remember(&*t.store, &mut t.storage, "m", "acct", &account("w2")).unwrap();
        // A call for the account and an event both get its token silently, without asking.
        assert_eq!(t.token(&Caller::Account("acct".into()), &mut None, false).await.unwrap(), format!("token {CLIENT} {SCOPE} w2"));
        assert_eq!(t.token(&Caller::Event, &mut None, false).await.unwrap(), format!("token {CLIENT} {SCOPE} w2"));
        assert!(t.asked.try_recv().is_err());
        // An account that never signed in with Windows, or the dialog outside a sign-in: refused.
        assert!(refused(t.token(&Caller::Account("other".into()), &mut None, false).await).contains("sign in again"));
        assert_eq!(refused(t.token(&Caller::Account("acct".into()), &mut None, true).await), DIALOG_ONLY_IN_SIGN_IN);
        // With two Windows accounts, an event can't tell which one.
        remember(&*t.store, &mut t.storage, "m", "acct2", &account("w1")).unwrap();
        assert!(refused(t.token(&Caller::Event, &mut None, false).await).contains("several"));
        // Unless it names one: then that account's token (live captions, spec 5.2).
        assert_eq!(t.named(&Caller::Event, Some("acct2"), &mut None, false).await.unwrap(), format!("token {CLIENT} {SCOPE} w1"));
        assert_eq!(t.named(&Caller::Event, Some("acct"), &mut None, false).await.unwrap(), format!("token {CLIENT} {SCOPE} w2"));
        assert!(refused(t.named(&Caller::Event, Some("other"), &mut None, false).await).contains("sign in again"));
        // A call names only its own account; a sign-in none.
        assert_eq!(t.named(&Caller::Account("acct".into()), Some("acct"), &mut None, false).await.unwrap(), format!("token {CLIENT} {SCOPE} w2"));
        assert!(refused(t.named(&Caller::Account("acct".into()), Some("acct2"), &mut None, false).await).contains("own account"));
        assert!(refused(t.named(&Caller::SignIn, Some("acct"), &mut None, false).await).contains("names no account"));
    }

    #[tokio::test]
    async fn pick_is_stored_as_module_secret() {
        let mut t = setup();
        let mut asked = std::mem::replace(&mut t.asked, mpsc::channel(1).1);
        let user = tokio::spawn(async move {
            // The window lists what Windows knows; the user picks w2.
            let (request, reply, _) = asked.recv().await.unwrap();
            assert_eq!(request, SignInRequest::WamPick { module: "m".into(), accounts: vec![account("w1"), account("w2")] });
            reply.send(SignInReply::Done(Some("w2".into()))).unwrap();
            // Then another sign-in, with another account: the WAM dialog over the window.
            let (request, reply, _) = asked.recv().await.unwrap();
            assert_eq!(request, SignInRequest::WamPick { module: "m".into(), accounts: vec![account("w1"), account("w2")] });
            reply.send(SignInReply::Done(None)).unwrap();
            let (request, reply, _) = asked.recv().await.unwrap();
            assert_eq!(request, SignInRequest::WamWindow { module: "m".into() });
            reply.send(SignInReply::Window(42)).unwrap();
            asked
        });
        let mut pick = None;
        assert_eq!(t.token(&Caller::SignIn, &mut pick, false).await.unwrap(), format!("token {CLIENT} {SCOPE} w2"));
        // The rest of the sign-in uses the pick without asking again.
        assert_eq!(t.token(&Caller::SignIn, &mut pick, false).await.unwrap(), format!("token {CLIENT} {SCOPE} w2"));
        assert_eq!(pick, Some(account("w2")));
        remember(&*t.store, &mut t.storage, "m", "acct", &account("w2")).unwrap();
        assert_eq!(crate::secrets::get(&*t.store, "m", "acct", WAM_ACCOUNT).as_deref(), Some("w2"));

        let mut pick = None;
        assert_eq!(t.token(&Caller::SignIn, &mut pick, false).await.unwrap(), format!("dialog 42 {CLIENT}"));
        assert_eq!(pick, Some(account("w3")));
        let mut asked = user.await.unwrap();
        assert!(asked.try_recv().is_err());
    }

    #[tokio::test]
    async fn claims_reach_windows() {
        let mut t = setup();
        remember(&*t.store, &mut t.storage, "m", "acct", &account("w2")).unwrap();
        // A CAE challenge: the claims the 401 named go with the silent request for the account.
        let claims = r#"{"access_token":{"nbf":{"essential":true,"value":"1"}}}"#;
        let token = t
            .wam(FAKE)
            .token(&[], &Caller::Account("acct".into()), None, &mut None, &scopes(), false, Some(claims), &mut Attempt::default())
            .await
            .unwrap();
        assert_eq!(token, format!("token {CLIENT} {SCOPE} w2 claims {claims}"));
    }

    #[tokio::test]
    async fn dialog_has_the_budget() {
        let mut t = setup();
        let (sender, mut asked) = mpsc::channel::<Prompt>(8);
        t.prompts = SignInPrompts::with_budget(sender, Duration::from_millis(200));
        tokio::spawn(async move {
            while let Some((request, reply, _)) = asked.recv().await {
                let _ = reply.send(if matches!(request, SignInRequest::WamWindow { .. }) { SignInReply::Window(1) } else { SignInReply::Done(None) });
            }
        });
        // The user leaves the WAM dialog open.
        let slow = WamCalls {
            interactive: |_, _, _| {
                std::thread::sleep(Duration::from_secs(1));
                Ok(("late".into(), account("w9")))
            },
            ..FAKE
        };
        let mut pick = None;
        let result = t.wam(slow).token(&[], &Caller::SignIn, None, &mut pick, &scopes(), true, None, &mut Attempt::default()).await;
        assert!(matches!(result, Err(SignInError::TimedOut)), "{result:?}");
        assert_eq!(pick, None);
    }

    #[tokio::test]
    async fn expiry_during_windows_account_lookup_prevents_the_picker() {
        let mut t = setup();
        let slow = WamCalls {
            accounts: |_| {
                std::thread::sleep(Duration::from_millis(100));
                Ok(vec![account("w1")])
            },
            ..FAKE
        };
        // The QR receiver is gone, but the original budget still applies.
        let code = CodeShown { answer: None, until: Instant::now() + Duration::from_millis(50), ended: None };
        let mut attempt = Attempt { binary: true, code: Some(code), ..Default::default() };
        let result = t.wam(slow).token(&[], &Caller::SignIn, None, &mut None, &scopes(), false, None, &mut attempt).await;
        assert!(matches!(result, Err(SignInError::TimedOut)));
        assert!(t.asked.try_recv().is_err());
    }

    #[tokio::test]
    async fn expiry_while_waiting_for_the_window_prevents_the_windows_dialog() {
        let mut t = setup();
        let mut asked = std::mem::replace(&mut t.asked, mpsc::channel(1).1);
        let until = Instant::now() + Duration::from_millis(250);
        let code = CodeShown { answer: None, until, ended: None };
        let mut attempt = Attempt { binary: true, code: Some(code), ..Default::default() };
        let window = async {
            let (request, reply, _) = tokio::time::timeout(Duration::from_secs(2), asked.recv()).await.unwrap().unwrap();
            assert!(matches!(request, SignInRequest::WamWindow { .. }));
            tokio::time::sleep_until(until.into()).await;
            reply.send(SignInReply::Window(42)).unwrap();
        };
        let mut pick = None;
        let login = async { t.wam(FAKE).token(&[], &Caller::SignIn, None, &mut pick, &scopes(), true, None, &mut attempt).await };
        let (result, ()) = tokio::join!(login, window);
        // The fake dialog always succeeds, so a late launch would have selected w3.
        assert!(matches!(result, Err(SignInError::TimedOut)));
        assert_eq!(pick, None);
    }

    #[tokio::test]
    async fn a_failed_windows_account_list_does_not_count_as_a_refused_prompt() {
        let mut t = setup();
        let mut attempt = Attempt::default();
        let failed = WamCalls { accounts: |_| Err(SignInError::Refused("list failed".into())), ..FAKE };
        let result = t.wam(failed).token(&[], &Caller::SignIn, None, &mut None, &scopes(), false, None, &mut attempt).await;
        assert_eq!(refused(result), "list failed");
        assert!(t.asked.try_recv().is_err());
        attempt.binary = true;
        assert!(attempt.before_prompt(&t.deadline).is_ok());
    }

    #[tokio::test]
    async fn closing_the_picker_cancels() {
        let mut t = setup();
        let mut asked = std::mem::replace(&mut t.asked, mpsc::channel(1).1);
        tokio::spawn(async move {
            let (_, reply, _) = asked.recv().await.unwrap();
            reply.send(SignInReply::Cancelled).unwrap();
        });
        let mut pick = None;
        let mut attempt = Attempt::default();
        let result = t.wam(FAKE).token(&[], &Caller::SignIn, None, &mut pick, &scopes(), false, None, &mut attempt).await;
        assert!(matches!(result, Err(SignInError::Cancelled)));
        assert_eq!(pick, None);
        attempt.binary = true;
        assert!(matches!(attempt.before_prompt(&t.deadline), Err(SignInError::Cancelled)));
    }
}
