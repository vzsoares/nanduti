//! Worktrees at `<repo>-worktrees/<name>` on branch `am/<name>`.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Result, bail};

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
    if !path.exists() {
        return None;
    }
    match git(path, &["status", "--porcelain"]) {
        Ok(s) if s.is_empty() => {}
        _ => return Some(format!("worktree kept (has work): {}", path.display())),
    }
    let base = default_base(root);
    let remote_base = base
        .split_once('/')
        .filter(|(remote, _)| ranked_remotes(root).iter().any(|r| r == remote));
    let local_base = remote_base
        .map(|(_, name)| name)
        .filter(|name| ref_exists(root, &format!("refs/heads/{name}")));
    // Full refs: a tag with the same name would win over the branch.
    let default_ref = match remote_base {
        _ if base == "HEAD" => None,
        Some(_) => Some(format!("refs/remotes/{base}")),
        None => Some(format!("refs/heads/{base}")),
    };
    let local_base_ref = local_base.map(|name| format!("refs/heads/{name}"));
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
            return Some(format!("worktree kept (has work): {}", path.display()));
        }
    }
    if git(root, &["worktree", "remove", &path.to_string_lossy()]).is_err() {
        return Some(format!("worktree kept (has work): {}", path.display()));
    }
    if merged && !branch.is_empty() && branch != base && local_base != Some(branch) {
        let _ = git(root, &["branch", "-D", branch]);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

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
