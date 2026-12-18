#!/usr/bin/env bash
# CPU-priority experiment: what demoting agent process trees buys the UI and
# what it costs the agents.
#
#   priority.sh ui   [BURNERS] [N] [FORKERS]
#                                    key latency of a TUI (less) while BURNERS busy
#                                    loops and FORKERS fork/exec loops (the host's
#                                    real load is fork churn) run under each policy
#   priority.sh cost [JOBS] [ITERS]  wall time of a fixed CPU job (JOBS parallel
#                                    loops) under each policy, no extra load
#
# Policies: default, nice10, utility (taskpolicy -c utility), background
# (taskpolicy -b). On Linux: default, nice10, idle (chrt --idle 0), ionice3.
# Heavy: keep BURNERS around 1.5 x cores and runs short; check the load first.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
PROBE="$ROOT/benches/perf-harness/target/release/key-latency"
export PERF_SOCKET="${PERF_SOCKET:-nanduti-perf}"
NCPU="$(getconf _NPROCESSORS_ONLN)"

if [[ "$(uname)" == "Darwin" ]]; then
  POLICIES=(default nice10 utility background)
else
  POLICIES=(default nice10 idle ionice3)
fi

prefix() {
  case "$1" in
    default) ;;
    nice10) echo "nice -n 10" ;;
    utility) echo "taskpolicy -c utility" ;;
    background) echo "taskpolicy -b" ;;
    idle) echo "chrt --idle 0" ;;
    ionice3) echo "ionice -c3 nice -n 10" ;;
  esac
}

cmd_ui() {
  local burners="${1:-$((NCPU * 3 / 2))}" n="${2:-60}" forkers="${3:-0}"
  [[ -x "$PROBE" ]] || { echo "build the probe: cargo build --release in benches/perf-harness" >&2; exit 2; }
  local file
  file="$(mktemp)"
  seq 1 100000 >"$file"
  "$HERE/loadgen.sh" down >/dev/null
  "$HERE/loadgen.sh" tui tui less "$file" >/dev/null
  sleep 0.5
  "$PROBE" --socket "$PERF_SOCKET" --target tui --n "$n" --label "ui no-burn" --json
  for p in "${POLICIES[@]}"; do
    local pids=()
    for ((i = 0; i < burners; i++)); do
      # shellcheck disable=SC2046,SC2016
      $(prefix "$p") perl -e 'my $e=time+120; while (time < $e) {}' &
      pids+=($!)
    done
    for ((i = 0; i < forkers; i++)); do
      # shellcheck disable=SC2046,SC2016
      $(prefix "$p") sh -c 'e=$(($(date +%s) + 120)); while [ "$(date +%s)" -lt "$e" ]; do /usr/bin/true; done' &
      pids+=($!)
    done
    sleep 1
    "$PROBE" --socket "$PERF_SOCKET" --target tui --n "$n" --label "ui burn=$burners fork=$forkers policy=$p" --json || true
    kill "${pids[@]}" 2>/dev/null || true
    wait "${pids[@]}" 2>/dev/null || true
  done
  "$HERE/loadgen.sh" down >/dev/null
  rm -f "$file"
}

cmd_cost() {
  local jobs="${1:-4}" iters="${2:-30000000}"
  for p in "${POLICIES[@]}"; do
    local t0 t1 load
    load="$(sysctl -n vm.loadavg 2>/dev/null | awk '{print $2}' || cut -d' ' -f1 /proc/loadavg)"
    t0="$(perl -MTime::HiRes=time -e 'printf "%.3f", time')"
    for ((i = 0; i < jobs; i++)); do
      # shellcheck disable=SC2046
      $(prefix "$p") perl -e "my \$x=0; for my \$i (1..$iters) { \$x += \$i }" &
    done
    wait
    t1="$(perl -MTime::HiRes=time -e 'printf "%.3f", time')"
    printf '{"policy":"%s","jobs":%d,"iters":%d,"load1":"%s","wall_s":%.3f}\n' \
      "$p" "$jobs" "$iters" "$load" "$(echo "$t1 - $t0" | bc)"
  done
}

sub="${1:-}"
shift || true
case "$sub" in
  ui) cmd_ui "$@" ;;
  cost) cmd_cost "$@" ;;
  *)
    sed -n '2,13p' "$0"
    exit 2
    ;;
esac
