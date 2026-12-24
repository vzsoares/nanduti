use nanduti_core::{
    rpc::{RpcError, RpcResult},
    store::Session,
};

use crate::{Daemon, prompt};

/// The approval menu occupies the bottom of the live screen. Codex can wrap
/// even inside words at narrow widths.
pub(crate) fn codex_prompt(lines: &[String]) -> bool {
    let compact: String = lines
        .iter()
        .flat_map(|line| line.chars())
        .filter(|c| !c.is_whitespace())
        .collect();
    let Some(menu) = compact.strip_suffix("Pressentertoconfirmoresctocancel") else {
        return false;
    };
    let Some((before_no, _)) = menu.rsplit_once(".No,andtellCodexwhattododifferently") else {
        return false;
    };
    let Some((before_yes, choices)) = before_no.rsplit_once("1.Yes,proceed") else {
        return false;
    };
    // The heading can scroll off when a long command fills a small pane.
    before_yes.contains("Wouldyouliketorunthefollowingcommand?")
        || before_yes.ends_with('›')
        || choices.contains("›2")
        || choices.contains("›3")
}

pub(crate) fn pending(d: &Daemon, s: &Session) -> RpcResult<bool> {
    let open: fn(&[String]) -> bool = match s.tool.as_str() {
        "codex" => codex_prompt,
        "claude" if !s.sleeping => prompt::dialog_open,
        _ => return Ok(false),
    };
    let lines = d.tmux(&["capture-pane", "-p", "-t", &Daemon::target(&s.id)])?;
    Ok(open(&lines))
}

pub(crate) fn ensure_clear(d: &Daemon, s: &Session) -> RpcResult<()> {
    if pending(d, s)? {
        let tool = if s.tool == "codex" { "Codex" } else { "Claude" };
        return Err(RpcError::new(format!(
            "{tool} is waiting for permission; answer the dialog in the pane"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prompt(screen: &str) -> bool {
        codex_prompt(&screen.lines().map(str::to_owned).collect::<Vec<_>>())
    }

    const MENU: &str = "Would you like to run the following command?\n Reason: run tests\n › 1. Yes, proceed (y)\n   2. Yes, and don't ask again (p)\n   3. No, and tell Codex what to do differently (esc)\n\n Press enter to confirm or esc to cancel";

    #[test]
    fn active_menu_and_wrapping() {
        assert!(prompt(MENU));
        assert!(prompt(
            "Would you like to run the fol\n lowing command?\n Reason: run tests\n 1. Yes, pro\n ceed (y)\n › 2. No, and tell Codex what to do\n differently (esc)\n Press enter to confirm or esc\n to cancel\n\n"
        ));
        assert!(prompt(MENU.split_once("Reason: run tests\n").unwrap().1));
    }

    #[test]
    fn ordinary_input_and_history_are_not_active() {
        assert!(!prompt(&format!(
            "{MENU}\n\n› Ask Codex to do something\n  100% context left"
        )));
        assert!(!prompt("› Would you like to run the following command?"));
        assert!(!prompt(
            "Reason: Yes, proceed; no, and tell Codex what to do differently"
        ));
        assert!(!prompt("Press enter to confirm or esc to cancel"));
        assert!(!prompt(&format!("{MENU}\n› ")));
        assert!(prompt(
            "1. Yes, proceed (y)\n › 2. No, and tell Codex what to do differently (esc)\n Press enter to confirm or esc to cancel"
        ));
    }
}
