//! The SQLite state store.

use std::path::Path;

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior};

use crate::Error;

/// The local API port when none is configured.
pub const DEFAULT_PORT: u16 = 7341;

/// Schema migrations in order: entry `i` takes `PRAGMA user_version` from `i` to `i + 1`.
/// Append only; never edit a migration that has shipped.
const MIGRATIONS: &[&str] = &[
    "CREATE TABLE config (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
    // One row per manifest name: the file that is the module, its hashes, and what the user approved.
    "CREATE TABLE modules (name TEXT PRIMARY KEY, file TEXT NOT NULL, file_sha256 TEXT NOT NULL, manifest_sha256 TEXT NOT NULL,
         approved_manifest_sha256 TEXT, approved_file_sha256 TEXT, enabled INTEGER NOT NULL DEFAULT 1);",
    // Accounts, each bound to the module that signed it in; `id` is `<module>:<module_account>`.
    "CREATE TABLE accounts (id TEXT PRIMARY KEY, module TEXT NOT NULL, module_account TEXT NOT NULL, display_name TEXT NOT NULL,
         state TEXT NOT NULL);",
    // Agent permissions (spec 8.6): one row per account (`conversation` empty) and per overridden
    // conversation; `write` is `never`, `confirm` or `autonomous`.
    "CREATE TABLE permissions (account TEXT NOT NULL, conversation TEXT NOT NULL DEFAULT '', read INTEGER NOT NULL, write TEXT NOT NULL,
         PRIMARY KEY (account, conversation));",
    // Writes in all their states (pending.rs); `args` (the module tool's arguments, with the text)
    // is emptied once the action can no longer run.
    "CREATE TABLE pending (id TEXT PRIMARY KEY, account TEXT NOT NULL, conversation TEXT NOT NULL, kind TEXT NOT NULL, args TEXT NOT NULL,
         fingerprint TEXT NOT NULL, state TEXT NOT NULL, created_ms INTEGER NOT NULL, decided_ms INTEGER, detail TEXT);",
    // Trigger rules (spec 8.7, triggers/rules.rs); `rule` is the condition, action and limits as JSON.
    "CREATE TABLE trigger_rules (id TEXT PRIMARY KEY, account TEXT NOT NULL, rule TEXT NOT NULL, enabled INTEGER NOT NULL,
         created_ms INTEGER NOT NULL);",
    // Messages each rule has handled (triggers/engine.rs), so one reported again never wakes an
    // agent twice; `message` is the SHA-256 of the account, conversation and message ids, `batch`
    // the engine's batch while it is collected (its messages are forgotten if the daemon stops
    // before the batch goes out), NULL once it went out.
    "CREATE TABLE trigger_seen (rule TEXT NOT NULL, account TEXT NOT NULL, message TEXT NOT NULL, at_ms INTEGER NOT NULL,
         batch INTEGER, PRIMARY KEY (rule, message));
     CREATE INDEX trigger_seen_at ON trigger_seen (at_ms);
     CREATE INDEX trigger_seen_batch ON trigger_seen (batch);",
    // The user's one-time install consent (update/consent.rs): one row, replaced by each click.
    "CREATE TABLE update_consent (version TEXT NOT NULL, manifest_sha256 TEXT NOT NULL, clicked_ms INTEGER NOT NULL,
         launched_ms INTEGER, used_ms INTEGER);",
    // Call recordings each rule has handled (triggers/recordings.rs), per state of the recording.
    "CREATE TABLE trigger_recordings (rule TEXT NOT NULL, recording TEXT NOT NULL, state TEXT NOT NULL, at_ms INTEGER NOT NULL,
         PRIMARY KEY (rule, recording, state));
     CREATE INDEX trigger_recordings_at ON trigger_recordings (at_ms);",
    // spec 2026-11-27-set-status, 3.4: accounts whose status open_mess keeps active. A build of
    // the set_status branch from before main's trigger_recordings ran this migration in the slot
    // above, so both tables are created here only if missing.
    "CREATE TABLE IF NOT EXISTS keep_active (account TEXT PRIMARY KEY, until_ms INTEGER);
     CREATE TABLE IF NOT EXISTS trigger_recordings (rule TEXT NOT NULL, recording TEXT NOT NULL, state TEXT NOT NULL, at_ms INTEGER NOT NULL,
         PRIMARY KEY (rule, recording, state));
     CREATE INDEX IF NOT EXISTS trigger_recordings_at ON trigger_recordings (at_ms);",
];

/// Configuration and state in `state.sqlite3`.
#[derive(Debug)]
pub struct Store {
    conn: Connection,
}

impl Store {
    /// Opens (or creates) the database and brings its schema up to date.
    ///
    /// A database written by a newer open_mess is refused with [`Error::SchemaTooNew`], never
    /// rewritten.
    pub fn open(path: &Path) -> Result<Store, Error> {
        let mut conn = Connection::open(path)?;
        migrate(&mut conn)?;
        Ok(Store { conn })
    }

    /// The connection, for the modules and accounts tables, and for what takes a plain connection
    /// (update/consent.rs, the module approvals).
    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    pub fn get_config(&self, key: &str) -> Result<Option<String>, Error> {
        Ok(self.conn.query_row("SELECT value FROM config WHERE key = ?1", [key], |row| row.get(0)).optional()?)
    }

    pub fn set_config(&self, key: &str, value: &str) -> Result<(), Error> {
        self.conn.execute("INSERT INTO config (key, value) VALUES (?1, ?2) ON CONFLICT (key) DO UPDATE SET value = excluded.value", [key, value])?;
        Ok(())
    }

    /// The local API port: the stored `port`, or [`DEFAULT_PORT`].
    pub fn port(&self) -> Result<u16, Error> {
        parse_port(self.get_config("port")?)
    }
}

fn parse_port(value: Option<String>) -> Result<u16, Error> {
    let Some(value) = value else {
        return Ok(DEFAULT_PORT);
    };
    value
        .parse::<u16>()
        .ok()
        .filter(|port| *port != 0)
        .ok_or_else(|| Error::BadConfig(format!("port must be a number from 1 to 65535, found {value:?}")))
}

/// The stored port, read without migrating: the CLI and `om mcp-stdio` must reach a daemon whose
/// database a newer open_mess migrated further. A missing file or key gives [`DEFAULT_PORT`].
pub fn read_port(db: &Path) -> Result<u16, Error> {
    let conn = match Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY) {
        Ok(conn) => conn,
        Err(rusqlite::Error::SqliteFailure(err, _)) if err.code == rusqlite::ErrorCode::CannotOpen => return Ok(DEFAULT_PORT),
        Err(err) => return Err(err.into()),
    };
    // No config table yet: a database that was never migrated.
    let value = match conn.query_row("SELECT value FROM config WHERE key = 'port'", [], |row| row.get(0)).optional() {
        Ok(value) => value,
        Err(rusqlite::Error::SqliteFailure(_, Some(msg))) if msg.contains("no such table") => None,
        Err(err) => return Err(err.into()),
    };
    parse_port(value)
}

fn migrate(conn: &mut Connection) -> Result<(), Error> {
    // Immediate: two processes opening a fresh database don't both run the migrations.
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let found: i64 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
    let known = i64::try_from(MIGRATIONS.len()).map_err(|_| Error::BadConfig("too many migrations".into()))?;
    if found > known {
        return Err(Error::SchemaTooNew { found, known });
    }
    let done = usize::try_from(found).map_err(|_| Error::BadConfig(format!("state database has schema version {found}")))?;
    if found == known {
        return Ok(());
    }
    for sql in MIGRATIONS.iter().skip(done) {
        tx.execute_batch(sql)?;
    }
    tx.pragma_update(None, "user_version", known)?;
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Error;

    #[test]
    fn port_defaults_to_7341_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite3");
        let store = Store::open(&path).unwrap();
        assert_eq!(store.port().unwrap(), 7341);
        store.set_config("port", "7400").unwrap();
        drop(store);
        assert_eq!(Store::open(&path).unwrap().port().unwrap(), 7400);
    }

    #[test]
    fn newer_schema_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite3");
        rusqlite::Connection::open(&path).unwrap().pragma_update(None, "user_version", 999).unwrap();
        assert!(matches!(Store::open(&path), Err(Error::SchemaTooNew { found: 999, .. })));
    }

    #[test]
    fn port_is_read_from_a_newer_schema() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite3");
        assert_eq!(read_port(&path).unwrap(), DEFAULT_PORT, "missing file");
        let store = Store::open(&path).unwrap();
        assert_eq!(read_port(&path).unwrap(), DEFAULT_PORT, "missing key");
        store.set_config("port", "7400").unwrap();
        store.conn().pragma_update(None, "user_version", 99).unwrap();
        drop(store);
        assert!(matches!(Store::open(&path), Err(Error::SchemaTooNew { found: 99, .. })));
        assert_eq!(read_port(&path).unwrap(), 7400);
        assert_eq!(rusqlite::Connection::open(&path).unwrap().pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0)).unwrap(), 99);
    }

    #[test]
    fn a_database_with_keep_active_in_the_trigger_recordings_slot_opens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite3");
        // What a build of the set_status branch from before the merge of main left behind.
        let keep_active = MIGRATIONS.len() - 1;
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            for sql in &MIGRATIONS[..keep_active - 1] {
                conn.execute_batch(sql).unwrap();
            }
            conn.execute_batch("CREATE TABLE keep_active (account TEXT PRIMARY KEY, until_ms INTEGER);").unwrap();
            conn.execute("INSERT INTO keep_active (account, until_ms) VALUES ('a', NULL)", []).unwrap();
            conn.pragma_update(None, "user_version", i64::try_from(keep_active).unwrap()).unwrap();
        }
        let store = Store::open(&path).unwrap();
        let rows: i64 = store.conn().query_row("SELECT COUNT(*) FROM keep_active", [], |r| r.get(0)).unwrap();
        assert_eq!(rows, 1);
        store.conn().execute("INSERT INTO trigger_recordings (rule, recording, state, at_ms) VALUES ('r', 'x', 's', 1)", []).unwrap();
        // A fresh database runs both migrations in order.
        Store::open(&dir.path().join("fresh.sqlite3")).unwrap();
    }

    #[test]
    fn corrupt_file_is_refused_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite3");
        let garbage = vec![0x5a_u8; 8192];
        std::fs::write(&path, &garbage).unwrap();
        assert!(matches!(Store::open(&path), Err(Error::Sqlite(_))));
        assert_eq!(std::fs::read(&path).unwrap(), garbage);
    }

    #[test]
    fn bad_port_value_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.sqlite3")).unwrap();
        store.set_config("port", "not-a-port").unwrap();
        assert!(store.port().is_err());
    }
}
