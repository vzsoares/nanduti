#!/usr/bin/env python3
"""Startup cost of a CLI or an MCP stdio server: wall time, CPU time, peak RSS.

  scripts/perf/startup.py --n 20 -- agent-manager --version
  scripts/perf/startup.py --mcp --n 10 -- agent-manager mcp

--mcp sends `initialize` and `tools/list` over stdio and times until the
tools/list reply, then reads RSS before closing stdin.
--isolate runs the command with HOME and TMUX_TMPDIR in a fresh temp dir and
TMUX/AGENT_MANAGER_* unset, so it cannot reach a live state DB or tmux server.
"""

from __future__ import annotations

import argparse
import json
import os
import statistics
import subprocess
import sys
import tempfile
import threading
import time

MCP_TIMEOUT_S = 10.0


def pct(xs: list[float], p: float) -> float:
    s = sorted(xs)
    if not s:
        return float("nan")
    k = min(len(s) - 1, max(0, round(p / 100 * (len(s) - 1))))
    return s[k]


def rss_kb(pid: int) -> int:
    out = subprocess.run(
        ["ps", "-o", "rss=", "-p", str(pid)],
        check=False,
        capture_output=True,
        text=True,
    ).stdout.strip()
    return int(out) if out else 0


def isolated_env(root: str) -> dict[str, str]:
    env = {
        k: v
        for k, v in os.environ.items()
        if k != "TMUX" and not k.startswith("AGENT_MANAGER_")
    }
    env["HOME"] = root
    env["TMUX_TMPDIR"] = root
    env["XDG_CONFIG_HOME"] = os.path.join(root, ".config")
    env["XDG_DATA_HOME"] = os.path.join(root, ".local/share")
    env["XDG_STATE_HOME"] = os.path.join(root, ".local/state")
    return env


def run_cli(cmd: list[str], env: dict[str, str]) -> tuple[float, float, int]:
    t0 = time.perf_counter()
    p = subprocess.Popen(
        cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=env
    )
    _, _, ru = os.wait4(p.pid, 0)
    wall = time.perf_counter() - t0
    maxrss = ru.ru_maxrss // 1024 if sys.platform == "darwin" else ru.ru_maxrss
    return wall, ru.ru_utime + ru.ru_stime, maxrss


def run_mcp(cmd: list[str], env: dict[str, str]) -> tuple[float, float, int]:
    t0 = time.perf_counter()
    p = subprocess.Popen(
        cmd,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        env=env,
    )
    assert p.stdin is not None and p.stdout is not None
    msgs = [
        {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "perf-probe", "version": "0"},
            },
        },
        {"jsonrpc": "2.0", "method": "notifications/initialized"},
        {"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
    ]
    for m in msgs:
        p.stdin.write((json.dumps(m) + "\n").encode())
    p.stdin.flush()
    got = False
    watchdog = threading.Timer(MCP_TIMEOUT_S, p.kill)
    watchdog.start()
    for line in p.stdout:
        try:
            if json.loads(line).get("id") == 2:
                got = True
                break
        except json.JSONDecodeError:
            continue
    watchdog.cancel()
    wall = time.perf_counter() - t0
    rss = rss_kb(p.pid)
    p.stdin.close()
    _, _, ru = os.wait4(p.pid, 0)
    if not got:
        print("warning: no tools/list reply", file=sys.stderr)
    return wall, ru.ru_utime + ru.ru_stime, rss


def main() -> int:
    ap = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    ap.add_argument("--n", type=int, default=20)
    ap.add_argument("--warmup", type=int, default=2)
    ap.add_argument("--mcp", action="store_true")
    ap.add_argument("--isolate", action="store_true")
    ap.add_argument("--json", action="store_true")
    ap.add_argument("--label", default="")
    ap.add_argument("cmd", nargs=argparse.REMAINDER)
    args = ap.parse_args()
    cmd = args.cmd[1:] if args.cmd[:1] == ["--"] else args.cmd
    if not cmd:
        ap.error("command required after --")

    with tempfile.TemporaryDirectory(prefix="perf-startup-") as root:
        env = isolated_env(root) if args.isolate else dict(os.environ)
        fn = run_mcp if args.mcp else run_cli
        for _ in range(args.warmup):
            fn(cmd, env)
        load = os.getloadavg()
        walls, cpus, rsss = [], [], []
        for _ in range(args.n):
            w, c, r = fn(cmd, env)
            walls.append(w * 1000)
            cpus.append(c * 1000)
            rsss.append(r)

    res = {
        "label": args.label or " ".join([os.path.basename(cmd[0]), *cmd[1:]]),
        "n": args.n,
        "load1": round(load[0], 2),
        "wall_ms_p50": round(statistics.median(walls), 1),
        "wall_ms_p95": round(pct(walls, 95), 1),
        "wall_ms_min": round(min(walls), 1),
        "cpu_ms_p50": round(statistics.median(cpus), 1),
        "rss_kb_p50": int(statistics.median(rsss)),
    }
    if args.json:
        print(json.dumps(res))
    else:
        print(
            f"{res['label']:<40} load {res['load1']:>5}  wall p50 {res['wall_ms_p50']:>7.1f} ms"
            f" p95 {res['wall_ms_p95']:>7.1f}  cpu p50 {res['cpu_ms_p50']:>6.1f} ms  rss {res['rss_kb_p50'] / 1024:.1f} MB"
        )
    return 0


if __name__ == "__main__":
    sys.exit(main())
