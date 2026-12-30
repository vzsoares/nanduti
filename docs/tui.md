# The terminal interface

`nanduti` (or `nanduti tui`) opens the session list. The left side lists groups
and sessions. The right side shows the screen of the selected session. Press
`?` for the key list and `q` to quit. Quitting does not stop any agent.

## Status marks

| mark | meaning |
| ---- | ------- |
| `●` | working |
| `◌` | starting |
| `◆` | waiting for an answer |
| `✖` red | the last turn or the setup failed |
| `✔` | finished, and you have not looked yet |
| `○` | idle, or finished and seen |
| `✖` grey | the agent has exited |
| `▸` `▹` | a terminal, running or not |
| `zzz` | asleep, see [sleeping sessions](configuration.md#sleeping-sessions) |
| `✉2` | two messages wait to be typed in |
| `PERM!` | a Codex session waits for permission; replaces the mark |
| `⏏archive` `⏏kill` | will be archived or killed after this turn; `c` cancels |

## Keys

| key | action |
| --- | ------ |
| `↑`/`k` `↓`/`j` | move; a count such as `5j` repeats |
| `enter` / `A` | attach to the session (`ctrl+q` detaches), or fold a group |
| `→`/`l` `←`/`h` | step into or out of a group |
| `K` `J` or `shift+↑↓` | reorder |
| `n` | new session: a name, then the prompt and options in your editor |
| `T` | new terminal |
| `g` / `G` | new group / set a group's default agent CLI |
| `f` | fork the conversation (Claude Code and pi) |
| `space` | quick prompt to the selected session |
| `ctrl+r` | review the diff in nvim; comments go to the agent |
| `y` | copy menu |
| `.` | mark idle |
| `r` / `m` | rename / move to a group |
| `o` | open `$EDITOR` in the session's directory |
| `R` | restart with a fresh conversation |
| `S` | switch CLI, environment profile, model or approval mode |
| `x` / `X` | kill / kill all in the group |
| `v` / `V` | revive / revive all in the group |
| `a` / `d` | archive / delete |
| `c` | cancel a pending "archive or kill after this turn" |
| `/` | search |
| `w` | filter: all, needs you, working |
| `t` | archived sessions (`u` restores, `d` deletes) |
| `e` / `F` | show or hide empty groups / fold or unfold all |
| `ctrl+]` `<` `>` | resize the preview, or drag the divider |
| `s` | settings |
| `M` | messages |
| `u` | CPU, memory and swap use |

`a` asks no confirmation.

## Review

`ctrl+r` shows the session's changes in nvim. It uses diffview.nvim when that
plugin is installed, else `git difftool -t nvimdiff`. It opens in a tmux popup,
or in place of the TUI outside tmux.
Write notes as `file:line: comment` lines, then save and quit. The notes are
sent to the session's agent.

## When the editor fails

`n` and `S` open your editor. If it exits with an error (`:cq`) or does not
open, no session starts and nothing is switched. A prompt you had saved is kept,
and the status line names it, such as `edit/kept-prompt-<n>.md`. That path is
inside the nanduti home, `NANDUTI_HOME` or its
[default](configuration.md#environment-variables).

## Text fields

The quick prompt (`space`), the search, a new session's name, fork, rename,
move, the group fields and a setting's value take vim keys. Set `NANDUTI_VIM=0`
for plain fields: arrows, `ctrl+a e w u k`, enter and pasted text, with no
modes, files or editor.

- **Modes.** A field opens in insert mode with the cursor at the end. The last
  row says `-- INSERT --`, `-- NORMAL --`, `-- VISUAL --` or
  `-- VISUAL LINE --`, the keys typed so far and what the main keys do. `esc`
  and `ctrl+c` go from insert, visual or an unfinished command to normal mode.
  In normal mode `esc` leaves the field and `ctrl+c` quits the TUI. Both ask
  for a second press when the text changed.
- **Enter** or `ctrl+d` sends or saves in every mode. The quick prompt takes
  many lines: `ctrl+j` or `alt+enter` starts a new one. When the daemon
  refuses, the field stays open with the reason above it.
- **Move:** `h j k l`, arrows, `w b e W B E`, `0 ^ $ _`, `H L` (as `^ $`),
  `gg G`, `f F t T ; ,`, `%`, with counts. `j` and `k` go by line.
- **Change:** `d c y > <` with a motion or `iw aw iW aW ip ap`, quotes,
  brackets and `<>`; `dd cc yy D C Y x X s S r J ~ p P`, `i a I A o O`, `u`,
  `ctrl+r`, `.`.
- **Visual:** `v V`, `o` for the other end, `J K` move the lines, `space p`
  puts without taking the replaced text.
- **Registers.** `y`, `d` and `p` share one register between all fields. `"+`,
  `space y` and `space Y` use the system clipboard. `"_` and `space d` keep
  nothing.
- **Paste** never submits and never runs a key from this list. In normal mode
  it goes after the cursor and is one `u`. A one-line field turns line breaks
  into spaces.
- **Not there:** `/` in a field, named registers, marks, macros, block visual.
- Pressed within a few milliseconds, or longer on a busy machine, `esc esc`
  counts as one `esc`, and `esc O` is dropped with the key after it. A terminal
  sends each as one key code.

## Files and long pastes

In the quick prompt they become chips, which every key treats as one character.

- A pasted or dragged path of an existing file becomes
  `[Image #1: shot.png · 214 KB]` or `[File #2: notes.txt · 10 B]`. `ctrl+v`
  does the same for an image or files on the clipboard, and pastes its text
  otherwise. It reads the clipboard of the machine the TUI runs on; on Linux it
  needs `wl-paste` or `xclip`.
- A paste of over 800 bytes or 3 lines shows as `[Pasted text #3 +40 lines]`
  and is sent in full.
- The agent gets `[Attached: <path> (214 KB)]` on a line of its own. The copy
  is in `$NANDUTI_HOME/attach/`, mode 0600. It is removed after 14 days, or
  when you leave the prompt without sending.
- Limits: 10 MiB a file, 12 files and 25 MiB a message. The path of a folder,
  or of a file past a limit, is pasted as text.

## Editing in your editor

`ctrl+g` opens the field's text in `$VISUAL`, else `$EDITOR`, else nvim: in a
tmux popup, or in place of the TUI outside tmux. The file is `.md`, mode 0600,
under `$NANDUTI_HOME/edit/`, and is removed after. Long pastes are in it in
full; a file stays its label. Saving brings the text back as one `u` and never
sends it. An editor that exits non-zero (`:cq`) or is killed changes nothing.
What it had saved by then is kept as `kept-*.md` for 14 days, and named above
the field.
