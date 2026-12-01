//! The trigger engine: which messages fire a rule, batching, quiet hours and the hourly cap. The
//! clock is tokio's paused one; deliveries go to a recorder instead of a session or a program.
//! At the end, the sweep of finished call recordings, on the real clock: it starts real programs
//! (tests/bin/record_run.rs).

// Test helpers outside #[test] functions aren't covered by clippy.toml's test allowances.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

mod common;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::NaiveTime;
use common::{Daemon, captions, finished, handled, info, now_ms};
use open_mess::events::{self, Bus, Event};
use open_mess::permissions::{self, LOCAL, Write};
use open_mess::triggers::channel::Sessions;
use open_mess::triggers::engine::{self, Batch, Delivery, DeliveryResult};
use open_mess::triggers::recordings::{self, Sweep};
use open_mess::triggers::rules::{self, Action, Condition, Rule, Spawn};
use open_mess::triggers::{Activity, Counters, RuleCounters};
use open_mess_host::{HostEvent, NewMessage};
use serde_json::Value;
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep};

const ACCOUNT: &str = "test-echo:a";

/// The local time the engine sees, in minutes since midnight; only `quiet_hours_suppress` moves it.
static LOCAL_MINUTES: AtomicU32 = AtomicU32::new(12 * 60);

fn local_time() -> NaiveTime {
    let minutes = LOCAL_MINUTES.load(Ordering::SeqCst);
    NaiveTime::from_hms_opt(minutes / 60, minutes % 60, 0).unwrap()
}

#[derive(Default)]
struct Recorder {
    calls: Mutex<Vec<(String, Batch, Instant)>>,
    /// Answer that no session took the batch.
    no_session: AtomicBool,
    /// Return only once `release` is notified.
    slow: AtomicBool,
    release: Notify,
}

impl Delivery for Recorder {
    async fn deliver(&self, rule: Rule, batch: Batch) -> DeliveryResult {
        self.calls.lock().unwrap().push((rule.id, batch, Instant::now()));
        if self.slow.load(Ordering::SeqCst) {
            self.release.notified().await;
        }
        if self.no_session.load(Ordering::SeqCst) { DeliveryResult::NoSession } else { DeliveryResult::Delivered }
    }
}

struct Setup {
    d: Daemon,
    bus: Bus,
    recorder: Arc<Recorder>,
    counters: Counters,
    activity: Arc<Activity>,
    started: Instant,
    engine: JoinHandle<()>,
}

impl Setup {
    fn calls(&self) -> Vec<(String, Batch, Instant)> {
        self.recorder.calls.lock().unwrap().clone()
    }

    fn store(&self) -> open_mess::store::Store {
        common::store(self.d.dir.path())
    }
}

/// Account "a" of test-echo (not loaded: the engine needs only the accounts table) with `rules`.
async fn setup(rules: &[Rule]) -> Setup {
    let d = common::daemon(&[]).await;
    d.accounts.add("test-echo", info("a")).unwrap();
    let store = common::store(d.dir.path());
    for rule in rules {
        rules::put(&store, rule).unwrap();
    }
    let bus = Bus::default();
    let (recorder, counters, activity) = (Arc::new(Recorder::default()), Counters::default(), Arc::new(Activity::default()));
    let engine = engine::spawn(&bus, Arc::clone(&d.accounts), Arc::clone(&recorder), counters.clone(), Arc::clone(&activity), local_time);
    Setup { d, bus, recorder, counters, activity, started: Instant::now(), engine }
}

fn rule(id: &str, condition: Condition) -> Rule {
    Rule::new(id, ACCOUNT, condition, Action::Channel { fallback_spawn: None })
}

#[derive(Clone, Copy)]
enum Kind {
    Plain,
    Direct,
    Mention,
    Own,
}

fn message(conversation: &str, id: &str, kind: Kind) -> Event {
    from(conversation, id, "p1", kind)
}

fn from(conversation: &str, id: &str, sender: &str, kind: Kind) -> Event {
    Event::Message {
        account: ACCOUNT.into(),
        conversation: conversation.into(),
        message: id.into(),
        sender: sender.into(),
        own: matches!(kind, Kind::Own),
        mentions_me: matches!(kind, Kind::Mention),
        direct: matches!(kind, Kind::Direct),
    }
}

fn ids(batch: &Batch) -> Vec<&str> {
    batch.messages.iter().map(|message| message.id.as_str()).collect()
}

#[tokio::test(start_paused = true)]
async fn direct_message_fires() {
    let t = setup(&[rule("r", Condition::Direct)]).await;
    t.bus.publish(message("c1", "m1", Kind::Plain));
    t.bus.publish(message("c1", "m2", Kind::Direct));
    sleep(Duration::from_secs(61)).await;
    let calls = t.calls();
    assert_eq!(calls.len(), 1);
    let (rule, batch, _) = &calls[0];
    assert_eq!((rule.as_str(), batch.account.as_str(), batch.conversation.as_str(), batch.kind), ("r", ACCOUNT, "c1", "direct"));
    assert_eq!((ids(batch), batch.count), (vec!["m2"], 1));
    assert_eq!(batch.messages[0].sender, "p1");
    assert!(batch.first_ms > 0 && batch.first_ms == batch.last_ms);
    assert_eq!(t.counters.rule("r").delivered, 1);
}

#[tokio::test(start_paused = true)]
async fn mention_fires() {
    let t = setup(&[rule("r", Condition::Mention)]).await;
    t.bus.publish(message("c1", "m1", Kind::Direct));
    t.bus.publish(message("c2", "m2", Kind::Mention));
    sleep(Duration::from_secs(61)).await;
    let calls = t.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!((calls[0].1.conversation.as_str(), calls[0].1.kind, ids(&calls[0].1)), ("c2", "mention", vec!["m2"]));
}

#[tokio::test(start_paused = true)]
async fn sender_and_conversation_fire() {
    let t = setup(&[
        rule("people", Condition::From { senders: vec!["p2".into(), "p3".into()] }),
        rule("c9", Condition::Conversation { id: "c9".into() }),
    ])
    .await;
    t.bus.publish(from("c1", "m1", "p1", Kind::Plain));
    t.bus.publish(from("c1", "m2", "p3", Kind::Plain));
    t.bus.publish(from("c9", "m3", "p1", Kind::Plain));
    sleep(Duration::from_secs(61)).await;
    let mut fired: Vec<(String, &str, Vec<String>)> =
        t.calls().iter().map(|(rule, batch, _)| (rule.clone(), batch.kind, batch.messages.iter().map(|m| m.id.clone()).collect())).collect();
    fired.sort();
    assert_eq!(fired, [("c9".into(), "conversation", vec!["m3".into()]), ("people".into(), "from", vec!["m2".into()])]);
}

#[tokio::test(start_paused = true)]
async fn own_messages_never_fire() {
    // The user's own message, sent from any client, in a watched conversation, as a DM and with a
    // mention of themselves.
    let t = setup(&[rule("c1", Condition::Conversation { id: "c1".into() }), rule("dm", Condition::Direct), rule("at", Condition::Mention)]).await;
    t.bus.publish(message("c1", "m1", Kind::Own));
    let mut own_dm = from("c1", "m2", "me", Kind::Own);
    if let Event::Message { direct, mentions_me, .. } = &mut own_dm {
        (*direct, *mentions_me) = (true, true);
    }
    t.bus.publish(own_dm);
    sleep(Duration::from_secs(600)).await;
    assert!(t.calls().is_empty());
    // Someone else's message in the same conversation does fire.
    t.bus.publish(message("c1", "m3", Kind::Plain));
    sleep(Duration::from_secs(61)).await;
    assert_eq!(t.calls().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn unreadable_conversation_never_fires() {
    let t = setup(&[rule("r", Condition::Direct)]).await;
    permissions::set(&t.store(), ACCOUNT, Some("c1"), false, Write::Confirm).unwrap();
    t.bus.publish(message("c1", "m1", Kind::Direct));
    t.bus.publish(message("c2", "m2", Kind::Direct));
    sleep(Duration::from_secs(61)).await;
    assert_eq!(t.calls().iter().map(|(_, batch, _)| batch.conversation.as_str()).collect::<Vec<_>>(), ["c2"]);
    // Taking the read permission away mutes a batch already being collected (spec 8.7, R7).
    t.bus.publish(message("c2", "m3", Kind::Direct));
    sleep(Duration::from_secs(10)).await;
    permissions::set(&t.store(), ACCOUNT, None, false, Write::Confirm).unwrap();
    sleep(Duration::from_secs(60)).await;
    assert_eq!(t.calls().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn removing_account_never_fires() {
    let t =
        setup(&[rule("r", Condition::Direct), Rule::new("ghost", "test-echo:ghost", Condition::Direct, Action::Channel { fallback_spawn: None })])
            .await;
    // An account that was never added.
    let mut ghost = message("c1", "m1", Kind::Direct);
    if let Event::Message { account, .. } = &mut ghost {
        *account = "test-echo:ghost".into();
    }
    t.bus.publish(ghost);
    // An account being removed (accounts.rs, REMOVING).
    let db = rusqlite::Connection::open(t.d.dir.path().join("state.sqlite3")).unwrap();
    db.execute("UPDATE accounts SET state = 'removing' WHERE id = ?1", [ACCOUNT]).unwrap();
    t.bus.publish(message("c1", "m2", Kind::Direct));
    sleep(Duration::from_secs(600)).await;
    assert!(t.calls().is_empty());
}

#[tokio::test(start_paused = true)]
async fn quiet_period_batches() {
    let t = setup(&[rule("r", Condition::Direct)]).await;
    for id in ["m1", "m2", "m3"] {
        t.bus.publish(message("c1", id, Kind::Direct));
        sleep(Duration::from_secs(10)).await;
    }
    // A minute after the last message, one batch with all three.
    sleep(Duration::from_secs(49)).await;
    assert!(t.calls().is_empty());
    sleep(Duration::from_secs(2)).await;
    let calls = t.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!((ids(&calls[0].1), calls[0].1.count), (vec!["m1", "m2", "m3"], 3));
    assert_eq!(calls[0].2 - t.started, Duration::from_secs(80));
    // Wall-clock times, which tokio's paused clock does not move.
    assert!(calls[0].1.first_ms <= calls[0].1.last_ms);
}

#[tokio::test(start_paused = true)]
async fn max_delay_caps_batching() {
    // A chat that never goes quiet: a message every 10 s for 10 minutes.
    let t = setup(&[rule("r", Condition::Direct)]).await;
    for n in 0..60 {
        t.bus.publish(message("c1", &format!("m{n}"), Kind::Direct));
        sleep(Duration::from_secs(10)).await;
    }
    sleep(Duration::from_secs(70)).await;
    let calls = t.calls();
    // The first batch goes out five minutes after its first message, not never.
    assert_eq!(calls[0].2 - t.started, Duration::from_secs(300));
    assert!(calls.len() >= 2, "{}", calls.len());
    assert_eq!(calls.iter().map(|(_, batch, _)| batch.count).sum::<usize>(), 60);
}

#[tokio::test(start_paused = true)]
async fn quiet_hours_suppress() {
    let mut night = rule("r", Condition::Direct);
    night.quiet_hours = Some((NaiveTime::from_hms_opt(22, 0, 0).unwrap(), NaiveTime::from_hms_opt(7, 0, 0).unwrap()));
    let t = setup(&[night]).await;
    // The window wraps midnight: 23:30, 00:30 and 06:59 are quiet, 07:00 and 21:59 are not.
    for (n, (hour, minute)) in [(23, 30), (0, 30), (6, 59), (7, 0), (21, 59)].into_iter().enumerate() {
        LOCAL_MINUTES.store(hour * 60 + minute, Ordering::SeqCst);
        t.bus.publish(message("c1", &format!("m{n}"), Kind::Direct));
        sleep(Duration::from_secs(61)).await;
    }
    LOCAL_MINUTES.store(12 * 60, Ordering::SeqCst);
    assert_eq!(t.calls().iter().flat_map(|(_, batch, _)| ids(batch)).collect::<Vec<_>>(), ["m3", "m4"]);
    let counters = t.counters.rule("r");
    assert_eq!((counters.delivered, counters.dropped_quiet_hours), (2, 3));
}

#[tokio::test(start_paused = true)]
async fn hourly_cap() {
    // Twenty DMs in a minute, from twenty people: each their own batch, at most 6 an hour.
    let mut capped = rule("r", Condition::Direct);
    (capped.max_per_hour, capped.quiet_ms, capped.max_delay_ms) = (6, 5_000, 5_000);
    let t = setup(&[capped]).await;
    for n in 0..20 {
        t.bus.publish(message(&format!("c{n}"), &format!("m{n}"), Kind::Direct));
        sleep(Duration::from_secs(3)).await;
    }
    sleep(Duration::from_secs(10)).await;
    assert_eq!(t.calls().len(), 6);
    let counters = t.counters.rule("r");
    assert_eq!((counters.delivered, counters.dropped_rate), (6, 14));
    // An hour after the first delivery there is room again.
    sleep(Duration::from_secs(3600)).await;
    t.bus.publish(message("c1", "later", Kind::Direct));
    sleep(Duration::from_secs(6)).await;
    assert_eq!(t.calls().last().map(|(_, batch, _)| ids(batch)), Some(vec!["later"]));
}

#[tokio::test(start_paused = true)]
async fn disabled_rule_is_ignored() {
    let mut off = rule("r", Condition::Direct);
    off.enabled = false;
    let t = setup(&[off.clone()]).await;
    t.bus.publish(message("c1", "m1", Kind::Direct));
    sleep(Duration::from_secs(30)).await;
    // Disabled while a batch is being collected: nothing goes out either.
    off.enabled = true;
    rules::put(&t.store(), &off).unwrap();
    t.bus.publish(message("c2", "m2", Kind::Direct));
    sleep(Duration::from_secs(10)).await;
    off.enabled = false;
    rules::put(&t.store(), &off).unwrap();
    sleep(Duration::from_secs(600)).await;
    assert!(t.calls().is_empty());
}

#[tokio::test(start_paused = true)]
async fn lagged_bus_is_counted() {
    let t = setup(&[rule("r", Condition::Direct)]).await;
    // Published without yielding, so the engine falls behind and loses the oldest.
    let flood = events::CAPACITY + 100;
    for n in 0..flood {
        t.bus.publish(message("flood", &format!("m{n}"), Kind::Direct));
    }
    sleep(Duration::from_secs(61)).await;
    assert_eq!(t.counters.lagged(), 100);
    // The missed events count as consumed: none of them is still on its way.
    assert_eq!(t.activity.consumed.load(Ordering::SeqCst), u64::try_from(flood).unwrap());
    // What was kept is one batch, its message list capped.
    let calls = t.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].1.count, events::CAPACITY);
    assert_eq!(calls[0].1.messages.len(), engine::MAX_BATCH);
    assert_eq!(calls[0].1.messages.last().map(|message| message.id.clone()), Some(format!("m{}", flood - 1)));
    // And the engine still works.
    t.bus.publish(message("c1", "after", Kind::Direct));
    sleep(Duration::from_secs(61)).await;
    assert_eq!(t.calls().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn open_batches_are_capped() {
    // DMs from more conversations than the engine collects at once: the one too many is dropped and
    // counted.
    let t = setup(&[rule("r", Condition::Direct)]).await;
    for n in 0..=engine::MAX_OPEN {
        t.bus.publish(message(&format!("c{n}"), &format!("m{n}"), Kind::Direct));
    }
    sleep(Duration::from_secs(61)).await;
    let counters = t.counters.rule("r");
    assert_eq!(counters.dropped_queue, 1);
    // The rest went out, as far as the hourly cap let them.
    assert_eq!(counters.delivered + counters.dropped_rate, engine::MAX_OPEN as u64);
}

fn held(batch: &Batch) -> usize {
    batch.messages.iter().map(|message| message.id.len() + message.sender.len()).sum()
}

#[tokio::test(start_paused = true)]
async fn held_bytes_are_capped() {
    // Ids as long as a module may send (64 KiB): ten rules, each with more than its share.
    let rules: Vec<Rule> = (0..10).map(|n| rule(&format!("r{n}"), Condition::Conversation { id: format!("c{n}") })).collect();
    let t = setup(&rules).await;
    let long = "p".repeat(64 * 1024);
    for n in 0..10 {
        for m in 0..40 {
            t.bus.publish(from(&format!("c{n}"), &format!("m{m}"), &long, Kind::Plain));
        }
        // Let the engine take them in before the bus is full.
        tokio::task::yield_now().await;
    }
    sleep(Duration::from_secs(61)).await;
    let calls = t.calls();
    // A rule's batch keeps its newest messages within its share, and counts them all.
    let first = calls.iter().find(|(rule, ..)| rule == "r0").map(|(_, batch, _)| batch).unwrap();
    assert!(held(first) <= engine::MAX_RULE_BYTES, "{}", held(first));
    assert!(first.messages.len() > 20 && first.messages.len() < 40, "{}", first.messages.len());
    assert_eq!((first.count, first.messages.last().map(|message| message.id.as_str())), (40, Some("m39")));
    // All of them together within the engine's.
    assert!(calls.iter().map(|(_, batch, _)| held(batch)).sum::<usize>() <= engine::MAX_BYTES);
    // What did not fit at all was dropped and counted.
    let dropped: u64 = (0..10).map(|n| t.counters.rule(&format!("r{n}")).dropped_queue).sum();
    assert!(dropped > 0);
}

#[tokio::test(start_paused = true)]
async fn a_message_that_cannot_fit_takes_nothing_with_it() {
    let t = setup(&[rule("r", Condition::Direct)]).await;
    let long = "p".repeat(64 * 1024);
    // One conversation takes nearly all of the rule's share.
    for n in 0..31 {
        t.bus.publish(from("c1", &format!("m{n}"), &long, Kind::Direct));
    }
    // Another has a small message, then one too large for what is left even without it.
    t.bus.publish(message("c2", "s1", Kind::Direct));
    t.bus.publish(from("c2", &long, &long, Kind::Direct));
    sleep(Duration::from_secs(61)).await;
    let calls = t.calls();
    let c2 = calls.iter().find(|(_, batch, _)| batch.conversation == "c2").map(|(_, batch, _)| batch).unwrap();
    assert_eq!((ids(c2), c2.count), (vec!["s1"], 1));
    assert_eq!(t.counters.rule("r").dropped_queue, 1);
}

#[tokio::test(start_paused = true)]
async fn a_message_pushed_out_of_its_batch_still_fires_once() {
    let t = setup(&[rule("r", Condition::Direct)]).await;
    for n in 0..=engine::MAX_BATCH {
        t.bus.publish(message("c1", &format!("m{n}"), Kind::Direct));
    }
    sleep(Duration::from_secs(61)).await;
    assert_eq!(t.calls()[0].1.messages.first().map(|message| message.id.as_str()), Some("m1"));
    // The first one, no longer in the batch that went out, reported again.
    t.bus.publish(message("c1", "m0", Kind::Direct));
    sleep(Duration::from_secs(61)).await;
    assert_eq!(t.calls().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_batch_lost_with_the_daemon_fires_when_reported_again() {
    let t = setup(&[rule("r", Condition::Direct)]).await;
    t.bus.publish(message("c1", "m1", Kind::Direct));
    sleep(Duration::from_secs(10)).await;
    // The daemon stops before the batch goes out; the module reports the message again after it
    // starts.
    t.engine.abort();
    let bus = Bus::default();
    let _engine = engine::spawn(&bus, Arc::clone(&t.d.accounts), Arc::clone(&t.recorder), t.counters.clone(), Arc::default(), local_time);
    bus.publish(message("c1", "m1", Kind::Direct));
    sleep(Duration::from_secs(61)).await;
    assert_eq!(t.calls().iter().map(|(_, batch, _)| ids(batch)).collect::<Vec<_>>(), [vec!["m1"]]);
}

#[tokio::test(start_paused = true)]
async fn a_message_reported_again_fires_once() {
    let t = setup(&[rule("r", Condition::Direct)]).await;
    // Twice while its batch is collected, and again once it went out.
    t.bus.publish(message("c1", "m1", Kind::Direct));
    t.bus.publish(message("c1", "m1", Kind::Direct));
    sleep(Duration::from_secs(61)).await;
    t.bus.publish(message("c1", "m1", Kind::Direct));
    sleep(Duration::from_secs(61)).await;
    let calls = t.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!((ids(&calls[0].1), calls[0].1.count), (vec!["m1"], 1));
    // After a restart, the module's or the daemon's, it still fires nothing; the same id in
    // another conversation is another message.
    t.engine.abort();
    let bus = Bus::default();
    let _engine = engine::spawn(&bus, Arc::clone(&t.d.accounts), Arc::clone(&t.recorder), t.counters.clone(), Arc::default(), local_time);
    bus.publish(message("c1", "m1", Kind::Direct));
    bus.publish(message("c2", "m1", Kind::Direct));
    sleep(Duration::from_secs(61)).await;
    assert_eq!(t.calls().iter().map(|(_, batch, _)| batch.conversation.as_str()).collect::<Vec<_>>(), ["c1", "c2"]);
    // What was handled long ago is forgotten when the next batch goes out.
    let db = rusqlite::Connection::open(t.d.dir.path().join("state.sqlite3")).unwrap();
    db.execute("UPDATE trigger_seen SET at_ms = 0 WHERE message IN (SELECT message FROM trigger_seen LIMIT 1)", []).unwrap();
    bus.publish(message("c3", "m1", Kind::Direct));
    sleep(Duration::from_secs(61)).await;
    let count = |sql: &str| db.query_row(sql, [], |row| row.get::<_, i64>(0)).unwrap();
    assert_eq!((count("SELECT count(*) FROM trigger_seen"), count("SELECT count(*) FROM trigger_seen WHERE at_ms = 0")), (2, 0));
    // The same ids on another account are another message: the rule, moved there, fires for it.
    t.d.accounts.add("test-echo", info("b")).unwrap();
    rules::put(&t.store(), &Rule::new("r", "test-echo:b", Condition::Direct, Action::Channel { fallback_spawn: None })).unwrap();
    let mut on_b = message("c1", "m1", Kind::Direct);
    if let Event::Message { account, .. } = &mut on_b {
        *account = "test-echo:b".into();
    }
    bus.publish(on_b);
    sleep(Duration::from_secs(61)).await;
    assert_eq!(t.calls().last().map(|(_, batch, _)| batch.account.as_str()), Some("test-echo:b"));
}

#[tokio::test(start_paused = true)]
async fn deliveries_that_woke_nobody_leave_the_hourly_cap() {
    let mut capped = rule("r", Condition::Direct);
    (capped.max_per_hour, capped.quiet_ms, capped.max_delay_ms) = (2, 5_000, 5_000);
    let t = setup(&[capped]).await;
    // No session to notify for a while.
    t.recorder.no_session.store(true, Ordering::SeqCst);
    for n in 0..4 {
        t.bus.publish(message(&format!("c{n}"), &format!("m{n}"), Kind::Direct));
        sleep(Duration::from_secs(6)).await;
    }
    // Then one opens: the next DMs reach it, as many as the cap allows.
    t.recorder.no_session.store(false, Ordering::SeqCst);
    for n in 4..7 {
        t.bus.publish(message(&format!("c{n}"), &format!("m{n}"), Kind::Direct));
    }
    sleep(Duration::from_secs(10)).await;
    let counters = t.counters.rule("r");
    assert_eq!((counters.dropped_no_session, counters.delivered, counters.dropped_rate), (4, 2, 1));
}

#[tokio::test(start_paused = true)]
async fn held_engine_keeps_due_batches_and_flushes_on_release() {
    let t = setup(&[rule("r", Condition::Direct)]).await;
    let activity = |counter: &std::sync::atomic::AtomicUsize| counter.load(Ordering::SeqCst);
    t.activity.hold.send_replace(true);
    t.bus.publish(message("c1", "m1", Kind::Direct));
    // Long past its quiet period and its longest delay, the batch is still collected, and takes
    // more messages.
    sleep(Duration::from_secs(600)).await;
    t.bus.publish(message("c1", "m2", Kind::Direct));
    sleep(Duration::from_secs(1)).await;
    assert!(t.calls().is_empty());
    assert_eq!(activity(&t.activity.open_batches), 1);
    // Released, it goes out at once, and counts as delivering until its action returns.
    t.recorder.slow.store(true, Ordering::SeqCst);
    t.activity.hold.send_replace(false);
    sleep(Duration::from_millis(1)).await;
    let calls = t.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!((ids(&calls[0].1), calls[0].2 - t.started), (vec!["m1", "m2"], Duration::from_secs(601)));
    assert_eq!((activity(&t.activity.open_batches), activity(&t.activity.delivering)), (0, 1));
    assert_eq!(t.activity.last_delivery_ms.load(Ordering::SeqCst), 0);
    t.recorder.release.notify_one();
    sleep(Duration::from_millis(1)).await;
    assert_eq!(activity(&t.activity.delivering), 0);
    assert!(t.activity.last_delivery_ms.load(Ordering::SeqCst) > 0);
}

#[tokio::test(start_paused = true)]
async fn hold_set_before_the_engine_runs_is_kept() {
    let t = setup(&[rule("r", Condition::Direct)]).await;
    // The engine task has not run yet; its hold already listens.
    assert!(t.activity.hold.send(true).is_ok());
    t.bus.publish(message("c1", "m1", Kind::Direct));
    sleep(Duration::from_secs(600)).await;
    assert!(t.calls().is_empty());
}

#[tokio::test(start_paused = true)]
async fn consumed_matches_received_after_drain() {
    let t = setup(&[rule("r", Condition::Direct)]).await;
    // The modules' queue, as the daemon forwards it to the bus.
    let (modules, queue) = mpsc::channel(8);
    tokio::spawn(t.bus.clone().forward(queue, Arc::clone(&t.d.accounts), Arc::clone(&t.activity)));
    for n in 0..100 {
        let message = NewMessage {
            module: "test-echo".into(),
            account: "a".into(),
            conversation: "c1".into(),
            message: format!("m{n}"),
            sender: "p1".into(),
            own: false,
            mentions_me: false,
            direct: true,
        };
        modules.send(HostEvent::MessageArrived(message)).await.unwrap();
    }
    sleep(Duration::from_secs(1)).await;
    assert_eq!((t.activity.received.load(Ordering::SeqCst), t.activity.consumed.load(Ordering::SeqCst)), (100, 100));
    assert_eq!(t.activity.open_batches.load(Ordering::SeqCst), 1);
    sleep(Duration::from_secs(60)).await;
    assert_eq!(t.calls().iter().map(|(_, batch, _)| batch.count).collect::<Vec<_>>(), [100]);
}

/// The test program, writing what it got to `out`, with `extra` arguments.
fn program(out: &Path, extra: &[&str]) -> Spawn {
    let mut args = vec![out.display().to_string()];
    args.extend(extra.iter().map(|arg| (*arg).to_owned()));
    Spawn { program: PathBuf::from(env!("CARGO_BIN_EXE_open-mess-record-run")), args, working_dir: None }
}

/// A rule of the local (audio) recordings.
fn audio_rule(action: Action) -> Rule {
    Rule::new("r", LOCAL, Condition::Recording { min_minutes: 1, failed: false, since_ms: 0 }, action)
}

/// A rule of test-echo account "a", for the captions recordings of its calls.
fn captions_rule(action: Action) -> Rule {
    Rule::new("r", ACCOUNT, Condition::Recording { min_minutes: 1, failed: false, since_ms: 0 }, action)
}

/// A daemon with `rules` saved and a sweep over its recordings, without channel sessions.
async fn sweeping(rules: &[Rule]) -> (Daemon, Sweep) {
    let d = common::daemon(&[]).await;
    let store = common::store(d.dir.path());
    for rule in rules {
        rules::put_with(&store, rule, true).unwrap();
    }
    let sweep = common::sweep(&d, Sessions::default());
    (d, sweep)
}

/// Waits up to 20 s of real time: the programs are real processes.
async fn wait_for(what: &str, condition: impl Fn() -> bool) {
    for _ in 0..1000 {
        if condition() {
            return;
        }
        sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for {what}");
}

/// What the program got on stdin.
fn got(out: &Path) -> Value {
    let record: Value = serde_json::from_str(&std::fs::read_to_string(out).unwrap()).unwrap();
    serde_json::from_str(record["stdin"].as_str().unwrap()).unwrap()
}

#[tokio::test]
async fn a_done_recording_is_delivered_once() {
    let out = tempfile::tempdir().unwrap();
    let file = out.path().join("run.json");
    let (d, sweep) = sweeping(&[audio_rule(Action::Spawn(program(&file, &[])))]).await;
    let id = finished(&sweep, now_ms());
    sweep.pass(now_ms()).await;
    sweep.pass(now_ms()).await;
    assert_eq!(sweep.counters.rule("r").delivered, 1);
    assert_eq!(handled(d.dir.path(), "r"), [id.as_str()]);
    wait_for("the run", || file.exists()).await;
    let payload = got(&file);
    assert_eq!(
        (payload["rule"].as_str(), payload["kind"].as_str(), payload["recording"].as_str(), payload["source"].as_str()),
        (Some("r"), Some("recording"), Some(id.as_str()), Some("audio"))
    );
    assert!(payload.get("untrusted").is_none());
    // Once the program is done, still nothing more.
    wait_for("the run to end", || sweep.runs.running() == 0).await;
    sweep.pass(now_ms()).await;
    assert_eq!((sweep.counters.rule("r").delivered, sweep.runs.running()), (1, 0));
}

#[tokio::test]
async fn a_busy_program_delays_and_loses_nothing() {
    let out = tempfile::tempdir().unwrap();
    let file = out.path().join("run.json");
    let (d, sweep) = sweeping(&[audio_rule(Action::Spawn(program(&file, &["--sleep", "2000"])))]).await;
    let end = now_ms();
    let (first, second) = (finished(&sweep, end), finished(&sweep, end + 1));
    sweep.pass(now_ms()).await;
    // The older one runs; the other waits on disk, not in the runs' queue.
    assert_eq!(handled(d.dir.path(), "r"), [first.as_str()]);
    assert_eq!((sweep.runs.running(), sweep.runs.queued()), (1, 0));
    assert_eq!((sweep.counters.rule("r").delivered, sweep.counters.rule("r").waiting), (1, 1));
    wait_for("the first run", || file.exists()).await;
    assert_eq!(got(&file)["recording"], first.as_str());
    wait_for("the first run to end", || sweep.runs.running() == 0).await;
    // The daemon restarts before the next pass: a new sweep over the same store.
    drop(sweep);
    let sweep = common::sweep(&d, Sessions::default());
    sweep.pass(now_ms()).await;
    let mut both = vec![first, second.clone()];
    both.sort();
    assert_eq!(handled(d.dir.path(), "r"), both);
    assert_eq!((sweep.counters.rule("r").delivered, sweep.counters.rule("r").waiting), (1, 0));
    wait_for("the second run", || std::fs::read_to_string(&file).is_ok_and(|record| record.contains(&second))).await;
}

#[tokio::test]
async fn a_missing_program_marks_nothing_and_counts_against_the_hour() {
    let out = tempfile::tempdir().unwrap();
    let moved = out.path().join("moved-away.exe");
    std::fs::write(&moved, "").unwrap();
    let mut rule = audio_rule(Action::Spawn(Spawn { program: moved.clone(), args: Vec::new(), working_dir: None }));
    rule.max_per_hour = 2;
    let (d, sweep) = sweeping(&[rule]).await;
    // Moved after the rule was saved.
    std::fs::remove_file(&moved).unwrap();
    finished(&sweep, now_ms());
    for expected in [1, 2, 2] {
        sweep.pass(now_ms()).await;
        assert_eq!(sweep.counters.rule("r").failed_to_start, expected);
    }
    assert!(handled(d.dir.path(), "r").is_empty());
    assert_eq!((sweep.counters.rule("r").delivered, sweep.counters.rule("r").waiting), (0, 1));
}

#[tokio::test]
async fn quiet_hours_the_cap_and_the_hold_only_delay() {
    let out = tempfile::tempdir().unwrap();
    let file = out.path().join("run.json");
    let mut rule = audio_rule(Action::Spawn(program(&file, &[])));
    // Quiet around the sweep's noon, and one delivery an hour.
    let at = |hour| NaiveTime::from_hms_opt(hour, 0, 0).unwrap();
    (rule.quiet_hours, rule.max_per_hour) = (Some((at(11), at(13))), 1);
    let (d, sweep) = sweeping(&[rule.clone()]).await;
    let first = finished(&sweep, now_ms());
    let counters = || sweep.counters.rule("r");
    // Held while a new version is checked.
    sweep.activity.hold.send_replace(true);
    sweep.pass(now_ms()).await;
    assert_eq!(counters(), RuleCounters::default());
    sweep.activity.hold.send_replace(false);
    // Quiet hours.
    sweep.pass(now_ms()).await;
    assert_eq!((counters().delivered, counters().waiting), (0, 1));
    assert!(handled(d.dir.path(), "r").is_empty());
    rule.quiet_hours = None;
    rules::put_with(&common::store(d.dir.path()), &rule, true).unwrap();
    sweep.pass(now_ms()).await;
    assert_eq!(handled(d.dir.path(), "r"), [first]);
    // The hourly cap: the next one waits for the hour to pass.
    wait_for("the run to end", || sweep.runs.running() == 0).await;
    let second = finished(&sweep, now_ms());
    sweep.pass(now_ms()).await;
    assert_eq!((counters().delivered, counters().waiting), (1, 1));
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(3600)).await;
    tokio::time::resume();
    sweep.pass(now_ms()).await;
    assert_eq!((counters().delivered, counters().waiting), (2, 0));
    assert!(handled(d.dir.path(), "r").contains(&second));
}

#[tokio::test]
async fn nothing_goes_out_while_module_writes_are_blocked() {
    let out = tempfile::tempdir().unwrap();
    let (d, sweep) = sweeping(&[audio_rule(Action::Spawn(program(&out.path().join("run.json"), &[])))]).await;
    let id = finished(&sweep, now_ms());
    // An update's phase A, or a scan of the modules folder.
    let block = d.accounts.module_writes().block();
    sweep.pass(now_ms()).await;
    assert_eq!((sweep.counters.rule("r").delivered, sweep.runs.running()), (0, 0));
    assert!(handled(d.dir.path(), "r").is_empty());
    drop(block);
    sweep.pass(now_ms()).await;
    assert_eq!(handled(d.dir.path(), "r"), [id]);
}

#[tokio::test]
async fn an_unreadable_recording_waits_for_the_permission() {
    let out = tempfile::tempdir().unwrap();
    let (d, sweep) = sweeping(&[audio_rule(Action::Spawn(program(&out.path().join("run.json"), &[])))]).await;
    let store = common::store(d.dir.path());
    permissions::set(&store, LOCAL, None, false, Write::Confirm).unwrap();
    let id = finished(&sweep, now_ms());
    sweep.pass(now_ms()).await;
    assert_eq!((sweep.counters.rule("r").delivered, sweep.counters.rule("r").waiting), (0, 0));
    assert!(handled(d.dir.path(), "r").is_empty());
    permissions::set(&store, LOCAL, None, true, Write::Confirm).unwrap();
    sweep.pass(now_ms()).await;
    assert_eq!(handled(d.dir.path(), "r"), [id]);
}

#[tokio::test]
async fn a_captions_recording_goes_to_the_rule_of_its_account_once() {
    let out = tempfile::tempdir().unwrap();
    let file = out.path().join("run.json");
    let (d, sweep) = sweeping(&[captions_rule(Action::Spawn(program(&file, &[])))]).await;
    for account in ["a", "b"] {
        d.accounts.add("test-echo", info(account)).unwrap();
    }
    // Both older than the rule's own and readable: either one taken would go first, and the
    // rule's own would wait for its program.
    let end = now_ms();
    captions(&sweep, "test-echo:b", &["t1"], end);
    finished(&sweep, end + 1);
    let id = captions(&sweep, ACCOUNT, &["t1", "t2"], end + 2);
    sweep.pass(now_ms()).await;
    assert_eq!(handled(d.dir.path(), "r"), [id.as_str()]);
    assert_eq!((sweep.counters.rule("r").delivered, sweep.counters.rule("r").waiting), (1, 0));
    wait_for("the run", || file.exists()).await;
    let payload = got(&file);
    assert_eq!(
        (payload["recording"].as_str(), payload["source"].as_str(), payload["account"].as_str(), payload["conversation"].as_str()),
        (Some(id.as_str()), Some("captions"), Some(ACCOUNT), Some("t1"))
    );
    assert_eq!(payload["threads"], serde_json::json!(["t1", "t2"]));
    // Once the program is done, nothing more: neither this one again nor the other two.
    wait_for("the run to end", || sweep.runs.running() == 0).await;
    sweep.pass(now_ms()).await;
    assert_eq!((sweep.counters.rule("r").delivered, sweep.runs.running()), (1, 0));
    assert_eq!(handled(d.dir.path(), "r"), [id]);
}

#[tokio::test]
async fn a_captions_recording_waits_for_the_read_permission_of_each_thread() {
    let out = tempfile::tempdir().unwrap();
    let (d, sweep) = sweeping(&[captions_rule(Action::Spawn(program(&out.path().join("run.json"), &[])))]).await;
    d.accounts.add("test-echo", info("a")).unwrap();
    let store = common::store(d.dir.path());
    // The call's first chat may be read, its second may not.
    permissions::set(&store, ACCOUNT, Some("t2"), false, Write::Confirm).unwrap();
    let id = captions(&sweep, ACCOUNT, &["t1", "t2"], now_ms());
    sweep.pass(now_ms()).await;
    assert_eq!((sweep.counters.rule("r").delivered, sweep.counters.rule("r").waiting), (0, 0));
    assert!(handled(d.dir.path(), "r").is_empty());
    permissions::set(&store, ACCOUNT, Some("t2"), true, Write::Confirm).unwrap();
    sweep.pass(now_ms()).await;
    assert_eq!(handled(d.dir.path(), "r"), [id]);
    assert_eq!(sweep.counters.rule("r").delivered, 1);
}

#[tokio::test]
async fn a_recording_shorter_than_the_minimum_is_skipped_once() {
    use open_mess::recording::{Meta, State};

    let out = tempfile::tempdir().unwrap();
    let (d, sweep) = sweeping(&[audio_rule(Action::Spawn(program(&out.path().join("run.json"), &[])))]).await;
    // Half a minute, under the rule's one.
    let end = now_ms();
    let id = sweep.recordings.create_with(&Meta { state: State::Done, start_ms: end - 30_000, end_ms: Some(end), ..Meta::default() }).unwrap();
    for _ in 0..2 {
        sweep.pass(now_ms()).await;
        let counters = sweep.counters.rule("r");
        assert_eq!((counters.delivered, counters.skipped_short, counters.waiting), (0, 1, 0));
    }
    assert_eq!(handled(d.dir.path(), "r"), [id]);
}

#[tokio::test]
async fn a_damaged_meta_stops_nothing() {
    let out = tempfile::tempdir().unwrap();
    let (d, sweep) = sweeping(&[audio_rule(Action::Spawn(program(&out.path().join("run.json"), &[])))]).await;
    let damaged = sweep.recordings.dir().join("0".repeat(32));
    std::fs::create_dir_all(&damaged).unwrap();
    std::fs::write(damaged.join("meta.json"), "{not json").unwrap();
    let good = finished(&sweep, now_ms());
    sweep.pass(now_ms()).await;
    assert_eq!(handled(d.dir.path(), "r"), [good]);
    assert_eq!(sweep.counters.rule("r").delivered, 1);
}

#[tokio::test]
async fn no_session_and_no_program_marks_nothing() {
    let (d, sweep) = sweeping(&[audio_rule(Action::Channel { fallback_spawn: None })]).await;
    finished(&sweep, now_ms());
    sweep.pass(now_ms()).await;
    let counters = sweep.counters.rule("r");
    assert_eq!((counters.delivered, counters.dropped_no_session, counters.waiting), (0, 1, 1));
    assert!(handled(d.dir.path(), "r").is_empty());
}

#[tokio::test]
async fn an_existing_rule_is_ignored_where_recordings_are_not_supported() {
    // Saved where recordings are kept, then the data folder moved to a system without them.
    let (d, mut sweep) = sweeping(&[audio_rule(Action::Channel { fallback_spawn: None })]).await;
    sweep.supported = false;
    finished(&sweep, now_ms());
    sweep.pass(now_ms()).await;
    assert_eq!(sweep.counters.rule("r"), RuleCounters::default());
    assert!(handled(d.dir.path(), "r").is_empty());
}

/// As the daemon connects them (daemon.rs): the end of a transcription wakes the sweep, and so does
/// the end of a rule's program, long before the five-minute scan. Only Windows keeps recordings.
#[cfg(windows)]
#[tokio::test]
async fn the_daemons_wiring_wakes_the_sweep() {
    use std::sync::atomic::AtomicU8;

    use open_mess::recording::queue::Queue;
    use open_mess::recording::{Meta, Recordings, State, Transcript};
    use open_mess::triggers::Actions;
    use open_mess::triggers::spawn::{RUN_TIMEOUT, Runs};

    let out = tempfile::tempdir().unwrap();
    let file = out.path().join("run.json");
    let d = common::daemon(&[]).await;
    rules::put(&common::store(d.dir.path()), &audio_rule(Action::Spawn(program(&file, &["--sleep", "2000"])))).unwrap();
    let local = d.dir.path().join("local");
    let kept = Recordings::new(&local);
    // Two calls, whose transcriptions are held until the sweep's scan at its start is done.
    let end = now_ms();
    let call = |end: u64| kept.create_with(&Meta { state: State::Waiting, start_ms: end - 300_000, end_ms: Some(end), ..Meta::default() }).unwrap();
    let (first, second) = (call(end), call(end + 1));
    let held = Arc::new(AtomicBool::new(true));
    let gate = Arc::clone(&held);
    let ready = Arc::new(move || if gate.load(Ordering::SeqCst) { Err("held") } else { Ok(()) });
    let engine = Arc::new(|_: &Path, _: Option<&str>, _: &AtomicBool, _: &AtomicU8| Ok(Transcript { language: None, cues: Vec::new() }));
    let nudge = Arc::new(Notify::new());
    let queue = Queue::start(&local, engine, ready, Arc::new(|| None), Arc::clone(&nudge)).unwrap();
    let counters = Counters::default();
    let runs = Runs::new(d.dir.path().join("runs"), RUN_TIMEOUT, counters.clone());
    let actions = Actions { accounts: Arc::clone(&d.accounts), sessions: Sessions::default(), runs };
    let _sweeping = recordings::start(&actions, kept.clone(), counters.clone(), Arc::default(), nudge);
    wait_for("the scan at the start", || counters.to_json()["rules"].get("r").is_some()).await;
    assert_eq!(counters.rule("r"), RuleCounters::default());
    held.store(false, Ordering::SeqCst);
    queue.wake();
    // The second waits for the first program, whose end wakes the sweep again.
    wait_for("both runs", || counters.rule("r").delivered == 2).await;
    let mut both = vec![first, second.clone()];
    both.sort();
    assert_eq!(handled(d.dir.path(), "r"), both);
    wait_for("the second run", || std::fs::read_to_string(&file).is_ok_and(|record| record.contains(&second))).await;
}

#[tokio::test]
async fn the_bus_counters_stay_equal() {
    let out = tempfile::tempdir().unwrap();
    let file = out.path().join("run.json");
    let (d, sweep) = sweeping(&[audio_rule(Action::Spawn(program(&file, &["--sleep", "1000"])))]).await;
    sweep.runs.on_finished(Arc::clone(&sweep.nudge));
    let end = now_ms();
    finished(&sweep, end);
    finished(&sweep, end + 1);
    let (counters, activity, nudge) = (sweep.counters.clone(), Arc::clone(&sweep.activity), Arc::clone(&sweep.nudge));
    // The message engine beside it, on the same activity, fed as the daemon feeds it.
    let bus = Bus::default();
    let _engine = engine::spawn(&bus, Arc::clone(&d.accounts), Arc::new(Recorder::default()), Counters::default(), Arc::clone(&activity), local_time);
    let (modules, queue) = mpsc::channel(8);
    tokio::spawn(bus.clone().forward(queue, Arc::clone(&d.accounts), Arc::clone(&activity)));
    let _sweeping = recordings::spawn(sweep);
    nudge.notify_one();
    let message = NewMessage {
        module: "test-echo".into(),
        account: "a".into(),
        conversation: "c1".into(),
        message: "m1".into(),
        sender: "p1".into(),
        own: false,
        mentions_me: false,
        direct: true,
    };
    modules.send(HostEvent::MessageArrived(message)).await.unwrap();
    // The second waits for the first program, whose end wakes the sweep long before its
    // five-minute scan.
    wait_for("both runs", || counters.rule("r").delivered == 2).await;
    assert_eq!(handled(d.dir.path(), "r").len(), 2);
    // The sweep is no event of the bus: the message is counted once each way, the passes not at
    // all, so an update waiting for the bus to drain is not held up.
    let (received, consumed) = (|| activity.received.load(Ordering::SeqCst), || activity.consumed.load(Ordering::SeqCst));
    wait_for("the message to be consumed", || consumed() > 0).await;
    assert_eq!((received(), consumed()), (1, 1));
}
