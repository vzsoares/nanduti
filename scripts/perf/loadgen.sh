#!/usr/bin/env bash
# Load generator on an isolated tmux socket (never -L agentmgr).
#
#   loadgen.sh up N [LINES_PER_SEC] [COLS]   N sessions lg_0..lg_N-1 streaming colored lines
#   loadgen.sh idle N                        N sessions lg_0.. with an idle shell-like pane
#   loadgen.sh tui NAME CMD...               run a TUI in session NAME (120x40) for key-latency
#   loadgen.sh burn K SECS                   K busy loops for SECS seconds (simulated host load)
#   loadgen.sh down                          kill the isolated server
#
# PERF_SOCKET overrides the socket name (default nanduti-perf). The server
# starts with -f /dev/null so the user's tmux.conf never skews a run.
set -euo pipefail

SOCK="${PERF_SOCKET:-nanduti-perf}"
if [[ "$SOCK" == "agentmgr" ]]; then
  echo "loadgen: refusing the live agent-manager socket" >&2
  exit 2
fi
T=(env -u TMUX tmux -L "$SOCK" -f /dev/null)

stream_cmd() {
  local rate="$1" cols="$2"
  # perl, not a shell loop: one process per pane and no fork per line.
  printf "perl -e '\$|=1; my \$i=0; my \$d=1/%s; while (1) { \$i++; printf(\"\\\\e[3%%dm%%08d \\\\e[0m%%s\\\\n\", \$i%%7+1, \$i, \"x\" x %s); select(undef,undef,undef,\$d); }'" \
    "$rate" "$((cols - 20))"
}

cmd_up() {
  local n="${1:?N}" rate="${2:-20}" cols="${3:-120}"
  local c
  c="$(stream_cmd "$rate" "$cols")"
  for ((i = 0; i < n; i++)); do
    "${T[@]}" new-session -d -s "lg_$i" -x "$cols" -y 40 "$c"
  done
  echo "up: $n sessions on -L $SOCK at $rate lines/s"
}

cmd_idle() {
  local n="${1:?N}"
  for ((i = 0; i < n; i++)); do
    "${T[@]}" new-session -d -s "lg_$i" -x 120 -y 40 "perl -e 'sleep'"
  done
  echo "idle: $n sessions on -L $SOCK"
}

cmd_tui() {
  local name="${1:?NAME}"
  shift
  "${T[@]}" new-session -d -s "$name" -x 120 -y 40 "$@"
  echo "tui: $name on -L $SOCK"
}

cmd_burn() {
  local k="${1:?K}" secs="${2:?SECS}"
  local pids=()
  for ((i = 0; i < k; i++)); do
    perl -e "my \$e=time+$secs; while (time < \$e) {}" &
    pids+=($!)
  done
  echo "burn: $k loops for ${secs}s (pids ${pids[*]})"
  wait "${pids[@]}"
}

cmd_down() {
  "${T[@]}" kill-server 2>/dev/null || true
  echo "down: -L $SOCK"
}

sub="${1:-}"
shift || true
case "$sub" in
  up) cmd_up "$@" ;;
  idle) cmd_idle "$@" ;;
  tui) cmd_tui "$@" ;;
  burn) cmd_burn "$@" ;;
  down) cmd_down ;;
  *)
    sed -n '2,10p' "$0"
    exit 2
    ;;
esac
