//! Which finished call recordings a `recording` rule still has to deliver, what it delivers, and
//! the sweep that delivers them (spec 2026-11-27-recording-trigger, 5.1-5.5). The truth is on
//! disk, the recordings and the table of handled ones, not in an event: quiet hours, the hourly
//! cap, a busy program, an update and a stopped daemon delay a delivery and never drop it.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use chrono::NaiveTime;
use serde_json::{Map, Value, json};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior};

use super::channel::Sessions;
use super::engine::{self, Delivering, HOUR};
use super::rules::{self, Action, Condition, Rule};
use super::spawn::{self, Runs, Start};
use super::{Actions, Activity, Counters};
use crate::accounts::Accounts;
use crate::pending;
use crate::permissions::LOCAL;
use crate::recording::{Entry, Meta, Reason, Recordings, Source, State};
use crate::store::Store;
use crate::tools;

/// How often the sweep scans without a nudge (5.3).
pub const SCAN_EVERY: Duration = Duration::from_secs(5 * 60);
/// A recording is tried for this long after it ended (5.3).
pub const TRY_FOR_MS: u64 = 7 * 24 * 60 * 60 * 1000;
/// Handled rows are kept longer than [`TRY_FOR_MS`], so a recording is never delivered twice.
const KEEP_MARKS_MS: u64 = 8 * 24 * 60 * 60 * 1000;
/// The most recordings `overlapping` names.
const MAX_OVERLAPPING: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ready {
    No,
    /// A finished recording shorter than the rule's `min_minutes`: handled, not delivered.
    TooShort,
    Yes,
}

/// Whether `rule` has to deliver `entry` now (5.1-5.3). Whether it was delivered already is the
/// caller's business ([`handled`]), not the clock's.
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
pub(crate) fn handled(store: &Store, rule: &str) -> Result<HashSet<(String, String)>, rusqlite::Error> {
    let conn = store.conn();
    let mut statement = conn.prepare("SELECT recording, state FROM trigger_recordings WHERE rule = ?1")?;
    statement.query_map([rule], |row| Ok((row.get(0)?, row.get(1)?)))?.collect()
}

/// Keeps `recording` in `state` as handled by `rule`; marking twice is fine.
pub(crate) fn mark(store: &Store, rule: &str, recording: &str, state: State, now_ms: u64) -> Result<(), rusqlite::Error> {
    store.conn().execute(
        "INSERT OR REPLACE INTO trigger_recordings (rule, recording, state, at_ms) VALUES (?1, ?2, ?3, ?4)",
        rusqlite::params![rule, recording, state.name(), i64::try_from(now_ms).unwrap_or(i64::MAX)],
    )?;
    Ok(())
}

/// Forgets the handled recordings older than [`KEEP_MARKS_MS`].
// ponytail: marks age by the wall clock, so a clock set more than 8 days ahead and then corrected
// forgets every mark and delivers the last week again; age them by the recording's `end_ms` if a
// clock like that is ever seen.
pub(crate) fn forget_old(store: &Store, now_ms: u64) -> Result<(), rusqlite::Error> {
    let cutoff = i64::try_from(now_ms.saturating_sub(KEEP_MARKS_MS)).unwrap_or(i64::MAX);
    store.conn().execute("DELETE FROM trigger_recordings WHERE at_ms < ?1", [cutoff])?;
    Ok(())
}

/// Delivers each finished recording once to every recording rule waiting for it.
pub struct Sweep {
    pub accounts: Arc<Accounts>,
    pub recordings: Recordings,
    pub sessions: Sessions,
    pub runs: Arc<Runs>,
    pub counters: Counters,
    pub activity: Arc<Activity>,
    /// Wakes the sweep before its scan is due: a recording finished, or a rule's program ended.
    pub nudge: Arc<Notify>,
    /// The local time of day, for quiet hours.
    pub local_time: fn() -> NaiveTime,
    /// Whether this system keeps recordings (`recording::SUPPORTED`); where it does not, every
    /// recording rule is left alone (5.1).
    pub supported: bool,
    /// When each rule's deliveries and failed starts of the last hour were, by rule id; empty at
    /// start, and a restart empties it.
    pub sent: Mutex<HashMap<String, VecDeque<Instant>>>,
}

/// How one delivery ended.
enum Outcome {
    Delivered,
    /// The recording or the read permission changed since the pass chose it: nothing went out,
    /// nothing is marked.
    Gone,
    /// The rule changed since the pass listed it: nothing went out, nothing is marked, and the
    /// next pass takes the rule as it is now.
    RuleChanged,
    NoSession,
    /// The rule's program runs, or as many programs as may.
    Busy,
    Failed,
}

/// The daemon's sweep of `recordings`, on the message engine's runs, sessions, `counters` and
/// `activity`, so the two programs at once, the counters of `status` and an update's wait cover both;
/// `nudge` wakes it, and so does the end of a rule's program (5.3).
pub fn start(actions: &Actions, recordings: Recordings, counters: Counters, activity: Arc<Activity>, nudge: Arc<Notify>) -> JoinHandle<()> {
    actions.runs.on_finished(Arc::clone(&nudge));
    spawn(Sweep {
        accounts: Arc::clone(&actions.accounts),
        recordings,
        sessions: actions.sessions.clone(),
        runs: Arc::clone(&actions.runs),
        counters,
        activity,
        nudge,
        local_time: || chrono::Local::now().time(),
        supported: crate::recording::SUPPORTED,
        sent: Mutex::default(),
    })
}

/// Sweeps at once, on every nudge and every [`SCAN_EVERY`], one pass at a time; a nudge during a
/// pass brings another pass right after it.
pub fn spawn(sweep: Sweep) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut every = tokio::time::interval(SCAN_EVERY);
        every.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = every.tick() => {}
                () = sweep.nudge.notified() => {}
            }
            sweep.pass(engine::now_ms()).await;
        }
    })
}

impl Sweep {
    /// One scan: every enabled recording rule delivers what it has waiting, oldest first, until
    /// its first obstacle.
    pub async fn pass(&self, now_ms: u64) {
        if !self.supported || *self.activity.hold.borrow() {
            return;
        }
        let recordings = self.recordings.clone();
        let Ok(mut all) = tokio::task::spawn_blocking(move || recordings.list()).await else {
            tracing::warn!(target: "open_mess::triggers", "the recordings could not be listed for the recording rules");
            return;
        };
        all.sort_by(|a, b| a.meta.end_ms.cmp(&b.meta.end_ms).then_with(|| a.id.cmp(&b.id)));
        let rules = {
            let store = self.accounts.store();
            // ponytail: a failed delete is tried again in the next pass.
            let _ = forget_old(&store, now_ms);
            rules::list(&store)
        };
        let Ok(rules) = rules else {
            tracing::warn!(target: "open_mess::triggers", "the trigger rules could not be read for the recording rules");
            return;
        };
        let mut delivered = 0u64;
        for rule in rules.iter().filter(|rule| rule.enabled && matches!(rule.condition, Condition::Recording { .. })) {
            if !self.sweep_rule(rule, &all, now_ms, &mut delivered).await {
                break;
            }
        }
        if delivered > 0 {
            tracing::info!(target: "open_mess::triggers", delivered, "recordings delivered");
        }
    }

    /// Delivers what `rule` has waiting in `all`, oldest first, until the first obstacle, and
    /// counts what is left. False when nothing may go out now at all: an update or a scan of the
    /// modules holds the module writes.
    async fn sweep_rule(&self, rule: &Rule, all: &[Entry], now_ms: u64, delivered: &mut u64) -> bool {
        let Ok(handled) = handled(&self.accounts.store(), &rule.id) else {
            tracing::warn!(target: "open_mess::triggers", "a recording rule's handled recordings could not be read");
            return true;
        };
        let (mut waiting, mut stopped, mut go_on) = (0u64, false, true);
        for entry in all {
            let ready = ready(rule, entry, now_ms);
            if ready == Ready::No || handled.contains(&(entry.id.clone(), entry.meta.state.name().to_owned())) {
                continue;
            }
            if ready == Ready::TooShort {
                if mark(&self.accounts.store(), &rule.id, &entry.id, entry.meta.state, now_ms).is_ok() {
                    self.counters.count(&rule.id, |counters| &mut counters.skipped_short);
                }
                continue;
            }
            // Not marked: it fires once the agent may read it.
            if !self.readable(&entry.meta) {
                continue;
            }
            if stopped || engine::in_quiet_hours(rule.quiet_hours, (self.local_time)()) || !self.room(rule) {
                (stopped, waiting) = (true, waiting + 1);
                continue;
            }
            // Held until the process started and the recording is marked, so an update's phase A
            // waits for it; while an update or a scan of the modules holds the block, nothing goes
            // out and nothing is marked.
            let Some(_write) = self.accounts.module_writes().start() else {
                (stopped, go_on, waiting) = (true, false, waiting + 1);
                continue;
            };
            let _delivering = Delivering::new(&self.activity);
            let waits = match self.deliver(rule, entry, now_ms).await {
                Outcome::Delivered => {
                    // ponytail: a failed mark delivers it again in the next pass; at least once.
                    let _ = mark(&self.accounts.store(), &rule.id, &entry.id, entry.meta.state, now_ms);
                    self.counters.count(&rule.id, |counters| &mut counters.delivered);
                    self.took_place(&rule.id);
                    *delivered += 1;
                    false
                }
                Outcome::Gone => false,
                Outcome::RuleChanged | Outcome::Busy => true,
                Outcome::Failed => {
                    tracing::warn!(target: "open_mess::triggers", "a recording rule's program could not be started");
                    self.counters.count(&rule.id, |counters| &mut counters.failed_to_start);
                    // So a rule whose program was moved tries at most its hourly number of times.
                    self.took_place(&rule.id);
                    true
                }
                Outcome::NoSession => {
                    self.counters.count(&rule.id, |counters| &mut counters.dropped_no_session);
                    true
                }
            };
            if waits {
                (stopped, waiting) = (true, waiting + 1);
            }
        }
        self.counters.set_waiting(&rule.id, waiting);
        go_on
    }

    /// Delivers `entry` of `rule`: a notification into the most recently active session, or else
    /// the rule's program, started now or not at all. Either is checked again right before it.
    async fn deliver(&self, rule: &Rule, entry: &Entry, now_ms: u64) -> Outcome {
        let program = match &rule.action {
            Action::Spawn(program) => program,
            Action::Channel { fallback_spawn } => {
                // Made once a session answered its ping, which can take seconds.
                let params = move || async move { self.fresh(rule, entry, now_ms).await.map(|payload| notification(&payload)) };
                match self.sessions.notify_with(params).await {
                    Some(true) => return Outcome::Delivered,
                    Some(false) => {}
                    None => return self.refused(rule),
                }
                // No session took it: the rule's program instead, if it has one (spec 8.7).
                let Some(program) = fallback_spawn else { return Outcome::NoSession };
                program
            }
        };
        let Some(payload) = self.fresh(rule, entry, now_ms).await else { return self.refused(rule) };
        match spawn::start_now(&self.runs, &rule.id, program, serde_json::to_vec(&payload).unwrap_or_default()).await {
            Start::Started => Outcome::Delivered,
            Start::Busy => Outcome::Busy,
            Start::Failed => Outcome::Failed,
        }
    }

    /// Why [`Sweep::fresh`] refused: a changed rule ends the rule's pass, anything else only this
    /// recording.
    fn refused(&self, rule: &Rule) -> Outcome {
        if self.unchanged(rule) { Outcome::Gone } else { Outcome::RuleChanged }
    }

    /// Whether `rule` is still the rule as stored: its condition, action, limits and state.
    fn unchanged(&self, rule: &Rule) -> bool {
        matches!(rules::get(&self.accounts.store(), &rule.id), Ok(Some(current)) if current == *rule)
    }

    /// The payload of `entry`, if it may still go out right now (5.3): `rule`, as the pass listed
    /// it, is unchanged and wants it, and the recording's `meta.json`, read again, is still there,
    /// in the state the pass chose, and readable. Built from a fresh list, so `overlapping` names
    /// only what is ready and readable now.
    async fn fresh(&self, rule: &Rule, entry: &Entry, now_ms: u64) -> Option<Value> {
        let (recordings, id) = (self.recordings.clone(), entry.id.clone());
        let (meta, all) = tokio::task::spawn_blocking(move || (recordings.meta(&id), recordings.list())).await.ok()?;
        let entry = Entry { id: entry.id.clone(), meta: meta.ok().filter(|meta| meta.state == entry.meta.state)? };
        let wanted = self.unchanged(rule) && ready(rule, &entry, now_ms) == Ready::Yes && self.readable(&entry.meta);
        wanted.then(|| payload(&rule.id, &entry, &all, &|meta| self.readable(meta)))
    }

    fn readable(&self, meta: &Meta) -> bool {
        tools::recording_readable(&self.accounts, Some(meta)).unwrap_or(false)
    }

    /// Whether `rule` may deliver once more within the hour, counted as the engine's `flush`
    /// counts it.
    fn room(&self, rule: &Rule) -> bool {
        let now = Instant::now();
        let mut sent = self.sent.lock().unwrap_or_else(PoisonError::into_inner);
        let sent = sent.entry(rule.id.clone()).or_default();
        while sent.front().is_some_and(|at| now.duration_since(*at) >= HOUR) {
            sent.pop_front();
        }
        sent.len() < usize::try_from(rule.max_per_hour).unwrap_or(usize::MAX)
    }

    fn took_place(&self, rule: &str) {
        self.sent.lock().unwrap_or_else(PoisonError::into_inner).entry(rule.to_owned()).or_default().push_back(Instant::now());
    }
}

/// What a session gets (5.4): the payload as the body, and as the tag's attributes its kind, and
/// its account and conversation only when it has them.
fn notification(payload: &Value) -> Value {
    let mut meta = Map::new();
    meta.insert("kind".into(), "recording".into());
    for key in ["account", "conversation"] {
        if let Some(value) = payload.get(key).and_then(Value::as_str) {
            meta.insert(key.into(), value.into());
        }
    }
    json!({"content": serde_json::to_string_pretty(payload).unwrap_or_default(), "meta": meta})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recording::{Meta, Reason, Source, State};
    use crate::store::Store;
    use crate::triggers::rules::{Action, Condition, Rule, Spawn};
    use crate::triggers::spawn;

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
        let at_since = rule("teams:a", 1, false, NOW - 5 * MIN);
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
            ("ended as the rule was saved", &at_since, done(Source::Captions), Ready::Yes),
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
            // The newest start: listed first, were it listed.
            audio("failed audio", State::Failed, 1_900, 2_000),
            entry("same-source", Source::Captions, State::Done, 1_000, Some(2_000)),
        ];
        for n in 0..6 {
            all.push(audio(&format!("a{n}"), State::Done, 1_500 + n, 1_600 + n));
        }
        // The "refused" entry is the only audio one that starts at 1_000 and is done.
        let json = payload("r", &this, &all, &|meta| !(meta.source == Source::Audio && meta.start_ms == 1_000 && meta.state == State::Done));
        assert_eq!(json["overlapping"], serde_json::json!(["a5", "a4", "a3", "a2", "a1"]));
        // A failed captions recording can still be read: an audio recording lists it.
        let call = audio("call", State::Done, 1_000, 2_000);
        let failed_captions = entry("failed captions", Source::Captions, State::Failed, 1_000, Some(2_000));
        let json = payload("r", &call, &[call.clone(), failed_captions], &|_| true);
        assert_eq!(json["overlapping"], serde_json::json!(["failed captions"]));
    }

    /// A sweep over `dir` with an empty accounts table and no modules.
    async fn sweep(dir: &std::path::Path) -> Sweep {
        use open_mess_host::ip_policy::AddressPolicy;
        use open_mess_host::{Engine, ModuleContext, Net, SignInPrompts};
        use tokio::sync::mpsc;
        let store = Store::open(&dir.join("state.sqlite3")).unwrap();
        let data_dir = dir.to_path_buf();
        let ctx = move |_: &str| ModuleContext {
            data_dir: data_dir.clone(),
            events: mpsc::channel(1).0,
            net: Net::new(AddressPolicy::Strict),
            sign_in: SignInPrompts::new(mpsc::channel(1).0),
        };
        let modules = crate::modules::Modules::scan(&store, &Engine::new().unwrap(), &dir.join("modules"), ctx).await.unwrap();
        let accounts = Arc::new(Accounts::new(store, modules, dir.to_path_buf(), keyring_core::mock::Store::new().unwrap()));
        Sweep {
            accounts,
            recordings: Recordings::new(dir),
            sessions: Sessions::default(),
            runs: Runs::new(dir.join("runs"), spawn::RUN_TIMEOUT, Counters::default()),
            counters: Counters::default(),
            activity: Arc::default(),
            nudge: Arc::default(),
            local_time: || NaiveTime::MIN,
            supported: true,
            sent: Mutex::default(),
        }
    }

    #[tokio::test]
    async fn a_recording_deleted_or_changed_before_delivery_is_not_sent() {
        let dir = tempfile::tempdir().unwrap();
        let sweep = sweep(dir.path()).await;
        let save = |rule: &Rule| crate::triggers::rules::put_with(&sweep.accounts.store(), rule, true).unwrap();
        save(&rule(LOCAL, 1, false, 0));
        // As the pass listed it, with the `since_ms` the core set.
        let rule = crate::triggers::rules::get(&sweep.accounts.store(), "r").unwrap().unwrap();
        let now = crate::triggers::engine::now_ms();
        let meta = Meta { state: State::Done, start_ms: now - 10 * MIN, end_ms: Some(now), ..Meta::default() };
        // As the pass listed them.
        let listed = |id: String| Entry { id, meta: meta.clone() };
        let (one, other) = (listed(sweep.recordings.create_with(&meta).unwrap()), listed(sweep.recordings.create_with(&meta).unwrap()));
        let recording = async |entry: &Entry| sweep.fresh(&rule, entry, now).await.map(|payload| payload["recording"].clone());
        assert_eq!(recording(&one).await, Some(serde_json::json!(one.id)));

        // Its state changed since the pass listed it (failed, then "Ponów"): not the event the pass chose.
        sweep.recordings.set_meta(&one.id, &Meta { state: State::Waiting, ..meta.clone() }).unwrap();
        assert_eq!(recording(&one).await, None);
        sweep.recordings.set_meta(&one.id, &meta).unwrap();
        assert!(recording(&one).await.is_some());

        // The read permission taken away.
        let read = |read| crate::permissions::set(&sweep.accounts.store(), LOCAL, None, read, crate::permissions::Write::Confirm).unwrap();
        read(false);
        assert_eq!(recording(&one).await, None);
        read(true);
        assert!(recording(&one).await.is_some());

        // Deleted in the window.
        sweep.recordings.delete(&one.id).unwrap();
        assert_eq!(recording(&one).await, None);

        // The rule changed since the pass listed it: another program, another hourly number, or
        // turned off (turned on again, it waits only for recordings that end from then on).
        assert!(recording(&other).await.is_some());
        let changed = |change: fn(&mut Rule)| {
            let mut changed = rule.clone();
            change(&mut changed);
            changed
        };
        save(&changed(|rule| rule.action = Action::Spawn(Spawn { program: std::env::current_exe().unwrap(), args: Vec::new(), working_dir: None })));
        assert_eq!(recording(&other).await, None);
        save(&changed(|rule| rule.max_per_hour = 2));
        assert_eq!(recording(&other).await, None);
        save(&rule);
        assert!(recording(&other).await.is_some());
        save(&changed(|rule| rule.enabled = false));
        assert_eq!(recording(&other).await, None);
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
