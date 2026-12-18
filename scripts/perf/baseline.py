#!/usr/bin/env python3
"""Interleaved runs of nanduti builds and the Go agent-manager.

  scripts/perf/baseline.py --reps 5 --sessions 10 \\
      --variant am=agent-manager \\
      --variant before=/path/nanduti-before \\
      --variant after=target/release/nanduti \\
      --out docs/perf/runs/idle.jsonl [--load]

Each rep runs every variant once, in order (A B C A B C ...). Per run:
`scenario.sh up` with N idle fake agents, a settle pause, idle CPU/RSS/forks
of daemon, TUI and tmux server, then keypress-to-frame latency (Down/Up) on the
TUI. --load runs the latency probe under `priority.sh`'s busy-loop and
fork-churn load, at default priority or at --load-nice. One JSON line per run goes to --out.
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parent.parent
PROBE = REPO / "benches/perf-harness/target/release/key-latency"


def sh(*args: str) -> str:
    return subprocess.run(
        list(args), check=True, capture_output=True, text=True
    ).stdout.strip()


def start_load(
    burners: int, forkers: int, secs: int, nice: int
) -> list[subprocess.Popen[bytes]]:
    pre = ["nice", "-n", str(nice)] if nice else []
    burn = [*pre, "perl", "-e", f"my $e=time+{secs}; while (time < $e) {{}}"]
    procs = [subprocess.Popen(burn) for _ in range(burners)]
    loop = f'e=$(($(date +%s) + {secs})); while [ "$(date +%s)" -lt "$e" ]; do /usr/bin/true; done'
    procs += [subprocess.Popen([*pre, "sh", "-c", loop]) for _ in range(forkers)]
    return procs


def stop_load(procs: list[subprocess.Popen[bytes]]) -> None:
    for p in procs:
        p.kill()
    for p in procs:
        p.wait()


def one_run(
    name: str, binary: str, args: argparse.Namespace, rep: int
) -> dict[str, object]:
    kind = "am" if Path(binary).name == "agent-manager" else "nanduti"
    root = sh(str(HERE / "scenario.sh"), "up", kind, str(args.sessions), binary)
    try:
        time.sleep(args.settle)
        daemon, tui, server = (
            int(x) for x in sh(str(HERE / "scenario.sh"), "pids", root).split()
        )
        pids = [p for p in (daemon, tui, server) if p > 0]
        idle = json.loads(
            sh(
                sys.executable,
                str(HERE / "cpu_sample.py"),
                "--secs",
                str(args.idle_secs),
                "--children",
                "--json",
                *map(str, pids),
            )
        )
        load = (
            start_load(args.burners, args.forkers, 600, args.load_nice)
            if args.load
            else []
        )
        try:
            if load:
                time.sleep(1)
            lat = json.loads(
                sh(
                    str(PROBE),
                    "--target",
                    "tui",
                    "--keys",
                    "Down,Up",
                    "--n",
                    str(args.keys),
                    "--json",
                    "--label",
                    name,
                )
            )
        finally:
            stop_load(load)
        startup = {}
        if args.startup:
            probes = {
                "version": ["--version"],
                "sessions": ["sessions", "--json"],
                "mcp": ["mcp"],
            }
            for key, words in probes.items():
                flags = ["--mcp"] if key == "mcp" else []
                startup[key] = json.loads(
                    sh(
                        str(HERE / "scenario.sh"),
                        "run",
                        root,
                        sys.executable,
                        str(HERE / "startup.py"),
                        "--n",
                        str(args.startup),
                        "--json",
                        *flags,
                        "--",
                        binary,
                        *words,
                    )
                )
        roles = {daemon: "daemon", tui: "tui", server: "tmux"}
        procs = {roles[int(p["pid"])]: p for p in idle["procs"]}
        fb = lat.get("first_byte_ms") or {}
        print(
            f"rep {rep} {name:<8} load {idle['load_before'][0]:>5} "
            + " ".join(
                f"{k} {v['cpu_pct']:.2f}%/{v['rss_kb'] / 1024:.1f}MB/f{v['forks_seen']}"
                for k, v in procs.items()
            )
            + f"  key p50 {fb.get('p50')} p95 {fb.get('p95')} misses {lat.get('misses')}"
            + "".join(
                f"  {k} {v['wall_ms_p50']}ms/{v['rss_kb_p50'] // 1024}MB"
                for k, v in startup.items()
            ),
            flush=True,
        )
        return {
            "variant": name,
            "rep": rep,
            "sessions": args.sessions,
            "loaded": bool(args.load),
            "load_nice": args.load_nice,
            "load1_idle": idle["load_before"][0],
            "idle": procs,
            "latency": lat,
            "startup": startup,
        }
    finally:
        subprocess.run(
            [str(HERE / "scenario.sh"), "down", root], check=False, capture_output=True
        )


def main() -> int:
    ap = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    ap.add_argument("--variant", action="append", required=True, help="name=binary")
    ap.add_argument("--reps", type=int, default=5)
    ap.add_argument("--sessions", type=int, default=10)
    ap.add_argument("--settle", type=float, default=8.0)
    ap.add_argument("--idle-secs", type=float, default=30.0)
    ap.add_argument("--keys", type=int, default=60)
    ap.add_argument("--load", action="store_true")
    ap.add_argument(
        "--startup",
        type=int,
        default=0,
        help="also time CLI and MCP startup, N runs each",
    )
    ap.add_argument(
        "--load-nice",
        type=int,
        default=0,
        help="run the load at this nice, as nanduti runs agents",
    )
    ap.add_argument("--burners", type=int, default=32)
    ap.add_argument("--forkers", type=int, default=16)
    ap.add_argument("--out", required=True)
    args = ap.parse_args()
    if not PROBE.exists():
        print(
            "build benches/perf-harness first (cargo build --release)", file=sys.stderr
        )
        return 2
    variants = [v.split("=", 1) for v in args.variant]
    out = Path(args.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    with out.open("a") as f:
        for rep in range(args.reps):
            for name, binary in variants:
                path = os.path.abspath(binary) if "/" in binary else sh("which", binary)
                row = one_run(name, path, args, rep)
                f.write(json.dumps(row) + "\n")
                f.flush()
    return 0


if __name__ == "__main__":
    sys.exit(main())
