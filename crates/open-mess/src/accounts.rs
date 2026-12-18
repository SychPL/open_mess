//! Accounts (spec 8.3, 8.8). Each account belongs to exactly one module, the one that signed it
//! in; its tools and events go to that module only. Account ids are `<module>:<module_account>`,
//! where `module_account` is the module's own id for it.

use std::collections::HashSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use keyring_core::api::CredentialStore;
use open_mess_host::{AccountInfo, Attachment, HostError, ModuleError, ModuleHandle, SessionState};
use rusqlite::OptionalExtension;
use serde_json::Value;
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::Error;
use crate::i18n::{self, Lang};
use crate::modules::{ModuleState, Modules};
use crate::store::Store;
use crate::tools::{ToolError, shared};

/// The longest module account id taken; it becomes part of credential names.
const MAX_ACCOUNT_ID: usize = 256;
/// Display names are cut to this many characters.
const MAX_DISPLAY_NAME: usize = 256;
/// The waits before the restores of accounts left offline: 1, 2, 5 and then every 15 minutes
/// (spec 2026-11-18-account-restore-retry).
pub const RETRY_OFFLINE: [Duration; 4] =
    [Duration::from_secs(60), Duration::from_secs(2 * 60), Duration::from_secs(5 * 60), Duration::from_secs(15 * 60)];
/// The state of an account being removed: no tool reaches it, no module report changes it, and a
/// removal cut short (the daemon stopped) can be run again.
pub const REMOVING: &str = "removing";
/// Why signing in an account again with another one is refused. The texts of a sign-in go to the
/// window only (spec 8.8): they are in its language, the one it had when the sign-in started.
pub fn other_account(lang: Lang) -> &'static str {
    lang.pick(
        "to jest inne konto - zaloguj się kontem, które ponownie logujesz, albo najpierw usuń stare konto i dodaj nowe",
        "this is another account - sign in with the account you are signing in again, or remove the old account first and add the new one",
    )
}

/// Why a module's sign-in can't start: the module does not run.
pub fn not_running(module: &str) -> String {
    match i18n::current() {
        Lang::Pl => format!("moduł {module} nie działa"),
        Lang::En => format!("module {module} is not running"),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    pub id: String,
    pub module: String,
    pub module_account: String,
    pub display_name: String,
    /// `online`, `offline` or `auth-required`, as the module last reported it, or [`REMOVING`].
    pub state: String,
}

pub fn state_name(state: SessionState) -> &'static str {
    match state {
        SessionState::Online => "online",
        SessionState::Offline => "offline",
        SessionState::AuthRequired => "auth-required",
    }
}

/// The accounts table and what the accounts' tools run on: the modules, the data folder and the
/// credential store that holds the modules' secrets.
pub struct Accounts {
    store: Mutex<Store>,
    modules: Modules,
    data_dir: PathBuf,
    credentials: Arc<CredentialStore>,
    /// Held while an attachment is saved and while a removed account's attachments are deleted, so
    /// a download that ends during a removal leaves no file behind.
    attachments: Mutex<()>,
    module_writes: ModuleWrites,
    /// Held for a whole scan of the modules folder: scans run one after the other.
    scans: tokio::sync::Mutex<()>,
    /// See [`Accounts::stuck`].
    stuck_restores: Mutex<HashSet<String>>,
    /// Runs before the modules end their sessions: the captions archive's last read (spec
    /// 2026-11-04-captions-archive, 4.4).
    before_end: OnceLock<BeforeEnd>,
}

/// What runs before the modules in its argument end their sessions.
pub type BeforeEnd = Box<dyn Fn(Vec<ModuleHandle>) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// The block on the modules' write tools (spec 2026-10-29-live-captions, 4.3). While an update's
/// phase A or a scan of the modules folder holds one, no module write tool makes an action and no
/// approved one calls its module; the holder waits for the module calls already running before it
/// ends the modules' sessions, so no join gets in after them.
pub struct ModuleWrites(watch::Sender<WriteCounts>);

#[derive(Clone, Copy, Default)]
struct WriteCounts {
    /// The blocks held: the tools work again only when every holder lifted its own.
    blocks: usize,
    /// Module calls of approved actions running.
    running: usize,
}

impl Default for ModuleWrites {
    fn default() -> ModuleWrites {
        ModuleWrites(watch::Sender::new(WriteCounts::default()))
    }
}

impl ModuleWrites {
    pub fn blocked(&self) -> bool {
        self.0.borrow().blocks > 0
    }

    /// Blocks the module write tools until the guard is dropped.
    pub fn block(&self) -> WriteBlock<'_> {
        self.0.send_modify(|counts| counts.blocks += 1);
        WriteBlock(self)
    }

    /// Returns once no module call of an approved action runs.
    pub async fn finished(&self) {
        let _ = self.0.subscribe().wait_for(|counts| counts.running == 0).await;
    }

    /// A module call of an approved action, counted while the guard lives; None while blocked.
    pub(crate) fn start(&self) -> Option<RunningWrite<'_>> {
        let mut started = false;
        self.0.send_if_modified(|counts| {
            started = counts.blocks == 0;
            if started {
                counts.running += 1;
            }
            started
        });
        // Lazily: a guard made and dropped for a refused start would end a running write's count.
        started.then(|| RunningWrite(self))
    }
}

/// A block of the module write tools; lifted when dropped.
pub struct WriteBlock<'a>(&'a ModuleWrites);

impl Drop for WriteBlock<'_> {
    fn drop(&mut self) {
        self.0.0.send_modify(|counts| counts.blocks = counts.blocks.saturating_sub(1));
    }
}

/// A module call of an approved action that [`ModuleWrites::start`] let in.
pub(crate) struct RunningWrite<'a>(&'a ModuleWrites);

impl Drop for RunningWrite<'_> {
    fn drop(&mut self) {
        self.0.0.send_modify(|counts| counts.running = counts.running.saturating_sub(1));
    }
}

impl Accounts {
    pub fn new(store: Store, modules: Modules, data_dir: PathBuf, credentials: Arc<CredentialStore>) -> Accounts {
        Accounts {
            store: Mutex::new(store),
            modules,
            data_dir,
            credentials,
            attachments: Mutex::new(()),
            module_writes: ModuleWrites::default(),
            scans: tokio::sync::Mutex::new(()),
            stuck_restores: Mutex::new(HashSet::new()),
            before_end: OnceLock::new(),
        }
    }

    /// Sets what runs before every end of the modules' sessions; once.
    pub fn before_end_sessions(&self, hook: BeforeEnd) {
        let _ = self.before_end.set(hook);
    }

    /// The block on the modules' write tools.
    pub fn module_writes(&self) -> &ModuleWrites {
        &self.module_writes
    }

    /// Never held across an await.
    pub(crate) fn store(&self) -> MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn modules(&self) -> &Modules {
        &self.modules
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn list(&self) -> Result<Vec<Account>, Error> {
        let store = self.store();
        let mut statement = store.conn().prepare("SELECT id, module, module_account, display_name, state FROM accounts ORDER BY id")?;
        let accounts = statement.query_map([], account)?.collect::<Result<_, _>>()?;
        Ok(accounts)
    }

    pub fn get(&self, id: &str) -> Result<Option<Account>, Error> {
        let store = self.store();
        let found =
            store.conn().query_row("SELECT id, module, module_account, display_name, state FROM accounts WHERE id = ?1", [id], account).optional()?;
        Ok(found)
    }

    /// Records an account a module signed in (the sign-in flow of milestones E and F2); signing in
    /// again updates its name and state.
    pub fn add(&self, module: &str, info: AccountInfo) -> Result<Account, Error> {
        if info.id.is_empty() || info.id.len() > MAX_ACCOUNT_ID || info.id.chars().any(char::is_control) {
            return Err(Error::Account(format!("module {module} gave an account id that is empty, too long or has control characters")));
        }
        let display_name: String = info.display_name.chars().filter(|c| !c.is_control()).take(MAX_DISPLAY_NAME).collect();
        let account = Account {
            id: format!("{module}:{}", info.id),
            module: module.into(),
            module_account: info.id,
            display_name,
            state: state_name(SessionState::Online).into(),
        };
        // An account being removed stays so: its removal is not undone by a sign-in that ends
        // meanwhile. A new account never takes over a `keep_active` left by an earlier one of its
        // id (spec 2026-11-27-set-status, 3.4); a sign-in again keeps it.
        let store = self.store();
        let known: bool = store.conn().query_row("SELECT EXISTS(SELECT 1 FROM accounts WHERE id = ?1)", [&account.id], |row| row.get(0))?;
        let changed = store.conn().execute(
            "INSERT INTO accounts (id, module, module_account, display_name, state) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (id) DO UPDATE SET display_name = excluded.display_name, state = excluded.state WHERE accounts.state <> ?6",
            [&account.id, &account.module, &account.module_account, &account.display_name, &account.state, REMOVING],
        )?;
        if changed != 0 && !known {
            store.conn().execute("DELETE FROM keep_active WHERE account = ?1", [&account.id])?;
        }
        drop(store);
        if changed == 0 {
            return Err(Error::Account(match i18n::current() {
                Lang::Pl => format!("konto {} jest usuwane", account.id),
                Lang::En => format!("account {} is being removed", account.id),
            }));
        }
        Ok(account)
    }

    /// Signs in an account through its module's own sign-in and adds it (`Dodaj konto`), or signs
    /// in `again` an account the module has (`Zaloguj ponownie`): then the module must sign in
    /// that same account, else nothing changes. A failed sign-in adds nothing. The configuration
    /// window uses the same path with its own cancellation flag. No tool starts a sign-in (spec 8.8).
    pub async fn sign_in(&self, module: &str, again: Option<&str>) -> Result<Account, Error> {
        self.sign_in_attempt(module, again, None).await
    }

    pub(crate) async fn sign_in_attempt(&self, module: &str, again: Option<&str>, cancel: Option<Arc<AtomicBool>>) -> Result<Account, Error> {
        let lang = i18n::current();
        let handle = self.modules.handle(module).ok_or_else(|| Error::Account(not_running(module)))?;
        let expected = match again {
            Some(id) => match self.get(id)? {
                Some(account) if account.module == module && account.state != REMOVING => Some(account),
                _ => {
                    return Err(Error::Account(match lang {
                        Lang::Pl => format!("nie ma konta {id} w module {module}"),
                        Lang::En => format!("no account {id} in module {module}"),
                    }));
                }
            },
            None => None,
        };
        let result = match cancel {
            Some(flag) => handle.sign_in_with_cancel(flag).await,
            None => handle.sign_in().await,
        };
        let failed = |err: &dyn std::fmt::Display| match lang {
            Lang::Pl => format!("logowanie nie powiodło się: {err}"),
            Lang::En => format!("sign-in failed: {err}"),
        };
        // A success the host did not take (cancelled, or out of time) still left the module with
        // a session and secrets: the account gets the clean-up below, under the failure's text.
        let (info, discarded) = match result {
            Ok(info) => (info, None),
            Err(HostError::SignInDiscarded { why, account }) => (account, Some(failed(&ModuleError::Platform(why)))),
            Err(err) => return Err(Error::Account(failed(&err))),
        };
        let removed = |id: &str| match lang {
            Lang::Pl => format!("konto {id} usunięto w trakcie logowania"),
            Lang::En => format!("account {id} was removed during the sign-in"),
        };
        let other_account = other_account(lang);
        // The sign-in took a while: the module may have been turned off or replaced meanwhile, and
        // the account signed in again may have been removed.
        // An account signed in again is only updated, never inserted: one removed meanwhile does
        // not come back.
        let current = self.modules.handle(module).is_some_and(|current| current.same(&handle));
        let refusal = if let Some(text) = &discarded {
            text.clone()
        } else if !current {
            match lang {
                Lang::Pl => format!("moduł {module} wyłączono albo podmieniono w trakcie logowania"),
                Lang::En => format!("module {module} was turned off or replaced during the sign-in"),
            }
        } else if let Some(expected) = &expected {
            if info.id == expected.module_account {
                if self.renew(&expected.id, &info.display_name)? {
                    let renewed = self.get(&expected.id)?.filter(|account| account.state != REMOVING);
                    return renewed.ok_or_else(|| Error::Account(removed(&expected.id)));
                }
                removed(&expected.id)
            } else {
                other_account.to_owned()
            }
        } else {
            match self.add(module, info.clone()) {
                Ok(account) => return Ok(account),
                // Not added (an id it refuses, a state database that refuses the write): an
                // account open_mess does not have loses its session and secrets below.
                Err(err) => err.to_string(),
            }
        };
        match self.get(&format!("{module}:{}", info.id))? {
            // Another account open_mess has: the module now holds its session, so it is online.
            Some(other) if other.state != REMOVING => {
                // A module turned off or replaced meanwhile holds no session of it.
                // Not renewed: its removal began meanwhile, and says so itself.
                if (refusal == other_account || (discarded.is_some() && current)) && self.renew(&other.id, &info.display_name)? {
                    return Err(Error::Account(match lang {
                        Lang::Pl => format!("{refusal} (zalogowano ponownie konto {})", other.id),
                        Lang::En => format!("{refusal} (signed in account {} again)", other.id),
                    }));
                }
            }
            // One open_mess does not have, or one being removed (its removal may have deleted the
            // secrets before the module kept new ones, and skips the sign-out of a module turned
            // off meanwhile): its session and the secrets the module kept go.
            _ => {
                let _ = handle.sign_out(&info.id).await;
                let (credentials, data_dir, module, account) = (Arc::clone(&self.credentials), self.data_dir.clone(), module.to_owned(), info.id);
                let deleted =
                    tokio::task::spawn_blocking(move || open_mess_host::delete_account_secrets(&*credentials, &data_dir, &module, &account))
                        .await
                        .unwrap_or_else(|err| Err(err.to_string()));
                // Said, so the user knows something of that account stayed in Credential Manager
                // (under open_mess/module/<module>).
                if let Err(why) = deleted {
                    return Err(Error::Account(match lang {
                        Lang::Pl => format!("{refusal} (sekretów tamtego konta nie udało się usunąć: {why})"),
                        Lang::En => format!("{refusal} (that account's secrets could not be deleted: {why})"),
                    }));
                }
            }
        }
        Err(Error::Account(refusal))
    }

    /// Marks an account signed in again, with the name its module gave now; false when it is gone
    /// or being removed.
    fn renew(&self, id: &str, display_name: &str) -> Result<bool, Error> {
        let display_name: String = display_name.chars().filter(|c| !c.is_control()).take(MAX_DISPLAY_NAME).collect();
        let changed = self.store().conn().execute(
            "UPDATE accounts SET display_name = ?2, state = ?3 WHERE id = ?1 AND state <> ?4",
            [id, &display_name, state_name(SessionState::Online), REMOVING],
        )?;
        Ok(changed > 0)
    }

    /// Records what a module reported about one of its accounts. Unknown accounts and accounts
    /// being removed are left alone.
    pub fn set_state(&self, module: &str, module_account: &str, state: SessionState) -> Result<(), Error> {
        self.store().conn().execute(
            "UPDATE accounts SET state = ?1 WHERE module = ?2 AND module_account = ?3 AND state <> ?4",
            [state_name(state), module, module_account, REMOVING],
        )?;
        Ok(())
    }

    /// The state agents see: an account whose module does not run is offline (spec 8.3).
    pub fn effective_state(&self, account: &Account) -> String {
        match self.modules.state(&account.module) {
            _ if account.state == REMOVING => REMOVING.into(),
            Some(ModuleState::Active) => account.state.clone(),
            _ => state_name(SessionState::Offline).into(),
        }
    }

    /// Restores every account's session at daemon start, all modules at once.
    pub async fn restore(&self) -> Result<(), Error> {
        self.restore_where(|_| true).await
    }

    /// Reads the modules folder again (spec 8.3; the configuration window asks for it), and
    /// restarts the module `restart` if it was stopped after repeated crashes. Returns the modules
    /// that stopped, started or were replaced. Their accounts' waiting actions expire in the same
    /// step, before any of them can be approved and run on another module than the one that
    /// described them; their sessions are then restored, or marked offline. From before the swap
    /// until the versions that stopped ended their sessions, the module write tools are blocked, so
    /// a new version takes no join before the old one has left (spec 2026-10-29-live-captions, 4.3).
    pub async fn rescan_modules(&self, restart: Option<&str>) -> Result<Vec<String>, Error> {
        // A second scan waits for this one's end, and so never lifts its block.
        let _scan = self.scans.lock().await;
        let found = self.modules.load().await?;
        let block = self.module_writes.block();
        self.module_writes.finished().await;
        let (changed, stopped) = {
            let store = self.store();
            let (changed, stopped) = self.modules.adopt(&store, found, restart)?;
            for module in &changed {
                store.conn().execute(
                    "UPDATE pending SET state = 'expired', args = '', detail = 'its module stopped or was replaced before it was approved'
                     WHERE state = 'waiting' AND account IN (SELECT id FROM accounts WHERE module = ?1)",
                    [module],
                )?;
            }
            (changed, stopped)
        };
        // The versions that stopped leave what others see before they go (spec
        // 2026-10-29-live-captions, 4.3).
        self.end_sessions(&stopped).await;
        drop(stopped);
        drop(block);
        self.restore_where(|account| changed.contains(&account.module)).await?;
        Ok(changed)
    }

    /// Asks each module to end now what other people see of its accounts' sessions (live
    /// captions): `end-sessions` for every account of the module, one at a time, each limited by
    /// the host (spec 2026-10-29-live-captions, 4.3). Before the daemon stops, an update pauses the
    /// modules' events, or a scan drops a module. A module that fails is passed over. The captions
    /// archive reads its sessions first (spec 2026-11-04-captions-archive, 4.4).
    pub async fn end_sessions(&self, handles: &[ModuleHandle]) {
        if let Some(hook) = self.before_end.get() {
            hook(handles.to_vec()).await;
        }
        let Ok(accounts) = self.list() else { return };
        for handle in handles {
            let Ok(manifest) = handle.manifest() else { continue };
            for account in accounts.iter().filter(|account| account.module == manifest.name) {
                let _ = handle.end_sessions(&account.module_account).await;
            }
        }
    }

    /// Restores the accounts of a module the moment it crashes, so that a new instance starts at
    /// once and ends the sessions the crashed one left (spec 2026-10-29-live-captions, 4.3, R3);
    /// the host otherwise starts one only at the module's next call. Runs while the modules do.
    pub async fn restore_after_crashes(self: Arc<Self>) {
        let mut changes = self.modules.changes();
        // Each loaded module and the crashes seen of it.
        let mut seen: Vec<(ModuleHandle, u32)> = Vec::new();
        while changes.changed().await.is_ok() {
            let handles = self.modules.handles();
            seen.retain(|(old, _)| handles.iter().any(|handle| handle.same(old)));
            for handle in handles {
                let crashes = handle.crashes_since_load();
                let before = match seen.iter_mut().find(|(old, _)| old.same(&handle)) {
                    Some((_, count)) => std::mem::replace(count, crashes),
                    None => {
                        seen.push((handle.clone(), crashes));
                        0
                    }
                };
                if crashes > before
                    && handle.state() != open_mess_host::ModuleState::Disabled
                    && let Ok(manifest) = handle.manifest()
                {
                    // A restore that crashes the module each time does not run again after each
                    // crash (spec 2026-11-18-account-restore-retry, 3.4).
                    let offline = state_name(SessionState::Offline);
                    let stuck = |account: &Account| account.state == offline && self.stuck().contains(&account.id);
                    let _ = self.restore_where(|account| account.module == manifest.name && !stuck(account)).await;
                }
            }
        }
    }

    /// Restores the accounts left offline again, with longer and longer waits (spec
    /// 2026-11-18-account-restore-retry): after n rounds in a row that left an account offline, the
    /// n-th of `delays`, the last one over and over. It looks every first delay; a look that finds
    /// no account offline starts the waits over. Only accounts whose module is active; an online
    /// account is never restored again here. Runs while the daemon does.
    pub async fn retry_offline(&self, delays: &[Duration]) {
        let (Some(&tick), Some(&last)) = (delays.first(), delays.last()) else { return };
        let offline = |account: &Account| account.state == state_name(SessionState::Offline) && self.modules.handle(&account.module).is_some();
        let any_offline = || self.list().is_ok_and(|accounts| accounts.iter().any(offline));
        let (mut failed, mut waited) = (0, Duration::ZERO);
        loop {
            tokio::time::sleep(tick).await;
            waited = waited.saturating_add(tick);
            if !any_offline() {
                (failed, waited) = (0, Duration::ZERO);
                continue;
            }
            if waited < delays.get(failed).copied().unwrap_or(last) {
                continue;
            }
            // A scan restores the modules it changed itself. An update or a scan holding the write
            // block is not disturbed, and one that starts now waits for this round as for a write.
            let _scan = self.scans.lock().await;
            let Some(_round) = self.module_writes.start() else { continue };
            waited = Duration::ZERO;
            let _ = self.restore_where(&offline).await;
            failed = if any_offline() { failed.saturating_add(1) } else { 0 };
        }
    }

    /// Restores the sessions of the accounts `pick` picks.
    async fn restore_where(&self, pick: impl Fn(&Account) -> bool) -> Result<(), Error> {
        let mut restores = JoinSet::new();
        for account in self.list()?.into_iter().filter(|account| account.state != REMOVING && pick(account)) {
            match self.modules.handle(&account.module) {
                Some(handle) => {
                    restores.spawn(async move {
                        let answer = handle.restore(&account.module_account).await;
                        (account, handle, answer)
                    });
                }
                None => self.set_state(&account.module, &account.module_account, SessionState::Offline)?,
            }
        }
        while let Some(restored) = restores.join_next().await {
            let Ok((account, handle, answer)) = restored else { continue };
            // A module replaced meanwhile has its own restore; this one's answer is out of date.
            if !self.modules.handle(&account.module).is_some_and(|current| current.same(&handle)) {
                continue;
            }
            if matches!(answer, Err(HostError::Timeout | HostError::Crashed(_))) {
                self.stuck().insert(account.id.clone());
            } else {
                self.stuck().remove(&account.id);
            }
            let state = match answer {
                Ok(()) => SessionState::Online,
                Err(HostError::Module(ModuleError::AuthRequired(_))) => SessionState::AuthRequired,
                Err(err) => {
                    // The module's text is untrusted and may name people: only its kind.
                    tracing::warn!(target: "open_mess::accounts", module = %account.module, kind = error_kind(&err), "an account's session was not restored");
                    SessionState::Offline
                }
            };
            self.set_state(&account.module, &account.module_account, state)?;
        }
        Ok(())
    }

    /// The accounts whose last restore crashed their module (timed out or trapped). The restore
    /// after a crash passes over those still offline: it would crash the module again and again
    /// (`retry_offline` tries them later).
    fn stuck(&self) -> MutexGuard<'_, HashSet<String>> {
        self.stuck_restores.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Writes an attachment downloaded for the account, unless the account is gone or being
    /// removed by now. Blocking.
    pub fn save_attachment(&self, id: &str, attachment: Attachment) -> Result<Value, ToolError> {
        let _saving = self.attachments.lock().unwrap_or_else(PoisonError::into_inner);
        match self.get(id) {
            Ok(Some(account)) if account.state != REMOVING => shared::save_attachment(&self.data_dir, id, attachment),
            Ok(_) => Err(ToolError::Module(format!("account {id:?} was removed"))),
            Err(err) => Err(ToolError::Failed(err.to_string())),
        }
    }

    /// Removes the account (spec 8.8). It is marked [`REMOVING`] first, so no new call reaches
    /// its module; then the module signs it out, after every call already queued for it (a module
    /// runs its calls in order, and no time limit here cuts that wait short, so a queued restore
    /// cannot store a token after the secrets are gone); then its secrets go, and last its
    /// permissions, pending actions, trigger rules, row and attachments. A removal cut short (the
    /// daemon stopped, or the secrets could not be deleted) keeps the marked row, so it can be run
    /// again, and no restore signs the account in again meanwhile.
    pub async fn remove(&self, id: &str) -> Result<(), Error> {
        let account = self.get(id)?.ok_or_else(|| Error::Account(format!("unknown account {id:?}")))?;
        self.store().conn().execute("UPDATE accounts SET state = ?2 WHERE id = ?1", [id, REMOVING])?;
        if let Some(handle) = self.modules.handle(&account.module) {
            // A failed sign-out leaves a session on the server; the account goes anyway. The
            // host's own call limit bounds the call.
            let _ = handle.sign_out(&account.module_account).await;
        }
        let (credentials, data_dir, module, module_account) =
            (Arc::clone(&self.credentials), self.data_dir.clone(), account.module.clone(), account.module_account.clone());
        let deleted = tokio::task::spawn_blocking(move || open_mess_host::delete_account_secrets(&*credentials, &data_dir, &module, &module_account))
            .await
            .unwrap_or_else(|err| Err(err.to_string()));
        if let Err(why) = deleted {
            return Err(Error::Account(format!("cannot delete the account's secrets: {why}")));
        }
        let _saving = self.attachments.lock().unwrap_or_else(PoisonError::into_inner);
        {
            // The row goes last: a removal cut short before it is run again.
            let store = self.store();
            // Signed in again later, the account starts from the default permissions.
            store.conn().execute("DELETE FROM permissions WHERE account = ?1", [id])?;
            store.conn().execute("DELETE FROM pending WHERE account = ?1", [id])?;
            store.conn().execute("DELETE FROM trigger_recordings WHERE rule IN (SELECT id FROM trigger_rules WHERE account = ?1)", [id])?;
            store.conn().execute("DELETE FROM trigger_rules WHERE account = ?1", [id])?;
            store.conn().execute("DELETE FROM trigger_seen WHERE account = ?1", [id])?;
            store.conn().execute("DELETE FROM keep_active WHERE account = ?1", [id])?;
            store.conn().execute("DELETE FROM accounts WHERE id = ?1", [id])?;
        }
        // Best effort: a file an agent still has open stays until the attachments' retention.
        let _ = std::fs::remove_dir_all(shared::attachments_dir(&self.data_dir, id));
        Ok(())
    }
}

/// What kind of error a restore failed with, for the log.
fn error_kind(err: &HostError) -> &'static str {
    match err {
        HostError::Load(_) => "load",
        HostError::Timeout => "timeout",
        HostError::Crashed(_) => "crashed",
        HostError::Closed => "closed",
        HostError::SignInDiscarded { .. } => "discarded",
        HostError::Module(ModuleError::Platform(_)) => "platform",
        HostError::Module(ModuleError::Incompatible(_)) => "incompatible",
        HostError::Module(_) => "module",
    }
}

fn account(row: &rusqlite::Row<'_>) -> rusqlite::Result<Account> {
    Ok(Account { id: row.get(0)?, module: row.get(1)?, module_account: row.get(2)?, display_name: row.get(3)?, state: row.get(4)? })
}

#[cfg(test)]
mod tests {
    use open_mess_host::ip_policy::AddressPolicy;
    use open_mess_host::{Engine, ModuleContext, Net, SignInPrompts};
    use tokio::sync::mpsc;

    use super::*;

    #[tokio::test]
    async fn a_refused_start_leaves_the_running_writes_counted() {
        let writes = ModuleWrites::default();
        let running = writes.start().unwrap();
        let _block = writes.block();
        assert!(writes.start().is_none());
        // The write let in before the block still runs: the block's holder waits for it.
        assert!(tokio::time::timeout(Duration::from_millis(100), writes.finished()).await.is_err());
        drop(running);
        writes.finished().await;
    }

    #[tokio::test]
    async fn an_account_being_removed_is_not_signed_in_again() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.sqlite3")).unwrap();
        let data_dir = dir.path().to_path_buf();
        let ctx = move |_: &str| ModuleContext {
            data_dir: data_dir.clone(),
            events: mpsc::channel(1).0,
            net: Net::new(AddressPolicy::Strict),
            sign_in: SignInPrompts::new(mpsc::channel(1).0),
        };
        let modules = Modules::scan(&store, &Engine::new().unwrap(), &dir.path().join("modules"), ctx).await.unwrap();
        let accounts = Accounts::new(store, modules, dir.path().to_path_buf(), keyring_core::mock::Store::new().unwrap());
        let info = || AccountInfo { id: "a".into(), display_name: "Ann".into() };
        accounts.add("m", info()).unwrap();
        // A removal cut short (the daemon stopped) leaves the row marked.
        accounts.store().conn().execute("UPDATE accounts SET state = ?1", [REMOVING]).unwrap();
        // Neither "Dodaj konto" nor "Zaloguj ponownie" brings it back.
        assert!(accounts.add("m", info()).is_err());
        assert!(!accounts.renew("m:a", "Ann").unwrap());
        assert_eq!(accounts.get("m:a").unwrap().unwrap().state, REMOVING);
    }
}
