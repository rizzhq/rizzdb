#!/usr/bin/env python3
"""Diff two `compare.py` JSONL result files and print Markdown delta tables.

Usage:
    scripts/bench/compare-diff.py BEFORE.jsonl AFTER.jsonl [--engines rizzdb-row,rizzdb-column]
"""

from __future__ import annotations

import argparse
import json
import statistics
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent / "compare"))
import compare


def load_jsonl(path: Path) -> list[dict]:
    with path.open(encoding="utf-8") as f:
        return [json.loads(line) for line in f if line.strip()]


def fmt_latency_delta(before: float, after: float) -> str:
    if before <= 0 or after <= 0:
        return f"{compare.fmt_ms(before)} -> {compare.fmt_ms(after)}"
    speedup = before / after
    if speedup >= 1.05:
        tag = f"**{speedup:.2f}x faster**"
    elif speedup <= 0.95:
        tag = f"{after / before:.2f}x slower"
    else:
        tag = f"{speedup:.2f}x"
    return f"{compare.fmt_ms(before)} -> {compare.fmt_ms(after)} ({tag})"


def fmt_rate_delta(
    before_rate: float, after_rate: float, before_p99: float, after_p99: float
) -> str:
    ratio = after_rate / before_rate if before_rate > 0 else 1.0
    tag = f"**{ratio:.2f}x**" if ratio >= 1.05 else f"{ratio:.2f}x"
    return (
        f"{before_rate:.0f} -> {after_rate:.0f}/s ({tag}); "
        f"p99 {compare.fmt_ms(before_p99)} -> {compare.fmt_ms(after_p99)} ms"
    )


def diff_reports(
    before_rows: list[dict], after_rows: list[dict], only_engines: list[str] | None = None
) -> str:
    b_table, _, b_figs, _, b_conc = compare.collect(before_rows)
    a_table, _, a_figs, _, a_conc = compare.collect(after_rows)
    present = set(b_figs) | set(a_figs)
    engines = [
        e for e in compare.ENGINES if e in present and (not only_engines or e in only_engines)
    ]
    lines: list[str] = []

    for cls in compare.CLASSES:
        if cls not in b_table and cls not in a_table:
            continue
        names: list[str] = []
        for src in (b_table.get(cls, {}), a_table.get(cls, {})):
            for n in src:
                if n not in names:
                    names.append(n)
        lines += [
            f"### {cls} (ms: before -> after)",
            "",
            "| query | " + " | ".join(engines) + " |",
            "| --- |" + " --- |" * len(engines),
        ]
        for name in names:
            b_cell = b_table.get(cls, {}).get(name, {})
            a_cell = a_table.get(cls, {}).get(name, {})
            cols = []
            for e in engines:
                bv = b_cell.get(e)
                av = a_cell.get(e)
                if isinstance(bv, list) and isinstance(av, list):
                    cols.append(fmt_latency_delta(statistics.median(bv), statistics.median(av)))
                elif isinstance(av, list):
                    cols.append(f"- -> {compare.fmt_ms(statistics.median(av))}")
                elif isinstance(bv, list):
                    cols.append(f"{compare.fmt_ms(statistics.median(bv))} -> -")
                elif bv is not None or av is not None:
                    cols.append("error")
                else:
                    cols.append("")
            lines.append(f"| {name} | " + " | ".join(cols) + " |")
        lines.append("")

        conc_names = [n for n in names if (cls, n) in b_conc or (cls, n) in a_conc]
        if conc_names:
            lines += [
                f"### {cls}: concurrent commits (before -> after)",
                "",
                "| query | " + " | ".join(engines) + " |",
                "| --- |" + " --- |" * len(engines),
            ]
            for name in conc_names:
                b_cell = b_conc.get((cls, name), {})
                a_cell = a_conc.get((cls, name), {})
                cols = []
                for e in engines:
                    bv = b_cell.get(e)
                    av = a_cell.get(e)
                    if bv and av:
                        b_p99 = statistics.median(t for t, _ in bv)
                        b_rate = statistics.median(r for _, r in bv)
                        a_p99 = statistics.median(t for t, _ in av)
                        a_rate = statistics.median(r for _, r in av)
                        cols.append(fmt_rate_delta(b_rate, a_rate, b_p99, a_p99))
                    elif av:
                        a_p99 = statistics.median(t for t, _ in av)
                        a_rate = statistics.median(r for _, r in av)
                        cols.append(f"- -> {a_rate:.0f}/s; p99 {compare.fmt_ms(a_p99)} ms")
                    elif bv:
                        b_p99 = statistics.median(t for t, _ in bv)
                        b_rate = statistics.median(r for _, r in bv)
                        cols.append(f"{b_rate:.0f}/s; p99 {compare.fmt_ms(b_p99)} ms -> -")
                    else:
                        cols.append("")
                lines.append(f"| {name} | " + " | ".join(cols) + " |")
            lines.append("")

    lines += [
        "### operation (before -> after)",
        "",
        "| engine | open (ms) | peak memory (MiB) | on disk (MiB) |",
        "| --- | --- | --- | --- |",
    ]
    for e in engines:
        bf = b_figs.get(e, {"open_ms": [], "peak_rss_kb": [], "disk_bytes": None})
        af = a_figs.get(e, {"open_ms": [], "peak_rss_kb": [], "disk_bytes": None})
        open_s = (
            fmt_latency_delta(statistics.median(bf["open_ms"]), statistics.median(af["open_ms"]))
            if bf["open_ms"] and af["open_ms"]
            else ""
        )
        rss_s = (
            f"{max(bf['peak_rss_kb']) / 1024:.0f} -> {max(af['peak_rss_kb']) / 1024:.0f}"
            if bf["peak_rss_kb"] and af["peak_rss_kb"]
            else ""
        )
        disk_s = (
            f"{bf['disk_bytes'] / (1 << 20):.0f} -> {af['disk_bytes'] / (1 << 20):.0f}"
            if bf["disk_bytes"] and af["disk_bytes"]
            else ""
        )
        lines.append(f"| {e} | {open_s} | {rss_s} | {disk_s} |")
    return "\n".join(lines)


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("before", type=Path)
    parser.add_argument("after", type=Path)
    parser.add_argument("--engines", help="comma-separated engine filter")
    args = parser.parse_args(argv)
    only = [e.strip() for e in args.engines.split(",") if e.strip()] if args.engines else None
    print(diff_reports(load_jsonl(args.before), load_jsonl(args.after), only_engines=only))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
