//! Worktrees at `<repo>-worktrees/<name>` on branch `am/<name>`.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

pub fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = crate::command("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()?;
    if !out.status.success() {
        bail!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub fn repo_root(dir: &Path) -> Result<PathBuf> {
    Ok(PathBuf::from(git(dir, &["rev-parse", "--show-toplevel"])?))
}

pub fn branch(dir: &Path) -> String {
    git(dir, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap_or_default()
}

/// `[^a-zA-Z0-9._-]+` becomes `-`, then `-` and `.` are trimmed.
pub fn sanitize_name(name: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
            out.push(c);
            dash = false;
        } else if !dash {
            out.push('-');
            dash = true;
        }
    }
    out.trim_matches(|c| c == '-' || c == '.').to_string()
}

pub fn worktree_path(root: &Path, name: &str) -> PathBuf {
    let base = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    root.parent()
        .unwrap_or(root)
        .join(format!("{base}-worktrees"))
        .join(sanitize_name(name))
}

fn ranked_remotes(root: &Path) -> Vec<String> {
    let remotes = git(root, &["remote"]).unwrap_or_default();
    let mut ranked: Vec<String> = remotes.lines().map(str::to_string).collect();
    ranked.sort_by_key(|r| match r.as_str() {
        "upstream" => 0,
        "origin" => 1,
        _ => 2,
    });
    ranked
}

/// The base a new worktree starts from: `upstream`, then `origin`, then any
/// remote's default branch; else local main/master; else HEAD.
pub fn default_base(root: &Path) -> String {
    for r in ranked_remotes(root) {
        if let Ok(head) = git(root, &["symbolic-ref", "--short", &format!("refs/remotes/{r}/HEAD")]) {
            return head;
        }
    }
    for b in ["main", "master"] {
        if git(root, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{b}")]).is_ok() {
            return b.to_string();
        }
    }
    "HEAD".to_string()
}

fn ref_exists(root: &Path, reference: &str) -> bool {
    git(root, &["show-ref", "--verify", "--quiet", reference]).is_ok()
}

fn is_ancestor(root: &Path, ancestor: &str, tip: &str) -> bool {
    git(root, &["merge-base", "--is-ancestor", ancestor, tip]).is_ok()
}

fn add_warning(warning: &mut Option<String>, more: String) {
    *warning = Some(match warning.take() {
        Some(w) => format!("{w}; {more}"),
        None => more,
    });
}

/// Resolve the freshest usable branch tip, keeping unpushed local base commits.
/// A resolved base is a full ref or a sha, never an ambiguous short name.
pub fn spawn_base(root: &Path, configured: &str, fetch: bool) -> (String, Option<String>) {
    let remotes = ranked_remotes(root);
    let mut warning = None;
    let base = if configured.is_empty() {
        if fetch && let Some(remote) = remotes.first() {
            let set_head = || git(root, &["remote", "set-head", remote, "--auto"]);
            // set-head fails until the new default branch has been fetched.
            if set_head().is_err() && (git(root, &["fetch", "--quiet", remote]).is_err() || set_head().is_err()) {
                warning = Some(format!(
                    "could not update {remote}/HEAD; the worktree base may be an old default branch"
                ));
            }
        }
        default_base(root)
    } else {
        configured.to_string()
    };
    let (remote, branch) = match base.split_once('/') {
        Some((remote, branch)) if remotes.iter().any(|r| r == remote) => (remote, branch),
        _ => {
            let local = format!("refs/heads/{base}");
            if !ref_exists(root, &local)
                && let Ok(sha) = git(
                    root,
                    &["rev-parse", "--verify", "--quiet", &format!("{base}^{{commit}}")],
                )
            {
                return (if base.starts_with("refs/") { base } else { sha }, warning);
            }
            let Some(remote) = remotes
                .iter()
                .find(|r| ref_exists(root, &format!("refs/remotes/{r}/{base}")))
                .or_else(|| remotes.first())
            else {
                return (if ref_exists(root, &local) { local } else { base }, warning);
            };
            (remote.as_str(), base.as_str())
        }
    };
    let tracking = format!("{remote}/{branch}");
    let tracking_ref = format!("refs/remotes/{tracking}");
    let local_ref = format!("refs/heads/{branch}");
    if fetch && git(root, &["fetch", "--quiet", remote, branch]).is_err() && ref_exists(root, &tracking_ref) {
        add_warning(
            &mut warning,
            format!("could not fetch {tracking}; the worktree base may be stale"),
        );
    }
    if ref_exists(root, &tracking_ref) {
        if ref_exists(root, &local_ref) {
            if is_ancestor(root, &tracking_ref, &local_ref) {
                return (local_ref, warning);
            }
            if !is_ancestor(root, &local_ref, &tracking_ref) {
                add_warning(
                    &mut warning,
                    format!("local {branch} and {tracking} have diverged; using {tracking}"),
                );
            }
        }
        return (tracking_ref, warning);
    }
    if ref_exists(root, &local_ref) {
        return (local_ref, warning);
    }
    (base, warning)
}

fn cut_base_key(branch: &str) -> String {
    format!("branch.{branch}.amBase")
}

pub fn add_worktree(root: &Path, name: &str, base: &str) -> Result<(PathBuf, String)> {
    let path = worktree_path(root, name);
    if path.exists() {
        bail!("worktree path {} already exists", path.display());
    }
    let base = if base.is_empty() {
        default_base(root)
    } else {
        base.to_string()
    };
    git(
        root,
        &["rev-parse", "--verify", "--quiet", &format!("{base}^{{commit}}")],
    )
    .map_err(|_| anyhow::anyhow!("base {base} does not resolve"))?;
    let branch = format!("am/{}", sanitize_name(name));
    git(
        root,
        &["worktree", "add", "-b", &branch, &path.to_string_lossy(), &base],
    )?;
    // A detached HEAD or sha has no ref name, so its commit is recorded.
    let cut = git(root, &["rev-parse", "--symbolic-full-name", &base])
        .ok()
        .filter(|r| r.starts_with("refs/"))
        .map_or_else(|| git(&path, &["rev-parse", "HEAD"]), Ok)?;
    git(root, &["config", &cut_base_key(&branch), &cut])?;
    Ok((path, branch))
}

/// `tip` changed something and merging it into `base` changes nothing: it
/// landed as a squash.
fn squash_merged(dir: &Path, base: &str, tip: &str) -> bool {
    let Ok(fork) = git(dir, &["merge-base", base, tip]) else {
        return false;
    };
    let tree = |r: &str| git(dir, &["rev-parse", &format!("{r}^{{tree}}")]).unwrap_or_default();
    if tree(&fork) == tree(tip) {
        return false;
    }
    let Ok(merged) = git(dir, &["merge-tree", "--write-tree", base, tip]) else {
        return false;
    };
    let base_tree = tree(base);
    merged.lines().next().is_some_and(|t| !t.is_empty() && t == base_tree)
}

/// Remove a worktree only when it holds no work: clean status and every tip
/// merged into base or pushed. Returns why it was kept, if it was.
pub fn remove_worktree_if_clean(root: &Path, path: &Path, branch: &str) -> Option<String> {
    remove_worktree_if_clean_with(root, path, branch, |_| None)
}

fn is_clean(path: &Path) -> bool {
    matches!(git(path, &["status", "--porcelain"]), Ok(s) if s.is_empty())
}

fn kept_work(path: &Path) -> String {
    format!("worktree kept (has work): {}", path.display())
}

/// Whether `git worktree list` marks `path` locked.
fn is_locked(root: &Path, path: &Path) -> bool {
    let Ok(list) = git(root, &["worktree", "list", "--porcelain"]) else {
        return false;
    };
    let want = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    list.split("\n\n").any(|block| {
        let mut lines = block.lines();
        let here = lines
            .next()
            .and_then(|l| l.strip_prefix("worktree "))
            .map(|p| fs::canonicalize(p).unwrap_or_else(|_| PathBuf::from(p)));
        here.as_deref() == Some(want.as_path()) && block.lines().any(|l| l == "locked" || l.starts_with("locked "))
    })
}

struct Assessed {
    merged: bool,
    base: String,
    local_base: Option<String>,
}

/// Whether the worktree holds no work: clean status and every tip merged
/// into base or pushed. Err is why it must be kept.
fn assess(root: &Path, path: &Path, branch: &str) -> Result<Assessed, String> {
    if !is_clean(path) {
        return Err(kept_work(path));
    }
    let base = default_base(root);
    let remote_base = base
        .split_once('/')
        .filter(|(remote, _)| ranked_remotes(root).iter().any(|r| r == remote));
    let local_base = remote_base
        .map(|(_, name)| name)
        .filter(|name| ref_exists(root, &format!("refs/heads/{name}")))
        .map(str::to_string);
    // Full refs: a tag with the same name would win over the branch.
    let default_ref = match remote_base {
        _ if base == "HEAD" => None,
        Some(_) => Some(format!("refs/remotes/{base}")),
        None => Some(format!("refs/heads/{base}")),
    };
    let local_base_ref = local_base.as_ref().map(|name| format!("refs/heads/{name}"));
    let cut_base = git(root, &["config", "--get", &cut_base_key(branch)]).ok();
    let mut merged = true;
    for tip in ["HEAD", branch] {
        if tip.is_empty() {
            continue;
        }
        if [&default_ref, &local_base_ref, &cut_base]
            .into_iter()
            .flatten()
            .any(|base| is_ancestor(path, tip, base) || squash_merged(path, base, tip))
        {
            continue;
        }
        merged = false;
        let unpushed = git(path, &["rev-list", "--count", tip, "--not", "--remotes"]).unwrap_or_else(|_| "1".into());
        if unpushed != "0" {
            return Err(kept_work(path));
        }
    }
    Ok(Assessed {
        merged,
        base,
        local_base,
    })
}

/// [`remove_worktree_if_clean`] with `before_remove` run once the worktree is
/// known to hold no work; it returns why to keep the worktree. The whole
/// check runs again after it, so work it leaves or commits keeps the worktree.
pub fn remove_worktree_if_clean_with(
    root: &Path,
    path: &Path,
    branch: &str,
    before_remove: impl FnOnce(&Path) -> Option<String>,
) -> Option<String> {
    if !path.exists() {
        return None;
    }
    if let Err(why) = assess(root, path, branch) {
        return Some(why);
    }
    if is_locked(root, path) {
        return Some(format!(
            "worktree kept (locked, run git worktree unlock): {}",
            path.display()
        ));
    }
    if let Some(why) = before_remove(path) {
        return Some(why);
    }
    let checked = match assess(root, path, branch) {
        Ok(a) => a,
        Err(why) => return Some(why),
    };
    if git(root, &["worktree", "remove", &path.to_string_lossy()]).is_err() {
        return Some(kept_work(path));
    }
    let Assessed {
        merged,
        base,
        local_base,
    } = checked;
    if merged && !branch.is_empty() && branch != base && local_base.as_deref() != Some(branch) {
        let _ = git(root, &["branch", "-D", branch]);
    }
    None
}

/// What nanduti does around a new worktree of one repo. Lives in nanduti's
/// database only, never in the repo: a cloned repo must not supply a command.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorktreeConfig {
    /// Git-ignored paths of the main checkout copied into a new worktree.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub copy: Vec<String>,
    /// Runs in the session's pane, in the worktree, before the agent starts.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub setup: String,
    /// Runs in the worktree when its session is deleted and the worktree is clean.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub teardown: String,
}

/// A `copy` entry as a path under the checkout: relative, no `..`.
pub fn check_copy_path(entry: &str) -> Result<PathBuf, String> {
    let path = Path::new(entry);
    if entry.is_empty() || entry.contains('\0') {
        return Err("empty path".into());
    }
    if path.is_absolute() {
        return Err("absolute paths are refused".into());
    }
    let mut clean = PathBuf::new();
    for c in path.components() {
        match c {
            Component::Normal(n) => clean.push(n),
            Component::CurDir => {}
            _ => return Err("`..` is refused".into()),
        }
    }
    if clean.as_os_str().is_empty() || clean.starts_with(".git") {
        return Err("not a path in the working tree".into());
    }
    Ok(clean)
}

impl WorktreeConfig {
    pub fn check(&self) -> Result<(), String> {
        for e in &self.copy {
            check_copy_path(e).map_err(|why| format!("copy {e:?}: {why}"))?;
        }
        for (name, cmd) in [("setup", &self.setup), ("teardown", &self.teardown)] {
            if cmd.contains('\0') {
                return Err(format!("{name} holds a NUL byte"));
            }
        }
        Ok(())
    }
}

fn git_z(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = crate::command("git")
        .arg("-C")
        .arg(root)
        .arg("--literal-pathspecs")
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()?;
    if !out.status.success() {
        bail!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out.stdout)
}

fn create_dir_in(wt: &Path, rel: &Path, source_root: &Path) -> Result<(), String> {
    let mut cur = wt.to_path_buf();
    let mut from = source_root.to_path_buf();
    for c in rel.components() {
        cur.push(c);
        from.push(c);
        match fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_symlink() => return Err("a symlink in the worktree is in the way".into()),
            Ok(m) if m.is_dir() => {}
            Ok(_) => return Err("a file in the worktree is in the way".into()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&cur).map_err(|e| format!("cannot create directory: {}", e.kind()))?;
                let mode = fs::metadata(&from).map_or(0o755, |m| m.permissions().mode()) & 0o777 | 0o700;
                let _ = fs::set_permissions(&cur, fs::Permissions::from_mode(mode));
            }
            Err(e) => return Err(format!("cannot read directory: {}", e.kind())),
        }
    }
    Ok(())
}

enum Copied {
    Done,
    /// A symlink inside the checkout, copied as the plain file it points to.
    Linked,
    Exists,
}

/// Most a spawn copies in total; more belongs in `setup`.
pub const COPY_MAX_FILES: usize = 2000;
pub const COPY_MAX_BYTES: u64 = 50 * 1024 * 1024;

fn copy_file(root: &Path, wt: &Path, rel: &Path) -> Result<Copied, String> {
    let link = fs::symlink_metadata(root.join(rel)).is_ok_and(|m| m.file_type().is_symlink());
    let src = fs::canonicalize(root.join(rel)).map_err(|e| format!("cannot resolve: {}", e.kind()))?;
    if !src.starts_with(root) || src.starts_with(root.join(".git")) {
        return Err("resolves outside the main checkout".into());
    }
    if !fs::metadata(&src).is_ok_and(|m| m.is_file()) {
        return Err(if link {
            "symlink to something that is not a file, skipped"
        } else {
            "is not a regular file"
        }
        .into());
    }
    if let Some(parent) = rel.parent() {
        create_dir_in(wt, parent, root)?;
    }
    let dest = wt.join(rel);
    match fs::symlink_metadata(&dest) {
        Ok(_) => return Ok(Copied::Exists),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("cannot read target: {}", e.kind())),
    }
    let mut from = fs::File::open(&src).map_err(|e| format!("cannot open: {}", e.kind()))?;
    let mode = from
        .metadata()
        .map_err(|e| format!("cannot stat: {}", e.kind()))?
        .permissions()
        .mode()
        & 0o777;
    // create_new fails on any existing entry, a dangling symlink included.
    let mut to = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&dest)
        .map_err(|e| format!("cannot create: {}", e.kind()))?;
    let written = std::io::copy(&mut from, &mut to).map_err(|e| e.kind()).and_then(|_| {
        to.set_permissions(fs::Permissions::from_mode(mode))
            .map_err(|e| e.kind())
    });
    if let Err(kind) = written {
        drop(to);
        let _ = fs::remove_file(&dest);
        return Err(format!("cannot copy: {kind}"));
    }
    Ok(if link { Copied::Linked } else { Copied::Done })
}

/// The ignored, untracked files of `dir` under `rel`.
fn list_ignored(dir: &Path, rel: &Path) -> Result<Vec<PathBuf>, ()> {
    let listed = git_z(
        dir,
        &[
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--",
            &rel.to_string_lossy(),
        ],
    )
    .map_err(|_| ())?;
    Ok(split_paths(&listed))
}

fn split_paths(raw: &[u8]) -> Vec<PathBuf> {
    raw.split(|b| *b == 0)
        .filter(|n| !n.is_empty())
        .map(|n| PathBuf::from(OsStr::from_bytes(n)))
        .collect()
}

/// Which of `files` the worktree's own ignore rules ignore. The worktree is
/// cut from base, whose .gitignore may differ from the main checkout's.
fn ignored_in(wt: &Path, files: &[PathBuf]) -> Result<std::collections::HashSet<PathBuf>, ()> {
    use std::io::Write;
    let mut child = crate::command("git")
        .arg("-C")
        .arg(wt)
        .args(["check-ignore", "-z", "--stdin"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| ())?;
    let mut stdin = child.stdin.take().ok_or(())?;
    let mut input = Vec::new();
    for f in files {
        input.extend_from_slice(f.as_os_str().as_bytes());
        input.push(0);
    }
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let out = child.wait_with_output().map_err(|_| ())?;
    let _ = writer.join();
    // Exit 1 means none of them is ignored.
    if !matches!(out.status.code(), Some(0 | 1)) {
        return Err(());
    }
    Ok(split_paths(&out.stdout).into_iter().collect())
}

/// Copy each configured git-ignored path from the main checkout into a new
/// worktree. Returns one warning per problem, naming relative paths only.
/// An entry that would pass [`COPY_MAX_FILES`] or [`COPY_MAX_BYTES`] (together
/// with the entries before it) is not copied at all.
pub fn copy_ignored(root: &Path, wt: &Path, entries: &[String]) -> Vec<String> {
    let (Ok(root), Ok(wt)) = (fs::canonicalize(root), fs::canonicalize(wt)) else {
        return vec!["copy skipped: cannot resolve the checkout or the worktree".into()];
    };
    let mut warnings = Vec::new();
    let (mut files_used, mut bytes_used) = (0usize, 0u64);
    for entry in entries {
        let rel = match check_copy_path(entry) {
            Ok(r) => r,
            Err(why) => {
                warnings.push(format!("copy {entry}: {why}"));
                continue;
            }
        };
        if fs::symlink_metadata(root.join(&rel)).is_err() {
            warnings.push(format!("copy {entry}: missing in the main checkout"));
            continue;
        }
        let Ok(listed) = list_ignored(&root, &rel) else {
            warnings.push(format!("copy {entry}: git could not list it"));
            continue;
        };
        if listed.is_empty() {
            warnings.push(format!(
                "copy {entry}: nothing copied (tracked, not git-ignored, or empty)"
            ));
            continue;
        }
        let Ok(ignored_here) = ignored_in(&wt, &listed) else {
            warnings.push(format!("copy {entry}: git could not check the worktree's ignore rules"));
            continue;
        };
        let (mut files, mut refused) = (Vec::new(), Vec::new());
        for f in listed {
            if check_copy_path(&f.to_string_lossy()).is_err() {
                refused.push(format!("{}: not a path in the working tree", f.display()));
            } else if !ignored_here.contains(&f) {
                refused.push(format!(
                    "{}: not ignored in the worktree, so it could be committed",
                    f.display()
                ));
            } else {
                files.push(f);
            }
        }
        let mut bytes = 0u64;
        for f in &files {
            bytes += fs::metadata(root.join(f)).map_or(0, |m| m.len());
            if files_used + files.len() > COPY_MAX_FILES || bytes_used + bytes > COPY_MAX_BYTES {
                break;
            }
        }
        if files_used + files.len() > COPY_MAX_FILES || bytes_used + bytes > COPY_MAX_BYTES {
            warnings.push(format!(
                "copy {entry}: {} files, {} MB would pass the limit of {COPY_MAX_FILES} files and {} MB per spawn; nothing copied, do it in setup",
                files.len(),
                bytes / (1024 * 1024),
                COPY_MAX_BYTES / (1024 * 1024)
            ));
            continue;
        }
        let (mut done, mut linked, mut exists) = (0usize, 0usize, 0usize);
        for f in files {
            match copy_file(&root, &wt, &f) {
                Ok(c) => match c {
                    Copied::Done => done += 1,
                    Copied::Linked => linked += 1,
                    Copied::Exists => exists += 1,
                },
                Err(why) => refused.push(format!("{}: {why}", f.display())),
            }
        }
        files_used += done + linked;
        bytes_used += bytes;
        if exists > 0 {
            warnings.push(format!("copy {entry}: {exists} already in the worktree, kept"));
        }
        if linked > 0 {
            warnings.push(format!("copy {entry}: {linked} symlink(s) copied as plain files"));
        }
        for r in refused.iter().take(5) {
            warnings.push(format!("copy {r}"));
        }
        if refused.len() > 5 {
            warnings.push(format!("copy {entry}: {} more not copied", refused.len() - 5));
        }
        if done == 0 && linked == 0 && exists == 0 && refused.is_empty() {
            warnings.push(format!("copy {entry}: nothing copied"));
        }
    }
    warnings
}

/// Copied files the worktree has since changed: ignored files under `entries`
/// whose bytes differ from the main checkout's. Names only, never contents.
pub fn changed_copies(root: &Path, wt: &Path, entries: &[String]) -> Vec<String> {
    let mut changed = Vec::new();
    for entry in entries {
        let Ok(rel) = check_copy_path(entry) else { continue };
        for f in list_ignored(wt, &rel).unwrap_or_default() {
            let (Ok(mine), Ok(theirs)) = (fs::read(wt.join(&f)), fs::read(root.join(&f))) else {
                continue;
            };
            if mine != theirs {
                changed.push(f.display().to_string());
            }
        }
    }
    changed
}

/// Run a worktree's teardown command in it. Output is not kept: it may hold
/// secrets. Returns why it failed.
pub fn run_teardown(
    path: &Path,
    command: &str,
    env: &std::collections::BTreeMap<String, String>,
    limit: Duration,
) -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    let mut child = crate::command("sh")
        .arg("-c")
        .arg(command)
        .current_dir(path)
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|e| format!("could not start: {}", e.kind()))?;
    let pgid = i32::try_from(child.id()).unwrap_or(0);
    let start = Instant::now();
    let result = loop {
        match child.try_wait() {
            Ok(Some(s)) if s.success() => break Ok(()),
            Ok(Some(s)) => {
                break Err(s
                    .code()
                    .map_or_else(|| "killed by a signal".into(), |c| format!("exit {c}")));
            }
            Ok(None) if start.elapsed() < limit => std::thread::sleep(Duration::from_millis(25)),
            Ok(None) => break Err(format!("timed out after {} s", limit.as_secs())),
            Err(e) => break Err(format!("cannot wait: {}", e.kind())),
        }
    };
    // Whatever the teardown left running in its group goes with it.
    if pgid > 1 {
        // SAFETY: killpg only signals the group this function started.
        unsafe { libc::killpg(pgid, libc::SIGKILL) };
    }
    let _ = child.wait();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::process::Command;

    fn repo() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        for args in [
            vec!["init", "-q", "-b", "main"],
            vec![
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
        ] {
            git(&root, &args).unwrap();
        }
        d
    }

    fn remote_repo() -> tempfile::TempDir {
        let d = repo();
        git(d.path(), &["clone", "--bare", "repo", "remote"]).unwrap();
        git(d.path(), &["clone", "remote", "local"]).unwrap();
        d
    }

    fn commit(root: &Path, message: &str) -> String {
        git(
            root,
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                message,
            ],
        )
        .unwrap();
        git(root, &["rev-parse", "HEAD"]).unwrap()
    }

    fn advance_remote(d: &tempfile::TempDir, branch: &str) -> String {
        let source = d.path().join("repo");
        let tip = commit(&source, "remote change");
        git(
            &d.path().join("remote"),
            &["fetch", "../repo", &format!("{branch}:{branch}")],
        )
        .unwrap();
        tip
    }

    #[test]
    fn spawn_base_uses_remote_when_local_is_behind() {
        let d = remote_repo();
        let local = d.path().join("local");
        let remote_tip = advance_remote(&d, "main");
        let (base, warning) = spawn_base(&local, "origin/main", true);
        assert_eq!(base, "refs/remotes/origin/main");
        assert_eq!(warning, None);
        assert_eq!(git(&local, &["rev-parse", &base]).unwrap(), remote_tip);
    }

    #[test]
    fn spawn_base_uses_local_when_ahead_and_removes_untouched_worktree() {
        let d = remote_repo();
        let local = d.path().join("local");
        let local_tip = commit(&local, "local change");
        let (base, warning) = spawn_base(&local, "", true);
        assert_eq!(base, "refs/heads/main");
        assert_eq!(warning, None);
        let (path, branch) = add_worktree(&local, "ahead", &base).unwrap();
        assert_eq!(git(&path, &["rev-parse", "HEAD"]).unwrap(), local_tip);
        assert_eq!(remove_worktree_if_clean(&local, &path, &branch), None);
        assert!(!path.exists());
        assert!(!ref_exists(&local, &format!("refs/heads/{branch}")));
        assert_eq!(git(&local, &["rev-parse", "main"]).unwrap(), local_tip);
    }

    #[test]
    fn spawn_base_fetches_local_name() {
        let d = remote_repo();
        let local = d.path().join("local");
        let source = d.path().join("repo");
        git(&source, &["switch", "-c", "dev"]).unwrap();
        advance_remote(&d, "dev");
        git(&local, &["fetch", "origin"]).unwrap();
        git(&local, &["switch", "-c", "dev", "origin/dev"]).unwrap();
        let remote_tip = advance_remote(&d, "dev");
        let (base, warning) = spawn_base(&local, "dev", true);
        assert_eq!(base, "refs/remotes/origin/dev");
        assert_eq!(warning, None);
        assert_eq!(git(&local, &["rev-parse", &base]).unwrap(), remote_tip);
    }

    #[test]
    fn spawn_base_warns_on_fetch_failure() {
        let d = remote_repo();
        let local = d.path().join("local");
        git(&local, &["remote", "set-url", "origin", "../missing"]).unwrap();
        let (_, warning) = spawn_base(&local, "origin/main", true);
        assert_eq!(
            warning.as_deref(),
            Some("could not fetch origin/main; the worktree base may be stale")
        );
        assert_eq!(
            spawn_base(&local, "origin/main", false),
            ("refs/heads/main".into(), None)
        );
        let warning = spawn_base(&local, "", true).1.unwrap();
        assert!(warning.contains("could not update origin/HEAD"));
    }

    #[test]
    fn spawn_base_prefers_tracking_when_diverged() {
        let d = remote_repo();
        let local = d.path().join("local");
        let remote_tip = advance_remote(&d, "main");
        commit(&local, "local change");
        let (base, warning) = spawn_base(&local, "origin/main", true);
        assert_eq!(base, "refs/remotes/origin/main");
        assert!(warning.unwrap().contains("local main and origin/main have diverged"));
        assert_eq!(git(&local, &["rev-parse", &base]).unwrap(), remote_tip);
    }

    #[test]
    fn spawn_base_refreshes_remote_default() {
        let d = remote_repo();
        let local = d.path().join("local");
        let source = d.path().join("repo");
        git(&source, &["switch", "-c", "dev"]).unwrap();
        let tip = advance_remote(&d, "dev");
        git(&d.path().join("remote"), &["symbolic-ref", "HEAD", "refs/heads/dev"]).unwrap();
        assert_eq!(default_base(&local), "origin/main");
        assert_eq!(spawn_base(&local, "", false), ("refs/heads/main".into(), None));
        let (base, warning) = spawn_base(&local, "", true);
        assert_eq!(base, "refs/remotes/origin/dev");
        assert_eq!(warning, None);
        assert_eq!(default_base(&local), "origin/dev");
        assert_eq!(git(&local, &["rev-parse", &base]).unwrap(), tip);
    }

    #[test]
    fn spawn_base_preserves_tag_and_sha() {
        let d = remote_repo();
        let local = d.path().join("local");
        let tip = git(&local, &["rev-parse", "HEAD"]).unwrap();
        git(&local, &["tag", "stable"]).unwrap();
        advance_remote(&d, "main");
        assert_eq!(spawn_base(&local, "stable", true), (tip.clone(), None));
        assert_eq!(spawn_base(&local, &tip, true), (tip, None));
    }

    #[test]
    fn removes_untouched_worktree_cut_from_ahead_local_group_base() {
        let d = remote_repo();
        let local = d.path().join("local");
        git(&local, &["switch", "-q", "-c", "dev"]).unwrap();
        git(&local, &["push", "-q", "origin", "dev"]).unwrap();
        commit(&local, "unpushed");
        git(&local, &["switch", "-q", "main"]).unwrap();
        let (base, _) = spawn_base(&local, "origin/dev", true);
        let (path, branch) = add_worktree(&local, "grouped", &base).unwrap();
        assert_eq!(remove_worktree_if_clean(&local, &path, &branch), None);
        assert!(!path.exists());
        assert!(!ref_exists(&local, &format!("refs/heads/{branch}")));
    }

    #[test]
    fn removes_branch_cut_from_tracking_without_origin_head() {
        let d = remote_repo();
        let local = d.path().join("local");
        advance_remote(&d, "main");
        git(&local, &["fetch", "-q", "origin"]).unwrap();
        git(&local, &["remote", "set-head", "origin", "--delete"]).unwrap();
        assert_eq!(default_base(&local), "main");
        let (base, _) = spawn_base(&local, "", false);
        let (path, branch) = add_worktree(&local, "nohead", &base).unwrap();
        assert_eq!(remove_worktree_if_clean(&local, &path, &branch), None);
        assert!(!path.exists());
        assert!(!ref_exists(&local, &format!("refs/heads/{branch}")));
    }

    #[test]
    fn keeps_unpushed_work_in_a_repo_without_a_default_branch() {
        let d = repo();
        let root = d.path().join("repo");
        git(&root, &["branch", "-m", "trunk"]).unwrap();
        let (path, branch) = add_worktree(&root, "w3", "").unwrap();
        commit(&path, "work");
        assert!(remove_worktree_if_clean(&root, &path, &branch).is_some());
        assert!(path.exists());
    }

    #[test]
    fn spawn_base_cuts_from_the_branch_when_a_tag_shares_its_name() {
        let with_remote = remote_repo();
        let without_remote = repo();
        for root in [with_remote.path().join("local"), without_remote.path().join("repo")] {
            git(&root, &["tag", "stable"]).unwrap();
            git(&root, &["switch", "-q", "-c", "stable"]).unwrap();
            let tip = commit(&root, "on the branch");
            let (base, _) = spawn_base(&root, "stable", true);
            assert_eq!(base, "refs/heads/stable");
            let (path, branch) = add_worktree(&root, "tagged", &base).unwrap();
            assert_eq!(git(&path, &["rev-parse", "HEAD"]).unwrap(), tip);
            assert_eq!(remove_worktree_if_clean(&root, &path, &branch), None);
            assert!(!ref_exists(&root, &format!("refs/heads/{branch}")));
        }
    }

    #[test]
    fn cleanup_does_not_count_work_merged_because_a_tag_holds_it() {
        let d = repo();
        let source = d.path().join("repo");
        git(&source, &["branch", "-m", "stable"]).unwrap();
        git(d.path(), &["clone", "-q", "repo", "local"]).unwrap();
        let local = d.path().join("local");
        let (base, _) = spawn_base(&local, "", false);
        let (path, branch) = add_worktree(&local, "work", &base).unwrap();
        commit(&path, "work");
        git(&path, &["tag", "stable"]).unwrap();
        assert!(remove_worktree_if_clean(&local, &path, &branch).is_some());
        assert!(path.exists());
    }

    /// A repo with a tracked `kept.txt`, ignored `.env` (0600), `cache/` and `secret/`.
    fn copy_repo() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let d = repo();
        let root = d.path().join("repo");
        std::fs::write(root.join(".gitignore"), ".env\ncache/\nsecret/\nlink\n").unwrap();
        std::fs::write(root.join("kept.txt"), "tracked").unwrap();
        git(&root, &["add", "."]).unwrap();
        commit(&root, "files");
        std::fs::write(root.join(".env"), "TOKEN=hunter2").unwrap();
        std::fs::set_permissions(root.join(".env"), std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::create_dir_all(root.join("cache/deep")).unwrap();
        std::fs::write(root.join("cache/deep/a"), "a").unwrap();
        std::fs::write(root.join("cache/b"), "b").unwrap();
        let (wt, _) = add_worktree(&root, "wt", "").unwrap();
        (d, root, wt)
    }

    fn mode(p: &Path) -> u32 {
        std::fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn copy_keeps_modes_and_names_paths_not_contents() {
        let (_d, root, wt) = copy_repo();
        let w = copy_ignored(&root, &wt, &[".env".into(), "cache".into()]);
        assert_eq!(w, Vec::<String>::new());
        assert_eq!(std::fs::read_to_string(wt.join(".env")).unwrap(), "TOKEN=hunter2");
        assert_eq!(mode(&wt.join(".env")), 0o600);
        assert_eq!(std::fs::read_to_string(wt.join("cache/deep/a")).unwrap(), "a");
        assert_eq!(std::fs::read_to_string(wt.join("cache/b")).unwrap(), "b");
        // Ignored files do not make the worktree dirty.
        assert!(is_clean(&wt));
    }

    #[test]
    fn copy_refuses_absolute_dotdot_and_git_paths() {
        let (_d, root, wt) = copy_repo();
        let outside = root.parent().unwrap().join("outside");
        std::fs::write(&outside, "x").unwrap();
        for bad in [
            outside.to_str().unwrap(),
            "../outside",
            "cache/../../outside",
            "",
            ".git/config",
            ".",
        ] {
            let w = copy_ignored(&root, &wt, &[bad.into()]);
            assert_eq!(w.len(), 1, "{bad}: {w:?}");
            assert!(w[0].starts_with(&format!("copy {bad}:")), "{w:?}");
        }
        assert!(!wt.parent().unwrap().join("outside").exists());
        assert!(!wt.join("config").exists());
    }

    #[test]
    fn copy_skips_tracked_missing_and_unignored_paths() {
        let (_d, root, wt) = copy_repo();
        std::fs::write(root.join("loose.txt"), "untracked, not ignored").unwrap();
        let w = copy_ignored(&root, &wt, &["kept.txt".into(), "gone".into(), "loose.txt".into()]);
        assert_eq!(w.len(), 3, "{w:?}");
        assert!(w[1].contains("missing"));
        assert!(!wt.join("loose.txt").exists());
        // The tracked file is the worktree's own, not a copy.
        assert_eq!(std::fs::read_to_string(wt.join("kept.txt")).unwrap(), "tracked");
    }

    #[test]
    fn copy_never_overwrites_a_file_in_the_worktree() {
        let (_d, root, wt) = copy_repo();
        std::fs::write(wt.join(".env"), "mine").unwrap();
        let w = copy_ignored(&root, &wt, &[".env".into()]);
        assert_eq!(w.len(), 1);
        assert!(w[0].contains("already in the worktree"));
        assert_eq!(std::fs::read_to_string(wt.join(".env")).unwrap(), "mine");
    }

    #[test]
    fn copy_follows_no_symlink_out_of_the_checkout() {
        let (d, root, wt) = copy_repo();
        let outside = d.path().join("outside.txt");
        std::fs::write(&outside, "private").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("cache/escape")).unwrap();
        let w = copy_ignored(&root, &wt, &["link".into(), "cache".into()]);
        assert!(
            w.iter().any(|m| m.starts_with("copy link:") && m.contains("outside")),
            "{w:?}"
        );
        assert!(
            w.iter()
                .any(|m| m.starts_with("copy cache/escape:") && m.contains("outside")),
            "{w:?}"
        );
        assert!(!wt.join("link").exists());
        assert!(!wt.join("cache/escape").exists());
        assert!(wt.join("cache/b").exists());
        assert!(w.iter().all(|m| !m.contains("private")));
    }

    #[test]
    fn copy_follows_a_symlink_that_stays_inside() {
        let (_d, root, wt) = copy_repo();
        std::os::unix::fs::symlink(root.join(".env"), root.join("link")).unwrap();
        let w = copy_ignored(&root, &wt, &["link".into()]);
        assert_eq!(w, vec!["copy link: 1 symlink(s) copied as plain files".to_string()]);
        assert_eq!(std::fs::read_to_string(wt.join("link")).unwrap(), "TOKEN=hunter2");
        assert!(
            !std::fs::symlink_metadata(wt.join("link"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn copy_writes_nothing_through_a_symlink_in_the_worktree() {
        let (d, root, wt) = copy_repo();
        let elsewhere = d.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        // A symlinked directory, and a dangling symlink where a file goes.
        std::os::unix::fs::symlink(&elsewhere, wt.join("cache")).unwrap();
        std::os::unix::fs::symlink(elsewhere.join("planted"), wt.join(".env")).unwrap();
        let w = copy_ignored(&root, &wt, &[".env".into(), "cache".into()]);
        assert!(!w.is_empty());
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0, "{w:?}");
    }

    #[test]
    fn worktree_config_refuses_unknown_fields_and_bad_paths() {
        assert!(serde_json::from_str::<WorktreeConfig>(r#"{"copy":[],"run":"x"}"#).is_err());
        let bad = WorktreeConfig {
            copy: vec!["a/../b".into()],
            ..Default::default()
        };
        assert!(bad.check().is_err());
        let ok = WorktreeConfig {
            copy: vec![".env".into(), "./config/local.toml".into()],
            setup: "bun install".into(),
            teardown: "just wt-db --drop".into(),
        };
        assert!(ok.check().is_ok());
    }

    #[test]
    fn teardown_runs_after_the_clean_check_and_a_dirty_tree_skips_it() {
        let d = repo();
        let root = d.path().join("repo");
        let (path, branch) = add_worktree(&root, "td", "").unwrap();
        let mut ran = false;
        std::fs::write(path.join("dirty"), "x").unwrap();
        let kept = remove_worktree_if_clean_with(&root, &path, &branch, |_| {
            ran = true;
            None
        });
        assert!(kept.is_some() && !ran);
        std::fs::remove_file(path.join("dirty")).unwrap();
        // A teardown that leaves work behind keeps the worktree.
        let kept = remove_worktree_if_clean_with(&root, &path, &branch, |p| {
            std::fs::write(p.join("left"), "x").unwrap();
            None
        });
        assert!(kept.unwrap().contains("has work") && path.exists());
        std::fs::remove_file(path.join("left")).unwrap();
        let kept = remove_worktree_if_clean_with(&root, &path, &branch, |_| Some("teardown failed".into()));
        assert_eq!(kept.as_deref(), Some("teardown failed"));
        assert!(path.exists());
        assert_eq!(remove_worktree_if_clean_with(&root, &path, &branch, |_| None), None);
        assert!(!path.exists());
    }

    #[test]
    fn run_teardown_reports_failure_and_times_out_with_its_children() {
        let d = tempfile::tempdir().unwrap();
        let env = std::collections::BTreeMap::new();
        let limit = Duration::from_secs(5);
        assert_eq!(run_teardown(d.path(), "pwd > out", &env, limit), Ok(()));
        assert!(
            std::fs::read_to_string(d.path().join("out"))
                .unwrap()
                .contains(d.path().file_name().unwrap().to_str().unwrap())
        );
        assert_eq!(run_teardown(d.path(), "exit 3", &env, limit), Err("exit 3".into()));
        let start = Instant::now();
        let err = run_teardown(d.path(), "sleep 30 & wait", &env, Duration::from_millis(300)).unwrap_err();
        assert!(err.starts_with("timed out") && start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn copy_skips_a_file_the_worktree_would_not_ignore() {
        let (_d, root, wt) = copy_repo();
        // Ignored in main by an uncommitted line only: the worktree never has it.
        std::fs::OpenOptions::new()
            .append(true)
            .open(root.join(".gitignore"))
            .unwrap()
            .write_all(b"local.cfg\n")
            .unwrap();
        std::fs::write(root.join("local.cfg"), "secret").unwrap();
        let w = copy_ignored(&root, &wt, &["local.cfg".into(), ".env".into()]);
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(
            w[0].starts_with("copy local.cfg:") && w[0].contains("not ignored in the worktree"),
            "{w:?}"
        );
        assert!(!wt.join("local.cfg").exists());
        assert!(wt.join(".env").exists());
    }

    #[test]
    fn copy_over_the_limit_copies_nothing_from_that_entry() {
        let (_d, root, wt) = copy_repo();
        std::fs::create_dir_all(root.join("secret")).unwrap();
        for i in 0..=COPY_MAX_FILES {
            std::fs::write(root.join(format!("secret/f{i}")), "x").unwrap();
        }
        let w = copy_ignored(&root, &wt, &["secret".into(), ".env".into()]);
        assert_eq!(w.len(), 1, "{}", w.len());
        assert!(
            w[0].starts_with("copy secret:") && w[0].contains("do it in setup"),
            "{w:?}"
        );
        assert!(!wt.join("secret").exists());
        assert!(wt.join(".env").exists(), "other entries still copy");
        std::fs::remove_dir_all(root.join("secret")).unwrap();
        std::fs::create_dir_all(root.join("secret")).unwrap();
        std::fs::write(
            root.join("secret/big"),
            vec![0u8; usize::try_from(COPY_MAX_BYTES).unwrap() + 1],
        )
        .unwrap();
        let w = copy_ignored(&root, &wt, &["secret".into()]);
        assert!(w.len() == 1 && w[0].contains("do it in setup"), "{w:?}");
    }

    #[test]
    fn changed_copies_names_edited_files_only() {
        let (_d, root, wt) = copy_repo();
        let entries = vec![".env".to_string(), "cache".to_string()];
        assert_eq!(copy_ignored(&root, &wt, &entries), Vec::<String>::new());
        assert_eq!(changed_copies(&root, &wt, &entries), Vec::<String>::new());
        std::fs::write(wt.join(".env"), "TOKEN=edited").unwrap();
        std::fs::write(wt.join("cache/extra"), "made by setup").unwrap();
        let names = changed_copies(&root, &wt, &entries);
        assert_eq!(names, vec![".env".to_string()]);
    }

    #[test]
    fn work_a_teardown_commits_keeps_the_worktree() {
        let d = repo();
        let root = d.path().join("repo");
        let (path, branch) = add_worktree(&root, "tc", "").unwrap();
        let kept = remove_worktree_if_clean_with(&root, &path, &branch, |p| {
            commit(p, "made by teardown");
            None
        });
        assert!(kept.unwrap().contains("has work") && path.exists());
    }

    #[test]
    fn a_locked_worktree_is_kept_before_teardown_runs() {
        let d = repo();
        let root = d.path().join("repo");
        let (path, branch) = add_worktree(&root, "lk", "").unwrap();
        git(&root, &["worktree", "lock", &path.to_string_lossy()]).unwrap();
        let mut ran = false;
        let kept = remove_worktree_if_clean_with(&root, &path, &branch, |_| {
            ran = true;
            None
        });
        assert!(kept.unwrap().contains("locked") && !ran && path.exists());
    }

    #[test]
    fn teardown_leaves_no_process_behind() {
        let d = tempfile::tempdir().unwrap();
        let env = std::collections::BTreeMap::new();
        let pid = d.path().join("pid");
        let cmd = format!("sleep 30 & echo $! > {}", pid.display());
        assert_eq!(run_teardown(d.path(), &cmd, &env, Duration::from_secs(5)), Ok(()));
        let pid = std::fs::read_to_string(&pid).unwrap().trim().to_string();
        let alive = |pid: &str| {
            Command::new("kill")
                .args(["-0", pid])
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        };
        let start = Instant::now();
        while alive(&pid) && start.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(!alive(&pid));
    }

    #[test]
    fn sanitize() {
        assert_eq!(sanitize_name("my task: x/y"), "my-task-x-y");
        assert_eq!(sanitize_name("..a.."), "a");
    }

    #[test]
    fn add_and_remove_clean_worktree() {
        let d = repo();
        let root = d.path().join("repo");
        let (path, branch) = add_worktree(&root, "w1", "").unwrap();
        assert_eq!(path, d.path().join("repo-worktrees").join("w1"));
        assert_eq!(branch, "am/w1");
        assert_eq!(remove_worktree_if_clean(&root, &path, &branch), None);
        assert!(!path.exists());
    }

    #[test]
    fn keeps_worktree_with_unpushed_commit() {
        let d = repo();
        let root = d.path().join("repo");
        let (path, branch) = add_worktree(&root, "w2", "main").unwrap();
        git(
            &path,
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "x",
            ],
        )
        .unwrap();
        assert!(remove_worktree_if_clean(&root, &path, &branch).is_some());
        assert!(path.exists());
        std::fs::write(path.join("dirty"), "x").unwrap();
        assert!(remove_worktree_if_clean(&root, &path, &branch).is_some());
    }
}
