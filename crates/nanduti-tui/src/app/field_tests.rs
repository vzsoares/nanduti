use std::cell::RefCell;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::rc::Rc;
use std::sync::Mutex;

use super::*;
use crate::app::{After, POPUP_CLOSED};
use crate::model::{Row, Session};
use crate::textbox::SharedRegisters;

type Calls = Arc<Mutex<Vec<(String, Value)>>>;

/// An app on a made-up daemon that records each call; `refuse` names methods it fails.
struct Rig {
    app: App,
    calls: Calls,
    refuse: Arc<Mutex<Vec<&'static str>>>,
    /// What a refused call answers, when not `<method> refused`.
    error: Arc<Mutex<Option<&'static str>>>,
    copied: Rc<RefCell<Vec<String>>>,
    dir: PathBuf,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn settings() -> Value {
    json!([{ "key": "a", "value": "1" }, { "key": "b", "value": "2" }, { "key": "c", "value": "3" }])
}

fn rig() -> Rig {
    static N: AtomicU64 = AtomicU64::new(0);
    // Short: a socket path has room for about 100 bytes.
    let dir = PathBuf::from(format!(
        "/tmp/ndf-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let paths = Paths {
        home: dir.join("h"),
        socket_name: "nanduti-test".into(),
    };
    let socket = paths.daemon_socket();
    fs::create_dir_all(socket.parent().unwrap()).unwrap();
    let listener = UnixListener::bind(&socket).unwrap();
    let calls = Calls::default();
    let refuse = Arc::new(Mutex::new(Vec::new()));
    let error = Arc::new(Mutex::new(None));
    let (log, no, why) = (Arc::clone(&calls), Arc::clone(&refuse), Arc::clone(&error));
    thread::spawn(move || {
        for conn in listener.incoming().map_while(Result::ok) {
            let mut out = conn.try_clone().unwrap();
            for line in BufReader::new(conn).lines().map_while(Result::ok) {
                let v: Value = serde_json::from_str(&line).unwrap();
                let method = v["method"].as_str().unwrap().to_owned();
                let result = match method.as_str() {
                    "settings.list" => settings(),
                    "limits" => json!({ "max_message_bytes": 20_000 }),
                    "spawn" if v["params"]["name"] == "" => json!({ "name": "claude-ab12" }),
                    "spawn" => json!({ "name": v["params"]["name"] }),
                    "delete-group" => json!({ "removed": ["work", "work/api"], "moved": ["18ee0246", "d11d6622"] }),
                    _ => json!({}),
                };
                let reply = if no.lock().unwrap().contains(&method.as_str()) {
                    let why = why.lock().unwrap().map(str::to_owned);
                    json!({ "error": { "message": why.unwrap_or_else(|| format!("{method} refused")) } })
                } else {
                    json!({ "result": { "json": result, "text": "" } })
                };
                log.lock().unwrap().push((method, v["params"].clone()));
                writeln!(out, "{reply}").unwrap();
            }
        }
    });
    let mut app = App::new(paths);
    let copied = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&copied);
    app.copy = Box::new(move |t| sink.borrow_mut().push(t.to_owned()));
    app.clip = Arc::new(|_, _| Ok(Data::default()));
    app.vim = Some(SharedRegisters::default());
    app.snap.sessions.push(Session {
        id: "s0".into(),
        name: "one".into(),
        running: true,
        ..Session::default()
    });
    app.rows = vec![Row::Session {
        id: "s0".into(),
        depth: 0,
    }];
    Rig {
        app,
        calls,
        refuse,
        error,
        copied,
        dir,
    }
}

impl Rig {
    fn press(&mut self, keys: &str) {
        for c in keys.chars() {
            self.app.key(KeyEvent::from(match c {
                '\x1b' => KeyCode::Esc,
                '\n' => KeyCode::Enter,
                c => KeyCode::Char(c),
            }));
        }
    }

    fn ctrl(&mut self, c: char) {
        self.app.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
    }

    /// The open field's text and note; None once it closed.
    fn field(&mut self) -> Option<(String, String)> {
        self.app.field().map(|f| (f.text.raw().to_owned(), f.note().to_owned()))
    }

    fn text(&mut self) -> String {
        self.field().map(|f| f.0).unwrap_or_default()
    }

    fn note(&mut self) -> String {
        self.field().map(|f| f.1).unwrap_or_default()
    }

    /// The texts typed into a session.
    fn sent(&self) -> Vec<String> {
        let calls = self.calls.lock().unwrap();
        let typed = calls.iter().filter(|c| c.0 == "tui.type");
        typed.map(|c| c.1["text"].as_str().unwrap().to_owned()).collect()
    }

    fn file(&self, name: &str, bytes: usize) -> String {
        let p = self.dir.join(name);
        fs::write(&p, vec![b'x'; bytes]).unwrap();
        p.display().to_string()
    }

    /// The copies under the attach folder.
    fn copies(&self) -> usize {
        let drafts = fs::read_dir(attach_root(&self.app.paths).join("draft"));
        let files = |d: fs::DirEntry| fs::read_dir(d.path()).map_or(0, Iterator::count);
        drafts.into_iter().flatten().flatten().map(files).sum()
    }

    fn read_done(&mut self) {
        let start = Instant::now();
        while !self.app.poll_clipboard() {
            assert!(start.elapsed() < Duration::from_secs(5), "no clipboard answer");
            thread::sleep(Duration::from_millis(2));
        }
    }
}

#[test]
fn a_paste_keeps_newlines_only_in_a_multiline_field() {
    let text = "\r\none\ttwo\r\nthree\x1b\r";
    assert_eq!(pasted_text(text, true), "\none\ttwo\nthree\n");
    assert_eq!(pasted_text(text, false), "one two three");
}

/// Every field of the list, as the key that opens it and the call enter makes.
const FIELDS: [(&str, &str); 9] = [
    (" ", "tui.type"),
    ("r", "tui.rename"),
    ("m", "move"),
    ("f", "spawn"),
    ("g", "create-group"),
    ("Gr", "rename-group"),
    ("GG", "tui.group-set"),
    ("n", "tui.launch-defaults"),
    ("/", ""),
];

/// Opens one of [`FIELDS`]; a leading `G` puts a group under the cursor first.
fn open(r: &mut Rig, key: &str) {
    if let Some(key) = key.strip_prefix('G') {
        r.app.rows = vec![Row::Group {
            path: "work".into(),
            depth: 0,
            count: 0,
            folded: false,
        }];
        return r.press(key);
    }
    r.press(key);
}

#[test]
fn every_field_takes_vim_keys_and_a_second_esc_to_drop_a_change() {
    for (key, method) in FIELDS {
        let mut r = rig();
        open(&mut r, key);
        assert!(r.field().is_some(), "{key}");
        r.press("\x1b");
        assert!(r.field().is_some(), "{key}: esc in insert mode stays");
        r.press("\x1b");
        assert!(r.field().is_none(), "{key}: unchanged, one esc leaves");

        open(&mut r, key);
        r.ctrl('u');
        r.press("ab cd\x1bbvd");
        assert_eq!(r.text(), "ab d", "{key}");
        r.press("\x1b");
        assert_eq!(r.note(), "esc again drops the change", "{key}");
        r.press("u");
        assert_eq!((r.text().as_str(), r.note().as_str()), ("ab cd", ""), "{key}");
        r.press("\x1bl\x1b");
        assert!(r.field().is_some(), "{key}: a key takes the warning back");
        r.press("\x1b");
        assert!(r.field().is_none(), "{key}");
        assert!(r.calls.lock().unwrap().is_empty(), "{key}: nothing ran");

        open(&mut r, key);
        r.ctrl('u');
        r.press("ab cd\x1b\n");
        assert!(r.field().is_none(), "{key}: enter in normal mode");
        let first = r.calls.lock().unwrap().first().map(|c| c.0.clone());
        assert_eq!(first.unwrap_or_default(), method, "{key}");
    }
}

/// The daemon's refusals, as it words them.
#[test]
fn a_refusal_is_worded_for_a_person() {
    for (key, method, daemon, shown) in [
        (
            "f\n",
            "spawn",
            "session s0 has no conversation to fork yet",
            "one has no conversation to fork yet",
        ),
        (
            "mx\n",
            "move",
            "group \"x\" does not exist; call agent-manager groups for the existing ones or agent-manager create-group to add it",
            "no group \"x\": g makes one",
        ),
        (
            "f\n",
            "spawn",
            "a session named \"one-fork\" already runs in the root group (id 18ee0246); message it with agent-manager send or pick another name",
            "\"one-fork\" already runs in the root group: pick another name",
        ),
        (
            " hi\n",
            "tui.type",
            "session s0 is not running; revive it with agent-manager revive first",
            "one is not running: v in the list revives it",
        ),
        (
            " hi\n",
            "tui.type",
            "session s0 was asleep and did not come back in time, so nothing was typed into it; open it to see why",
            "one was asleep and did not come back in time, so nothing was typed into it; open it to see why",
        ),
    ] {
        let mut r = rig();
        r.refuse.lock().unwrap().push(method);
        *r.error.lock().unwrap() = Some(daemon);
        r.press(key);
        assert_eq!(r.note(), shown);
        assert!(!r.text().is_empty(), "{key}: the box keeps the text");
    }
}

/// The flash line after `keys`, with `method` refused in the daemon's words.
fn flash(r: &mut Rig, keys: &str, refusal: Option<(&'static str, &'static str)>) -> String {
    r.refuse.lock().unwrap().extend(refusal.map(|x| x.0));
    *r.error.lock().unwrap() = refusal.map(|x| x.1);
    r.press(keys);
    r.app.flash_text().unwrap_or_default().to_owned()
}

#[test]
fn the_list_answers_without_ids_or_agent_words() {
    let still = "session s0 is still running; revive brings back an agent that exited";
    assert_eq!(
        flash(&mut rig(), "v", Some(("tui.revive", still))),
        "one is already running"
    );
    let gone = flash(&mut rig(), "Ry", Some(("tui.restart", "no session s0")));
    assert_eq!(gone, "that session is gone");

    let mut r = rig();
    r.press("f");
    r.ctrl('u');
    assert_eq!(flash(&mut r, "\n", None), "forked one into claude-ab12");

    let mut r = rig();
    open(&mut r, "Gd");
    let deleted = flash(&mut r, "y", None);
    assert_eq!(
        deleted,
        "deleted group work and 1 under it; 2 session(s) moved to the root group"
    );
}

#[test]
fn a_terminal_row_refuses_what_only_agents_have() {
    for (key, shown) in [
        ("m", "one is a terminal: only agent sessions move"),
        ("f", "one is a terminal: it has no conversation to fork"),
        ("Ry", "one is a terminal: it has no conversation to restart"),
        ("v", "one is already running"),
    ] {
        let mut r = rig();
        r.app.snap.sessions[0].terminal = true;
        assert_eq!(flash(&mut r, key, None), shown);
        assert!(r.field().is_none(), "{key}");
        assert!(r.calls.lock().unwrap().is_empty(), "{key}: the daemon was asked");
    }
}

#[test]
fn review_comments_a_stopped_session_refused_are_kept() {
    let mut r = rig();
    let file = r.dir.join("s0.comments");
    fs::write(&file, "# head\na.rs:1: why\n").unwrap();
    r.refuse.lock().unwrap().push("tui.review-send");
    *r.error.lock().unwrap() = Some("session s0 is not running; revive it first");
    r.app.after(After::Review {
        id: "s0".into(),
        repo: r.dir.display().to_string(),
        file: file.clone(),
        subject: "x".into(),
    });
    assert_eq!(
        r.app.flash_text(),
        Some("one is not running: v in the list revives it; your comments are kept: ctrl+r opens them again")
    );
    assert!(fs::read_to_string(&file).unwrap().contains("a.rs:1: why"));
}

#[test]
fn the_y_menu_copies_through_the_app_clipboard() {
    let mut r = rig();
    r.app.snap.sessions[0].name = "olá".into();
    assert_eq!(flash(&mut r, "yn", None), "copied the name");
    assert_eq!(*r.copied.borrow(), ["olá"]);
}

#[test]
fn ctrl_c_leaves_the_mode_then_quits_and_types_nothing() {
    let mut r = rig();
    r.press("rx");
    r.ctrl('c');
    assert_eq!(r.text(), "onex");
    assert!(!r.app.quit);
    r.ctrl('c');
    assert_eq!(r.note(), "unsent text: ctrl+c again to quit");
    assert!(!r.app.quit);
    r.ctrl('c');
    assert!(r.app.quit);

    let mut plain = rig();
    plain.app.vim = None;
    plain.press("r");
    plain.ctrl('c');
    assert_eq!(plain.text(), "one");
    assert!(plain.app.quit, "nothing typed: no question");
}

#[test]
fn a_setting_goes_back_to_its_row() {
    for vim in [true, false] {
        let mut r = rig();
        if !vim {
            r.app.vim = None;
        }
        let row = |r: &Rig| match &r.app.mode {
            Mode::Settings { sel, rows } => Some((*sel, rows.len())),
            _ => None,
        };
        r.press("sj\n");
        assert_eq!(r.text(), "2");
        r.press(if vim { "\x1b\x1b" } else { "\x1b" });
        assert_eq!(row(&r), Some((1, 3)), "esc leaves the line, not the settings");
        r.press("\n9\n");
        assert_eq!(row(&r), Some((1, 3)));
        r.press("\n");
        assert_eq!(row(&r), Some((1, 3)), "the same enter opens nothing");
        let calls = r.calls.lock().unwrap();
        let set: Vec<&Value> = calls
            .iter()
            .filter(|c| c.0 == "tui.settings-set")
            .map(|c| &c.1)
            .collect();
        assert_eq!(set, [&json!({ "field": "b", "value": "29" })]);
    }
}

#[test]
fn a_refused_text_stays_in_its_field() {
    for (key, method) in FIELDS.into_iter().filter(|f| !matches!(f.0, "/" | "n")) {
        let mut r = rig();
        r.refuse.lock().unwrap().push(method);
        open(&mut r, key);
        r.ctrl('u');
        r.press("ab\n");
        assert_eq!(r.field(), Some(("ab".into(), format!("{method} refused"))), "{key}");
    }
}

#[test]
fn a_prompt_to_a_stopped_or_archived_session_names_it() {
    let mut r = rig();
    r.refuse.lock().unwrap().push("tui.type");
    *r.error.lock().unwrap() = Some("session s0 is not running; revive it with agent-manager revive first");
    r.press(" hi\n");
    assert_eq!(r.note(), "one is not running: v in the list revives it");
    r.app.snap.sessions.clear();
    r.press("\n");
    assert_eq!(
        r.field(),
        Some(("hi".into(), "one is no longer in the list: nothing was sent".into()))
    );
}

#[test]
fn an_esc_read_together_with_the_next_key_is_both() {
    let alt = |r: &mut Rig, c| r.app.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::ALT));
    let mut r = rig();
    r.press(" keep this text");
    alt(&mut r, '0');
    r.press("D");
    assert_eq!(r.text(), "");
    r.press("uv");
    alt(&mut r, 'x');
    assert_eq!(r.text(), "eep this text", "out of visual mode, then one letter");
    // From normal mode it would leave the field and kill the session.
    r.press("u");
    alt(&mut r, 'x');
    assert!(r.field().is_some());
}

#[test]
fn the_enter_that_sent_a_prompt_does_not_attach() {
    let mut r = rig();
    r.press(" hi\n\n\n");
    assert_eq!(r.sent(), ["hi"]);
    assert!(r.app.pending.is_none());
    r.press("k\n");
    assert!(r.app.pending.take().is_some(), "after another key enter is the list's");
    r.press(" hi");
    r.ctrl('d');
    r.ctrl('d');
    assert_eq!(r.sent(), ["hi", "hi"]);
    assert!(matches!(r.app.mode, Mode::List), "the list deletes on d");
}

#[test]
fn a_dragged_file_and_a_long_paste_are_chips_and_arrive_whole() {
    let mut r = rig();
    let shot = r.file("my shot.png", 2048);
    let long = "a line\r".repeat(9);
    r.press(" see ");
    r.app.paste(&shot.replace(' ', "\\ "));
    r.app.paste(&long);
    assert_eq!(r.text(), "see [Image #1: my shot.png · 2 KB] [Pasted text #2 +9 lines]");
    // Gone, and back with one undo.
    r.press("\x1bbx");
    assert!(!r.text().contains("Image"), "{}", r.text());
    assert_eq!(r.copies(), 1);
    r.press("u\n");
    assert!(r.field().is_none());
    let sent = r.sent();
    let (head, rest) = sent[0].split_once("[Attached: ").unwrap();
    let (path, rest) = rest.split_once(" (2 KB)]\n").unwrap();
    assert_eq!(head, "see\n");
    assert_eq!(rest, "a line\n".repeat(9).trim_end());
    assert_eq!(fs::read(path).unwrap().len(), 2048);

    r.press("k ");
    r.app.paste(&shot);
    assert_eq!(r.copies(), 2);
    r.press("\x1b\x1b\x1b");
    assert_eq!(r.copies(), 1, "a prompt that was left takes its copies along");
}

#[test]
fn a_path_that_cannot_be_attached_is_pasted_as_text() {
    let mut r = rig();
    let dir = r.dir.join("repo");
    fs::create_dir(&dir).unwrap();
    let big = r.file("big.log", 0);
    fs::File::options()
        .write(true)
        .open(&big)
        .unwrap()
        .set_len(11 << 20)
        .unwrap();
    for path in [dir.display().to_string(), big] {
        r.press(" at ");
        r.app.paste(&path);
        assert_eq!(r.text(), format!("at {path}"));
        assert!(r.note().starts_with("pasted as text: "), "{}", r.note());
        r.press("\x1b\x1b\x1b");
    }
    assert_eq!(r.copies(), 0);
}

#[test]
fn one_line_fields_take_a_path_as_text_and_no_files() {
    let mut r = rig();
    let shot = r.file("a.png", 3);
    r.press("g");
    r.app.paste(&format!("{shot}\r"));
    assert_eq!(r.text(), shot);
    let png = shot.clone();
    r.app.clip = Arc::new(move |_, _| {
        Ok(Data {
            files: vec![png.clone()],
            ..Data::default()
        })
    });
    r.ctrl('v');
    r.read_done();
    assert_eq!(
        r.field(),
        Some((shot, "not pasted: this field takes text, not files".into()))
    );
}

#[test]
fn ctrl_v_puts_a_clipboard_image_in_and_enter_waits_for_it() {
    let mut r = rig();
    let (go, wait) = mpsc::channel::<()>();
    let wait = Mutex::new(wait);
    r.app.clip = Arc::new(move |dir, _| {
        let _ = wait.lock().unwrap().recv();
        let png = dir.join("clip.png");
        fs::write(&png, "PNG").unwrap();
        Ok(Data {
            image: Some(png),
            ..Data::default()
        })
    });
    r.press(" look ");
    r.ctrl('v');
    assert_eq!(r.note(), READING);
    r.press("\n");
    assert_eq!(r.note(), READING_SEND);
    assert!(r.sent().is_empty(), "it would go without the image");
    go.send(()).unwrap();
    r.read_done();
    assert_eq!(r.text(), "look [Image #1: screenshot.png · 3 B] ");

    // In normal mode the keys wait for what they act on.
    r.press("\x1b");
    r.ctrl('v');
    r.press("x\n");
    assert!(r.text().contains("#1"));
    go.send(()).unwrap();
    r.read_done();
    assert!(r.sent().is_empty());
    r.press("u\n");
    assert!(r.sent()[0].starts_with("look\n[Attached: "), "{:?}", r.sent());

    // Left meanwhile: nothing lands anywhere.
    r.press("k ");
    r.ctrl('v');
    r.press("\x1b\x1b");
    assert!(r.field().is_none());
    drop(go);
    assert!(!r.app.poll_clipboard());
}

#[test]
fn ctrl_j_waits_for_the_clipboard_where_it_would_send() {
    let mut r = rig();
    r.app.clip = Arc::new(|_, _| {
        Ok(Data {
            text: "PASTED".into(),
            ..Data::default()
        })
    });
    r.press("r\x1b");
    r.ctrl('v');
    r.ctrl('j');
    r.read_done();
    assert_eq!(
        r.field(),
        Some(("onePASTED".into(), "pasted: enter again to send".into()))
    );
    assert!(r.calls.lock().unwrap().is_empty());
}

#[test]
fn an_empty_or_failed_clipboard_says_so() {
    let mut r = rig();
    r.press(" hi");
    r.app.paste("");
    r.read_done();
    assert!(r.note().starts_with(EMPTY));
    r.app.clip = Arc::new(|_, _| Err(Error::Failed("no\x1b tool".into())));
    r.ctrl('v');
    r.read_done();
    assert!(r.note().starts_with("clipboard read failed: no  tool"), "{}", r.note());
    assert_eq!(r.text(), "hi");
    assert_eq!(whose("none", true), format!("none; {SSH}"));
}

#[test]
fn a_yank_goes_to_another_field_and_to_the_clipboard() {
    let mut r = rig();
    r.press("ro\x1b yyyiw\x1b\x1b");
    assert_eq!(*r.copied.borrow(), ["oneo\n"]);
    r.press(" \x1bp");
    assert_eq!(r.text(), "oneo");
}

#[test]
fn a_message_over_the_cap_is_refused_in_the_box() {
    let mut r = rig();
    r.press(" ");
    r.app.paste(&"x".repeat(20_001));
    r.press("\n");
    assert!(
        r.note()
            .starts_with("message is 20001 bytes, over the 20000 byte limit")
    );
    assert!(r.sent().is_empty());
    r.press("\x1bx\x1b\x1b");
    assert!(r.field().is_none());
}

#[test]
fn a_focus_request_leaves_an_open_field_alone() {
    let mut r = rig();
    r.press(" half a thought");
    r.app.on_event(&json!({ "event": "focus", "id": "s0", "enter": true }));
    assert_eq!(r.text(), "half a thought");
    assert!(r.app.pending.is_none());
}

#[test]
fn a_focus_closes_the_help_and_holds_its_keys() {
    let mut r = rig();
    r.press("?");
    // The fake daemon has no sessions; refused, the refresh keeps the rig's.
    r.refuse.lock().unwrap().push("tui.snapshot");
    r.app.on_event(&json!({ "event": "focus", "id": "s0" }));
    assert!(matches!(r.app.mode, Mode::List));
    r.press("qjk \x1b?");
    assert!(!r.app.quit && matches!(r.app.mode, Mode::List));
}

#[test]
fn a_field_or_prompt_opened_after_a_focus_closed_the_help_gets_its_keys() {
    let mut r = rig();
    // A clock that stands still: every key is inside the first second.
    let now = Instant::now();
    r.app.mono = Box::new(move || now);
    r.refuse.lock().unwrap().push("tui.snapshot");
    let focus = |r: &mut Rig| {
        r.press("?");
        r.app.on_event(&json!({ "event": "focus", "id": "s0" }));
    };
    focus(&mut r);
    r.press("/quick");
    assert_eq!(r.text(), "quick");
    r.press("\n");
    for cancel in ["\x1b", "q"] {
        focus(&mut r);
        r.press("x");
        assert!(matches!(r.app.mode, Mode::Confirm { .. }));
        r.press(cancel);
        assert!(matches!(r.app.mode, Mode::List), "{cancel:?}");
    }
}

#[test]
fn the_search_follows_undo_and_the_editor() {
    let mut r = rig();
    r.press("/one\x1b");
    assert_eq!(r.app.search, "one");
    r.press("3ix");
    r.ctrl('c');
    assert_eq!(r.text().matches('x').count(), 3);
    let text = r.text();
    assert_eq!(r.app.search, text, "ctrl+c ends a counted insert too");
    r.press("uu");
    assert_eq!(r.app.search, "");
    r.app.edited(Edited::Saved("on\n".into()));
    assert_eq!(r.app.search, "on");
    r.press("\n");
    assert_eq!(r.app.search, "on");
    r.press("/\x1b\x1b");
    assert_eq!(r.app.search, "", "esc clears the search");
}

/// Presses ctrl+g and runs `editor`, a shell script, on the text it asked for.
fn edit_with(r: &mut Rig, editor: &str) {
    r.ctrl('g');
    let Some(External::Edit { text }) = r.app.pending.take() else {
        panic!("ctrl+g asked for no editor");
    };
    let dir = edit_dir(&r.app.paths);
    let bin = r.dir.join("editor");
    fs::write(&bin, editor).unwrap();
    let editor = format!("sh {}", bin.display());
    let done = crate::editor::edit(&text, &dir, &editor, None, &mut |cmd| cmd.status());
    r.app.edited(done);
}

#[test]
fn ctrl_g_round_trips_chips_and_accents_and_never_submits() {
    let mut r = rig();
    let shot = r.file("a.png", 3);
    let long = "çedilha\n".repeat(9);
    r.press(" olá ");
    r.app.paste(&shot);
    r.app.paste(&long);
    let before = r.text();
    edit_with(&mut r, "grep -q 'çedilha' \"$1\" || exit 3\nprintf 'fim\\n' >>\"$1\"");
    assert_eq!(r.text(), format!("{before}\nfim"), "{}", r.note());
    assert!(r.sent().is_empty());
    r.press("\x1bu");
    assert_eq!(r.text(), before, "one undo");

    edit_with(&mut r, "exit 1");
    assert_eq!(
        r.field(),
        Some((before.clone(), "the editor exited 1: text unchanged".into()))
    );
    // As nvim ends on SIGTERM.
    edit_with(&mut r, "echo saved >\"$1\"; exit 1");
    assert_eq!(r.text(), before);
    assert!(
        r.note()
            .starts_with("the editor exited 1: text unchanged; your save is in ")
    );
    edit_with(&mut r, "echo saved >\"$1\"; kill -9 $$");
    assert_eq!(r.text(), before);
    let kept = r.note().rsplit('/').next().unwrap().to_owned();
    let dir = edit_dir(&r.app.paths);
    assert_eq!(fs::read_to_string(dir.join(kept)).unwrap(), "saved\n");
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 2, "only the kept saves stay");
    edit_with(&mut r, ": >\"$1\"");
    assert_eq!(r.text(), "");
    r.press("u\n");
    assert!(r.sent()[0].contains("[Attached: "), "the file came back with the undo");
}

#[test]
fn without_vim_the_fields_are_plain() {
    let mut r = rig();
    r.app.vim = None;
    r.press(" hi");
    r.app.paste("a\rb");
    r.app.paste("");
    r.ctrl('g');
    assert!(r.app.pending.is_none());
    r.press("!\n");
    assert_eq!(r.sent(), ["hia\nb!"]);
    r.press("k x\x1b");
    assert!(r.field().is_none(), "one esc leaves");
}

type Case<'a> = (&'a dyn Fn(PathBuf) -> After, Result<bool, String>);

#[test]
fn a_cancel_keeps_a_saved_prompt_and_says_where_in_one_short_line() {
    let spawn = |file| After::Spawn {
        name: "n".into(),
        group: String::new(),
        directory: String::new(),
        file,
        tool: String::new(),
        yolo: false,
        args: String::new(),
        env: String::new(),
    };
    let switch = |file| After::Switch { id: "s0".into(), file };
    let cases: [Case; 5] = [
        (&spawn, Ok(false)),
        (&spawn, Err("the editor popup did not open".into())),
        (&switch, Ok(false)),
        (&switch, Err("run the editor: no such file or directory".into())),
        (&switch, Err(POPUP_CLOSED.into())),
    ];
    for (after, ran) in cases {
        let mut r = rig();
        let file = r.dir.join("prompt.md");
        fs::write(&file, "the work\n#! tool: claude\n").unwrap();
        r.app.finished(after(file.clone()), ran);
        assert!(!file.exists());
        let said = r.app.flash.take().expect("a line").0;
        // The status line has one space of margin.
        assert!(said.chars().count() < 80, "{said}");
        let (_, kept) = said.split_once("saved as ").expect("where");
        assert!(kept.starts_with("edit/kept-"), "{said}");
        let text = fs::read_to_string(r.app.paths.home.join(kept)).unwrap();
        assert!(text.starts_with("the work"));
        let calls = r.calls.lock().unwrap();
        assert!(!calls.iter().any(|c| c.0 == "spawn" || c.0 == "switch"));
    }
}
