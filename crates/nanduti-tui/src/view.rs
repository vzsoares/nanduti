//! Drawing.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph};
use serde_json::Value;

use crate::app::{App, Mode, now_ns};
use crate::model::{self, Row, Session};

pub const HELP: &[(&str, &str)] = &[
    ("↑/k ↓/j", "move"),
    ("enter / A", "attach (ctrl+q detaches) · fold a group"),
    ("→/l ←/h", "step into / out of a group"),
    ("K J / shift+↑↓", "reorder"),
    ("n", "new session (prompt in $EDITOR)"),
    ("T", "new terminal"),
    ("g", "new group"),
    ("f", "fork the conversation"),
    ("space", "quick prompt"),
    ("ctrl+r", "review the diff in nvim, comments go to the agent"),
    ("y", "copy menu"),
    (".", "mark idle"),
    ("r", "rename"),
    ("m", "move to group"),
    ("o", "open $EDITOR in the directory"),
    ("R", "restart with a fresh conversation"),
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

fn header(app: &App) -> Line<'static> {
    let agents = app.snap.sessions.iter().filter(|s| !s.terminal).count();
    let working = app
        .snap
        .sessions
        .iter()
        .filter(|s| matches!(s.status.as_str(), "working" | "submitted"))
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
        Span::raw(format!(" {agents} sessions · {working} working · ")),
        Span::styled(
            format!("{attention} need you"),
            Style::default().fg(if attention > 0 { Color::Red } else { Color::Gray }),
        ),
        Span::raw(format!(" · {} archived", app.snap.archived_count)),
    ];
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
        Span::styled(format!("  {} · {} · {}", s.id, s.tool, s.status), dim),
    ])];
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

fn draw_preview(f: &mut Frame, app: &App, area: Rect) {
    let area = inset(area);
    let Some(s) = app.selected() else {
        if let Some(Row::Group { path, count, .. }) = app.rows.get(app.sel) {
            let mut lines = vec![
                Line::styled(path.clone(), Style::default().add_modifier(Modifier::BOLD)),
                Line::raw(format!("{count} session(s)")),
            ];
            if let Some(g) = app.snap.groups.iter().find(|g| &g.path == path)
                && !g.directory.is_empty()
            {
                lines.push(Line::styled(g.directory.clone(), Style::default().fg(Color::DarkGray)));
            }
            f.render_widget(Paragraph::new(lines), area);
        }
        return;
    };
    let head = details(app, s);
    let h = u16::try_from(head.len()).unwrap_or(3) + 1;
    let [top, rest] = Layout::vertical([Constraint::Length(h), Constraint::Min(1)]).areas(area);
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

fn draw_mode(f: &mut Frame, app: &App, body: Rect, foot: Rect) {
    match &app.mode {
        Mode::List => {}
        Mode::Input { purpose, buf } => {
            let line = Line::from(vec![
                Span::styled(format!(" {}: ", purpose.label()), Style::default().fg(Color::Blue)),
                Span::raw(buf.clone()),
                Span::styled("█", Style::default().fg(Color::Gray)),
            ]);
            f.render_widget(Clear, foot);
            f.render_widget(Paragraph::new(line), foot);
        }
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
        Mode::Help => {
            let h = u16::try_from(HELP.len()).unwrap_or(30) + 2;
            let inner = popup(f, body, 70, h, "keys");
            let lines: Vec<Line> = HELP
                .iter()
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
