//! The ten text fields: opening, keys, pastes, the clipboard, ctrl+g and
//! submitting. A field closes only when its text went, or was given up.

use std::fs::DirBuilder;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use nanduti_core::paths::Paths;
use nanduti_vim::{Mode as Vim, Paste as Where};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::{Value, json};

use super::{App, External, Mode, Purpose};
use crate::clipboard::{self, Cancel, Data, Error};
use crate::editor::Edited;
use crate::input::{clean_line, pasted_paths};
use crate::textbox::{Edit, TextBox};

const READING: &str = "reading clipboard…";
const READING_SEND: &str = "still reading the clipboard: enter again once it is in";
const EMPTY: &str = "nothing to paste: the clipboard has no image, file or text";
const SSH: &str = "over ssh this reads the clipboard of the machine nanduti runs on: paste a path instead";
/// The message cap of a daemon that does not say.
const MAX_MESSAGE: usize = 64 * 1024;
/// The key that sent a field, again this soon, is the same press: the list
/// would attach on enter and delete on ctrl+d.
const SEND_ECHO: Duration = Duration::from_millis(400);

pub type ReadClipboard = Arc<dyn Fn(&Path, &Cancel) -> Result<Data, Error> + Send + Sync>;

/// Pasted files live here until 14 days after their message.
pub fn attach_root(paths: &Paths) -> PathBuf {
    paths.home.join("attach")
}

/// The files of ctrl+g.
pub fn edit_dir(paths: &Paths) -> PathBuf {
    paths.home.join("edit")
}

/// What a second press of the same key gives up.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Armed {
    Leave,
    Quit,
}

/// An open text field.
pub struct Field {
    pub purpose: Purpose,
    pub text: TextBox,
    /// The session or group it is about, as named when it opened.
    pub target: String,
    /// The text it opened with.
    was: String,
    note: String,
    armed: Option<Armed>,
    read: Option<Read>,
    /// The settings list to go back to.
    settings: Option<(Vec<Value>, usize)>,
}

/// A clipboard read in flight.
struct Read {
    cancel: Cancel,
    done: Receiver<Clip>,
    at: Where,
    /// Keys and pastes that wait for it: in normal and visual mode they would
    /// change what it replaces.
    held: Option<Vec<Held>>,
}

impl Drop for Read {
    fn drop(&mut self) {
        self.cancel.cancel();
        // The thread's answer holds the temp folder, which goes with it.
        let _ = self.done.recv_timeout(Duration::from_millis(300));
    }
}

enum Held {
    Key(KeyEvent),
    Paste(String),
}

/// A finished read; the folder of the image it wrote goes with it.
struct Clip {
    dir: PathBuf,
    data: Result<Data, Error>,
}

impl Drop for Clip {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Field {
    pub fn note(&self) -> &str {
        match self.read {
            Some(_) if self.note.is_empty() => READING,
            _ => &self.note,
        }
    }

    fn say(&mut self, note: &str) {
        self.note = clean_line(note);
    }

    fn changed(&self) -> bool {
        self.text.raw() != self.was
    }
}

/// A pasted or edited text without control characters. Terminals send a
/// paste's newlines as CR. Only a `multiline` field keeps them.
pub(super) fn pasted_text(text: &str, multiline: bool) -> String {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let text = if multiline {
        text.as_str()
    } else {
        text.trim_matches('\n')
    };
    text.chars()
        .map(|c| if !multiline && matches!(c, '\n' | '\t') { ' ' } else { c })
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

fn read_into_temp(read: &ReadClipboard, cancel: &Cancel) -> Clip {
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("nanduti-paste-{}-{n}", std::process::id()));
    let data = match DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => read(&dir, cancel),
        Err(e) => Err(Error::Failed(e.to_string())),
    };
    Clip { dir, data }
}

/// Whether `k` can send a field; in one of many `lines` some start a new line.
fn sends(k: KeyEvent, lines: bool) -> bool {
    match k.code {
        KeyCode::Enter => !lines || !k.modifiers.contains(KeyModifiers::ALT),
        KeyCode::Char('d' | 'm') => k.modifiers.contains(KeyModifiers::CONTROL),
        KeyCode::Char('j') => !lines && k.modifiers.contains(KeyModifiers::CONTROL),
        _ => false,
    }
}

/// Adds whose clipboard was read when that may not be the user's.
fn whose(line: &str, remote: bool) -> String {
    if remote {
        format!("{line}; {SSH}")
    } else {
        line.to_owned()
    }
}

/// `path` with the home folder as `~`.
fn tilde(path: &Path) -> String {
    std::env::var_os("HOME")
        .and_then(|h| Some(format!("~/{}", path.strip_prefix(h).ok()?.display())))
        .unwrap_or_else(|| path.display().to_string())
}

impl App {
    pub(super) fn field(&mut self) -> Option<&mut Field> {
        match &mut self.mode {
            Mode::Input(f) => Some(f),
            _ => None,
        }
    }

    pub(super) fn open_field(&mut self, purpose: Purpose, text: &str) {
        let regs = self.vim.as_ref();
        let line = regs.is_some() && !matches!(purpose, Purpose::Quick(_));
        let text = TextBox::new(text, attach_root(&self.paths), regs, line);
        self.mode = Mode::Input(Box::new(Field {
            was: text.raw().to_owned(),
            target: self.target(&purpose),
            purpose,
            text,
            note: String::new(),
            armed: None,
            read: None,
            settings: None,
        }));
    }

    /// Edits a setting; the settings list stays behind the field.
    pub(super) fn open_setting(&mut self, key: String, text: &str) {
        let list = std::mem::replace(&mut self.mode, Mode::List);
        self.open_field(Purpose::Setting(key), text);
        if let (Mode::Settings { rows, sel }, Some(f)) = (list, self.field()) {
            f.settings = Some((rows, sel));
        }
    }

    /// Back to where the field was opened from.
    fn close_field(&mut self) {
        if let Mode::Input(f) = std::mem::replace(&mut self.mode, Mode::List)
            && let Some((rows, sel)) = f.settings
        {
            self.mode = Mode::Settings { rows, sel };
        }
    }

    pub(super) fn field_key(&mut self, mut k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && k.code == KeyCode::Char('c') {
            return self.interrupt();
        }
        let Some(f) = self.field() else { return };
        if let Some(held) = f.read.as_mut().and_then(|r| r.held.as_mut()) {
            held.push(Held::Key(k));
            return;
        }
        f.note.clear();
        if k.code != KeyCode::Esc {
            f.armed = None;
        }
        // An esc read together with the key after it, as in vim. With no mode to
        // leave it would close the field and hand the key to the list.
        if !ctrl && k.modifiers.contains(KeyModifiers::ALT) && matches!(k.code, KeyCode::Char(_)) && f.text.escape() {
            k.modifiers.remove(KeyModifiers::ALT);
        }
        if ctrl && k.code == KeyCode::Char('g') && f.text.mode().is_some() {
            // What was read would land under the edit.
            if f.read.is_none() {
                let text = f.text.for_editor();
                self.pending = Some(External::Edit { text });
            }
            return;
        }
        match f.text.key(k) {
            Edit::Submit => self.submit_field(k),
            Edit::Cancel => self.leave_field(),
            Edit::Clipboard => self.read_clipboard(Where::Terminal),
            Edit::Put(at) => self.read_clipboard(at),
            Edit::Typed => self.after_edit(),
        }
    }

    /// ctrl+c: out of insert or visual mode, else out of nanduti.
    fn interrupt(&mut self) {
        // What waited for the read still counts.
        if let Some(read) = self.field().and_then(|f| f.read.take_if(|r| r.held.is_some())) {
            self.replay(read);
        }
        let Some(f) = self.field() else { return };
        if f.text.escape() {
            f.note.clear();
            f.armed = None;
            self.after_edit();
        } else if f.changed() && f.armed != Some(Armed::Quit) {
            f.armed = Some(Armed::Quit);
            f.say("unsent text: ctrl+c again to quit");
        } else {
            self.quit = true;
        }
    }

    fn leave_field(&mut self) {
        let Some(f) = self.field() else { return };
        if f.text.mode().is_some() && f.changed() && f.armed != Some(Armed::Leave) {
            f.armed = Some(Armed::Leave);
            f.say("esc again drops the change");
            return;
        }
        if matches!(f.purpose, Purpose::Search) {
            self.search.clear();
            self.rebuild();
        }
        self.close_field();
    }

    /// The list follows the search as it is typed.
    fn after_edit(&mut self) {
        let Some(f) = self.field() else { return };
        if let Some(why) = f.text.take_refused() {
            f.say(&format!("not pasted: {why}"));
        }
        let copied = f.text.take_copied();
        let search = matches!(f.purpose, Purpose::Search).then(|| f.text.raw().to_owned());
        if let Some(text) = copied {
            (self.copy)(&text);
            if let Some(f) = self.field() {
                f.say("copied");
            }
        }
        if let Some(text) = search.filter(|t| *t != self.search) {
            self.search = text;
            self.sel = 0;
            self.rebuild();
        }
    }

    /// Pasted text goes into the field being typed; every other mode drops it, so it is never a key.
    pub fn paste(&mut self, text: &str) {
        self.count = 0;
        let Some(f) = self.field() else { return };
        if let Some(held) = f.read.as_mut().and_then(|r| r.held.as_mut()) {
            held.push(Held::Paste(text.to_owned()));
            return;
        }
        f.note.clear();
        f.armed = None;
        if !text.is_empty() {
            self.put_text(text, Where::Terminal);
        } else if f.text.mode().is_some() {
            // What a terminal sends for a clipboard with no text on it.
            self.read_clipboard(Where::Terminal);
        }
    }

    /// Existing files become chips. Anything else goes in as it is, and so do
    /// the paths of a folder or of a file that cannot be attached.
    fn put_text(&mut self, text: &str, at: Where) {
        let Some(f) = self.field() else { return };
        if !f.text.paste_copied(text, at) {
            let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
            let files = f.text.takes_files().then(|| pasted_paths(text, &home)).flatten();
            let refused = files.map(|files| f.text.attach(&files, at));
            if !matches!(refused, Some(Ok(()))) {
                let multiline = matches!(f.purpose, Purpose::Quick(_));
                f.text.paste(&pasted_text(text, multiline), at);
            }
            if let Some(Err(why)) = refused {
                f.say(&format!("pasted as text: {why}"));
            }
        }
        self.after_edit();
    }

    fn put_files(&mut self, files: &[String], at: Where) {
        if let Some(f) = self.field()
            && let Err(e) = f.text.attach(files, at)
        {
            f.say(&format!("not pasted: {e}"));
        }
    }

    /// Reads the clipboard off the UI thread, one read at a time.
    fn read_clipboard(&mut self, at: Where) {
        let read = Arc::clone(&self.clip);
        let Some(f) = self.field().filter(|f| f.read.is_none()) else {
            return;
        };
        let (tx, done) = mpsc::channel();
        let cancel = Cancel::default();
        let theirs = cancel.clone();
        thread::spawn(move || {
            let _ = tx.send(read_into_temp(&read, &theirs));
        });
        f.read = Some(Read {
            cancel,
            done,
            at,
            held: (f.text.mode() != Some(Vim::Insert)).then(Vec::new),
        });
    }

    /// Takes a finished clipboard read; true when there was one.
    pub fn poll_clipboard(&mut self) -> bool {
        let Some(f) = self.field() else { return false };
        let data = match f.read.as_ref().map(|r| r.done.try_recv()) {
            None | Some(Err(TryRecvError::Empty)) => return false,
            Some(Ok(clip)) => Some(clip),
            Some(Err(TryRecvError::Disconnected)) => None,
        };
        if let Some(read) = f.read.take() {
            f.note.clear();
            f.armed = None;
            match data {
                Some(clip) => self.take_clip(&clip.data, read.at),
                None => f.say("clipboard read failed"),
            }
            self.replay(read);
        }
        true
    }

    fn take_clip(&mut self, data: &Result<Data, Error>, at: Where) {
        let why = match data {
            Err(Error::Timeout) => "clipboard read timed out after 5 s".to_owned(),
            Err(Error::Failed(why)) => format!("clipboard read failed: {why}"),
            Ok(Data { image: Some(png), .. }) => {
                let named = png.with_file_name("screenshot.png");
                let png = match std::fs::rename(png, &named) {
                    Ok(()) => &named,
                    Err(_) => png,
                };
                return self.put_files(&[png.display().to_string()], at);
            }
            Ok(d) if !d.files.is_empty() => return self.put_files(&d.files, at),
            Ok(d) if !d.text.is_empty() => return self.put_text(&d.text, at),
            Ok(_) => EMPTY.to_owned(),
        };
        if let Some(f) = self.field() {
            f.say(&whose(&why, clipboard::remote()));
        }
    }

    /// Runs what waited for a read, in the field it was typed in only.
    fn replay(&mut self, mut read: Read) {
        let mut held = read.held.take().unwrap_or_default().into_iter();
        while let Some(h) = held.next() {
            let Some(f) = self.field() else { return };
            // Why nothing came is still worth reading after those keys. An
            // enter pressed before the paste was seen would send without it.
            let note = f.note.clone();
            match h {
                Held::Key(k) if sends(k, f.text.takes_files()) => {
                    if note.is_empty() {
                        f.say("pasted: enter again to send");
                    }
                    continue;
                }
                Held::Key(k) => self.field_key(k),
                Held::Paste(text) => self.paste(&text),
            }
            let Some(f) = self.field() else { return };
            if f.note.is_empty() {
                f.note = note;
            }
            // Another read began: the rest waits for it.
            if let Some(next) = &mut f.read {
                next.held.get_or_insert_default().extend(held);
                return;
            }
        }
    }

    /// What the editor of ctrl+g gave back. It never submits.
    pub fn edited(&mut self, result: Edited) {
        let Some(f) = self.field() else { return };
        match result {
            Edited::Same => {}
            Edited::Saved(text) => {
                let line = !matches!(f.purpose, Purpose::Quick(_));
                f.text.edited(&pasted_text(&text, !line));
            }
            Edited::Failed(why) => f.say(&format!("{why}: text unchanged")),
            Edited::Kept { why, file } => {
                f.say(&format!("{why}: text unchanged; your save is in {}", tilde(&file)));
            }
        }
        self.after_edit();
    }

    fn submit_field(&mut self, k: KeyEvent) {
        let Some(f) = self.field() else { return };
        if f.read.is_some() {
            return f.say(READING_SEND);
        }
        let purpose = f.purpose.clone();
        let text = f.text.value().trim().to_owned();
        if f.text.takes_files() {
            if let Some(why) = self.too_long(text.len()) {
                if let Some(f) = self.field() {
                    f.say(&why);
                }
                return;
            }
            // Before the call: a send that failed half way may have arrived.
            if let Some(f) = self.field() {
                f.text.keep();
            }
        }
        let search = matches!(purpose, Purpose::Search);
        let before = self.flash.take();
        if self.submit(purpose, text) {
            self.close_field();
            self.flash = self.flash.take().or(before);
            self.sent = (!search).then(|| (k, Instant::now()));
            self.after_setting();
        } else {
            let why = self.flash.take().map_or_else(String::new, |(why, _)| why);
            self.flash = before;
            if let Some(f) = self.field() {
                f.say(&why);
            }
        }
    }

    /// Rereads the settings list a saved value goes back to.
    fn after_setting(&mut self) {
        if matches!(self.mode, Mode::Settings { .. }) {
            self.open_settings();
        }
    }

    /// Whether `k` repeats the key that just sent a field.
    pub(super) fn echoes_send(&mut self, k: KeyEvent) -> bool {
        let same = |s: KeyEvent| (s.code, s.modifiers) == (k.code, k.modifiers);
        let echo = self.sent.is_some_and(|(s, t)| same(s) && t.elapsed() < SEND_ECHO);
        self.sent = echo.then(|| (k, Instant::now()));
        echo
    }

    fn too_long(&mut self, len: usize) -> Option<String> {
        // No daemon caps a message lower.
        if len <= 8000 {
            return None;
        }
        let limit = self
            .call("limits", json!({}))
            .ok()
            .and_then(|v| v["json"]["max_message_bytes"].as_u64())
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(MAX_MESSAGE);
        (len > limit)
            .then(|| format!("message is {len} bytes, over the {limit} byte limit: shorten it or remove a file"))
    }

    /// The session or group a field is about.
    pub(super) fn target(&self, purpose: &Purpose) -> String {
        match purpose {
            Purpose::Rename(id) | Purpose::Move(id) | Purpose::Quick(id) | Purpose::Fork(id) => {
                self.snap.session(id).map_or_else(|| id.clone(), |s| s.name.clone())
            }
            Purpose::RenameGroup(path) | Purpose::GroupTool(path) => path.clone(),
            Purpose::NewSession { group, .. } => group.clone(),
            Purpose::Search | Purpose::NewGroup | Purpose::Setting(_) => String::new(),
        }
    }

    /// A pushed focus request while a field is open: closing it would lose the
    /// text and send the next keys to the list.
    pub(super) fn focus_waits(&mut self, id: &str) -> bool {
        let name = self.snap.session(id).map_or_else(|| id.to_owned(), |s| s.name.clone());
        let Some(f) = self.field() else { return false };
        f.say(&format!("focus asked for {name}: close this first"));
        true
    }
}

#[cfg(test)]
#[path = "field_tests.rs"]
mod tests;
