use super::*;
use std::os::unix::fs::{PermissionsExt, symlink};

/// A test's folders, removed as its thread ends.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

thread_local! {
    static SCRATCH: std::cell::RefCell<Vec<Scratch>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("nanduti-in-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    assert!(fs::create_dir_all(&d).is_ok());
    SCRATCH.with_borrow_mut(|s| s.push(Scratch(d.clone())));
    d.canonicalize().unwrap_or(d)
}

fn file(dir: &Path, name: &str, size: usize) -> String {
    let p = dir.join(name);
    assert!(fs::write(&p, vec![0u8; size]).is_ok(), "{name:?}");
    p.display().to_string()
}

/// Every file in every draft folder under `root`.
fn copies(root: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = drafts(root)
        .iter()
        .flat_map(|d| fs::read_dir(d).into_iter().flatten().flatten())
        .map(|e| e.path())
        .collect();
    out.sort();
    out
}

fn drafts(root: &Path) -> Vec<PathBuf> {
    fs::read_dir(root.join("draft"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .collect()
}

fn attach(input: &mut Input, paths: &[String], text: &str) -> Result<String, String> {
    input.attach(paths, text)
}

fn added(input: &mut Input, paths: &[String]) -> String {
    let got = attach(input, paths, "");
    assert!(got.is_ok(), "{got:?}");
    got.unwrap_or_default()
}

#[test]
fn small_paste_goes_in_as_typed() {
    let mut inp = Input::new(tmp("small"));
    assert_eq!(inp.paste("a\nb\nc"), "a\nb\nc");
    assert_eq!(inp.expand("x a\nb\nc"), "x a\nb\nc");
}

#[test]
fn chip_expands_to_the_exact_pasted_bytes() {
    let mut inp = Input::new(tmp("chip"));
    let big = "line one\r\n\ttabbed  \n\n[Pasted text #2 +1 line]\nünïcode ✓\n".repeat(40);
    let lines = big.lines().count();
    let chip = inp.paste(&big);
    assert_eq!(chip, format!("[Pasted text #1 +{lines} lines]"));
    let wide = "w".repeat(CHIP_BYTES + 1);
    let chip2 = inp.paste(&wide);
    assert_eq!(chip2, "[Pasted text #2 +1 line]");

    let typed = format!("see {chip} and {chip2}, {chip} again");
    assert_eq!(inp.expand(&typed), format!("see {big} and {wide}, {big} again"));
    assert_eq!(inp.expand("[Pasted text #1 +3 line"), "[Pasted text #1 +3 line");
}

#[test]
fn every_way_of_writing_a_path_is_read() {
    let src = tmp("paths");
    let plain = file(&src, "a.png", 1);
    let spaced = file(&src, "my shot.png", 1);
    let paren = file(&src, "x (1).png", 1);
    let uni = file(&src, "café ü.txt", 1);
    let home = tmp("paths-home");
    let inside = file(&home, "h.txt", 0);
    let esc = |s: &str| s.replace(' ', "\\ ").replace('(', "\\(").replace(')', "\\)");
    let missing = src.join("nope.png").display().to_string();
    let src_s = src.display().to_string();
    let cases: Vec<(String, Vec<&String>)> = vec![
        (plain.clone(), vec![&plain]),
        (format!("'{spaced}'"), vec![&spaced]),
        (format!("\"{spaced}\""), vec![&spaced]),
        (esc(&spaced), vec![&spaced]),
        (esc(&paren), vec![&paren]),
        (spaced.clone(), vec![&spaced]),
        (format!("file://{}", spaced.replace(' ', "%20")), vec![&spaced]),
        (format!("file://{src_s}/caf%C3%A9%20%C3%BC.txt"), vec![&uni]),
        (format!("file://localhost{plain}"), vec![&plain]),
        ("~/h.txt".into(), vec![&inside]),
        (format!("{plain}\n{spaced}\r\n"), vec![&plain, &spaced]),
        (format!("{plain}\r{spaced}\r"), vec![&plain, &spaced]),
        (
            format!("{plain} {} '{paren}'", esc(&spaced)),
            vec![&plain, &spaced, &paren],
        ),
        (format!("{plain}\n{plain}"), vec![&plain]),
        (src_s.clone(), vec![&src_s]),
    ];
    for (input, want) in &cases {
        let got = pasted_paths(input, &home);
        assert_eq!(
            got.as_ref().map(|g| g.iter().collect::<Vec<_>>()),
            Some(want.clone()),
            "{input:?}"
        );
    }
    let text = [
        format!("{plain}\n{missing}"),
        format!("{plain} {missing}"),
        "a.png".into(),
        "~".into(),
        missing.clone(),
        "see the file please".into(),
        String::new(),
        " \n ".into(),
        format!("'{plain}"),
        format!("file://host{plain}"),
        "https://example.com/a.png".into(),
        format!("{plain}\x1b[31m"),
    ];
    for input in &text {
        assert_eq!(pasted_paths(input, &home), None, "{input:?}");
    }
}

#[test]
fn a_chip_names_the_file_and_sends_the_attached_line() {
    let (src, root) = (tmp("chip-src"), tmp("chip-root"));
    let shot = file(&src, "shot.png", 214 * 1024);
    let doc = file(&src, "notes.txt", 10);
    let mut inp = Input::new(root.clone());
    let chips = added(&mut inp, &[shot, doc]);
    assert_eq!(chips, "[Image #1: shot.png · 214 KB] [File #2: notes.txt · 10 B] ");
    let files = copies(&root);
    assert_eq!(files.len(), 2);
    let dir = files[0].parent().map(Path::to_path_buf).unwrap_or_default();
    let mode = |p: &Path| fs::metadata(p).map(|m| m.permissions().mode() & 0o777).ok();
    assert_eq!((mode(&dir), mode(&files[0])), (Some(0o700), Some(0o600)));
    let typed = format!("look at {chips}thanks");
    let d = dir.display();
    assert_eq!(
        inp.expand(&typed),
        format!("look at\n[Attached: {d}/shot.png (214 KB)]\n[Attached: {d}/notes.txt (10 B)]\nthanks")
    );
}

#[test]
fn a_cap_refusal_names_the_file_and_copies_nothing() {
    let (src, root) = (tmp("cap-src"), tmp("cap-root"));
    let mut inp = Input::new(root.clone());
    let big = file(&src, "big.bin", usize::try_from(attach::MAX_FILE).unwrap_or(0) + 1);
    assert_eq!(
        attach(&mut inp, &[big], ""),
        Err("big.bin: over the per-file cap (10 MiB)".into())
    );
    assert!(drafts(&root).is_empty());

    let all: Vec<String> = (0..attach::MAX_COUNT)
        .map(|i| file(&src, &format!("{i}.txt"), 1))
        .collect();
    let chips = added(&mut inp, &all);
    let extra = file(&src, "extra.txt", 1);
    assert_eq!(
        attach(&mut inp, std::slice::from_ref(&extra), &chips),
        Err("extra.txt: over the file count cap (12 files)".into())
    );
    assert_eq!(copies(&root).len(), attach::MAX_COUNT);
    // A removed chip leaves its place, though its copy waits for an undo.
    let fewer = chips.replace("[File #1: 0.txt · 1 B] ", "");
    assert!(attach(&mut inp, &[extra], &fewer).is_ok());
}

#[test]
fn a_folder_and_a_dangling_link_are_refused() {
    let (src, root) = (tmp("dir-src"), tmp("dir-root"));
    let link = src.join("dangling.png");
    assert!(symlink(src.join("nowhere"), &link).is_ok());
    let mut inp = Input::new(root.clone());
    let dir = attach(&mut inp, &[src.display().to_string()], "");
    assert!(dir.is_err_and(|e| e.contains("not a regular file")));
    let dangling = attach(&mut inp, &[link.display().to_string()], "");
    assert_eq!(dangling, Err("dangling.png: missing".into()));
    assert!(drafts(&root).is_empty());
}

#[test]
fn a_hostile_name_stays_one_safe_line() {
    let (src, root) = (tmp("bad-src"), tmp("bad-root"));
    let names = [
        "a[b].png",
        "x\x1b[31mred\x1b[0m.txt",
        "t\x1b]0;pwned\x07.txt",
        "c\u{202e}txt.exe",
        "tab\there.txt",
        "c1\u{9b}K.txt",
        "line\nbreak.txt",
    ];
    let mut inp = Input::new(root);
    let paths: Vec<String> = names.iter().map(|n| file(&src, n, 1)).collect();
    let chips = added(&mut inp, &paths);
    let sent = inp.expand(&chips);
    let lines: Vec<&str> = sent.split('\n').collect();
    assert_eq!(lines.len(), names.len(), "{sent:?}");
    for l in lines {
        let body = l
            .strip_prefix("[Attached: ")
            .and_then(|s| s.strip_suffix(" (1 B)]"))
            .unwrap_or_default();
        let name = body.rsplit('/').next().unwrap_or_default();
        assert!(!name.is_empty() && !name.contains(['[', ']']), "{l:?}");
        assert!(l.chars().all(|c| !c.is_control() && c != '\u{202e}'), "{l:?}");
    }
    assert!(chips.chars().all(|c| !c.is_control() && c != '\u{202e}'));
}

#[test]
fn a_long_name_keeps_its_start_and_extension() {
    let long = format!("{}.png", "é".repeat(100));
    let short = short_name(&long);
    assert_eq!(short.chars().count(), LABEL_NAME);
    assert!(short.ends_with("…é.png") || short.ends_with("é….png"), "{short}");
    assert_eq!(short_name("a.png"), "a.png");
    assert!(short_name(&format!("{}.{}", "n".repeat(60), "e".repeat(20))).ends_with('…'));
}

#[test]
fn sizes_read_in_b_kb_and_mb() {
    for (n, want) in [
        (0, "0 B"),
        (1023, "1023 B"),
        (1024, "1 KB"),
        (1535, "1 KB"),
        (1536, "2 KB"),
        (1 << 20, "1.0 MB"),
        (5 << 19, "2.5 MB"),
    ] {
        assert_eq!(size_text(n), want, "{n}");
    }
}

#[test]
fn cr_breaks_count_as_lines() {
    assert_eq!(line_count(""), 0);
    assert_eq!(line_count("a"), 1);
    assert_eq!(line_count("a\r\nb\n"), 2);
    assert_eq!(line_count("a\rb\rc\rd"), 4);
    let mut inp = Input::new(tmp("cr"));
    assert_eq!(inp.paste("a\rb\rc\rd"), "[Pasted text #1 +4 lines]");
}

#[test]
fn percent_decode_rejects_bad_escapes() {
    assert_eq!(percent_decode("/a%20b").as_deref(), Some("/a b"));
    assert_eq!(percent_decode("/a%2"), None);
    assert_eq!(percent_decode("/a%zz"), None);
}

#[test]
fn a_sent_copy_stays_and_the_others_go_with_the_box_and_the_registers() {
    let (src, root) = (tmp("keep-src"), tmp("keep-root"));
    let mut regs = Registers::default();
    let mut inp = Input::new(root.clone());
    let sent = added(&mut inp, &[file(&src, "a.png", 5)]);
    let held = added(&mut inp, &[file(&src, "b.png", 5)]);
    added(&mut inp, &[file(&src, "c.png", 5)]);
    inp.store(
        Register {
            text: held,
            lines: false,
        },
        &mut regs,
    );
    inp.keep(&sent);
    assert_eq!(copies(&root).len(), 3, "an undo can bring a removed chip back");
    drop(inp);
    let names = || -> Vec<String> {
        let name = |p: &PathBuf| Some(p.file_name()?.to_str()?.to_owned());
        copies(&root).iter().filter_map(name).collect()
    };
    assert_eq!(names(), ["a.png", "b.png"]);
    drop(regs);
    assert_eq!(names(), ["a.png"], "the receiver reads it by path");
}
