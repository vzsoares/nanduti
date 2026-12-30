//! The terminal UI: a thin client of the daemon, redrawn on pushed events.

mod app;
mod attach;
mod clipboard;
mod editor;
mod help;
mod input;
mod model;
mod monitor;
mod textbox;
mod view;

use std::collections::VecDeque;
use std::io::Write;
use std::process::{Command, ExitStatus};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use nanduti_core::paths::Paths;
use nanduti_core::rpc::{Caller, Client};
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind};
use ratatui::crossterm::execute;
use ratatui::layout::Rect;
use rustix::termios::{self, OptionalActions, QueueSelector};
use serde_json::{Value, json};
use signal_hook::consts::{SIGINT, SIGQUIT};

use app::{After, App, External, attach_root, edit_dir, sh_quote};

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
/// tmux, else with the TUI suspended. False: the script ended with an error.
fn external(ext: &External, paths: &Paths) -> Result<bool, String> {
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
        External::Script { script, dir, after } => {
            let dir = if dir.is_dir() {
                dir.clone()
            } else {
                std::env::temp_dir()
            };
            // tmux may exit 0 for a popup that never opened or whose command
            // failed, so only the exit code the script leaves in the mark counts.
            let mark = (inside_tmux() && matches!(after, After::Spawn { .. } | After::Switch { .. }))
                .then(|| paths.home.join(format!("popup-{}.ran", std::process::id())));
            let script = match &mark {
                Some(m) => {
                    let _ = std::fs::remove_file(m);
                    let m = sh_quote(&m.to_string_lossy());
                    // A subshell, as the script may `exec`.
                    format!(": >{m}\n(\n{script}\n)\necho $? >{m}")
                }
                None => script.clone(),
            };
            let st = if inside_tmux() {
                Command::new("tmux")
                    .args(["display-popup", "-E", "-w", "90%", "-h", "90%", "-d"])
                    .arg(&dir)
                    .args(editor::popup_env(&["EDITOR"]))
                    .args(["sh", "-c", &script])
                    .status()
            } else {
                Command::new("sh").args(["-c", &script]).current_dir(&dir).status()
            };
            let left = mark.map(|m| {
                let left = std::fs::read_to_string(&m).ok();
                let _ = std::fs::remove_file(m);
                left
            });
            let st = st.map_err(|e| format!("run the editor: {e}"))?;
            return left.map_or(Ok(st.success()), popup_result);
        }
        External::Edit { .. } => {}
    }
    Ok(true)
}

/// What the popup's script left in its mark: only a written 0 is success.
fn popup_result(mark: Option<String>) -> Result<bool, String> {
    let Some(mark) = mark else {
        return Err("the editor popup did not open".into());
    };
    match mark.trim().parse::<i32>() {
        Ok(code) => Ok(code == 0),
        Err(_) => Err(app::POPUP_CLOSED.into()),
    }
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

/// Modes a child that was killed may leave on: motion and focus reports, paste
/// brackets, application keys, a scroll region, colours, the cursor's shape,
/// key protocols. The scroll region resets inside a cursor save, as it homes the
/// cursor and the shell goes on from there after a quit.
const CHILD_LEFT: &str =
    "\x1b[?1002l\x1b[?1003l\x1b[?1004l\x1b[?2004l\x1b[?1l\x1b>\x1b7\x1b[r\x1b8\x1b[0m\x1b[0 q\x1b[<u\x1b[>4;0m";
/// How long late replies to a child's terminal queries are waited for.
const REPLIES: Duration = Duration::from_millis(100);

/// SIGINT and SIGQUIT end the TUI except while this is false: a child shares
/// the terminal, and its ctrl+c must not take the TUI and its text along.
fn signals() -> Arc<AtomicBool> {
    static ENDS: OnceLock<Arc<AtomicBool>> = OnceLock::new();
    Arc::clone(ENDS.get_or_init(|| {
        let ends = Arc::new(AtomicBool::new(true));
        for signal in [SIGINT, SIGQUIT] {
            let _ = signal_hook::flag::register_conditional_default(signal, Arc::clone(&ends));
        }
        ends
    }))
}

/// Runs `child` with the terminal as the shell left it, then takes it back
/// however the child ended.
fn suspended<T>(term: &mut DefaultTerminal, mouse: bool, child: impl FnOnce() -> T) -> T {
    let ends = signals();
    discard_input();
    ends.store(false, Ordering::SeqCst);
    set_mouse(false);
    set_paste(false);
    let _ = term.show_cursor();
    ratatui::restore();
    // A child that dies in raw mode leaves it on, and raw mode would then save
    // that as the mode to go back to.
    let cooked = termios::tcgetattr(std::io::stdin()).ok();
    let out = child();
    print!("{CHILD_LEFT}");
    if let Some(mode) = &cooked {
        let _ = termios::tcsetattr(std::io::stdin(), OptionalActions::Now, mode);
    }
    *term = ratatui::init();
    // What arrived in cooked mode wakes no poll until the next key.
    thread::sleep(REPLIES);
    let _ = termios::tcflush(std::io::stdin(), QueueSelector::IFlush);
    // The child, a tmux client above all, leaves it off.
    set_paste(true);
    discard_input();
    let _ = term.clear();
    set_mouse(mouse);
    ends.store(true, Ordering::SeqCst);
    out
}

/// ctrl+g: the field's text in the editor. Nothing typed meanwhile is a key here.
fn edit(app: &mut App, term: &mut DefaultTerminal, mouse: bool, text: &str) {
    let dir = edit_dir(&app.paths);
    let mut run = |cmd: &mut Command| -> std::io::Result<ExitStatus> { suspended(term, mouse, || cmd.status()) };
    let popup = editor::popup_client();
    let done = editor::edit(text, &dir, &editor::command(), popup.as_deref(), &mut run);
    discard_input();
    app.edited(done);
}

/// The key of a `CSI` sequence without its lead, such as `D` or `3~`.
fn csi_key(body: &str) -> Option<KeyCode> {
    let last = body.chars().next_back()?;
    Some(match (last, body.split([';', '~']).next()?) {
        ('A', _) => KeyCode::Up,
        ('B', _) => KeyCode::Down,
        ('C', _) => KeyCode::Right,
        ('D', _) => KeyCode::Left,
        ('H', _) | ('~', "1" | "7") => KeyCode::Home,
        ('F', _) | ('~', "4" | "8") => KeyCode::End,
        ('~', "3") => KeyCode::Delete,
        ('~', "5") => KeyCode::PageUp,
        ('~', "6") => KeyCode::PageDown,
        _ => return None,
    })
}

/// What is queued behind an esc. crossterm reads an esc and an arrow that come
/// together as esc, `[` and `D`, and that `D` is a command.
fn after_esc() -> std::io::Result<Vec<Event>> {
    let (mut read, mut body) = (Vec::new(), String::new());
    while event::poll(Duration::ZERO)? {
        let ev = event::read()?;
        let c = match &ev {
            Event::Key(k) => k.code.as_char(),
            _ => None,
        };
        read.push(ev);
        match c {
            Some('[') if read.len() == 1 => {}
            Some(c) if read.len() > 1 => {
                body.push(c);
                if !matches!(c, '0'..='9' | ';') {
                    break;
                }
            }
            _ => break,
        }
    }
    Ok(csi_key(&body).map_or(read, |code| vec![Event::Key(code.into())]))
}

/// Apply every queued terminal event, so a key repeat burst draws once.
fn keys(app: &mut App, area: Rect) -> Result<(), String> {
    let failed = |e| format!("read the terminal: {e}");
    let mut next = VecDeque::new();
    loop {
        let ev = match next.pop_front() {
            Some(ev) => ev,
            None => {
                let ev = event::read().map_err(failed)?;
                if ev == Event::Key(KeyCode::Esc.into()) {
                    next.extend(after_esc().map_err(failed)?);
                }
                ev
            }
        };
        match ev {
            Event::Key(k) if k.kind == KeyEventKind::Press => app.key(k),
            Event::Paste(text) => app.paste(&text),
            Event::Mouse(m) => {
                app.mouse_event(m, area);
            }
            _ => {}
        }
        if app.pending.is_some() || app.quit {
            return Ok(());
        }
        if next.is_empty() && !matches!(event::poll(Duration::ZERO), Ok(true)) {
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
    attach::prune_drafts(&attach_root(paths), SystemTime::now());
    editor::prune(&edit_dir(paths), SystemTime::now());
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
        dirty = app.poll_clipboard() || dirty;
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
            match ext {
                External::Edit { text } => edit(&mut app, &mut term, mouse_on, &text),
                ext => {
                    let popup = matches!(ext, External::Script { .. }) && inside_tmux();
                    let r = if popup {
                        external(&ext, paths)
                    } else {
                        suspended(&mut term, mouse_on, || external(&ext, paths))
                    };
                    if let External::Script { after, .. } = ext {
                        app.finished(after, r);
                    } else if let Err(e) = r {
                        app.say(e);
                    }
                }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_written_zero_is_a_popup_success() {
        assert_eq!(popup_result(Some("0\n".into())), Ok(true));
        assert_eq!(popup_result(Some("1\n".into())), Ok(false));
        assert_eq!(popup_result(Some(String::new())), Err(app::POPUP_CLOSED.into()));
        assert_eq!(popup_result(None), Err("the editor popup did not open".into()));
    }

    #[test]
    fn a_csi_body_names_its_key() {
        for (body, want) in [
            ("D", Some(KeyCode::Left)),
            ("1;5C", Some(KeyCode::Right)),
            ("3~", Some(KeyCode::Delete)),
            ("4~", Some(KeyCode::End)),
            ("", None),
            ("3", None),
            ("d", None),
        ] {
            assert_eq!(csi_key(body), want, "{body}");
        }
    }
}
