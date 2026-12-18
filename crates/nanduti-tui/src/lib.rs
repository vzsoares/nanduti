//! The terminal UI: a thin client of the daemon, redrawn on pushed events.

mod app;
mod model;
mod view;

use std::process::Command;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use nanduti_core::paths::Paths;
use nanduti_core::rpc::{Caller, Client};
use ratatui::crossterm::event::{self, Event, KeyEventKind};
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

fn drain(rx: &Receiver<Value>, app: &mut App) {
    let mut evs: Vec<Value> = rx.try_iter().collect();
    if evs.is_empty() {
        return;
    }
    if evs.len() > 8 {
        let focus = evs.iter().rev().find(|e| e["event"] == "focus").cloned();
        app.refresh();
        app.refresh_preview(true);
        if let Some(ev) = focus {
            app.on_event(&ev);
        }
        return;
    }
    for ev in evs.drain(..) {
        if ev["event"] == "disconnected" {
            app.say("lost the nanduti daemon; reconnecting");
            continue;
        }
        app.on_event(&ev);
    }
}

pub fn run(paths: &Paths) -> Result<(), String> {
    let mut app = App::new(paths.clone());
    app.refresh();
    app.refresh_stats();
    app.refresh_preview(true);
    let (tx, rx) = mpsc::channel();
    {
        let paths = paths.clone();
        thread::spawn(move || subscribe(paths, tx));
    }
    let mut term = ratatui::init();
    let mut stats_at = Instant::now();
    let mut preview_at = Instant::now();
    let res = loop {
        let mut pane_box = (0, 0);
        if let Err(e) = term.draw(|f| {
            view::draw(f, &app);
            pane_box = view::preview_box(f.area(), app.split);
        }) {
            break Err(format!("draw: {e}"));
        }
        app.publish_pane_size(pane_box);
        match event::poll(Duration::from_millis(100)) {
            Ok(true) => match event::read() {
                Ok(Event::Key(k)) if k.kind == KeyEventKind::Press => app.key(k),
                Ok(_) => {}
                Err(e) => break Err(format!("read the terminal: {e}")),
            },
            Ok(false) => {}
            Err(e) => break Err(format!("poll the terminal: {e}")),
        }
        drain(&rx, &mut app);
        if stats_at.elapsed() > Duration::from_secs(3) {
            stats_at = Instant::now();
            app.refresh_stats();
        }
        if preview_at.elapsed() > Duration::from_secs(1) {
            preview_at = Instant::now();
            if app.selected().is_some_and(|s| s.running) {
                app.refresh_preview(true);
            }
        }
        if let Some(ext) = app.pending.take() {
            let popup = matches!(ext, External::Script { .. }) && inside_tmux();
            if !popup {
                ratatui::restore();
            }
            let r = external(&ext, paths);
            if !popup {
                term = ratatui::init();
                let _ = term.clear();
            }
            if let Err(e) = r {
                app.say(e);
            }
            if let External::Script { after, .. } = ext {
                app.after(after);
            }
            app.refresh();
            app.refresh_preview(true);
        }
        if app.quit {
            break Ok(());
        }
    };
    ratatui::restore();
    res
}
