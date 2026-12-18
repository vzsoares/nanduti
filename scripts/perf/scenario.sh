#!/usr/bin/env bash
# An isolated nanduti or Go agent-manager with N idle fake-agent sessions
# and its TUI in a pane of the harness socket (session `tui`).
#
#   scenario.sh up nanduti N [BIN]    BIN defaults to target/release/nanduti
#   scenario.sh up am N [BIN]         BIN defaults to agent-manager on PATH
#   scenario.sh pids ROOT             print "daemon tui server" pids
#   scenario.sh down ROOT
#
# `up` prints ROOT. Everything lives under it: HOME, the state dir and the
# tmux socket dir, so neither tool can reach a live install, ~/.claude.json
# or `-L agentmgr`. Agents are the fake `claude` from the live tests.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$HERE/../.." && pwd)"
FIXTURES="$REPO/crates/nanduti-cli/tests/fixtures"
export PERF_SOCKET="${PERF_SOCKET:-nanduti-perf}"

envs() { # ROOT KIND BIN: the isolated environment, as env(1) arguments
  local root="$1" kind="$2" bin="$3"
  printf '%s\n' -i \
    "HOME=$root/home" \
    "PATH=$FIXTURES:$(dirname "$bin"):/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin" \
    "TMUX_TMPDIR=$root/tmux" \
    "TERM=xterm-256color" "LANG=en_US.UTF-8" "SHELL=/bin/sh" \
    "FAKE_CLAUDE_LOG=$root/claude.log"
  if [[ "$kind" == nanduti ]]; then
    printf '%s\n' "NANDUTI_HOME=$root/state" "NANDUTI_TMUX_SOCKET=nperf"
  else
    printf '%s\n' "AGENT_MANAGER_CONFIG_DIR=$root/state"
  fi
}

run_in() { # ROOT CMD...: run in the scenario's environment
  local root="$1"
  shift
  local -a e=()
  while IFS= read -r l; do e+=("$l"); done < <(envs "$root" "$(cat "$root/kind")" "$(cat "$root/bin")")
  env "${e[@]}" "$@"
}

cmd_up() {
  local kind="${1:?nanduti|am}" n="${2:?N}" bin="${3:-}"
  case "$kind" in
    nanduti) bin="${bin:-$REPO/target/release/nanduti}" ;;
    am) bin="${bin:-$(command -v agent-manager)}" ;;
    *) echo "kind must be nanduti or am" >&2; exit 2 ;;
  esac
  [[ -x "$bin" ]] || { echo "no binary at $bin" >&2; exit 2; }
  local root
  root="$(mktemp -d "${TMPDIR:-/tmp}/nperf.XXXXXX")"
  mkdir -p "$root/home" "$root/state" "$root/tmux" "$root/work"
  echo "$kind" >"$root/kind"
  echo "$bin" >"$root/bin"
  for ((i = 0; i < n; i++)); do
    (cd "$root/work" && run_in "$root" "$bin" spawn --name "s$i" --tool claude --directory "$root/work" --json) >/dev/null
  done
  if [[ "$kind" == am ]]; then
    # Skip the first-run setup wizard and what's-new notices.
    sqlite3 "$root/state/state.db" "insert or replace into settings(key, value) values
      ('last_seen_version', '0.50.0'), ('whats_new_version', '0.50.0'),
      ('whats_new_from_version', '0.50.0'), ('config_import', 'done')"
  fi
  local -a e=()
  while IFS= read -r l; do e+=("$l"); done < <(envs "$root" "$kind" "$bin")
  local tui=("$bin")
  [[ "$kind" == nanduti ]] && tui+=(tui)
  "$HERE/loadgen.sh" tui tui env "${e[@]}" "${tui[@]}" >/dev/null
  if [[ "$kind" == am ]]; then
    sleep 3
    env -u TMUX tmux -L "$PERF_SOCKET" send-keys -t tui Escape
  fi
  echo "$root"
}

cmd_pids() {
  local root="${1:?ROOT}" kind daemon="" tui server
  kind="$(cat "$root/kind")"
  tui="$(env -u TMUX tmux -L "$PERF_SOCKET" display-message -p -t tui '#{pane_pid}')"
  if [[ "$kind" == nanduti ]]; then
    server="$(run_in "$root" tmux -L nperf display-message -p '#{pid}')"
    daemon="$(sed -n 1p "$root/state/daemon.lock")"
  else
    server="$(run_in "$root" tmux -L agentmgr display-message -p '#{pid}')"
  fi
  echo "${daemon:-0} $tui $server"
}

cmd_down() {
  local root="${1:?ROOT}" kind
  [[ -f "$root/kind" ]] || { echo "not a scenario root: $root" >&2; exit 2; }
  kind="$(cat "$root/kind")"
  env -u TMUX tmux -L "$PERF_SOCKET" kill-session -t tui 2>/dev/null || true
  if [[ "$kind" == nanduti && -f "$root/state/daemon.lock" ]]; then
    kill "$(sed -n 1p "$root/state/daemon.lock")" 2>/dev/null || true
    sleep 0.5
    run_in "$root" tmux -L nperf kill-server 2>/dev/null || true
  else
    run_in "$root" tmux -L agentmgr kill-server 2>/dev/null || true
  fi
  rm -rf "$root"
  echo "down: $root"
}

sub="${1:-}"
shift || true
case "$sub" in
  up) cmd_up "$@" ;;
  pids) cmd_pids "$@" ;;
  down) cmd_down "$@" ;;
  run) run_in "$@" ;;
  *) sed -n '2,12p' "$0"; exit 2 ;;
esac
