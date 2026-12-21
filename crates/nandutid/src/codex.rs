use nanduti_core::{
    rpc::{RpcError, RpcResult},
    store::Session,
};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::{fs, path::Path};
#[cfg(test)]
use {crate::ops::uuid_v4, serde_json::json};

// Codex creates its own thread ID, ignoring our initial placeholder.
pub(crate) fn thread(pid: i32, row: &Session) -> RpcResult<String> {
    let pid = codex_pid(pid).ok_or_else(|| RpcError::new("cannot identify the Codex process in this pane"))?;
    let files = std::process::Command::new(if cfg!(target_os = "macos") {
        "/usr/sbin/lsof"
    } else {
        "lsof"
    })
    .args(["-nP", "-Fn", "-p", &pid.to_string()])
    .output()
    .map_err(|_| RpcError::new("cannot inspect Codex open files"))?;
    let files = file_list(files)?;
    if files.lines().any(|l| l.contains("/rollout-") && l.ends_with(".jsonl")) {
        return rollout_id(&files).ok_or_else(|| RpcError::new("ambiguous or invalid open Codex rollout"));
    }
    let mut paths = files
        .lines()
        .filter_map(|l| l.strip_prefix('n'))
        .filter(|p| p.ends_with("/state_5.sqlite"));
    let path = paths
        .next()
        .ok_or_else(|| RpcError::new("no active Codex rollout or thread database on the pane process"))?;
    if paths.any(|other| other != path) {
        return Err(RpcError::new("multiple active Codex databases"));
    }
    let argv = process_args(pid).ok_or_else(|| RpcError::new("cannot read active Codex launch arguments"))?;
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|_| RpcError::new("cannot read active Codex thread database"))?;
    lookup(&db, row, &argv)
}

/// The thread to resume and the expected id it replaces, when they differ.
/// Refused when the pane's process changed while it was read, or another
/// session already holds that thread.
pub(crate) fn adopt(
    row_id: &str,
    expected: &str,
    thread: String,
    read_pid: i32,
    pid_now: Option<i32>,
    owner: Option<String>,
) -> RpcResult<(String, Option<String>)> {
    if pid_now != Some(read_pid) || owner.is_some_and(|id| id != row_id) {
        return Err(RpcError::new("Codex session changed or belongs to another pane"));
    }
    let previous = (thread != expected).then(|| expected.to_string());
    Ok((thread, previous))
}

#[test]
fn adopt_refuses_a_changed_pane_or_another_sessions_thread() {
    let ok = adopt("a", "old", "new".into(), 7, Some(7), None).unwrap();
    assert_eq!(ok, ("new".to_string(), Some("old".to_string())));
    let same = adopt("a", "t", "t".into(), 7, Some(7), Some("a".into())).unwrap();
    assert_eq!(same, ("t".to_string(), None));
    assert!(adopt("a", "old", "new".into(), 7, Some(8), None).is_err());
    assert!(adopt("a", "old", "new".into(), 7, None, None).is_err());
    assert!(adopt("a", "old", "new".into(), 7, Some(7), Some("b".into())).is_err());
}

fn file_list(output: std::process::Output) -> RpcResult<String> {
    if !output.status.success() {
        return Err(RpcError::new("cannot verify Codex open files"));
    }
    String::from_utf8(output.stdout).map_err(|_| RpcError::new("invalid Codex file list"))
}

#[test]
fn failed_inspection_rejects_partial_file_list() {
    use std::os::unix::process::ExitStatusExt;
    let output = std::process::Output {
        status: std::process::ExitStatus::from_raw(1 << 8),
        stdout: b"n/tmp/state_5.sqlite\n".to_vec(),
        stderr: Vec::new(),
    };
    assert!(file_list(output).is_err());
}

fn codex_pid(pid: i32) -> Option<i32> {
    use std::process::Command;
    let ps = Command::new("/bin/ps")
        .args(["-axo", "pid=,ppid=,comm="])
        .output()
        .ok()?;
    let processes = String::from_utf8(ps.stdout).ok()?;
    let rows: Vec<_> = processes
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            Some((
                fields.next()?.parse::<i32>().ok()?,
                fields.next()?.parse::<i32>().ok()?,
                fields.last()?,
            ))
        })
        .collect();
    let mut current = pid;
    for _ in 0..8 {
        let (_, _, cmd) = rows.iter().find(|r| r.0 == current)?;
        let name = Path::new(cmd).file_name()?.to_str()?;
        if name == "codex" || name.starts_with("codex-") {
            return Some(current);
        }
        let mut children = rows.iter().filter(move |r| r.1 == current);
        current = children.next()?.0;
        if children.next().is_some() {
            return None;
        }
    }
    None
}

fn rollout_id(files: &str) -> Option<String> {
    use std::io::{BufRead, BufReader, Read};
    let paths = files
        .lines()
        .filter_map(|line| line.strip_prefix('n'))
        .map(Path::new)
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("rollout-") && n.ends_with(".jsonl"))
        });
    let mut found = None;
    for path in paths {
        if !path.is_file() {
            return None;
        }
        let first = BufReader::new(fs::File::open(path).ok()?.take(4 * 1024 * 1024))
            .lines()
            .next()?
            .ok()?;
        let meta: Value = serde_json::from_str(&first).ok()?;
        if meta["type"] == "session_meta" && meta["payload"]["source"].get("subagent").is_some() {
            continue;
        }
        let id = meta["payload"]["id"].as_str()?;
        (meta["type"] == "session_meta"
            && id.len() == 36
            && id.bytes().enumerate().all(|(i, b)| {
                if matches!(i, 8 | 13 | 18 | 23) {
                    b == b'-'
                } else {
                    b.is_ascii_hexdigit()
                }
            })
            && path.file_stem()?.to_str()?.ends_with(&format!("-{id}")))
        .then_some(())?;
        if found.as_deref().is_some_and(|prior| prior != id) {
            return None;
        }
        found = Some(id.to_owned());
    }
    found
}

#[test]
fn rollout_must_be_unique_and_match_its_metadata() {
    let tmp = tempfile::tempdir().unwrap();
    let id = uuid_v4();
    let path = tmp.path().join(format!("rollout-test-{id}.jsonl"));
    let files = format!("n{}", path.display());
    fs::write(&path, json!({"type":"session_meta","payload":{"id":id}}).to_string()).unwrap();
    let child = tmp.path().join(format!("rollout-child-{id}.jsonl"));
    fs::write(
        &child,
        json!({"type":"session_meta","payload":{"source":{"subagent":{}}}}).to_string(),
    )
    .unwrap();
    assert_eq!(
        rollout_id(&format!("{files}\nn{}", child.display())).as_deref(),
        Some(id.as_str())
    );
    let other_id = uuid_v4();
    let other = tmp.path().join(format!("rollout-test-{other_id}.jsonl"));
    let both = format!("{files}\nn{}", other.display());
    assert_eq!(rollout_id(&both), None);
    fs::write(
        &other,
        json!({"type":"session_meta","payload":{"id":other_id}}).to_string(),
    )
    .unwrap();
    assert_eq!(rollout_id(&both), None);
    fs::write(
        &path,
        json!({"type":"session_meta","payload":{"id":uuid_v4()}}).to_string(),
    )
    .unwrap();
    assert_eq!(rollout_id(&files), None);
}

#[cfg(target_os = "macos")]
fn process_args(pid: i32) -> Option<Vec<String>> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut bytes = vec![0u8; 1024 * 1024];
    let mut size = bytes.len();
    // SAFETY: mib has three entries and size bounds the writable byte buffer.
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            bytes.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return None;
    }
    parse_args(bytes.get(..size)?)
}

#[cfg(any(target_os = "macos", test))]
fn parse_args(bytes: &[u8]) -> Option<Vec<String>> {
    // argc, executable path, NUL padding, argv, then environment.
    let count = usize::try_from(i32::from_ne_bytes(bytes.get(..4)?.try_into().ok()?)).ok()?;
    let mut fields = bytes[4..].split(|b| *b == 0);
    fields.next()?;
    let args = fields
        .skip_while(|v| v.is_empty())
        .take(count)
        .map(|b| String::from_utf8(b.to_vec()).ok())
        .collect::<Option<Vec<_>>>()?;
    (args.len() == count).then_some(args)
}

#[cfg(not(target_os = "macos"))]
fn process_args(pid: i32) -> Option<Vec<String>> {
    let raw = fs::read_to_string(format!("/proc/{pid}/cmdline")).ok()?;
    Some(raw.split_terminator('\0').map(str::to_owned).collect())
}

fn lookup(db: &Connection, row: &Session, args: &[String]) -> RpcResult<String> {
    let arg = args
        .get(1)
        .ok_or_else(|| RpcError::new("Codex has no launch prompt or resume ID"))?;
    let resume = arg == "resume";
    let value = if resume {
        args.get(2).ok_or_else(|| RpcError::new("missing Codex resume ID"))?
    } else {
        arg
    };
    if value.trim().is_empty() || value.starts_with('-') {
        return Err(RpcError::new("cannot identify Codex launch prompt or resume ID"));
    }
    let query_error = |_: rusqlite::Error| RpcError::new("cannot query active Codex threads");
    let mut query = db
        .prepare(
            "SELECT id, rollout_path FROM threads
        WHERE archived=0 AND source IN ('vscode','cli') AND thread_source='user' AND originator='codex-tui'
        AND agent_path IS NULL AND cwd=?1
        AND ((?2 AND id=?3) OR (NOT ?2 AND first_user_message=?3 AND created_at BETWEEN ?4 AND ?4+15))
        LIMIT 2",
        )
        .map_err(query_error)?;
    let mut rows = query
        .query(rusqlite::params![
            row.cwd,
            resume,
            value.trim_end(),
            row.agent_launched_at / 1_000_000_000
        ])
        .map_err(query_error)?;
    let found = rows
        .next()
        .map_err(query_error)?
        .ok_or_else(|| RpcError::new("no matching active Codex thread for the pane launch"))?;
    let id: String = found.get(0).map_err(query_error)?;
    let path: String = found.get(1).map_err(query_error)?;
    if rows.next().map_err(query_error)?.is_some() {
        return Err(RpcError::new("multiple Codex threads match the pane launch"));
    }
    if rollout_id(&format!("n{path}")).as_ref() != Some(&id) {
        return Err(RpcError::new("Codex thread metadata does not match its rollout"));
    }
    Ok(id)
}

#[test]
fn argument_parser_excludes_environment() {
    let mut data = 2_i32.to_ne_bytes().to_vec();
    data.extend_from_slice(b"/bin/codex\0\0codex\0prompt\nwith spaces\0ENV=test\0");
    assert_eq!(parse_args(&data).unwrap(), ["codex", "prompt\nwith spaces"]);
}

#[test]
fn lookup_requires_unique_launch_or_explicit_resume() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch("CREATE TABLE threads(originator,id,rollout_path,archived,source,thread_source,agent_path,cwd,first_user_message,created_at)").unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let id = uuid_v4();
    let path = tmp.path().join(format!("rollout-test-{id}.jsonl"));
    fs::write(&path, json!({"type":"session_meta","payload":{"id":id}}).to_string()).unwrap();
    db.execute(
        "INSERT INTO threads VALUES ('codex-tui',?1,?2,0,'vscode','user',NULL,'/work','exact',101)",
        rusqlite::params![id, path.to_str().unwrap()],
    )
    .unwrap();
    let row = Session {
        cwd: "/work".into(),
        agent_launched_at: 100_000_000_000,
        ..Default::default()
    };
    let args = ["codex".into(), "exact".into()];
    assert_eq!(lookup(&db, &row, &args).unwrap(), id);
    assert!(lookup(&db, &row, &["codex".into(), "ex".into()]).is_err());
    db.execute("INSERT INTO threads SELECT originator,'other',rollout_path,0,source,thread_source,NULL,cwd,first_user_message,102 FROM threads",[]).unwrap();
    assert!(lookup(&db, &row, &args).is_err());
    assert_eq!(
        lookup(&db, &row, &["codex".into(), "resume".into(), id.clone()]).unwrap(),
        id
    );
}
