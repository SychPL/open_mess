//! Helpers shared by the tests that load modules.

// clippy.toml allows unwrap in #[test] functions only; these helpers are test code too. Each test
// binary compiles this module and uses only some of it.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing, dead_code)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::NaiveTime;
use keyring_core::api::CredentialStore;
use open_mess::accounts::Accounts;
use open_mess::i18n;
use open_mess::modules::{self, Modules};
use open_mess::recording::{Meta, Recordings, Source, State};
use open_mess::store::Store;
use open_mess::tools::Registry;
use open_mess::triggers::Counters;
use open_mess::triggers::channel::Sessions;
use open_mess::triggers::recordings::Sweep;
use open_mess::triggers::spawn::{RUN_TIMEOUT, Runs};
use open_mess::ui::sign_in::SignIns;
use open_mess::ui::sign_in_page;
use open_mess_host::ip_policy::AddressPolicy;
use open_mess_host::{AccountInfo, Engine, HostEvent, ModuleContext, Net, SignInPrompts, limits};
use tempfile::TempDir;
use tokio::sync::mpsc;

/// A module built by `cargo xtask ci` (the wasm build runs before the tests), found from this test
/// binary: `<target>[/<triple>]/<profile>/deps/<test>.exe`, or with the build-dir layout of Cargo
/// 1.100 `<target>/<profile>/build/<package>/<hash>/out/<test>`; the module is
/// `<target>/wasm32-wasip2/<profile>/<name>.wasm`. The profile is the first folder above the binary
/// that has such a module beside it.
pub fn wasm(name: &str) -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let file = format!("{name}.wasm");
    let found = exe.ancestors().skip(1).find_map(|profile| {
        let relative = PathBuf::from("wasm32-wasip2").join(profile.file_name()?).join(&file);
        profile.ancestors().map(|dir| dir.join(&relative)).find(|path| path.exists())
    });
    found.unwrap_or_else(|| panic!("wasm32-wasip2/<profile>/{file} is missing; build the modules first (cargo xtask ci)"))
}

pub fn echo() -> Vec<u8> {
    std::fs::read(wasm("open_mess_test_echo")).unwrap()
}

/// test-echo rebuilt with one more host in its manifest: its padded host list is patched.
pub fn echo_with_another_host() -> Vec<u8> {
    patch(echo(), &format!("{:40}", "localhost"), "localhost extra.example.com")
}

/// test-echo rebuilt with another version in its manifest and nothing else changed: its padded
/// version is patched.
pub fn echo_with_version(version: &str) -> Vec<u8> {
    patch(echo(), &format!("{}{:16}", env!("CARGO_PKG_VERSION"), ""), version)
}

/// Replaces the padded string `from`, which must occur once, with `to` padded to the same length.
fn patch(mut bytes: Vec<u8>, from: &str, to: &str) -> Vec<u8> {
    assert!(to.len() <= from.len(), "{to:?} is longer than the padded {from:?}");
    let at: Vec<usize> = bytes.windows(from.len()).enumerate().filter(|(_, window)| *window == from.as_bytes()).map(|(at, _)| at).collect();
    assert_eq!(at.len(), 1, "{from:?} must occur once in test-echo");
    bytes.splice(at[0]..at[0] + from.len(), format!("{to:width$}", width = from.len()).bytes());
    bytes
}

/// test-echo rebuilt with the same manifest: a custom section appended changes only the file.
pub fn echo_rebuilt() -> Vec<u8> {
    let mut bytes = echo();
    let (name, payload) = (b"rebuild".as_slice(), b"2".as_slice());
    bytes.extend([0, u8::try_from(1 + name.len() + payload.len()).unwrap(), u8::try_from(name.len()).unwrap()]);
    bytes.extend(name);
    bytes.extend(payload);
    bytes
}

/// Puts a module file into the data folder's modules folder.
pub fn install(data_dir: &Path, file: &str, bytes: &[u8]) {
    let dir = data_dir.join("modules");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(file), bytes).unwrap();
}

pub fn store(data_dir: &Path) -> Store {
    Store::open(&data_dir.join("state.sqlite3")).unwrap()
}

/// Stores the window's `language` and settles the process's language from it, as the daemon does
/// at its start. The language is the process's: every daemon of one test file uses the same one
/// (`pl`, but `en` in ui_en.rs), so tests running side by side agree on it.
pub fn set_language(store: &Store, language: &str) {
    store.set_config(i18n::SETTING, language).unwrap();
    i18n::apply_language(store);
}

/// Scans the data folder's modules, sending host events to `events`; sign-in prompts go nowhere.
pub async fn scan_with(store: &Store, engine: &Engine, data_dir: &Path, events: mpsc::Sender<HostEvent>) -> Modules {
    scan_prompting(store, engine, data_dir, events, SignInPrompts::new(mpsc::channel(1).0)).await
}

/// [`scan_with`], with the modules' sign-in prompts sent to `sign_in`.
pub async fn scan_prompting(store: &Store, engine: &Engine, data_dir: &Path, events: mpsc::Sender<HostEvent>, sign_in: SignInPrompts) -> Modules {
    let dir = data_dir.to_path_buf();
    let ctx = move |_: &str| ModuleContext {
        data_dir: dir.clone(),
        events: events.clone(),
        net: Net::new(AddressPolicy::Strict),
        sign_in: sign_in.clone(),
    };
    Modules::scan(store, engine, &data_dir.join("modules"), ctx).await.unwrap()
}

pub async fn scan(store: &Store, engine: &Engine, data_dir: &Path) -> Modules {
    scan_with(store, engine, data_dir, mpsc::channel(64).0).await
}

/// Approves every module file the scan found, as the user would in the window.
pub fn approve_all(store: &Store, modules: &Modules) {
    for info in modules.list() {
        modules::approve(store.conn(), &info.name, &info.file_sha256, &info.manifest_sha256).unwrap();
    }
}

/// Approves every module file installed in `data_dir` and loads them.
pub async fn running(data_dir: &Path, engine: &Engine, events: mpsc::Sender<HostEvent>) -> Modules {
    let store = store(data_dir);
    approve_all(&store, &scan(&store, engine, data_dir).await);
    scan_with(&store, engine, data_dir, events).await
}

pub fn accounts(data_dir: &Path, modules: Modules, credentials: Arc<CredentialStore>) -> Arc<Accounts> {
    Arc::new(Accounts::new(store(data_dir), modules, data_dir.to_path_buf(), credentials))
}

pub struct Daemon {
    pub dir: TempDir,
    pub accounts: Arc<Accounts>,
    pub registry: Registry,
    pub events: mpsc::Receiver<HostEvent>,
    pub credentials: Arc<CredentialStore>,
    /// The modules' sign-in prompts, as the window's side gets them.
    pub sign_ins: SignIns,
}

/// How long the test daemon's sign-in prompts wait for an answer.
pub const SIGN_IN_BUDGET: Duration = Duration::from_secs(5);

/// A daemon's accounts and tools over module files (file name, built module), all approved; its
/// window speaks Polish.
pub async fn daemon(files: &[(&str, &str)]) -> Daemon {
    daemon_in(files, "pl").await
}

/// [`daemon`], with the window's `language` (see [`set_language`]).
pub async fn daemon_in(files: &[(&str, &str)], language: &str) -> Daemon {
    let dir = tempfile::tempdir().unwrap();
    for (file, module) in files {
        install(dir.path(), file, &std::fs::read(wasm(module)).unwrap());
    }
    let engine = Engine::with_limits(limits::for_tests()).unwrap();
    let (sender, events) = mpsc::channel(64);
    let (prompts, requests) = mpsc::channel(8);
    let sign_ins = SignIns::default();
    let store = store(dir.path());
    set_language(&store, language);
    approve_all(&store, &scan(&store, &engine, dir.path()).await);
    let modules = scan_prompting(&store, &engine, dir.path(), sender, SignInPrompts::with_budget(prompts, SIGN_IN_BUDGET)).await;
    let credentials: Arc<CredentialStore> = keyring_core::mock::Store::new().unwrap();
    let accounts = accounts(dir.path(), modules, Arc::clone(&credentials));
    let page_accounts = Arc::clone(&accounts);
    tokio::spawn(sign_ins.clone().forward(requests, move |request| sign_in_page::page_allowed(&page_accounts, request)));
    let mut registry = Registry::new(Instant::now(), Arc::clone(&accounts));
    registry.set_recordings(Recordings::new(&dir.path().join("local")), None);
    Daemon { dir, accounts, registry, events, credentials, sign_ins }
}

pub const ECHO: (&str, &str) = ("echo.wasm", "open_mess_test_echo");

pub fn info(id: &str) -> AccountInfo {
    AccountInfo { id: id.into(), display_name: format!("User {id}") }
}

pub fn now_ms() -> u64 {
    u64::try_from(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis()).unwrap()
}

fn noon() -> NaiveTime {
    NaiveTime::from_hms_opt(12, 0, 0).unwrap()
}

/// A sweep of the daemon's recordings for its recording rules, notifying `sessions`, with runs of
/// its own; its local time is always noon.
pub fn sweep(d: &Daemon, sessions: Sessions) -> Sweep {
    Sweep {
        accounts: Arc::clone(&d.accounts),
        recordings: Recordings::new(&d.dir.path().join("local")),
        sessions,
        runs: Runs::new(d.dir.path().join("runs"), RUN_TIMEOUT, Counters::default()),
        counters: Counters::default(),
        activity: Arc::default(),
        nudge: Arc::default(),
        local_time: noon,
        supported: true,
        sent: Mutex::default(),
    }
}

/// An audio recording, done, five minutes long, that ended at `end_ms`; returns its id.
pub fn finished(sweep: &Sweep, end_ms: u64) -> String {
    sweep.recordings.create_with(&Meta { state: State::Done, start_ms: end_ms - 300_000, end_ms: Some(end_ms), ..Meta::default() }).unwrap()
}

/// A captions recording of `account`, done, five minutes long, that ended at `end_ms`, of a call
/// with the chats `threads` (the first is its conversation); returns its id.
pub fn captions(sweep: &Sweep, account: &str, threads: &[&str], end_ms: u64) -> String {
    let threads: Vec<String> = threads.iter().map(|thread| (*thread).to_owned()).collect();
    let meta = Meta {
        state: State::Done,
        start_ms: end_ms - 300_000,
        end_ms: Some(end_ms),
        source: Source::Captions,
        account: Some(account.into()),
        conversation: threads.first().cloned(),
        threads,
        ..Meta::default()
    };
    sweep.recordings.create_with(&meta).unwrap()
}

/// The recordings `rule` has handled, by id.
pub fn handled(data_dir: &Path, rule: &str) -> Vec<String> {
    let db = rusqlite::Connection::open(data_dir.join("state.sqlite3")).unwrap();
    let mut statement = db.prepare("SELECT recording FROM trigger_recordings WHERE rule = ?1 ORDER BY recording").unwrap();
    statement.query_map([rule], |row| row.get(0)).unwrap().map(Result::unwrap).collect()
}
