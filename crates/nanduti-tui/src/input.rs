//! What the multi-line box inserts for a paste, and what it sends.
//!
//! A big paste goes in as a `[Pasted text #N +L lines]` chip and [`Input::expand`]
//! puts the pasted text back on send. Pasted files are copied into the message's
//! draft folder and go in as `[Image #N: name · size]` chips, sent as
//! `[Attached: <path> (size)]` lines.

use std::cell::Cell;
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use nanduti_vim::Register;

use crate::attach;

/// A paste longer than this, in bytes or lines, becomes a chip.
const CHIP_BYTES: usize = 800;
const CHIP_LINES: usize = 3;
/// The most paths one paste may name.
const MAX_PASTED: usize = 64;
/// The longest file name a chip shows.
const LABEL_NAME: usize = 48;
/// Stands around an expanded chip until its line is split. No box holds one.
const MARK: char = '\0';

/// A pasted file's copy, shared by boxes and registers. The last holder
/// removes it, and its folder once empty, unless a message that names it left.
#[derive(Debug)]
struct FileCopy {
    path: PathBuf,
    kept: Cell<bool>,
}

impl Drop for FileCopy {
    fn drop(&mut self) {
        if !self.kept.get() {
            let _ = fs::remove_file(&self.path);
            if let Some(dir) = self.path.parent() {
                let _ = fs::remove_dir(dir);
            }
        }
    }
}

/// One pasted file.
#[derive(Clone, Debug)]
struct FileChip {
    label: String,
    copy: Rc<FileCopy>,
    bytes: u64,
}

/// One message being written: the chips pasted into it and the next `#N`. A
/// removed chip stays here until the box closes, so an undo can bring it back.
#[derive(Debug)]
pub struct Input {
    /// The attach folder that holds the draft folders.
    root: PathBuf,
    next: u32,
    pastes: Vec<(String, String)>,
    draft: Option<PathBuf>,
    files: Vec<FileChip>,
    /// Names this message: its labels mean nothing in another.
    id: u64,
}

/// A register's text and what its chips stand for.
#[derive(Clone, Debug)]
struct Held {
    reg: Register,
    from: u64,
    pastes: Vec<(String, String)>,
    files: Vec<FileChip>,
}

/// The vim registers every box shares.
#[derive(Debug, Default)]
pub struct Registers {
    own: Option<Held>,
    /// What a box last put on the system clipboard, as the text that went out.
    clip: Option<(String, Held)>,
}

/// Which of the [`Registers`] to put.
#[derive(Clone, Copy, PartialEq)]
pub enum Which {
    Own,
    Clip,
}

impl Registers {
    /// Whether `text`, read off the clipboard, is what a box put there with
    /// files in it: the register then carries the files themselves.
    pub fn is_clip(&self, text: &str) -> bool {
        let trim = |t: &str| t.replace("\r\n", "\n").replace('\r', "\n").trim_end().to_owned();
        self.clip
            .as_ref()
            .is_some_and(|(out, held)| !held.files.is_empty() && trim(out) == trim(text))
    }

    fn held(&mut self, which: Which) -> Option<&mut Held> {
        match which {
            Which::Own => self.own.as_mut(),
            Which::Clip => self.clip.as_mut().map(|(_, h)| h),
        }
    }
}

fn next_id() -> u64 {
    static N: AtomicU64 = AtomicU64::new(0);
    N.fetch_add(1, Ordering::Relaxed)
}

impl Input {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            next: 0,
            pastes: Vec::new(),
            draft: None,
            files: Vec::new(),
            id: next_id(),
        }
    }

    /// The text a paste inserts at the cursor: a chip for a big paste, else
    /// the paste itself.
    pub fn paste(&mut self, text: &str) -> String {
        let lines = line_count(text);
        if text.len() <= CHIP_BYTES && lines <= CHIP_LINES {
            return text.to_owned();
        }
        self.chip(text)
    }

    fn chip(&mut self, text: &str) -> String {
        let lines = line_count(text);
        self.next += 1;
        let noun = if lines == 1 { "line" } else { "lines" };
        let label = format!("[Pasted text #{} +{lines} {noun}]", self.next);
        self.pastes.push((label.clone(), text.to_owned()));
        label
    }

    /// Copies files into the message's draft folder and returns what to
    /// insert for them. `text` is the box as it stands. A refusal copies and
    /// inserts nothing.
    pub fn attach(&mut self, paths: &[String], text: &str) -> Result<String, String> {
        let labels = self.attach_all(paths, text)?;
        Ok(labels.iter().map(|l| format!("{l} ")).collect())
    }

    fn attach_all(&mut self, paths: &[String], text: &str) -> Result<Vec<String>, String> {
        let mut files = attach::resolve(paths, self.in_text(text))?;
        for f in &mut files {
            f.name = clean_name(&f.name);
        }
        let dir = match &self.draft {
            Some(d) => d.clone(),
            None => attach::new_draft(&self.root)?,
        };
        let stored = attach::copy(&dir, &files)?;
        self.draft = Some(dir);
        let mut out = Vec::new();
        for s in stored {
            let label = self.new_label(&s.name, s.bytes);
            out.push(label.clone());
            self.files.push(FileChip {
                label,
                copy: Rc::new(FileCopy {
                    path: s.path,
                    kept: Cell::new(false),
                }),
                bytes: s.bytes,
            });
        }
        Ok(out)
    }

    fn in_text(&self, text: &str) -> attach::Usage {
        let mut have = attach::Usage::default();
        for f in self.files.iter().filter(|f| text.contains(&f.label)) {
            have.count += 1;
            have.bytes += f.bytes;
        }
        have
    }

    fn labels(&self) -> impl Iterator<Item = &String> {
        let pastes = self.pastes.iter().map(|(label, _)| label);
        pastes.chain(self.files.iter().map(|f| &f.label))
    }

    /// Where the chips are in `text`, in order.
    pub fn chips(&self, text: &str) -> Vec<Range<usize>> {
        let mut out: Vec<Range<usize>> = self
            .labels()
            .flat_map(|l| text.match_indices(l.as_str()))
            .map(|(at, l)| at..at + l.len())
            .collect();
        out.sort_by_key(|r| r.start);
        out
    }

    fn hold(&self, reg: Register) -> Held {
        let has = |label: &String| reg.text.contains(label.as_str());
        Held {
            from: self.id,
            pastes: self.pastes.iter().filter(|p| has(&p.0)).cloned().collect(),
            files: self.files.iter().filter(|f| has(&f.label)).cloned().collect(),
            reg,
        }
    }

    pub fn store(&self, reg: Register, regs: &mut Registers) {
        regs.own = Some(self.hold(reg));
    }

    /// Notes what went to the system clipboard and returns it: `text` with its
    /// chips expanded.
    pub fn copy_out(&self, text: &str, regs: &mut Registers) -> String {
        let out = self.expand(text);
        let held = self.hold(Register {
            text: text.to_owned(),
            lines: false,
        });
        regs.clip = Some((out.clone(), held));
        out
    }

    /// The register as this message can hold it: chips of another message
    /// become chips of this one, their files copied. `text` is the box.
    pub fn load(&mut self, regs: &mut Registers, which: Which, text: &str) -> Result<Option<Register>, String> {
        let Some(held) = regs.held(which) else {
            return Ok(None);
        };
        let known = |label: &String| self.labels().any(|l| l == label);
        let ours = held.pastes.iter().all(|p| known(&p.0)) && held.files.iter().all(|f| known(&f.label));
        if held.from == self.id && ours {
            return Ok(Some(held.reg.clone()));
        }
        let mut names = Vec::new();
        if !held.files.is_empty() {
            let paths: Vec<String> = held.files.iter().map(|f| f.copy.path.display().to_string()).collect();
            let new = self.attach_all(&paths, text)?;
            names.extend(held.files.iter().map(|f| f.label.clone()).zip(new));
        }
        for (label, body) in &held.pastes {
            names.push((label.clone(), self.chip(body)));
        }
        let reg = Register {
            text: renamed(&held.reg.text, &names),
            lines: held.reg.lines,
        };
        *held = self.hold(reg.clone());
        Ok(Some(reg))
    }

    /// `text` with each intact chip replaced by what it stands for: a file by
    /// its own `[Attached:` line, a big paste by its bytes. A label the user
    /// edited no longer matches and stays as typed.
    pub fn expand(&self, text: &str) -> String {
        let text = self.attached_lines(text);
        let mut out = String::with_capacity(text.len());
        let mut rest = text.as_str();
        loop {
            let first = self
                .pastes
                .iter()
                .filter_map(|(label, body)| rest.find(label.as_str()).map(|at| (at, label, body)))
                .min_by_key(|(at, _, _)| *at);
            let Some((at, label, body)) = first else {
                out.push_str(rest);
                return out;
            };
            out.push_str(&rest[..at]);
            out.push_str(body);
            rest = &rest[at + label.len()..];
        }
    }

    /// `text` as an editor gets it: pasted texts in full, file chips as their
    /// labels.
    pub fn expand_pastes(&self, text: &str) -> String {
        renamed(text, &self.pastes)
    }

    /// `edited` with the pasted texts that `text` held as chips, and that came
    /// back whole, as those chips again.
    pub fn collapse(&self, edited: &str, text: &str) -> String {
        let mut held: Vec<&(String, String)> = self
            .pastes
            .iter()
            .flat_map(|p| text.matches(p.0.as_str()).map(move |_| p))
            .collect();
        // A short paste may be part of a longer one.
        held.sort_by_key(|p| std::cmp::Reverse(p.1.len()));
        let mut out = edited.to_owned();
        let mark = |n: usize| format!("{MARK}{n}{MARK}");
        for (n, (_, body)) in held.iter().enumerate() {
            out = out.replacen(body.as_str(), &mark(n), 1);
        }
        out = out.replace("\r\n", "\n");
        for (n, (label, _)) in held.iter().enumerate() {
            out = out.replace(&mark(n), label);
        }
        out
    }

    /// Whether the register names files.
    pub fn holds_files(regs: &mut Registers, which: Which) -> bool {
        regs.held(which).is_some_and(|h| !h.files.is_empty())
    }

    fn attached_lines(&self, text: &str) -> String {
        let mut marked = text.to_owned();
        for f in &self.files {
            let line = format!(
                "{MARK}[Attached: {} ({})]{MARK}",
                f.copy.path.display(),
                size_text(f.bytes)
            );
            marked = marked.replace(&f.label, &line);
        }
        let mut out = Vec::new();
        for line in marked.split('\n') {
            if !line.contains(MARK) {
                out.push(line);
                continue;
            }
            for (i, part) in line.split(MARK).enumerate() {
                let part = part.trim();
                if i % 2 == 1 || !part.is_empty() {
                    out.push(part);
                }
            }
        }
        out.join("\n")
    }

    fn new_label(&mut self, name: &str, bytes: u64) -> String {
        self.next += 1;
        format!(
            "[{} #{}: {} · {}]",
            word(name),
            self.next,
            short_name(name),
            size_text(bytes)
        )
    }

    /// The length of the chip that ends `text`, so the cursor takes it whole.
    pub fn label_before(&self, text: &str) -> Option<usize> {
        self.labels().find(|l| text.ends_with(l.as_str())).map(String::len)
    }

    /// The length a backspace after a file chip takes: the chip and the space
    /// that follows it.
    pub fn file_before(&self, text: &str) -> Option<usize> {
        self.files.iter().find_map(|f| {
            let spaced = text.strip_suffix(' ').is_some_and(|t| t.ends_with(&f.label));
            (spaced || text.ends_with(&f.label)).then_some(f.label.len() + usize::from(spaced))
        })
    }

    /// The message left: the copies `text` names stay for the receiver.
    pub fn keep(&self, text: &str) {
        for f in self.files.iter().filter(|f| text.contains(&f.label)) {
            f.copy.kept.set(true);
        }
    }
}

/// `text` with each old name replaced by its new one, in one pass: a new name
/// may be another's old one.
fn renamed(text: &str, names: &[(String, String)]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((at, old, new)) = names
        .iter()
        .filter_map(|(old, new)| rest.find(old.as_str()).map(|at| (at, old, new)))
        .min_by_key(|(at, ..)| *at)
    {
        out += &rest[..at];
        out += new;
        rest = &rest[at + old.len()..];
    }
    out + rest
}

fn word(name: &str) -> &'static str {
    const IMAGES: [&str; 6] = ["png", "jpg", "jpeg", "gif", "webp", "svg"];
    let ext = Path::new(name).extension().and_then(|e| e.to_str());
    match ext.is_some_and(|e| IMAGES.contains(&e.to_lowercase().as_str())) {
        true => "Image",
        false => "File",
    }
}

/// Whether `c` draws nothing, or turns the text around it: controls,
/// formatting, direction marks, private use.
fn hidden(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{ad}'
                | '\u{61c}'
                | '\u{180e}'
                | '\u{200b}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}'
                | '\u{e000}'..='\u{f8ff}'
                | '\u{feff}'
                | '\u{fff9}'..='\u{fffd}'
                | '\u{e0000}'..='\u{e0fff}'
                | '\u{f0000}'..='\u{10ffff}'
        )
}

/// Outside text made safe for one screen line.
pub fn clean_line(s: &str) -> String {
    s.chars().map(|c| if hidden(c) { ' ' } else { c }).collect()
}

/// A file name the chip label and the `[Attached:` line can carry.
fn clean_name(s: &str) -> String {
    let safe = |c| !hidden(c) && !matches!(c, '[' | ']');
    s.chars().map(|c| if safe(c) { c } else { '_' }).collect()
}

/// A long name's start and its extension.
fn short_name(s: &str) -> String {
    if s.chars().count() <= LABEL_NAME {
        return s.to_owned();
    }
    let ext = s.rfind('.').map_or("", |i| &s[i..]);
    let ext = if ext.chars().count() > 8 { "" } else { ext };
    let stem = &s[..s.len() - ext.len()];
    let keep = LABEL_NAME.saturating_sub(ext.chars().count() + 1).max(1);
    let stem: String = stem.chars().take(keep).collect();
    format!("{stem}…{ext}")
}

pub fn size_text(n: u64) -> String {
    match n {
        0..=1023 => format!("{n} B"),
        1024..=1_048_575 => format!("{} KB", (n + 512) >> 10),
        _ => {
            let tenths = (n * 10 + (1 << 19)) >> 20;
            format!("{}.{} MB", tenths / 10, tenths % 10)
        }
    }
}

/// A paste read as absolute paths of things that exist: one per line, or
/// several on a line split by unescaped spaces; quotes, backslash escapes,
/// `file://` and `~/` all work. None for anything else: it is text.
pub fn pasted_paths(text: &str, home: &Path) -> Option<Vec<String>> {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut out: Vec<String> = Vec::new();
    for line in text.trim().split('\n').map(str::trim).filter(|l| !l.is_empty()) {
        let found = match existing_path(line, home) {
            Some(p) => vec![p],
            None => split_words(line)?
                .iter()
                .map(|w| existing_path(w, home))
                .collect::<Option<_>>()?,
        };
        for p in found {
            if !out.contains(&p) {
                out.push(p);
            }
        }
        if out.len() > MAX_PASTED {
            return None;
        }
    }
    (!out.is_empty()).then_some(out)
}

fn existing_path(word: &str, home: &Path) -> Option<String> {
    let url = word.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("file://"));
    let path = if url {
        PathBuf::from(file_url_path(word)?)
    } else if let Some(rest) = word.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(word)
    };
    let path = path.to_str()?;
    if !path.starts_with('/') || path.contains('\0') {
        return None;
    }
    let path = lexical_clean(path);
    fs::symlink_metadata(&path).is_ok().then_some(path)
}

/// Go's `filepath.Clean` for an absolute path.
fn lexical_clean(p: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in p.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    format!("/{}", parts.join("/"))
}

/// The decoded path of a `file:` URL on this machine.
pub fn file_url_path(s: &str) -> Option<String> {
    if !s.get(..5)?.eq_ignore_ascii_case("file:") || s.chars().any(|c| c.is_ascii_control()) {
        return None;
    }
    let rest = &s[5..];
    let rest = &rest[..rest.find(['?', '#']).unwrap_or(rest.len())];
    let path = match rest.strip_prefix("//") {
        Some(auth) => {
            let at = auth.find('/')?;
            if !matches!(&auth[..at], "" | "localhost") {
                return None;
            }
            &auth[at..]
        }
        None => rest,
    };
    path.starts_with('/').then(|| percent_decode(path))?
}

/// Splits on unescaped spaces, honouring `'...'`, `"..."` and `\x`; None for an
/// open quote or no word at all.
fn split_words(s: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut open = false;
    let mut quote = None;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('"'), '\\') => match chars.next_if(|n| matches!(n, '"' | '\\' | '$' | '`')) {
                Some(n) => word.push(n),
                None => word.push(c),
            },
            (Some(_), c) => word.push(c),
            (None, '\\') if chars.peek().is_some() => {
                word.extend(chars.next());
                open = true;
            }
            (None, '\'' | '"') => {
                quote = Some(c);
                open = true;
            }
            (None, ' ' | '\t') => {
                if std::mem::take(&mut open) {
                    out.push(std::mem::take(&mut word));
                }
            }
            (None, c) => {
                word.push(c);
                open = true;
            }
        }
    }
    if open {
        out.push(word);
    }
    (quote.is_none() && !out.is_empty()).then_some(out)
}

/// Like `str::lines().count()`, but a lone `\r` also breaks a line: terminals
/// often send pasted newlines as CR.
fn line_count(text: &str) -> usize {
    let b = text.as_bytes();
    let breaks = b
        .iter()
        .enumerate()
        .filter(|&(i, &c)| c == b'\n' || (c == b'\r' && b.get(i + 1) != Some(&b'\n')))
        .count();
    let open_tail = b.last().is_some_and(|&c| c != b'\n' && c != b'\r');
    breaks + usize::from(open_tail)
}

fn percent_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = s.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
#[path = "input_tests.rs"]
mod tests;
