#!/usr/bin/env python3
"""Check whether a `workflow_run`-triggered job is superseded by a newer `ci.yml` push run.

Writes `sha=<HEAD>` (and optional `release_tag=<tag>` / `skip=true`) to `$GITHUB_OUTPUT`.
Shared by `.github/workflows/devbox-cache.yml` and `.github/workflows/publish-images.yml`.
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
from collections.abc import Sequence
from pathlib import Path
from typing import Any


def find_superseding_run(
    runs: Sequence[dict[str, Any]], cur_run_number: int
) -> dict[str, Any] | None:
    """Return the highest-numbered newer active or successful CI push run, if any."""
    newer = [
        r
        for r in runs
        if r.get("run_number", 0) > cur_run_number
        and (r.get("status") != "completed" or r.get("conclusion") == "success")
    ]
    return max(newer, key=lambda r: r["run_number"]) if newer else None


def fetch_ci_push_runs(repo: str) -> list[dict[str, Any]]:
    raw = subprocess.check_output(
        [
            "gh",
            "api",
            f"repos/{repo}/actions/workflows/ci.yml/runs?branch=main&event=push&per_page=20",
        ],
        text=True,
    )
    return list(json.loads(raw).get("workflow_runs", []))


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--event-name", required=True)
    parser.add_argument("--ci-run-number", type=int, default=0)
    parser.add_argument("--label", default="job", help="Human label for skip notice")
    parser.add_argument("--release-tag", default=None, help="Optional release_tag output")
    args = parser.parse_args(argv)

    sha = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
    out_lines = [f"sha={sha}"]
    if args.release_tag is not None:
        out_lines.append(f"release_tag={args.release_tag}")

    if args.event_name == "workflow_run":
        repo = os.environ["GITHUB_REPOSITORY"]
        top = find_superseding_run(fetch_ci_push_runs(repo), args.ci_run_number)
        if top is not None:
            print(
                f"::notice::CI run #{args.ci_run_number} ({sha[:7]}) is superseded by "
                f"CI run #{top['run_number']} ({top['head_sha'][:7]}, "
                f"status={top['status']}, conclusion={top.get('conclusion')}); skipping {args.label}"
            )
            out_lines.append("skip=true")

    out_path = os.environ.get("GITHUB_OUTPUT")
    if out_path:
        with Path(out_path).open("a", encoding="utf-8") as fh:
            fh.writelines(line + "\n" for line in out_lines)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
