//! No Claude hook fires when a prompt is answered, so while a session is
//! `waiting` its pane is re-read to see whether the prompt is still there.

use std::collections::HashMap;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crate::{Daemon, delivery, lock};

/// Under the main loop's wait, or a sample would slip a whole turn of it.
const EVERY: Duration = Duration::from_millis(1500);
/// Samples a marked end of turn has to hold.
const ENDED_SAMPLES: u8 = 2;
/// Samples with output moving, without which it is no turn.
const MOVING_SAMPLES: u8 = 2;
/// Samples an unmarked screen has to stay still to count as at rest.
const STILL_SAMPLES: u8 = 5;
/// Lines Claude's status line and mode line take under the composer.
const FOOTER_MAX: usize = 12;

#[derive(Debug, Default)]
pub(crate) struct Prompts {
    seen: HashMap<String, Seen>,
    polled: Option<Instant>,
}

#[derive(Debug, Default)]
struct Seen {
    mark: delivery::StatusMark,
    above: Option<u64>,
    ended: u8,
    moved: u8,
    still: u8,
}

/// Claude's composer and the output over it.
#[derive(Debug)]
struct Composer<'a> {
    above: &'a [String],
    footer: &'a [String],
}

/// What the bottom of a Claude screen holds.
#[derive(Debug)]
enum Screen<'a> {
    Composer(Composer<'a>),
    Dialog,
    /// Neither is recognised.
    Unknown,
}

/// Footers only a dialog, or a view hiding one, shows.
const HINTS: [&str; 5] = [
    "esc to cancel",
    "enter to confirm",
    "enter to select",
    "enter to submit",
    "dialog waiting",
];

/// The last `n` non-blank lines as one, since narrow panes wrap the hints.
fn tail(lines: &[String], n: usize) -> String {
    let mut tail: Vec<&str> = lines
        .iter()
        .rev()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .take(n)
        .collect();
    tail.reverse();
    tail.join(" ").to_lowercase()
}

/// A long session name in a narrow pane leaves only the rule's last `─`.
fn rule(line: &str) -> bool {
    line.starts_with("───") || line.ends_with(" ─")
}

fn read(lines: &[String]) -> Screen<'_> {
    let end = lines.iter().rposition(|l| !l.trim().is_empty()).map_or(0, |i| i + 1);
    let lines = &lines[..end];
    let mut rules = (0..lines.len()).rev().filter(|&i| rule(&lines[i]));
    let pair = rules.next().zip(rules.next());
    // With a draft typed, the composer stays under the open dialog, whatever
    // mode it is in. The hint has to end what is above it: a reply may only
    // quote it.
    if let Some((_, top)) = pair {
        let held = tail(&lines[..top], 4);
        if held.contains("clear your message to answer") && held.ends_with("to stash") {
            return Screen::Dialog;
        }
    }
    // Dialog options are indented; the composer's `❯` is not.
    let boxed = pair.filter(|&(_, top)| lines.get(top + 1).is_some_and(|l| l.starts_with('❯')));
    if let Some((bottom, top)) = boxed {
        let (above, footer) = (&lines[..top], &lines[bottom + 1..]);
        if HINTS.iter().any(|h| tail(footer, footer.len()).contains(h)) {
            return Screen::Dialog;
        }
        if footer.len() <= FOOTER_MAX {
            return Screen::Composer(Composer { above, footer });
        }
    }
    let bottom = tail(lines, 6);
    let option = lines.iter().rev().take(12).any(|l| {
        l.starts_with(' ')
            && l.trim_start()
                .strip_prefix("❯ ")
                .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
    });
    if option || HINTS.iter().any(|h| bottom.contains(h)) {
        Screen::Dialog
    } else {
        Screen::Unknown
    }
}

/// Whether a dialog is on screen, so nothing may be typed or ended.
pub(crate) fn dialog_open(lines: &[String]) -> bool {
    matches!(read(lines), Screen::Dialog)
}

impl Composer<'_> {
    /// The interrupt hint, or the spinner: a typed draft hides the hint.
    fn busy(&self) -> bool {
        self.footer.iter().any(|l| l.contains("esc to interrupt"))
            || self
                .above
                .iter()
                .rev()
                .filter(|l| !l.trim().is_empty())
                .take(12)
                .any(|l| spinner(l))
    }

    /// A refused or cancelled prompt ends the turn with no hook.
    fn ended(&self) -> bool {
        let mut shown = self.above.iter().rev().filter(|l| !l.trim().is_empty());
        // Claude pads `⎿` with a no-break space.
        shown.clone().next().is_some_and(|l| {
            l.trim_start()
                .strip_prefix('⎿')
                .is_some_and(|rest| rest.trim_start().starts_with("Interrupted ·"))
        }) || shown
            .find(|l| !l.starts_with(' '))
            .is_some_and(|l| l.starts_with("⏺ Declined to answer"))
    }

    fn hash(&self) -> u64 {
        let mut h = DefaultHasher::new();
        self.above.hash(&mut h);
        h.finish()
    }
}

fn spinner(line: &str) -> bool {
    let mut chars = line.chars();
    chars.next().is_some_and(|c| "·✢✳✶✻✽*".contains(c))
        && chars.next().is_some_and(char::is_whitespace)
        && line.contains('…')
}

/// The status word to write once the prompt is closed; `None` keeps it red.
fn judge(seen: &mut Seen, lines: &[String]) -> Option<&'static str> {
    let Screen::Composer(c) = read(lines) else {
        *seen = Seen {
            mark: seen.mark.take(),
            ..Seen::default()
        };
        return None;
    };
    if c.busy() {
        return Some("working");
    }
    let above = c.hash();
    let changed = seen.above.replace(above).is_some_and(|before| before != above);
    if c.ended() {
        seen.ended += 1;
        return (seen.ended >= ENDED_SAMPLES).then_some("idle");
    }
    seen.ended = 0;
    if changed {
        seen.moved += 1;
        seen.still = 0;
        return (seen.moved >= MOVING_SAMPLES).then_some("working");
    }
    seen.moved = 0;
    seen.still += 1;
    (seen.still >= STILL_SAMPLES).then_some("idle")
}

/// Re-reads the pane of every Claude session that is `waiting`, every [`EVERY`].
pub(crate) fn poll(d: &Daemon) {
    if !d.prompting.load(Ordering::Relaxed) {
        return;
    }
    let mut prompts = lock(&d.prompts);
    if prompts.polled.is_some_and(|t| t.elapsed() < EVERY) {
        return;
    }
    prompts.polled = Some(Instant::now());
    // Cleared before the read: a prompt that opens during it sets it again.
    d.prompting.store(false, Ordering::Relaxed);
    let rows = d.store().sessions(false).unwrap_or_default();
    let open: Vec<_> = rows
        .into_iter()
        .filter(|s| s.tool == "claude" && s.status == "waiting" && !s.sleeping && d.running(&s.id))
        .collect();
    prompts.seen.retain(|id, _| open.iter().any(|s| &s.id == id));
    if !open.is_empty() {
        d.prompting.store(true, Ordering::Relaxed);
    }
    for s in &open {
        let mark = delivery::status_mark(d, s);
        let Ok(lines) = d.tmux(&["capture-pane", "-p", "-t", &Daemon::target(&s.id)]) else {
            continue;
        };
        let seen = prompts.seen.entry(s.id.clone()).or_default();
        // A newer hook write is a newer prompt: start over.
        if seen.mark != mark {
            *seen = Seen {
                mark: mark.clone(),
                ..Seen::default()
            };
        }
        let Some(word) = judge(seen, &lines) else {
            continue;
        };
        if delivery::status_mark(d, s) != mark || !d.agent_alive(s) {
            continue;
        }
        match fs::write(d.status_file_for(s), word) {
            Ok(()) => d.reconcile(s),
            Err(e) => crate::log(format_args!("status file of {}: {e}", s.id)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Screens from Claude Code 2.1.357 and 2.1.358, paths shortened.
    const RULE: &str = "────────────────────────────────────────";
    const PERMISSION: &str = "⏺ Bash(touch a.txt && sleep 90)\n  ⎿  Waiting…\n\n{RULE}\n Bash command\n╌╌╌╌╌╌╌╌\n touch a.txt && sleep 90\n╌╌╌╌╌╌╌╌\n Do you want to proceed?\n ❯ 1. Yes\n   2. No\n\n tab to amend · esc to cancel";
    const QUESTION: &str = "❯ ask me\n\n{RULE}\n  Ask · Color\n  Red or blue?\n  ❯ 1. Red\n    2. Blue\n  ↑/↓ to navigate · enter to select · esc to cancel";
    const FORM: &str = "{RULE}\n  MCP server “fake” requests your input\n  Name?\n  ❯ name:  Type something…\n    Accept    Decline\n  ↑/↓ to navigate · backspace to unset · esc to cancel";
    const RUNNING: &str = "  Bash(touch a.txt && sleep 90)\n  ⎿  Running… (42s · timeout 2m)\n\n· Burrowing… (57s · ↓ 117 tokens)\n\n{RULE}\n❯\u{a0}\n{RULE}\n  ⏸ manual mode on · esc to interrupt";
    const RUNNING_DRAFT: &str =
        "  ⎿  Running… (42s)\n\n✻ Burrowing… (57s)\n\n{RULE}\n❯ some draft\n{RULE}\n  ⏸ manual mode on";
    const STREAMING_DRAFT: &str = "  2997\n  2998\n\n{RULE}\n❯ some draft\n{RULE}\n  ⏸ manual mode on";
    const REFUSED: &str = "⏺ Bash(touch b.txt)\n  ⎿ \u{a0}Interrupted · What should Claude do instead?\n\n{RULE}\n❯\u{a0}\n{RULE}\n  ⏸ manual mode on · ? for shortcuts\n\n\n";
    const DECLINED: &str = "⏺ Declined to answer Claude's questions:\n  ⎿  · Red or blue? (Red / Blue)\n\n{RULE}\n❯\u{a0}\n{RULE}\n  ⏸ manual mode on · ? for shortcuts";

    #[test]
    fn a_tall_status_line_does_not_hide_the_composer() {
        let status = "\n   ▄▄▄▄   work\n  ▄▀▀▀▀▄  ctx:9%\n   ▀▀▀▀   quota:34% idle\n  -- INSERT -- ⏸ manual mode on\n   ◐ medium · /effort\n  update available\n";
        let refused = format!("{}{status}", REFUSED.trim_end());
        assert_eq!(samples(&[refused.as_str(); 2]), [None, Some("idle")]);
    }

    // A draft typed before the prompt keeps the composer under it: 200x50,
    // 100x40 and 40x12.
    const STATUS: &str =
        "   ▀▀▀▀   work\n  ▀▀▀▀▀▀  Haiku 5.5 ctx:9%\n   ▀ ▀    quota:44% idle\n  -- INSERT -- ⏸ manual mode on";
    const DRAFT_WIDE: &str = " Do you want to proceed?\n   1. Yes\n   2. Yes, and always allow access to /tmp/work from this project\n   3. No\n\n  Send or clear your message to answer · ctrl+s to stash\n\n{RULE}{RULE} p12-named ─\n❯\u{a0}my early draft\n{RULE}{RULE}";
    const DRAFT_MID: &str = " Do you want to proceed?\n   1. Yes\n   2. Yes, and always allow access to /tmp/work\n      from this project\n   3. No\n  Send or clear your message to answer · ctrl+s to stash\n{RULE} p12-named ─\n❯\u{a0}my early draft\n{RULE}";
    const DRAFT_NARROW: &str = " ↑ 19 more lines\n  Send or clear your message to answer ·\n  ctrl+s to stash\n\n{RULE} p12-named ─\n❯\u{a0}my early draft\n{RULE}";
    // A named session draws its rule under the dialog too.
    const NAMED: &str = "{RULE}\n Bash command\n touch q1.txt\n Do you want to proceed?\n ❯ 1. Yes\n   2. No\n tab to amend · ctrl+x r to report unwanted prompt · esc to cancel\n{RULE} p12-named ─";
    const TRANSCRIPT: &str =
        "  ⎿  Waiting…\n{RULE}\n  dialog waiting · Showing detailed transcript · ctrl+o to toggle · ctrl+e to show all";
    const UNHINTED_MENU: &str =
        "{RULE}\n Would you like to proceed?\n ❯ 1. Yes\n   2. No, keep planning\n\n ctrl-g to edit in VS Code";
    const NORMAL: &str = "  Should I leave the file alone?\n✻ Cogitated for 2s · done 1:48 AM\n{RULE} a-very-long-session-name-here ─\n❯\u{a0}\n{RULE}\n  ⏸ manual mode on · ← 2 agents";
    const SUGGESTION: &str =
        "✻ Cogitated for 2s\n a-very-long-session-… ─\n❯\u{a0}try it again\n{RULE}\n  -- INSERT -- ⏸ manual mode on";
    // A reply that only quotes the dialogs' words.
    const QUOTING: &str = "⏺ The hint reads \"clear your message to answer\" and the footer\n  says esc to cancel.\n✻ Worked for 3s\n{RULE}\n❯\u{a0}\n{RULE}\n  ⏸ manual mode on · ? for shortcuts";

    #[test]
    fn a_dialog_over_a_draft_stays_red() {
        for dialog in [DRAFT_WIDE, DRAFT_MID, DRAFT_NARROW] {
            let shown = format!("{dialog}\n{STATUS}");
            assert_eq!(samples(&[shown.as_str(); 8]), [None; 8], "{shown}");
            assert!(dialog_open(&screen(&shown)), "{shown}");
        }
    }

    #[test]
    fn a_draft_in_bash_mode_and_a_submit_footer_are_dialogs() {
        const DRAFT_BASH: &str = "   3. No\n\n  Send or clear your message to answer · ctrl+s to stash\n{RULE}\n!\u{a0}ls\n{RULE}\n  ! for bash mode";
        const SUBMIT: &str = "{RULE}\n  Review your answers\n  Submit\n\n  Tab to switch questions · Enter to submit";
        for dialog in [DRAFT_BASH, SUBMIT] {
            assert!(dialog_open(&screen(dialog)), "{dialog}");
        }
    }

    #[test]
    fn every_dialog_is_one_to_hold_at() {
        for dialog in [PERMISSION, QUESTION, FORM, NAMED, TRANSCRIPT, UNHINTED_MENU] {
            assert!(dialog_open(&screen(dialog)), "{dialog}");
            assert_eq!(samples(&[dialog; 8]), [None; 8], "{dialog}");
        }
    }

    #[test]
    fn a_resting_screen_holds_nothing() {
        for rest in [REFUSED, DECLINED, RUNNING, STREAMING_DRAFT, NORMAL, SUGGESTION, QUOTING] {
            assert!(!dialog_open(&screen(rest)), "{rest}");
            assert!(matches!(read(&screen(rest)), Screen::Composer(_)), "{rest}");
        }
    }

    fn screen(s: &str) -> Vec<String> {
        s.replace("{RULE}", RULE).lines().map(str::to_owned).collect()
    }

    fn samples(screens: &[&str]) -> Vec<Option<&'static str>> {
        let mut seen = Seen::default();
        screens.iter().map(|s| judge(&mut seen, &screen(s))).collect()
    }

    #[test]
    fn an_open_prompt_stays_red() {
        for dialog in [PERMISSION, QUESTION, FORM] {
            assert_eq!(samples(&[dialog; 8]), [None; 8], "{dialog}");
        }
        // A composer above an open dialog is only transcript.
        let echoed = format!("{{RULE}}\n❯ \n{{RULE}}\n{PERMISSION}");
        assert_eq!(samples(&[echoed.as_str(); 8]), [None; 8]);
        assert_eq!(samples(&[""; 8]), [None; 8]);
    }

    #[test]
    fn accepted_is_working_at_once() {
        assert_eq!(samples(&[RUNNING]), [Some("working")]);
        assert_eq!(samples(&[RUNNING_DRAFT]), [Some("working")]);
    }

    #[test]
    fn refused_and_declined_are_at_rest() {
        assert_eq!(samples(&[REFUSED; 2]), [None, Some("idle")]);
        assert_eq!(samples(&[DECLINED; 2]), [None, Some("idle")]);
    }

    #[test]
    fn output_without_spinner_or_hint_is_working_while_it_moves() {
        let next = STREAMING_DRAFT.replace("2998", "2998\n  2999");
        let last = next.replace("2999", "2999\n  3000");
        assert_eq!(samples(&[STREAMING_DRAFT, &next, &last]), [None, None, Some("working")]);
    }

    #[test]
    fn an_unmarked_still_screen_is_at_rest_after_a_while() {
        let got = samples(&[STREAMING_DRAFT; 5]);
        assert_eq!(got, [None, None, None, None, Some("idle")]);
    }

    #[test]
    fn a_dialog_between_samples_starts_over() {
        assert_eq!(samples(&[REFUSED, PERMISSION, REFUSED]), [None; 3]);
    }
}
