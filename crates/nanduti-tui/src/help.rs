//! The `?` help: a box of key rows over the screen, which stays as it was.

use std::time::{Duration, Instant};

use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Padding, Paragraph};

use crate::app::{App, Mode};
use crate::view::{HELP, chunks};

const ABOUT: &str = "Your agent sessions by group, with the selected one's screen beside them.";
/// The box is never narrower than this while the window allows it.
const WIDE: u16 = 60;
const TALL: u16 = 10;
/// The columns the title needs.
const TITLED: u16 = 8;
/// How long a box closed from under the user still takes its keys.
pub const UNSEEN: Duration = Duration::from_secs(1);
/// The longest gap between presses of the key that closed the box while it counts as
/// held: more than any keyboard's initial delay.
const HELD: Duration = Duration::from_millis(700);
/// The same for a key held through a close by itself, once `UNSEEN` is over, and
/// between the wheel events of a coasting trackpad.
const REPEAT: Duration = Duration::from_millis(200);
const WHEEL: isize = 3;

/// A box that has just gone, and the key that may still be held down for it.
#[derive(Clone, Copy)]
pub struct Shut {
    /// When it closed by itself; none when a key closed it.
    unseen: Option<Instant>,
    /// The last press taken for the box, and when.
    key: Option<(KeyCode, Instant)>,
    /// A key close, or the last wheel event taken since.
    wheel: Option<Instant>,
}

impl Shut {
    pub fn by_itself(now: Instant) -> Shut {
        Shut {
            unseen: Some(now),
            key: None,
            wheel: None,
        }
    }

    fn by_key(code: KeyCode, now: Instant) -> Shut {
        Shut {
            unseen: None,
            key: Some((code, now)),
            wheel: Some(now),
        }
    }

    fn still_unseen(&self, now: Instant) -> bool {
        self.unseen.is_some_and(|at| now.duration_since(at) < UNSEEN)
    }
}

fn place(area: Rect) -> Rect {
    let part = |n: u16| u16::try_from(u32::from(n) * 4 / 5).unwrap_or(n);
    let least = area.width.saturating_sub(2).clamp(TITLED, WIDE);
    let width = part(area.width).max(least).min(area.width);
    let height = part(area.height).max(area.height.min(TALL)).min(area.height);
    Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    }
}

fn cells(s: &str) -> usize {
    Span::raw(s).width()
}

/// `text` in rows of at most `width` columns, broken between words where one fits.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for word in text.split(' ') {
        match out.last_mut() {
            Some(row) if cells(row) + 1 + cells(word) <= width => {
                row.push(' ');
                row.push_str(word);
            }
            _ => out.extend(chunks(word, width.max(1))),
        }
    }
    out
}

/// The short line and one row per key, wrapped to `width` columns.
fn lines(width: usize) -> Vec<Line<'static>> {
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let blue = Style::default().fg(Color::Blue);
    let keys = HELP.iter().filter(|(_, what)| !what.is_empty());
    let col = keys.map(|(k, _)| cells(k)).max().unwrap_or(0) + 2;
    let beside = width >= col + 18;
    let indent = if beside { col } else { 2 };
    let mut out: Vec<Line> = wrap(ABOUT, width).into_iter().map(Line::from).collect();
    out.push(Line::default());
    for (key, what) in HELP {
        if what.is_empty() {
            out.push(Line::default());
            out.extend(wrap(key, width).into_iter().map(|l| Line::styled(l, bold)));
            continue;
        }
        let mut words = wrap(what, width.saturating_sub(indent)).into_iter();
        if beside {
            let pad = " ".repeat(col - cells(key));
            out.push(Line::from(vec![
                Span::styled(*key, blue),
                Span::raw(pad),
                Span::raw(words.next().unwrap_or_default()),
            ]));
        } else {
            out.extend(wrap(key, width).into_iter().map(|l| Line::styled(l, blue)));
        }
        out.extend(words.map(|l| Line::from(format!("{}{l}", " ".repeat(indent)))));
    }
    out
}

/// A wide glyph just left of the box would hide its border.
fn split_wide(f: &mut Frame, r: Rect) {
    let buf = f.buffer_mut();
    let Some(x) = r.x.checked_sub(1) else { return };
    for y in r.top()..r.bottom() {
        if let Some(cell) = buf.cell_mut((x, y))
            && cells(cell.symbol()) > 1
        {
            cell.set_symbol(" ");
        }
    }
}

/// Draws the box; returns the furthest it scrolls and the rows it shows at once.
pub fn draw(f: &mut Frame, top: usize) -> (usize, usize) {
    let r = place(f.area());
    let pad = u16::from(r.width >= 8);
    let mut body = lines(usize::from(r.width.saturating_sub(2 + 2 * pad)));
    let shown = usize::from(r.height.saturating_sub(2));
    let max = body.len().saturating_sub(shown);
    let at = top.min(max);
    let count = |arrow: &str, n: usize| match n {
        0 => String::new(),
        n => format!(" {arrow} {n} more "),
    };
    let hint = if max > 0 {
        " esc close · ↑↓ scroll "
    } else {
        " esc close "
    };
    let room = usize::from(r.width.saturating_sub(4));
    let dim = Style::default().fg(Color::DarkGray);
    let right = |left: &str, text: String| {
        let fits = cells(left) + cells(&text) <= room;
        Line::styled(if fits { text } else { String::new() }, dim).right_aligned()
    };
    let title = " keys ";
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Blue))
        .padding(Padding::horizontal(pad))
        .title_top(title)
        .title_top(right(title, count("↑", at)))
        .title_bottom(hint)
        .title_bottom(right(hint, count("↓", max - at)));
    split_wide(f, r);
    f.render_widget(Clear, r);
    let inner = block.inner(r);
    f.render_widget(block, r);
    let end = body.len().min(at + shown);
    let rows: Vec<Line> = body.drain(at..end).collect();
    f.render_widget(Paragraph::new(rows), inner);
    (max, shown)
}

fn box_key(code: KeyCode) -> bool {
    matches!(
        code,
        KeyCode::Esc
            | KeyCode::Up
            | KeyCode::Down
            | KeyCode::PageUp
            | KeyCode::PageDown
            | KeyCode::Char('q' | '?' | 'j' | 'k' | ' ')
    )
}

impl App {
    /// The only keys that act while the box is up.
    pub(crate) fn help_key(&mut self, k: KeyEvent, top: usize) -> Mode {
        if !(k.modifiers - KeyModifiers::SHIFT).is_empty() {
            return Mode::Help { top };
        }
        let (max, shown) = self.help_room.get();
        let at = top.min(max);
        let page = shown.max(1);
        let top = match k.code {
            KeyCode::Esc | KeyCode::Char('q' | '?') => {
                self.help_shut = Some(Shut::by_key(k.code, (self.mono)()));
                return Mode::List;
            }
            KeyCode::Up | KeyCode::Char('k') => at.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => (at + 1).min(max),
            KeyCode::PageUp => at.saturating_sub(page),
            KeyCode::PageDown | KeyCode::Char(' ') => (at + page).min(max),
            _ => at,
        };
        Mode::Help { top }
    }

    pub(crate) fn help_wheel(&mut self, down: bool) {
        let max = self.help_room.get().0;
        if let Mode::Help { top } = &mut self.mode {
            let by = if down { WHEEL } else { -WHEEL };
            *top = (*top).min(max).saturating_add_signed(by).min(max);
        }
    }

    /// Whether a key was for a box that has just gone: it must not act on the
    /// screen under it.
    pub(crate) fn meant_for_help(&mut self, k: KeyEvent) -> bool {
        let Some(mut shut) = self.help_shut.take() else {
            return false;
        };
        let now = (self.mono)();
        let unseen = shut.still_unseen(now);
        if !(k.modifiers - KeyModifiers::SHIFT).is_empty() {
            self.help_shut = unseen.then_some(shut);
            return false;
        }
        let wait = if shut.unseen.is_some() { REPEAT } else { HELD };
        let held = shut
            .key
            .is_some_and(|(code, at)| code == k.code && now.duration_since(at) < wait);
        if !held && !(unseen && box_key(k.code)) {
            self.help_shut = unseen.then_some(shut);
            return false;
        }
        shut.key = Some((k.code, now));
        self.help_shut = Some(shut);
        true
    }

    /// Whether the wheel was for a box that has gone: one that closed by itself,
    /// or a trackpad still coasting after a key closed it.
    pub(crate) fn wheel_for_help(&mut self) -> bool {
        let now = (self.mono)();
        let Some(shut) = self.help_shut.as_mut() else {
            return false;
        };
        let coasting = shut.wheel.is_some_and(|at| now.duration_since(at) < REPEAT);
        if coasting {
            shut.wheel = Some(now);
        }
        coasting || shut.still_unseen(now)
    }
}

#[cfg(test)]
#[path = "help_tests.rs"]
mod tests;
