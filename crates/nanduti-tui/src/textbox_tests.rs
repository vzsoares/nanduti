use super::*;
use std::time::{Duration, Instant};

const NONE: KeyModifiers = KeyModifiers::NONE;
const CTRL: KeyModifiers = KeyModifiers::CONTROL;

fn root() -> PathBuf {
    std::env::temp_dir().join(format!("nanduti-box-{}", std::process::id()))
}

fn vim(text: &str, line: bool) -> TextBox {
    TextBox::new(text, root(), Some(&SharedRegisters::default()), line)
}

fn press(t: &mut TextBox, code: KeyCode, m: KeyModifiers) -> Edit {
    t.key(KeyEvent::new(code, m))
}

fn keys(t: &mut TextBox, keys: &str) {
    for c in keys.chars() {
        press(t, KeyCode::Char(c), NONE);
    }
}

fn text_of(l: &Line) -> String {
    l.spans.iter().map(|s| s.content.as_ref()).collect()
}

fn shown(t: &TextBox, w: usize, h: usize) -> Vec<String> {
    t.view(w, h).iter().map(|l| text_of(l).trim_end().to_owned()).collect()
}

#[test]
fn the_text_wraps_at_words_and_the_cursor_row_stays_in_view() {
    let t = vim("alpha beta gamma\n\nabcdefghijklmnop", false);
    let want = ["alpha beta", "gamma", "", "abcdefghij", "klmnop"];
    assert_eq!(shown(&t, 10, 8), want);
    assert_eq!(shown(&t, 10, 2), want[3..]);
    let mut full = vim("abcdefghij", false);
    assert_eq!(
        shown(&full, 10, 8),
        ["abcdefghij", ""],
        "the cursor takes a row, not a letter"
    );
    full.paste("\nb", Paste::Terminal);
    full.at = 10;
    assert_eq!(shown(&full, 10, 8), ["abcdefghij", "", "b"]);
    let mut t = vim(&"word\t日本 abcdefgh\n".repeat(60), false);
    for (w, h) in (2..90).step_by(4).flat_map(|w| (1..20).step_by(3).map(move |h| (w, h))) {
        for at in [0, 21, t.doc().snap(t.text.len() / 2), t.text.len()] {
            t.at = at;
            let v = t.view(w, h);
            assert!(v.len() <= h);
            let marked = v.iter().flat_map(|l| &l.spans).filter(|s| s.style == CURSOR).count();
            assert_eq!(marked, 1, "{w}x{h} at {at}");
            assert!(v.iter().all(|l| l.width() <= w.max(2)), "{w}x{h}");
        }
    }
}

#[test]
fn enter_submits_and_ctrl_j_or_alt_enter_breaks_the_line() {
    let mut t = vim("a", false);
    assert_eq!(press(&mut t, KeyCode::Char('j'), CTRL), Edit::Typed);
    assert_eq!(press(&mut t, KeyCode::Enter, KeyModifiers::ALT), Edit::Typed);
    keys(&mut t, "b");
    assert_eq!(t.raw(), "a\n\nb");
    for mode in [Mode::Insert, Mode::Normal, Mode::Visual] {
        assert_eq!(t.mode(), Some(mode));
        assert_eq!(press(&mut t, KeyCode::Enter, NONE), Edit::Submit, "{mode:?}");
        assert_eq!(press(&mut t, KeyCode::Char('d'), CTRL), Edit::Submit, "{mode:?}");
        match mode {
            Mode::Insert => press(&mut t, KeyCode::Esc, NONE),
            _ => press(&mut t, KeyCode::Char('v'), NONE),
        };
    }
    press(&mut t, KeyCode::Esc, NONE);
    keys(&mut t, "r");
    assert_eq!(press(&mut t, KeyCode::Enter, NONE), Edit::Typed, "r takes the enter");
    assert_eq!(t.raw(), "a\n\n\n");

    let mut one = vim("a", true);
    assert_eq!(press(&mut one, KeyCode::Char('j'), CTRL), Edit::Submit);
    press(&mut one, KeyCode::Esc, NONE);
    keys(&mut one, "ob");
    assert_eq!(one.raw(), "a b", "o has no line to open");
}

#[test]
fn a_plain_box_is_one_line_with_a_cursor() {
    let mut t = TextBox::new("one two", root(), None, false);
    for c in ['c', 'v', 'd', 'j'] {
        assert_eq!(press(&mut t, KeyCode::Char(c), CTRL), Edit::Typed);
    }
    assert_eq!(t.raw(), "one two", "a ctrl key types no letter");
    press(&mut t, KeyCode::Left, NONE);
    keys(&mut t, "é");
    assert_eq!(t.raw(), "one twéo");
    t.paste("x\ny", Paste::Terminal);
    assert_eq!(text_of(&t.view_line(40)), "one twéx⏎yo");
    assert_eq!(text_of(&t.view_line(4)), "x⏎yo");
    press(&mut t, KeyCode::End, NONE);
    assert_eq!(text_of(&t.view_line(4)), "⏎yo█");
    t.paste(&"line\n".repeat(9), Paste::Terminal);
    assert!(!t.raw().contains("[Pasted"), "no chips");
    press(&mut t, KeyCode::Char('u'), CTRL);
    assert_eq!(t.raw(), "");
    assert_eq!(press(&mut t, KeyCode::Enter, NONE), Edit::Submit);
    assert_eq!(press(&mut t, KeyCode::Esc, NONE), Edit::Cancel);
}

#[test]
fn a_chip_is_one_character_and_crosses_boxes() {
    let regs = SharedRegisters::default();
    let mut t = TextBox::new("see ", root(), Some(&regs), false);
    let big = "x\ny\nz\n1\n2";
    t.paste(big, Paste::Terminal);
    assert_eq!(t.raw(), "see [Pasted text #1 +5 lines]");
    assert_eq!(t.value(), format!("see {big}"));
    press(&mut t, KeyCode::Backspace, NONE);
    assert_eq!(t.raw(), "see ");
    press(&mut t, KeyCode::Esc, NONE);
    keys(&mut t, "u$ yl");
    assert_eq!(
        t.take_copied().as_deref(),
        Some(big),
        "the clipboard gets the text itself"
    );
    keys(&mut t, "yl");
    let mut other = TextBox::new("", root(), Some(&regs), false);
    press(&mut other, KeyCode::Esc, NONE);
    keys(&mut other, "p");
    assert_eq!(other.value(), big);
    let mut one = TextBox::new("", root(), Some(&regs), true);
    press(&mut one, KeyCode::Esc, NONE);
    keys(&mut one, "p");
    assert_eq!(one.value(), "x y z 1 2");
}

#[test]
fn a_key_in_a_200_kb_text_is_quick() {
    let mut t = vim(&"some words, and ünïcode too. ".repeat(7200), false);
    press(&mut t, KeyCode::Char('a'), NONE);
    let start = Instant::now();
    for _ in 0..5 {
        press(&mut t, KeyCode::Char('a'), NONE);
        t.view(120, 12);
    }
    let one = start.elapsed() / 5;
    eprintln!("a key in 200 KB: {one:?}");
    assert!(one < Duration::from_millis(500), "{one:?}");
}
