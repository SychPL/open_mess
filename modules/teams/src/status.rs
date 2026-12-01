//! The shared tools `get_status` and `set_status` on Teams (spec 2026-11-27-set-status, 3.3 and
//! 3.4): the presence service through `api::presence`. The core validated the arguments; they are
//! checked again here, because an approved action's arguments come back from the core's store.

use std::cell::RefCell;
use std::collections::HashSet;

use serde_json::{Value, json};
use url::Url;

use crate::api;
use crate::component::bindings::open_mess::module::storage;
use crate::component::bindings::open_mess::module::types::ModuleError;
use crate::presence::{self, Availability};
use crate::session::Session;
use crate::time;

/// How far ahead `until` may be: 31 days (spec 3.1).
const MAX_AHEAD_MS: i64 = 31 * 24 * 60 * 60 * 1000;

thread_local! {
    /// Accounts whose endpoint this instance has published; a new instance publishes it again.
    static PUBLISHED: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
}

/// The storage key of the account's own presence endpoint id.
fn endpoint_key(account: &str) -> String {
    format!("presence-endpoint:{account}")
}

fn base(session: &Session) -> Result<Url, ModuleError> {
    session.directory.presence.clone().ok_or_else(|| ModuleError::NotSupported("Teams gave no presence service for this account".to_string()))
}

fn mri(session: &Session) -> String {
    format!("8:orgid:{}", session.account)
}

fn invalid(why: &str) -> ModuleError {
    ModuleError::InvalidArgs(why.to_string())
}

pub fn get_status(session: &mut Session, _args: &Value) -> Result<Value, ModuleError> {
    let request = presence::get_presence(&base(session)?, &mri(session), &api::uuid());
    let body = api::ok(api::presence(session, &request)?)?;
    let me = mri(session);
    Ok(presence::decode(&body, &me, api::now_ms()).map_err(api::proto)?.to_json())
}

pub fn set_status(session: &mut Session, args: &Value) -> Result<Value, ModuleError> {
    let now = api::now_ms();
    let text = |key: &str| args.get(key).and_then(Value::as_str);
    let until = match text("until") {
        None => None,
        Some(until) => {
            let ms = time::rfc3339_ms(until).ok_or_else(|| invalid("until must be an RFC 3339 time"))?;
            if ms <= now || ms > now.saturating_add(MAX_AHEAD_MS) {
                return Err(invalid("until must be in the next 31 days"));
            }
            Some(ms)
        }
    };
    if let Some(keep) = args.get("keep_active") {
        if text("availability").is_some() || text("message").is_some() {
            return Err(invalid("keep_active goes alone, without availability or message"));
        }
        return match keep.as_bool() {
            Some(true) => keep_active(session).map(|()| json!({})),
            Some(false) => {
                stop(session);
                Ok(json!({}))
            }
            None => Err(invalid("keep_active must be true or false")),
        };
    }
    let availability = match text("availability") {
        None => None,
        Some("auto") => Some(None),
        Some(name) => Some(Some(Availability::parse(name).ok_or_else(|| invalid("unknown availability"))?)),
    };
    let message = text("message");
    if let Some(message) = message
        && (message.chars().count() > presence::MAX_NOTE || message.chars().any(char::is_control))
    {
        return Err(invalid("message must be one line of at most 280 characters"));
    }
    if availability.is_none() && message.is_none() {
        return Err(invalid("give availability, message or keep_active"));
    }
    let base = base(session)?;
    if let Some(availability) = availability {
        let request = presence::set_availability(&base, availability, until.filter(|_| availability.is_some()), &api::uuid());
        api::ok(api::presence(session, &request)?)?;
    }
    if let Some(message) = message {
        let request = presence::publish_note(&base, message, until, &api::uuid());
        let sent = api::presence(session, &request).and_then(api::ok);
        match sent {
            Err(e) if availability.is_some() => {
                let why = match e {
                    ModuleError::Uncertain(_) => "the status note may not have changed",
                    _ => "the status note did not change",
                };
                return Err(ModuleError::Uncertain(format!("the availability changed, but {why}")));
            }
            sent => {
                sent?;
            }
        }
    }
    Ok(json!({}))
}

/// One beat of `keep_active` (spec 3.4): the endpoint published if this instance has not yet, then
/// a heartbeat; a 404 to it (the endpoint gone) publishes it once more.
fn keep_active(session: &mut Session) -> Result<(), ModuleError> {
    let base = base(session)?;
    let account = session.account.clone();
    let id = endpoint_id(&account)?;
    let published = PUBLISHED.with(|p| p.borrow().contains(&account));
    if !published {
        publish(session, &base, &id)?;
    }
    let beat = api::presence(session, &presence::heartbeat(&base, &id, &api::uuid()))?;
    if beat.status == 404 {
        publish(session, &base, &id)?;
        api::ok(api::presence(session, &presence::heartbeat(&base, &id, &api::uuid()))?)?;
    } else {
        api::ok(beat)?;
    }
    Ok(())
}

fn publish(session: &mut Session, base: &Url, id: &str) -> Result<(), ModuleError> {
    let account = session.account.clone();
    PUBLISHED.with(|p| p.borrow_mut().remove(&account));
    api::ok(api::presence(session, &presence::publish_endpoint(base, id, &api::uuid()))?)?;
    PUBLISHED.with(|p| p.borrow_mut().insert(account));
    Ok(())
}

/// The account's own endpoint id: stored, or a new UUID v4 kept from now on.
fn endpoint_id(account: &str) -> Result<String, ModuleError> {
    let key = endpoint_key(account);
    if let Some(id) = storage::get(&key).and_then(|bytes| String::from_utf8(bytes).ok()).filter(|id| id.len() == 36) {
        return Ok(id);
    }
    let id = api::uuid();
    storage::set(&key, id.as_bytes()).map_err(|_| ModuleError::Platform("cannot keep the presence endpoint id".to_string()))?;
    Ok(id)
}

/// Removes the account's endpoint, best effort: one without heartbeats expires on its own.
fn stop(session: &mut Session) {
    let account = session.account.clone();
    PUBLISHED.with(|p| p.borrow_mut().remove(&account));
    let Some(id) = storage::get(&endpoint_key(&account)).and_then(|bytes| String::from_utf8(bytes).ok()) else { return };
    let Ok(base) = base(session) else { return };
    if api::presence(session, &presence::delete_endpoint(&base, &id, &api::uuid())).and_then(api::ok).is_err() {
        crate::component::bindings::open_mess::module::host::log(1, "removing the presence endpoint failed");
    }
}

/// On sign-out: the endpoint removed, if the account has one, and its id forgotten.
pub fn sign_out(account: &str) {
    if storage::get(&endpoint_key(account)).is_some() {
        let _ = api::with_session(account, |session| {
            stop(session);
            Ok(())
        });
        storage::delete(&endpoint_key(account));
    }
}
