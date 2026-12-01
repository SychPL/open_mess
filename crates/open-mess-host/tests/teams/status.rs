//! `get_status` and `set_status` of the Teams module against the fake presence service (spec
//! 2026-11-27-set-status, 3.3 and 3.4; docs/protocols/teams.md 12).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use open_mess_host::{HostEvent, ModuleError, SessionState};
use serde_json::{Value, json};

use super::fake::{ME, Reply, Seen};
use super::{Teams, module_error};

const PRESENCE_HOST: &str = "presence.teams.microsoft.com";
const PRESENCE_AUDIENCE: &str = "https://presence.teams.microsoft.com";

fn presence(teams: &Teams) -> Vec<Seen> {
    teams.fake.seen().into_iter().filter(|s| s.host.starts_with(PRESENCE_HOST)).collect()
}

fn in_minutes(minutes: i64) -> String {
    (chrono::Utc::now() + chrono::TimeDelta::minutes(minutes)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

#[tokio::test]
async fn set_status_forces_the_availability_then_the_note() {
    let teams = Teams::signed_in().await;
    teams.fake.on(|s| s.host.starts_with(PRESENCE_HOST).then(|| Reply::status(200)));
    let until = in_minutes(30);
    teams.call("set_status", json!({"availability": "busy", "message": "<b>Back</b> & soon", "until": until})).await.unwrap();
    let seen = presence(&teams);
    assert_eq!(
        seen.iter().map(|s| (s.method.as_str(), s.path.as_str())).collect::<Vec<_>>(),
        [("PUT", "/v1/me/forceavailability/"), ("PUT", "/v1/me/publishnote")]
    );
    assert_eq!(seen[0].json(), json!({"availability": "Busy", "desiredExpirationTime": until}));
    assert_eq!(seen[1].json(), json!({"message": "&lt;b&gt;Back&lt;/b&gt; &amp; soon", "expiry": until}));
    for s in &seen {
        assert_eq!(s.audience().as_deref(), Some(PRESENCE_AUDIENCE));
        assert_eq!(s.header("x-ms-client-user-agent"), Some("Teams-V2-Desktop"));
        assert!(s.header("x-ms-endpoint-id").is_none());
    }
    // auto: a PUT without a body; offline: appear offline.
    teams.call("set_status", json!({"availability": "auto"})).await.unwrap();
    teams.call("set_status", json!({"availability": "offline"})).await.unwrap();
    let seen = presence(&teams);
    assert!(seen[2].body.is_empty());
    assert_eq!(seen[3].json(), json!({"availability": "Offline", "activity": "OffWork"}));
    // Nothing of keep_active went out.
    assert!(seen.iter().all(|s| !s.path.contains("endpoints") && !s.path.contains("reportmyactivity")));
}

#[tokio::test]
async fn a_failed_status_is_retried_and_a_failed_note_after_it_is_uncertain() {
    let teams = Teams::signed_in().await;
    let tries = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&tries);
    teams.fake.on(move |s| {
        if !s.host.starts_with(PRESENCE_HOST) {
            return None;
        }
        Some(match s.path.as_str() {
            "/v1/me/forceavailability/" if counted.fetch_add(1, Ordering::SeqCst) == 0 => Reply::status(503),
            "/v1/me/publishnote" => Reply::status(403),
            _ => Reply::status(200),
        })
    });
    teams.call("set_status", json!({"availability": "busy"})).await.unwrap();
    assert_eq!(tries.load(Ordering::SeqCst), 2);
    match module_error(teams.call("set_status", json!({"availability": "away", "message": "lunch"})).await) {
        ModuleError::Uncertain(why) => assert!(why.contains("availability changed"), "{why}"),
        other => panic!("{other:?}"),
    }
    // A note alone that fails is the platform's error, nothing uncertain.
    assert!(matches!(module_error(teams.call("set_status", json!({"message": "lunch"})).await), ModuleError::Platform(_)));
}

#[tokio::test]
async fn get_status_reads_the_own_presence() {
    let teams = Teams::signed_in().await;
    let until = in_minutes(9);
    let answer = json!([{
        "mri": ME,
        "status": 20000,
        "presence": {
            "availability": "Busy",
            "activity": "Busy",
            "forcedAvailability": {"availability": "Busy", "activity": "Busy", "expiry": until},
            "note": {"message": "Back at 3", "expiry": until},
        },
    }]);
    teams.fake.on(move |s| (s.host.starts_with(PRESENCE_HOST) && s.path == "/v1/presence/getpresence/").then(|| Reply::json(answer.clone())));
    let status = teams.call("get_status", json!({})).await.unwrap();
    assert_eq!(status["availability"], "busy");
    assert_eq!(status["forced"], true);
    assert_eq!(status["message"], "Back at 3");
    assert!(status["until"].is_string() && status["message_until"].is_string());
    assert_eq!(presence(&teams)[0].json(), json!([{"mri": ME}]));
}

#[tokio::test]
async fn a_refused_presence_token_is_not_a_lost_sign_in() {
    let mut teams = Teams::signed_in().await;
    teams.fake.on(|s| s.host.starts_with(PRESENCE_HOST).then(|| Reply::status(401)));
    match module_error(teams.call("get_status", json!({})).await) {
        ModuleError::Platform(why) => assert_eq!(why, "status is not available for this account"),
        other => panic!("{other:?}"),
    }
    assert!(matches!(module_error(teams.call("set_status", json!({"availability": "busy"})).await), ModuleError::Platform(_)));
    while let Ok(event) = teams.events.try_recv() {
        assert!(!matches!(event, HostEvent::Session { state: SessionState::AuthRequired, .. }), "{event:?}");
    }
    // The chat session goes on.
    teams.fake.on(super::conversations_page(Vec::new()));
    teams.call("list_conversations", json!({})).await.unwrap();
}

#[tokio::test]
async fn keep_active_publishes_once_and_beats() {
    let teams = Teams::signed_in().await;
    let beats = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&beats);
    teams.fake.on(move |s| {
        if !s.host.starts_with(PRESENCE_HOST) {
            return None;
        }
        Some(match (s.method.as_str(), s.path.as_str()) {
            ("PUT", "/v1/me/endpoints/") => Reply::status(201),
            // The third beat finds the endpoint gone.
            ("POST", "/v1/me/reportmyactivity/") if counted.fetch_add(1, Ordering::SeqCst) == 2 => Reply::status(404),
            _ => Reply::status(200),
        })
    });
    for _ in 0..3 {
        teams.call("set_status", json!({"keep_active": true})).await.unwrap();
    }
    let seen = presence(&teams);
    let calls: Vec<(&str, &str)> = seen.iter().map(|s| (s.method.as_str(), s.path.as_str())).collect();
    assert_eq!(
        calls,
        [
            ("PUT", "/v1/me/endpoints/"),
            ("POST", "/v1/me/reportmyactivity/"),
            ("POST", "/v1/me/reportmyactivity/"),
            ("POST", "/v1/me/reportmyactivity/"),
            ("PUT", "/v1/me/endpoints/"),
            ("POST", "/v1/me/reportmyactivity/"),
        ]
    );
    let id = seen[0].json()["id"].as_str().unwrap().to_string();
    assert_eq!(id.len(), 36);
    assert_eq!(
        seen[0].json(),
        json!({"id": id, "availability": "Available", "activity": "Available", "activityReporting": "Direct", "deviceType": "Desktop"})
    );
    assert!(seen.iter().all(|s| s.header("x-ms-endpoint-id") == Some(id.as_str())));
    assert_eq!(seen[1].json(), json!({"endpointId": id, "isActive": true}));
    // Off: the endpoint deleted, with the same id.
    teams.call("set_status", json!({"keep_active": false})).await.unwrap();
    let last = presence(&teams).pop().unwrap();
    assert_eq!((last.method.as_str(), last.path), ("DELETE", format!("/v1/me/endpoints/{id}")));
    // Signing out removes it again and forgets the id; ending the sessions does nothing.
    teams.module.end_sessions(super::fake::ME_OID).await.unwrap();
    assert_eq!(presence(&teams).len(), 7);
    teams.module.sign_out(super::fake::ME_OID).await.unwrap();
    let last = presence(&teams).pop().unwrap();
    assert_eq!((last.method.as_str(), last.path), ("DELETE", format!("/v1/me/endpoints/{id}")));
}

#[tokio::test]
async fn keep_active_does_not_beat_when_publishing_fails() {
    let teams = Teams::signed_in().await;
    teams.fake.on(|s| s.host.starts_with(PRESENCE_HOST).then(|| Reply::status(403)));
    assert!(matches!(module_error(teams.call("set_status", json!({"keep_active": true})).await), ModuleError::Platform(_)));
    let seen: Vec<Value> = presence(&teams).iter().map(|s| json!([s.method, s.path])).collect();
    assert_eq!(seen, [json!(["PUT", "/v1/me/endpoints/"])]);
    assert!(matches!(
        module_error(teams.call("set_status", json!({"keep_active": true, "availability": "busy"})).await),
        ModuleError::InvalidArgs(_)
    ));
}
