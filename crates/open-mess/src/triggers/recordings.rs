//! Which finished call recordings a `recording` rule still has to deliver, and what it delivers
//! (spec 2026-11-27-recording-trigger, 5.1-5.4). Pure decisions and small store functions; the
//! sweep that calls them lives in the engine.

use std::collections::HashSet;

use serde_json::{Value, json};

use super::rules::{Condition, Rule};
use crate::pending;
use crate::permissions::LOCAL;
use crate::recording::{Entry, Meta, Reason, Source, State};
use crate::store::Store;

/// A recording is tried for this long after it ended (5.3).
pub const TRY_FOR_MS: u64 = 7 * 24 * 60 * 60 * 1000;
/// Handled rows are kept longer than [`TRY_FOR_MS`], so a recording is never delivered twice.
const KEEP_MARKS_MS: u64 = 8 * 24 * 60 * 60 * 1000;
/// The most recordings `overlapping` names.
const MAX_OVERLAPPING: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // used by the sweep (next commit)
pub(crate) enum Ready {
    No,
    /// A finished recording shorter than the rule's `min_minutes`: handled, not delivered.
    TooShort,
    Yes,
}

/// Whether `rule` has to deliver `entry` now (5.1-5.3). Whether it was delivered already is the
/// caller's business ([`handled`]), not the clock's.
#[allow(dead_code)] // used by the sweep (next commit)
pub(crate) fn ready(rule: &Rule, entry: &Entry, now_ms: u64) -> Ready {
    let Condition::Recording { min_minutes, failed, since_ms } = &rule.condition else { return Ready::No };
    let meta = &entry.meta;
    let own = if rule.account == LOCAL {
        meta.source == Source::Audio
    } else {
        meta.source == Source::Captions && meta.account.as_deref() == Some(rule.account.as_str())
    };
    let Some(end_ms) = meta.end_ms else { return Ready::No };
    if !own || end_ms < *since_ms || end_ms.saturating_add(TRY_FOR_MS) <= now_ms {
        return Ready::No;
    }
    match meta.state {
        State::Done => {
            let read_to = meta.read_ms.map_or(end_ms, |read| read.min(end_ms));
            if read_to.saturating_sub(meta.start_ms) < u64::from(*min_minutes) * 60_000 { Ready::TooShort } else { Ready::Yes }
        }
        State::Failed if *failed && meta.source == Source::Captions && meta.reason != Some(Reason::Damaged) => Ready::Yes,
        _ => Ready::No,
    }
}

/// What a `recording` rule delivers for `entry` (5.4): metadata only, no text of the call.
/// `all` is the whole archive and `readable` the agent's right to read one of its recordings.
#[allow(dead_code)] // used by the sweep (next commit)
pub(crate) fn payload(rule: &str, entry: &Entry, all: &[Entry], readable: &dyn Fn(&Meta) -> bool) -> Value {
    let time = |ms: u64| pending::time(i64::try_from(ms).unwrap_or(i64::MAX));
    let meta = &entry.meta;
    let mut overlapping: Vec<&Entry> = all
        .iter()
        .filter(|other| {
            let m = &other.meta;
            let finished = m.state == State::Done || (m.state == State::Failed && m.source == Source::Captions);
            m.source != meta.source
                && finished
                && matches!((m.end_ms, meta.end_ms), (Some(other_end), Some(end)) if m.start_ms <= end && meta.start_ms <= other_end)
                && readable(m)
        })
        .collect();
    overlapping.sort_by(|a, b| b.meta.start_ms.cmp(&a.meta.start_ms).then_with(|| a.id.cmp(&b.id)));
    let overlapping: Vec<&str> = overlapping.iter().take(MAX_OVERLAPPING).map(|other| other.id.as_str()).collect();
    json!({
        "rule": rule,
        "kind": "recording",
        "recording": entry.id,
        "source": match meta.source { Source::Audio => "audio", Source::Captions => "captions" },
        "state": meta.state.name(),
        "reason": meta.reason,
        "account": meta.account,
        "conversation": meta.conversation,
        "threads": meta.threads,
        "start": time(meta.start_ms),
        "end": meta.end_ms.map(time),
        "coverage": meta.coverage,
        "gaps": meta.gaps.unwrap_or(0),
        "cues": meta.cues.unwrap_or(0),
        "continues": meta.continues,
        "overlapping": overlapping,
    })
}

/// The (recording, state) pairs `rule` has handled.
#[allow(dead_code)] // used by the sweep (next commit)
pub(crate) fn handled(store: &Store, rule: &str) -> Result<HashSet<(String, String)>, rusqlite::Error> {
    let conn = store.conn();
    let mut statement = conn.prepare("SELECT recording, state FROM trigger_recordings WHERE rule = ?1")?;
    statement.query_map([rule], |row| Ok((row.get(0)?, row.get(1)?)))?.collect()
}

/// Keeps `recording` in `state` as handled by `rule`; marking twice is fine.
#[allow(dead_code)] // used by the sweep (next commit)
pub(crate) fn mark(store: &Store, rule: &str, recording: &str, state: State, now_ms: u64) -> Result<(), rusqlite::Error> {
    store.conn().execute(
        "INSERT OR REPLACE INTO trigger_recordings (rule, recording, state, at_ms) VALUES (?1, ?2, ?3, ?4)",
        rusqlite::params![rule, recording, state.name(), i64::try_from(now_ms).unwrap_or(i64::MAX)],
    )?;
    Ok(())
}

/// Forgets the handled recordings older than [`KEEP_MARKS_MS`].
#[allow(dead_code)] // used by the sweep (next commit)
pub(crate) fn forget_old(store: &Store, now_ms: u64) -> Result<(), rusqlite::Error> {
    let cutoff = i64::try_from(now_ms.saturating_sub(KEEP_MARKS_MS)).unwrap_or(i64::MAX);
    store.conn().execute("DELETE FROM trigger_recordings WHERE at_ms < ?1", [cutoff])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recording::{Meta, Reason, Source, State};
    use crate::store::Store;
    use crate::triggers::rules::{Action, Condition, Rule};

    const NOW: u64 = 10_000_000_000;
    const MIN: u64 = 60_000;

    fn rule(account: &str, min_minutes: u8, failed: bool, since_ms: u64) -> Rule {
        Rule::new("r", account, Condition::Recording { min_minutes, failed, since_ms }, Action::Channel { fallback_spawn: None })
    }

    fn entry(id: &str, source: Source, state: State, start_ms: u64, end_ms: Option<u64>) -> Entry {
        let account = (source == Source::Captions).then(|| "teams:a".to_string());
        Entry { id: id.into(), meta: Meta { state, start_ms, end_ms, source, account, ..Meta::default() } }
    }

    fn done(source: Source) -> Entry {
        entry("e", source, State::Done, NOW - 10 * MIN, Some(NOW - 5 * MIN))
    }

    fn in_state(state: State) -> Entry {
        let mut e = done(Source::Captions);
        e.meta.state = state;
        e
    }

    fn failed(source: Source, reason: Option<Reason>) -> Entry {
        let mut e = in_state(State::Failed);
        e.meta.source = source;
        e.meta.reason = reason;
        e
    }

    #[test]
    fn only_ready_recordings_of_the_rules_account() {
        let platform = rule("teams:a", 1, false, 0);
        let platform_failed = rule("teams:a", 1, true, 0);
        let local = rule(crate::permissions::LOCAL, 1, true, 0);
        let since = rule("teams:a", 1, false, NOW - 4 * MIN);
        let not_recording = Rule::new("r", "teams:a", Condition::Direct, Action::Channel { fallback_spawn: None });
        let mut other_account = done(Source::Captions);
        other_account.meta.account = Some("teams:b".into());
        let mut no_end = done(Source::Captions);
        no_end.meta.end_ms = None;
        let mut old = done(Source::Captions);
        old.meta.end_ms = Some(NOW - TRY_FOR_MS);
        let cases: Vec<(&str, &Rule, Entry, Ready)> = vec![
            ("done captions", &platform, done(Source::Captions), Ready::Yes),
            ("done audio, local", &local, done(Source::Audio), Ready::Yes),
            ("audio for a platform rule", &platform, done(Source::Audio), Ready::No),
            ("captions for a local rule", &local, done(Source::Captions), Ready::No),
            ("other account", &platform, other_account, Ready::No),
            ("recording", &platform, in_state(State::Recording), Ready::No),
            ("waiting", &platform, in_state(State::Waiting), Ready::No),
            ("transcribing", &platform, in_state(State::Transcribing), Ready::No),
            ("done without an end", &platform, no_end, Ready::No),
            ("failed, rule without failed", &platform, failed(Source::Captions, Some(Reason::Failed)), Ready::No),
            ("failed captions", &platform_failed, failed(Source::Captions, Some(Reason::Failed)), Ready::Yes),
            ("failed captions without a reason", &platform_failed, failed(Source::Captions, None), Ready::Yes),
            ("damaged", &platform_failed, failed(Source::Captions, Some(Reason::Damaged)), Ready::No),
            ("failed audio, local", &local, failed(Source::Audio, Some(Reason::Failed)), Ready::No),
            ("older than the try window", &platform, old, Ready::No),
            ("ended before the rule", &since, done(Source::Captions), Ready::No),
            ("not a recording rule", &not_recording, done(Source::Captions), Ready::No),
        ];
        for (name, rule, entry, expected) in cases {
            assert_eq!(ready(rule, &entry, NOW), expected, "{name}");
        }
    }

    #[test]
    fn length_counts_to_the_last_read() {
        let mut e = entry("e", Source::Captions, State::Done, 0, Some(3_600_000));
        e.meta.read_ms = Some(30_000);
        let r = rule("teams:a", 1, false, 0);
        assert_eq!(ready(&r, &e, 3_600_000), Ready::TooShort);
        e.meta.read_ms = Some(90_000);
        assert_eq!(ready(&r, &e, 3_600_000), Ready::Yes);
        let instant = entry("e", Source::Captions, State::Done, 5, Some(5));
        assert_eq!(ready(&rule("teams:a", 0, false, 0), &instant, 5), Ready::Yes);
    }

    #[test]
    fn a_clock_that_went_back_fires_nothing_twice() {
        let r = rule("teams:a", 1, false, 0);
        let e = done(Source::Captions);
        assert_eq!(ready(&r, &e, 1_000), Ready::Yes);
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.sqlite3")).unwrap();
        mark(&store, "r", "e", State::Done, 1_000).unwrap();
        assert!(handled(&store, "r").unwrap().contains(&("e".to_string(), "done".to_string())));
    }

    #[test]
    fn the_payload_is_metadata_only() {
        let mut e = done(Source::Audio);
        e.id = "a1".into();
        let json = payload("r", &e, &[], &|_| true);
        assert_eq!((json["kind"].as_str(), json["source"].as_str(), json["state"].as_str()), (Some("recording"), Some("audio"), Some("done")));
        assert!(json["account"].is_null() && json["conversation"].is_null() && json["reason"].is_null());
        assert_eq!(json["overlapping"], serde_json::json!([]));
        let mut c = failed(Source::Captions, Some(Reason::CaptureFailed));
        c.id = "c1".into();
        c.meta.threads = vec!["t1".into()];
        c.meta.conversation = Some("t1".into());
        c.meta.coverage = Some(80);
        let json = payload("r", &c, &[], &|_| true);
        assert_eq!(
            (json["reason"].as_str(), json["account"].as_str(), json["conversation"].as_str()),
            (Some("capture failed"), Some("teams:a"), Some("t1"))
        );
        assert_eq!((json["coverage"].as_u64(), json["gaps"].as_u64(), json["cues"].as_u64()), (Some(80), Some(0), Some(0)));
        assert!(json["start"].as_str().is_some_and(|t| t.ends_with('Z')) && json["end"].as_str().is_some());
        fn keys(value: &serde_json::Value, out: &mut Vec<String>) {
            if let serde_json::Value::Object(map) = value {
                for (key, value) in map {
                    out.push(key.clone());
                    keys(value, out);
                }
            }
        }
        let mut all = Vec::new();
        keys(&json, &mut all);
        for banned in ["untrusted", "text", "speaker"] {
            assert!(!all.iter().any(|key| key == banned), "{banned}");
        }
    }

    #[test]
    fn overlapping_lists_only_ready_readable_recordings() {
        let this = entry("c", Source::Captions, State::Done, 1_000, Some(2_000));
        let audio = |id: &str, state, start, end| entry(id, Source::Audio, state, start, Some(end));
        let mut all = vec![
            this.clone(),
            audio("transcribing", State::Transcribing, 1_000, 2_000),
            audio("refused", State::Done, 1_000, 2_000),
            audio("before", State::Done, 0, 999),
            entry("same-source", Source::Captions, State::Done, 1_000, Some(2_000)),
        ];
        for n in 0..6 {
            all.push(audio(&format!("a{n}"), State::Done, 1_500 + n, 1_600 + n));
        }
        // The "refused" entry is the only audio one that starts at 1_000 and is done.
        let json = payload("r", &this, &all, &|meta| !(meta.source == Source::Audio && meta.start_ms == 1_000 && meta.state == State::Done));
        assert_eq!(json["overlapping"], serde_json::json!(["a5", "a4", "a3", "a2", "a1"]));
    }

    #[test]
    fn marks_are_per_state_and_expire() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.sqlite3")).unwrap();
        mark(&store, "r", "e", State::Failed, 1_000).unwrap();
        mark(&store, "r", "e", State::Done, 1_000).unwrap();
        mark(&store, "r", "e", State::Done, 1_000).unwrap();
        mark(&store, "other", "e", State::Done, 1_000).unwrap();
        assert_eq!(handled(&store, "r").unwrap().len(), 2);
        let eight_days = 8 * 24 * 60 * 60 * 1000;
        forget_old(&store, 1_000 + eight_days - 1).unwrap();
        assert_eq!(handled(&store, "r").unwrap().len(), 2);
        forget_old(&store, 1_000 + eight_days + 1).unwrap();
        assert!(handled(&store, "r").unwrap().is_empty() && handled(&store, "other").unwrap().is_empty());
    }
}
