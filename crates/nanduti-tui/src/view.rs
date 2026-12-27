//! Drawing.

use nanduti_vim::Mode as Vim;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph};
use serde_json::Value;

use crate::app::{App, Field, Mode, Purpose, now_ns};
use crate::model::{self, Row, Session};

pub const HELP: &[(&str, &str)] = &[
    ("↑/k ↓/j", "move"),
    ("enter / A", "attach, wakes zzz (ctrl+q detaches) · fold a group"),
    ("→/l ←/h", "step into / out of a group"),
    ("K J / shift+↑↓", "reorder"),
    ("n", "new session (prompt & options in $EDITOR)"),
    ("T", "new terminal"),
    ("g", "new group"),
    ("G", "set a group's default tool"),
    ("f", "fork the conversation"),
    ("space", "quick prompt"),
    ("ctrl+r", "review the diff in nvim, comments go to the agent"),
    ("y", "copy menu"),
    (".", "mark idle"),
    ("r", "rename"),
    ("m", "move to group"),
    ("o", "open $EDITOR in the directory"),
    ("R", "restart with a fresh conversation"),
    (
        "S",
        "switch CLI, account profile, model, or approval mode (editor lists options)",
    ),
    ("x / X", "kill / kill all in group"),
    ("v / V", "revive / revive all in group"),
    ("a", "archive"),
    ("c", "cancel a pending end of turn"),
    ("d", "delete"),
    ("/", "search"),
    ("w", "filter: all, needs you, working"),
    ("t", "archived sessions (u restore, d delete)"),
    ("e", "show or hide empty groups"),
    ("F", "fold or unfold all"),
    ("ctrl+] < >", "resize the preview (or drag the divider)"),
    ("5j 12k", "a count repeats j, k and the arrows"),
    ("s", "settings"),
    ("M", "messages"),
    ("u", "resource monitor: cpu, memory, swap, agents"),
    ("?", "help"),
    ("q", "quit"),
    ("in a text field", ""),
    ("enter", "send or save, in every mode"),
    ("ctrl+j", "a new line in the quick prompt (or alt+enter)"),
    ("esc", "normal mode, vim's keys · again: leave the field"),
    ("i a v u ctrl+r", "insert · select · undo, redo"),
    ("ctrl+v", "paste; the quick prompt takes images and files"),
    ("space y  \"+p", "copy to, put from the system clipboard"),
    ("ctrl+g", "the text in $VISUAL or $EDITOR"),
    ("ctrl+c", "normal mode · again: quit nanduti"),
];

fn glyph(s: &Session) -> (&'static str, Color) {
    if s.terminal {
        return if s.running {
            ("▸", Color::Cyan)
        } else {
            ("▹", Color::DarkGray)
        };
    }
    match s.status.as_str() {
        "working" | "submitted" => ("●", Color::Yellow),
        "starting" => ("◌", Color::Yellow),
        "waiting" => ("◆", Color::Red),
        "errored" => ("✖", Color::Red),
        "finished" if !s.acked => ("✔", Color::Green),
        "finished" | "idle" => ("○", Color::Gray),
        _ => ("✖", Color::DarkGray),
    }
}

fn row_item<'a>(app: &'a App, row: &'a Row, now: i64) -> ListItem<'a> {
    match row {
        Row::Group {
            path,
            depth,
            count,
            folded,
        } => {
            let name = path.rsplit('/').next().unwrap_or(path);
            ListItem::new(Line::from(vec![
                Span::raw("  ".repeat(*depth)),
                Span::styled(if *folded { "▸ " } else { "▾ " }, Style::default().fg(Color::Blue)),
                Span::styled(
                    name.to_string(),
                    Style::default().fg(Color::Blue).add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!(" ({count})"), Style::default().fg(Color::DarkGray)),
            ]))
        }
        Row::Session { id, depth } => {
            let Some(s) = app.snap.session(id) else {
                return ListItem::new("");
            };
            let (g, color) = glyph(s);
            let mut spans = vec![
                Span::raw("  ".repeat(*depth)),
                Span::styled(format!("{g} "), Style::default().fg(color)),
                Span::raw(s.name.clone()),
            ];
            if s.sleeping {
                // Before the name, which can fill the row.
                spans.insert(2, Span::styled("zzz ", Style::default().fg(Color::Blue)));
            }
            if s.permission_pending {
                spans = vec![
                    Span::styled(
                        "PERM! ",
                        Style::default().fg(Color::LightRed).add_modifier(Modifier::BOLD),
                    ),
                    Span::raw("  ".repeat(*depth)),
                    Span::raw(s.name.clone()),
                ];
            }
            if !s.terminal && s.tool != "claude" {
                spans.push(Span::styled(
                    format!(" {}", s.tool),
                    Style::default().fg(Color::DarkGray),
                ));
            }
            if s.queued > 0 {
                spans.push(Span::styled(
                    format!(" ✉{}", s.queued),
                    Style::default().fg(Color::Magenta),
                ));
            }
            if !s.after_turn.is_empty() {
                spans.push(Span::styled(
                    format!(" ⏏{}", s.after_turn),
                    Style::default().fg(Color::Magenta),
                ));
            }
            let age = model::age(s.last_status_at, now);
            if !age.is_empty() && !s.terminal {
                spans.push(Span::styled(format!(" {age}"), Style::default().fg(Color::DarkGray)));
            }
            ListItem::new(Line::from(spans))
        }
    }
}

fn needs_you_span(count: usize) -> Option<Span<'static>> {
    (count > 0).then(|| Span::styled(format!("{count} need you"), Style::default().fg(Color::Red)))
}

fn header(app: &App) -> Line<'static> {
    let agents = app.snap.sessions.iter().filter(|s| !s.terminal).count();
    let working = app
        .snap
        .sessions
        .iter()
        .filter(|s| !s.permission_pending && matches!(s.status.as_str(), "working" | "submitted"))
        .count();
    let attention = app.snap.sessions.iter().filter(|s| model::needs_attention(s)).count();
    let mut spans = vec![
        Span::styled(
            " nanduti ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Blue)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!(" {agents} sessions · {working} working")),
    ];
    if let Some(span) = needs_you_span(attention) {
        spans.push(Span::raw(" · "));
        spans.push(span);
    }
    spans.push(Span::raw(format!(" · {} archived", app.snap.archived_count)));
    if let Some(load) = app.stats["load1"].as_f64() {
        spans.push(Span::styled(
            format!(" · load {load:.2}/{}", app.stats["cpus"].as_i64().unwrap_or(0)),
            Style::default().fg(Color::DarkGray),
        ));
    }
    let gib = |v: &Value| v.as_f64().unwrap_or(0.0) / f64::from(1u32 << 30);
    if app.stats["mem_total"].as_f64().unwrap_or(0.0) > 0.0 {
        spans.push(Span::styled(
            format!(
                " · mem {:.1}/{:.0}G",
                gib(&app.stats["mem_used"]),
                gib(&app.stats["mem_total"])
            ),
            Style::default().fg(Color::DarkGray),
        ));
    }
    if app.filter != model::Filter::All || !app.search.is_empty() {
        spans.push(Span::styled(
            format!(
                " · showing {}{}",
                app.filter.label(),
                if app.search.is_empty() {
                    String::new()
                } else {
                    format!(" matching {:?}", app.search)
                }
            ),
            Style::default().fg(Color::Yellow),
        ));
    }
    Line::from(spans)
}

fn details(app: &App, s: &Session) -> Vec<Line<'static>> {
    let dim = Style::default().fg(Color::DarkGray);
    let mut l = vec![Line::from(vec![
        Span::styled(s.name.clone(), Style::default().add_modifier(Modifier::BOLD)),
        Span::styled(format!(" · {} · {}", s.tool, s.status), dim),
    ])];
    if s.sleeping {
        l.push(Line::from(Span::styled(
            "asleep, wakes on enter or message",
            Style::default().fg(Color::Blue),
        )));
    }
    let mut info = vec![s.directory.clone()];
    if !s.branch.is_empty() {
        info.push(format!("⎇ {}", s.branch));
    }
    if !s.model.is_empty() {
        info.push(s.model.clone());
    }
    if !s.environment.is_empty() {
        info.push(format!("env {}", s.environment));
    }
    if let Some(p) = app.stats["procs"].get(&s.id) {
        let mb = p["rss"].as_f64().unwrap_or(0.0) / f64::from(1u32 << 20);
        info.push(format!("{mb:.0}MB"));
    }
    l.push(Line::styled(info.join(" · "), dim));
    let prompt = if app.preview_prompt.is_empty() {
        &s.last_prompt
    } else {
        &app.preview_prompt
    };
    if !prompt.is_empty() {
        let first: String = prompt.lines().next().unwrap_or("").chars().take(200).collect();
        l.push(Line::styled(format!("› {first}"), Style::default().fg(Color::Cyan)));
    }
    l
}

/// The narrowest either side of the divider gets, in columns.
pub const MIN_PANE: u16 = 20;
/// `split` bounds, in thousandths of the width given to the preview.
pub const SPLIT_MIN: u16 = 100;
pub const SPLIT_MAX: u16 = 900;

pub fn clamp_split(split: u16) -> u16 {
    split.clamp(SPLIT_MIN, SPLIT_MAX)
}

/// Columns of the session list, its divider included, for a body `width`.
fn list_width(width: u16, split: u16) -> u16 {
    let raw = u32::from(width) * u32::from(1000 - clamp_split(split)) / 1000;
    let min = MIN_PANE.min(width / 2);
    u16::try_from(raw).unwrap_or(width).clamp(min, width - min)
}

fn regions(area: Rect, split: u16) -> [Rect; 5] {
    let [top, body, foot] =
        Layout::vertical([Constraint::Length(1), Constraint::Min(3), Constraint::Length(1)]).areas(area);
    let [left, right] =
        Layout::horizontal([Constraint::Length(list_width(body.width, split)), Constraint::Min(0)]).areas(body);
    [top, body, left, right, foot]
}

/// Whether a click at `col`, `row` grabs the divider, one column of slack each side.
pub fn on_divider(area: Rect, split: u16, col: u16, row: u16) -> bool {
    let [_, body, left, ..] = regions(area, split);
    left.width > 0 && (body.y..body.y + body.height).contains(&row) && col.abs_diff(left.x + left.width - 1) <= 1
}

/// The list row under a click at `col`, `row`, for a list of `len` one-line
/// rows scrolled to `offset` (the first row drawn).
pub fn row_at(area: Rect, split: u16, offset: usize, len: usize, col: u16, row: u16) -> Option<usize> {
    let [_, body, left, ..] = regions(area, split);
    let inside = col >= left.x && col < (left.x + left.width).saturating_sub(1);
    let line = usize::from(row.checked_sub(body.y)?);
    let height = usize::from(body.height);
    if !inside || line >= height {
        return None;
    }
    Some(offset + line).filter(|i| *i < len)
}

/// The split that puts the divider at `col`, clamped.
pub fn split_at(area: Rect, col: u16) -> u16 {
    let body = regions(area, SPLIT_MIN)[1];
    if body.width == 0 {
        return clamp_split(0);
    }
    let list = u32::from(col.saturating_sub(body.x).saturating_add(1).min(body.width));
    let w = u32::from(body.width);
    // Rounds the list share up, so list_width floors back to `list`.
    let share = (list * 1000).div_ceil(w);
    clamp_split(u16::try_from(1000 - share.min(1000)).unwrap_or(0))
}

/// The preview's columns and rows: the size new session panes open at.
pub fn preview_box(area: Rect, split: u16) -> (u16, u16) {
    let r = inset(regions(area, split)[3]);
    (r.width, r.height)
}

pub fn draw(f: &mut Frame, app: &App) {
    let [top, body, left, right, foot] = regions(f.area(), app.split);
    f.render_widget(Paragraph::new(header(app)), top);
    let now = now_ns();
    let items: Vec<ListItem> = app.rows.iter().map(|r| row_item(app, r, now)).collect();
    let empty = items.is_empty();
    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::RIGHT)
                .border_style(Style::default().fg(Color::DarkGray)),
        )
        .highlight_style(Style::default().bg(Color::Rgb(40, 44, 60)).add_modifier(Modifier::BOLD));
    let mut st = ListState::default()
        .with_selected((!empty).then_some(app.sel))
        .with_offset(app.list_offset.get());
    f.render_stateful_widget(list, left, &mut st);
    app.list_offset.set(st.offset());
    if empty {
        let msg = if app.search.is_empty() && app.filter == model::Filter::All {
            "no sessions yet: n starts one, g makes a group, ? lists the keys"
        } else {
            "nothing matches; esc clears the search and filter"
        };
        f.render_widget(
            Paragraph::new(msg).style(Style::default().fg(Color::DarkGray)),
            inset(left),
        );
    }
    draw_preview(f, app, right);
    let foot_text = match app.flash_text() {
        Some(m) => Line::styled(format!(" {m}"), Style::default().fg(Color::Yellow)),
        None => Line::styled(
            " enter attach · n new · space prompt · ctrl+r review · x kill · a archive · / search · ? help · q quit",
            Style::default().fg(Color::DarkGray),
        ),
    };
    f.render_widget(Paragraph::new(foot_text), foot);
    draw_mode(f, app, body, foot);
    if app.count > 0 {
        let n = Line::styled(format!("{} ", app.count), Style::default().fg(Color::Yellow));
        f.render_widget(Paragraph::new(n).right_aligned(), foot);
    }
}

fn inset(r: Rect) -> Rect {
    Rect {
        x: r.x + 1,
        y: r.y,
        width: r.width.saturating_sub(2),
        height: r.height,
    }
}

/// The rows of a pane that fit `rows`, trailing blank rows dropped: the
/// first ones when `top`, else the last ones.
fn preview_rows(text: &str, rows: usize, top: bool) -> Vec<&str> {
    let text: Vec<&str> = text.lines().collect();
    let end = text.iter().rposition(|l| !l.trim().is_empty()).map_or(0, |i| i + 1);
    let start = if top { 0 } else { end.saturating_sub(rows) };
    text[start..end.min(start + rows)].to_vec()
}

/// The preview's header and pane-text areas, for `area` already inset.
fn preview_split(area: Rect, head_lines: usize) -> [Rect; 2] {
    let h = u16::try_from(head_lines).unwrap_or(3) + 1;
    Layout::vertical([Constraint::Length(h), Constraint::Min(1)]).areas(area)
}

/// The selected session's pane-text area, in columns and rows; (0, 0) with none.
pub fn preview_text_box(frame: Rect, app: &App) -> (u16, u16) {
    let Some(s) = app.selected() else {
        return (0, 0);
    };
    let area = inset(regions(frame, app.split)[3]);
    let rest = preview_split(area, details(app, s).len())[1];
    (rest.width, rest.height)
}

/// The http(s) URL drawn under the cell `col`, `row` of the preview, if any.
pub fn preview_url(app: &App, frame: Rect, col: u16, row: u16) -> Option<String> {
    let area = inset(regions(frame, app.split)[3]);
    let s = app.selected()?;
    let head: Vec<String> = details(app, s)
        .iter()
        .map(|l| l.spans.iter().map(|sp| sp.content.as_ref()).collect())
        .collect();
    let [top, rest] = preview_split(area, head.len());
    let in_rect = |r: Rect| (r.x..r.x + r.width).contains(&col) && (r.y..r.y + r.height).contains(&row);
    if in_rect(top) {
        let rows: Vec<&str> = head.iter().map(String::as_str).collect();
        return url_at(&rows, usize::MAX, usize::from(row - top.y), usize::from(col - top.x));
    }
    if in_rect(rest) {
        let rows = preview_rows(&app.preview, usize::from(rest.height), app.preview_top);
        return url_at(
            &rows,
            usize::from(rest.width),
            usize::from(row - rest.y),
            usize::from(col - rest.x),
        );
    }
    None
}

/// The URL at cell `col` of `rows[line]`. A row drawn full `width` and
/// followed by text continues on the next row, so those join.
pub fn url_at(rows: &[&str], width: usize, line: usize, col: usize) -> Option<String> {
    if line >= rows.len() {
        return None;
    }
    let full = |i: usize| width > 0 && rows[i].chars().map(char_width).sum::<usize>() >= width;
    let mut first = line;
    while first > 0 && full(first - 1) && !rows[first - 1].ends_with(char::is_whitespace) {
        first -= 1;
    }
    let mut last = line;
    while last + 1 < rows.len() && full(last) && !rows[last].ends_with(char::is_whitespace) {
        last += 1;
    }
    let mut chars: Vec<char> = Vec::new();
    let mut at = None;
    for (i, r) in (first..=last).zip(&rows[first..=last]) {
        if i == line {
            let mut x = 0;
            for c in r.chars() {
                let w = char_width(c);
                if (x..x + w).contains(&col) {
                    at = Some(chars.len());
                }
                x += w;
                chars.push(c);
            }
        } else {
            chars.extend(r.chars());
        }
    }
    let at = at?;
    if chars[at].is_whitespace() {
        return None;
    }
    let from = chars[..at].iter().rposition(|c| c.is_whitespace()).map_or(0, |i| i + 1);
    let to = chars[at..]
        .iter()
        .position(|c| c.is_whitespace())
        .map_or(chars.len(), |i| at + i);
    let token: String = chars[from..to].iter().collect();
    let start = ["https://", "http://"]
        .iter()
        .filter_map(|p| token.find(p))
        .min()
        .filter(|s| token[*s..].len() > "http://".len())?;
    let url = trim_url(&token[start..]);
    let begin = from + token[..start].chars().count();
    (begin..begin + url.chars().count())
        .contains(&at)
        .then(|| url.to_string())
}

fn char_width(c: char) -> usize {
    Line::raw(c.to_string()).width()
}

/// Drop trailing punctuation a URL does not end in; a closing bracket stays
/// when the URL opens one.
fn trim_url(url: &str) -> &str {
    let mut end = url.len();
    while let Some(c) = url[..end].chars().next_back() {
        let open = match c {
            ')' => '(',
            ']' => '[',
            '}' => '{',
            '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '"' | '>' | '*' => '\0',
            _ => break,
        };
        let body = &url[..end - c.len_utf8()];
        if open != '\0' && body.matches(open).count() > body.matches(c).count() {
            break;
        }
        end -= c.len_utf8();
    }
    &url[..end]
}

fn draw_preview(f: &mut Frame, app: &App, area: Rect) {
    let area = inset(area);
    let Some(s) = app.selected() else {
        if let Some(Row::Group { path, count, .. }) = app.rows.get(app.sel) {
            let mut lines = vec![
                Line::styled(path.clone(), Style::default().add_modifier(Modifier::BOLD)),
                Line::raw(format!("{count} session(s)")),
            ];
            if let Some(g) = app.snap.groups.iter().find(|g| &g.path == path) {
                if !g.tool.is_empty() {
                    lines.push(Line::styled(
                        format!("tool: {}", g.tool),
                        Style::default().fg(Color::Cyan),
                    ));
                }
                if !g.directory.is_empty() {
                    lines.push(Line::styled(g.directory.clone(), Style::default().fg(Color::DarkGray)));
                }
            }
            f.render_widget(Paragraph::new(lines), area);
        }
        return;
    };
    let head = details(app, s);
    let [top, rest] = preview_split(area, head.len());
    f.render_widget(Paragraph::new(head), top);
    let body: Vec<Line> = preview_rows(&app.preview, usize::from(rest.height), app.preview_top)
        .iter()
        .map(|l| Line::raw((*l).to_string()))
        .collect();
    f.render_widget(Paragraph::new(body), rest);
}

fn popup(f: &mut Frame, area: Rect, w: u16, h: u16, title: &str) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    let r = Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - h) / 2,
        width: w,
        height: h,
    };
    f.render_widget(Clear, r);
    let b = Block::default()
        .borders(Borders::ALL)
        .title(format!(" {title} "))
        .border_style(Style::default().fg(Color::Blue));
    let inner = b.inner(r);
    f.render_widget(b, r);
    inner
}

fn picker(f: &mut Frame, area: Rect, title: &str, lines: Vec<ListItem>, sel: usize, hint: &str) {
    let inner = popup(
        f,
        area,
        area.width.saturating_sub(6),
        area.height.saturating_sub(2),
        title,
    );
    let [list_area, hint_area] = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(inner);
    let empty = lines.is_empty();
    let list =
        List::new(lines).highlight_style(Style::default().bg(Color::Rgb(40, 44, 60)).add_modifier(Modifier::BOLD));
    let mut st = ListState::default().with_selected((!empty).then_some(sel));
    f.render_stateful_widget(list, list_area, &mut st);
    f.render_widget(
        Paragraph::new(hint.to_string()).style(Style::default().fg(Color::DarkGray)),
        hint_area,
    );
}

/// `text` in rows of at most `width` columns, cut anywhere.
fn chunks(text: &str, width: usize) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut used = 0;
    for c in text.chars() {
        let w = Span::raw(c.to_string()).width();
        if used + w > width && used > 0 {
            out.push(String::new());
            used = 0;
        }
        used += w;
        if let Some(row) = out.last_mut() {
            row.push(c);
        }
    }
    out
}

fn mode_name(mode: Vim) -> &'static str {
    match mode {
        Vim::Insert => "-- INSERT --",
        Vim::Normal => "-- NORMAL --",
        Vim::Visual => "-- VISUAL --",
        Vim::VisualLine => "-- VISUAL LINE --",
    }
}

/// The keys the last row of a field names, as many as fit in `width`.
fn field_hint(purpose: &Purpose, mode: Vim, width: usize) -> String {
    let enter = format!("enter {}", purpose.verb());
    let keys: &[&str] = match mode {
        Vim::Insert if matches!(purpose, Purpose::Quick(_)) => {
            &[&enter, "esc normal", "ctrl+j new line", "ctrl+v paste", "ctrl+g editor"]
        }
        Vim::Insert => &[&enter, "esc normal", "ctrl+v paste", "ctrl+g editor"],
        Vim::Normal => &[&enter, "esc leave", "i insert", "v select", "ctrl+g editor"],
        Vim::Visual | Vim::VisualLine => &["y copy", "d cut", "esc normal", &enter],
    };
    let mut out = String::new();
    for key in keys {
        let more = if out.is_empty() {
            (*key).to_owned()
        } else {
            format!("{out} · {key}")
        };
        if Span::raw(&*more).width() > width {
            break;
        }
        out = more;
    }
    out
}

const FIELD_ROWS: usize = 12;
const NOTE_ROWS: usize = 4;

/// An open field, over the bottom rows of the screen: a rule naming what it is
/// about, why a key did nothing, the text, and the mode with its keys. A plain
/// field is the footer row alone.
fn draw_field(f: &mut Frame, field: &Field, area: Rect) {
    let name = match &field.purpose {
        Purpose::Setting(key) => key.as_str(),
        p => p.label(),
    };
    let blue = Style::default().fg(Color::Blue);
    let dim = Style::default().fg(Color::DarkGray);
    let width = usize::from(area.width);
    let label = Span::styled(format!(" {name}: "), blue);
    let mut rows: Vec<Line> = Vec::new();
    let notes: Vec<Line> = match field.note() {
        "" => Vec::new(),
        note => chunks(note, width.saturating_sub(2))
            .into_iter()
            .take(NOTE_ROWS)
            .map(|n| Line::styled(format!(" {n}"), Style::default().fg(Color::Yellow)))
            .collect(),
    };
    if let Some(mode) = field.text.mode() {
        // A label that leaves the text too little room gets its own row.
        let above = width < label.width() + 20;
        let indent = if above { 1 } else { label.width() };
        let target = &field.target;
        let title = if target.is_empty() {
            String::new()
        } else {
            format!(" {target} ")
        };
        let rule = width.saturating_sub(2 + Span::raw(&*title).width());
        rows.push(Line::from(vec![
            Span::styled("──", dim),
            Span::raw(title),
            Span::styled("─".repeat(rule), dim),
        ]));
        rows.extend(notes);
        if above {
            rows.push(Line::from(label.clone()));
        }
        // The text keeps its row on the smallest screen.
        let room = usize::from(area.height).saturating_sub(rows.len() + 1).max(1);
        let text = field.text.view(width.saturating_sub(indent + 1), room.min(FIELD_ROWS));
        for (i, mut line) in text.into_iter().enumerate() {
            let first = i == 0 && !above;
            let lead = if first {
                label.clone()
            } else {
                Span::raw(" ".repeat(indent))
            };
            line.spans.insert(0, lead);
            rows.push(line);
        }
        let state = format!(" {} {}", mode_name(mode), field.text.pending());
        let state = format!("{}  ", state.trim_end());
        let room = width.saturating_sub(Span::raw(&*state).width());
        let hint = field_hint(&field.purpose, mode, room);
        rows.push(Line::from(vec![Span::raw(state), Span::styled(hint, dim)]));
    } else {
        rows.extend(notes);
        let mut line = field.text.view_line(width.saturating_sub(label.width()));
        line.spans.insert(0, label);
        rows.push(line);
    }
    let shown = u16::try_from(rows.len()).unwrap_or(area.height).min(area.height);
    let cut = rows.len() - usize::from(shown);
    let at = Rect {
        y: area.y + area.height - shown,
        height: shown,
        ..area
    };
    f.render_widget(Clear, at);
    f.render_widget(Paragraph::new(rows.split_off(cut)), at);
}

fn draw_mode(f: &mut Frame, app: &App, body: Rect, foot: Rect) {
    match &app.mode {
        Mode::List => {}
        Mode::Input(field) => draw_field(f, field, f.area()),
        Mode::Confirm { prompt, .. } => {
            f.render_widget(Clear, foot);
            f.render_widget(
                Paragraph::new(Line::styled(
                    format!(" {prompt} (y/n)"),
                    Style::default().fg(Color::Red),
                )),
                foot,
            );
        }
        Mode::Copy => {
            let inner = popup(f, body, 34, 8, "copy");
            let lines: Vec<Line> = [
                ("i", "id"),
                ("n", "name"),
                ("d", "directory"),
                ("b", "branch"),
                ("c", "conversation id"),
                ("p", "last prompt"),
            ]
            .iter()
            .map(|(k, v)| {
                Line::from(vec![
                    Span::styled(format!(" {k} "), Style::default().fg(Color::Blue)),
                    Span::raw(*v),
                ])
            })
            .collect();
            f.render_widget(Paragraph::new(lines), inner);
        }
        Mode::Help { top } => {
            let h = u16::try_from(HELP.len()).unwrap_or(30) + 2;
            let title = if h > body.height {
                "keys · j k scroll · esc closes"
            } else {
                "keys"
            };
            let inner = popup(f, body, 70, h, title);
            app.help_rows.set(usize::from(inner.height));
            let lines: Vec<Line> = HELP
                .iter()
                .skip(*top)
                .map(|(k, v)| {
                    Line::from(vec![
                        Span::styled(format!(" {k:<16}"), Style::default().fg(Color::Blue)),
                        Span::raw(*v),
                    ])
                })
                .collect();
            f.render_widget(Paragraph::new(lines), inner);
        }
        Mode::Settings { rows, sel } => {
            let items: Vec<ListItem> = rows
                .iter()
                .map(|r| {
                    let v = r["value"].as_str().unwrap_or("");
                    ListItem::new(Line::from(vec![
                        Span::raw(format!(" {:<28}", r["key"].as_str().unwrap_or(""))),
                        Span::styled(v.to_string(), Style::default().fg(Color::Cyan)),
                    ]))
                })
                .collect();
            picker(f, body, "settings", items, *sel, " enter cycles or edits · esc back");
        }
        Mode::Messages { rows, sel } => {
            let items: Vec<ListItem> = rows
                .iter()
                .map(|r| {
                    let body: String = r["body"]
                        .as_str()
                        .unwrap_or("")
                        .replace('\n', " ")
                        .chars()
                        .take(160)
                        .collect();
                    let state = r["state"].as_str().unwrap_or("");
                    let color = match state {
                        "queued" => Color::Yellow,
                        "dropped" | "unsubmitted" => Color::Red,
                        _ => Color::DarkGray,
                    };
                    ListItem::new(Line::from(vec![
                        Span::styled(format!(" #{:<5} {:<9} ", r["id"], state), Style::default().fg(color)),
                        Span::raw(format!(
                            "{} → {}: ",
                            r["from"].as_str().unwrap_or(""),
                            r["session_name"].as_str().unwrap_or("")
                        )),
                        Span::styled(body, Style::default().fg(Color::Gray)),
                    ]))
                })
                .collect();
            picker(f, body, "messages", items, *sel, " esc back");
        }
        Mode::Monitor => {
            let w = body.width.min(86);
            let lines = app.monitor.lines(&app.snap, w.saturating_sub(2));
            let h = u16::try_from(lines.len()).unwrap_or(20) + 3;
            let inner = popup(f, body, w, h, "monitor · esc closes");
            f.render_widget(Paragraph::new(lines), inner);
        }
        Mode::Archived { rows, sel, .. } => {
            let now = now_ns();
            let items: Vec<ListItem> = rows
                .iter()
                .map(|s| {
                    ListItem::new(Line::from(vec![
                        Span::raw(format!(" {:<32}", s.name)),
                        Span::styled(
                            format!(
                                "{:<20} {}",
                                if s.group.is_empty() { "-" } else { &s.group },
                                model::age(s.last_status_at, now)
                            ),
                            Style::default().fg(Color::DarkGray),
                        ),
                    ]))
                })
                .collect();
            picker(
                f,
                body,
                &format!("archived ({})", app.snap.archived_count),
                items,
                *sel,
                " u restore · d delete · esc back",
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use ratatui::crossterm::event::{KeyCode, KeyEvent};

    use super::*;

    const AREA: Rect = Rect {
        x: 0,
        y: 0,
        width: 200,
        height: 50,
    };

    fn divider(area: Rect, split: u16) -> u16 {
        let left = regions(area, split)[2];
        left.x + left.width - 1
    }

    #[test]
    fn header_hides_needs_you_at_zero() {
        assert!(needs_you_span(0).is_none());
        assert_eq!(
            needs_you_span(2).map(|s| s.content.into_owned()).as_deref(),
            Some("2 need you")
        );
    }

    fn screen(app: &App, w: u16, h: u16) -> Vec<String> {
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).expect("terminal");
        term.draw(|f| draw(f, app)).expect("draw");
        let cells = term.backend().buffer().content();
        cells
            .chunks(usize::from(w))
            .map(|row| {
                row.iter()
                    .map(ratatui::buffer::Cell::symbol)
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect()
    }

    fn app() -> App {
        App::new(nanduti_core::paths::Paths {
            home: std::env::temp_dir().join("nanduti-view-none"),
            socket_name: "nanduti-test".into(),
        })
    }

    fn press(app: &mut App, keys: &str) {
        for c in keys.chars() {
            let code = if c == '\x1b' { KeyCode::Esc } else { KeyCode::Char(c) };
            app.key(KeyEvent::from(code));
        }
    }

    #[test]
    fn a_field_shows_its_text_and_mode_on_any_screen() {
        let mut app = app();
        press(&mut app, "g");
        press(&mut app, "some words to wrap ending in last");
        let rows = screen(&app, 100, 20);
        assert_eq!(rows[18], " new group path: some words to wrap ending in last");
        assert!(
            rows[19].starts_with(" -- INSERT --  enter create · esc normal · ctrl+v paste"),
            "{}",
            rows[19]
        );
        press(&mut app, "\x1b2");
        assert!(screen(&app, 100, 20)[19].starts_with(" -- NORMAL -- 2  enter create"));
        press(&mut app, "\x1b\x1b");
        assert!(screen(&app, 100, 20)[17].contains("esc again drops the change"));
        for (w, h) in (4..90).step_by(5).flat_map(|w| (3..12).map(move |h| (w, h))) {
            let rows = screen(&app, w, h);
            assert!(rows[usize::from(h) - 1].contains("--"), "{w}x{h} {rows:?}");
            let text = &rows[usize::from(h) - 2];
            assert!(w < 12 || text.ends_with("last"), "{w}x{h} {rows:?}");
        }
    }

    #[test]
    fn the_hint_names_whole_keys_and_the_way_out_first() {
        let quick = Purpose::Quick("s".into());
        for (width, want) in [
            (
                80,
                "enter send · esc normal · ctrl+j new line · ctrl+v paste · ctrl+g editor",
            ),
            (65, "enter send · esc normal · ctrl+j new line · ctrl+v paste"),
            (35, "enter send · esc normal"),
            (5, ""),
        ] {
            assert_eq!(field_hint(&quick, Vim::Insert, width), want);
        }
        assert!(
            HELP.iter().all(|(k, _)| k.chars().count() < 16),
            "a key runs into its text"
        );
    }

    #[test]
    fn help_scrolls_where_it_does_not_fit() {
        let mut app = app();
        press(&mut app, "?");
        let last = HELP[HELP.len() - 1].1;
        let shows = |app: &App| screen(app, 90, 20).iter().any(|r| r.contains(last));
        assert!(!shows(&app));
        for _ in 0..HELP.len() {
            press(&mut app, "j");
        }
        assert!(shows(&app));
        press(&mut app, "x");
        assert!(
            !screen(&app, 90, 20).iter().any(|r| r.contains("scroll")),
            "any other key closes"
        );
    }

    #[test]
    fn the_preview_header_shows_no_session_id() {
        let mut app = app();
        app.snap.sessions.push(crate::model::Session {
            id: "18ee0246".into(),
            name: "alpha".into(),
            tool: "claude".into(),
            status: "starting".into(),
            ..Default::default()
        });
        app.rows = vec![Row::Session {
            id: "18ee0246".into(),
            depth: 0,
        }];
        let rows = screen(&app, 100, 20).join("\n");
        assert!(rows.contains("alpha · claude · starting"), "{rows}");
        assert!(!rows.contains("18ee0246"), "{rows}");
    }

    #[test]
    fn divider_hit_test() {
        let col = divider(AREA, 450);
        assert_eq!(col, 109);
        assert!(on_divider(AREA, 450, col, 10));
        assert!(on_divider(AREA, 450, col - 1, 10));
        assert!(on_divider(AREA, 450, col + 1, 10));
        assert!(!on_divider(AREA, 450, col + 2, 10));
        assert!(!on_divider(AREA, 450, col - 2, 10));
        assert!(!on_divider(AREA, 450, col, 0), "the header row is not the divider");
        assert!(!on_divider(AREA, 450, col, 49), "the footer row is not the divider");
    }

    #[test]
    fn row_hit_test_follows_scroll_and_width() {
        // body is rows 1..=48: 48 lines
        assert_eq!(row_at(AREA, 450, 0, 100, 5, 1), Some(0));
        assert_eq!(row_at(AREA, 450, 0, 100, 5, 48), Some(47));
        assert_eq!(row_at(AREA, 450, 1, 100, 5, 1), Some(1), "scrolled by one");
        assert_eq!(row_at(AREA, 450, 52, 100, 5, 48), Some(99), "scrolled to the end");
        assert_eq!(row_at(AREA, 450, 52, 100, 5, 1), Some(52));
        assert_eq!(row_at(AREA, 450, 0, 3, 5, 5), None, "below the last row");
        assert_eq!(row_at(AREA, 450, 0, 3, 5, 3), Some(2));
        assert_eq!(row_at(AREA, 450, 0, 100, 5, 0), None, "header");
        assert_eq!(row_at(AREA, 450, 0, 100, 5, 49), None, "footer");
        for split in [SPLIT_MIN, 450, SPLIT_MAX] {
            let div = divider(AREA, split);
            assert_eq!(row_at(AREA, split, 0, 100, div - 1, 5), Some(4), "split {split}");
            assert_eq!(row_at(AREA, split, 0, 100, 0, 5), Some(4));
            assert_eq!(row_at(AREA, split, 0, 100, div, 5), None, "the border column");
            assert_eq!(row_at(AREA, split, 0, 100, div + 1, 5), None, "the preview");
        }
        let short = Rect { height: 10, ..AREA };
        assert_eq!(row_at(short, 450, 13, 100, 5, 1), Some(13), "8-line body");
        assert_eq!(row_at(short, 450, 13, 100, 5, 8), Some(20));
        assert_eq!(row_at(Rect { width: 0, ..AREA }, 450, 0, 5, 0, 5), None);
    }

    #[test]
    fn url_hit_test() {
        let rows = ["see https://a.example/x?y=1, then", "(http://b.example/p)."];
        let at = |line, col| url_at(&rows, 40, line, col);
        assert_eq!(at(0, 4).as_deref(), Some("https://a.example/x?y=1"), "start");
        assert_eq!(at(0, 12).as_deref(), Some("https://a.example/x?y=1"), "middle");
        assert_eq!(at(0, 26).as_deref(), Some("https://a.example/x?y=1"), "end");
        assert_eq!(at(0, 27), None, "the trailing comma");
        assert_eq!(at(0, 3), None, "the space before");
        assert_eq!(at(0, 0), None, "plain text");
        assert_eq!(at(0, 99), None, "past the row");
        assert_eq!(at(1, 0), None, "the opening paren");
        assert_eq!(at(1, 1).as_deref(), Some("http://b.example/p"));
        assert_eq!(at(1, 18).as_deref(), Some("http://b.example/p"));
        assert_eq!(at(1, 19), None, "the closing paren and dot");
        assert_eq!(url_at(&["http://", "x"], 40, 0, 2), None, "a bare scheme");
    }

    #[test]
    fn url_wrapped_across_rows() {
        let rows = ["go to https://exam", "ple.org/a/b/c.", "next line"];
        for (line, col) in [(0, 6), (0, 17), (1, 0), (1, 12)] {
            assert_eq!(
                url_at(&rows, 18, line, col).as_deref(),
                Some("https://example.org/a/b/c"),
                "row {line} col {col}"
            );
        }
        assert_eq!(url_at(&rows, 18, 2, 1), None);
        assert_eq!(url_at(&rows, 30, 1, 2), None, "a short row does not join");
        assert_eq!(url_at(&rows, 30, 0, 8).as_deref(), Some("https://exam"), "no join");
        assert_eq!(url_at(&rows, 18, 1, 13), None, "the trailing dot");
    }

    #[test]
    fn url_trailing_punctuation_and_brackets() {
        assert_eq!(trim_url("http://x.io/a_(b)"), "http://x.io/a_(b)");
        assert_eq!(trim_url("http://x.io/a_(b))"), "http://x.io/a_(b)");
        assert_eq!(trim_url("http://x.io/a?!."), "http://x.io/a");
        assert_eq!(trim_url("http://x.io/\"a\"."), "http://x.io/\"a");
    }

    #[test]
    fn drag_puts_the_divider_under_the_pointer() {
        for col in 40..160 {
            let split = split_at(AREA, col);
            assert_eq!(divider(AREA, split), col, "col {col} split {split}");
        }
    }

    #[test]
    fn split_clamps_so_neither_pane_collapses() {
        assert_eq!(split_at(AREA, 0), SPLIT_MAX);
        assert_eq!(split_at(AREA, 199), SPLIT_MIN);
        assert_eq!(clamp_split(0), SPLIT_MIN);
        assert_eq!(clamp_split(1000), SPLIT_MAX);
        let narrow = Rect { width: 60, ..AREA };
        for split in [0, SPLIT_MIN, 500, SPLIT_MAX, 1000] {
            let [_, _, left, right, _] = regions(narrow, split);
            assert!(left.width >= MIN_PANE && right.width >= MIN_PANE, "split {split}");
        }
        let tiny = Rect { width: 10, ..AREA };
        let [_, _, left, right, _] = regions(tiny, SPLIT_MAX);
        assert_eq!((left.width, right.width), (5, 5));
        let empty = Rect { width: 0, ..AREA };
        assert!(!on_divider(empty, 450, 0, 10));
        assert_eq!(split_at(empty, 0), SPLIT_MIN);
    }

    #[test]
    fn preview_rows_crop_a_taller_pane() {
        let pane = "head\nb\nc\nfoot\n\n\n";
        assert_eq!(preview_rows(pane, 2, false), ["c", "foot"]);
        assert_eq!(preview_rows(pane, 2, true), ["head", "b"]);
        assert_eq!(preview_rows(pane, 9, true), ["head", "b", "c", "foot"]);
        assert_eq!(preview_rows(pane, 9, false), ["head", "b", "c", "foot"]);
        assert!(preview_rows("\n\n", 3, true).is_empty());
        assert!(preview_rows("a", 0, false).is_empty());
    }
}
