//! The terminal UI: a thin client of the daemon, redrawn on pushed events.

mod app;
mod model;
mod monitor;
mod view;

use std::io::Write;
use std::process::Command;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use nanduti_core::paths::Paths;
use nanduti_core::rpc::{Caller, Client};
use ratatui::crossterm::event::{self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyEventKind};
use ratatui::crossterm::execute;
use ratatui::layout::Rect;
use serde_json::{Value, json};

use app::{App, External};

/// Forwards daemon events, reconnecting when the daemon restarts.
fn subscribe(paths: Paths, tx: Sender<Value>) {
    loop {
        if let Ok(mut c) = Client::connect(&paths, Caller::default())
            && c.call("subscribe", json!({})).is_ok()
        {
            let _ = tx.send(json!({ "event": "sessions" }));
            while let Ok(ev) = c.read_reply() {
                if tx.send(ev).is_err() {
                    return;
                }
            }
        }
        if tx.send(json!({ "event": "disconnected" })).is_err() {
            return;
        }
        thread::sleep(Duration::from_secs(1));
    }
}

fn inside_tmux() -> bool {
    std::env::var("TMUX").is_ok_and(|v| !v.is_empty()) && std::env::var("TMUX_PANE").is_ok_and(|v| !v.is_empty())
}

/// Runs work that needs the terminal: in a tmux popup when the TUI runs in
/// tmux, else with the TUI suspended.
fn external(ext: &External, paths: &Paths) -> Result<(), String> {
    match ext {
        External::Attach { target, socket } => {
            let socket = if socket.is_empty() { &paths.socket_name } else { socket };
            let st = Command::new("tmux")
                .args(["-L", socket, "attach-session", "-t", target])
                .env_remove("TMUX")
                .env_remove("TMUX_PANE")
                .status()
                .map_err(|e| format!("run tmux: {e}"))?;
            if !st.success() {
                return Err(format!("tmux could not attach to {target}"));
            }
        }
        External::Script { script, dir, .. } => {
            let dir = if dir.is_dir() {
                dir.clone()
            } else {
                std::env::temp_dir()
            };
            let st = if inside_tmux() {
                Command::new("tmux")
                    .args(["display-popup", "-E", "-w", "90%", "-h", "90%", "-d"])
                    .arg(&dir)
                    .args(["sh", "-c", script])
                    .status()
            } else {
                Command::new("sh").args(["-c", script]).current_dir(&dir).status()
            };
            st.map_err(|e| format!("run the editor: {e}"))?;
        }
    }
    Ok(())
}

/// Apply pushed events; false when there were none.
fn drain(rx: &Receiver<Value>, app: &mut App) -> bool {
    let mut evs: Vec<Value> = rx.try_iter().collect();
    if evs.is_empty() {
        return false;
    }
    if evs.len() > 8 {
        let focus = evs.iter().rev().find(|e| e["event"] == "focus").cloned();
        app.refresh();
        app.refresh_preview(true);
        if let Some(ev) = focus {
            app.on_event(&ev);
        }
        return true;
    }
    for ev in evs.drain(..) {
        if ev["event"] == "disconnected" {
            app.say("lost the nanduti daemon; reconnecting");
            continue;
        }
        app.on_event(&ev);
    }
    true
}

/// Longest wait for terminal input; bounds how late a pushed daemon event shows.
const EVENT_TICK: Duration = Duration::from_millis(50);
const STATS_EVERY: Duration = Duration::from_secs(3);
const PREVIEW_EVERY: Duration = Duration::from_secs(1);

/// Button-event mouse tracking (1002) in SGR form (1006): motion is reported
/// only while a button is held, so an idle pointer never wakes the loop.
fn set_mouse(on: bool) {
    let seq = if on {
        "\x1b[?1002h\x1b[?1006h"
    } else {
        "\x1b[?1006l\x1b[?1002l"
    };
    let mut out = std::io::stdout();
    let _ = out.write_all(seq.as_bytes()).and_then(|()| out.flush());
}

/// Without bracketed paste a paste arrives as keys: its newlines submit and the rest runs as commands.
fn set_paste(on: bool) {
    let mut out = std::io::stdout();
    let _ = if on {
        execute!(out, EnableBracketedPaste)
    } else {
        execute!(out, DisableBracketedPaste)
    };
}

const INPUT_QUIET: Duration = Duration::from_millis(50);
const INPUT_DISCARD_MAX: Duration = Duration::from_secs(1);

/// Drops input until the terminal is quiet. What arrived while bracketed paste was off reads as
/// keys, and a half-read paste must end before a child takes the tty.
fn discard_input() {
    let start = Instant::now();
    while start.elapsed() < INPUT_DISCARD_MAX && matches!(event::poll(INPUT_QUIET), Ok(true)) {
        if event::read().is_err() {
            return;
        }
    }
}

/// Apply every queued terminal event, so a key repeat burst draws once.
fn keys(app: &mut App, area: Rect) -> Result<(), String> {
    loop {
        match event::read() {
            Ok(Event::Key(k)) if k.kind == KeyEventKind::Press => app.key(k),
            Ok(Event::Paste(text)) => app.paste(&text),
            Ok(Event::Mouse(m)) => {
                app.mouse_event(m, area);
            }
            Ok(_) => {}
            Err(e) => return Err(format!("read the terminal: {e}")),
        }
        if app.pending.is_some() || app.quit || !matches!(event::poll(Duration::ZERO), Ok(true)) {
            return Ok(());
        }
    }
}

fn preview_changed(app: &mut App, force: bool) -> bool {
    let before = (app.preview.clone(), app.preview_prompt.clone());
    app.refresh_preview(force);
    (app.preview != before.0) || (app.preview_prompt != before.1)
}

pub fn run(paths: &Paths) -> Result<(), String> {
    let mut app = App::new(paths.clone());
    app.refresh();
    app.refresh_stats();
    app.refresh_preview(true);
    app.load_mouse();
    let (tx, rx) = mpsc::channel();
    {
        let paths = paths.clone();
        thread::spawn(move || subscribe(paths, tx));
    }
    let mut term = ratatui::init();
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        set_mouse(false);
        set_paste(false);
        hook(info);
    }));
    // Only in raw mode: a cooked tty cuts a long line, end marker and all.
    set_paste(true);
    discard_input();
    let mut mouse_on = app.mouse;
    set_mouse(mouse_on);
    let mut area = Rect::default();
    let mut stats_at = Instant::now();
    let mut preview_at = Instant::now();
    let mut dirty = true;
    let mut stale_at: Option<Instant> = None;
    let res = loop {
        if dirty {
            dirty = false;
            // Before the draw: a rollover mid-draw costs an extra frame, not a missed one.
            stale_at = app.stale_in().map(|d| Instant::now() + d);
            let mut pane_box = (0, 0);
            let mut text_box = (0, 0);
            if let Err(e) = term.draw(|f| {
                area = f.area();
                view::draw(f, &app);
                pane_box = view::preview_box(f.area(), app.split);
                text_box = view::preview_text_box(f.area(), &app);
            }) {
                break Err(format!("draw: {e}"));
            }
            app.publish_pane_size(pane_box);
            app.note_text_box(text_box, Instant::now());
        }
        if std::mem::take(&mut app.preview_due) && preview_changed(&mut app, false) {
            dirty = true;
            continue;
        }
        match event::poll(EVENT_TICK) {
            Ok(true) => {
                if let Err(e) = keys(&mut app, area) {
                    break Err(e);
                }
                dirty = true;
            }
            Ok(false) => {}
            Err(e) => break Err(format!("poll the terminal: {e}")),
        }
        dirty = drain(&rx, &mut app) || dirty;
        dirty = stale_at.is_some_and(|t| Instant::now() >= t) || dirty;
        if stats_at.elapsed() >= STATS_EVERY {
            stats_at = Instant::now();
            let before = app.stats.clone();
            app.refresh_stats();
            dirty = app.stats != before || dirty;
        }
        if app.monitor_due(Instant::now()) {
            app.sample_monitor();
            dirty = true;
        }
        if app.fit_due(Instant::now()) && app.selected().is_some_and(|s| s.running) {
            dirty = preview_changed(&mut app, true) || dirty;
        }
        if preview_at.elapsed() >= PREVIEW_EVERY {
            preview_at = Instant::now();
            if app.selected().is_some_and(|s| s.running) {
                dirty = preview_changed(&mut app, true) || dirty;
            }
        }
        if let Some(ext) = app.pending.take() {
            let popup = matches!(ext, External::Script { .. }) && inside_tmux();
            if !popup {
                discard_input();
                set_mouse(false);
                set_paste(false);
                ratatui::restore();
            }
            let r = external(&ext, paths);
            if !popup {
                term = ratatui::init();
                // The child, a tmux client above all, leaves it off.
                set_paste(true);
                discard_input();
                let _ = term.clear();
                set_mouse(mouse_on);
            }
            if let Err(e) = r {
                app.say(e);
            }
            if let External::Script { after, .. } = ext {
                app.after(after);
            }
            app.refresh();
            app.refresh_preview(true);
            dirty = true;
        }
        if app.mouse != mouse_on {
            mouse_on = app.mouse;
            set_mouse(mouse_on);
        }
        if app.quit {
            break Ok(());
        }
    };
    set_mouse(false);
    set_paste(false);
    ratatui::restore();
    res
}
