//! `state.db` (`spec/02` §6): users, sessions, API tokens, and recovery codes (API-003), and
//! the audit log (API-006).
//!
//! Pure persistence: secrets arrive already hashed, and policy (password hashing, expiry,
//! roles) lives in `wayline-api`. One connection behind a mutex in WAL mode; every call is
//! a short statement, made from a blocking thread.

use std::path::Path;
use std::sync::{Mutex, PoisonError};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

/// Schema migrations, applied in order; `meta.schema` records how many ran.
const MIGRATIONS: &[&str] = &[
    // 1: authentication (T3.5).
    "CREATE TABLE users (
        id INTEGER PRIMARY KEY,
        username TEXT NOT NULL UNIQUE COLLATE NOCASE,
        password_hash TEXT NOT NULL,
        role TEXT NOT NULL,
        totp_secret BLOB,
        totp_enabled INTEGER NOT NULL DEFAULT 0,
        totp_last_step INTEGER NOT NULL DEFAULT 0,
        allow_basic_api INTEGER NOT NULL DEFAULT 0,
        disabled INTEGER NOT NULL DEFAULT 0,
        created INTEGER NOT NULL,
        password_changed INTEGER NOT NULL
    );
    CREATE TABLE recovery_codes (
        user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        code_hash BLOB NOT NULL,
        used INTEGER NOT NULL DEFAULT 0
    );
    CREATE TABLE sessions (
        id_hash BLOB PRIMARY KEY,
        user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        csrf TEXT NOT NULL,
        created INTEGER NOT NULL,
        expires INTEGER NOT NULL,
        last_seen INTEGER NOT NULL,
        remote TEXT
    );
    CREATE TABLE tokens (
        id TEXT PRIMARY KEY,
        user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        name TEXT NOT NULL,
        secret_hash BLOB NOT NULL,
        scope TEXT NOT NULL,
        expires INTEGER,
        created INTEGER NOT NULL,
        last_used INTEGER
    );",
    // 2: audit log (T3.8, API-006): append-only, hash-chained.
    "CREATE TABLE audit (
        seq INTEGER PRIMARY KEY,
        ts INTEGER NOT NULL,
        actor TEXT NOT NULL,
        actor_kind TEXT NOT NULL,
        remote TEXT,
        action TEXT NOT NULL,
        target TEXT NOT NULL,
        detail TEXT NOT NULL,
        reason TEXT,
        prev_hash BLOB NOT NULL,
        hash BLOB NOT NULL
    );
    CREATE INDEX audit_action ON audit(action);
    CREATE TRIGGER audit_no_update BEFORE UPDATE ON audit
        BEGIN SELECT RAISE(ABORT, 'the audit log is append-only'); END;
    CREATE TRIGGER audit_no_delete BEFORE DELETE ON audit
        BEGIN SELECT RAISE(ABORT, 'the audit log is append-only'); END;",
    // 3: OIDC sign-in (T3.6, API-004): users linked to a provider's subject; which provider
    // a session came from (for sign-out at the provider).
    "ALTER TABLE users ADD COLUMN oidc_provider TEXT;
    ALTER TABLE users ADD COLUMN oidc_subject TEXT;
    CREATE UNIQUE INDEX users_oidc ON users(oidc_provider, oidc_subject)
        WHERE oidc_subject IS NOT NULL;
    ALTER TABLE sessions ADD COLUMN oidc_provider TEXT;",
    // 4: config made in the UI/API (T3.10, API-002/010, ADR-040): entries merged with the
    // config files by name; a version for If-Match; replayable responses for Idempotency-Key.
    "CREATE TABLE managed (
        kind TEXT NOT NULL,
        name TEXT NOT NULL,
        body TEXT NOT NULL,
        updated INTEGER NOT NULL,
        updated_by TEXT NOT NULL,
        PRIMARY KEY (kind, name)
    );
    CREATE TABLE idempotency (
        key TEXT PRIMARY KEY,
        request BLOB NOT NULL,
        status INTEGER NOT NULL,
        response TEXT NOT NULL,
        created INTEGER NOT NULL
    );
    INSERT INTO meta (key, value) VALUES ('config_version', '0')
        ON CONFLICT(key) DO NOTHING;",
    // 5: agent tokens (T6.5, AGT-004, ADR-064): fine-grained scopes, an optional group
    // restriction, and a rate limit. User tokens keep `scope` and leave these NULL.
    "ALTER TABLE tokens ADD COLUMN agent_scopes TEXT;
    ALTER TABLE tokens ADD COLUMN agent_group TEXT;
    ALTER TABLE tokens ADD COLUMN agent_rate_per_minute INTEGER;",
    // 6: identity replication (T9.1, ADR-045): where a user or token came from — `local`
    // (made on this node) or `cluster` (the primary's, replicated).
    "ALTER TABLE users ADD COLUMN origin TEXT NOT NULL DEFAULT 'local';
    ALTER TABLE tokens ADD COLUMN origin TEXT NOT NULL DEFAULT 'local';",
    // 7: audit retention (review 06 q2): the last entry removed by a trim, so the chain
    // still verifies from there.
    "CREATE TABLE audit_checkpoint (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        seq INTEGER NOT NULL,
        hash BLOB NOT NULL,
        ts INTEGER NOT NULL
    );",
    // 8: acknowledged device anomalies (OBS-014, ADR-103): the primary's set travels to every
    // node with the configuration.
    "CREATE TABLE anomaly_acks (
        id TEXT PRIMARY KEY,
        by TEXT NOT NULL,
        at INTEGER NOT NULL,
        note TEXT,
        window_start INTEGER NOT NULL
    );",
    // 9: display tokens for the wall (OBS-035, T14.13, ADR-140): a token whose agent scopes are
    // `display`, optionally limited to some networks, exchanged once for a display session.
    "ALTER TABLE tokens ADD COLUMN display_networks TEXT;
    ALTER TABLE sessions ADD COLUMN display_token TEXT;",
];

/// REQ: OBS-035 (T14.13) — the pseudo agent scope that marks a display token. An older node
/// reads it as an agent scope that allows nothing, so a display token can't act as a token there.
pub const DISPLAY_SCOPE: &str = "display";

/// Stored for OIDC users: no password matches it (they sign in at their provider).
pub const NO_PASSWORD: &str = "!oidc";

pub mod acks;
pub mod audit;
pub mod identity;
pub mod managed;
pub use acks::AnomalyAck;
pub use audit::{AuditEntry, NewAudit, Verify};
pub use identity::{IdRecovery, IdToken, IdUser, Identities, ImportReport};
pub use managed::{Managed, ManagedError, Replay};

/// A user row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    pub id: i64,
    pub username: String,
    /// PHC-format Argon2id hash.
    pub password_hash: String,
    /// `viewer`, `operator`, or `admin`.
    pub role: String,
    /// TOTP secret (also set while enrollment is pending).
    pub totp_secret: Option<Vec<u8>>,
    pub totp_enabled: bool,
    /// Last accepted TOTP time step (codes from it or earlier are replays).
    pub totp_last_step: u64,
    pub allow_basic_api: bool,
    pub disabled: bool,
    pub created: u64,
    pub password_changed: u64,
    /// The OIDC provider this user signs in with (no local password), if any.
    pub oidc_provider: Option<String>,
}

/// A session row (the session ID itself is never stored, only its hash).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub user_id: i64,
    pub csrf: String,
    pub created: u64,
    pub expires: u64,
    pub last_seen: u64,
    /// The OIDC provider this session came from, if any.
    pub oidc_provider: Option<String>,
    /// REQ: OBS-035 (T14.13) — a display session: the display token it was opened with.
    pub display_token: Option<String>,
}

/// An API token row (the secret is never stored, only its hash).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub id: String,
    pub user_id: i64,
    pub name: String,
    pub secret_hash: Vec<u8>,
    /// `read`, `write`, or `admin`.
    pub scope: String,
    pub expires: Option<u64>,
    pub created: u64,
    pub last_used: Option<u64>,
    /// An agent token (AGT-004): its scopes, space-separated. `None` for user tokens.
    pub agent_scopes: Option<String>,
    /// An agent token restricted to one client group.
    pub agent_group: Option<String>,
    /// An agent token's own request limit.
    pub agent_rate_per_minute: Option<u32>,
    /// REQ: OBS-035 (T14.13) — a display token's networks (space-separated CIDRs; `None`:
    /// anywhere).
    pub display_networks: Option<String>,
}

impl Token {
    /// REQ: OBS-035 (T14.13) — a display token (opens the wall, nothing else).
    pub fn is_display(&self) -> bool {
        self.agent_scopes.as_deref() == Some(DISPLAY_SCOPE)
    }
}

/// Errors from the state database.
#[derive(Debug, thiserror::Error)]
pub enum StateError {
    #[error("state database: {0}")]
    Db(#[from] rusqlite::Error),
    #[error("a user named `{0}` already exists")]
    Duplicate(String),
}

pub type Result<T> = std::result::Result<T, StateError>;

/// The node's `state.db`.
#[derive(Debug)]
pub struct State {
    conn: Mutex<Connection>,
}

fn u(v: i64) -> u64 {
    u64::try_from(v).unwrap_or(0)
}

fn i(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

/// How long a start-up step waits for another opener of the same file (SQLite's busy timeout).
const OPEN_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Puts the file in WAL mode.
///
/// REQ: API-003 — two openers of a *new* file both switch it to WAL, and the one that loses the
/// race gets `SQLITE_BUSY` ("database is locked") at once: the statement already holds a read
/// lock and can't wait to upgrade it, so SQLite skips the busy timeout (that is how it avoids a
/// deadlock). The caller is meant to try again; in the server that was the API staying off for
/// the life of the process. Retried for up to [`OPEN_WAIT`]. A file that is already in WAL mode
/// (every start but the first) answers at once and takes no write lock.
fn enable_wal(conn: &Connection) -> rusqlite::Result<()> {
    let give_up = std::time::Instant::now() + OPEN_WAIT;
    loop {
        match conn.pragma_update(None, "journal_mode", "WAL") {
            Err(rusqlite::Error::SqliteFailure(e, _))
                if e.code == rusqlite::ErrorCode::DatabaseBusy
                    && std::time::Instant::now() < give_up =>
            {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            r => return r,
        }
    }
}

/// The schema version `meta` records: how many migrations ran (0 on a new file).
fn schema_version(conn: &Connection) -> rusqlite::Result<usize> {
    Ok(conn
        .query_row("SELECT value FROM meta WHERE key = 'schema'", [], |r| {
            r.get::<_, String>(0)
        })
        .optional()?
        .and_then(|v| v.parse().ok())
        .unwrap_or(0))
}

/// Applies the `migrations` this file hasn't run yet, in one transaction, and records how many
/// have run.
///
/// REQ: API-003 — `state.db` has more than one opener at start-up: the server's API listener,
/// and CLI commands that read the config made in the UI (`wayline cluster status` is one: a
/// script starts it right after `wayline run`). Two openers of a file that needs migrating must
/// not both apply the same migration: the second would fail with "duplicate column name" and, for
/// the server, leave the API off for the life of the process. So the version is read again
/// *inside* an `IMMEDIATE` transaction, which takes the write lock first: a second opener waits
/// there (the busy timeout) and then finds the migrations done. An up-to-date file takes the
/// early return: one read, never the write lock, so opening it costs no more than before and is
/// never blocked by a writer. A failing migration rolls back the whole transaction and returns
/// its error; the file stays as it was.
fn migrate(conn: &mut Connection, migrations: &[&str]) -> rusqlite::Result<()> {
    if schema_version(conn)? >= migrations.len() {
        return Ok(());
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let done = schema_version(&tx)?;
    if done >= migrations.len() {
        return Ok(());
    }
    for sql in migrations.iter().skip(done) {
        tx.execute_batch(sql)?;
    }
    tx.execute(
        "INSERT INTO meta (key, value) VALUES ('schema', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [migrations.len().to_string()],
    )?;
    tx.commit()
}

impl State {
    /// Opens (creating if needed) `path` and applies pending migrations.
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        Self::init(conn)
    }

    /// A database in memory (tests, and the throw-away copy a settings import plans on:
    /// [`State::scratch_copy`]).
    pub fn in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(mut conn: Connection) -> Result<Self> {
        enable_wal(&conn)?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        // ADR-124 — no temp files (read-only root filesystems have nowhere to put them).
        conn.pragma_update(None, "temp_store", "MEMORY")?;
        conn.busy_timeout(OPEN_WAIT)?;
        conn.execute(
            "CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
            [],
        )?;
        migrate(&mut conn, MIGRATIONS)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn with<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Result<T> {
        let conn = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(f(&conn)?)
    }

    // ---- users

    pub fn user_count(&self) -> Result<u64> {
        self.with(|c| c.query_row("SELECT COUNT(*) FROM users", [], |r| r.get::<_, i64>(0)))
            .map(u)
    }

    /// Enabled admins (the last one can't be removed or demoted).
    pub fn admin_count(&self) -> Result<u64> {
        self.with(|c| {
            c.query_row(
                "SELECT COUNT(*) FROM users WHERE role = 'admin' AND disabled = 0",
                [],
                |r| r.get::<_, i64>(0),
            )
        })
        .map(u)
    }

    pub fn create_user(
        &self,
        username: &str,
        password_hash: &str,
        role: &str,
        allow_basic_api: bool,
        now: u64,
    ) -> Result<User> {
        let id = self.with(|c| {
            c.execute(
                "INSERT INTO users (username, password_hash, role, allow_basic_api, created, password_changed)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                params![username, password_hash, role, allow_basic_api, i(now)],
            )
            .map(|_| c.last_insert_rowid())
        });
        match id {
            Ok(id) => self
                .user(id)?
                .ok_or(StateError::Db(rusqlite::Error::QueryReturnedNoRows)),
            Err(StateError::Db(rusqlite::Error::SqliteFailure(e, _)))
                if e.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                Err(StateError::Duplicate(username.to_owned()))
            }
            Err(e) => Err(e),
        }
    }

    const USER_COLS: &'static str = "id, username, password_hash, role, totp_secret, totp_enabled, \
        totp_last_step, allow_basic_api, disabled, created, password_changed, oidc_provider";

    fn row_user(r: &rusqlite::Row<'_>) -> rusqlite::Result<User> {
        Ok(User {
            id: r.get(0)?,
            username: r.get(1)?,
            password_hash: r.get(2)?,
            role: r.get(3)?,
            totp_secret: r.get(4)?,
            totp_enabled: r.get(5)?,
            totp_last_step: u(r.get(6)?),
            allow_basic_api: r.get(7)?,
            disabled: r.get(8)?,
            created: u(r.get(9)?),
            password_changed: u(r.get(10)?),
            oidc_provider: r.get(11)?,
        })
    }

    /// The user linked to an OIDC provider's subject.
    pub fn user_by_oidc(&self, provider: &str, subject: &str) -> Result<Option<User>> {
        self.with(|c| {
            c.query_row(
                &format!(
                    "SELECT {} FROM users WHERE oidc_provider = ?1 AND oidc_subject = ?2",
                    Self::USER_COLS
                ),
                [provider, subject],
                Self::row_user,
            )
            .optional()
        })
    }

    /// Creates a user who signs in through `provider` (no usable password).
    pub fn create_oidc_user(
        &self,
        username: &str,
        role: &str,
        provider: &str,
        subject: &str,
        now: u64,
    ) -> Result<User> {
        let user = self.create_user(username, NO_PASSWORD, role, false, now)?;
        self.with(|c| {
            c.execute(
                "UPDATE users SET oidc_provider = ?2, oidc_subject = ?3 WHERE id = ?1",
                params![user.id, provider, subject],
            )
        })?;
        self.user(user.id)?
            .ok_or(StateError::Db(rusqlite::Error::QueryReturnedNoRows))
    }

    pub fn user(&self, id: i64) -> Result<Option<User>> {
        self.with(|c| {
            c.query_row(
                &format!("SELECT {} FROM users WHERE id = ?1", Self::USER_COLS),
                [id],
                Self::row_user,
            )
            .optional()
        })
    }

    /// By username, case-insensitively.
    pub fn user_by_name(&self, username: &str) -> Result<Option<User>> {
        self.with(|c| {
            c.query_row(
                &format!("SELECT {} FROM users WHERE username = ?1", Self::USER_COLS),
                [username],
                Self::row_user,
            )
            .optional()
        })
    }

    pub fn users(&self) -> Result<Vec<User>> {
        self.with(|c| {
            let mut st = c.prepare(&format!(
                "SELECT {} FROM users ORDER BY id",
                Self::USER_COLS
            ))?;
            st.query_map([], Self::row_user)?.collect()
        })
    }

    /// Updates role, disabled, and the HTTP Basic opt-in (whichever are given).
    pub fn update_user(
        &self,
        id: i64,
        role: Option<&str>,
        disabled: Option<bool>,
        allow_basic_api: Option<bool>,
    ) -> Result<bool> {
        self.with(|c| {
            c.execute(
                "UPDATE users SET role = COALESCE(?2, role), disabled = COALESCE(?3, disabled),
                 allow_basic_api = COALESCE(?4, allow_basic_api) WHERE id = ?1",
                params![id, role, disabled, allow_basic_api],
            )
            .map(|n| n == 1)
        })
    }

    pub fn set_password(&self, id: i64, password_hash: &str, now: u64) -> Result<bool> {
        self.with(|c| {
            c.execute(
                "UPDATE users SET password_hash = ?2, password_changed = ?3 WHERE id = ?1",
                params![id, password_hash, i(now)],
            )
            .map(|n| n == 1)
        })
    }

    /// Sets (or clears) the TOTP secret and whether it's enforced.
    pub fn set_totp(&self, id: i64, secret: Option<&[u8]>, enabled: bool) -> Result<bool> {
        self.with(|c| {
            c.execute(
                "UPDATE users SET totp_secret = ?2, totp_enabled = ?3, totp_last_step = 0 WHERE id = ?1",
                params![id, secret, enabled],
            )
            .map(|n| n == 1)
        })
    }

    /// Records an accepted TOTP step; false if `step` isn't newer (a replay).
    pub fn advance_totp_step(&self, id: i64, step: u64) -> Result<bool> {
        self.with(|c| {
            c.execute(
                "UPDATE users SET totp_last_step = ?2 WHERE id = ?1 AND totp_last_step < ?2",
                params![id, i(step)],
            )
            .map(|n| n == 1)
        })
    }

    pub fn delete_user(&self, id: i64) -> Result<bool> {
        self.with(|c| {
            c.execute("DELETE FROM users WHERE id = ?1", [id])
                .map(|n| n == 1)
        })
    }

    // ---- recovery codes

    /// Replaces a user's recovery codes (hashes).
    pub fn set_recovery_codes(&self, user_id: i64, hashes: &[Vec<u8>]) -> Result<()> {
        let mut conn = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM recovery_codes WHERE user_id = ?1", [user_id])?;
        for h in hashes {
            tx.execute(
                "INSERT INTO recovery_codes (user_id, code_hash) VALUES (?1, ?2)",
                params![user_id, h],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Uses up a recovery code; true if it existed and wasn't used before.
    pub fn use_recovery_code(&self, user_id: i64, hash: &[u8]) -> Result<bool> {
        self.with(|c| {
            c.execute(
                "UPDATE recovery_codes SET used = 1 WHERE user_id = ?1 AND code_hash = ?2 AND used = 0",
                params![user_id, hash],
            )
            .map(|n| n == 1)
        })
    }

    pub fn recovery_codes_left(&self, user_id: i64) -> Result<u64> {
        self.with(|c| {
            c.query_row(
                "SELECT COUNT(*) FROM recovery_codes WHERE user_id = ?1 AND used = 0",
                [user_id],
                |r| r.get::<_, i64>(0),
            )
        })
        .map(u)
    }

    // ---- sessions

    pub fn create_session(
        &self,
        id_hash: &[u8],
        user_id: i64,
        csrf: &str,
        now: u64,
        expires: u64,
        remote: Option<&str>,
    ) -> Result<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO sessions (id_hash, user_id, csrf, created, expires, last_seen, remote)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?4, ?6)",
                params![id_hash, user_id, csrf, i(now), i(expires), remote],
            )
            .map(|_| ())
        })
    }

    pub fn session(&self, id_hash: &[u8]) -> Result<Option<Session>> {
        self.with(|c| {
            c.query_row(
                "SELECT user_id, csrf, created, expires, last_seen, oidc_provider, display_token
                 FROM sessions WHERE id_hash = ?1",
                [id_hash],
                |r| {
                    Ok(Session {
                        user_id: r.get(0)?,
                        csrf: r.get(1)?,
                        created: u(r.get(2)?),
                        expires: u(r.get(3)?),
                        last_seen: u(r.get(4)?),
                        oidc_provider: r.get(5)?,
                        display_token: r.get(6)?,
                    })
                },
            )
            .optional()
        })
    }

    /// REQ: OBS-035 (T14.13) — marks a session as a display session of `token`.
    pub fn set_session_display(&self, id_hash: &[u8], token: &str) -> Result<()> {
        self.with(|c| {
            c.execute(
                "UPDATE sessions SET display_token = ?2 WHERE id_hash = ?1",
                params![id_hash, token],
            )
            .map(|_| ())
        })
    }

    /// REQ: OBS-035 (T14.13) — ends every session opened with display token `token`.
    pub fn delete_display_sessions(&self, token: &str) -> Result<u64> {
        self.with(|c| c.execute("DELETE FROM sessions WHERE display_token = ?1", [token]))
            .map(|n| n as u64)
    }

    /// Marks a session as started through an OIDC provider.
    pub fn set_session_provider(&self, id_hash: &[u8], provider: &str) -> Result<()> {
        self.with(|c| {
            c.execute(
                "UPDATE sessions SET oidc_provider = ?2 WHERE id_hash = ?1",
                params![id_hash, provider],
            )
            .map(|_| ())
        })
    }

    pub fn touch_session(&self, id_hash: &[u8], now: u64) -> Result<()> {
        self.with(|c| {
            c.execute(
                "UPDATE sessions SET last_seen = ?2 WHERE id_hash = ?1",
                params![id_hash, i(now)],
            )
            .map(|_| ())
        })
    }

    pub fn delete_session(&self, id_hash: &[u8]) -> Result<()> {
        self.with(|c| {
            c.execute("DELETE FROM sessions WHERE id_hash = ?1", [id_hash])
                .map(|_| ())
        })
    }

    /// Ends a user's sessions, except `keep` (the one changing the password, say).
    pub fn delete_user_sessions(&self, user_id: i64, keep: Option<&[u8]>) -> Result<u64> {
        self.with(|c| {
            c.execute(
                // A display session belongs to its token (revoke that to end it), not the user's
                // sign-ins.
                "DELETE FROM sessions WHERE user_id = ?1 AND (?2 IS NULL OR id_hash != ?2)
                     AND display_token IS NULL",
                params![user_id, keep],
            )
        })
        .map(|n| n as u64)
    }

    /// Deletes sessions that expired or were idle since before `idle_before`.
    pub fn purge_sessions(&self, now: u64, idle_before: u64) -> Result<u64> {
        self.with(|c| {
            c.execute(
                // A display session has no idle limit: a wall is unattended.
                "DELETE FROM sessions WHERE expires <= ?1 OR (last_seen < ?2 AND display_token IS NULL)",
                params![i(now), i(idle_before)],
            )
        })
        .map(|n| n as u64)
    }

    // ---- tokens

    #[allow(clippy::too_many_arguments)]
    pub fn create_token(
        &self,
        id: &str,
        user_id: i64,
        name: &str,
        secret_hash: &[u8],
        scope: &str,
        expires: Option<u64>,
        now: u64,
    ) -> Result<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO tokens (id, user_id, name, secret_hash, scope, expires, created)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    id,
                    user_id,
                    name,
                    secret_hash,
                    scope,
                    expires.map(i),
                    i(now)
                ],
            )
            .map(|_| ())
        })
    }

    fn row_token(r: &rusqlite::Row<'_>) -> rusqlite::Result<Token> {
        Ok(Token {
            id: r.get(0)?,
            user_id: r.get(1)?,
            name: r.get(2)?,
            secret_hash: r.get(3)?,
            scope: r.get(4)?,
            expires: r.get::<_, Option<i64>>(5)?.map(u),
            created: u(r.get(6)?),
            last_used: r.get::<_, Option<i64>>(7)?.map(u),
            agent_scopes: r.get(8)?,
            agent_group: r.get(9)?,
            agent_rate_per_minute: r
                .get::<_, Option<i64>>(10)?
                .and_then(|n| u32::try_from(n).ok()),
            display_networks: r.get(11)?,
        })
    }

    /// REQ: OBS-035 (T14.13) — makes a token a display token. Called right after `create_token`.
    pub fn set_token_display(&self, id: &str, networks: Option<&str>) -> Result<()> {
        self.with(|c| {
            c.execute(
                "UPDATE tokens SET agent_scopes = ?2, display_networks = ?3 WHERE id = ?1",
                params![id, DISPLAY_SCOPE, networks],
            )
            .map(|_| ())
        })
    }

    /// REQ: OBS-035 (T14.13) — every display token, whoever made it, oldest first.
    pub fn display_tokens(&self) -> Result<Vec<Token>> {
        self.with(|c| {
            let mut st = c.prepare(
                "SELECT id, user_id, name, secret_hash, scope, expires, created, last_used,
                        agent_scopes, agent_group, agent_rate_per_minute, display_networks
                 FROM tokens WHERE agent_scopes = ?1 ORDER BY created",
            )?;
            st.query_map([DISPLAY_SCOPE], Self::row_token)?.collect()
        })
    }

    /// REQ: OBS-035 (T14.13) — revokes a display token, whoever made it.
    pub fn delete_display_token(&self, id: &str) -> Result<bool> {
        self.with(|c| {
            c.execute(
                "DELETE FROM tokens WHERE id = ?1 AND agent_scopes = ?2",
                params![id, DISPLAY_SCOPE],
            )
            .map(|n| n == 1)
        })
    }

    /// Makes a token an agent token (AGT-004). Called right after `create_token`.
    pub fn set_token_agent(
        &self,
        id: &str,
        scopes: &str,
        group: Option<&str>,
        rate_per_minute: Option<u32>,
    ) -> Result<()> {
        self.with(|c| {
            c.execute(
                "UPDATE tokens SET agent_scopes = ?2, agent_group = ?3, agent_rate_per_minute = ?4
                 WHERE id = ?1",
                params![id, scopes, group, rate_per_minute.map(i64::from)],
            )
            .map(|_| ())
        })
    }

    pub fn token(&self, id: &str) -> Result<Option<Token>> {
        self.with(|c| {
            c.query_row(
                "SELECT id, user_id, name, secret_hash, scope, expires, created, last_used,
                        agent_scopes, agent_group, agent_rate_per_minute, display_networks
                 FROM tokens WHERE id = ?1",
                [id],
                Self::row_token,
            )
            .optional()
        })
    }

    pub fn tokens_for(&self, user_id: i64) -> Result<Vec<Token>> {
        self.with(|c| {
            let mut st = c.prepare(
                "SELECT id, user_id, name, secret_hash, scope, expires, created, last_used,
                        agent_scopes, agent_group, agent_rate_per_minute, display_networks
                 FROM tokens WHERE user_id = ?1 ORDER BY created",
            )?;
            st.query_map([user_id], Self::row_token)?.collect()
        })
    }

    pub fn touch_token(&self, id: &str, now: u64) -> Result<()> {
        self.with(|c| {
            c.execute(
                "UPDATE tokens SET last_used = ?2 WHERE id = ?1",
                params![id, i(now)],
            )
            .map(|_| ())
        })
    }

    pub fn delete_token(&self, id: &str, user_id: i64) -> Result<bool> {
        self.with(|c| {
            c.execute(
                "DELETE FROM tokens WHERE id = ?1 AND user_id = ?2",
                params![id, user_id],
            )
            .map(|n| n == 1)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // REQ: OPS-001, ADR-124 — no temp files: the image's root filesystem is read-only.
    #[test]
    fn ops_001_state_db_keeps_temporary_data_in_memory() {
        let tmp = tempfile::tempdir().unwrap();
        let s = State::open(&tmp.path().join("state.db")).unwrap();
        let conn = s.conn.lock().unwrap();
        let store: i64 = conn
            .query_row("PRAGMA temp_store", [], |x| x.get(0))
            .unwrap();
        assert_eq!(store, 2, "temp_store = MEMORY");
    }

    /// The schema version `init` recorded in `meta`.
    fn applied_schema(s: &State) -> usize {
        s.with(|c| {
            c.query_row("SELECT value FROM meta WHERE key = 'schema'", [], |r| {
                r.get::<_, String>(0)
            })
        })
        .unwrap()
        .parse()
        .unwrap()
    }

    // REQ: API-003 (ADR-040, ADR-068) — `state.db` is opened by more than one thread or process
    // at start-up: the server's API listener, and CLI commands (`wayline cluster status` merges
    // the config made in the UI, so it opens `state.db` too) that a script starts right after
    // `wayline run`. Openers of one fresh file must not apply a migration twice (CI saw
    // "duplicate column name: oidc_provider" and the node's API stayed off), nor lose the race
    // to switch the new file to WAL ("database is locked"). Many openers are released together,
    // round after round, each on a fresh file; every one must succeed and the schema must end
    // complete.
    #[test]
    fn api_003_concurrent_opens_of_a_fresh_state_db_all_succeed() {
        use std::collections::BTreeMap;
        use std::sync::Barrier;

        const OPENERS: usize = 16;
        const ROUNDS: usize = 40;
        let mut failed_rounds = 0;
        let mut errors: BTreeMap<String, usize> = BTreeMap::new();
        for _ in 0..ROUNDS {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("state.db");
            let gate = Barrier::new(OPENERS);
            let opened: Vec<Result<usize>> = std::thread::scope(|scope| {
                let openers: Vec<_> = (0..OPENERS)
                    .map(|_| {
                        scope.spawn(|| {
                            gate.wait();
                            State::open(&path).map(|s| applied_schema(&s))
                        })
                    })
                    .collect();
                openers.into_iter().map(|h| h.join().unwrap()).collect()
            });
            let mut failed = false;
            for r in opened {
                match r {
                    Ok(v) => assert_eq!(v, MIGRATIONS.len(), "an opener saw a partial schema"),
                    Err(e) => {
                        failed = true;
                        *errors.entry(e.to_string()).or_default() += 1;
                    }
                }
            }
            failed_rounds += usize::from(failed);
            // However the openers fared, the file ends complete and opens again.
            if !failed {
                let again = State::open(&path).unwrap();
                assert_eq!(applied_schema(&again), MIGRATIONS.len());
            }
        }
        assert!(
            failed_rounds == 0,
            "{failed_rounds} of {ROUNDS} rounds had an opener fail ({OPENERS} openers each): {errors:?}"
        );
    }

    // REQ: API-003 — the common start-up opens a file that is already up to date. That takes one
    // read, never the write lock: a writer holding it (the running server) must not delay or fail
    // a CLI command's open.
    #[test]
    fn api_003_opening_an_up_to_date_state_db_does_not_need_the_write_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("state.db");
        drop(State::open(&path).unwrap());
        // Another connection takes the write lock and keeps it. The busy timeout is 5 s, so an
        // open that wanted the lock would fail after that wait with "database is locked".
        let writer = Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let s = State::open(&path).unwrap();
        assert_eq!(applied_schema(&s), MIGRATIONS.len());
        writer.execute_batch("ROLLBACK").unwrap();
    }

    // REQ: API-003 — a migration that fails leaves the file as it was and says why; a newer file
    // than this build knows is left alone.
    #[test]
    fn api_003_a_failing_migration_rolls_back_and_returns_its_error() {
        let tmp = tempfile::tempdir().unwrap();
        let mut conn = Connection::open(tmp.path().join("m.db")).unwrap();
        conn.execute(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
            [],
        )
        .unwrap();
        let tables = |c: &Connection| -> Vec<String> {
            let mut q = c
                .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
                .unwrap();
            q.query_map([], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        let good = ["CREATE TABLE a (x)", "CREATE TABLE b (x)"];
        migrate(&mut conn, &good).unwrap();
        assert_eq!(schema_version(&conn).unwrap(), 2);

        // Two more: the second fails after the first one's statements ran.
        let bad = [
            good[0],
            good[1],
            "CREATE TABLE c (x)",
            "CREATE TABLE d (x); ALTER TABLE nowhere ADD COLUMN y",
        ];
        let err = migrate(&mut conn, &bad).unwrap_err();
        assert!(err.to_string().contains("nowhere"), "{err}");
        assert_eq!(schema_version(&conn).unwrap(), 2, "the version didn't move");
        assert_eq!(
            tables(&conn),
            ["a", "b", "meta"],
            "neither c nor d was kept"
        );

        // The same file opens once the migrations are right, and runs only what is pending.
        let fixed = [good[0], good[1], "CREATE TABLE c (x)", "CREATE TABLE d (x)"];
        migrate(&mut conn, &fixed).unwrap();
        assert_eq!(schema_version(&conn).unwrap(), 4);
        assert_eq!(tables(&conn), ["a", "b", "c", "d", "meta"]);

        // A file written by a newer build (more migrations) is not touched.
        migrate(&mut conn, &good).unwrap();
        assert_eq!(schema_version(&conn).unwrap(), 4);
    }

    #[test]
    fn api_003_users_sessions_tokens_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("state.db");
        let s = State::open(&path).unwrap();
        assert_eq!(s.user_count().unwrap(), 0);
        let a = s
            .create_user("Admin", "$argon2id$x", "admin", false, 100)
            .unwrap();
        assert_eq!((a.id, a.role.as_str(), a.created), (1, "admin", 100));
        assert!(
            matches!(
                s.create_user("admin", "h", "viewer", false, 1),
                Err(StateError::Duplicate(_))
            ),
            "usernames are case-insensitive"
        );
        let v = s.create_user("viewer1", "h", "viewer", true, 100).unwrap();
        assert_eq!(s.user_by_name("ADMIN").unwrap().unwrap().id, a.id);
        assert_eq!(s.admin_count().unwrap(), 1);
        assert!(
            s.update_user(v.id, Some("operator"), None, Some(false))
                .unwrap()
        );
        let v = s.user(v.id).unwrap().unwrap();
        assert_eq!(
            (v.role.as_str(), v.allow_basic_api, v.disabled),
            ("operator", false, false)
        );

        // TOTP steps only move forward.
        s.set_totp(a.id, Some(b"secret"), true).unwrap();
        assert!(s.advance_totp_step(a.id, 10).unwrap());
        assert!(!s.advance_totp_step(a.id, 10).unwrap(), "replay");
        assert!(!s.advance_totp_step(a.id, 9).unwrap());
        s.set_recovery_codes(a.id, &[vec![1], vec![2]]).unwrap();
        assert!(s.use_recovery_code(a.id, &[1]).unwrap());
        assert!(!s.use_recovery_code(a.id, &[1]).unwrap(), "single use");
        assert_eq!(s.recovery_codes_left(a.id).unwrap(), 1);

        s.create_session(b"h1", a.id, "csrf", 100, 200, Some("10.0.0.1"))
            .unwrap();
        s.create_session(b"h2", a.id, "csrf2", 100, 200, None)
            .unwrap();
        assert_eq!(s.session(b"h1").unwrap().unwrap().csrf, "csrf");
        assert_eq!(s.delete_user_sessions(a.id, Some(b"h1")).unwrap(), 1);
        assert!(s.session(b"h2").unwrap().is_none());
        assert_eq!(s.purge_sessions(201, 0).unwrap(), 1, "expired");

        s.create_token("t1", v.id, "grafana", b"hash", "read", None, 100)
            .unwrap();
        assert_eq!(s.tokens_for(v.id).unwrap().len(), 1);
        assert!(!s.delete_token("t1", a.id).unwrap(), "only the owner's");
        // Deleting a user cascades to its tokens and sessions.
        assert!(s.delete_user(v.id).unwrap());
        assert!(s.token("t1").unwrap().is_none());
        drop(s);
        // Reopening keeps data and doesn't re-run migrations.
        let s = State::open(&path).unwrap();
        assert_eq!(s.user_count().unwrap(), 1);
    }
}
