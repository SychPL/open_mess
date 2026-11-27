//! The presence service (docs/protocols/teams.md 12, "Live results" 23 and 24): the user's forced
//! availability, the status note, the own presence read, and the endpoint of `keep_active` (spec
//! 2026-11-27-set-status). Request builders and the read's decoder; no network and no clock.

use serde_json::{Map, Value, json};
use url::Url;

use crate::http::HttpRequest;
use crate::text::escape_html;
use crate::time;
use crate::{ProtoError, incompatible, parse_json};

/// What the official desktop client calls itself to the presence service.
const USER_AGENT: &str = "Teams-V2-Desktop";
/// The expiry of a note set for good: the client's "never" (`lCt`, 9999-12-31).
const NEVER: &str = "9999-12-31T00:00:00.000Z";
/// Expiries further away than this are "never" when read back.
const FAR_MS: i64 = 100 * 365 * 24 * 60 * 60 * 1000;
/// The longest note open_mess passes on, in characters (spec 3.1).
pub const MAX_NOTE: usize = 280;
/// The longest activity name open_mess passes on.
const MAX_ACTIVITY: usize = 64;

/// A forced availability (docs 12.1). `Offline` is "appear offline".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Availability {
    Available,
    Busy,
    DoNotDisturb,
    BeRightBack,
    Away,
    Offline,
}

impl Availability {
    /// The tool's name of a value; `auto` is no forced availability, handled by the caller.
    pub fn parse(name: &str) -> Option<Availability> {
        Some(match name {
            "available" => Availability::Available,
            "busy" => Availability::Busy,
            "do_not_disturb" => Availability::DoNotDisturb,
            "be_right_back" => Availability::BeRightBack,
            "away" => Availability::Away,
            "offline" => Availability::Offline,
            _ => return None,
        })
    }

    fn service(self) -> &'static str {
        match self {
            Availability::Available => "Available",
            Availability::Busy => "Busy",
            Availability::DoNotDisturb => "DoNotDisturb",
            Availability::BeRightBack => "BeRightBack",
            Availability::Away => "Away",
            Availability::Offline => "Offline",
        }
    }
}

/// Forces `availability` until `until_ms` (for good without it); `None` resets to the automatic
/// status, a `PUT` with no body (docs 12.2).
pub fn set_availability(base: &Url, availability: Option<Availability>, until_ms: Option<i64>, correlation: &str) -> HttpRequest {
    let body = availability.map(|availability| {
        let mut body = Map::new();
        body.insert("availability".into(), json!(availability.service()));
        if availability == Availability::Offline {
            body.insert("activity".into(), json!("OffWork"));
        }
        if let Some(until) = until_ms {
            body.insert("desiredExpirationTime".into(), json!(time::rfc3339_millis(until)));
        }
        Value::Object(body)
    });
    request("PUT", endpoint(base, &["v1", "me", "forceavailability", ""]), body, correlation, None)
}

/// Sets the status note, escaped (the service takes it as HTML, "Live results" 23); an empty
/// message clears it.
pub fn publish_note(base: &Url, message: &str, until_ms: Option<i64>, correlation: &str) -> HttpRequest {
    let body = if message.is_empty() {
        json!({"message": ""})
    } else {
        let expiry = until_ms.map_or_else(|| NEVER.to_string(), time::rfc3339_millis);
        json!({"message": escape_html(message), "expiry": expiry})
    };
    request("PUT", endpoint(base, &["v1", "me", "publishnote"]), Some(body), correlation, None)
}

/// Reads the presence of the user `mri` (`8:orgid:<oid>`).
pub fn get_presence(base: &Url, mri: &str, correlation: &str) -> HttpRequest {
    request("POST", endpoint(base, &["v1", "presence", "getpresence", ""]), Some(json!([{"mri": mri}])), correlation, None)
}

/// Publishes open_mess's own endpoint `id` as active (docs 12.3; `Direct`: no Trouter activity).
pub fn publish_endpoint(base: &Url, id: &str, correlation: &str) -> HttpRequest {
    let body = json!({"id": id, "availability": "Available", "activity": "Available", "activityReporting": "Direct", "deviceType": "Desktop"});
    request("PUT", endpoint(base, &["v1", "me", "endpoints", ""]), Some(body), correlation, Some(id))
}

/// Reports endpoint `id` active.
pub fn heartbeat(base: &Url, id: &str, correlation: &str) -> HttpRequest {
    request("POST", endpoint(base, &["v1", "me", "reportmyactivity", ""]), Some(json!({"endpointId": id, "isActive": true})), correlation, Some(id))
}

/// Removes endpoint `id`.
pub fn delete_endpoint(base: &Url, id: &str, correlation: &str) -> HttpRequest {
    request("DELETE", endpoint(base, &["v1", "me", "endpoints", id]), None, correlation, Some(id))
}

/// `base` with `segments` appended as path segments (an empty last one is the trailing `/` the
/// client sends); ids are percent-encoded, so they can't change the path.
fn endpoint(base: &Url, segments: &[&str]) -> Url {
    let mut url = base.clone();
    // Never fails for https URLs, the only ones `authsvc::decode` accepts.
    if let Ok(mut path) = url.path_segments_mut() {
        path.pop_if_empty().extend(segments);
    }
    url
}

fn request(method: &str, url: Url, body: Option<Value>, correlation: &str, endpoint_id: Option<&str>) -> HttpRequest {
    let mut headers = vec![
        ("BehaviorOverride".to_string(), "redirectAs404".to_string()),
        ("Content-Type".to_string(), "application/json".to_string()),
        ("x-ms-client-user-agent".to_string(), USER_AGENT.to_string()),
        ("x-ms-correlation-id".to_string(), correlation.to_string()),
    ];
    if let Some(id) = endpoint_id {
        headers.push(("x-ms-endpoint-id".to_string(), id.to_string()));
    }
    HttpRequest { method: method.to_string(), url: url.to_string(), headers, body: body.map(|b| b.to_string().into_bytes()).unwrap_or_default() }
}

/// The user's status as `get_status` returns it (spec 3.1), less what the core adds.
#[derive(Debug, PartialEq, Eq)]
pub struct Presence {
    /// A `set_status` value or `unknown`.
    pub availability: &'static str,
    /// The service's activity name, cut to identifier characters.
    pub activity: Option<String>,
    pub message: Option<String>,
    pub message_until_ms: Option<i64>,
    pub forced: bool,
    pub until_ms: Option<i64>,
}

impl Presence {
    pub fn to_json(&self) -> Value {
        let mut out = Map::new();
        out.insert("availability".into(), json!(self.availability));
        out.insert("forced".into(), json!(self.forced));
        if let Some(activity) = &self.activity {
            out.insert("activity".into(), json!(activity));
        }
        if let Some(message) = &self.message {
            out.insert("message".into(), json!(message));
        }
        if let Some(until) = self.message_until_ms {
            out.insert("message_until".into(), json!(time::rfc3339(until)));
        }
        if let Some(until) = self.until_ms {
            out.insert("until".into(), json!(time::rfc3339(until)));
        }
        Value::Object(out)
    }
}

/// Decodes the answer to [`get_presence`] for `mri`: an array whose entry for `mri` has status
/// `20000` and a `presence` object. A note past its expiry, or empty, is no note.
pub fn decode(body: &[u8], mri: &str, now_ms: i64) -> Result<Presence, ProtoError> {
    let v = parse_json(body)?;
    let entry = v.as_array().and_then(|items| items.iter().find(|item| item.get("mri").and_then(Value::as_str) == Some(mri)));
    let entry = entry.ok_or_else(|| incompatible("[].mri"))?;
    if entry.get("status").and_then(Value::as_i64) != Some(20_000) {
        return Err(incompatible("[].status"));
    }
    let presence = entry.get("presence").filter(|p| p.is_object()).ok_or_else(|| incompatible("[].presence"))?;
    let text = |v: &Value, key: &str| v.get(key).and_then(Value::as_str).map(str::to_string);
    let expiry = |v: &Value| text(v, "expiry").and_then(|e| time::rfc3339_ms(&e)).filter(|ms| *ms < now_ms.saturating_add(FAR_MS));
    let activity = text(presence, "activity")
        .map(|a| a.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '_').take(MAX_ACTIVITY).collect::<String>())
        .filter(|a| !a.is_empty());
    let forced = presence.get("forcedAvailability").filter(|f| f.is_object());
    let note = presence.get("note").filter(|n| n.is_object());
    let note_until = note.and_then(expiry);
    let message = note
        .and_then(|n| text(n, "message"))
        .filter(|_| note_until.is_none_or(|until| until > now_ms))
        .map(|m| crate::text::html_to_markdown(&m).chars().take(MAX_NOTE).collect::<String>())
        .filter(|m| !m.trim().is_empty());
    Ok(Presence {
        availability: availability(text(presence, "availability").as_deref()),
        activity,
        message_until_ms: note_until.filter(|_| message.is_some()),
        message,
        forced: forced.is_some(),
        until_ms: forced.and_then(expiry),
    })
}

fn availability(service: Option<&str>) -> &'static str {
    match service {
        Some("Available" | "AvailableIdle") => "available",
        Some("Busy" | "BusyIdle") => "busy",
        Some("DoNotDisturb") => "do_not_disturb",
        Some("BeRightBack") => "be_right_back",
        Some("Away") => "away",
        Some("Offline") => "offline",
        _ => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000_000;
    const MRI: &str = "8:orgid:00000000-0000-4000-8000-000000000001";
    const READ: &[u8] = include_bytes!("../tests/fixtures/presence_forced.json");

    fn base() -> Url {
        Url::parse("https://presence.teams.microsoft.com").unwrap()
    }

    fn body(r: &HttpRequest) -> Value {
        serde_json::from_slice(&r.body).unwrap()
    }

    fn header<'a>(r: &'a HttpRequest, name: &str) -> Option<&'a str> {
        r.headers.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }

    #[test]
    fn each_value_forces_its_availability() {
        for (name, service) in [
            ("available", "Available"),
            ("busy", "Busy"),
            ("do_not_disturb", "DoNotDisturb"),
            ("be_right_back", "BeRightBack"),
            ("away", "Away"),
            ("offline", "Offline"),
        ] {
            let r = set_availability(&base(), Availability::parse(name), Some(NOW + 600_000), "c");
            assert_eq!((r.method.as_str(), r.url.as_str()), ("PUT", "https://presence.teams.microsoft.com/v1/me/forceavailability/"));
            let b = body(&r);
            assert_eq!(b["availability"], service);
            assert_eq!(b["desiredExpirationTime"], "2027-01-15T08:10:00.000Z");
            assert_eq!(b.get("activity").is_some(), name == "offline", "{name}");
            assert_eq!(header(&r, "x-ms-client-user-agent"), Some("Teams-V2-Desktop"));
            assert_eq!(header(&r, "x-ms-correlation-id"), Some("c"));
            assert_eq!(header(&r, "x-ms-endpoint-id"), None);
        }
        assert_eq!(body(&set_availability(&base(), Availability::parse("offline"), None, "c"))["activity"], "OffWork");
        assert!(set_availability(&base(), Availability::parse("busy"), None, "c").body.ends_with(br#""Busy"}"#));
        assert_eq!(Availability::parse("auto"), None);
    }

    #[test]
    fn auto_is_a_put_without_a_body() {
        let r = set_availability(&base(), None, Some(NOW), "c");
        assert_eq!(r.method, "PUT");
        assert!(r.body.is_empty());
    }

    #[test]
    fn note_is_escaped_and_empty_clears_it() {
        let r = publish_note(&base(), "<b>away</b> & back", Some(NOW), "c");
        assert_eq!(r.url, "https://presence.teams.microsoft.com/v1/me/publishnote");
        assert_eq!(body(&r), json!({"message": "&lt;b&gt;away&lt;/b&gt; &amp; back", "expiry": "2027-01-15T08:00:00.000Z"}));
        assert_eq!(body(&publish_note(&base(), "hi", None, "c"))["expiry"], NEVER);
        assert_eq!(body(&publish_note(&base(), "", Some(NOW), "c")), json!({"message": ""}));
    }

    #[test]
    fn endpoint_requests_carry_the_own_id() {
        let id = "11111111-2222-4333-8444-555555555555";
        let r = publish_endpoint(&base(), id, "c");
        assert_eq!((r.method.as_str(), r.url.as_str()), ("PUT", "https://presence.teams.microsoft.com/v1/me/endpoints/"));
        assert_eq!(body(&r)["activityReporting"], "Direct");
        assert_eq!(header(&r, "x-ms-endpoint-id"), Some(id));
        let r = heartbeat(&base(), id, "c");
        assert_eq!((r.method.as_str(), r.url.as_str()), ("POST", "https://presence.teams.microsoft.com/v1/me/reportmyactivity/"));
        assert_eq!(body(&r), json!({"endpointId": id, "isActive": true}));
        let r = delete_endpoint(&base(), "a/../b?c", "c");
        assert_eq!((r.method.as_str(), r.url.as_str()), ("DELETE", "https://presence.teams.microsoft.com/v1/me/endpoints/a%2F..%2Fb%3Fc"));
        assert!(r.body.is_empty());
    }

    #[test]
    fn read_asks_for_the_own_mri() {
        let r = get_presence(&base(), MRI, "c");
        assert_eq!((r.method.as_str(), r.url.as_str()), ("POST", "https://presence.teams.microsoft.com/v1/presence/getpresence/"));
        assert_eq!(body(&r), json!([{"mri": MRI}]));
    }

    #[test]
    fn decodes_a_forced_status_and_its_note() {
        let p = decode(READ, MRI, NOW).unwrap();
        assert_eq!(
            p,
            Presence {
                availability: "busy",
                activity: Some("Busy".into()),
                message: Some("Back at <3 & later".into()),
                message_until_ms: Some(NOW + 540_000),
                forced: true,
                until_ms: Some(NOW + 540_000),
            }
        );
        let j = p.to_json();
        assert_eq!(j["until"], "2027-01-15T08:09:00Z");
    }

    #[test]
    fn automatic_status_and_cleared_or_old_notes() {
        let read = |presence: Value| decode(json!([{"mri": MRI, "status": 20000, "presence": presence}]).to_string().as_bytes(), MRI, NOW).unwrap();
        let p = read(json!({"availability": "AvailableIdle", "activity": "Inactive", "note": {"message": "", "expiry": "9999-12-31T00:00:00Z"}}));
        assert_eq!((p.availability, p.forced, p.until_ms, p.message), ("available", false, None, None));
        let p = read(json!({"availability": "Away", "note": {"message": "old", "expiry": "2027-01-15T07:00:00Z"}}));
        assert_eq!((p.availability, p.message, p.message_until_ms), ("away", None, None));
        let p = read(json!({"availability": "Busy", "note": {"message": "kept", "expiry": "9999-12-31T00:00:00Z"}}));
        assert_eq!((p.message.as_deref(), p.message_until_ms), (Some("kept"), None));
        let p = read(json!({"availability": "Busy", "forcedAvailability": {"availability": "Busy", "expiry": "9999-12-31T00:00:00Z"}}));
        assert_eq!((p.forced, p.until_ms), (true, None));
        let p = read(json!({"availability": "Focusing", "activity": "In<a>\u{202e}Meeting!".repeat(20)}));
        assert_eq!(p.availability, "unknown");
        assert_eq!(p.activity.as_deref().map(str::len), Some(64));
        assert!(p.activity.unwrap().chars().all(|c| c.is_ascii_alphanumeric()));
        let p = read(json!({"note": {"message": "x".repeat(400)}}));
        assert_eq!(p.message.map(|m| m.chars().count()), Some(MAX_NOTE));
    }

    #[test]
    fn other_answers_are_incompatible() {
        let other = json!([{"mri": "8:orgid:other", "status": 20000, "presence": {}}]).to_string();
        let pending = json!([{"mri": MRI, "status": 20200, "presence": {}}]).to_string();
        let no_presence = json!([{"mri": MRI, "status": 20000}]).to_string();
        for body in [other.as_bytes(), pending.as_bytes(), no_presence.as_bytes(), b"[]", b"{}", b"not json", b""] {
            assert!(matches!(decode(body, MRI, NOW), Err(ProtoError::Incompatible(_))), "{}", String::from_utf8_lossy(body));
        }
    }
}
