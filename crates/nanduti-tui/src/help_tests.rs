use std::cell::Cell;
use std::rc::Rc;

use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

use super::*;
use crate::model::{Row, Session};
use crate::view;

const SIZES: [(u16, u16, Rect); 4] = [
    (44, 24, Rect::new(1, 2, 42, 19)),
    (60, 20, Rect::new(1, 2, 58, 16)),
    (92, 29, Rect::new(9, 3, 73, 23)),
    (120, 40, Rect::new(12, 4, 96, 32)),
];

fn app() -> App {
    let mut app = App::new(nanduti_core::paths::Paths {
        home: std::env::temp_dir().join("nanduti-help-none"),
        socket_name: "nanduti-test".into(),
    });
    for i in 0..60 {
        app.snap.sessions.push(Session {
            id: format!("{i:08x}"),
            name: format!("made-up-{i}"),
            tool: "claude".into(),
            status: "idle".into(),
            ..Default::default()
        });
        app.rows.push(Row::Session {
            id: format!("{i:08x}"),
            depth: 0,
        });
    }
    app.sel = 40;
    app
}

fn screen(app: &App, w: u16, h: u16) -> Buffer {
    let mut term = Terminal::new(TestBackend::new(w, h)).expect("terminal");
    term.draw(|f| view::draw(f, app)).expect("draw");
    term.backend().buffer().clone()
}

/// The text of `r`, one string per row.
fn text(b: &Buffer, r: Rect) -> Vec<String> {
    (r.top()..r.bottom())
        .map(|y| (r.left()..r.right()).map(|x| b[(x, y)].symbol()).collect())
        .collect()
}

fn press(app: &mut App, code: KeyCode) {
    app.key(KeyEvent::from(code));
}

fn top(app: &App) -> Option<usize> {
    match app.mode {
        Mode::Help { top } => Some(top),
        _ => None,
    }
}

/// An open box drawn at 60x20.
fn open() -> App {
    let mut app = app();
    screen(&app, 60, 20);
    press(&mut app, KeyCode::Char('?'));
    screen(&app, 60, 20);
    app
}

#[test]
fn the_box_is_centred_and_leaves_the_rest_as_it_was() {
    for (w, h, want) in SIZES {
        assert_eq!(place(Rect::new(0, 0, w, h)), want, "{w}x{h}");
        let mut app = app();
        let before = screen(&app, w, h);
        let offset = app.list_offset.get();
        press(&mut app, KeyCode::Char('?'));
        let with = screen(&app, w, h);
        for y in 0..h {
            for x in 0..w {
                if !want.contains((x, y).into()) {
                    assert_eq!(with[(x, y)], before[(x, y)], "{w}x{h} at {x},{y}");
                }
            }
        }
        let rows = text(&with, want);
        assert!(rows[0].starts_with("┌ keys ─"), "{rows:?}");
        assert!(rows[1].starts_with("│ Your agent sessions"), "{rows:?}");
        let last = &rows[rows.len() - 1];
        assert!(last.starts_with("└ esc close · ↑↓ scroll "), "{rows:?}");
        for r in &rows[1..rows.len() - 1] {
            assert!(r.starts_with("│ ") && r.ends_with(" │"), "{w}x{h} {r}");
        }
        press(&mut app, KeyCode::Esc);
        assert_eq!(screen(&app, w, h), before, "{w}x{h}");
        assert_eq!((app.sel, app.list_offset.get()), (40, offset));
    }
}

#[test]
fn every_key_is_listed_and_no_description_is_cut() {
    // 4 columns: what the narrowest box with a whole title holds.
    for width in 4..130 {
        let rows: Vec<String> = lines(width)
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert!(rows.iter().all(|r| cells(r) <= width), "{width} {rows:?}");
        let squash = |s: &str| s.chars().filter(|c| *c != ' ').collect::<String>();
        let all = squash(&rows.concat());
        for (key, what) in HELP {
            assert!(all.contains(&squash(key)), "{width}: {key}");
            assert!(all.contains(&squash(what)), "{width}: {what}");
        }
    }
    let footer = text(&screen(&app(), 120, 20), Rect::new(0, 19, 120, 1)).concat();
    for hint in footer.split('·') {
        let key = hint.split_whitespace().next().unwrap_or_default();
        assert!(
            HELP.iter()
                .any(|(k, _)| *k == key || k.split([' ', '/']).any(|k| k == key)),
            "the footer's {key} has no row"
        );
    }
}

#[test]
fn a_long_description_wraps_under_its_own_column() {
    let rows: Vec<String> = lines(38)
        .iter()
        .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
        .collect();
    let at = rows.iter().position(|r| r.starts_with("ctrl+r")).expect("row");
    assert_eq!(rows[at], "ctrl+r          review the diff in");
    assert_eq!(rows[at + 1], "                nvim, comments go to");
}

#[test]
fn q_esc_and_the_question_mark_close() {
    for code in [KeyCode::Char('q'), KeyCode::Esc, KeyCode::Char('?')] {
        let mut app = open();
        press(&mut app, code);
        assert_eq!(top(&app), None, "{code:?}");
        assert!(!app.quit, "{code:?}");
    }
}

/// Replaces the app's clock with one that only the returned call moves.
fn stand_in(app: &mut App) -> impl Fn(u64) + use<> {
    let now = Rc::new(Cell::new(Instant::now()));
    let read = Rc::clone(&now);
    app.mono = Box::new(move || read.get());
    move |ms| now.set(now.get() + Duration::from_millis(ms))
}

/// An open box on a stand-in clock.
fn open_timed() -> (App, impl Fn(u64)) {
    let mut app = open();
    let wait = stand_in(&mut app);
    (app, wait)
}

#[test]
fn the_key_that_closed_the_box_is_held_while_its_gaps_are_short() {
    let (mut app, wait) = open_timed();
    press(&mut app, KeyCode::Char('q'));
    for ms in [600, 400, 650, 699, 30, 30] {
        wait(ms);
        press(&mut app, KeyCode::Char('q'));
        assert!(!app.quit, "after {ms} ms");
    }
    wait(700);
    press(&mut app, KeyCode::Char('q'));
    assert!(app.quit, "a fresh q after a pause");
}

#[test]
fn another_key_ends_the_hold() {
    let (mut app, wait) = open_timed();
    press(&mut app, KeyCode::Char('q'));
    wait(100);
    press(&mut app, KeyCode::Char('j'));
    assert_eq!(app.sel, 41);
    press(&mut app, KeyCode::Char('q'));
    assert!(app.quit);
}

#[test]
fn arrows_j_k_space_and_pages_scroll() {
    let mut app = open();
    let (max, shown) = app.help_room.get();
    assert_eq!(shown, 14);
    assert!(max > 2 * shown);
    for (code, want) in [
        (KeyCode::Down, 1),
        (KeyCode::Char('j'), 2),
        (KeyCode::Up, 1),
        (KeyCode::Char('k'), 0),
        (KeyCode::Up, 0),
        (KeyCode::Char(' '), shown),
        (KeyCode::PageDown, 2 * shown),
        (KeyCode::PageUp, shown),
    ] {
        press(&mut app, code);
        assert_eq!(top(&app), Some(want), "{code:?}");
    }
    for _ in 0..max {
        press(&mut app, KeyCode::PageDown);
    }
    assert_eq!(top(&app), Some(max));
    let rows = text(&screen(&app, 60, 20), Rect::new(1, 2, 58, 16));
    assert!(rows[14].contains(HELP[HELP.len() - 1].1), "{rows:?}");
    assert!(rows[0].contains(&format!("↑ {max} more")), "{rows:?}");
    screen(&app, 200, 100);
    press(&mut app, KeyCode::Down);
    assert_eq!(top(&app), Some(0), "all fits");
}

#[test]
fn other_keys_and_a_paste_do_nothing() {
    let mut app = open();
    press(&mut app, KeyCode::Down);
    let before = screen(&app, 60, 20);
    let mut keys: Vec<KeyEvent> = (' '..='~')
        .filter(|c| !"q?jk ".contains(*c))
        .map(|c| KeyEvent::from(KeyCode::Char(c)))
        .collect();
    for code in [
        KeyCode::Enter,
        KeyCode::Tab,
        KeyCode::Backspace,
        KeyCode::Delete,
        KeyCode::Left,
        KeyCode::Right,
        KeyCode::Home,
        KeyCode::End,
        KeyCode::F(1),
    ] {
        keys.push(KeyEvent::from(code));
    }
    for c in "cdjkqr ?]".chars() {
        keys.push(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
        keys.push(KeyEvent::new(KeyCode::Char(c), KeyModifiers::ALT));
    }
    for k in keys {
        app.key(k);
        assert_eq!(top(&app), Some(1), "{k:?}");
        assert!(!app.quit && app.pending.is_none() && app.count == 0, "{k:?}");
        assert_eq!((app.sel, app.rows.len()), (40, 60), "{k:?}");
    }
    app.paste("x\nq");
    let area = Rect::new(0, 0, 60, 20);
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        let at = MouseEvent {
            kind,
            column: 3,
            row: 5,
            modifiers: KeyModifiers::NONE,
        };
        app.mouse_event(at, area);
    }
    assert_eq!(app.sel, 40);
    assert_eq!(screen(&app, 60, 20), before);
}

#[test]
fn the_wheel_scrolls_the_box_and_not_the_list() {
    let mut app = open();
    let wheel = |app: &mut App, kind| {
        let at = MouseEvent {
            kind,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        };
        assert!(app.mouse_event(at, Rect::new(0, 0, 60, 20)));
    };
    wheel(&mut app, MouseEventKind::ScrollDown);
    assert_eq!(top(&app), Some(3));
    wheel(&mut app, MouseEventKind::ScrollUp);
    wheel(&mut app, MouseEventKind::ScrollUp);
    assert_eq!((top(&app), app.sel), (Some(0), 40));
}

/// A box that closed by itself; `a_focus_closes_the_help_and_holds_its_keys`
/// covers the focus that does it.
fn closed_by_itself() -> (App, impl Fn(u64)) {
    let (mut app, wait) = open_timed();
    app.mode = Mode::List;
    app.help_shut = Some(Shut::by_itself((app.mono)()));
    (app, wait)
}

#[test]
fn a_key_for_a_box_that_closed_by_itself_does_not_act() {
    let (mut app, wait) = closed_by_itself();
    for c in "qjk ?".chars() {
        press(&mut app, KeyCode::Char(c));
    }
    press(&mut app, KeyCode::PageDown);
    assert!(!app.quit && app.sel == 40 && matches!(app.mode, Mode::List));
    wait(1000);
    press(&mut app, KeyCode::Char('j'));
    assert_eq!(app.sel, 41);
    let (mut app, _) = closed_by_itself();
    press(&mut app, KeyCode::Char('x'));
    assert!(matches!(app.mode, Mode::Confirm { .. }), "not a key of the box");
}

#[test]
fn tapping_after_a_close_by_itself_acts_once_the_second_is_over() {
    let (mut app, wait) = closed_by_itself();
    for sel in [40, 40, 41, 42] {
        wait(400);
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(app.sel, sel);
    }
}

#[test]
fn a_key_held_through_a_close_by_itself_never_acts() {
    let (mut app, wait) = closed_by_itself();
    for _ in 0..40 {
        press(&mut app, KeyCode::Char('j'));
        wait(50);
    }
    assert_eq!(app.sel, 40);
    wait(200);
    press(&mut app, KeyCode::Char('j'));
    assert_eq!(app.sel, 41);
}

#[test]
fn the_wheel_of_a_box_that_closed_by_itself_does_not_move_the_list() {
    let (mut app, wait) = closed_by_itself();
    let at = MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column: 0,
        row: 0,
        modifiers: KeyModifiers::NONE,
    };
    app.mouse_event(at, Rect::new(0, 0, 60, 20));
    assert_eq!(app.sel, 40);
    wait(1000);
    app.mouse_event(at, Rect::new(0, 0, 60, 20));
    assert_eq!(app.sel, 41);
}

#[test]
fn a_coasting_wheel_after_a_key_close_does_not_move_the_list() {
    let (mut app, wait) = open_timed();
    press(&mut app, KeyCode::Esc);
    let at = MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column: 0,
        row: 0,
        modifiers: KeyModifiers::NONE,
    };
    for _ in 0..40 {
        wait(50);
        app.mouse_event(at, Rect::new(0, 0, 60, 20));
    }
    assert_eq!(app.sel, 40);
    wait(200);
    app.mouse_event(at, Rect::new(0, 0, 60, 20));
    assert_eq!(app.sel, 41);
}

#[test]
fn a_modified_key_is_not_taken_for_the_box() {
    let (mut app, _wait) = closed_by_itself();
    app.key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL));
    assert_eq!(app.sel, 41);
}

#[test]
fn a_small_window_still_shows_a_usable_box() {
    for (w, h) in (1..24).flat_map(|w| (1..14).map(move |h| (w, h))) {
        let app = open();
        let b = screen(&app, w, h);
        let r = place(Rect::new(0, 0, w, h));
        assert!(r.right() <= w && r.bottom() <= h, "{w}x{h} {r:?}");
        if w >= 8 && h >= 3 {
            let rows = text(&b, r);
            assert!(rows[0].starts_with("┌ keys"), "{w}x{h} {rows:?}");
            assert!(rows[1].chars().any(char::is_alphabetic), "{w}x{h} {rows:?}");
        }
    }
}

#[test]
fn a_wide_glyph_at_the_edge_keeps_the_border() {
    let mut app = app();
    app.preview = "界".repeat(60);
    app.preview_top = true;
    for split in [200, 450, 800] {
        app.split = split;
        for (w, h) in (40..100).map(|w| (w, 24)) {
            app.mode = Mode::Help { top: 0 };
            let b = screen(&app, w, h);
            let r = place(Rect::new(0, 0, w, h));
            for y in r.top()..r.bottom() {
                assert!(r.x == 0 || cells(b[(r.x - 1, y)].symbol()) < 2, "{w} {y}");
            }
        }
    }
}
