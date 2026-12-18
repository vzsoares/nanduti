//! Worktrees at `<repo>-worktrees/<name>` on branch `am/<name>`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Result, bail};

pub fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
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

/// The base a new worktree starts from: `upstream`, then `origin`, then any
/// remote's default branch; else local main/master; else HEAD.
pub fn default_base(root: &Path) -> String {
    let remotes = git(root, &["remote"]).unwrap_or_default();
    let mut ranked: Vec<&str> = remotes.lines().collect();
    ranked.sort_by_key(|r| match *r {
        "upstream" => 0,
        "origin" => 1,
        _ => 2,
    });
    for r in ranked {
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

/// Fetch the base's branch from its remote; failures are ignored.
pub fn fetch_base(root: &Path, base: &str) {
    let Some((remote, branch)) = base.split_once('/') else {
        return;
    };
    let _ = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["fetch", "--quiet", remote, branch])
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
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
    let mut merged = true;
    for tip in ["HEAD", branch] {
        if tip.is_empty() {
            continue;
        }
        let ahead = git(path, &["rev-list", "--count", &format!("{base}..{tip}")]).unwrap_or_else(|_| "1".into());
        if ahead == "0" || squash_merged(path, &base, tip) {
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
    if merged && !branch.is_empty() && branch != base {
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
