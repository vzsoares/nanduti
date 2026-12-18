//! Import from an agent-manager state.db. The source is copied first and
//! only the copy is read, so the original stays untouched.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use nanduti_core::rpc::{RpcError, RpcResult};
use nanduti_core::store::Store;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::ops::params;
use crate::{ADOPTED_HOOKS_KEY, Daemon};

/// Settings that describe the old process, not the user's choices.
const SKIP_SETTINGS: &[&str] = &["poller_heartbeat", "poller_socket", "poller_pid"];

/// Copy every row of every shared table from `source` into `st`; rows whose
/// key already exists are kept as they are. Returns rows added per table.
pub fn import_upstream(st: &Store, source: &Path, scratch: &Path) -> RpcResult<BTreeMap<String, usize>> {
    if !source.is_file() {
        return Err(RpcError::new(format!("{} is not a file", source.display())));
    }
    std::fs::create_dir_all(scratch).map_err(|e| RpcError::new(format!("scratch dir: {e}")))?;
    let copy = scratch.join(format!("upstream-{}.db", std::process::id()));
    copy_db(source, &copy)?;
    let result = import_copy(st, &copy);
    for ext in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{ext}", copy.display()));
    }
    result
}

/// A consistent snapshot through SQLite's backup, so a live WAL is included.
fn copy_db(source: &Path, dest: &Path) -> RpcResult<()> {
    let src = rusqlite::Connection::open_with_flags(
        source,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    src.busy_timeout(std::time::Duration::from_secs(5))?;
    let _ = std::fs::remove_file(dest);
    src.execute("VACUUM INTO ?1", [dest.to_string_lossy()])?;
    Ok(())
}

fn columns(st: &Store, schema: &str, table: &str) -> RpcResult<Vec<String>> {
    // `schema.pragma_table_info` reads main's table; the schema is an argument.
    let mut q = st.conn.prepare("SELECT name FROM pragma_table_info(?1, ?2)")?;
    let cols = q
        .query_map([table, schema], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(cols)
}

fn import_copy(st: &Store, copy: &Path) -> RpcResult<BTreeMap<String, usize>> {
    st.conn.execute("ATTACH DATABASE ?1 AS up", [copy.to_string_lossy()])?;
    let r = (|| {
        let tables: Vec<String> = {
            let mut q = st.conn.prepare(
                "SELECT name FROM main.sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
            )?;
            q.query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        let tx = st.conn.unchecked_transaction()?;
        let mut added = BTreeMap::new();
        for t in tables {
            let theirs = columns(st, "up", &t)?;
            if theirs.is_empty() {
                continue;
            }
            let shared: Vec<String> = columns(st, "main", &t)?
                .into_iter()
                .filter(|c| theirs.contains(c))
                .map(|c| format!("\"{c}\""))
                .collect();
            if shared.is_empty() {
                continue;
            }
            let cols = shared.join(", ");
            let filter = if t == "settings" {
                let skip: Vec<String> = SKIP_SETTINGS.iter().map(|k| format!("'{k}'")).collect();
                format!(" WHERE key NOT IN ({})", skip.join(", "))
            } else {
                String::new()
            };
            let n = tx.execute(
                &format!("INSERT OR IGNORE INTO main.\"{t}\" ({cols}) SELECT {cols} FROM up.\"{t}\"{filter}"),
                [],
            )?;
            added.insert(t, n);
        }
        tx.commit()?;
        Ok(added)
    })();
    st.conn.execute("DETACH DATABASE up", [])?;
    r
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ImportArgs {
    source: String,
    hooks_dir: String,
}

pub fn import_rpc(d: &Arc<Daemon>, p: &Value) -> RpcResult {
    let a: ImportArgs = params(p)?;
    if a.source.is_empty() {
        return Err(RpcError::new(
            "source is empty; pass the agent-manager state.db to import",
        ));
    }
    let scratch = d.paths.home.join("tmp");
    let added = import_upstream(&d.store(), Path::new(&a.source), &scratch)?;
    if !a.hooks_dir.is_empty() {
        d.store().set_setting(ADOPTED_HOOKS_KEY, &a.hooks_dir)?;
        d.watch_adopted()
            .map_err(|e| RpcError::new(format!("watch {}: {e}", a.hooks_dir)))?;
    }
    // Imported rows carry agent-manager's last status; only a later hook
    // write would correct it, and delivery waits on it. Without a pane list
    // every session would read as dead.
    if d.refresh_panes().is_ok() {
        let rows = d.store().sessions(false).unwrap_or_default();
        for s in rows {
            d.reconcile(&s);
        }
    }
    d.emit(json!({ "event": "sessions" }));
    let total: usize = added.values().sum();
    let text = added
        .iter()
        .filter(|(_, n)| **n > 0)
        .map(|(t, n)| format!("{t}: {n}"))
        .collect::<Vec<_>>()
        .join("\n");
    Ok(
        json!({ "json": { "added": added, "total": total }, "text": if text.is_empty() { "nothing new to import".to_string() } else { text } }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports_a_copy_and_leaves_the_source_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src_path = dir.path().join("state.db");
        let src = Store::open(&src_path).expect("open source");
        src.conn
            .execute(
                "INSERT INTO sessions (id, name, tool, cwd, group_name, status, created_at, last_status_at) \
                 VALUES ('abcd', 'old', 'claude', '/tmp', '', 'idle', 1, 1)",
                [],
            )
            .expect("seed session");
        src.conn
            .execute("ALTER TABLE sessions ADD COLUMN only_upstream TEXT", [])
            .expect("extra column");
        src.set_setting("theme", "nord").expect("seed setting");
        src.set_setting("poller_heartbeat", "1").expect("seed heartbeat");
        drop(src);
        let before = std::fs::read(&src_path).expect("read source");

        let dst = Store::open_memory().expect("open dest");
        let added = import_upstream(&dst, &src_path, &dir.path().join("scratch")).expect("import");
        assert_eq!(added.get("sessions"), Some(&1));
        assert_eq!(dst.session("abcd").expect("query").map(|s| s.name), Some("old".into()));
        assert_eq!(dst.setting("theme").expect("query").as_deref(), Some("nord"));
        assert_eq!(dst.setting("poller_heartbeat").expect("query"), None);
        assert_eq!(std::fs::read(&src_path).expect("reread"), before);

        let again = import_upstream(&dst, &src_path, &dir.path().join("scratch")).expect("import twice");
        assert_eq!(again.values().sum::<usize>(), 0);
    }
}
