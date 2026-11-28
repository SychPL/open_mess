//! Pending actions (spec 8.4-8.6): every write (send, edit, reaction) is an action stored here in
//! all its states, and only [`Pending::decide`] and the write tools run one. `autonomous` runs at
//! once; `confirm` waits for the user's approval (outside an agent's reach) and runs only if the
//! target still matches what the approval showed; `never` is refused.
//!
//! The approval binds to a fingerprint: SHA-256 of the conversation's sorted participant ids and
//! the target message's text, as the module describes them. Before running an approved action the
//! core describes the target again; another fingerprint voids the action (spec 8.6, R5-R7), and so
//! does a write permission set to `never` meanwhile.
//! An action that may have reached the platform without an answer is `uncertain` and never run
//! again by itself (spec 8.5, R7). Nothing here logs or returns message text.
//!
//! A module's own write tool makes an action too (spec 2026-10-29-live-captions, 5.1). It always
//! waits for the user, `autonomous` or not, and its approval binds to the conversation and its
//! title (a meeting's participants change while it runs) and to the tool as its module declared it:
//! a module replaced meanwhile runs only the very tool the approval showed.
//!
//! `set_status` makes an account's action (spec 2026-11-27-set-status, 3.2 and 3.4): under the
//! account's write permission, with no conversation or target, its approval binds to its exact
//! arguments. Its `keep_active` is a row of the `keep_active` table, which a clock here beats.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use open_mess_host::limits::CALL_TIMEOUT;
use open_mess_host::{HostError, ModuleError, ModuleHandle, Target, ToolDecl};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::sync::{Mutex as AsyncMutex, watch};

use crate::Error;
use crate::accounts::{Account, Accounts, REMOVING, RunningWrite};
use crate::permissions::{self, Write};
use crate::tools::{ToolError, extra, find, module, within};
use crate::update::probation;

/// How often `keep_active` beats: the official client's `presencePostHeartbeatIntervalInMs`
/// (docs/protocols/teams.md 12.3); the service lets go about 6 minutes after the last beat.
pub const KEEP_ACTIVE_EVERY: Duration = Duration::from_secs(120);
/// How long an action waits for the user's approval.
pub const APPROVAL_TTL: Duration = Duration::from_secs(10 * 60);
/// Actions waiting for approval per account; more is an error, so a loop can't bury the user.
pub const MAX_WAITING: i64 = 20;
/// Actions in any state are deleted this long after they were created.
pub const RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Finished actions kept per account; past it the oldest go first, uncertain ones last (they warn
/// that a write may have gone out), so an agent writing in a loop can't fill the disk (spec 15).
pub const MAX_KEPT: i64 = 1000;
const EXPIRY_SWEEP: Duration = Duration::from_secs(30);
const RETENTION_SWEEP: Duration = Duration::from_secs(24 * 60 * 60);
/// What the approval shows of the module's description: titles and names, and the target text.
const MAX_NAME: usize = 256;
const MAX_TEXT: usize = 28_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    Send,
    Edit,
    React,
    /// `set_status`: the account's status, no conversation.
    Status,
    /// A module's own write tool, by its full name (`teams_join_captions`).
    ModuleTool(String),
}

/// The `kind` column's mark of a module tool's action: `module:<full name>`.
const MODULE_TOOL: &str = "module:";

impl Kind {
    /// What the `pending` tool and the window call it.
    pub fn name(&self) -> &str {
        match self {
            Kind::Send => "send",
            Kind::Edit => "edit",
            Kind::React => "react",
            Kind::Status => "set_status",
            Kind::ModuleTool(name) => name,
        }
    }

    /// The core write tool that makes it.
    pub fn for_tool(tool: &str) -> Option<Kind> {
        [Kind::Send, Kind::Edit, Kind::React, Kind::Status].into_iter().find(|kind| kind.tool() == tool)
    }

    /// The module's tool that runs it.
    fn tool(&self) -> &str {
        match self {
            Kind::Send => "send",
            Kind::Edit => "edit_message",
            Kind::React => "react",
            Kind::Status => "set_status",
            Kind::ModuleTool(name) => name,
        }
    }

    /// The message the action is about: the one replied to, edited or reacted to.
    fn message<'a>(&self, args: &'a Value) -> Option<&'a str> {
        let key = match self {
            Kind::Send => "reply_to",
            Kind::Edit | Kind::React => "message",
            Kind::Status | Kind::ModuleTool(_) => return None,
        };
        args.get(key).and_then(Value::as_str)
    }

    fn column(&self) -> String {
        match self {
            Kind::ModuleTool(name) => format!("{MODULE_TOOL}{name}"),
            kind => kind.name().to_string(),
        }
    }

    fn parse(column: &str) -> Result<Kind, Error> {
        if let Some(name) = column.strip_prefix(MODULE_TOOL) {
            return Ok(Kind::ModuleTool(name.to_string()));
        }
        [Kind::Send, Kind::Edit, Kind::React, Kind::Status].into_iter().find(|kind| kind.name() == column).ok_or_else(|| bad_row("kind", column))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Waiting,
    /// Approved (or autonomous) and running.
    Approved,
    Done,
    Rejected,
    Expired,
    /// The target changed after the approval, or writing was turned off; nothing was sent.
    Voided,
    /// It may have reached the platform; not run again.
    Uncertain,
    Failed,
}

impl State {
    pub const ALL: [State; 8] =
        [State::Waiting, State::Approved, State::Done, State::Rejected, State::Expired, State::Voided, State::Uncertain, State::Failed];

    pub fn name(self) -> &'static str {
        match self {
            State::Waiting => "waiting",
            State::Approved => "approved",
            State::Done => "done",
            State::Rejected => "rejected",
            State::Expired => "expired",
            State::Voided => "voided",
            State::Uncertain => "uncertain",
            State::Failed => "failed",
        }
    }

    pub(crate) fn parse(name: &str) -> Result<State, Error> {
        State::ALL.into_iter().find(|state| state.name() == name).ok_or_else(|| bad_row("state", name))
    }
}

fn bad_row(what: &str, value: &str) -> Error {
    Error::BadConfig(format!("unknown pending action {what} {value:?}"))
}

/// A waiting action as its approval shows it: the exact account, conversation, participants and
/// content (spec 8.6).
#[derive(Clone, PartialEq, Eq)]
pub struct Preview {
    pub action: String,
    pub kind: Kind,
    /// The account's display name and id.
    pub account: String,
    pub conversation_title: String,
    /// The participants' names; empty for a channel.
    pub participants: Vec<String>,
    /// The text to send, or an edit's new text.
    pub text: Option<String>,
    pub reaction: Option<String>,
    /// The current text of the message replied to, edited or reacted to.
    pub target_text: Option<String>,
    /// That text was longer than an approval shows, so this action can only be rejected.
    pub target_cut: bool,
    /// A module tool's description, from the manifest the user approved, in full.
    pub description: Option<String>,
    /// A module tool's arguments but `conversation`, each as `key: value`, in full.
    pub arguments: Vec<String>,
}

// Hand-written so that a `{:?}` never prints names or text.
impl std::fmt::Debug for Preview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Preview").field("action", &self.action).field("kind", &self.kind).finish_non_exhaustive()
    }
}

/// What a write tool answers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Outcome {
    pub action: String,
    pub state: State,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// The pending actions of a daemon's accounts.
pub struct Pending {
    accounts: Arc<Accounts>,
    /// The waiting actions' previews, oldest first. Only in memory: the actions still waiting when
    /// the daemon stopped expire at its next start ([`Pending::recover`]).
    waiting: Mutex<Vec<Preview>>,
    /// Told whenever the waiting actions change, for the approval queue.
    changed: watch::Sender<()>,
    /// On while an update's new version is checked: no decision is taken.
    probation: probation::Flag,
    /// Held by every change of `keep_active` and every beat, row and module call together, so the
    /// row says what the module did last (spec 2026-11-27-set-status, 3.4).
    keep_active: AsyncMutex<()>,
}

impl Pending {
    pub fn new(accounts: Arc<Accounts>) -> Pending {
        Pending {
            accounts,
            waiting: Mutex::new(Vec::new()),
            changed: watch::Sender::new(()),
            probation: probation::Flag::default(),
            keep_active: AsyncMutex::new(()),
        }
    }

    /// At daemon start: actions left waiting expire (their previews are gone), and actions that
    /// were running may have reached the platform.
    pub fn recover(&self) -> Result<(), Error> {
        let store = self.accounts.store();
        store.conn().execute(
            "UPDATE pending SET state = 'expired', args = '', detail = 'open_mess restarted before it was approved' WHERE state = 'waiting'",
            [],
        )?;
        store.conn().execute(
            "UPDATE pending SET state = 'uncertain', args = '', detail = ?1 WHERE state = 'approved'",
            [format!("open_mess stopped while running it; {CHECK_ANY}")],
        )?;
        Ok(())
    }

    fn previews(&self) -> MutexGuard<'_, Vec<Preview>> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// On while an update's new version is checked (spec 2026-10-27-self-update, 7.2); shared with
    /// the configuration window.
    pub fn probation(&self) -> &probation::Flag {
        &self.probation
    }

    /// The waiting actions, oldest first, as their approvals show them.
    pub fn waiting(&self) -> Vec<Preview> {
        self.previews().clone()
    }

    /// Changes whenever [`Pending::waiting`] does.
    pub fn subscribe(&self) -> watch::Receiver<()> {
        self.changed.subscribe()
    }

    /// Creates the action a core write tool asked for, under the account's or conversation's write
    /// permission: run at once, left waiting for approval, or refused.
    pub async fn create(&self, kind: Kind, account: &str, conversation: &str, args: Value) -> Result<Outcome, ToolError> {
        // A module tool's action never runs at once: [`Pending::create_tool`] makes it.
        if let Kind::ModuleTool(name) = &kind {
            return Err(ToolError::UnknownTool(name.clone()));
        }
        if kind == Kind::Status {
            return self.create_status(account, args).await;
        }
        let account = find(&self.accounts, account)?;
        let write = permissions::effective(&self.accounts.store(), &account.id, Some(conversation)).map_err(failed)?.write;
        match write {
            Write::Never => Err(ToolError::NotAllowed("writing to this conversation is not allowed".into())),
            Write::Autonomous => {
                let action = self.insert(&account, conversation, &kind, &args, "", State::Approved, None)?;
                let (state, detail) = self.execute(&action).await.map_err(failed)?;
                Ok(Outcome { action, state, detail })
            }
            Write::Confirm => {
                if self.count_waiting(&account.id)? >= MAX_WAITING {
                    return Err(too_many());
                }
                let handle = module(&self.accounts, &account)?;
                let target = within(&account.module, handle.describe_target(&account.module_account, conversation, kind.message(&args))).await?;
                let action = self.insert(&account, conversation, &kind, &args, &fingerprint(&target), State::Waiting, Some(&handle))?;
                self.previews().push(preview(&action, kind, &account, &args, target, None));
                self.changed.send_replace(());
                Ok(Outcome { action, state: State::Waiting, detail: None })
            }
        }
    }

    /// `set_status`'s action, under the account's own write permission (spec 2026-11-27-set-status,
    /// 3.2): run at once, left waiting with its exact arguments, or refused. A waiting one needs the
    /// account's module running now, as `send`'s does.
    async fn create_status(&self, account: &str, args: Value) -> Result<Outcome, ToolError> {
        let account = find(&self.accounts, account)?;
        // Bound first: the store's lock is not held across the module call.
        let write = permissions::effective(&self.accounts.store(), &account.id, None).map_err(failed)?.write;
        match write {
            Write::Never => Err(ToolError::NotAllowed(STATUS_NOT_ALLOWED.into())),
            Write::Autonomous => {
                let action = self.insert(&account, "", &Kind::Status, &args, "", State::Approved, None)?;
                let (state, detail) = self.execute(&action).await.map_err(failed)?;
                Ok(Outcome { action, state, detail })
            }
            Write::Confirm => {
                if self.count_waiting(&account.id)? >= MAX_WAITING {
                    return Err(too_many());
                }
                let handle = module(&self.accounts, &account)?;
                let action = self.insert(&account, "", &Kind::Status, &args, STATUS_FINGERPRINT, State::Waiting, Some(&handle))?;
                self.previews().push(status_preview(&action, &account, &args));
                self.changed.send_replace(());
                Ok(Outcome { action, state: State::Waiting, detail: None })
            }
        }
    }

    /// Creates the action a module's write tool `name`, declared as `decl`, asked for: left waiting
    /// for the user's approval under `confirm` and `autonomous` alike, refused under `never`.
    pub(crate) async fn create_tool(
        &self,
        name: &str,
        decl: &ToolDecl,
        account: &str,
        conversation: &str,
        args: Value,
    ) -> Result<Outcome, ToolError> {
        let account = find(&self.accounts, account)?;
        if permissions::effective(&self.accounts.store(), &account.id, Some(conversation)).map_err(failed)?.write == Write::Never {
            return Err(ToolError::NotAllowed("writing to this conversation is not allowed".into()));
        }
        if self.count_waiting(&account.id)? >= MAX_WAITING {
            return Err(too_many());
        }
        let handle = module(&self.accounts, &account)?;
        let target = within(&account.module, handle.describe_target(&account.module_account, conversation, None)).await?;
        // The modules may have started to change while the module described the target: from then
        // on no action is made (a swap meanwhile is refused by `insert` too).
        if self.accounts.module_writes().blocked() {
            return Err(ToolError::Failed(MODULES_CHANGING.into()));
        }
        let kind = Kind::ModuleTool(name.into());
        let fingerprint = tool_fingerprint(conversation, &target, decl);
        let action = self.insert(&account, conversation, &kind, &args, &fingerprint, State::Waiting, Some(&handle))?;
        self.previews().push(preview(&action, kind, &account, &args, target, Some(decl)));
        self.changed.send_replace(());
        Ok(Outcome { action, state: State::Waiting, detail: None })
    }

    /// The actions in `state`, over all accounts.
    pub fn count(&self, state: State) -> Result<usize, Error> {
        let count: i64 = self.accounts.store().conn().query_row("SELECT COUNT(*) FROM pending WHERE state = ?1", [state.name()], |row| row.get(0))?;
        Ok(usize::try_from(count).unwrap_or_default())
    }

    fn count_waiting(&self, account: &str) -> Result<i64, ToolError> {
        let count: i64 = self
            .accounts
            .store()
            .conn()
            .query_row("SELECT COUNT(*) FROM pending WHERE account = ?1 AND state = 'waiting'", [account], |row| row.get(0))
            .map_err(failed)?;
        Ok(count)
    }

    /// Stores a new action; a waiting one only while the account has fewer than [`MAX_WAITING`],
    /// and only while `described_by`, the module that described it for its approval, is still the
    /// account's module.
    #[allow(clippy::too_many_arguments)]
    fn insert(
        &self,
        account: &Account,
        conversation: &str,
        kind: &Kind,
        args: &Value,
        fingerprint: &str,
        state: State,
        described_by: Option<&ModuleHandle>,
    ) -> Result<String, ToolError> {
        let action = new_id()?;
        // Checked under the store lock, which a module swap holds while it expires the waiting
        // actions (Accounts::rescan_modules): no action described by the old module is stored
        // after that.
        let store = self.accounts.store();
        let replaced = |handle: &ModuleHandle| !self.accounts.modules().handle(&account.module).is_some_and(|current| current.same(handle));
        if described_by.is_some_and(replaced) {
            return Err(ToolError::Module(format!("module {} was replaced while the action was prepared - try again", account.module)));
        }
        let inserted = store
            .conn()
            .execute(
                "INSERT INTO pending (id, account, conversation, kind, args, fingerprint, state, created_ms)
                 SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8
                 WHERE ?7 <> 'waiting' OR (SELECT COUNT(*) FROM pending WHERE account = ?2 AND state = 'waiting') < ?9",
                rusqlite::params![
                    action,
                    account.id,
                    conversation,
                    kind.column(),
                    args.to_string(),
                    fingerprint,
                    state.name(),
                    now_ms(),
                    MAX_WAITING
                ],
            )
            .map_err(failed)?;
        if inserted == 0 {
            return Err(too_many());
        }
        // Best effort: the action is stored, and the next one tries again.
        let _ = store.conn().execute(
            "DELETE FROM pending WHERE rowid IN (SELECT rowid FROM pending WHERE account = ?1 AND state NOT IN ('waiting', 'approved')
             ORDER BY state = 'uncertain' DESC, created_ms DESC, rowid DESC LIMIT -1 OFFSET ?2)",
            rusqlite::params![account.id, MAX_KEPT],
        );
        Ok(action)
    }

    /// The user's decision on a waiting action; an approved one runs before this returns. A
    /// decision on an action that is no longer waiting changes nothing and returns its state.
    /// Only the approval UI, the configuration window (milestone E) and tests call this. Refused
    /// while an update's new version is checked: the action keeps waiting.
    pub async fn decide(&self, action: &str, approve: bool) -> Result<State, Error> {
        if self.probation.get() {
            return Err(Error::UpdateInProgress);
        }
        let decided = if approve { State::Approved } else { State::Rejected };
        let now = now_ms();
        // The text stays only while the action can still run.
        let changed = self.accounts.store().conn().execute(
            "UPDATE pending SET state = ?2, decided_ms = ?3, args = CASE WHEN ?2 = 'approved' THEN args ELSE '' END
             WHERE id = ?1 AND state = 'waiting' AND created_ms > ?4",
            rusqlite::params![action, decided.name(), now, now.saturating_sub(ttl_ms())],
        )?;
        if changed == 0 {
            self.expire_due()?;
            return self.state(action);
        }
        self.forget(action);
        if approve { Ok(self.execute(action).await?.0) } else { Ok(State::Rejected) }
    }

    /// The `pending` tool: the newest actions first, never their text.
    pub fn list(&self, account: Option<&str>, state: Option<State>, limit: u32) -> Result<Value, ToolError> {
        let store = self.accounts.store();
        let mut statement = store
            .conn()
            .prepare(
                "SELECT id, account, conversation, kind, state, created_ms, decided_ms, detail FROM pending
                 WHERE (?1 IS NULL OR account = ?1) AND (?2 IS NULL OR state = ?2) ORDER BY created_ms DESC, rowid DESC LIMIT ?3",
            )
            .map_err(failed)?;
        let rows = statement
            .query_map(rusqlite::params![account, state.map(State::name), limit], |row| {
                let mut item = Map::new();
                for (index, key) in ["action", "account", "conversation", "kind", "state"].into_iter().enumerate() {
                    let value: String = row.get(index)?;
                    // A module tool's action by the tool's name, as the agent called it.
                    let value = if key == "kind" { value.strip_prefix(MODULE_TOOL).map(str::to_string).unwrap_or(value) } else { value };
                    item.insert(key.into(), value.into());
                }
                item.insert("created".into(), time(row.get(5)?).into());
                if let Some(decided) = row.get::<_, Option<i64>>(6)? {
                    item.insert("decided".into(), time(decided).into());
                }
                if let Some(detail) = row.get::<_, Option<String>>(7)? {
                    item.insert("detail".into(), detail.into());
                }
                Ok(Value::Object(item))
            })
            .map_err(failed)?;
        let items = rows.collect::<Result<Vec<_>, _>>().map_err(failed)?;
        Ok(json!({ "items": items }))
    }

    /// An action's state.
    pub fn state(&self, action: &str) -> Result<State, Error> {
        let state: Option<String> =
            self.accounts.store().conn().query_row("SELECT state FROM pending WHERE id = ?1", [action], |row| row.get(0)).optional()?;
        State::parse(&state.ok_or_else(|| Error::UnknownAction(action.into()))?)
    }

    fn forget(&self, action: &str) {
        let mut previews = self.previews();
        let before = previews.len();
        previews.retain(|preview| preview.action != action);
        if previews.len() != before {
            self.changed.send_replace(());
        }
    }

    /// Runs an approved action and records how it ended.
    async fn execute(&self, action: &str) -> Result<(State, Option<String>), Error> {
        let row = self.accounts.store().conn().query_row(
            "SELECT account, conversation, kind, args, fingerprint FROM pending WHERE id = ?1 AND state = 'approved'",
            [action],
            |row| Ok(Row { account: row.get(0)?, conversation: row.get(1)?, kind: row.get(2)?, args: row.get(3)?, fingerprint: row.get(4)? }),
        )?;
        let (state, detail) = self.run(&row, Kind::parse(&row.kind)?).await;
        self.accounts.store().conn().execute(
            "UPDATE pending SET state = ?2, detail = ?3, args = '' WHERE id = ?1 AND state = 'approved'",
            rusqlite::params![action, state.name(), detail],
        )?;
        Ok((state, detail))
    }

    async fn run(&self, row: &Row, kind: Kind) -> (State, Option<String>) {
        if kind == Kind::Status {
            return self.run_status(row).await;
        }
        let account = match find(&self.accounts, &row.account) {
            Ok(account) => account,
            Err(_) => return (State::Failed, Some("the account was removed".into())),
        };
        let handle = match module(&self.accounts, &account) {
            Ok(handle) => handle,
            Err(err) => return (State::Failed, Some(err.to_string())),
        };
        // An autonomous action was never shown, so there is nothing to compare.
        if !row.fingerprint.is_empty() {
            let args = serde_json::from_str::<Value>(&row.args).unwrap_or_default();
            match describe(&self.accounts, &account, &row.conversation, kind.message(&args)).await {
                Err(err) => return (State::Failed, Some(format!("cannot check the target: {err}"))),
                Ok(target) => match &kind {
                    Kind::ModuleTool(_)
                        if row.fingerprint.split_once('/').map(|(title, _)| title) != Some(&title_fingerprint(&row.conversation, &target)) =>
                    {
                        return (State::Voided, Some(TITLE_CHANGED.into()));
                    }
                    Kind::ModuleTool(_) => {}
                    _ if fingerprint(&target) != row.fingerprint => return (State::Voided, Some(VOIDED.into())),
                    _ => {}
                },
            }
        }
        // The user may have turned writing off while the action waited.
        match permissions::effective(&self.accounts.store(), &account.id, Some(&row.conversation)) {
            Err(err) => return (State::Failed, Some(format!("cannot check the write permission: {err}"))),
            Ok(effective) if effective.write == Write::Never => return (State::Voided, Some(NOT_ALLOWED.into())),
            Ok(_) => {}
        }
        let (handle, tool, _running) = match &kind {
            Kind::ModuleTool(name) => match self.module_tool(&account, name, &row.fingerprint) {
                Ok((handle, tool, running)) => (handle, tool, Some(running)),
                Err(why) => return (State::Failed, Some(why)),
            },
            kind => (handle, kind.tool().to_string(), None),
        };
        let module_name = &account.module;
        match tokio::time::timeout(CALL_TIMEOUT, handle.call(&account.module_account, &tool, &row.args)).await {
            // What the module returns besides success is not needed, and never shown.
            Ok(Ok(_)) => (State::Done, None),
            Ok(Err(HostError::Module(ModuleError::Uncertain(why)))) => (State::Uncertain, Some(format!("module {module_name}: {why}; {CHECK}"))),
            Ok(Err(HostError::Module(err))) => (State::Failed, Some(format!("module {module_name}: {err}"))),
            // The request may have gone out before the module stopped, or still go out from its queue.
            Ok(Err(HostError::Timeout | HostError::Crashed(_))) | Err(_) => {
                (State::Uncertain, Some(format!("module {module_name} did not answer in time; {CHECK}")))
            }
            Ok(Err(err)) => (State::Failed, Some(format!("module {module_name}: {err}"))),
        }
    }

    /// Runs an approved `set_status` (spec 2026-11-27-set-status, 3.2 and 3.4): not when its own
    /// `until` has passed or the account's writing was turned off; a `keep_active` change under
    /// [`Pending::keep_active`], its row changed with the module's call.
    async fn run_status(&self, row: &Row) -> (State, Option<String>) {
        let args = serde_json::from_str::<Value>(&row.args).unwrap_or_default();
        let passed = args.get("until").and_then(Value::as_str).and_then(until_ms).is_some_and(|until| until <= now_ms());
        if passed {
            return (State::Voided, Some(UNTIL_PASSED.into()));
        }
        let account = match find(&self.accounts, &row.account) {
            Ok(account) => account,
            Err(_) => return (State::Failed, Some("the account was removed".into())),
        };
        match permissions::effective(&self.accounts.store(), &account.id, None) {
            Err(err) => return (State::Failed, Some(format!("cannot check the write permission: {err}"))),
            Ok(effective) if effective.write == Write::Never => return (State::Voided, Some(STATUS_WRITING_OFF.into())),
            Ok(_) => {}
        }
        let keep = args.get("keep_active").and_then(Value::as_bool);
        let _lock = match keep {
            Some(_) => Some(self.keep_active.lock().await),
            None => None,
        };
        match keep {
            // Off from here on, whatever the module answers.
            Some(false) => {
                let _ = self.accounts.store().conn().execute("DELETE FROM keep_active WHERE account = ?1", [&account.id]);
            }
            // The row goes in before the module's call: removing the account or refusing its writing
            // meanwhile deletes it, which the check after the call sees.
            Some(true) => {
                let until = args.get("until").and_then(Value::as_str).and_then(until_ms);
                let kept = self.accounts.store().conn().execute(KEEP_ACTIVE_INSERT, rusqlite::params![account.id, until, REMOVING]);
                if !kept.is_ok_and(|rows| rows == 1) {
                    return (State::Voided, Some(KEEP_ACTIVE_REFUSED.into()));
                }
            }
            None => {}
        }
        let outcome = self.call_status(&account, &row.args).await;
        if keep != Some(true) {
            return outcome;
        }
        let still = self.keep_active(&account.id).is_ok_and(|until| until.is_some());
        if outcome.0 == State::Done && still {
            return outcome;
        }
        // Failed, uncertain, or the row went meanwhile: nothing keeps beating, and the endpoint goes.
        let _ = self.accounts.store().conn().execute("DELETE FROM keep_active WHERE account = ?1", [&account.id]);
        let _ = self.call_status(&account, KEEP_ACTIVE_OFF).await;
        match outcome.0 {
            State::Done => (State::Voided, Some(KEEP_ACTIVE_REFUSED.into())),
            _ => outcome,
        }
    }

    /// The account's module's `set_status` with `args`, as a write's call ends.
    async fn call_status(&self, account: &Account, args: &str) -> (State, Option<String>) {
        let handle = match module(&self.accounts, account) {
            Ok(handle) => handle,
            Err(err) => return (State::Failed, Some(err.to_string())),
        };
        let module_name = &account.module;
        match tokio::time::timeout(CALL_TIMEOUT, handle.call(&account.module_account, "set_status", args)).await {
            Ok(Ok(_)) => (State::Done, None),
            Ok(Err(HostError::Module(ModuleError::Uncertain(why)))) => {
                (State::Uncertain, Some(format!("module {module_name}: {why}; {CHECK_STATUS}")))
            }
            Ok(Err(HostError::Module(err))) => (State::Failed, Some(format!("module {module_name}: {err}"))),
            Ok(Err(HostError::Timeout | HostError::Crashed(_))) | Err(_) => {
                (State::Uncertain, Some(format!("module {module_name} did not answer in time; {CHECK_STATUS}")))
            }
            Ok(Err(err)) => (State::Failed, Some(format!("module {module_name}: {err}"))),
        }
    }

    /// Whether `account` has `keep_active` on, and until when (spec 2026-11-27-set-status, 3.4);
    /// a row past its `until` is off.
    pub fn keep_active(&self, account: &str) -> Result<Option<Option<i64>>, Error> {
        let until: Option<Option<i64>> =
            self.accounts.store().conn().query_row("SELECT until_ms FROM keep_active WHERE account = ?1", [account], |row| row.get(0)).optional()?;
        Ok(until.filter(|until| until.is_none_or(|until| until > now_ms())))
    }

    /// Tells the module to end `keep_active` at once, best effort, after the row went with writing
    /// set to never (spec 2026-11-27-set-status, 3.4): the status comes back without waiting for the
    /// service to let the endpoint go. A no-op outside the runtime or while the row is back.
    pub fn keep_active_off(self: &Arc<Self>, account: &str) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
        let (pending, id) = (Arc::clone(self), account.to_owned());
        runtime.spawn(async move {
            let _lock = pending.keep_active.lock().await;
            if pending.keep_active(&id).ok().flatten().is_some() {
                return;
            }
            let Some(account) = pending.accounts.get(&id).ok().flatten() else { return };
            if pending.accounts.effective_state(&account) != ONLINE {
                return;
            }
            let Some(_running) = pending.accounts.module_writes().start() else { return };
            let _ = pending.call_status(&account, KEEP_ACTIVE_OFF).await;
        });
    }

    /// Beats every account with `keep_active` on, then waits `every`, for the daemon's lifetime.
    pub async fn keep_active_clock(self: Arc<Self>, every: Duration) {
        loop {
            tokio::time::sleep(every).await;
            self.beat().await;
        }
    }

    /// One round of the clock (spec 2026-11-27-set-status, 3.4): a row past its `until`, of an
    /// account gone or with writing off is deleted (the module told to stop where it can be); an
    /// online account with a running module gets one beat; any other keeps its row for later.
    pub async fn beat(&self) {
        let rows: Vec<String> = {
            let store = self.accounts.store();
            let Ok(mut statement) = store.conn().prepare("SELECT account FROM keep_active ORDER BY account") else { return };
            statement.query_map([], |row| row.get(0)).map(|rows| rows.filter_map(Result::ok).collect()).unwrap_or_default()
        };
        for id in rows {
            let _lock = self.keep_active.lock().await;
            // Looked up again under the lock: the row may have gone meanwhile.
            let until: Option<Option<i64>> =
                self.accounts.store().conn().query_row("SELECT until_ms FROM keep_active WHERE account = ?1", [&id], |row| row.get(0)).ok();
            let Some(until) = until else { continue };
            let account = self.accounts.get(&id).ok().flatten().filter(|account| account.state != REMOVING);
            let never = permissions::effective(&self.accounts.store(), &id, None).map_or(true, |effective| effective.write == Write::Never);
            let passed = until.is_some_and(|until| until <= now_ms());
            if account.is_none() || never || passed {
                let _ = self.accounts.store().conn().execute("DELETE FROM keep_active WHERE account = ?1", [&id]);
                if let Some(account) = account.filter(|account| self.accounts.effective_state(account) == ONLINE)
                    && let Some(_running) = self.accounts.module_writes().start()
                {
                    let _ = self.call_status(&account, KEEP_ACTIVE_OFF).await;
                }
                continue;
            }
            let Some(account) = account.filter(|account| self.accounts.effective_state(account) == ONLINE) else { continue };
            // Not while the modules change: the next round beats.
            let Some(_running) = self.accounts.module_writes().start() else { continue };
            let (state, _) = self.call_status(&account, KEEP_ACTIVE_ON).await;
            if state != State::Done {
                tracing::warn!(target: "open_mess::pending", module = %account.module, state = state.name(), "keep_active beat failed");
            }
        }
    }

    /// The module and the tool an approved action of module tool `name` calls, its call counted
    /// while the guard lives: none while the modules change (spec 2026-10-29-live-captions, 4.3),
    /// and only the very tool the approval showed.
    fn module_tool(&self, account: &Account, name: &str, fingerprint: &str) -> Result<(ModuleHandle, String, RunningWrite<'_>), String> {
        let running = self.accounts.module_writes().start().ok_or(MODULES_CHANGING)?;
        // Looked up again under the guard: no swap of the module comes between this and the call.
        let handle = module(&self.accounts, account).map_err(|err| err.to_string())?;
        let manifest = handle.manifest().map_err(|err| err.to_string())?;
        let decl = manifest.extra_tools.into_iter().find(|decl| extra::full_name(&account.module, &decl.name) == name);
        match decl {
            Some(decl) if fingerprint.split_once('/').is_some_and(|(_, approved)| approved == declared(&decl)) => Ok((handle, decl.name, running)),
            _ => Err(TOOL_CHANGED.into()),
        }
    }

    /// Expires the actions that waited longer than [`APPROVAL_TTL`], and forgets the previews of
    /// actions that are no longer waiting (an account removed meanwhile).
    pub fn expire_due(&self) -> Result<(), Error> {
        // Taken first: an action created meanwhile adds its preview only after the ids are read.
        let mut previews = self.previews();
        let store = self.accounts.store();
        store.conn().execute(
            "UPDATE pending SET state = 'expired', args = '', detail = 'not approved in time' WHERE state = 'waiting' AND created_ms <= ?1",
            [now_ms().saturating_sub(ttl_ms())],
        )?;
        let mut statement = store.conn().prepare("SELECT id FROM pending WHERE state = 'waiting'")?;
        let waiting: Vec<String> = statement.query_map([], |row| row.get(0))?.collect::<Result<_, _>>()?;
        let before = previews.len();
        previews.retain(|preview| waiting.contains(&preview.action));
        if previews.len() != before {
            self.changed.send_replace(());
        }
        Ok(())
    }

    /// Deletes actions older than [`RETENTION`].
    pub fn delete_old(&self) -> Result<(), Error> {
        let cutoff = now_ms().saturating_sub(i64::try_from(RETENTION.as_millis()).unwrap_or(i64::MAX));
        self.accounts.store().conn().execute("DELETE FROM pending WHERE created_ms < ?1", [cutoff])?;
        Ok(())
    }

    /// Expires waiting actions every 30 s and deletes old ones daily, for the daemon's lifetime.
    pub async fn sweep(self: Arc<Self>) {
        let mut expiry = tokio::time::interval(EXPIRY_SWEEP);
        let mut retention = tokio::time::interval(RETENTION_SWEEP);
        loop {
            // ponytail: a failed sweep is tried again on the next tick; reported once a log sink exists.
            tokio::select! {
                _ = expiry.tick() => { let _ = self.expire_due(); }
                _ = retention.tick() => { let _ = self.delete_old(); }
            }
        }
    }
}

/// An approved action as stored.
struct Row {
    account: String,
    conversation: String,
    kind: String,
    /// The module tool's arguments, JSON.
    args: String,
    /// Empty for an autonomous action.
    fingerprint: String,
}

const VOIDED: &str = "the participants or the target message changed after the approval; nothing was sent";
const TITLE_CHANGED: &str = "the conversation's title changed after the approval; nothing was done";
const TOOL_CHANGED: &str = "the module's tool changed after the approval; nothing was done";
/// Why a module write tool is refused while an update's phase A or a scan of the modules folder runs.
pub(crate) const MODULES_CHANGING: &str = "the modules are being updated or reloaded; nothing was done - try again shortly";
const NOT_ALLOWED: &str = "writing to this conversation is not allowed any more; nothing was sent";
const CHECK: &str = "it may have reached the platform - check the conversation before trying again";
const CHECK_ANY: &str = "it may have reached the platform - check the conversation or the status before trying again";
const CHECK_STATUS: &str = "it may have reached the platform - check with get_status before trying again";
const STATUS_NOT_ALLOWED: &str = "changing this account's status is not allowed";
const STATUS_WRITING_OFF: &str = "changing this account's status is not allowed any more; nothing was changed";
const UNTIL_PASSED: &str = "the time in until has passed; nothing was changed";
const KEEP_ACTIVE_REFUSED: &str = "writing was turned off or the account was removed meanwhile; keep_active is off";
/// What a waiting `set_status` binds to: its exact arguments, kept with it (spec 3.2).
const STATUS_FINGERPRINT: &str = "status";
const KEEP_ACTIVE_ON: &str = r#"{"keep_active":true}"#;
const KEEP_ACTIVE_OFF: &str = r#"{"keep_active":false}"#;
const ONLINE: &str = "online";
/// A `keep_active` row, only for an account that is there and may write (spec 3.4).
const KEEP_ACTIVE_INSERT: &str = "INSERT INTO keep_active (account, until_ms) SELECT ?1, ?2
     WHERE EXISTS (SELECT 1 FROM accounts WHERE id = ?1 AND state <> ?3)
     AND COALESCE((SELECT write FROM permissions WHERE account = ?1 AND conversation = ''), 'confirm') <> 'never'
     ON CONFLICT (account) DO UPDATE SET until_ms = excluded.until_ms";

/// An RFC 3339 time as epoch milliseconds.
fn until_ms(text: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(text).ok().map(|at| at.timestamp_millis())
}

/// What a waiting `set_status` shows: one line per argument, the message last (spec 3.2).
fn status_preview(action: &str, account: &Account, args: &Value) -> Preview {
    let arg = |key: &str| args.get(key).and_then(Value::as_str);
    let mut lines = Vec::new();
    if let Some(availability) = arg("availability") {
        lines.push(format!("availability: {availability}"));
    }
    match args.get("keep_active").and_then(Value::as_bool) {
        Some(true) => lines.push(format!("keep_active: on until {}", arg("until").unwrap_or("turned off"))),
        Some(false) => lines.push("keep_active: off".into()),
        None => {
            if let Some(until) = arg("until") {
                lines.push(format!("until: {until}"));
            }
        }
    }
    match arg("message") {
        Some("") => lines.push("message: (cleared)".into()),
        Some(message) => lines.push(format!("message: {message}")),
        None => {}
    }
    Preview {
        action: action.into(),
        kind: Kind::Status,
        account: format!("{} ({})", account.display_name, account.id),
        conversation_title: String::new(),
        participants: Vec::new(),
        text: Some(lines.join("\n")),
        reaction: None,
        target_text: None,
        target_cut: false,
        description: None,
        arguments: Vec::new(),
    }
}

fn failed(err: impl std::fmt::Display) -> ToolError {
    ToolError::Failed(err.to_string())
}

fn too_many() -> ToolError {
    ToolError::NotAllowed("too many actions waiting for approval".into())
}

fn ttl_ms() -> i64 {
    i64::try_from(APPROVAL_TTL.as_millis()).unwrap_or(i64::MAX)
}

/// Milliseconds since 1970 as RFC 3339, UTC.
pub(crate) fn time(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).map(|time| time.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)).unwrap_or_default()
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| i64::try_from(since.as_millis()).unwrap_or(i64::MAX))
}

fn new_id() -> Result<String, ToolError> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(failed)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

async fn describe(accounts: &Accounts, account: &Account, conversation: &str, message: Option<&str>) -> Result<Target, ToolError> {
    let handle = module(accounts, account)?;
    within(&account.module, handle.describe_target(&account.module_account, conversation, message)).await
}

/// What a module tool's approval binds to: the conversation and its title, then, after a `/`, the
/// tool as the module declared it. Not the participants: a meeting's change while it runs, and
/// they don't say whose words a tool reads (spec 2026-10-29-live-captions, 5.1, R6).
fn tool_fingerprint(conversation: &str, target: &Target, decl: &ToolDecl) -> String {
    format!("{}/{}", title_fingerprint(conversation, target), declared(decl))
}

fn title_fingerprint(conversation: &str, target: &Target) -> String {
    crate::modules::sha256_hex(json!([conversation, target.conversation_title]).to_string().as_bytes())
}

fn declared(decl: &ToolDecl) -> String {
    crate::modules::sha256_hex(json!([decl.name, decl.description, decl.input_schema, decl.writes]).to_string().as_bytes())
}

/// SHA-256 of the sorted participant ids and the target text: what an approval binds to.
fn fingerprint(target: &Target) -> String {
    let mut ids: Vec<&str> = target.participants.iter().map(|participant| participant.id.as_str()).collect();
    ids.sort_unstable();
    crate::modules::sha256_hex(json!([ids, target.target_text]).to_string().as_bytes())
}

fn cut(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// What the approval shows; `tool` is a module tool's declaration.
fn preview(action: &str, kind: Kind, account: &Account, args: &Value, target: Target, tool: Option<&ToolDecl>) -> Preview {
    let arg = |key: &str| args.get(key).and_then(Value::as_str).map(str::to_owned).filter(|_| tool.is_none());
    // Each in full: they fit the 16 KiB of a module tool's arguments (extra.rs).
    let arguments = args.as_object().into_iter().flatten().filter(|(key, _)| tool.is_some() && *key != "conversation");
    let arguments = arguments.map(|(key, value)| match value {
        Value::String(text) => format!("{key}: {text}"),
        other => format!("{key}: {other}"),
    });
    Preview {
        action: action.into(),
        kind,
        account: format!("{} ({})", account.display_name, account.id),
        conversation_title: cut(&target.conversation_title, MAX_NAME),
        participants: target.participants.iter().map(|participant| cut(&participant.display_name, MAX_NAME)).collect(),
        text: arg("text"),
        reaction: arg("reaction"),
        target_cut: target.target_text.as_deref().is_some_and(|text| text.chars().count() > MAX_TEXT),
        target_text: target.target_text.as_deref().map(|text| cut(text, MAX_TEXT)),
        description: tool.map(|decl| decl.description.clone()),
        arguments: arguments.collect(),
    }
}
