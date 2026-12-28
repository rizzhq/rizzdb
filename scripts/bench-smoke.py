#!/usr/bin/env python3
"""Same-host performance smoke over the release benchmark suites, with a JSON baseline diff.

Runs, `--rounds` times each, the suites of the performance protocol on release builds:

- `oltp`: `rizzdb-experiment oltp-embedded` (mean microseconds per operation);
- `fts`: `rizzdb-experiment fts-probe` (p50 per query, milliseconds per updated document);
- `eshop`: `rizzdb-experiment eshop-analytics` (Q1-Q3 warm median);
- `sql`: `rizzdb-sqlbench` over the `items` suite in `crates/rizzdb-bench/suites/items/`
  (generated here, deterministically: 50,000 rows with a `(cat, price)` index, a full-text
  index on `title` and a JSON bitmap on `attrs`): `read.json` on the loaded database, then
  `dml.json` on a fresh copy of it each round, so writes never change what later runs read.

A metric is the median over the rounds, lower is better. A comparison exits 1 when a metric
is more than `--threshold` percent (default 10) slower, the plan of an `explain_*` query
changed, or a query's rows differ. With `--noise PATH` (the `--save-comparison` output of a run
of one build against itself on the same host, typically run with `--calibrate-noise` so A/A timing
jitter does not fail the calibration step while still checking plan/row-digest parity), a metric
must also be slower by more than the threshold plus its own A/A delta: a metric whose A/A delta
exceeds the threshold is marked `NOISY` and judged on that wider bar. Two ways to compare, both on
one host:

- `--baseline-bin-dir B --bin-dir C` (preferred): runs both builds in one invocation, their
  rounds interleaved, so that the drift of a shared or throttled host (whole runs minutes
  apart differ by tens of percent on a cloud devbox) lands on both sides alike;
- `--save-baseline PATH` writes a run's metrics, plans and row digests as JSON, and a later
  `--compare PATH` diffs a run against it.

`--env KEY=VALUE` (repeatable) sets a variable for the candidate's runs only: with
`--baseline-bin-dir` naming the candidate's own directory, one build is compared with itself
under the variable.

`--scale full` (default) uses the protocol's arguments; `--scale quick` is a seconds-long run
for checking the script itself.

`--callgrind` measures the `sql` suite's queries in instructions instead of time, for
sub-millisecond queries whose wall-clock A/B a shared host cannot decide: each query runs
under `valgrind --tool=callgrind` per build on the loaded database (`dml_*` on fresh copies),
once with its warmups only and once with its warmups and its measured runs (a read query: as
many as reach `CALLGRIND_TARGET` instructions, sized by a short probe; a write query: each of
its statements once, as in its suite), and its metric is the difference per measured run of
the main thread's
instructions (the statements run there; the background maintenance threads, whose work varies
between identical processes, are left out), so opening the database and the warmups cancel out. The counts are deterministic, so one round is taken; `--queries`
narrows the run to some queries (`explain_*` plans are not measured). The threshold, `--noise`
and the row digests apply as to times.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import random
import re
import shutil
import statistics
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SUITE = ROOT / "crates" / "rizzdb-bench" / "suites" / "items"
SUITES = ("oltp", "fts", "eshop", "sql")
# Under callgrind, the main thread's count varies by up to about 1M instructions between
# identical processes (allocation patterns: `memcpy` and `malloc`), so a read query runs until
# its measured runs reach about this many instructions (a probe of `CALLGRIND_PROBE_RUNS` runs
# estimates its cost), at most `CALLGRIND_MAX_RUNS` times.
CALLGRIND_TARGET = 100_000_000
CALLGRIND_PROBE_RUNS = 8
CALLGRIND_MAX_RUNS = 20_000
SCALES = {
    "full": {
        "oltp": [
            "--rows",
            "50000",
            "--reads",
            "50000",
            "--scans",
            "5000",
            "--sync-ops",
            "1000",
            "--async-ops",
            "10000",
            "--seed",
            "1",
        ],
        # 1,000 updates: 50 (about 1.5 ms) moved by a third between rounds of one build.
        "fts": ["--rows", "50000", "--reps", "15", "--updates", "1000"],
        "eshop": ["--lines", "200000"],
        "items": 50_000,
    },
    "quick": {
        "oltp": [
            "--rows",
            "2000",
            "--reads",
            "2000",
            "--scans",
            "200",
            "--sync-ops",
            "50",
            "--async-ops",
            "500",
            "--seed",
            "1",
        ],
        "fts": ["--rows", "2000", "--reps", "3", "--updates", "5"],
        "eshop": ["--lines", "20000"],
        "items": 50_000,
        "sql_quick": True,
    },
}
BRANDS = ("nord", "aether", "vela", "orbit", "kite", "lumen", "terra", "pike")
COLORS = ("red", "green", "blue", "black", "white", "silver")
WORDS = [
    "carbon",
    "laptop",
    "steel",
    "kettle",
    "oak",
    "desk",
    "linen",
    "shirt",
    "wool",
    "coat",
    "glass",
    "lamp",
    "copper",
    "pan",
    "cotton",
    "towel",
    "leather",
    "bag",
    "rubber",
    "boot",
    "paper",
    "notebook",
    "ceramic",
    "mug",
    "bamboo",
    "board",
    "nylon",
    "tent",
    "canvas",
    "shoe",
    "silk",
    "scarf",
    "granite",
    "tile",
    "brass",
    "hook",
    "maple",
    "chair",
    "velvet",
    "sofa",
    "titanium",
    "watch",
    "plastic",
    "bottle",
    "marble",
    "vase",
    "denim",
    "jacket",
    "felt",
    "hat",
]


def generate_items(path: Path, rows: int, seed: int = 1) -> None:
    """Writes the `items` rows as tab-separated `id cat price qty title attrs` (types `iiiitj`).

    The rows depend on `rows` and `seed` only: `random.Random` with an integer seed and
    `randrange` are stable across Python versions.
    """
    r = random.Random(seed)
    with path.open("w", encoding="utf-8") as f:
        for i in range(1, rows + 1):
            # A skewed vocabulary: early words are frequent, late ones rare.
            words = [
                WORDS[min(int(r.expovariate(1 / 8)), len(WORDS) - 1)]
                for _ in range(r.randrange(3, 7))
            ]
            attrs = {
                "brand": BRANDS[r.randrange(len(BRANDS))],
                "color": COLORS[r.randrange(len(COLORS))],
                "size": r.randrange(1, 11),
            }
            f.write(
                f"{i}\t{r.randrange(50)}\t{r.randrange(100, 100_000)}\t{r.randrange(500)}\t"
                f"{' '.join(words)}\t{json.dumps(attrs, sort_keys=True)}\n"
            )


def json_lines(text: str) -> list[dict]:
    """The JSON objects among the lines of `text` (other lines are ignored)."""
    out = []
    for line in text.splitlines():
        line = line.strip()
        if line.startswith("{"):
            try:
                out.append(json.loads(line))
            except json.JSONDecodeError:
                continue
    return out


def oltp_metrics(report: dict) -> dict[str, float]:
    """Mean microseconds per operation of each `oltp-embedded` step."""
    return {
        f"oltp/{op['name']}": op["elapsed_ms"] * 1000.0 / op["ops"]
        for op in report["ops"]
        if op.get("ops")
    }


def fts_metrics(report: dict) -> dict[str, float]:
    out = {f"fts/{q['name']}": q["p50_ms"] for q in report["queries"]}
    out["fts/fts_update_docs"] = report["update_per_doc_ms"]
    return out


def eshop_metrics(report: dict) -> dict[str, float]:
    return {f"eshop/Q{i + 1}": ms for i, ms in enumerate(report["warm_median_ms"])}


def rows_digest(rows: object) -> str:
    return hashlib.sha256(json.dumps(rows, sort_keys=True).encode()).hexdigest()[:16]


def plan_lines(rows: list[str]) -> list[str]:
    """The plan of an `EXPLAIN` or `EXPLAIN ANALYZE`: its lines before the first blank one or
    the `Rows: N` line (`ANALYZE` appends the run's rows and timings after the plan)."""
    out = []
    for r in rows:
        if not r.strip() or re.fullmatch(r"Rows: \d+", r.strip()):
            break
        out.append(r)
    return out


def sql_metrics(lines: list[dict], prefix: str = "sql") -> tuple[dict[str, float], dict, dict]:
    """A `rizzdb-sqlbench run`'s medians, `explain_*` plans and row digests.

    A query that failed raises: a broken suite must not pass as an empty one.
    """
    metrics, plans, digests = {}, {}, {}
    for line in lines:
        name = line.get("name")
        if name is None:
            continue
        if "error" in line:
            raise RuntimeError(f"{prefix}/{name}: {line['error']}")
        if name.startswith("explain_"):
            plan = plan_lines([r[0] for r in line["rows"]])
            if not plan:
                raise RuntimeError(f"{prefix}/{name}: empty EXPLAIN plan")
            plans[f"{prefix}/{name}"] = plan
            continue
        metrics[f"{prefix}/{name}"] = statistics.median(line["ms"])
        digests[f"{prefix}/{name}"] = rows_digest(line["rows"])
    return metrics, plans, digests


def run(cmd: list[str], env: dict[str, str] | None = None) -> str:
    shown = " ".join(f"{k}={v}" for k, v in (env or {}).items())
    print("+ " + (shown + " " if shown else "") + " ".join(cmd), file=sys.stderr, flush=True)
    done = subprocess.run(
        cmd,
        capture_output=True,
        text=True,
        check=False,
        env={**os.environ, **env} if env else None,
    )
    if done.returncode != 0:
        raise RuntimeError(f"{cmd[0]} failed ({done.returncode}):\n{done.stderr[-4000:]}")
    return done.stdout


def last_json(text: str, what: str) -> dict:
    found = json_lines(text)
    if not found:
        raise RuntimeError(f"{what}: no JSON line in its output")
    return found[-1]


def fresh(path: Path) -> Path:
    shutil.rmtree(path, ignore_errors=True)
    return path


def quick_sql_plan(src: Path, work: Path) -> Path:
    """Writes a 1-repeat, 0-warmup copy of `src` under `work` for `--scale quick` self-tests."""
    plan = json.loads(src.read_text(encoding="utf-8"))
    plan["warmups"] = 0
    plan["repeats"] = 1
    for q in plan.get("queries", ()):
        if "warmups" in q:
            q["warmups"] = 0
        if "repeats" in q:
            q["repeats"] = 1
    out = work / f"quick-{src.name}"
    out.write_text(json.dumps(plan), encoding="utf-8")
    return out


def round_once(
    bins: Path,
    work: Path,
    suites: list[str],
    scale: dict,
    result: dict,
    env: dict[str, str] | None = None,
) -> dict[str, float]:
    """One round of `suites`: their metrics; plans and digests go into `result`."""
    exp, sqlbench = str(bins / "rizzdb-experiment"), str(bins / "rizzdb-sqlbench")
    metrics: dict[str, float] = {}
    if "oltp" in suites:
        out = run(
            [
                exp,
                "oltp-embedded",
                "--dir",
                str(fresh(work / "oltp")),
                *scale["oltp"],
                "--json",
            ],
            env,
        )
        metrics |= oltp_metrics(last_json(out, "oltp-embedded"))
    if "fts" in suites:
        out = run(
            [
                exp,
                "fts-probe",
                "--dir",
                str(fresh(work / "fts")),
                *scale["fts"],
                "--json",
            ],
            env,
        )
        metrics |= fts_metrics(last_json(out, "fts-probe"))
    if "eshop" in suites:
        out = run(
            [
                exp,
                "eshop-analytics",
                "--dir",
                str(fresh(work / "eshop")),
                *scale["eshop"],
                "--json",
            ],
            env,
        )
        metrics |= eshop_metrics(last_json(out, "eshop-analytics"))
    if "sql" in suites:
        db = work / "items-db"
        for plan, prefix in (("read.json", "sql"), ("dml.json", "dml")):
            target = db
            if prefix == "dml":
                target = fresh(work / "items-dml")
                shutil.copytree(db, target)
            plan_path = (
                quick_sql_plan(SUITE / plan, work) if scale.get("sql_quick") else SUITE / plan
            )
            out = run(
                [
                    sqlbench,
                    "run",
                    "--dir",
                    str(target),
                    "--storage",
                    "row",
                    "--plan",
                    str(plan_path),
                ],
                env,
            )
            m, plans, digests = sql_metrics(json_lines(out), prefix)
            metrics |= m
            result["plans"] |= plans
            result["digests"] |= digests
    return metrics


def callgrind_total(text: str) -> int:
    """The instruction count of a callgrind output file (its `summary:` or `totals:` line)."""
    for line in text.splitlines():
        key, _, value = line.partition(":")
        if key in ("summary", "totals") and value.split():
            return int(value.split()[0])
    raise RuntimeError("callgrind output without a summary line")


def callgrind_runs(statements: int, per_run: float | None) -> int:
    """Measured runs of a read query of `statements` statements: a multiple of their number (so
    each weighs the same), at least `CALLGRIND_PROBE_RUNS`, and with `per_run` (a probe's
    instructions per run) enough to reach `CALLGRIND_TARGET`, at most `CALLGRIND_MAX_RUNS`."""
    want = CALLGRIND_PROBE_RUNS
    if per_run is not None:
        want = max(want, min(CALLGRIND_MAX_RUNS, int(CALLGRIND_TARGET / max(per_run, 1.0))))
    return -(-want // statements) * statements


def callgrind_plan(query: dict, writes: bool, runs: int | None = None) -> tuple[dict, int]:
    """For one suite query: the plan of its warmups and `runs` measured runs (`0`: warmups
    alone), and its number of measured runs. A read query warms up on each statement once; a
    write query (`writes`) runs each statement once at most, as in its suite (an insert's key
    must not repeat): 3 warmups, then the rest, whatever `runs` asks."""
    statements = len(query["sql"])
    if writes:
        warmups = min(3, statements - 1)
        runs = 0 if runs == 0 else statements - warmups
    else:
        warmups = statements
        runs = callgrind_runs(statements, None) if runs is None else runs
    one = {k: v for k, v in query.items() if k not in ("warmups", "repeats")}
    return {"warmups": warmups, "budget_ms": 10**9, "repeats": runs, "queries": [one]}, runs


def callgrind_queries(only: list[str] | None) -> list[tuple[str, dict]]:
    """The `(prefix, query)` pairs `--callgrind` measures: every timed query of `read.json`
    (`sql/`) and `dml.json` (`dml/`), or those named in `only`."""
    found = []
    for plan, prefix in (("read.json", "sql"), ("dml.json", "dml")):
        for query in json.loads((SUITE / plan).read_text(encoding="utf-8"))["queries"]:
            if query["name"].startswith("explain_") or "background" in query:
                continue
            if only is None or query["name"] in only or f"{prefix}/{query['name']}" in only:
                found.append((prefix, query))
    if only is not None:
        named = {f"{p}/{q['name']}" for p, q in found} | {q["name"] for _, q in found}
        missing = sorted(set(only) - named)
        if missing:
            raise RuntimeError(f"--queries: no timed suite query {', '.join(missing)}")
    return found


def callgrind_side(
    bins: Path, work: Path, queries: list[tuple[str, dict]], env: dict[str, str]
) -> dict:
    """One build's instructions per measured run of each query, and its row digests."""
    sqlbench = str(bins / "rizzdb-sqlbench")
    result: dict = {"metrics": {}, "plans": {}, "digests": {}}
    for prefix, query in queries:
        name = f"{prefix}/{query['name']}"
        writes = prefix == "dml"
        warm, _ = callgrind_plan(query, writes, 0)
        base, _ = callgrind_one(sqlbench, work, warm, writes, env)
        probe, runs = callgrind_plan(query, writes)
        count, out = callgrind_one(sqlbench, work, probe, writes, env)
        if not writes:
            per_run = (count - base) / runs
            final, runs = callgrind_plan(query, writes, callgrind_runs(len(query["sql"]), per_run))
            if runs != probe["repeats"]:
                count, out = callgrind_one(sqlbench, work, final, writes, env)
        for line in json_lines(out):
            if "error" in line:
                raise RuntimeError(f"{name}: {line['error']}")
            if line.get("name") == query["name"]:
                result["digests"][name] = rows_digest(line["rows"])
        result["metrics"][name] = round((count - base) / runs, 1)
    return result


def callgrind_one(
    sqlbench: str, work: Path, plan: dict, writes: bool, env: dict[str, str]
) -> tuple[int, str]:
    """One `rizzdb-sqlbench run` of `plan` under callgrind (a write plan on a fresh copy of the
    database): the main thread's instructions and the run's output."""
    plan_path = work / "callgrind-plan.json"
    plan_path.write_text(json.dumps(plan), encoding="utf-8")
    target = work / "items-db"
    if writes:
        target = fresh(work / "items-dml")
        shutil.copytree(work / "items-db", target)
    out_file = work / "callgrind.out"
    out = run(
        [
            "valgrind",
            "--tool=callgrind",
            "--separate-threads=yes",
            f"--callgrind-out-file={out_file}",
            sqlbench,
            "run",
            "--dir",
            str(target),
            "--storage",
            "row",
            "--plan",
            str(plan_path),
        ],
        env,
    )
    # `--separate-threads` writes one file per thread; `-01` is the main thread's.
    main_thread = out_file.with_name(out_file.name + "-01")
    count = callgrind_total(main_thread.read_text(encoding="utf-8"))
    for f in out_file.parent.glob(out_file.name + "-*"):
        f.unlink()
    return count, out


def measure_callgrind(
    sides: list[tuple[Path, Path, dict[str, str]]], scale_name: str, only: list[str] | None
) -> list[dict]:
    """`--callgrind`: each `(bin_dir, work_dir, env)` side's instructions per query run."""
    queries = callgrind_queries(only)
    results = []
    for bins, work, env in sides:
        work.mkdir(parents=True, exist_ok=True)
        load_items(bins, work, SCALES[scale_name]["items"])
        side = callgrind_side(bins, work, queries, env)
        results.append(
            {"scale": scale_name, "unit": "instructions", "rounds": 1, "bin_dir": str(bins)} | side
        )
    return results


def load_items(bins: Path, work: Path, rows: int) -> None:
    data = work / f"items-{rows}.tsv"
    if not data.exists():
        generate_items(data, rows)
    run(
        [
            str(bins / "rizzdb-sqlbench"),
            "load",
            "--dir",
            str(fresh(work / "items-db")),
            "--storage",
            "row",
            "--schema",
            str(SUITE / "schema.sql"),
            "--after",
            str(SUITE / "after.sql"),
            "--table",
            f"items:iiiitj:{data}",
        ]
    )


def measure(
    sides: list[tuple[Path, Path, dict[str, str]]],
    suites: list[str],
    scale_name: str,
    rounds: int,
) -> list[dict]:
    """The results of each `(bin_dir, work_dir, env)` side, their rounds interleaved: round 1
    of every side, then round 2, so that a host's drift lands on all sides alike."""
    scale = SCALES[scale_name]
    results = []
    loaded_by_bins: dict[Path, Path] = {}
    for bins, work, _ in sides:
        work.mkdir(parents=True, exist_ok=True)
        results.append(
            {
                "scale": scale_name,
                "rounds": rounds,
                "bin_dir": str(bins),
                "metrics": {},
                "plans": {},
                "digests": {},
            }
        )
        if "sql" in suites:
            key = bins.resolve()
            prev_db = loaded_by_bins.get(key)
            if prev_db is not None and prev_db.is_dir():
                shutil.copytree(prev_db, fresh(work / "items-db"))
            else:
                load_items(bins, work, scale["items"])
                loaded_by_bins[key] = work / "items-db"
    per_round: list[dict[str, list[float]]] = [{} for _ in sides]
    for _ in range(rounds):
        for (bins, work, env), result, acc in zip(sides, results, per_round, strict=True):
            for k, v in round_once(bins, work, suites, scale, result, env).items():
                acc.setdefault(k, []).append(v)
    for result, acc in zip(results, per_round, strict=True):
        result["metrics"] = {k: round(statistics.median(v), 6) for k, v in sorted(acc.items())}
    return results


def deltas(base: dict, cand: dict) -> dict[str, float]:
    """Each shared metric's change from `base` to `cand`, in percent."""
    bm, cm = base.get("metrics", {}), cand.get("metrics", {})
    return {
        name: round((cm[name] - bm[name]) / bm[name] * 100.0, 3) if bm[name] else 0.0
        for name in sorted(set(bm) & set(cm))
    }


def compare(
    base: dict,
    cand: dict,
    threshold: float,
    noise: dict[str, float] | None = None,
    ignore_timing: bool = False,
) -> tuple[list[str], bool]:
    """The report lines of `cand` against `base`, and whether anything failed. `noise` holds
    each metric's A/A delta: a metric fails only past `threshold` plus its A/A delta. With
    `ignore_timing`, timing deltas are reported without failing while metric/plan/digest sets
    and values must still match (for A/A self-tests on noisy CI hosts)."""
    lines, failed = [], False
    bm, cm = base.get("metrics", {}), cand.get("metrics", {})
    noise = noise or {}
    lines.append(f"{'metric':<40} {'baseline':>12} {'candidate':>12} {'delta':>8}")
    for name in sorted(set(bm) | set(cm)):
        if name not in bm or name not in cm:
            lines.append(
                f"{name:<40} {'only in ' + ('baseline' if name in bm else 'candidate'):>34}"
            )
            if ignore_timing:
                failed = True
            continue
        b, c = bm[name], cm[name]
        delta = (c - b) / b * 100.0 if b else 0.0
        aa = abs(noise.get(name, 0.0))
        flag = f"  NOISY (A/A {aa:.1f}%)" if not ignore_timing and aa > threshold else ""
        if not ignore_timing and delta > threshold + aa:
            flag, failed = flag + "  REGRESSION", True
        lines.append(f"{name:<40} {b:>12.4f} {c:>12.4f} {delta:>+7.1f}%{flag}")
    bp, cp = base.get("plans", {}), cand.get("plans", {})
    if ignore_timing and set(bp) != set(cp):
        failed = True
        lines.append(f"PLAN KEYS DIFFER: {sorted(set(bp) ^ set(cp))}")
    for name in sorted(set(bp) & set(cp)):
        if bp[name] != cp[name]:
            failed = True
            lines.append(f"PLAN CHANGED {name}:")
            lines += ["  - " + x for x in bp[name]]
            lines += ["  + " + x for x in cp[name]]
    bd, cd = base.get("digests", {}), cand.get("digests", {})
    if ignore_timing and set(bd) != set(cd):
        failed = True
        lines.append(f"DIGEST KEYS DIFFER: {sorted(set(bd) ^ set(cd))}")
    for name in sorted(set(bd) & set(cd)):
        if bd[name] != cd[name]:
            failed = True
            lines.append(f"ROWS CHANGED {name}")
    return lines, failed


def build() -> Path:
    run(
        [
            "cargo",
            "build",
            "--release",
            "-p",
            "rizzdb-bench",
            "--bin",
            "rizzdb-experiment",
            "--bin",
            "rizzdb-sqlbench",
        ]
    )
    return ROOT / "target" / "release"


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    p.add_argument(
        "--bin-dir",
        help="directory with release rizzdb-experiment and rizzdb-sqlbench (default: build them)",
    )
    p.add_argument("--work", default=str(ROOT / "target" / "bench-smoke"), help="scratch directory")
    p.add_argument(
        "--suites",
        default=",".join(SUITES),
        help="comma-separated subset of " + ",".join(SUITES),
    )
    p.add_argument(
        "--baseline-bin-dir",
        help="release binaries of the baseline build: run it and the candidate (--bin-dir) "
        "in interleaved rounds and compare them",
    )
    p.add_argument(
        "--env",
        action="append",
        default=[],
        metavar="KEY=VALUE",
        help="environment variable for the candidate's runs only (repeatable)",
    )
    p.add_argument("--scale", choices=sorted(SCALES), default="full")
    p.add_argument(
        "--callgrind",
        action="store_true",
        help="measure the sql suite's queries in instructions under callgrind (see above)",
    )
    p.add_argument(
        "--queries",
        metavar="NAME,...",
        help="with --callgrind: only these queries (e.g. sql_pk_in_50 or dml/dml_insert_row)",
    )
    p.add_argument("--rounds", type=int, default=3)
    p.add_argument("--save-baseline", metavar="PATH")
    p.add_argument("--compare", metavar="PATH")
    p.add_argument("--threshold", type=float, default=10.0, help="regression threshold, percent")
    p.add_argument(
        "--save-comparison",
        metavar="PATH",
        help="write each metric's delta of this comparison as JSON (an A/A run's is --noise)",
    )
    p.add_argument(
        "--noise",
        metavar="PATH",
        help="per-metric A/A deltas (--save-comparison of a build against itself): "
        "a metric fails only past the threshold plus its A/A delta",
    )
    p.add_argument(
        "--ignore-timing",
        action="store_true",
        help="verify metric/plan/row-digest parity without failing on timing jitter (for CI A/A self-tests)",
    )
    p.add_argument(
        "--calibrate-noise",
        action="store_true",
        help="A/A calibration mode: write --save-comparison deltas and exit 0 as long as "
        "metric/plan/row-digest parity holds (do not fail on timing jitter)",
    )
    args = p.parse_args(argv)
    suites = [s for s in args.suites.split(",") if s]
    unknown = sorted(set(suites) - set(SUITES))
    if unknown:
        p.error(f"unknown suites: {', '.join(unknown)}")
    if args.rounds < 1:
        p.error("--rounds must be at least 1")
    if args.compare and args.baseline_bin_dir:
        p.error("--compare and --baseline-bin-dir exclude each other")
    if args.calibrate_noise and not args.save_comparison:
        p.error("--calibrate-noise requires --save-comparison")
    if args.calibrate_noise and not (args.compare or args.baseline_bin_dir):
        p.error("--calibrate-noise requires --baseline-bin-dir or --compare")
    if args.queries and not args.callgrind:
        p.error("--queries needs --callgrind")
    if args.callgrind and args.suites != ",".join(SUITES) and suites != ["sql"]:
        p.error("--callgrind measures the sql suite only")
    only = [q for q in args.queries.split(",") if q] if args.queries else None
    env: dict[str, str] = {}
    for item in args.env:
        key, sep, value = item.partition("=")
        if not sep or not key:
            p.error(f"--env expects KEY=VALUE, got {item!r}")
        env[key] = value
    base = json.loads(Path(args.compare).read_text(encoding="utf-8")) if args.compare else None
    work = Path(args.work)
    try:
        bins = Path(args.bin_dir) if args.bin_dir else build()
        sides = [(bins, work / "candidate", env)]
        if args.baseline_bin_dir:
            sides.insert(0, (Path(args.baseline_bin_dir), work / "baseline", {}))
        if args.callgrind:
            measured = measure_callgrind(sides, args.scale, only)
        else:
            if hasattr(os, "getloadavg"):
                load1 = os.getloadavg()[0]
                cpus = os.cpu_count() or 1
                if load1 >= 0.75 * cpus:
                    print(
                        f"bench-smoke: WARNING: host 1m load average is {load1:.2f} on {cpus} CPU(s); "
                        "wall-clock A/B timings (especially <150 us queries) may show spurious jitter — "
                        "run in isolation or use --callgrind for SQL",
                        file=sys.stderr,
                    )
            measured = measure(sides, suites, args.scale, args.rounds)
    except RuntimeError as e:
        print(f"bench-smoke: {e}", file=sys.stderr)
        return 2
    result = measured[-1]
    if args.baseline_bin_dir:
        base = measured[0]
    if args.save_baseline:
        Path(args.save_baseline).write_text(json.dumps(result, indent=1) + "\n", encoding="utf-8")
        print(f"baseline written: {args.save_baseline}")
    if base is None:
        for k, v in result["metrics"].items():
            print(f"{k:<40} {v:>12.4f}")
        return 0
    if base.get("unit", "ms") != result.get("unit", "ms"):
        print(
            f"bench-smoke: baseline unit {base.get('unit', 'ms')} != {result.get('unit', 'ms')}",
            file=sys.stderr,
        )
        return 2
    if base.get("scale") != result["scale"]:
        print(
            f"bench-smoke: baseline scale {base.get('scale')} != {result['scale']}",
            file=sys.stderr,
        )
        return 2
    if args.save_comparison:
        Path(args.save_comparison).write_text(
            json.dumps(deltas(base, result), indent=1) + "\n", encoding="utf-8"
        )
    noise = json.loads(Path(args.noise).read_text(encoding="utf-8")) if args.noise else None
    ignore_timing = args.ignore_timing or args.calibrate_noise
    lines, failed = compare(base, result, args.threshold, noise, ignore_timing=ignore_timing)
    if ignore_timing and (
        not result.get("metrics") or ("sql" in suites and not result.get("plans"))
    ):
        failed = True
        lines.append("bench-smoke: self-test produced no metrics or plans")
    print("\n".join(lines))
    if failed:
        status = "FAILED (see above)" if ignore_timing else "REGRESSIONS (see above)"
    elif args.calibrate_noise:
        status = f"noise calibration saved: {args.save_comparison}"
    elif args.ignore_timing:
        status = "self-test ok (metrics, plans, and row digests match)"
    else:
        status = f"no regression over {args.threshold}%"
    print(f"bench-smoke: {status}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
