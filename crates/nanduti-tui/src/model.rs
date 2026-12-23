//! TUI state that does not touch the terminal: the snapshot, the visible rows
//! and the small text helpers.

use std::collections::HashSet;

use serde::Deserialize;

#[derive(Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct Session {
    pub id: String,
    pub name: String,
    pub tool: String,
    pub group: String,
    pub directory: String,
    pub status: String,
    pub permission_pending: bool,
    pub running: bool,
    pub sleeping: bool,
    pub archived: bool,
    pub branch: String,
    pub environment: String,
    pub agent_session_id: String,
    pub parent_id: String,
    pub terminal: bool,
    pub acked: bool,
    pub last_prompt: String,
    pub after_turn: String,
    pub last_status_at: i64,
    pub agent_alive: bool,
    pub queued: i64,
    pub model: String,
}

#[derive(Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct Group {
    pub path: String,
    pub directory: String,
    pub archived: bool,
    pub tool: String,
}

#[derive(Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct Snapshot {
    pub sessions: Vec<Session>,
    pub groups: Vec<Group>,
    pub archived_count: i64,
    pub socket: String,
}

impl Snapshot {
    pub fn session(&self, id: &str) -> Option<&Session> {
        self.sessions.iter().find(|s| s.id == id)
    }
}

/// Which sessions the list shows.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Filter {
    #[default]
    All,
    Attention,
    Working,
}

impl Filter {
    pub fn next(self) -> Filter {
        match self {
            Filter::All => Filter::Attention,
            Filter::Attention => Filter::Working,
            Filter::Working => Filter::All,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Filter::All => "all",
            Filter::Attention => "needs you",
            Filter::Working => "working",
        }
    }

    fn keeps(self, s: &Session) -> bool {
        match self {
            Filter::All => true,
            Filter::Attention => needs_attention(s),
            Filter::Working => {
                !s.permission_pending && matches!(s.status.as_str(), "working" | "submitted" | "starting")
            }
        }
    }
}

/// Only sessions blocked on the user count: a permission prompt, a question
/// dialog ("waiting") or a failed turn ("errored", which includes usage limits).
/// A turn that ended normally is not attention: the session usually waits on
/// another agent.
pub fn needs_attention(s: &Session) -> bool {
    !s.terminal && (s.permission_pending || matches!(s.status.as_str(), "waiting" | "errored"))
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Row {
    Group {
        path: String,
        depth: usize,
        count: usize,
        folded: bool,
    },
    Session {
        id: String,
        depth: usize,
    },
}

impl Row {
    /// A stable key that survives a refresh.
    pub fn key(&self) -> String {
        match self {
            Row::Group { path, .. } => format!("g:{path}"),
            Row::Session { id, .. } => format!("s:{id}"),
        }
    }
}

pub struct View<'a> {
    pub folded: &'a HashSet<String>,
    pub filter: Filter,
    pub search: &'a str,
    pub show_empty: bool,
}

fn matches_search(s: &Session, q: &str) -> bool {
    if q.is_empty() {
        return true;
    }
    let q = q.to_lowercase();
    [&s.name, &s.branch, &s.directory, &s.id, &s.group]
        .iter()
        .any(|f| f.to_lowercase().contains(&q))
}

fn parent_of(path: &str) -> &str {
    path.rfind('/').map_or("", |i| &path[..i])
}

/// The visible rows: groups as a tree, each group's sessions under it, a
/// session's terminals under the session, then the root group's sessions.
pub fn rows(snap: &Snapshot, v: &View) -> Vec<Row> {
    let shown: Vec<&Session> = snap
        .sessions
        .iter()
        .filter(|s| !s.archived && v.filter.keeps(s) && matches_search(s, v.search))
        .collect();
    let narrowed = v.filter != Filter::All || !v.search.is_empty();
    let mut paths: Vec<String> = snap
        .groups
        .iter()
        .filter(|g| !g.archived)
        .map(|g| g.path.clone())
        .collect();
    for s in &shown {
        let mut g = s.group.as_str();
        while !g.is_empty() {
            if !paths.iter().any(|p| p == g) {
                paths.push(g.to_string());
            }
            g = parent_of(g);
        }
    }
    let in_subtree = |path: &str| {
        shown
            .iter()
            .filter(|s| s.group == path || s.group.starts_with(&format!("{path}/")))
            .count()
    };
    let mut out = Vec::new();
    push_children(&mut out, "", 0, &paths, &shown, v, narrowed, &in_subtree);
    out
}

#[allow(clippy::too_many_arguments)]
fn push_children(
    out: &mut Vec<Row>,
    parent: &str,
    depth: usize,
    paths: &[String],
    shown: &[&Session],
    v: &View,
    narrowed: bool,
    in_subtree: &dyn Fn(&str) -> usize,
) {
    for path in paths.iter().filter(|p| parent_of(p) == parent) {
        let count = in_subtree(path);
        if count == 0 && (narrowed || !v.show_empty) {
            continue;
        }
        let folded = v.folded.contains(path) && !narrowed;
        out.push(Row::Group {
            path: path.clone(),
            depth,
            count,
            folded,
        });
        if !folded {
            push_children(out, path, depth + 1, paths, shown, v, narrowed, in_subtree);
        }
    }
    let ids: HashSet<&str> = shown.iter().map(|s| s.id.as_str()).collect();
    for s in shown
        .iter()
        .filter(|s| s.group == parent && (s.parent_id.is_empty() || !ids.contains(s.parent_id.as_str())))
    {
        out.push(Row::Session {
            id: s.id.clone(),
            depth,
        });
        for t in shown.iter().filter(|t| t.parent_id == s.id) {
            out.push(Row::Session {
                id: t.id.clone(),
                depth: depth + 1,
            });
        }
    }
}

/// The group a new session or terminal lands in, from the selected row.
pub fn group_of(row: Option<&Row>, snap: &Snapshot) -> String {
    match row {
        Some(Row::Group { path, .. }) => path.clone(),
        Some(Row::Session { id, .. }) => snap.session(id).map(|s| s.group.clone()).unwrap_or_default(),
        None => String::new(),
    }
}

/// Strips terminal escape sequences (CSI, OSC and two-byte escapes).
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('[') => {
                for c in it.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            Some(']') => {
                while let Some(c) = it.next() {
                    if c == '\x07' {
                        break;
                    }
                    if c == '\x1b' && it.peek() == Some(&'\\') {
                        it.next();
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// A review note parsed from one `file:line: comment` line.
#[derive(Debug, PartialEq, Eq)]
pub struct Note {
    pub file: String,
    pub line: i64,
    pub text: String,
}

/// The editable `#!` lines of the first-prompt file: `(args, env)` as typed.
pub fn launch_lines(args: &[String], env: &std::collections::BTreeMap<String, String>) -> (String, String) {
    let quote = |w: &str| shlex::try_quote(w).map(|q| q.into_owned()).unwrap_or_default();
    let args = args.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" ");
    let env = env
        .iter()
        .map(|(k, v)| format!("{k}={}", quote(v)))
        .collect::<Vec<_>>()
        .join(" ");
    (args, env)
}

/// What the first-prompt file holds: the prompt and optional `#!` directive lines.
/// Other `#` lines are dropped.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PromptFile {
    pub prompt: String,
    pub tool: Option<String>,
    pub group: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub yolo: Option<String>,
    pub args: Option<String>,
    pub env: Option<String>,
    pub profile: Option<String>,
}

pub fn parse_prompt_file(text: &str) -> PromptFile {
    let mut out = PromptFile::default();
    let mut prompt = Vec::new();
    for l in text.lines() {
        if let Some(v) = l.strip_prefix("#! tool:") {
            out.tool = Some(v.trim().to_string());
        } else if let Some(v) = l.strip_prefix("#! group:") {
            out.group = Some(v.trim().to_string());
        } else if let Some(v) = l.strip_prefix("#! model:") {
            out.model = Some(v.trim().to_string());
        } else if let Some(v) = l.strip_prefix("#! effort:") {
            out.effort = Some(v.trim().to_string());
        } else if let Some(v) = l.strip_prefix("#! yolo:") {
            out.yolo = Some(v.trim().to_string());
        } else if let Some(v) = l.strip_prefix("#! args:") {
            out.args = Some(v.trim().to_string());
        } else if let Some(v) = l.strip_prefix("#! env:") {
            out.env = Some(v.trim().to_string());
        } else if let Some(v) = l.strip_prefix("#! profile:") {
            out.profile = Some(v.trim().to_string());
        } else if !l.starts_with('#') {
            prompt.push(l);
        }
    }
    out.prompt = prompt.join("\n").trim().to_string();
    out
}

/// Launch options from edited `#!` lines; `None` when the line is missing or
/// unchanged from `default`.
pub fn launch_args(edited: Option<&str>, default: &str) -> Result<Option<Vec<String>>, String> {
    match edited {
        Some(e) if e != default => shlex::split(e)
            .map(Some)
            .ok_or_else(|| format!("args line has unbalanced quotes: {e}")),
        _ => Ok(None),
    }
}

pub fn launch_env(
    edited: Option<&str>,
    default: &str,
) -> Result<Option<std::collections::BTreeMap<String, String>>, String> {
    let Some(words) = launch_args(edited, default)? else {
        return Ok(None);
    };
    words
        .into_iter()
        .map(|w| {
            w.split_once('=')
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .ok_or_else(|| format!("env word {w:?} is not KEY=value"))
        })
        .collect::<Result<_, _>>()
        .map(Some)
}

/// Parses a review comments file. `#` lines and blank lines are skipped; a
/// line without a `file:line:` prefix is a comment on the change as a whole.
pub fn parse_notes(text: &str) -> Vec<Note> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| {
            let parsed = l.split_once(':').and_then(|(file, rest)| {
                let (num, body) = rest.split_once(':')?;
                let line = num.trim().parse::<i64>().ok().filter(|n| *n > 0)?;
                let body = body.trim();
                (!file.trim().is_empty() && !body.is_empty()).then(|| Note {
                    file: file.trim().to_string(),
                    line,
                    text: body.to_string(),
                })
            });
            parsed.unwrap_or_else(|| Note {
                file: String::new(),
                line: 0,
                text: l.to_string(),
            })
        })
        .collect()
}

/// Standard base64, for OSC 52 clipboard writes.
pub fn base64(data: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = u32::from(b[0]) << 16 | u32::from(b[1]) << 8 | u32::from(b[2]);
        for (i, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            if i <= chunk.len() {
                out.push(char::from(A[usize::try_from((n >> shift) & 63).unwrap_or(0)]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// A short age such as `42s`, `5m`, `3h` or `2d`.
pub fn age(since_ns: i64, now_ns: i64) -> String {
    if since_ns <= 0 {
        return String::new();
    }
    let s = (now_ns - since_ns).max(0) / 1_000_000_000;
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        3600..86400 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86400),
    }
}

/// Nanoseconds from `now_ns` until `age(since_ns, now_ns)` reads differently.
pub fn age_changes_in(since_ns: i64, now_ns: i64) -> Option<i64> {
    if since_ns <= 0 {
        return None;
    }
    const S: i64 = 1_000_000_000;
    let d = (now_ns - since_ns).max(0);
    let unit = match d / S {
        0..60 => S,
        60..3600 => 60 * S,
        3600..86400 => 3600 * S,
        _ => 86400 * S,
    };
    Some(unit - d % unit)
}

/// The diff arguments for a review scope, shared by diffview and git.
pub fn scope_range(scope: &str, base: &str) -> String {
    match scope {
        "branch" if !base.is_empty() => format!("{base}...HEAD"),
        "staged" => "--cached".into(),
        "commit" => "HEAD~1..HEAD".into(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(id: &str, group: &str, status: &str) -> Session {
        Session {
            id: id.into(),
            name: format!("n-{id}"),
            group: group.into(),
            status: status.into(),
            ..Default::default()
        }
    }

    fn snap() -> Snapshot {
        let mut t = s("t1", "work", "idle");
        t.parent_id = "a".into();
        t.terminal = true;
        Snapshot {
            sessions: vec![
                s("a", "work", "working"),
                t,
                s("b", "work/api", "waiting"),
                s("c", "", "finished"),
            ],
            groups: vec![
                Group {
                    path: "work".into(),
                    ..Default::default()
                },
                Group {
                    path: "work/api".into(),
                    ..Default::default()
                },
                Group {
                    path: "empty".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        }
    }

    fn keys(rows: &[Row]) -> Vec<String> {
        rows.iter().map(Row::key).collect()
    }

    #[test]
    fn rows_nest_groups_sessions_and_terminals() {
        let folded = HashSet::new();
        let v = View {
            folded: &folded,
            filter: Filter::All,
            search: "",
            show_empty: true,
        };
        let r = rows(&snap(), &v);
        assert_eq!(
            keys(&r),
            ["g:work", "g:work/api", "s:b", "s:a", "s:t1", "g:empty", "s:c"]
        );
        assert_eq!(
            r[4],
            Row::Session {
                id: "t1".into(),
                depth: 2
            }
        );
        let v = View { show_empty: false, ..v };
        assert!(!keys(&rows(&snap(), &v)).contains(&"g:empty".to_string()));
    }

    #[test]
    fn folding_and_narrowing() {
        let folded: HashSet<String> = ["work".to_string()].into();
        let v = View {
            folded: &folded,
            filter: Filter::All,
            search: "",
            show_empty: true,
        };
        assert_eq!(keys(&rows(&snap(), &v)), ["g:work", "g:empty", "s:c"]);
        let v = View {
            filter: Filter::Attention,
            ..v
        };
        assert_eq!(keys(&rows(&snap(), &v)), ["g:work", "g:work/api", "s:b"]);
        let v = View {
            filter: Filter::All,
            search: "N-A",
            ..v
        };
        assert_eq!(keys(&rows(&snap(), &v)), ["g:work", "s:a"]);
    }

    #[test]
    fn only_sessions_blocked_on_the_user_need_attention() {
        let with = |status: &str, acked: bool, perm: bool| Session {
            acked,
            permission_pending: perm,
            ..s("x", "", status)
        };
        for status in ["finished", "idle", "working", "submitted", "starting", "dead"] {
            assert!(!needs_attention(&with(status, false, false)), "{status}");
            assert!(!needs_attention(&with(status, true, false)), "{status}");
        }
        assert!(needs_attention(&with("waiting", false, false)));
        assert!(needs_attention(&with("errored", true, false)));
        assert!(needs_attention(&with("working", false, true)));
        assert!(needs_attention(&with("finished", true, true)));
    }

    #[test]
    fn notes_parse_file_line_comment() {
        let n = parse_notes("# header\n\nsrc/a.rs:12: rename this\nC:x: not a line\ngeneral remark\nb.go:0: zero\n");
        assert_eq!(
            n,
            [
                Note {
                    file: "src/a.rs".into(),
                    line: 12,
                    text: "rename this".into()
                },
                Note {
                    file: String::new(),
                    line: 0,
                    text: "C:x: not a line".into()
                },
                Note {
                    file: String::new(),
                    line: 0,
                    text: "general remark".into()
                },
                Note {
                    file: String::new(),
                    line: 0,
                    text: "b.go:0: zero".into()
                },
            ]
        );
    }

    #[test]
    fn helpers() {
        assert_eq!(strip_ansi("\x1b[1;31mred\x1b[0m \x1b]0;title\x07ok"), "red ok");
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(age(1, 1 + 90 * 1_000_000_000), "1m");
        assert_eq!(scope_range("branch", "main"), "main...HEAD");
        assert_eq!(scope_range("uncommitted", "main"), "");
    }

    #[test]
    fn age_changes_when_the_label_does() {
        const S: i64 = 1_000_000_000;
        assert_eq!(age_changes_in(0, 5 * S), None);
        let at = |d: i64| age_changes_in(1, 1 + d);
        assert_eq!(at(0), Some(S));
        assert_eq!(at(59 * S + S / 2), Some(S / 2));
        assert_eq!(at(90 * S), Some(30 * S));
        for d in [
            0,
            3 * S / 2,
            59 * S,
            60 * S,
            3599 * S,
            3600 * S + 7,
            86399 * S,
            90000 * S,
        ] {
            let next = at(d).unwrap_or(0);
            assert_eq!(age(1, 1 + d), age(1, d + next), "stable before the change at {d}");
            assert_ne!(age(1, 1 + d), age(1, 1 + d + next), "changes at {d}");
        }
    }

    #[test]
    fn prompt_file_keeps_launch_lines_apart() {
        let env = std::collections::BTreeMap::from([("K".to_string(), "a b".to_string())]);
        let (args, envs) = launch_lines(&["--yolo".into(), "two words".into()], &env);
        assert_eq!(args, "--yolo 'two words'");
        assert_eq!(envs, "K='a b'");
        let text = format!(
            "do it\n\n# note\n#! tool: pi\n#! group: work/api\n#! model: sonnet\n#! effort: high\n#! args: {args}\n#! env: {envs}\n"
        );
        let pf = parse_prompt_file(&text);
        assert_eq!(pf.prompt, "do it");
        assert_eq!(pf.tool.as_deref(), Some("pi"));
        assert_eq!(pf.group.as_deref(), Some("work/api"));
        assert_eq!(pf.model.as_deref(), Some("sonnet"));
        assert_eq!(pf.effort.as_deref(), Some("high"));
        assert_eq!(launch_args(pf.args.as_deref(), &args), Ok(None));
        assert_eq!(launch_env(pf.env.as_deref(), &envs), Ok(None));
        assert_eq!(launch_args(Some(""), &args), Ok(Some(vec![])));
        assert_eq!(
            launch_args(Some("--x 'y z'"), &args),
            Ok(Some(vec!["--x".into(), "y z".into()]))
        );
        assert_eq!(launch_args(None, &args), Ok(None));
        assert!(launch_env(Some("NOEQUALS"), &envs).is_err());
        assert!(launch_args(Some("'open"), &args).is_err());
    }
}
