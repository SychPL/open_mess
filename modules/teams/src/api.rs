//! The module's way out: tokens from WAM or from the refresh token of the sign-in page, the
//! sessions kept in memory, and requests through the host's `http.fetch` with the official
//! client's retry policy, regional redirects and token refresh (spec 9.1-9.3, docs/protocols/teams.md
//! 1-3 and 8; spec 2026-11-20-teams-sign-in-without-wam).

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use url::Url;

use crate::ProtoError;
use crate::authsvc;
use crate::component::bindings::open_mess::module::host::{self, SessionState};
use crate::component::bindings::open_mess::module::types::{AccountInfo, ModuleError};
use crate::component::bindings::open_mess::module::{http, secrets, sign_in, storage};
use crate::http::{HttpRequest, SecretString};
use crate::oauth::{self, OauthError};
use crate::poll;
use crate::retry::{self, GiveUpReason, Retry};
use crate::session::{self, AUTHSVC_SCOPE, CHAT_SCOPE, Claims, MCPS_SCOPE, PRESENCE_SCOPE, RECORDING_SCOPE, SEARCH_SCOPE, Session, Source};

/// The secret key of an account's refresh token (spec 2026-11-20-teams-sign-in-without-wam, 4.3.2).
const REFRESH_KEY: &str = "refresh-token";
/// The part of the host's call limit (30 s) the module plans with: no wait starts that would end
/// past it, so a slow service ends a call with an error, not a timeout that unloads the module.
const CALL_BUDGET: Duration = Duration::from_secs(20);
/// Regional redirects of one request (docs 3.1).
const MAX_REDIRECTS: u8 = 10;

thread_local! {
    /// Signed-in accounts by id. A module instance runs one call at a time, on one thread.
    static SESSIONS: RefCell<HashMap<String, Session>> = RefCell::new(HashMap::new());
    /// Whether the poll timer is set; setting it again would postpone every account's poll.
    static POLLING: Cell<bool> = const { Cell::new(false) };
    /// When the current call's budget ends.
    static DEADLINE: Cell<Option<Instant>> = const { Cell::new(None) };
    /// Whether the current call works in the background (the poll), not for an agent.
    static BACKGROUND: Cell<bool> = const { Cell::new(false) };
}

/// Starts a call's budget; every export calls it first.
pub fn begin() {
    begin_within(CALL_BUDGET);
}

/// Starts a shorter budget, for an export the host limits more (`end-sessions`, 5 s).
pub fn begin_within(budget: Duration) {
    DEADLINE.set(Some(Instant::now() + budget));
    BACKGROUND.set(false);
}

/// Marks the rest of the current call as background work: its requests go at the low priority the
/// official client gives background requests (spec 9.2, docs/protocols/teams.md 8).
pub fn background() {
    BACKGROUND.set(true);
}

/// Whether the call's budget has time left for more requests.
pub fn has_time() -> bool {
    has_time_beyond(Duration::ZERO)
}

/// Whether the call's budget has time left for more requests with `reserve` still kept for later.
pub fn has_time_beyond(reserve: Duration) -> bool {
    DEADLINE.get().is_none_or(|deadline| Instant::now() + reserve < deadline)
}

/// Waits `ms` if that ends within the budget.
pub fn wait(ms: u32) -> bool {
    let wait = Duration::from_millis(u64::from(ms));
    if DEADLINE.get().is_some_and(|deadline| Instant::now() + wait > deadline) {
        return false;
    }
    std::thread::sleep(wait);
    true
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

pub(crate) fn proto(e: ProtoError) -> ModuleError {
    match e {
        ProtoError::Incompatible(path) => ModuleError::Incompatible(format!("unexpected server response at {path}")),
        ProtoError::Forbidden(name) => ModuleError::Platform(format!("open_mess never writes the property {name}")),
    }
}

/// The services the module calls, by token audience (docs 1.4).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Service {
    Chat,
    Search,
    /// AMS images, with the chat service's token (docs 7; which token AMS takes is to be
    /// confirmed live).
    Media,
    /// A meeting's artifacts (docs 9.3).
    Mcps,
    /// The user's status (docs 12).
    Presence,
}

impl Service {
    fn scope(self) -> &'static str {
        match self {
            Service::Chat | Service::Media => CHAT_SCOPE,
            Service::Search => SEARCH_SCOPE,
            Service::Mcps => MCPS_SCOPE,
            Service::Presence => PRESENCE_SCOPE,
        }
    }
}

/// 64 random bits from the host (`wasi:random` seeds the standard library's hasher keys, and each
/// `RandomState` takes new ones).
pub fn random() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    std::collections::hash_map::RandomState::new().build_hasher().finish()
}

/// A random UUID, version 4.
pub fn uuid() -> String {
    let (a, b) = (random(), random());
    let b = (b & 0x3fff_ffff_ffff_ffff) | 0x8000_0000_0000_0000;
    let a = (a & 0xffff_ffff_ffff_0fff) | 0x4000;
    format!("{:08x}-{:04x}-{:04x}-{:04x}-{:012x}", a >> 32, (a >> 16) & 0xffff, a & 0xffff, b >> 48, b & 0xffff_ffff_ffff)
}

/// A token for `scope` from WAM, and its claims. Only sign-in may ask the user. `account` names
/// the module account, so an event (a timer, a socket frame) gets that account's token when there
/// are several (spec 2026-10-29-live-captions, 5.2); a sign-in names none.
fn wam(scope: &str, interactive: bool, claims: Option<&str>, account: Option<&str>) -> Result<(String, Claims), ModuleError> {
    let token = sign_in::wam_token(&[scope.to_string()], interactive, claims, account).map_err(|e| sign_in_failed(e, "Windows gave no token"))?;
    let claims = session::claims(&token).ok_or_else(|| ModuleError::Incompatible("the token from Windows names no account".to_string()))?;
    Ok((token, claims))
}

/// A sign-in prompt that did not give an answer; `refused` starts the text of a refusal.
fn sign_in_failed(e: sign_in::SignInError, refused: &str) -> ModuleError {
    ModuleError::AuthRequired(match e {
        sign_in::SignInError::Cancelled => "sign-in was cancelled".to_string(),
        sign_in::SignInError::TimedOut => "sign-in timed out".to_string(),
        sign_in::SignInError::Refused(why) | sign_in::SignInError::Blocked(why) => format!("{refused}: {why}"),
    })
}

fn oauth_failed(e: OauthError) -> ModuleError {
    match e {
        OauthError::AuthRequired(why) => ModuleError::AuthRequired(why),
        OauthError::Incompatible(why) => ModuleError::Incompatible(why),
        OauthError::Platform(why) => ModuleError::Platform(why),
    }
}

/// Signs in, interactively, and checks the account with Teams: through WAM, or through the
/// sign-in page where the host has none.
pub fn sign_in() -> Result<AccountInfo, ModuleError> {
    let session = if sign_in::wam_available() { sign_in_wam()? } else { sign_in_page()? };
    let info = AccountInfo { id: session.account.clone(), display_name: session.name.clone() };
    keep(session);
    Ok(info)
}

fn sign_in_wam() -> Result<Session, ModuleError> {
    let (token, claims) = wam(AUTHSVC_SCOPE, true, None, None)?;
    // The user's time in the WAM dialog does not count against the host's limit (spec 8.3, R4),
    // so it does not count against the budget either.
    begin();
    establish(token, claims, Source::Wam)
}

/// Authorization code with PKCE through the sign-in page (spec 2026-11-20-teams-sign-in-without-wam,
/// 4.3.2). The refresh token is kept in the account's secrets: without it the account would not
/// survive a restart.
fn sign_in_page() -> Result<Session, ModuleError> {
    let pkce = oauth::pkce().map_err(oauth_failed)?;
    let url = oauth::authorize_url(&pkce.challenge, &pkce.state);
    let answer = sign_in::open_page(&url, oauth::REDIRECT_URI).map_err(|e| sign_in_failed(e, "the sign-in page failed"))?;
    // The user's time on the page does not count against the budget, as with WAM's dialog.
    begin();
    let code = oauth::redirect(&answer, &pkce.state).map_err(oauth_failed)?;
    let (token, claims, refresh) = token_call(&oauth::code_form(code.expose(), pkce.verifier.expose()), true)?;
    let refresh = refresh.ok_or_else(|| ModuleError::Incompatible("unexpected server response at refresh_token".to_string()))?;
    let session = establish(token, claims, Source::Refresh)?;
    secrets::set(&session.account, REFRESH_KEY, refresh.expose()).map_err(|why| ModuleError::Platform(format!("cannot keep the sign-in: {why}")))?;
    Ok(session)
}

/// A request to the token endpoint: the access token, its claims (with an expiry, from the answer
/// if the token has none) and the refresh token the answer holds. No bearer.
fn token_call(form: &[u8], need_refresh: bool) -> Result<(String, Claims, Option<SecretString>), ModuleError> {
    let response = exchange(&oauth::token_request(form.to_vec()), None, false, Mode::Read)?;
    let tokens = oauth::token_response(response.status, &response.body, need_refresh).map_err(oauth_failed)?;
    let token = tokens.access.expose().to_string();
    let mut claims = session::claims(&token).ok_or_else(|| ModuleError::Incompatible("the token from Microsoft names no account".to_string()))?;
    if claims.expires_ms.is_none() {
        claims.expires_ms = tokens.expires_in.map(|secs| now_ms().saturating_add(secs.saturating_mul(1000)));
    }
    Ok((token, claims, tokens.refresh))
}

/// The stored refresh token of `account`.
fn stored_refresh(account: &str) -> Option<SecretString> {
    secrets::get(account, REFRESH_KEY).map(SecretString::new)
}

/// A token for `scope` from the refresh token `stored` of `account`, and its claims (spec
/// 2026-11-20-teams-sign-in-without-wam, 4.3.4). A new refresh token replaces the stored one, but
/// only while it is still the one this refresh used: an account removed meanwhile (its secret
/// deleted) or signed in again (a newer token) keeps what it has.
fn refresh(account: &str, stored: &SecretString, scope: &str, challenge: Option<&str>) -> Result<(String, Claims), ModuleError> {
    let form = oauth::refresh_form(stored.expose(), scope, &oauth::merge_claims(challenge));
    let (token, claims, rotated) = token_call(&form, false)?;
    if claims.oid != account {
        return Err(ModuleError::AuthRequired("the stored sign-in belongs to another account".to_string()));
    }
    let unchanged = || stored_refresh(account).is_some_and(|now| now.expose() == stored.expose());
    if let Some(rotated) = rotated
        && unchanged()
        && secrets::set(account, REFRESH_KEY, rotated.expose()).is_err()
    {
        // The old token stays valid for a while; the next refresh tries again.
        host::log(1, "the new refresh token was not stored");
    }
    Ok((token, claims))
}

/// A session for `account` again, with tokens WAM or the stored refresh token give without asking.
pub fn restore(account: &str) -> Result<(), ModuleError> {
    let session = open(account)?;
    keep(session);
    Ok(())
}

pub fn sign_out(account: &str) {
    SESSIONS.with(|s| s.borrow_mut().remove(account));
    // The core deletes the account's secrets too; not waiting for it keeps the order of the two
    // from mattering. With WAM there is no refresh token, and the secrets are not touched.
    if !sign_in::wam_available() {
        secrets::delete(account, REFRESH_KEY);
    }
    storage::delete(&poll::key(account));
}

/// The accounts with a session in this instance.
pub fn accounts() -> Vec<String> {
    SESSIONS.with(|s| s.borrow().keys().cloned().collect())
}

/// Keeps a new session and polls for its messages from now on.
fn keep(session: Session) {
    start_polling(&session.account);
    SESSIONS.with(|s| s.borrow_mut().insert(session.account.clone(), session));
}

/// Messages of `account` count from now, unless a poll state is stored already; the poll timer is
/// set unless it is pending.
fn start_polling(account: &str) {
    let key = poll::key(account);
    if storage::get(&key).is_none() && storage::set(&key, &poll::PollState::new(now_ms()).encode()).is_err() {
        host::log(1, "the poll state was not stored");
    }
    if !POLLING.replace(true) {
        host::set_timer(poll::TIMER, poll::INTERVAL_MS);
    }
}

/// The poll timer fired; `polling_again` sets it for the next round.
pub fn timer_fired() {
    POLLING.set(false);
}

pub fn polling_again() {
    if !POLLING.replace(true) {
        host::set_timer(poll::TIMER, poll::INTERVAL_MS);
    }
}

/// With WAM the session asks WAM, as before the sign-in page existed; without it the session
/// refreshes from the stored refresh token, and without one the user has to sign in again.
fn open(account: &str) -> Result<Session, ModuleError> {
    if !sign_in::wam_available() {
        let stored = stored_refresh(account).ok_or_else(|| ModuleError::AuthRequired("sign in again".to_string()))?;
        let (token, claims) = refresh(account, &stored, AUTHSVC_SCOPE, None)?;
        return establish(token, claims, Source::Refresh);
    }
    let (token, claims) = wam(AUTHSVC_SCOPE, false, None, Some(account))?;
    if claims.oid != account {
        return Err(ModuleError::AuthRequired("Windows now signs in another account".to_string()));
    }
    establish(token, claims, Source::Wam)
}

/// The authsvc exchange: Teams accepts the account and names its services (docs 2). Its 404 is
/// an answer, not a regional redirect.
fn establish(token: String, claims: Claims, source: Source) -> Result<Session, ModuleError> {
    let auth = authorize(&token)?;
    let expires = claims.expires_ms;
    let mut session = Session::new(claims, auth.directory);
    session.source = source;
    session.region = auth.region;
    session.keep(AUTHSVC_SCOPE, token, expires);
    session.keep_skype(auth.skype_token, auth.expires_at_ms);
    Ok(session)
}

fn authorize(token: &str) -> Result<authsvc::Session, ModuleError> {
    let response = exchange(&authsvc::request(), Some(token), false, Mode::Read)?;
    match response.status {
        200..=299 => {}
        401 | 403 => return Err(ModuleError::AuthRequired(format!("Teams refused the account (HTTP {})", response.status))),
        status => return Err(ModuleError::Platform(format!("Teams sign-in failed (HTTP {status})"))),
    }
    authsvc::decode(&response.body, now_ms()).map_err(proto)
}

/// A new authsvc exchange for the session: a new skype token and service directory.
fn reauthorize(session: &mut Session, token: &str) -> Result<(), ModuleError> {
    let auth = authorize(token)?;
    session.directory = auth.directory;
    session.region = auth.region;
    session.keep_skype(auth.skype_token, auth.expires_at_ms);
    Ok(())
}

/// A read from the middle tier (docs 9.1): the authsvc audience's token and the skype token. A
/// skype token about to expire is renewed by a new authsvc exchange first; a 401 gets a new token,
/// one more exchange and one more try (spec 2026-10-28-meetings-transcripts, 5.3).
pub fn middle_tier(session: &mut Session, req: &HttpRequest) -> Result<Vec<u8>, ModuleError> {
    let token = token(session, AUTHSVC_SCOPE)?;
    if session.skype(now_ms(), true).is_none() {
        reauthorize(session, &token)?;
    }
    let first = exchange(&with_skype(session, req)?, Some(&token), false, Mode::Read)?;
    if first.status != 401 {
        return ok(first);
    }
    let claims = header(&first.headers, "www-authenticate").and_then(session::challenge_claims);
    let token = renew(session, AUTHSVC_SCOPE, claims.as_deref())?;
    reauthorize(session, &token)?;
    let second = exchange(&with_skype(session, req)?, Some(&token), false, Mode::Read)?;
    if second.status == 401 {
        return Err(ModuleError::AuthRequired("the service refused a new token".to_string()));
    }
    ok(second)
}

/// A request to the conversation service of live captions with the skype token and no bearer, as
/// the probe sent them ("Live results" 14-18). A skype token about to expire is renewed by a new
/// authsvc exchange first; a 401, which the service did not take, gets one more exchange and one
/// more try.
pub fn conversation(session: &mut Session, req: &HttpRequest, write: bool) -> Result<http::Response, ModuleError> {
    if session.skype(now_ms(), true).is_none() {
        let token = token(session, AUTHSVC_SCOPE)?;
        reauthorize(session, &token)?;
    }
    let first = exchange(&with_skype(session, req)?, None, false, if write { Mode::Write } else { Mode::Read })?;
    if first.status != 401 {
        return Ok(first);
    }
    let token = renew(session, AUTHSVC_SCOPE, None)?;
    reauthorize(session, &token)?;
    let second = exchange(&with_skype(session, req)?, None, false, if write { Mode::Write } else { Mode::Read })?;
    if second.status == 401 {
        return Err(ModuleError::AuthRequired("the service refused a new skype token".to_string()));
    }
    Ok(second)
}

/// The IC3 token of Trouter's `user.authenticate`, the chat service's (docs 10.7).
pub fn chat_token(session: &mut Session) -> Result<String, ModuleError> {
    token(session, CHAT_SCOPE)
}

/// The token for the calling recording resource the captions bot takes when it is added (docs
/// 10.8, `initiatorUserToken`).
pub fn recording_token(session: &mut Session) -> Result<String, ModuleError> {
    token(session, RECORDING_SCOPE)
}

/// A command to the captions bot (docs 10.8): the recording resource's token as the bearer and
/// the skype token. Sent once: a command that fails is tried again later by the session, if at all.
pub fn bot_command(session: &mut Session, req: &HttpRequest) -> Result<http::Response, ModuleError> {
    let token = recording_token(session)?;
    if session.skype(now_ms(), true).is_none() {
        let authsvc = self::token(session, AUTHSVC_SCOPE)?;
        reauthorize(session, &authsvc)?;
    }
    exchange(&with_skype(session, req)?, Some(&token), false, Mode::Write)
}

fn with_skype(session: &Session, req: &HttpRequest) -> Result<HttpRequest, ModuleError> {
    let skype = session.skype(now_ms(), false).ok_or_else(|| ModuleError::NotSupported("Teams gave no skype token for this account".to_string()))?;
    let mut req = req.clone();
    req.headers.push(("x-skypetoken".to_string(), skype.to_string()));
    Ok(req)
}

/// Runs `f` with the account's session, opened silently if this instance has none yet (after a
/// reload). A session that needs the user again is dropped and the core told (spec 9.1).
pub fn with_session<T>(account: &str, f: impl FnOnce(&mut Session) -> Result<T, ModuleError>) -> Result<T, ModuleError> {
    let taken = SESSIONS.with(|s| s.borrow_mut().remove(account));
    let result = match taken {
        Some(session) => Ok(session),
        // A reloaded instance lost its timer with its memory: polling starts again.
        None => open(account).inspect(|s| start_polling(&s.account)),
    }
    .and_then(|mut session| {
        let result = f(&mut session);
        if !matches!(result, Err(ModuleError::AuthRequired(_))) {
            SESSIONS.with(|s| s.borrow_mut().insert(account.to_string(), session));
        }
        result
    });
    if matches!(result, Err(ModuleError::AuthRequired(_))) {
        host::session(account, SessionState::AuthRequired);
    }
    result
}

/// A token for `scope` that is not about to expire.
fn token(session: &mut Session, scope: &str) -> Result<String, ModuleError> {
    match session.token(scope, now_ms()) {
        Some(token) => Ok(token.to_string()),
        None => renew(session, scope, None),
    }
}

/// A new token for the session's own account only, silently: from WAM, or by the stored refresh
/// token, as the session's source says.
fn renew(session: &mut Session, scope: &str, claims: Option<&str>) -> Result<String, ModuleError> {
    let (token, c) = match session.source {
        Source::Wam => {
            let (token, c) = wam(scope, false, claims, Some(&session.account))?;
            if c.oid != session.account {
                return Err(ModuleError::AuthRequired("Windows now signs in another account".to_string()));
            }
            (token, c)
        }
        Source::Refresh => {
            let stored = stored_refresh(&session.account).ok_or_else(|| ModuleError::AuthRequired("sign in again".to_string()))?;
            refresh(&session.account, &stored, scope, claims)?
        }
    };
    session.keep(scope, token.clone(), c.expires_ms);
    Ok(token)
}

/// One request with the session's token. A 401 - a CAE claims challenge or a token the service no
/// longer takes - gets one silent refresh, with the challenge's claims, and one more try; a
/// second 401 means signing in again (spec 9.1). A write the service may have taken is never sent
/// again: it ends `uncertain` (spec 8.5).
pub fn send(session: &mut Session, service: Service, req: &HttpRequest, write: bool) -> Result<http::Response, ModuleError> {
    send_as(session, service, req, if write { Mode::Write } else { Mode::Read })
}

/// A request to the presence service (spec 2026-11-27-set-status, 3.3): every one can be sent
/// again, so 429 and 5xx are retried as for a read, but a `PUT` or `DELETE` whose answer did not
/// arrive may have changed the status. The status is not the account's session: a token the
/// presence service is refused, or refuses, is the platform's error, never a sign-in.
pub fn presence(session: &mut Session, req: &HttpRequest) -> Result<http::Response, ModuleError> {
    let mode = if req.method == "POST" && req.url.contains("/getpresence/") { Mode::Read } else { Mode::Idempotent };
    send_as(session, Service::Presence, req, mode).map_err(|e| match e {
        ModuleError::AuthRequired(_) => ModuleError::Platform("status is not available for this account".to_string()),
        e => e,
    })
}

/// How a request may be repeated and what a missing answer means.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Read,
    /// Never sent again after the service may have taken it.
    Write,
    /// Retried like a read; a missing answer is uncertain, like a write's.
    Idempotent,
}

fn send_as(session: &mut Session, service: Service, req: &HttpRequest, mode: Mode) -> Result<http::Response, ModuleError> {
    let scope = service.scope();
    let redirects = matches!(service, Service::Chat | Service::Presence);
    let first = exchange(req, Some(&token(session, scope)?), redirects, mode)?;
    if first.status != 401 {
        return Ok(first);
    }
    let claims = header(&first.headers, "www-authenticate").and_then(session::challenge_claims);
    let token = renew(session, scope, claims.as_deref())?;
    let second = exchange(req, Some(&token), redirects, mode)?;
    if second.status == 401 {
        return Err(ModuleError::AuthRequired("the service refused a new token".to_string()));
    }
    Ok(second)
}

/// A read from the organization's SharePoint or OneDrive at `origin`, with a token for that
/// origin. A 401 gets one silent refresh, as in [`send`]; a refusal after that, or a 403, is the
/// platform's answer about this transcript, not a sign-in the account needs (spec
/// 2026-10-28-meetings-transcripts, 4.2).
pub fn sharepoint(session: &mut Session, origin: &str, req: &HttpRequest) -> Result<Vec<u8>, ModuleError> {
    let scope = format!("{origin}/.default");
    let mut response = exchange(req, Some(&token(session, &scope)?), false, Mode::Read)?;
    if response.status == 401 {
        let claims = header(&response.headers, "www-authenticate").and_then(session::challenge_claims);
        let token = renew(session, &scope, claims.as_deref())?;
        response = exchange(req, Some(&token), false, Mode::Read)?;
    }
    match response.status {
        401 | 403 => Err(ModuleError::Platform("access to this transcript was refused".to_string())),
        404 => Err(ModuleError::Platform("transcript not found".to_string())),
        _ => ok(response),
    }
}

/// [`send`] for a read: the body of a 2xx answer, any other status an error.
pub fn read(session: &mut Session, service: Service, req: &HttpRequest) -> Result<Vec<u8>, ModuleError> {
    ok(send(session, service, req, false)?)
}

/// The body of a 2xx answer; any other status is the platform's error.
pub fn ok(response: http::Response) -> Result<Vec<u8>, ModuleError> {
    match response.status {
        200..=299 => Ok(response.body),
        403 => Err(ModuleError::Platform("not allowed (HTTP 403)".to_string())),
        404 => Err(ModuleError::Platform("not found (HTTP 404)".to_string())),
        status => Err(ModuleError::Platform(format!("the service answered HTTP {status}"))),
    }
}

pub fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
}

/// One exchange under the chat service's retry policy (docs 8): 429 and 5xx again after the wait,
/// a write only after a 429, which the service did not take. `token` goes as the bearer, if any.
/// `redirects`: follow the chat service's regional redirects, a 404 with `Location` on the same
/// host (docs 3.1).
fn exchange(req: &HttpRequest, token: Option<&str>, redirects: bool, mode: Mode) -> Result<http::Response, ModuleError> {
    let mut url = req.url.clone();
    let (mut attempt, mut hops) = (0u8, 0u8);
    loop {
        // No request starts past the budget, so the last one has the rest of the host's limit.
        // ponytail: one answer slower than that still ends in the host's timeout; the host's read
        // timeout (30 s) is as long as its call limit.
        if !has_time() {
            return Err(ModuleError::Platform("Teams answers too slowly; try again later".to_string()));
        }
        let mut headers = req.headers.clone();
        if let Some(token) = token {
            headers.push(("Authorization".to_string(), format!("Bearer {token}")));
        }
        if BACKGROUND.get() {
            headers.push(("x-ms-request-priority".to_string(), "20".to_string()));
        }
        let request = http::Request { method: req.method.clone(), url: url.clone(), headers, body: req.body.clone() };
        let response = http::fetch(&request).map_err(|e| transport(&e, mode != Mode::Read))?;
        if redirects
            && response.status == 404
            && let Some(location) = header(&response.headers, "location")
        {
            hops += 1;
            if hops > MAX_REDIRECTS {
                return Err(ModuleError::Platform("too many regional redirects".to_string()));
            }
            url = regional(&url, location)?;
            continue;
        }
        let status = response.status;
        // A 5xx may come after the service took the write, whatever its Retry-After says.
        if mode == Mode::Write && (500..=599).contains(&status) {
            return Err(ModuleError::Uncertain(format!("the service failed (HTTP {status})")));
        }
        match retry::decide(status, header(&response.headers, "retry-after"), attempt, now_ms()) {
            Retry::Done => return Ok(response),
            Retry::After(ms) => {
                if !wait(ms) {
                    return Err(ModuleError::Platform(format!("the service asks to wait {} s; try again later", ms.div_ceil(1000))));
                }
                attempt += 1;
            }
            Retry::GiveUp(GiveUpReason::Throttled(secs)) => {
                return Err(ModuleError::Platform(format!("the service asks to wait {secs} s; try again later")));
            }
            Retry::GiveUp(GiveUpReason::Exhausted) => return Err(ModuleError::Platform(format!("the service keeps failing (HTTP {status})"))),
        }
    }
}

/// The target of a regional redirect: https on the host the request went to, or refused - the
/// token never goes anywhere else.
fn regional(current: &str, location: &str) -> Result<String, ModuleError> {
    let refused = || ModuleError::Incompatible("a regional redirect away from the chat service".to_string());
    let base = Url::parse(current).map_err(|_| refused())?;
    let target = base.join(location).map_err(|_| refused())?;
    if target.scheme() != "https" || target.host_str() != base.host_str() || target.port() != base.port() {
        return Err(refused());
    }
    Ok(target.into())
}

/// A failed fetch. A write whose answer did not arrive may have reached the service.
fn transport(e: &http::HttpError, write: bool) -> ModuleError {
    let why = match e {
        http::HttpError::Blocked(why) => format!("request blocked: {why}"),
        http::HttpError::Timeout => "the service did not answer in time".to_string(),
        http::HttpError::TooLarge => "the answer was too large".to_string(),
        http::HttpError::Throttled(secs) => format!("the service asks to wait {secs} s; try again later"),
        http::HttpError::Network(why) => format!("network error: {why}"),
    };
    // Blocked never left; throttled is a 429, a refusal. Any other failure may follow a write the
    // service took.
    match e {
        http::HttpError::Blocked(_) | http::HttpError::Throttled(_) => ModuleError::Platform(why),
        _ if write => ModuleError::Uncertain(why),
        _ => ModuleError::Platform(why),
    }
}
