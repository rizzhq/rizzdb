#!/usr/bin/env python3
"""Summarize cargo-llvm-cov branch coverage and cargo-mutants outcomes for RizzDB.

Subcommands:
- `coverage-report <cov.json>`: summarizes per-crate and key recovery/error/spill file coverage
  (lines, regions, functions, branches) from `cargo +nightly llvm-cov --branch --json`.
- `mutants-report <outcomes.json>`: summarizes caught/missed/timeout/unviable mutants and kill
  rate from `cargo mutants` `outcomes.json`.
"""

from __future__ import annotations

import argparse
import json
import sys
from dataclasses import dataclass
from pathlib import Path

TARGET_CRATES: tuple[str, ...] = (
    "rizzdb-log",
    "rizzdb-lsm",
    "rizzdb-store",
    "rizzdb-exec",
    "rizzdb-txn",
)

KEY_SUBPATHS: tuple[str, ...] = (
    "crates/rizzdb-log/src/wal.rs",
    "crates/rizzdb-log/src/recovery.rs",
    "crates/rizzdb-log/src/checkpoint.rs",
    "crates/rizzdb-log/src/manifest.rs",
    "crates/rizzdb-log/src/blob.rs",
    "crates/rizzdb-lsm/src/compact.rs",
    "crates/rizzdb-lsm/src/flush.rs",
    "crates/rizzdb-lsm/src/run.rs",
    "crates/rizzdb-store/src/blobs.rs",
    "crates/rizzdb-store/src/chunked.rs",
    "crates/rizzdb-store/src/lsm.rs",
    "crates/rizzdb-exec/src/spill.rs",
    "crates/rizzdb-exec/src/meter.rs",
    "crates/rizzdb-txn/src/recovery.rs",
    "crates/rizzdb-txn/src/verify.rs",
    "crates/rizzdb-txn/src/backup.rs",
    "crates/rizzdb-txn/src/txn/commit.rs",
    "crates/rizzdb-txn/src/txn/spill.rs",
)


@dataclass
class CovCounts:
    lines_cov: int = 0
    lines_tot: int = 0
    regions_cov: int = 0
    regions_tot: int = 0
    funcs_cov: int = 0
    funcs_tot: int = 0
    branches_cov: int = 0
    branches_tot: int = 0

    def add(self, other: CovCounts) -> None:
        self.lines_cov += other.lines_cov
        self.lines_tot += other.lines_tot
        self.regions_cov += other.regions_cov
        self.regions_tot += other.regions_tot
        self.funcs_cov += other.funcs_cov
        self.funcs_tot += other.funcs_tot
        self.branches_cov += other.branches_cov
        self.branches_tot += other.branches_tot

    def to_dict(self) -> dict[str, object]:
        return {
            "lines": [self.lines_cov, self.lines_tot, pct(self.lines_cov, self.lines_tot)],
            "regions": [
                self.regions_cov,
                self.regions_tot,
                pct(self.regions_cov, self.regions_tot),
            ],
            "functions": [self.funcs_cov, self.funcs_tot, pct(self.funcs_cov, self.funcs_tot)],
            "branches": [
                self.branches_cov,
                self.branches_tot,
                pct(self.branches_cov, self.branches_tot),
            ],
        }


def pct(covered: int, total: int) -> float:
    if total == 0:
        return 100.0
    return round(100.0 * covered / total, 2)


def normalize_relpath(raw_path: str) -> str:
    norm = raw_path.replace("\\", "/")
    marker = "/crates/"
    idx = norm.find(marker)
    if idx != -1:
        return norm[idx + 1 :]
    if norm.startswith("crates/"):
        return norm
    return norm


def crate_of(relpath: str) -> str | None:
    parts = relpath.split("/")
    if len(parts) >= 3 and parts[0] == "crates" and parts[2] == "src":
        return parts[1]
    return None


def is_test_source(relpath: str) -> bool:
    name = relpath.rsplit("/", 1)[-1]
    return name.endswith(("tests.rs", "_loom.rs")) or "/tests/" in relpath or "/loom_" in relpath


def summarize_coverage(data: dict[str, object]) -> dict[str, object]:
    crates: dict[str, CovCounts] = {c: CovCounts() for c in TARGET_CRATES}
    key_files: dict[str, CovCounts] = {}
    all_totals = CovCounts()

    entries = data.get("data", [])
    if not isinstance(entries, list):
        raise TypeError("coverage JSON missing top-level 'data' list")

    for entry in entries:
        if not isinstance(entry, dict):
            continue
        files = entry.get("files", [])
        if not isinstance(files, list):
            continue
        for fobj in files:
            if not isinstance(fobj, dict):
                continue
            raw = str(fobj.get("filename", ""))
            rel = normalize_relpath(raw)
            crate = crate_of(rel)
            if crate not in crates or is_test_source(rel):
                continue
            summary = fobj.get("summary", {})
            if not isinstance(summary, dict):
                continue
            counts = CovCounts(
                lines_cov=int(_metric(summary, "lines", "covered")),
                lines_tot=int(_metric(summary, "lines", "count")),
                regions_cov=int(_metric(summary, "regions", "covered")),
                regions_tot=int(_metric(summary, "regions", "count")),
                funcs_cov=int(_metric(summary, "functions", "covered")),
                funcs_tot=int(_metric(summary, "functions", "count")),
                branches_cov=int(_metric(summary, "branches", "covered")),
                branches_tot=int(_metric(summary, "branches", "count")),
            )
            crates[crate].add(counts)
            all_totals.add(counts)
            if rel in KEY_SUBPATHS:
                key_files.setdefault(rel, CovCounts()).add(counts)

    return {
        "crates": {k: v.to_dict() for k, v in crates.items()},
        "total": all_totals.to_dict(),
        "key_files": {k: key_files[k].to_dict() for k in KEY_SUBPATHS if k in key_files},
    }


def _metric(summary: dict[str, object], section: str, field: str) -> int:
    sec = summary.get(section)
    if isinstance(sec, dict):
        val = sec.get(field, 0)
        if isinstance(val, (int, float)):
            return int(val)
    return 0


def format_coverage_table(report: dict[str, object]) -> str:
    lines: list[str] = []
    lines.append("## Per-crate production coverage")
    lines.append(f"{'Crate':<18} {'Lines':>16} {'Regions':>16} {'Functions':>16} {'Branches':>16}")
    crates = report["crates"]
    assert isinstance(crates, dict)
    for name in TARGET_CRATES:
        if name in crates:
            lines.append(_fmt_cov_row(name, crates[name]))
    lines.append(_fmt_cov_row("TOTAL", report["total"]))

    key_files = report["key_files"]
    assert isinstance(key_files, dict)
    if key_files:
        lines.append("")
        lines.append("## Key recovery, durability, and spill files")
        lines.append(f"{'File':<42} {'Lines':>14} {'Branches':>18}")
        for path, metrics in key_files.items():
            lc, lt, lp = metrics["lines"]
            bc, bt, bp = metrics["branches"]
            lines.append(f"{path:<42} {lp:6.2f}% ({lc}/{lt})  {bp:6.2f}% ({bc}/{bt})")
    return "\n".join(lines)


def _fmt_cov_row(label: str, metrics: object) -> str:
    assert isinstance(metrics, dict)
    lp = metrics["lines"][2]
    rp = metrics["regions"][2]
    fp = metrics["functions"][2]
    bc, bt, bp = metrics["branches"]
    return f"{label:<18} {lp:15.2f}% {rp:15.2f}% {fp:15.2f}% {bp:6.2f}% ({bc}/{bt})"


def summarize_mutants(raw: object) -> dict[str, object]:
    if isinstance(raw, dict) and isinstance(raw.get("outcomes"), list):
        outcomes = raw["outcomes"]
    elif isinstance(raw, list):
        outcomes = raw
    else:
        raise TypeError("outcomes JSON must be a list or object with 'outcomes' list")

    counts = {"caught": 0, "missed": 0, "timeout": 0, "unviable": 0, "other": 0}
    per_file: dict[str, dict[str, int]] = {}
    missed_list: list[dict[str, object]] = []

    for item in outcomes:
        if not isinstance(item, dict):
            continue
        scenario = item.get("scenario")
        if scenario == "Baseline" or (isinstance(scenario, dict) and "Mutant" not in scenario):
            continue
        mutant = scenario.get("Mutant") if isinstance(scenario, dict) else None
        if not isinstance(mutant, dict):
            continue
        summary = str(item.get("summary", ""))
        rel = normalize_relpath(str(mutant.get("file", "")))
        file_stats = per_file.setdefault(
            rel, {"caught": 0, "missed": 0, "timeout": 0, "unviable": 0, "other": 0}
        )
        if summary == "CaughtMutant":
            counts["caught"] += 1
            file_stats["caught"] += 1
        elif summary == "MissedMutant":
            counts["missed"] += 1
            file_stats["missed"] += 1
            span = mutant.get("span", {})
            start = span.get("start", {}) if isinstance(span, dict) else {}
            fn = mutant.get("function", {})
            fn_name = fn.get("function_name", "") if isinstance(fn, dict) else ""
            missed_list.append(
                {
                    "file": rel,
                    "line": int(start.get("line", 0)) if isinstance(start, dict) else 0,
                    "function": str(fn_name),
                    "replacement": str(mutant.get("replacement", "")),
                    "genre": str(mutant.get("genre", "")),
                }
            )
        elif summary == "Timeout":
            counts["timeout"] += 1
            file_stats["timeout"] += 1
        elif summary == "Unviable":
            counts["unviable"] += 1
            file_stats["unviable"] += 1
        else:
            counts["other"] += 1
            file_stats["other"] += 1

    tested = counts["caught"] + counts["missed"] + counts["timeout"]
    effective_killed = counts["caught"] + counts["timeout"]
    return {
        "counts": counts,
        "tested": tested,
        "kill_rate_pct": pct(effective_killed, tested),
        "strict_kill_rate_pct": pct(counts["caught"], counts["caught"] + counts["missed"]),
        "per_file": per_file,
        "missed": missed_list,
    }


def format_mutants_table(report: dict[str, object]) -> str:
    c = report["counts"]
    assert isinstance(c, dict)
    lines = [
        "## Mutation summary",
        (
            f"caught={c['caught']} missed={c['missed']} timeout={c['timeout']} "
            f"unviable={c['unviable']} | strict kill rate={report['strict_kill_rate_pct']:.2f}% "
            f"(incl. timeout={report['kill_rate_pct']:.2f}%)"
        ),
        "",
        f"{'File':<46} {'Caught':>7} {'Missed':>7} {'T/O':>5} {'Unv':>5} {'Kill%':>8}",
    ]
    per_file = report["per_file"]
    assert isinstance(per_file, dict)
    for path in sorted(per_file):
        st = per_file[path]
        kr = pct(st["caught"], st["caught"] + st["missed"])
        lines.append(
            f"{path:<46} {st['caught']:7d} {st['missed']:7d} {st['timeout']:5d} {st['unviable']:5d} {kr:7.2f}%"
        )
    missed = report["missed"]
    assert isinstance(missed, list)
    if missed:
        lines.append("")
        lines.append(f"## Missed mutants ({len(missed)})")
        for m in missed:
            lines.append(f"- {m['file']}:{m['line']} ({m['function']}): -> {m['replacement']}")
    return "\n".join(lines)


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="cmd", required=True)

    cov = sub.add_parser("coverage-report", help="Summarize cargo llvm-cov --json output")
    cov.add_argument("path", type=Path, help="Path to cargo llvm-cov --json file")
    cov.add_argument("--json", action="store_true", help="Emit JSON summary")

    mut = sub.add_parser("mutants-report", help="Summarize cargo mutants outcomes.json")
    mut.add_argument("path", type=Path, help="Path to mutants.out/outcomes.json")
    mut.add_argument("--json", action="store_true", help="Emit JSON summary")
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    raw = json.loads(args.path.read_text(encoding="utf-8"))
    if args.cmd == "coverage-report":
        report = summarize_coverage(raw)
        if args.json:
            print(json.dumps(report, indent=2))
        else:
            print(format_coverage_table(report))
        return 0
    if args.cmd == "mutants-report":
        report = summarize_mutants(raw)
        if args.json:
            print(json.dumps(report, indent=2))
        else:
            print(format_mutants_table(report))
        return 0
    return 2


if __name__ == "__main__":
    sys.exit(main())
