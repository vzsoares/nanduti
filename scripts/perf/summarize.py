#!/usr/bin/env python3
"""Median and spread per variant from baseline.py JSON lines, as markdown.

  scripts/perf/summarize.py docs/perf/runs/idle.jsonl [more.jsonl ...]

Each cell is `median (min–max)` over the runs of that variant.
"""

from __future__ import annotations

import json
import statistics
import sys
from collections import defaultdict
from collections.abc import Callable
from typing import Any

Row = dict[str, Any]


def cell(vals: list[float], fmt: str) -> str:
    if not vals:
        return "—"
    med = statistics.median(vals)
    if len(vals) == 1:
        return fmt.format(med)
    return f"{fmt.format(med)} ({fmt.format(min(vals))}–{fmt.format(max(vals))})"


def idle_cpu(r: Row) -> float:
    return float(sum(p["cpu_pct"] for k, p in r["idle"].items() if k != "tmux"))


def rss_mb(role: str) -> Callable[[Row], float | None]:
    def get(r: Row) -> float | None:
        p = r["idle"].get(role)
        return None if p is None else float(p["rss_kb"]) / 1024

    return get


def forks(r: Row) -> float:
    return float(sum(p["forks_seen"] for p in r["idle"].values()))


def lat(stat: str, which: str = "first_byte_ms") -> Callable[[Row], float | None]:
    def get(r: Row) -> float | None:
        v = (r["latency"].get(which) or {}).get(stat)
        return None if v is None else float(v)

    return get


def misses(r: Row) -> float:
    return float(r["latency"].get("misses", 0))


def start(key: str, field: str) -> Callable[[Row], float | None]:
    def get(r: Row) -> float | None:
        v = (r.get("startup") or {}).get(key)
        if v is None:
            return None
        x = float(v[field])
        return x / 1024 if field.startswith("rss") else x

    return get


METRICS: list[tuple[str, Callable[[Row], float | None], str]] = [
    ("idle CPU, manager processes (% of a core)", idle_cpu, "{:.2f}"),
    ("forks seen during the idle sample", forks, "{:.0f}"),
    ("daemon RSS (MB)", rss_mb("daemon"), "{:.1f}"),
    ("TUI RSS (MB)", rss_mb("tui"), "{:.1f}"),
    ("key→first byte p50 (ms)", lat("p50"), "{:.2f}"),
    ("key→first byte p95 (ms)", lat("p95"), "{:.2f}"),
    ("key→frame done p95 (ms)", lat("p95", "frame_done_ms"), "{:.2f}"),
    ("missed keys", misses, "{:.0f}"),
    ("`--version` wall p50 (ms)", start("version", "wall_ms_p50"), "{:.1f}"),
    ("`--version` RSS (MB)", start("version", "rss_kb_p50"), "{:.1f}"),
    ("`sessions --json` wall p50 (ms)", start("sessions", "wall_ms_p50"), "{:.1f}"),
    ("`sessions --json` RSS (MB)", start("sessions", "rss_kb_p50"), "{:.1f}"),
    ("MCP spawn→tools/list p50 (ms)", start("mcp", "wall_ms_p50"), "{:.1f}"),
    ("MCP RSS (MB)", start("mcp", "rss_kb_p50"), "{:.1f}"),
]


def main() -> int:
    rows: list[Row] = []
    for path in sys.argv[1:]:
        with open(path) as f:
            rows += [json.loads(line) for line in f if line.strip()]
    by: dict[str, list[Row]] = defaultdict(list)
    for r in rows:
        by[r["variant"]].append(r)
    names = list(by)
    loads = [float(r["load1_idle"]) for r in rows]
    print(f"runs: {len(rows)}, load1 {min(loads):.1f}–{max(loads):.1f}\n")
    print("| metric | " + " | ".join(f"{n} (n={len(by[n])})" for n in names) + " |")
    print("|---|" + "---|" * len(names))
    for label, get, fmt in METRICS:
        cells = []
        for n in names:
            vals = [v for v in (get(r) for r in by[n]) if v is not None]
            cells.append(cell(vals, fmt))
        if any(c != "—" for c in cells):
            print(f"| {label} | " + " | ".join(cells) + " |")
    return 0


if __name__ == "__main__":
    sys.exit(main())
