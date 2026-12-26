//! Copies of pasted files, one folder per message under `<root>/draft`.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const MAX_FILE: u64 = 10 << 20;
pub const MAX_COUNT: usize = 12;
pub const MAX_TOTAL: u64 = 25 << 20;
pub const DRAFT_KEEP: Duration = Duration::from_secs(14 * 24 * 3600);
const MAX_NAME: usize = 120;

/// A checked source, ready to copy.
#[derive(Debug)]
pub struct Source {
    src: PathBuf,
    pub name: String,
    bytes: u64,
}

/// A copy in the draft folder.
#[derive(Debug)]
pub struct Stored {
    pub name: String,
    pub path: PathBuf,
    pub bytes: u64,
}

/// What a message already holds.
#[derive(Clone, Copy, Debug, Default)]
pub struct Usage {
    pub count: usize,
    pub bytes: u64,
}

/// An OS error without Rust's `(os error N)` tail.
pub fn os_err(e: &io::Error) -> String {
    let text = e.to_string();
    let text = text.rfind(" (os error ").map_or(text.as_str(), |i| &text[..i]);
    text.to_lowercase()
}

/// Checks every source and every cap and touches nothing.
pub fn resolve(paths: &[String], have: Usage) -> Result<Vec<Source>, String> {
    let (mut count, mut total) = (have.count, have.bytes);
    let mut out = Vec::new();
    for p in paths {
        let f = check(p)?;
        count += 1;
        total += f.bytes;
        if count > MAX_COUNT {
            return Err(format!("{}: over the file count cap ({MAX_COUNT} files)", f.name));
        }
        if total > MAX_TOTAL {
            return Err(format!("{}: over the total size cap ({} MiB)", f.name, MAX_TOTAL >> 20));
        }
        out.push(f);
    }
    Ok(out)
}

fn check(p: &str) -> Result<Source, String> {
    let name = sanitize_name(p);
    let read = fs::canonicalize(p).and_then(|src| Ok((fs::metadata(&src)?, src)));
    let (st, src) = read.map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => format!("{name}: missing"),
        _ => format!("{name}: unreadable: {}", os_err(&e)),
    })?;
    if !st.is_file() {
        return Err(format!("{name}: not a regular file"));
    }
    if st.len() > MAX_FILE {
        return Err(too_big(&name));
    }
    Ok(Source {
        src,
        name,
        bytes: st.len(),
    })
}

fn too_big(name: &str) -> String {
    format!("{name}: over the per-file cap ({} MiB)", MAX_FILE >> 20)
}

/// The last element of a path as one safe name: no separators, control
/// characters or leading dots, at most 120 bytes, extension kept.
fn sanitize_name(path: &str) -> String {
    let base = path.trim_end_matches('/').rsplit('/').next().unwrap_or_default();
    let cleaned: String = base
        .chars()
        .map(|c| match c {
            '\u{fffd}' | '\0'..='\u{1f}' | '\u{7f}' | '\\' | ':' => '_',
            c => c,
        })
        .collect();
    let s = cleaned.trim_start_matches(['.', ' ']).trim_end_matches([' ', '.']);
    if s.is_empty() {
        return "file".into();
    }
    if s.len() <= MAX_NAME {
        return s.into();
    }
    let ext = split_ext(s).1;
    let ext = if ext.len() <= 16 { ext } else { "" };
    let mut cut = MAX_NAME - ext.len();
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}{ext}", &s[..cut])
}

/// A name's stem and its extension, dot included.
fn split_ext(name: &str) -> (&str, &str) {
    name.split_at(name.rfind('.').unwrap_or(name.len()))
}

/// Writes files into `dir` (0700), each 0600, never overwriting: a taken name
/// gets -2, -3 before the extension. On failure it removes what it wrote.
pub fn copy(dir: &Path, files: &[Source]) -> Result<Vec<Stored>, String> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| format!("mkdir {}: {}", dir.display(), os_err(&e)))?;
    let mut out: Vec<Stored> = Vec::new();
    for f in files {
        match copy_one(dir, f) {
            Ok(s) => out.push(s),
            Err(e) => {
                for w in &out {
                    let _ = fs::remove_file(&w.path);
                }
                // Fails, and stays, while it holds the message's other files.
                let _ = fs::remove_dir(dir);
                return Err(e);
            }
        }
    }
    Ok(out)
}

fn copy_one(dir: &Path, f: &Source) -> Result<Stored, String> {
    let (stem, ext) = split_ext(&f.name);
    let src = File::open(&f.src).map_err(|e| format!("{}: unreadable: {}", f.name, os_err(&e)))?;
    let mut n = 1;
    let (name, path, mut dst) = loop {
        let name = match n {
            1 => f.name.clone(),
            _ => format!("{stem}-{n}{ext}"),
        };
        let path = dir.join(&name);
        let made = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path);
        match made {
            Ok(dst) => break (name, path, dst),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => n += 1,
            Err(e) => return Err(format!("open {}: {}", path.display(), os_err(&e))),
        }
    };
    // The source may have grown since it was checked.
    let failed = match io::copy(&mut src.take(MAX_FILE + 1), &mut dst) {
        Ok(bytes) if bytes <= MAX_FILE => return Ok(Stored { name, path, bytes }),
        Ok(_) => too_big(&f.name),
        Err(e) => format!("copy {}: {}", f.name, os_err(&e)),
    };
    let _ = fs::remove_file(&path);
    Err(failed)
}

fn unix_secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Makes `draft/<unix seconds>-<n>/` under `root` and returns it.
pub fn new_draft(root: &Path) -> Result<PathBuf, String> {
    let drafts = root.join("draft");
    let failed = |dir: &Path, e: &io::Error| format!("mkdir {}: {}", dir.display(), os_err(e));
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&drafts)
        .map_err(|e| failed(&drafts, &e))?;
    let at = unix_secs(SystemTime::now());
    let mut n = 1;
    loop {
        let dir = drafts.join(format!("{at}-{n}"));
        match DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => n += 1,
            Err(e) => return Err(failed(&dir, &e)),
        }
    }
}

/// Removes draft folders older than [`DRAFT_KEEP`] by the time in their name;
/// anything else is left alone.
pub fn prune_drafts(root: &Path, now: SystemTime) {
    for entry in fs::read_dir(root.join("draft")).into_iter().flatten().flatten() {
        let made = entry
            .file_name()
            .to_str()
            .and_then(|n| n.split_once('-'))
            .filter(|(_, n)| n.parse::<u32>().is_ok())
            .and_then(|(at, _)| at.parse::<u64>().ok());
        // A symlink is not a dir here, so it is never followed.
        let dir = entry.file_type().is_ok_and(|t| t.is_dir());
        if dir && made.is_some_and(|at| unix_secs(now).saturating_sub(at) > DRAFT_KEEP.as_secs()) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn copies_are_private_checked_and_pruned() {
        let root = std::env::temp_dir().join(format!("nanduti-attach-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let put = |name: &str, len: u64| {
            let p = root.join(name);
            File::create(&p).and_then(|f| f.set_len(len)).unwrap();
            p.display().to_string()
        };
        let small = put(".a:b.png", 3);
        let dir = new_draft(&root).unwrap();
        let files = resolve(&[small.clone(), small.clone()], Usage::default()).unwrap();
        let out = copy(&dir, &files).unwrap();
        let names: Vec<&str> = out.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["a_b.png", "a_b-2.png"]);
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&dir), mode(&out[0].path)), (0o700, 0o600));

        let refused = |paths: &[String], have| resolve(paths, have).unwrap_err();
        let none = Usage::default();
        assert_eq!(
            refused(&[put("big.bin", MAX_FILE + 1)], none),
            "big.bin: over the per-file cap (10 MiB)"
        );
        assert_eq!(refused(&[root.join("no").display().to_string()], none), "no: missing");
        assert_eq!(
            refused(&[dir.display().to_string()], none).split(": ").nth(1),
            Some("not a regular file")
        );
        let full = Usage {
            count: MAX_COUNT,
            bytes: 0,
        };
        assert!(refused(std::slice::from_ref(&small), full).contains("file count cap"));
        let heavy = Usage {
            count: 1,
            bytes: MAX_TOTAL,
        };
        assert!(refused(&[small], heavy).contains("total size cap"));

        fs::create_dir(root.join("draft/notes")).unwrap();
        let left = || fs::read_dir(root.join("draft")).unwrap().count();
        prune_drafts(&root, SystemTime::now() + DRAFT_KEEP / 2);
        assert_eq!(left(), 2);
        prune_drafts(&root, SystemTime::now() + DRAFT_KEEP * 2);
        assert_eq!(left(), 1, "only a draft folder goes");
        let _ = fs::remove_dir_all(&root);
    }
}
