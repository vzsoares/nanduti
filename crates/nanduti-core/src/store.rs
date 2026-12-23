//! SQLite store. The schema is agent-manager v0.50.0's, so zen-inbox reads it
//! unchanged and the one-time import is a row copy.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::rpc::{RpcError, RpcResult};

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS sessions (
	id             TEXT PRIMARY KEY,
	name           TEXT NOT NULL,
	tool           TEXT NOT NULL,
	cwd            TEXT NOT NULL,
	group_name     TEXT NOT NULL,
	status         TEXT NOT NULL,
	archived       INTEGER NOT NULL DEFAULT 0,
	created_at     INTEGER NOT NULL,
	last_status_at INTEGER NOT NULL,
	agent_session_id TEXT NOT NULL DEFAULT '',
	pending_inputs TEXT NOT NULL DEFAULT '[]',
	pending_claimed INTEGER NOT NULL DEFAULT 0,
	launch_prompt  TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS groups (
	name       TEXT PRIMARY KEY,
	sort_order INTEGER NOT NULL DEFAULT 0,
	path       TEXT NOT NULL DEFAULT '',
	archived   INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS settings (
	key   TEXT PRIMARY KEY,
	value TEXT NOT NULL
);
"#;

const MIGRATIONS: &[&str] = &[
    "ALTER TABLE groups ADD COLUMN path TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE sessions ADD COLUMN sort_order INTEGER NOT NULL DEFAULT 0",
    "ALTER TABLE sessions ADD COLUMN acked INTEGER NOT NULL DEFAULT 0",
    "ALTER TABLE sessions ADD COLUMN agent_session_id TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE groups ADD COLUMN archived INTEGER NOT NULL DEFAULT 0",
    "ALTER TABLE sessions ADD COLUMN snapshot TEXT NOT NULL DEFAULT ''",
    "CREATE TABLE IF NOT EXISTS review_targets (session_id TEXT PRIMARY KEY, repo_root TEXT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS review_bases (session_id TEXT NOT NULL, repo_root TEXT NOT NULL, base_ref TEXT NOT NULL, PRIMARY KEY (session_id, repo_root))",
    "CREATE TABLE IF NOT EXISTS review_scopes (session_id TEXT PRIMARY KEY, scope TEXT NOT NULL)",
    "ALTER TABLE sessions ADD COLUMN worktree_repo TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE sessions ADD COLUMN worktree_branch TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE groups ADD COLUMN worktree TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE sessions ADD COLUMN agent_launched_at INTEGER NOT NULL DEFAULT 0",
    "ALTER TABLE sessions ADD COLUMN retired_agent_session_id TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE sessions ADD COLUMN pending_inputs TEXT NOT NULL DEFAULT '[]'",
    "ALTER TABLE sessions ADD COLUMN pending_claimed INTEGER NOT NULL DEFAULT 0",
    "ALTER TABLE sessions ADD COLUMN parent_id TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE sessions ADD COLUMN launch_prompt TEXT NOT NULL DEFAULT ''",
    "CREATE TABLE IF NOT EXISTS session_inbox (
        id           INTEGER PRIMARY KEY AUTOINCREMENT,
        session_id   TEXT    NOT NULL,
        sender_id    TEXT    NOT NULL,
        sender_name  TEXT    NOT NULL,
        body         TEXT    NOT NULL,
        fingerprint  TEXT    NOT NULL,
        sent_at      INTEGER NOT NULL,
        claimed_at   INTEGER NOT NULL DEFAULT 0,
        delivered_at INTEGER NOT NULL DEFAULT 0,
        read_at      INTEGER NOT NULL DEFAULT 0
    )",
    "ALTER TABLE session_inbox ADD COLUMN dropped_at INTEGER NOT NULL DEFAULT 0",
    "CREATE INDEX IF NOT EXISTS session_inbox_queue ON session_inbox (session_id, delivered_at, id)",
    "CREATE INDEX IF NOT EXISTS session_inbox_sender ON session_inbox (session_id, sender_id, sent_at)",
    "CREATE TABLE IF NOT EXISTS tasks (
        id               TEXT PRIMARY KEY,
        title            TEXT NOT NULL,
        body             TEXT NOT NULL DEFAULT '',
        owner_session_id TEXT NOT NULL DEFAULT '',
        state            TEXT NOT NULL DEFAULT 'pending',
        created_at       INTEGER NOT NULL DEFAULT 0,
        updated_at       INTEGER NOT NULL DEFAULT 0
    )",
    "CREATE INDEX IF NOT EXISTS tasks_claimable ON tasks (state, created_at)",
    "CREATE TABLE IF NOT EXISTS task_deps (task_id TEXT NOT NULL, depends_on_id TEXT NOT NULL, PRIMARY KEY (task_id, depends_on_id))",
    "CREATE INDEX IF NOT EXISTS task_deps_reverse ON task_deps (depends_on_id)",
    "CREATE TABLE IF NOT EXISTS file_reservations (
        id          TEXT    PRIMARY KEY,
        session_id  TEXT    NOT NULL,
        pattern     TEXT    NOT NULL,
        mode        TEXT    NOT NULL DEFAULT 'exclusive',
        note        TEXT    NOT NULL DEFAULT '',
        acquired_at INTEGER NOT NULL DEFAULT 0,
        expires_at  INTEGER NOT NULL DEFAULT 0
    )",
    "CREATE UNIQUE INDEX IF NOT EXISTS file_reservations_holder ON file_reservations (session_id, pattern)",
    "CREATE INDEX IF NOT EXISTS file_reservations_live ON file_reservations (expires_at)",
    "CREATE TABLE IF NOT EXISTS review_states (session_id TEXT NOT NULL, repo_root TEXT NOT NULL, state TEXT NOT NULL, PRIMARY KEY (session_id, repo_root))",
    "ALTER TABLE sessions ADD COLUMN tmux_socket TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE sessions ADD COLUMN last_prompt TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE sessions ADD COLUMN relaunch_snapshot TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE sessions ADD COLUMN model_provider TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE sessions ADD COLUMN model TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE sessions ADD COLUMN effort TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE sessions ADD COLUMN profile TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE groups ADD COLUMN base TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE sessions ADD COLUMN after_turn TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE sessions ADD COLUMN after_turn_at INTEGER NOT NULL DEFAULT 0",
    "CREATE TABLE IF NOT EXISTS session_presets (name TEXT PRIMARY KEY, instructions TEXT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS connections (name TEXT PRIMARY KEY, destination TEXT NOT NULL, position INTEGER NOT NULL, created_at INTEGER NOT NULL)",
    "ALTER TABLE sessions ADD COLUMN opened_without_session INTEGER NOT NULL DEFAULT 0",
    "ALTER TABLE connections ADD COLUMN binary TEXT NOT NULL DEFAULT ''",
    "CREATE TABLE IF NOT EXISTS remote_terminals (host TEXT NOT NULL, terminal_id TEXT NOT NULL, session_id TEXT NOT NULL, PRIMARY KEY (host, terminal_id))",
    "CREATE TABLE IF NOT EXISTS env_profiles (name TEXT PRIMARY KEY, vars TEXT NOT NULL DEFAULT '{}')",
    "ALTER TABLE sessions ADD COLUMN environment TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE groups ADD COLUMN environment TEXT NOT NULL DEFAULT ''",
    "CREATE TABLE IF NOT EXISTS conversation_owners (conversation_id TEXT NOT NULL, session_id TEXT NOT NULL, PRIMARY KEY (conversation_id, session_id))",
    "CREATE INDEX IF NOT EXISTS conversation_owners_session ON conversation_owners (session_id)",
    "ALTER TABLE sessions ADD COLUMN released_agent_session_id TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE sessions ADD COLUMN released_launch INTEGER NOT NULL DEFAULT 0",
    "CREATE INDEX IF NOT EXISTS sessions_conversation ON sessions (tool, agent_session_id) WHERE agent_session_id != ''",
    "ALTER TABLE sessions ADD COLUMN spawned_by TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE session_inbox ADD COLUMN unsubmitted_at INTEGER NOT NULL DEFAULT 0",
    "ALTER TABLE file_reservations ADD COLUMN glob TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE session_inbox ADD COLUMN submitted_at INTEGER NOT NULL DEFAULT 0",
    // nanduti additions.
    "CREATE INDEX IF NOT EXISTS sessions_live ON sessions (archived, sort_order)",
    "ALTER TABLE sessions ADD COLUMN kind TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE sessions ADD COLUMN agent_pid INTEGER NOT NULL DEFAULT 0",
    "ALTER TABLE sessions ADD COLUMN launch_options TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE groups ADD COLUMN tool TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE sessions ADD COLUMN created_by TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE session_inbox ADD COLUMN cancelled_at INTEGER NOT NULL DEFAULT 0",
    "ALTER TABLE session_inbox ADD COLUMN replaced_by INTEGER NOT NULL DEFAULT 0",
];

/// Unix nanoseconds, as agent-manager stores times.
pub fn now_ns() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(ns).unwrap_or(0)
}

/// Reads either encoding agent-manager has used (seconds or nanoseconds).
pub fn decode_time(v: i64) -> i64 {
    if v > 0 && v < 1_000_000_000_000 {
        v * 1_000_000_000
    } else {
        v
    }
}

pub fn ns(d: Duration) -> i64 {
    i64::try_from(d.as_nanos()).unwrap_or(i64::MAX)
}

/// Session kinds: an agent session, or a plain shell terminal.
pub const KIND_TERMINAL: &str = "terminal";

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Session {
    pub id: String,
    pub name: String,
    pub tool: String,
    pub cwd: String,
    pub group: String,
    pub status: String,
    pub archived: bool,
    pub acked: bool,
    pub created_at: i64,
    pub last_status_at: i64,
    pub agent_session_id: String,
    pub retired_agent_session_id: String,
    pub released_agent_session_id: String,
    pub agent_launched_at: i64,
    pub worktree_repo: String,
    pub worktree_branch: String,
    pub parent_id: String,
    pub launch_prompt: String,
    pub last_prompt: String,
    pub tmux_socket: String,
    pub model: String,
    pub effort: String,
    pub environment: String,
    pub after_turn: String,
    pub after_turn_at: i64,
    pub spawned_by: String,
    #[serde(default)]
    pub created_by: String,
    pub sort_order: i64,
    pub kind: String,
    pub agent_pid: i64,
    pub opened_without_session: bool,
    /// The session's own `launch::LaunchOptions` as JSON; empty uses the tool's defaults.
    pub launch_options: String,
}

impl Session {
    /// Terminals are rows of the shell tool; `kind` marks nanduti-made ones.
    pub fn is_terminal(&self) -> bool {
        self.kind == KIND_TERMINAL || self.tool == KIND_TERMINAL
    }
}

const SESSION_COLS: &str = "id, name, tool, cwd, group_name, status, archived, acked, created_at, last_status_at, \
agent_session_id, retired_agent_session_id, released_agent_session_id, agent_launched_at, worktree_repo, \
worktree_branch, parent_id, launch_prompt, last_prompt, tmux_socket, model, effort, environment, after_turn, \
spawned_by, sort_order, kind, agent_pid, opened_without_session, after_turn_at, launch_options, created_by";

/// Same columns with the large text fields blanked, for list views.
const SESSION_COLS_LIGHT: &str = "id, name, tool, cwd, group_name, status, archived, acked, created_at, last_status_at, \
agent_session_id, retired_agent_session_id, released_agent_session_id, agent_launched_at, worktree_repo, \
worktree_branch, parent_id, '', substr(last_prompt, 1, 200), tmux_socket, model, effort, environment, after_turn, \
spawned_by, sort_order, kind, agent_pid, opened_without_session, after_turn_at, launch_options, created_by";

fn session_row(r: &Row) -> rusqlite::Result<Session> {
    Ok(Session {
        id: r.get(0)?,
        name: r.get(1)?,
        tool: r.get(2)?,
        cwd: r.get(3)?,
        group: r.get(4)?,
        status: r.get(5)?,
        archived: r.get::<_, i64>(6)? != 0,
        acked: r.get::<_, i64>(7)? != 0,
        created_at: decode_time(r.get(8)?),
        last_status_at: decode_time(r.get(9)?),
        agent_session_id: r.get(10)?,
        retired_agent_session_id: r.get(11)?,
        released_agent_session_id: r.get(12)?,
        agent_launched_at: decode_time(r.get(13)?),
        worktree_repo: r.get(14)?,
        worktree_branch: r.get(15)?,
        parent_id: r.get(16)?,
        launch_prompt: r.get(17)?,
        last_prompt: r.get(18)?,
        tmux_socket: r.get(19)?,
        model: r.get(20)?,
        effort: r.get(21)?,
        environment: r.get(22)?,
        after_turn: r.get(23)?,
        spawned_by: r.get(24)?,
        sort_order: r.get(25)?,
        kind: r.get(26)?,
        agent_pid: r.get(27)?,
        opened_without_session: r.get::<_, i64>(28)? != 0,
        after_turn_at: decode_time(r.get(29)?),
        launch_options: r.get(30)?,
        created_by: r.get(31)?,
    })
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Group {
    /// Full path, `parent/child`.
    pub name: String,
    pub sort_order: i64,
    /// Default directory for sessions in the group.
    pub path: String,
    pub archived: bool,
    pub worktree: String,
    pub base: String,
    pub environment: String,
    pub tool: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct InboxMessage {
    pub id: i64,
    pub session_id: String,
    pub sender_id: String,
    pub sender_name: String,
    pub body: String,
    pub fingerprint: String,
    pub sent_at: i64,
    pub claimed_at: i64,
    pub delivered_at: i64,
    pub dropped_at: i64,
    pub unsubmitted_at: i64,
    pub submitted_at: i64,
    pub read_at: i64,
    /// A cancelled row also has `delivered_at` set, so every reader of the
    /// queue, older ones included, passes over it.
    pub cancelled_at: i64,
    /// The message sent in place of this one.
    pub replaced_by: i64,
}

impl InboxMessage {
    /// The stored state; `held` is decided by the caller from the target.
    pub fn status(&self) -> &'static str {
        if self.cancelled_at > 0 {
            "cancelled"
        } else if self.unsubmitted_at > 0 {
            "unsubmitted"
        } else if self.dropped_at > 0 {
            "dropped"
        } else if self.read_at > 0 {
            "answered"
        } else if self.submitted_at > 0 {
            "submitted"
        } else if self.delivered_at > 0 {
            "delivered"
        } else {
            "queued"
        }
    }

    /// The recipient has it, or it is being typed in now.
    pub fn typed(&self) -> bool {
        self.claimed_at > 0 && self.status() != "dropped"
    }
}

fn inbox_row(r: &Row) -> rusqlite::Result<InboxMessage> {
    Ok(InboxMessage {
        id: r.get(0)?,
        session_id: r.get(1)?,
        sender_id: r.get(2)?,
        sender_name: r.get(3)?,
        body: r.get(4)?,
        fingerprint: r.get(5)?,
        sent_at: r.get(6)?,
        claimed_at: r.get(7)?,
        delivered_at: r.get(8)?,
        dropped_at: r.get(9)?,
        unsubmitted_at: r.get(10)?,
        submitted_at: r.get(11)?,
        read_at: r.get(12)?,
        cancelled_at: r.get(13)?,
        replaced_by: r.get(14)?,
    })
}

const INBOX_COLS: &str = "id, session_id, sender_id, sender_name, body, fingerprint, sent_at, claimed_at, delivered_at, dropped_at, unsubmitted_at, submitted_at, read_at, cancelled_at, replaced_by";

#[derive(Debug, Clone, Copy)]
pub struct InboxLimits {
    pub queue_cap: i64,
    /// Undelivered messages one sender may hold in a recipient's queue.
    pub sender_cap: i64,
    /// Messages from one sender typed into a recipient per `rate_window`;
    /// more wait in the queue.
    pub rate_cap: i64,
    pub rate_window: Duration,
    pub dedupe_window: Duration,
}

pub const DEFAULT_INBOX_LIMITS: InboxLimits = InboxLimits {
    queue_cap: 20,
    sender_cap: 10,
    rate_cap: 5,
    rate_window: Duration::from_secs(60),
    dedupe_window: Duration::from_secs(600),
};

pub const ERR_INBOX_FULL: &str = "the recipient's queue is full; wait for it to read what is already queued";
pub const ERR_INBOX_SENDER: &str =
    "too many of your messages are already waiting for this session; wait for it to take them";
pub const ERR_INBOX_DUPLICATE: &str = "an identical message is already queued or was just sent";

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Task {
    pub id: String,
    pub title: String,
    pub body: String,
    pub owner_session_id: String,
    pub state: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub depends_on: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Reservation {
    pub id: String,
    pub session_id: String,
    pub pattern: String,
    pub mode: String,
    pub note: String,
    pub acquired_at: i64,
    pub expires_at: i64,
}

pub struct Store {
    pub conn: Connection,
}

fn like_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
}

pub fn not_found(what: &str, id: &str) -> RpcError {
    RpcError::new(format!("no {what} {id}"))
}

impl Store {
    pub fn open(path: &Path) -> rusqlite::Result<Store> {
        let conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(30))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        let s = Store { conn };
        s.migrate()?;
        Ok(s)
    }

    /// A read-only connection to a store `open` has created. Under WAL it
    /// reads beside the writer instead of queueing behind it.
    pub fn open_reader(path: &Path) -> rusqlite::Result<Store> {
        let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(Duration::from_secs(30))?;
        conn.pragma_update(None, "query_only", true)?;
        Ok(Store { conn })
    }

    pub fn open_memory() -> rusqlite::Result<Store> {
        let s = Store {
            conn: Connection::open_in_memory()?,
        };
        s.migrate()?;
        Ok(s)
    }

    fn migrate(&self) -> rusqlite::Result<()> {
        self.conn.execute_batch(SCHEMA)?;
        for m in MIGRATIONS {
            if let Err(e) = self.conn.execute_batch(m)
                && !e.to_string().contains("duplicate column")
            {
                return Err(e);
            }
        }
        Ok(())
    }

    // ---- sessions ----

    pub fn insert_session(&self, s: &Session) -> rusqlite::Result<()> {
        let order: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(sort_order) + 1, 0) FROM sessions WHERE group_name = ?1 AND parent_id = ?2",
            params![s.group, s.parent_id],
            |r| r.get(0),
        )?;
        if !s.group.is_empty() {
            self.ensure_group(&s.group)?;
        }
        self.conn.execute(
            "INSERT INTO sessions (id, name, tool, cwd, group_name, status, archived, acked, created_at, last_status_at, \
             agent_session_id, agent_launched_at, worktree_repo, worktree_branch, parent_id, launch_prompt, tmux_socket, \
             model, effort, environment, spawned_by, sort_order, kind, opened_without_session, launch_options, created_by) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, 0, ?7, ?7, ?8, ?7, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22)",
            params![
                s.id,
                s.name,
                s.tool,
                s.cwd,
                s.group,
                s.status,
                s.created_at,
                s.agent_session_id,
                s.worktree_repo,
                s.worktree_branch,
                s.parent_id,
                s.launch_prompt,
                s.tmux_socket,
                s.model,
                s.effort,
                s.environment,
                s.spawned_by,
                order,
                s.kind,
                i64::from(s.opened_without_session),
                s.launch_options,
                s.created_by,
            ],
        )?;
        Ok(())
    }

    /// Sessions, not archived unless asked. Large text columns stay out.
    pub fn sessions(&self, include_archived: bool) -> rusqlite::Result<Vec<Session>> {
        let sql = if include_archived {
            format!("SELECT {SESSION_COLS_LIGHT} FROM sessions ORDER BY group_name, sort_order, created_at")
        } else {
            format!(
                "SELECT {SESSION_COLS_LIGHT} FROM sessions WHERE archived = 0 ORDER BY group_name, sort_order, created_at"
            )
        };
        let mut st = self.conn.prepare_cached(&sql)?;
        st.query_map([], session_row)?.collect()
    }

    /// Archived sessions, newest first, paged.
    pub fn archived_sessions(&self, limit: i64, offset: i64) -> rusqlite::Result<Vec<Session>> {
        let sql = format!(
            "SELECT {SESSION_COLS_LIGHT} FROM sessions WHERE archived = 1 ORDER BY last_status_at DESC LIMIT ?1 OFFSET ?2"
        );
        let mut st = self.conn.prepare_cached(&sql)?;
        st.query_map(params![limit, offset], session_row)?.collect()
    }

    pub fn session(&self, id: &str) -> rusqlite::Result<Option<Session>> {
        let sql = format!("SELECT {SESSION_COLS} FROM sessions WHERE id = ?1");
        self.conn.query_row(&sql, [id], session_row).optional()
    }

    pub fn snapshot(&self, id: &str) -> rusqlite::Result<String> {
        Ok(self
            .conn
            .query_row("SELECT snapshot FROM sessions WHERE id = ?1", [id], |r| r.get(0))
            .optional()?
            .unwrap_or_default())
    }

    pub fn require_session(&self, id: &str) -> RpcResult<Session> {
        self.session(id)?.ok_or_else(|| not_found("session", id))
    }

    pub fn set_status(&self, id: &str, status: &str) -> rusqlite::Result<bool> {
        let n = self.conn.execute(
            "UPDATE sessions SET status = ?2, last_status_at = ?3, acked = CASE WHEN ?2 IN ('working','starting') THEN 0 ELSE acked END \
             WHERE id = ?1 AND status != ?2",
            params![id, status, now_ns()],
        )?;
        Ok(n > 0)
    }

    pub fn set_field(&self, id: &str, column: SessionColumn, value: &str) -> rusqlite::Result<usize> {
        let sql = format!("UPDATE sessions SET {} = ?2 WHERE id = ?1", column.name());
        self.conn.execute(&sql, params![id, value])
    }

    pub fn set_int(&self, id: &str, column: SessionIntColumn, value: i64) -> rusqlite::Result<usize> {
        let sql = format!("UPDATE sessions SET {} = ?2 WHERE id = ?1", column.name());
        self.conn.execute(&sql, params![id, value])
    }

    pub fn set_archived(&self, id: &str, archived: bool) -> rusqlite::Result<usize> {
        self.conn.execute(
            "UPDATE sessions SET archived = ?2, last_status_at = ?3 WHERE id = ?1",
            params![id, i64::from(archived), now_ns()],
        )
    }

    /// Follow a new conversation id, retiring the previous one.
    pub fn follow_conversation(&self, id: &str, conversation: &str) -> rusqlite::Result<bool> {
        if conversation.is_empty() {
            return Ok(false);
        }
        let tx = self.conn.unchecked_transaction()?;
        let cur: Option<String> = tx
            .query_row("SELECT agent_session_id FROM sessions WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .optional()?;
        let Some(cur) = cur else { return Ok(false) };
        tx.execute(
            "INSERT OR IGNORE INTO conversation_owners (conversation_id, session_id) VALUES (?1, ?2)",
            params![conversation, id],
        )?;
        if cur == conversation {
            tx.commit()?;
            return Ok(false);
        }
        tx.execute(
            "UPDATE sessions SET agent_session_id = ?2, retired_agent_session_id = CASE WHEN ?3 != '' THEN ?3 ELSE retired_agent_session_id END WHERE id = ?1",
            params![id, conversation, cur],
        )?;
        tx.commit()?;
        Ok(true)
    }

    pub fn delete_session(&self, id: &str) -> rusqlite::Result<usize> {
        let tx = self.conn.unchecked_transaction()?;
        let n = tx.execute("DELETE FROM sessions WHERE id = ?1", [id])?;
        tx.execute("DELETE FROM conversation_owners WHERE session_id = ?1", [id])?;
        tx.execute("DELETE FROM file_reservations WHERE session_id = ?1", [id])?;
        tx.execute("DELETE FROM review_targets WHERE session_id = ?1", [id])?;
        tx.execute("DELETE FROM review_bases WHERE session_id = ?1", [id])?;
        tx.execute("DELETE FROM review_states WHERE session_id = ?1", [id])?;
        tx.commit()?;
        Ok(n)
    }

    /// Live (not archived) sessions with this name in this group.
    pub fn live_named(&self, name: &str, group: &str) -> rusqlite::Result<Vec<String>> {
        let mut st = self.conn.prepare_cached(
            "SELECT id FROM sessions WHERE name = ?1 AND group_name = ?2 AND archived = 0 AND status != 'dead' AND kind = '' AND tool != 'terminal'",
        )?;
        st.query_map(params![name, group], |r| r.get(0))?.collect()
    }

    pub fn session_by_conversation(&self, conversation: &str) -> rusqlite::Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT session_id FROM conversation_owners WHERE conversation_id = ?1 LIMIT 1",
                [conversation],
                |r| r.get(0),
            )
            .optional()
    }

    // ---- groups ----

    pub fn groups(&self) -> rusqlite::Result<Vec<Group>> {
        let mut st = self.conn.prepare_cached(
            "SELECT name, sort_order, path, archived, worktree, base, environment, tool FROM groups ORDER BY sort_order, name",
        )?;
        st.query_map([], |r| {
            Ok(Group {
                name: r.get(0)?,
                sort_order: r.get(1)?,
                path: r.get(2)?,
                archived: r.get::<_, i64>(3)? != 0,
                worktree: r.get(4)?,
                base: r.get(5)?,
                environment: r.get(6)?,
                tool: r.get(7)?,
            })
        })?
        .collect()
    }

    pub fn group(&self, name: &str) -> rusqlite::Result<Option<Group>> {
        Ok(self.groups()?.into_iter().find(|g| g.name == name))
    }

    /// Create the group and its missing parents.
    pub fn ensure_group(&self, name: &str) -> rusqlite::Result<()> {
        if name.is_empty() {
            return Ok(());
        }
        let mut path = String::new();
        for part in name.split('/') {
            if !path.is_empty() {
                path.push('/');
            }
            path.push_str(part);
            let order: i64 = self
                .conn
                .query_row("SELECT COALESCE(MAX(sort_order), 0) + 1 FROM groups", [], |r| r.get(0))?;
            self.conn.execute(
                "INSERT OR IGNORE INTO groups (name, sort_order) VALUES (?1, ?2)",
                params![path, order],
            )?;
        }
        Ok(())
    }

    pub fn upsert_group(&self, g: &Group) -> rusqlite::Result<()> {
        self.ensure_group(&g.name)?;
        self.conn.execute(
            "UPDATE groups SET path = ?2, worktree = ?3, base = ?4, environment = ?5, tool = ?6 WHERE name = ?1",
            params![g.name, g.path, g.worktree, g.base, g.environment, g.tool],
        )?;
        Ok(())
    }

    /// Delete the group and its subgroups; their sessions move to the root.
    /// Returns the removed group names and the moved session ids.
    pub fn delete_group(&self, name: &str) -> rusqlite::Result<(Vec<String>, Vec<String>)> {
        let tx = self.conn.unchecked_transaction()?;
        let like = format!("{}/%", like_escape(name));
        let removed: Vec<String> = {
            let mut st =
                tx.prepare("SELECT name FROM groups WHERE name = ?1 OR name LIKE ?2 ESCAPE '\\' ORDER BY name")?;
            st.query_map(params![name, like], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        let moved: Vec<String> = {
            let mut st = tx.prepare(
                "SELECT id FROM sessions WHERE (group_name = ?1 OR group_name LIKE ?2 ESCAPE '\\') ORDER BY group_name, sort_order, created_at",
            )?;
            st.query_map(params![name, like], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        tx.execute(
            "UPDATE sessions SET group_name = '' WHERE group_name = ?1 OR group_name LIKE ?2 ESCAPE '\\'",
            params![name, like],
        )?;
        tx.execute(
            "DELETE FROM groups WHERE name = ?1 OR name LIKE ?2 ESCAPE '\\'",
            params![name, like],
        )?;
        tx.commit()?;
        Ok((removed, moved))
    }

    pub fn set_group_archived(&self, name: &str, archived: bool) -> rusqlite::Result<usize> {
        self.conn.execute(
            "UPDATE groups SET archived = ?2 WHERE name = ?1",
            params![name, i64::from(archived)],
        )
    }

    pub fn rename_group(&self, from: &str, to: &str) -> rusqlite::Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        let like = format!("{}/%", like_escape(from));
        // substr counts characters, not bytes.
        let cut = i64::try_from(from.chars().count()).unwrap_or(i64::MAX - 1) + 1;
        tx.execute(
            "UPDATE groups SET name = ?2 || substr(name, ?3) WHERE name = ?1 OR name LIKE ?4 ESCAPE '\\'",
            params![from, to, cut, like],
        )?;
        tx.execute(
            "UPDATE sessions SET group_name = ?2 || substr(group_name, ?3) WHERE group_name = ?1 OR group_name LIKE ?4 ESCAPE '\\'",
            params![from, to, cut, like],
        )?;
        tx.commit()
    }

    // ---- settings ----

    pub fn setting(&self, key: &str) -> rusqlite::Result<Option<String>> {
        self.conn
            .query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| r.get(0))
            .optional()
    }

    pub fn set_setting(&self, key: &str, value: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn settings(&self) -> rusqlite::Result<BTreeMap<String, String>> {
        let mut st = self
            .conn
            .prepare_cached("SELECT key, value FROM settings ORDER BY key")?;
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
    }

    // ---- presets ----

    pub fn presets(&self) -> rusqlite::Result<Vec<(String, String)>> {
        let mut st = self
            .conn
            .prepare_cached("SELECT name, instructions FROM session_presets ORDER BY name")?;
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
    }

    pub fn preset(&self, name: &str) -> rusqlite::Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT instructions FROM session_presets WHERE name = ?1",
                [name],
                |r| r.get(0),
            )
            .optional()
    }

    pub fn save_preset(&self, name: &str, instructions: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT INTO session_presets (name, instructions) VALUES (?1, ?2) ON CONFLICT(name) DO UPDATE SET instructions = excluded.instructions",
            params![name, instructions],
        )?;
        Ok(())
    }

    pub fn delete_preset(&self, name: &str) -> rusqlite::Result<bool> {
        Ok(self
            .conn
            .execute("DELETE FROM session_presets WHERE name = ?1", [name])?
            > 0)
    }

    // ---- env profiles ----

    pub fn env_profiles(&self) -> rusqlite::Result<Vec<(String, BTreeMap<String, String>)>> {
        let mut st = self
            .conn
            .prepare_cached("SELECT name, vars FROM env_profiles ORDER BY name")?;
        st.query_map([], |r| {
            let vars: String = r.get(1)?;
            Ok((r.get(0)?, serde_json::from_str(&vars).unwrap_or_default()))
        })?
        .collect()
    }

    pub fn env_profile(&self, name: &str) -> rusqlite::Result<Option<BTreeMap<String, String>>> {
        let raw: Option<String> = self
            .conn
            .query_row("SELECT vars FROM env_profiles WHERE name = ?1", [name], |r| r.get(0))
            .optional()?;
        Ok(raw.map(|v| serde_json::from_str(&v).unwrap_or_default()))
    }

    pub fn put_env_profile(&self, name: &str, vars: &BTreeMap<String, String>) -> rusqlite::Result<()> {
        let raw = serde_json::to_string(vars).unwrap_or_else(|_| "{}".into());
        self.conn.execute(
            "INSERT INTO env_profiles (name, vars) VALUES (?1, ?2) ON CONFLICT(name) DO UPDATE SET vars = excluded.vars",
            params![name, raw],
        )?;
        Ok(())
    }

    pub fn delete_env_profile(&self, name: &str) -> rusqlite::Result<bool> {
        Ok(self.conn.execute("DELETE FROM env_profiles WHERE name = ?1", [name])? > 0)
    }

    // ---- inbox ----

    /// Append one message; every limit rides the INSERT so concurrent
    /// senders cannot slip past a check.
    pub fn enqueue(&self, m: &InboxMessage, limits: InboxLimits) -> RpcResult<i64> {
        let dedupe_from = m.sent_at - ns(limits.dedupe_window);
        let n = self.conn.execute(
            "INSERT INTO session_inbox (session_id, sender_id, sender_name, body, fingerprint, sent_at)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6
             WHERE (SELECT COUNT(*) FROM session_inbox WHERE session_id = ?1 AND delivered_at = 0) < ?7
               AND (SELECT COUNT(*) FROM session_inbox WHERE session_id = ?1 AND sender_id = ?2 AND delivered_at = 0) < ?8
               AND NOT EXISTS (SELECT 1 FROM session_inbox WHERE session_id = ?1 AND sender_id = ?2 AND fingerprint = ?5 AND sent_at >= ?9 AND cancelled_at = 0)",
            params![
                m.session_id,
                m.sender_id,
                m.sender_name,
                m.body,
                m.fingerprint,
                m.sent_at,
                limits.queue_cap,
                limits.sender_cap,
                dedupe_from
            ],
        )?;
        if n == 1 {
            return Ok(self.conn.last_insert_rowid());
        }
        let count = |sql: &str, p: &[&dyn rusqlite::ToSql]| -> rusqlite::Result<i64> {
            self.conn.query_row(sql, p, |r| r.get(0))
        };
        if count(
            "SELECT COUNT(*) FROM session_inbox WHERE session_id = ?1 AND delivered_at = 0",
            &[&m.session_id],
        )? >= limits.queue_cap
        {
            return Err(RpcError::new(ERR_INBOX_FULL));
        }
        if count(
            "SELECT COUNT(*) FROM session_inbox WHERE session_id = ?1 AND sender_id = ?2 AND delivered_at = 0",
            &[&m.session_id, &m.sender_id],
        )? >= limits.sender_cap
        {
            return Err(RpcError::new(ERR_INBOX_SENDER));
        }
        if count(
            "SELECT COUNT(*) FROM session_inbox WHERE session_id = ?1 AND sender_id = ?2 AND fingerprint = ?3 AND sent_at >= ?4 AND cancelled_at = 0",
            &[&m.session_id, &m.sender_id, &m.fingerprint, &dedupe_from],
        )? > 0
        {
            return Err(RpcError::new(ERR_INBOX_DUPLICATE));
        }
        Err(RpcError::new("message was not queued"))
    }

    pub fn message(&self, id: i64) -> rusqlite::Result<Option<InboxMessage>> {
        let sql = format!("SELECT {INBOX_COLS} FROM session_inbox WHERE id = ?1");
        self.conn.query_row(&sql, [id], inbox_row).optional()
    }

    /// The oldest undelivered message for a session whose sender is under
    /// the rate at `now`; a claimed one is always returned so it resolves.
    pub fn head_message(
        &self,
        session_id: &str,
        now: i64,
        limits: InboxLimits,
    ) -> rusqlite::Result<Option<InboxMessage>> {
        let sql = format!(
            "SELECT {INBOX_COLS} FROM session_inbox m WHERE session_id = ?1 AND delivered_at = 0
               AND (claimed_at != 0 OR (SELECT COUNT(*) FROM session_inbox p
                    WHERE p.session_id = ?1 AND p.sender_id = m.sender_id AND p.claimed_at >= ?2) < ?3)
             ORDER BY id LIMIT 1"
        );
        let from = now - ns(limits.rate_window);
        self.conn
            .query_row(&sql, params![session_id, from, limits.rate_cap], inbox_row)
            .optional()
    }

    /// The sender of `m` has had `rate_cap` messages typed into its
    /// recipient within the window, so `m` waits.
    pub fn paced(&self, m: &InboxMessage, now: i64, limits: InboxLimits) -> rusqlite::Result<bool> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM session_inbox WHERE session_id = ?1 AND sender_id = ?2 AND claimed_at >= ?3",
            params![m.session_id, m.sender_id, now - ns(limits.rate_window)],
            |r| r.get(0),
        )?;
        Ok(n >= limits.rate_cap)
    }

    /// 1-based place of `m` among its recipient's undelivered messages.
    pub fn queue_position(&self, m: &InboxMessage) -> rusqlite::Result<i64> {
        self.conn.query_row(
            "SELECT COUNT(*) FROM session_inbox WHERE session_id = ?1 AND delivered_at = 0 AND id <= ?2",
            params![m.session_id, m.id],
            |r| r.get(0),
        )
    }

    /// Sessions with undelivered messages.
    pub fn sessions_with_mail(&self) -> rusqlite::Result<Vec<String>> {
        let mut st = self
            .conn
            .prepare_cached("SELECT DISTINCT session_id FROM session_inbox WHERE delivered_at = 0")?;
        st.query_map([], |r| r.get(0))?.collect()
    }

    pub fn queued_counts(&self) -> rusqlite::Result<BTreeMap<String, i64>> {
        let mut st = self.conn.prepare_cached(
            "SELECT session_id, COUNT(*) FROM session_inbox WHERE delivered_at = 0 GROUP BY session_id",
        )?;
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
    }

    /// Claim at most once: only an unclaimed, undelivered row.
    pub fn claim_message(&self, id: i64, at: i64) -> rusqlite::Result<bool> {
        Ok(self.conn.execute(
            "UPDATE session_inbox SET claimed_at = ?2 WHERE id = ?1 AND claimed_at = 0 AND delivered_at = 0",
            params![id, at],
        )? > 0)
    }

    /// Withdraw the sender's own message while nothing has claimed it.
    pub fn cancel_message(&self, id: i64, sender_id: &str, at: i64) -> rusqlite::Result<bool> {
        Ok(self.conn.execute(
            "UPDATE session_inbox SET cancelled_at = ?3, delivered_at = ?3 WHERE id = ?1 AND sender_id = ?2 AND claimed_at = 0 AND delivered_at = 0",
            params![id, sender_id, at],
        )? > 0)
    }

    /// Queue `m` in place of `old`, its sender's earlier message to the same
    /// recipient. `old` is withdrawn, or if it was typed in, `typed_note`
    /// opens the new body. Returns the new id and what became of `old`.
    pub fn replace_message(
        &self,
        old: i64,
        m: &InboxMessage,
        typed_note: &str,
        limits: InboxLimits,
    ) -> RpcResult<(i64, InboxMessage)> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        self.cancel_message(old, &m.sender_id, m.sent_at)?;
        let was = self
            .message(old)?
            .ok_or_else(|| not_found("message", &old.to_string()))?;
        if was.replaced_by != 0 {
            return Err(RpcError::new(format!(
                "message {old} was already replaced by message {}; replace that one instead",
                was.replaced_by
            )));
        }
        let id = if was.typed() {
            let body = format!("{typed_note}\n\n{}", m.body);
            self.enqueue(&InboxMessage { body, ..m.clone() }, limits)?
        } else {
            self.enqueue(m, limits)?
        };
        self.conn.execute(
            "UPDATE session_inbox SET replaced_by = ?2 WHERE id = ?1",
            params![old, id],
        )?;
        tx.commit()?;
        Ok((id, was))
    }

    /// Returns a claimed, undelivered message to the queue.
    pub fn release_claim(&self, id: i64) -> rusqlite::Result<usize> {
        self.conn.execute(
            "UPDATE session_inbox SET claimed_at = 0 WHERE id = ?1 AND delivered_at = 0",
            params![id],
        )
    }

    pub fn mark_delivered(&self, id: i64, at: i64) -> rusqlite::Result<usize> {
        self.conn.execute(
            "UPDATE session_inbox SET delivered_at = ?2 WHERE id = ?1 AND delivered_at = 0",
            params![id, at],
        )
    }

    /// Typed and Enter pressed; delivered once the recipient reports a turn.
    pub fn mark_submitted(&self, id: i64, at: i64) -> rusqlite::Result<usize> {
        self.conn.execute(
            "UPDATE session_inbox SET delivered_at = ?2, submitted_at = ?2 WHERE id = ?1 AND delivered_at = 0",
            params![id, at],
        )
    }

    /// The recipient started a turn: submitted messages count as delivered.
    pub fn confirm_submitted(&self, session_id: &str) -> rusqlite::Result<usize> {
        self.conn.execute(
            "UPDATE session_inbox SET submitted_at = 0 WHERE session_id = ?1 AND submitted_at != 0",
            [session_id],
        )
    }

    /// The recipient came to rest without a turn on a submitted message.
    pub fn retire_submitted(&self, session_id: &str, at: i64) -> rusqlite::Result<usize> {
        self.conn.execute(
            "UPDATE session_inbox SET dropped_at = ?2, unsubmitted_at = ?2, submitted_at = 0 WHERE session_id = ?1 AND submitted_at != 0",
            params![session_id, at],
        )
    }

    pub fn mark_dropped(&self, id: i64, at: i64) -> rusqlite::Result<usize> {
        self.conn.execute(
            "UPDATE session_inbox SET delivered_at = ?2, dropped_at = ?2 WHERE id = ?1 AND delivered_at = 0",
            params![id, at],
        )
    }

    pub fn mark_unsubmitted(&self, id: i64, at: i64) -> rusqlite::Result<usize> {
        self.conn.execute(
            "UPDATE session_inbox SET delivered_at = ?2, dropped_at = ?2, unsubmitted_at = ?2 WHERE id = ?1 AND delivered_at = 0",
            params![id, at],
        )
    }

    /// Messages still in the recipient's queue, this one included.
    pub fn queued_count(&self, session_id: &str) -> rusqlite::Result<i64> {
        self.conn.query_row(
            "SELECT COUNT(*) FROM session_inbox WHERE session_id = ?1 AND (delivered_at = 0 OR submitted_at != 0)",
            [session_id],
            |r| r.get(0),
        )
    }

    /// The recipient answered the sender: messages from that sender count as read.
    pub fn mark_read(&self, recipient: &str, sender: &str, at: i64) -> rusqlite::Result<usize> {
        self.conn.execute(
            "UPDATE session_inbox SET read_at = ?3 WHERE session_id = ?1 AND sender_id = ?2 AND delivered_at > 0 AND dropped_at = 0 AND cancelled_at = 0 AND read_at = 0",
            params![recipient, sender, at],
        )
    }

    /// Delivered rows older than `before` age out; undelivered ones stay.
    pub fn prune_inbox(&self, before: i64) -> rusqlite::Result<usize> {
        self.conn.execute(
            "DELETE FROM session_inbox WHERE delivered_at != 0 AND delivered_at < ?1",
            [before],
        )
    }

    // ---- reservations ----

    pub fn reservations(&self, now: i64) -> rusqlite::Result<Vec<Reservation>> {
        let mut st = self.conn.prepare_cached(
            "SELECT id, session_id, pattern, mode, note, acquired_at, expires_at FROM file_reservations \
             WHERE expires_at = 0 OR expires_at > ?1 ORDER BY acquired_at",
        )?;
        st.query_map([now], |r| {
            Ok(Reservation {
                id: r.get(0)?,
                session_id: r.get(1)?,
                pattern: r.get(2)?,
                mode: r.get(3)?,
                note: r.get(4)?,
                acquired_at: r.get(5)?,
                expires_at: r.get(6)?,
            })
        })?
        .collect()
    }

    pub fn put_reservation(&self, r: &Reservation) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT INTO file_reservations (id, session_id, pattern, mode, note, acquired_at, expires_at, glob) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?3) \
             ON CONFLICT(session_id, pattern) DO UPDATE SET mode = excluded.mode, note = excluded.note, \
             acquired_at = excluded.acquired_at, expires_at = excluded.expires_at",
            params![
                r.id,
                r.session_id,
                r.pattern,
                r.mode,
                r.note,
                r.acquired_at,
                r.expires_at
            ],
        )?;
        Ok(())
    }

    pub fn release(&self, session_id: &str, pattern: Option<&str>) -> rusqlite::Result<usize> {
        match pattern {
            Some(p) => self.conn.execute(
                "DELETE FROM file_reservations WHERE session_id = ?1 AND pattern = ?2",
                params![session_id, p],
            ),
            None => self
                .conn
                .execute("DELETE FROM file_reservations WHERE session_id = ?1", [session_id]),
        }
    }

    // ---- tasks ----

    pub fn tasks(&self) -> rusqlite::Result<Vec<Task>> {
        let mut st = self.conn.prepare_cached(
            "SELECT id, title, body, owner_session_id, state, created_at, updated_at FROM tasks ORDER BY created_at",
        )?;
        let mut tasks: Vec<Task> = st
            .query_map([], |r| {
                Ok(Task {
                    id: r.get(0)?,
                    title: r.get(1)?,
                    body: r.get(2)?,
                    owner_session_id: r.get(3)?,
                    state: r.get(4)?,
                    created_at: r.get(5)?,
                    updated_at: r.get(6)?,
                    depends_on: Vec::new(),
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        let mut deps = self
            .conn
            .prepare_cached("SELECT task_id, depends_on_id FROM task_deps")?;
        let pairs: Vec<(String, String)> = deps
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (t, d) in pairs {
            if let Some(task) = tasks.iter_mut().find(|x| x.id == t) {
                task.depends_on.push(d);
            }
        }
        Ok(tasks)
    }

    pub fn put_task(&self, t: &Task) -> rusqlite::Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO tasks (id, title, body, owner_session_id, state, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
             ON CONFLICT(id) DO UPDATE SET title = excluded.title, body = excluded.body, owner_session_id = excluded.owner_session_id, \
             state = excluded.state, updated_at = excluded.updated_at",
            params![t.id, t.title, t.body, t.owner_session_id, t.state, t.created_at, t.updated_at],
        )?;
        tx.execute("DELETE FROM task_deps WHERE task_id = ?1", [&t.id])?;
        for d in &t.depends_on {
            tx.execute(
                "INSERT OR IGNORE INTO task_deps (task_id, depends_on_id) VALUES (?1, ?2)",
                params![t.id, d],
            )?;
        }
        tx.commit()
    }

    /// Claim a pending task for `owner` only if it is still pending.
    pub fn claim_task(&self, id: &str, owner: &str, at: i64) -> rusqlite::Result<bool> {
        Ok(self.conn.execute(
            "UPDATE tasks SET owner_session_id = ?2, state = 'in_progress', updated_at = ?3 WHERE id = ?1 AND state = 'pending'",
            params![id, owner, at],
        )? > 0)
    }
}

/// Text columns of `sessions` that handlers may set one at a time.
#[derive(Debug, Clone, Copy)]
pub enum SessionColumn {
    Name,
    Cwd,
    Group,
    LastPrompt,
    AfterTurn,
    TmuxSocket,
    ReleasedAgentSessionId,
    Snapshot,
    Tool,
    WorktreeBranch,
    Environment,
    Model,
    Effort,
    LaunchOptions,
}

impl SessionColumn {
    fn name(self) -> &'static str {
        match self {
            SessionColumn::Name => "name",
            SessionColumn::Cwd => "cwd",
            SessionColumn::Group => "group_name",
            SessionColumn::LastPrompt => "last_prompt",
            SessionColumn::AfterTurn => "after_turn",
            SessionColumn::TmuxSocket => "tmux_socket",
            SessionColumn::ReleasedAgentSessionId => "released_agent_session_id",
            SessionColumn::Snapshot => "snapshot",
            SessionColumn::Tool => "tool",
            SessionColumn::WorktreeBranch => "worktree_branch",
            SessionColumn::Environment => "environment",
            SessionColumn::Model => "model",
            SessionColumn::Effort => "effort",
            SessionColumn::LaunchOptions => "launch_options",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum SessionIntColumn {
    Acked,
    AgentLaunchedAt,
    AgentPid,
    SortOrder,
    AfterTurnAt,
}

impl SessionIntColumn {
    fn name(self) -> &'static str {
        match self {
            SessionIntColumn::Acked => "acked",
            SessionIntColumn::AgentLaunchedAt => "agent_launched_at",
            SessionIntColumn::AgentPid => "agent_pid",
            SessionIntColumn::SortOrder => "sort_order",
            SessionIntColumn::AfterTurnAt => "after_turn_at",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sess(id: &str, name: &str) -> Session {
        Session {
            id: id.into(),
            name: name.into(),
            tool: "claude".into(),
            cwd: "/tmp".into(),
            group: "g".into(),
            status: "starting".into(),
            created_at: now_ns(),
            ..Default::default()
        }
    }

    fn msg(to: &str, from: &str, body: &str, at: i64) -> InboxMessage {
        InboxMessage {
            session_id: to.into(),
            sender_id: from.into(),
            sender_name: from.into(),
            body: body.into(),
            fingerprint: body.into(),
            sent_at: at,
            ..Default::default()
        }
    }

    #[test]
    fn migrations_are_idempotent() {
        let s = Store::open_memory().unwrap();
        s.migrate().unwrap();
    }

    #[test]
    fn terminal_creator_round_trips() {
        let s = Store::open_memory().unwrap();
        let mut t = sess("t", "shell");
        t.kind = KIND_TERMINAL.into();
        t.created_by = "creator".into();
        s.insert_session(&t).unwrap();
        assert_eq!(s.session("t").unwrap().unwrap().created_by, "creator");
        assert_eq!(s.sessions(false).unwrap()[0].created_by, "creator");
    }

    #[test]
    fn list_skips_archived_and_heavy_columns() {
        let s = Store::open_memory().unwrap();
        let mut a = sess("a", "one");
        a.launch_prompt = "big".repeat(100);
        s.insert_session(&a).unwrap();
        s.insert_session(&sess("b", "two")).unwrap();
        s.set_archived("b", true).unwrap();
        let live = s.sessions(false).unwrap();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].launch_prompt, "");
        assert_eq!(s.sessions(true).unwrap().len(), 2);
        assert_eq!(s.session("a").unwrap().unwrap().launch_prompt.len(), 300);
        assert_eq!(s.archived_sessions(10, 0).unwrap()[0].id, "b");
    }

    #[test]
    fn enqueue_enforces_sender_cap_dedupe_and_cap() {
        let s = Store::open_memory().unwrap();
        let t = now_ns();
        for i in 0..10 {
            s.enqueue(&msg("r", "s", &format!("m{i}"), t), DEFAULT_INBOX_LIMITS)
                .unwrap();
        }
        let e = s.enqueue(&msg("r", "s", "m10", t), DEFAULT_INBOX_LIMITS).unwrap_err();
        assert_eq!(e.message, ERR_INBOX_SENDER);
        let e = s.enqueue(&msg("r", "x", "m0", t), DEFAULT_INBOX_LIMITS);
        assert!(e.is_ok(), "other sender has its own cap");
        s.conn.execute("UPDATE session_inbox SET delivered_at = 1", []).unwrap();
        let later = t + ns(Duration::from_secs(120));
        let e = s
            .enqueue(&msg("r", "s", "m0", later), DEFAULT_INBOX_LIMITS)
            .unwrap_err();
        assert_eq!(e.message, ERR_INBOX_DUPLICATE);
        let much_later = t + ns(Duration::from_secs(700));
        assert!(
            s.enqueue(&msg("r", "s", "m0", much_later), DEFAULT_INBOX_LIMITS)
                .is_ok()
        );
    }

    #[test]
    fn cancel_withdraws_only_the_senders_unclaimed_message() {
        let s = Store::open_memory().unwrap();
        let t = now_ns();
        let send = |body: &str| s.enqueue(&msg("r", "s", body, t), DEFAULT_INBOX_LIMITS).unwrap();
        let first = send("one");
        let second = send("two");
        assert!(!s.cancel_message(first, "x", t).unwrap(), "another sender");
        assert!(s.cancel_message(first, "s", t).unwrap());
        assert!(!s.cancel_message(first, "s", t).unwrap(), "already cancelled");
        assert!(!s.claim_message(first, t).unwrap());
        assert_eq!(
            s.head_message("r", t, DEFAULT_INBOX_LIMITS).unwrap().unwrap().id,
            second
        );
        assert_eq!(s.queued_count("r").unwrap(), 1);
        s.mark_read("r", "s", t).unwrap();
        let kept = s.message(first).unwrap().unwrap();
        assert_eq!((kept.status(), kept.body.as_str()), ("cancelled", "one"));
        assert_eq!((kept.delivered_at, kept.dropped_at, kept.read_at), (t, 0, 0));
        send("one");
        assert!(s.claim_message(second, t).unwrap());
        assert!(!s.cancel_message(second, "s", t).unwrap(), "claimed");
        s.mark_delivered(second, t).unwrap();
        s.release_claim(second).unwrap();
        assert!(!s.cancel_message(second, "s", t).unwrap(), "delivered");
    }

    #[test]
    fn replace_withdraws_a_waiting_message_and_annotates_a_typed_one() {
        let s = Store::open_memory().unwrap();
        let t = now_ns();
        let replace =
            |old: i64, body: &str| s.replace_message(old, &msg("r", "s", body, t), "NOTE", DEFAULT_INBOX_LIMITS);
        let first = s.enqueue(&msg("r", "s", "one", t), DEFAULT_INBOX_LIMITS).unwrap();
        let (second, was) = replace(first, "two").unwrap();
        assert_eq!((was.status(), was.typed()), ("cancelled", false));
        assert_eq!(s.message(first).unwrap().unwrap().replaced_by, second);
        assert_eq!(s.message(second).unwrap().unwrap().body, "two");
        assert_eq!(s.queued_count("r").unwrap(), 1);

        assert!(s.claim_message(second, t).unwrap());
        let (third, was) = replace(second, "three").unwrap();
        assert!(was.typed(), "claimed counts as typed");
        assert_eq!(s.message(third).unwrap().unwrap().body, "NOTE\n\nthree");
        s.mark_delivered(second, t).unwrap();
        let old = s.message(second).unwrap().unwrap();
        assert_eq!((old.status(), old.replaced_by), ("delivered", third));

        let e = replace(second, "four").unwrap_err();
        assert!(
            e.message.contains(&format!("replaced by message {third}")),
            "{}",
            e.message
        );
        assert!(replace(999, "four").is_err(), "unknown");

        s.claim_message(third, t).unwrap();
        s.mark_dropped(third, t).unwrap();
        let (fourth, was) = replace(third, "four").unwrap();
        assert!(!was.typed(), "dropped never reached the pane");
        assert_eq!(s.message(fourth).unwrap().unwrap().body, "four");
    }

    #[test]
    fn a_refused_replacement_leaves_the_old_message_waiting() {
        let s = Store::open_memory().unwrap();
        let t = now_ns();
        let send = |body: &str| s.enqueue(&msg("r", "s", body, t), DEFAULT_INBOX_LIMITS).unwrap();
        let first = send("one");
        send("two");
        let replace = |body: &str| s.replace_message(first, &msg("r", "s", body, t), "NOTE", DEFAULT_INBOX_LIMITS);
        assert_eq!(replace("two").unwrap_err().message, ERR_INBOX_DUPLICATE);
        let old = s.message(first).unwrap().unwrap();
        assert_eq!((old.status(), old.replaced_by), ("queued", 0));
        for i in 2..DEFAULT_INBOX_LIMITS.sender_cap {
            send(&format!("m{i}"));
        }
        replace("one").expect("the withdrawn message frees its place and its text");
    }

    #[test]
    fn a_cancel_racing_a_claim_has_one_winner() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let s = Store::open(&path).unwrap();
        let (claimer, canceller) = (Store::open(&path).unwrap(), Store::open(&path).unwrap());
        let t = now_ns();
        let ids: Vec<i64> = (0..200)
            .map(|i| {
                s.enqueue(&msg(&format!("r{i}"), "s", "x", t), DEFAULT_INBOX_LIMITS)
                    .unwrap()
            })
            .collect();
        let gate = std::sync::Barrier::new(2);
        let (claimed, cancelled) = std::thread::scope(|scope| {
            let (ids, gate) = (&ids, &gate);
            let a = scope.spawn(move || {
                ids.iter()
                    .map(|id| {
                        gate.wait();
                        claimer.claim_message(*id, t).unwrap()
                    })
                    .collect::<Vec<_>>()
            });
            let b = scope.spawn(move || {
                ids.iter()
                    .map(|id| {
                        gate.wait();
                        canceller.cancel_message(*id, "s", t).unwrap()
                    })
                    .collect::<Vec<_>>()
            });
            (a.join().unwrap(), b.join().unwrap())
        });
        for (i, id) in ids.iter().enumerate() {
            assert_ne!(claimed[i], cancelled[i], "message {id}");
            let m = s.message(*id).unwrap().unwrap();
            assert_eq!((m.claimed_at != 0, m.cancelled_at != 0), (claimed[i], cancelled[i]));
        }
        println!(
            "cancel won {} of {}",
            cancelled.iter().filter(|c| **c).count(),
            ids.len()
        );
    }

    #[test]
    fn a_store_from_before_cancelled_at_keeps_its_messages() {
        let s = Store::open_memory().unwrap();
        for c in ["cancelled_at", "replaced_by"] {
            s.conn
                .execute_batch(&format!("ALTER TABLE session_inbox DROP COLUMN {c}"))
                .unwrap();
        }
        s.conn
            .execute(
                "INSERT INTO session_inbox (session_id, sender_id, sender_name, body, fingerprint, sent_at) VALUES ('r', 's', 's', 'made up', 'f', 1)",
                [],
            )
            .unwrap();
        let id = s.conn.last_insert_rowid();
        s.migrate().unwrap();
        let m = s.message(id).unwrap().unwrap();
        assert_eq!((m.status(), m.body.as_str(), m.replaced_by), ("queued", "made up", 0));
        assert!(s.cancel_message(id, "s", now_ns()).unwrap());
    }

    #[test]
    fn over_rate_messages_wait_their_turn() {
        let s = Store::open_memory().unwrap();
        let t = now_ns();
        for i in 0..7 {
            s.enqueue(&msg("r", "s", &format!("m{i}"), t), DEFAULT_INBOX_LIMITS)
                .unwrap();
        }
        s.enqueue(&msg("r", "x", "from x", t), DEFAULT_INBOX_LIMITS).unwrap();
        let mut typed = Vec::new();
        while let Some(head) = s.head_message("r", t, DEFAULT_INBOX_LIMITS).unwrap() {
            assert!(s.claim_message(head.id, t).unwrap());
            s.mark_delivered(head.id, t).unwrap();
            typed.push(head.body);
        }
        assert_eq!(typed, ["m0", "m1", "m2", "m3", "m4", "from x"]);
        let waiting = s.message(6).unwrap().unwrap();
        assert_eq!(waiting.body, "m5");
        assert!(s.paced(&waiting, t, DEFAULT_INBOX_LIMITS).unwrap());
        assert_eq!(s.queue_position(&waiting).unwrap(), 1);
        assert_eq!(s.queue_position(&s.message(7).unwrap().unwrap()).unwrap(), 2);
        let later = t + ns(Duration::from_secs(61));
        assert!(!s.paced(&waiting, later, DEFAULT_INBOX_LIMITS).unwrap());
        assert_eq!(
            s.head_message("r", later, DEFAULT_INBOX_LIMITS).unwrap().unwrap().body,
            "m5"
        );
    }

    #[test]
    fn queue_cap_counts_undelivered() {
        let s = Store::open_memory().unwrap();
        let t = now_ns();
        for i in 0..20 {
            s.enqueue(&msg("r", &format!("s{i}"), "x", t), DEFAULT_INBOX_LIMITS)
                .unwrap();
        }
        let e = s.enqueue(&msg("r", "z", "x", t), DEFAULT_INBOX_LIMITS).unwrap_err();
        assert_eq!(e.message, ERR_INBOX_FULL);
        let head = s.head_message("r", t, DEFAULT_INBOX_LIMITS).unwrap().unwrap();
        assert!(s.claim_message(head.id, t).unwrap());
        assert!(!s.claim_message(head.id, t).unwrap());
        s.mark_delivered(head.id, t).unwrap();
        assert!(s.enqueue(&msg("r", "z", "x", t), DEFAULT_INBOX_LIMITS).is_ok());
        assert_eq!(s.message(head.id).unwrap().unwrap().status(), "delivered");
    }

    #[test]
    fn conversation_follow_retires_old_id() {
        let s = Store::open_memory().unwrap();
        s.insert_session(&sess("a", "one")).unwrap();
        assert!(s.follow_conversation("a", "c1").unwrap());
        assert!(!s.follow_conversation("a", "c1").unwrap());
        assert!(s.follow_conversation("a", "c2").unwrap());
        let a = s.session("a").unwrap().unwrap();
        assert_eq!(a.agent_session_id, "c2");
        assert_eq!(a.retired_agent_session_id, "c1");
        assert_eq!(s.session_by_conversation("c1").unwrap().as_deref(), Some("a"));
    }

    #[test]
    fn groups_nest_and_delete_moves_sessions_to_root() {
        let s = Store::open_memory().unwrap();
        s.ensure_group("a/b/c").unwrap();
        assert_eq!(s.groups().unwrap().len(), 3);
        let mut x = sess("x", "x");
        x.group = "a/b/c".into();
        s.insert_session(&x).unwrap();
        s.ensure_group("a_b").unwrap();
        let (removed, moved) = s.delete_group("a/b").unwrap();
        assert_eq!(removed, vec!["a/b".to_string(), "a/b/c".to_string()]);
        assert_eq!(moved, vec!["x".to_string()]);
        assert_eq!(s.groups().unwrap().len(), 2);
        assert_eq!(s.session("x").unwrap().unwrap().group, "");
        let mut y = sess("y", "y");
        y.group = "a".into();
        s.insert_session(&y).unwrap();
        s.rename_group("a", "z").unwrap();
        assert_eq!(s.session("y").unwrap().unwrap().group, "z");
        assert!(s.group("a_b").unwrap().is_some());
    }

    #[test]
    fn claim_task_once() {
        let s = Store::open_memory().unwrap();
        s.put_task(&Task {
            id: "t".into(),
            title: "x".into(),
            state: "pending".into(),
            ..Default::default()
        })
        .unwrap();
        assert!(s.claim_task("t", "a", 1).unwrap());
        assert!(!s.claim_task("t", "b", 2).unwrap());
    }
}
