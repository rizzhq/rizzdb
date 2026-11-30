#!/usr/bin/env python3
"""Phase 28 (spec, "Raw output"): writes docs/experiments/runs.tsv, the manifest of the bench
bucket: one line per file, `run<TAB>file<TAB>bytes<TAB>sha256`, sorted, for every run the
gateway lists (`GET /runs`). Every file is downloaded (benchgw, as scripts/bench/fetch-run.py:
sequential requests, one retry) into a temporary directory and hashed there. If any fetch
fails the script fails and writes nothing; it also refuses (writes nothing) while `GET /runs`
lists an active bench VM, before and after the fetches. Every line is checked (four non-empty
fields) before the manifest replaces OUT. Re-run after every launch, in the commit that adds
the results document.

Usage: scripts/bench/manifest.py [OUT]   (default docs/experiments/runs.tsv)
  RIZZDB_BENCH_GW overrides the gateway URL (read by benchgw).
"""

from __future__ import annotations

import hashlib
import json
import re
import shutil
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import benchgw

ROOT = benchgw.ROOT


class ManifestError(Exception):
    """str(e) is printed on stderr; the exit status is 1."""


def run_list(path: Path) -> list[str]:
    """The gateway's run list into `path`, its runs returned; raises (nothing written) if the
    request fails, the JSON is not the gateway's, or a bench VM is active (any instance not
    TERMINATED, the gateway's own rule for "active"): a run may still be writing."""
    try:
        benchgw.fetch_runs(path)
    except benchgw.FetchError as e:
        raise ManifestError(str(e)) from None
    try:
        body = json.loads(path.read_text(encoding="utf-8"))
        active = [a for a in body["active"] if a["status"] != "TERMINATED"]
        for a in active:
            print(f"manifest: VM {a['name']} ({a['status']}, run {a['run']}) is active",
                  file=sys.stderr)
        runs = [run for run in body["runs"]]
    except (ValueError, KeyError, TypeError, OSError):
        raise ManifestError("manifest: the run list is not the gateway's JSON") from None
    if active:
        raise ManifestError("manifest: refused while a bench VM is active; nothing written")
    return runs


def hash_tree(root: Path) -> list[str]:
    """The sorted manifest lines of every file under `root`."""
    lines = []
    for p in root.rglob("*"):
        if p.is_symlink() or not p.is_file():
            continue
        rel = p.relative_to(root).as_posix()
        run, _, name = rel.partition("/")
        sha = hashlib.sha256()
        with open(p, "rb") as f:
            for chunk in iter(lambda: f.read(1 << 20), b""):
                sha.update(chunk)
        lines.append(f"{run}\t{name}\t{p.stat().st_size}\t{sha.hexdigest()}")
    return sorted(lines)


def bad_lines(lines: list[str]) -> list[str]:
    """`N: line` for every line that is not four non-empty fields, the bytes a number and the
    hash 64 lowercase hex digits."""
    bad = []
    for n, line in enumerate(lines, 1):
        f = line.split("\t")
        if (len(f) != 4 or not f[0] or not f[1] or not re.fullmatch(r"[0-9]+", f[2])
                or not re.fullmatch(r"[0-9a-f]{64}", f[3])):
            bad.append(f"{n}: {line}")
    return bad


def build(out: Path, work: Path) -> int:
    runs = run_list(work / "runs.json")
    if not runs:
        raise ManifestError("manifest: the gateway lists no runs")
    for run in runs:
        try:
            benchgw.fetch_run(run, work / "runs" / run)
        except (benchgw.FetchError, OSError) as e:
            print(e, file=sys.stderr)
            raise ManifestError(f"manifest: fetching run {run} failed; nothing written") from None
    try:
        lines = hash_tree(work / "runs")
    except OSError:
        raise ManifestError(
            "manifest: listing or hashing the downloaded files failed; nothing written"
        ) from None
    bad = bad_lines(lines)
    if bad or not lines:
        raise ManifestError(
            "manifest: malformed manifest lines (or none); nothing written:\n" + "\n".join(bad)
        )
    # A VM started while the files were fetched may be writing a run: check again, and that
    # the run list is unchanged.
    if run_list(work / "runs-after.json") != runs:
        raise ManifestError(
            "manifest: the gateway's run list changed while fetching; nothing written"
        )
    tmp = work / "runs.tsv"
    tmp.write_text("".join(line + "\n" for line in lines), encoding="utf-8")
    shutil.move(str(tmp), str(out))
    try:
        shown = Path(out).resolve().relative_to(ROOT)
    except ValueError:
        shown = out
    print(f"manifest: {len(runs)} runs, {len(lines)} files into {shown}")
    return 0


def main(argv: list[str]) -> int:
    out = Path(argv[0]) if argv and argv[0] else ROOT / "docs/experiments/runs.tsv"
    with tempfile.TemporaryDirectory() as work:
        try:
            return build(out, Path(work))
        except ManifestError as e:
            print(e, file=sys.stderr)
            return 1
        except OSError as e:
            print(f"manifest: {e}", file=sys.stderr)
            return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
