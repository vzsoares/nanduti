//! The text box every field types into. With registers its keys are vim's;
//! without, it is one line with a cursor. A big paste and pasted files go into a
//! multi-line vim box as chips (see [`Input`]).

use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;

use nanduti_vim::{Act, Buffer, Doc, Key, Mode, Paste, Register, Vim};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::input::{Input, Registers, Which};

const PLAIN: Style = Style::new();
const CURSOR: Style = Style::new().add_modifier(Modifier::REVERSED);
const SELECTED: Style = Style::new().fg(Color::Black).bg(Color::Blue);

pub struct TextBox {
    text: String,
    /// The cursor, a byte offset on a grapheme boundary.
    at: usize,
    /// The first row shown, and the columns the text wraps at; drawing settles both.
    top: Cell<usize>,
    width: Cell<usize>,
    input: Input,
    vim: Option<Editor>,
    /// A one-line field: a line break is a space and no file goes in.
    line: bool,
}

pub type SharedRegisters = Rc<RefCell<Registers>>;

/// The vim side of a box.
struct Editor {
    vim: Vim,
    regs: SharedRegisters,
    /// Text a key put on the system clipboard, and why a register was refused.
    copied: Option<String>,
    refused: Option<String>,
}

/// The box as the vim crate edits it.
struct Port<'a> {
    text: &'a mut String,
    at: &'a mut usize,
    input: &'a mut Input,
    regs: &'a SharedRegisters,
    copied: &'a mut Option<String>,
    refused: &'a mut Option<String>,
    line: bool,
}

/// What a one-line field holds for `s`, byte for byte as long.
fn one_line(s: &str) -> String {
    s.replace(['\n', '\r', '\t'], " ")
}

fn cells(s: &str) -> usize {
    s.width()
}

/// The longest prefix of `s` within `w` cells.
fn head(s: &str, w: usize) -> &str {
    let mut used = 0;
    for (i, g) in s.grapheme_indices(true) {
        used += cells(g);
        if used > w {
            return &s[..i];
        }
    }
    s
}

/// A piece of a row; a tab is one blank cell.
fn span(s: &str, style: Style) -> Span<'static> {
    Span::styled(s.replace('\t', " "), style)
}

impl Buffer for Port<'_> {
    fn text(&self) -> &str {
        self.text
    }

    fn cursor(&self) -> usize {
        *self.at
    }

    fn set_cursor(&mut self, at: usize) {
        *self.at = at;
    }

    fn replace(&mut self, range: Range<usize>, with: &str) {
        if self.line {
            self.text.replace_range(range, &one_line(with));
        } else {
            self.text.replace_range(range, with);
        }
    }

    fn atoms(&self) -> Vec<Range<usize>> {
        self.input.chips(self.text)
    }

    fn store(&mut self, reg: Register) {
        self.input.store(reg, &mut self.regs.borrow_mut());
    }

    fn load(&mut self) -> Option<Register> {
        self.register(Which::Own)
    }

    fn copy(&mut self, text: &str) {
        *self.copied = Some(self.input.copy_out(text, &mut self.regs.borrow_mut()));
    }
}

impl Port<'_> {
    fn register(&mut self, which: Which) -> Option<Register> {
        let regs = &mut self.regs.borrow_mut();
        if self.line && Input::holds_files(regs, which) {
            *self.refused = Some("this field takes text, not files".into());
            return None;
        }
        match self.input.load(regs, which, self.text) {
            // Whole lines have nowhere to go in one.
            Ok(reg) => reg.map(|r| match self.line {
                false => r,
                true => Register {
                    text: self.input.expand_pastes(&r.text),
                    lines: false,
                },
            }),
            Err(why) => {
                *self.refused = Some(why);
                None
            }
        }
    }
}

fn vim_key(k: &KeyEvent) -> Key {
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    let alt = k.modifiers.contains(KeyModifiers::ALT);
    match k.code {
        KeyCode::Esc => Key::Esc,
        KeyCode::Char(c) if ctrl => Key::Ctrl(c),
        KeyCode::Char(c) if alt => Key::Alt(c),
        KeyCode::Char(c) => Key::Char(c),
        KeyCode::Left if ctrl || alt => Key::WordLeft,
        KeyCode::Right if ctrl || alt => Key::WordRight,
        KeyCode::Left => Key::Left,
        KeyCode::Right => Key::Right,
        KeyCode::Up => Key::Up,
        KeyCode::Down => Key::Down,
        KeyCode::Home => Key::Home,
        KeyCode::End => Key::End,
        KeyCode::Enter => Key::Enter,
        KeyCode::Backspace => Key::Backspace,
        KeyCode::Delete => Key::Delete,
        _ => Key::Other,
    }
}

/// What a key asked of the box's owner.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Edit {
    Submit,
    Cancel,
    /// ctrl+v: the terminal sends no paste for an image.
    Clipboard,
    /// `"+p`: read the clipboard and put it there.
    Put(Paste),
    Typed,
}

impl TextBox {
    /// A box holding `text`, the cursor at its end, in insert mode. `root` is
    /// the attach folder pasted files are copied under.
    pub fn new(text: &str, root: PathBuf, regs: Option<&SharedRegisters>, line: bool) -> Self {
        let text = if line { one_line(text) } else { text.to_owned() };
        TextBox {
            at: text.len(),
            text,
            top: Cell::new(0),
            width: Cell::new(80),
            input: Input::new(root),
            vim: regs.map(|regs| Editor {
                vim: Vim::new(),
                regs: Rc::clone(regs),
                copied: None,
                refused: None,
            }),
            line,
        }
    }

    /// The vim mode, None in a plain box.
    pub fn mode(&self) -> Option<Mode> {
        self.vim.as_ref().map(|e| e.vim.mode())
    }

    /// The keys of an unfinished command.
    pub fn pending(&self) -> String {
        self.vim.as_ref().map_or_else(String::new, |e| e.vim.pending())
    }

    /// Whether files and long texts go in as chips.
    pub fn takes_files(&self) -> bool {
        self.vim.is_some() && !self.line
    }

    /// Leaves insert or visual mode, or an unfinished command, as ctrl+c does;
    /// false when there was none.
    pub fn escape(&mut self) -> bool {
        let Some(e) = &self.vim else { return false };
        if e.vim.mode() == Mode::Normal && e.vim.pending().is_empty() {
            return false;
        }
        self.with_vim(|vim, port| vim.key(port, Key::Esc));
        true
    }

    /// What the last key put on the system clipboard.
    pub fn take_copied(&mut self) -> Option<String> {
        self.vim.as_mut()?.copied.take()
    }

    /// Why the last put or paste put nothing.
    pub fn take_refused(&mut self) -> Option<String> {
        self.vim.as_mut()?.refused.take()
    }

    fn with_vim<T>(&mut self, f: impl FnOnce(&mut Vim, &mut Port) -> T) -> Option<T> {
        let e = self.vim.as_mut()?;
        let mut port = Port {
            text: &mut self.text,
            at: &mut self.at,
            input: &mut self.input,
            regs: &e.regs,
            copied: &mut e.copied,
            refused: &mut e.refused,
            line: self.line,
        };
        Some(f(&mut e.vim, &mut port))
    }

    fn doc(&self) -> Doc<'_> {
        Doc::new(&self.text, self.input.chips(&self.text))
    }

    /// The text as edited, chips as their labels.
    pub fn raw(&self) -> &str {
        &self.text
    }

    /// The text to send: each chip replaced by what was pasted.
    pub fn value(&self) -> String {
        self.input.expand(&self.text)
    }

    /// The text for an external editor: pasted texts in full.
    pub fn for_editor(&self) -> String {
        self.input.expand_pastes(&self.text)
    }

    /// Puts what the editor saved in place of the text, as one undo step.
    /// False when the box holds that already.
    pub fn edited(&mut self, saved: &str) -> bool {
        let mut new = self.input.collapse(saved, &self.text);
        if self.line {
            new = one_line(new.trim_end_matches(['\n', '\r']));
        }
        if new == self.text {
            return false;
        }
        self.with_vim(|vim, port| vim.replace_all(port, &new));
        true
    }

    fn insert(&mut self, s: &str) {
        self.text.insert_str(self.at, s);
        self.at += s.len();
    }

    /// Puts `s` at the cursor, or where `how` says in normal and visual mode.
    fn put(&mut self, s: &str, how: Paste) {
        if self.with_vim(|vim, port| vim.paste(port, s, how)).is_none() {
            self.insert(s);
        }
    }

    /// Inserts a pasted text, its line breaks already `\n`.
    pub fn paste(&mut self, text: &str, how: Paste) {
        if self.takes_files() {
            let s = self.input.paste(text);
            return self.put(&s, how);
        }
        // Never a chip, which would carry its line breaks to the send.
        self.put(text, how);
    }

    /// Puts back what a box copied to the clipboard, its files
    /// with it; false when `text` is not that.
    pub fn paste_copied(&mut self, text: &str, how: Paste) -> bool {
        let ours = |e: &Editor| e.regs.borrow().is_clip(text);
        if !self.vim.as_ref().is_some_and(ours) {
            return false;
        }
        self.with_vim(|vim, port| {
            if let Some(reg) = port.register(Which::Clip) {
                vim.paste(port, &reg.text, how);
            }
        });
        true
    }

    /// Inserts a chip for each file; a refusal inserts nothing.
    pub fn attach(&mut self, paths: &[String], how: Paste) -> Result<(), String> {
        if !self.takes_files() {
            return Err("this field takes text, not files".into());
        }
        let chips = self.input.attach(paths, &self.text)?;
        self.put(&chips, how);
        Ok(())
    }

    /// The message left: its files stay for the receiver.
    pub fn keep(&self) {
        self.input.keep(&self.text);
    }

    fn backspace(&mut self) {
        let from = match self.input.file_before(&self.text[..self.at]) {
            Some(n) => self.at - n,
            None => self.before(),
        };
        self.delete(from..self.at);
    }

    fn before(&self) -> usize {
        if self.vim.is_some() {
            return if self.at > 0 { self.doc().prev(self.at) } else { 0 };
        }
        let text = &self.text[..self.at];
        let n = self
            .input
            .label_before(text)
            .or_else(|| text.graphemes(true).next_back().map(str::len));
        self.at - n.unwrap_or(0)
    }

    fn after(&self) -> usize {
        if self.vim.is_some() && self.at < self.text.len() {
            return self.doc().next(self.at);
        }
        let next = self.text[self.at..].graphemes(true).next();
        self.at + next.map_or(0, str::len)
    }

    fn word_before(&self) -> usize {
        let text = self.text[..self.at].trim_end();
        if let Some(n) = self.input.label_before(text) {
            return text.len() - n;
        }
        let at = text
            .rfind(char::is_whitespace)
            .map_or(0, |i| i + text[i..].chars().next().map_or(0, char::len_utf8));
        // The blank may be inside a chip that touches the word.
        if self.vim.is_some() {
            self.doc().snap_end(at)
        } else {
            at
        }
    }

    fn word_after(&self) -> usize {
        let rest = &self.text[self.at..];
        let skip = rest.len() - rest.trim_start().len();
        let word = rest[skip..].find(char::is_whitespace);
        let at = self.at + word.map_or(rest.len(), |n| skip + n);
        if self.vim.is_none() {
            return at;
        }
        let doc = self.doc();
        match doc.snap(at) {
            start if start > self.at + skip => start,
            _ => doc.snap_end(at),
        }
    }

    fn line_start(&self) -> usize {
        self.text[..self.at].rfind('\n').map_or(0, |i| i + 1)
    }

    fn line_end(&self) -> usize {
        self.text[self.at..].find('\n').map_or(self.text.len(), |i| self.at + i)
    }

    fn delete(&mut self, r: Range<usize>) {
        self.at = r.start;
        self.text.replace_range(r, "");
    }

    /// Routes a key. Esc cancels only from normal mode, or in a plain box; enter
    /// submits, and in a multi-line box ctrl+j and alt+enter add a line.
    pub fn key(&mut self, k: KeyEvent) -> Edit {
        let inserting = self.mode() == Some(Mode::Insert);
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let alt = k.modifiers.contains(KeyModifiers::ALT);
        let enter = k.code == KeyCode::Enter || ctrl && k.code == KeyCode::Char('m');
        let newline = enter && alt || ctrl && k.code == KeyCode::Char('j');
        let submits = match self.vim {
            None => enter,
            Some(_) if self.line => enter || newline,
            // An unfinished command such as `r` takes the key.
            Some(_) => enter && !newline && self.pending().is_empty(),
        };
        if submits {
            return Edit::Submit;
        }
        match self.with_vim(|vim, port| vim.key(port, vim_key(&k))) {
            None => match self.plain_key(k) {
                Edit::Clipboard => Edit::Typed,
                edit => edit,
            },
            Some(Act::Done) => Edit::Typed,
            Some(Act::Leave) => Edit::Cancel,
            Some(Act::Clipboard(how)) => Edit::Put(how),
            Some(Act::Host) if inserting => {
                let edit = self.plain_key(k);
                self.at = self.doc().snap_end(self.at);
                edit
            }
            Some(Act::Host) => match vim_key(&k) {
                Key::Ctrl('d') => Edit::Submit,
                Key::Ctrl('v') => Edit::Clipboard,
                _ => Edit::Typed,
            },
        }
    }

    fn plain_key(&mut self, k: KeyEvent) -> Edit {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let alt = k.modifiers.contains(KeyModifiers::ALT);
        match (k.code, ctrl, alt) {
            (KeyCode::Char('d'), true, _) if self.vim.is_some() => return Edit::Submit,
            (KeyCode::Esc, ..) => return Edit::Cancel,
            (KeyCode::Char('v'), true, _) => return Edit::Clipboard,
            (KeyCode::Enter, ..) | (KeyCode::Char('m' | 'j'), true, _) if self.takes_files() => {
                self.insert("\n");
            }
            (KeyCode::Tab, ..) if self.vim.is_some() => self.insert("    "),
            (KeyCode::Backspace, false, false) | (KeyCode::Char('h'), true, _) => self.backspace(),
            (KeyCode::Backspace, ..) | (KeyCode::Char('w'), true, _) => {
                self.delete(self.word_before()..self.at);
            }
            (KeyCode::Delete, false, false) => self.delete(self.at..self.after()),
            (KeyCode::Delete, ..) | (KeyCode::Char('d'), false, true) => {
                self.delete(self.at..self.word_after());
            }
            (KeyCode::Char('k'), true, _) => {
                let end = match self.line_end() {
                    e if e == self.at => self.after(),
                    e => e,
                };
                self.delete(self.at..end);
            }
            (KeyCode::Char('u'), true, _) if self.vim.is_none() => self.delete(0..self.at),
            (KeyCode::Char('u'), true, _) => {
                let start = match self.line_start() {
                    s if s == self.at => self.before(),
                    s => s,
                };
                self.delete(start..self.at);
            }
            (KeyCode::Left, false, false) | (KeyCode::Char('b'), true, _) => {
                self.at = self.before();
            }
            (KeyCode::Right, false, false) | (KeyCode::Char('f'), true, _) => {
                self.at = self.after();
            }
            (KeyCode::Left, ..) | (KeyCode::Char('b'), false, true) => self.at = self.word_before(),
            (KeyCode::Right, ..) | (KeyCode::Char('f'), false, true) => {
                self.at = self.word_after();
            }
            (KeyCode::Up, ..) | (KeyCode::Char('p'), true, _) => self.move_row(false),
            (KeyCode::Down, ..) | (KeyCode::Char('n'), true, _) => self.move_row(true),
            (KeyCode::Home, true, _) | (KeyCode::Char('<'), false, true) => self.at = 0,
            (KeyCode::End, true, _) | (KeyCode::Char('>'), false, true) => {
                self.at = self.text.len();
            }
            (KeyCode::Home, ..) | (KeyCode::Char('a'), true, _) => self.at = self.line_start(),
            (KeyCode::End, ..) | (KeyCode::Char('e'), true, _) => self.at = self.line_end(),
            (KeyCode::Char(c), false, false) => self.insert(c.encode_utf8(&mut [0; 4])),
            _ => {}
        }
        Edit::Typed
    }

    fn move_row(&mut self, down: bool) {
        let rows = self.rows(self.width.get());
        let y = self.cursor_row(&rows);
        let to = if down { y + 1 } else { y.wrapping_sub(1) };
        let Some(r) = rows.get(to) else {
            self.at = if down { self.text.len() } else { 0 };
            return;
        };
        let col = cells(&self.text[rows[y].start..self.at]);
        let kept = head(&self.text[r.clone()], col).len();
        // The end of a soft-wrapped row is the start of the next one.
        let soft = rows.get(to + 1).is_some_and(|n| n.start == r.end);
        self.at = r.start + kept;
        if soft && self.at == r.end {
            self.at = self.before().max(r.start);
        }
        if self.vim.is_some() {
            let doc = self.doc();
            let start = doc.snap(self.at);
            // Down onto the rest of a wrapped chip goes past it.
            self.at = if down && start < r.start {
                doc.snap_end(self.at)
            } else {
                start
            };
        }
    }

    /// The text's rows at width `w`, breaking after spaces where it can.
    fn rows(&self, w: usize) -> Vec<Range<usize>> {
        let width = w.max(1);
        let mut out = Vec::new();
        let mut start = 0;
        for line in self.text.split('\n') {
            let end = start + line.len();
            let mut from = start;
            loop {
                let rest = &self.text[from..end];
                let mut n = head(rest, width).len();
                if n == rest.len() {
                    break;
                }
                if n == 0 {
                    n = rest.graphemes(true).next().map_or(rest.len(), str::len);
                }
                let fitted = &rest[..n];
                // Spaces at the break hang past the edge.
                let hang = rest[n..].len() - rest[n..].trim_start_matches(' ').len();
                let cut = if hang > 0 {
                    n + hang
                } else {
                    fitted.rfind(' ').map_or(n, |i| i + 1)
                };
                out.push(from..from + cut);
                from += cut;
                if from == end {
                    break;
                }
            }
            out.push(from..end);
            // The cursor needs a cell after a full last row.
            if cells(&self.text[from..end]) >= width {
                out.push(end..end);
            }
            start = end + 1;
        }
        out
    }

    fn cursor_row(&self, rows: &[Range<usize>]) -> usize {
        rows.iter().rposition(|r| r.start <= self.at).unwrap_or(0)
    }

    /// The text wrapped at `w` columns, in as many rows as it takes and at most
    /// `h`, scrolled so the cursor's row shows.
    pub fn view(&self, w: usize, h: usize) -> Vec<Line<'static>> {
        self.width.set(w);
        let rows = self.rows(w);
        let h = h.clamp(1, rows.len());
        let y = self.cursor_row(&rows);
        let top = self.top.get().min(y).max((y + 1).saturating_sub(h));
        let top = top.min(rows.len() - h);
        self.top.set(top);
        let marks = self.marks();
        (top..top + h)
            .map(|i| Line::from(self.marked_row(&rows[i], i == y, &marks, w.max(1))))
            .collect()
    }

    /// The text on one row of `w` columns around the cursor, a line break as `⏎`.
    pub fn view_line(&self, w: usize) -> Line<'static> {
        let shown = |s: &str| s.replace('\n', "⏎");
        let (left, right) = self.text.split_at(self.at);
        let left = shown(left);
        let mut start = left.len();
        let mut used = 1;
        for (i, g) in left.grapheme_indices(true).rev() {
            used += cells(g);
            if used > w {
                break;
            }
            start = i;
        }
        let left = &left[start..];
        let mut out = vec![span(left, PLAIN)];
        match right.graphemes(true).next() {
            None => out.push(Span::styled("█", Style::new().fg(Color::Gray))),
            Some(under) => {
                let under = shown(under);
                let rest = shown(&right[right.graphemes(true).next().map_or(0, str::len)..]);
                let room = w.saturating_sub(cells(left) + cells(&under));
                out.push(span(&under, CURSOR));
                out.push(span(head(&rest, room), PLAIN));
            }
        }
        Line::from(out)
    }

    /// The cell under the cursor, and the selection.
    fn marks(&self) -> [Range<usize>; 2] {
        let doc = self.doc();
        let end = if doc.at_end(self.at) {
            self.at
        } else {
            doc.next(self.at)
        };
        let vim = self.vim.as_ref();
        let picked = vim.and_then(|e| e.vim.selection(&doc, self.at));
        [self.at..end, picked.unwrap_or(0..0)]
    }

    /// The row `r` of the text with the cursor, when it is `here`, and the selection painted.
    fn marked_row(
        &self,
        r: &Range<usize>,
        here: bool,
        [cursor, picked]: &[Range<usize>; 2],
        room: usize,
    ) -> Vec<Span<'static>> {
        let mut cuts =
            [r.start, r.end, cursor.start, cursor.end, picked.start, picked.end].map(|i| i.clamp(r.start, r.end));
        cuts.sort_unstable();
        let ends = r.end == self.text.len() || self.text[r.end..].starts_with('\n');
        let mut left = room;
        let mut out = Vec::new();
        for c in cuts.windows(2).filter(|c| c[0] < c[1]) {
            let on = cursor.contains(&c[0]);
            // Blanks past the edge must leave the cursor a cell.
            let spare = usize::from(here && c[1] <= cursor.start);
            let mut part = head(&self.text[c[0]..c[1]], left.saturating_sub(spare));
            if on && part.is_empty() {
                part = self.text[c[0]..c[1]].graphemes(true).next().unwrap_or(" ");
            }
            left = left.saturating_sub(cells(part));
            let style = match on {
                true => CURSOR,
                false if picked.contains(&c[0]) => SELECTED,
                false => PLAIN,
            };
            out.push(span(part, style));
        }
        // A line's end shows as a cell where the cursor or a selected break is.
        if here && ends && cursor.is_empty() {
            out.push(Span::styled(" ", CURSOR));
        } else if ends && left > 0 && !picked.is_empty() && picked.contains(&r.end) {
            out.push(Span::styled(" ", SELECTED));
        }
        out
    }
}

#[cfg(test)]
#[path = "textbox_tests.rs"]
mod tests;
