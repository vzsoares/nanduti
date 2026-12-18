#!/usr/bin/env python3
"""Idle-CPU sampler: CPU seconds, %CPU, RSS and observed child forks per PID.

Reads only `ps` with chosen columns (never command lines), so it is safe to
point at live processes. Works on macOS and Linux with stdlib only.

  scripts/perf/cpu_sample.py --secs 30 --children 7542 32600
  scripts/perf/cpu_sample.py --secs 60 --json --label idle-10 <pid>

--children counts descendants (tmux, ps, git...) the PID forks during the
window by polling its process tree every --poll ms; short-lived children that
start and exit between polls are missed, so the count is a lower bound.
"""

from __future__ import annotations

import argparse
import json
import os
import statistics
import subprocess
import sys
import time


def parse_cputime(s: str) -> float:
    """Parse ps TIME: [[dd-]hh:]mm:ss[.cc]."""
    s = s.strip()
    days = 0
    if "-" in s:
        d, s = s.split("-", 1)
        days = int(d)
    parts = [float(p) for p in s.split(":")]
    secs = 0.0
    for p in parts:
        secs = secs * 60 + p
    return days * 86400 + secs


def proc_cpu(pid: int) -> float | None:
    """utime + stime from /proc on Linux, whose `ps` TIME has 1 s resolution."""
    try:
        with open(f"/proc/{pid}/stat") as f:
            stat = f.read()
    except OSError:
        return None
    fields = stat[stat.rfind(")") + 2 :].split()
    return (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK")


def ps_table() -> dict[int, tuple[int, float, int, str]]:
    """pid -> (ppid, cpu_seconds, rss_kb, comm basename)."""
    out = subprocess.run(
        ["ps", "-axo", "pid=,ppid=,time=,rss=,comm="],
        capture_output=True,
        text=True,
        check=True,
    ).stdout
    table: dict[int, tuple[int, float, int, str]] = {}
    for line in out.splitlines():
        f = line.split(None, 4)
        if len(f) < 5:
            continue
        try:
            table[int(f[0])] = (
                int(f[1]),
                parse_cputime(f[2]),
                int(f[3]),
                os.path.basename(f[4].strip()),
            )
        except ValueError:
            continue
    return table


def descendants(table: dict[int, tuple[int, float, int, str]], root: int) -> set[int]:
    """Descendants of root, leaving out this sampler and its own ps calls."""
    kids: dict[int, list[int]] = {}
    for pid, (ppid, _, _, _) in table.items():
        kids.setdefault(ppid, []).append(pid)
    seen: set[int] = set()
    stack = [root]
    me = os.getpid()
    while stack:
        for c in kids.get(stack.pop(), []):
            if c not in seen and c != me:
                seen.add(c)
                stack.append(c)
    return seen


def main() -> int:
    ap = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    ap.add_argument("pids", nargs="+", type=int)
    ap.add_argument("--secs", type=float, default=30.0)
    ap.add_argument("--children", action="store_true", help="count forked descendants")
    ap.add_argument(
        "--poll",
        type=float,
        default=50.0,
        help="tree poll period in ms (with --children)",
    )
    ap.add_argument("--json", action="store_true")
    ap.add_argument("--label", default="")
    args = ap.parse_args()

    load_before = os.getloadavg()
    t0 = ps_table()
    proc0 = {p: proc_cpu(p) for p in args.pids}
    start = time.monotonic()
    missing = [p for p in args.pids if p not in t0]
    if missing:
        print(f"no such pid: {missing}", file=sys.stderr)
        return 2

    seen_kids: dict[int, dict[int, str]] = {p: {} for p in args.pids}
    initial_kids = {p: descendants(t0, p) for p in args.pids}
    rss_samples: dict[int, list[int]] = {p: [] for p in args.pids}
    end = start + args.secs
    if args.children:
        while time.monotonic() < end:
            t = ps_table()
            for p in args.pids:
                if p in t:
                    rss_samples[p].append(t[p][2])
                for k in descendants(t, p) - initial_kids[p]:
                    seen_kids[p].setdefault(k, t[k][3])
            time.sleep(args.poll / 1000.0)
    else:
        while time.monotonic() < end:
            time.sleep(min(1.0, max(0.0, end - time.monotonic())))
            t = ps_table()
            for p in args.pids:
                if p in t:
                    rss_samples[p].append(t[p][2])
    t1 = ps_table()
    proc1 = {p: proc_cpu(p) for p in args.pids}
    elapsed = time.monotonic() - start
    load_after = os.getloadavg()

    rows = []
    for p in args.pids:
        if p not in t1:
            rows.append({"pid": p, "error": "exited"})
            continue
        c0, c1 = proc0[p], proc1[p]
        cpu = c1 - c0 if c0 is not None and c1 is not None else t1[p][1] - t0[p][1]
        comms: dict[str, int] = {}
        for c in seen_kids[p].values():
            comms[c] = comms.get(c, 0) + 1
        rows.append(
            {
                "pid": p,
                "comm": t1[p][3],
                "cpu_s": round(cpu, 3),
                "cpu_pct": round(cpu * 100 / elapsed, 2),
                "rss_kb": t1[p][2],
                "rss_kb_median": int(statistics.median(rss_samples[p]))
                if rss_samples[p]
                else t1[p][2],
                "forks_seen": len(seen_kids[p]) if args.children else None,
                "forks_per_min": round(len(seen_kids[p]) * 60 / elapsed, 1)
                if args.children
                else None,
                "fork_comms": comms if args.children else None,
            }
        )
    result = {
        "label": args.label,
        "secs": round(elapsed, 2),
        "load_before": [round(x, 2) for x in load_before],
        "load_after": [round(x, 2) for x in load_after],
        "ncpu": os.cpu_count(),
        "procs": rows,
    }
    if args.json:
        print(json.dumps(result))
    else:
        print(
            f"# {args.label} {elapsed:.1f}s load {load_before[0]:.1f}->{load_after[0]:.1f} on {os.cpu_count()} cpus"
        )
        for r in rows:
            if "error" in r:
                print(f"{r['pid']:>7} {r['error']}")
                continue
            line = f"{r['pid']:>7} {r['comm']:<18} cpu {r['cpu_s']:>7.2f}s {r['cpu_pct']:>6.2f}%  rss {r['rss_kb'] / 1024:>6.1f} MB"
            if args.children:
                line += f"  forks {r['forks_seen']} ({r['forks_per_min']}/min) {r['fork_comms']}"
            print(line)
    return 0


if __name__ == "__main__":
    sys.exit(main())
