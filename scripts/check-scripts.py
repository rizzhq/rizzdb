#!/usr/bin/env python3
"""Phase 28 (spec, "Lints"): lints the repository's scripts. `bash -n` and `shellcheck` on
every `scripts/**/*.sh` (skipped when none is left), and no tracked shell file but the listed
entry shims; `ruff check` and a byte-compile
(into a temporary directory, nothing written beside the sources) on the bench gateway,
`scripts/*.py`, `scripts/bench/*.py` and `scripts/tests/*.py`; then the unit tests under
`scripts/tests/` (`compare-results.py`, the bench gateway's outbound side with `flask` and
`google-auth` faked, `fetch-run.py`, `manifest.py`, `verify-raw.py`, `crash-campaign.py`,
`bench/gce_startup.py` with stubbed tools and its suites pinned by a fixture), the fixture
self-tests of `check-move.py` (Phase 29b spec, "Move discipline": scratch git repositories,
the pinned `rustfmt`), of `check_mir.py` (scratch cargo crates built on the pinned toolchain,
about 20 s). A missing tool is an error, never a silent skip. Run it
when `scripts/` changes (CI: `.github/workflows/scripts.yml`).

CHECK_SCRIPTS_SKIP_SHELLCHECK=1 runs everything but `shellcheck` and ends with the line
`shellcheck: SKIPPED`; it is the only way to pass without the tool, and a claim resting on
such a run says "shellcheck not run".
"""

from __future__ import annotations

import os
import py_compile
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
INSTALL = "pip install ruff shellcheck-py"
# The only shell files the repository may track: entry points something outside the repository
# executes by path. Each only starts a program and stays short.
SHELL_SHIMS = {
    "scripts/bench/gce-startup.sh",  # the deployed bench gateway runs this path
    # A Claude Code permission hook (.claude/settings.json). Not a shim: it is left as written
    # because an agent does not rewrite its own permission checks; porting it is the user's call.
    ".claude/hooks/gcp-bench-allow.sh",
}
SHIM_MAX_LINES = 40


def need(tool: str, install: str = INSTALL) -> None:
    if shutil.which(tool) is None:
        print(f"check-scripts: '{tool}' is not installed (install: {install})", file=sys.stderr)
        sys.exit(1)


def rel(p: Path) -> str:
    return str(p.relative_to(ROOT))


def main() -> int:
    skip_shellcheck = os.environ.get("CHECK_SCRIPTS_SKIP_SHELLCHECK", "0") == "1"
    failed = False
    py = sys.executable
    need("bash")
    need("ruff")

    # docs/development-process.md, "Tooling": no shell beyond the listed entry shims.
    tracked = subprocess.run(
        ["git", "-C", str(ROOT), "ls-files", "--", "*.sh"], check=False, capture_output=True, text=True
    )
    if tracked.returncode != 0:
        print("check-scripts: git ls-files failed", file=sys.stderr)
        failed = True
    for name in tracked.stdout.split():
        if name not in SHELL_SHIMS:
            print(
                f"check-scripts: {name}: a new shell script; write it in Python, or in tools/xtask "
                "if it reads Rust sources (docs/development-process.md, Tooling)",
                file=sys.stderr,
            )
            failed = True
        elif len((ROOT / name).read_text(encoding="utf-8").splitlines()) > SHIM_MAX_LINES:
            print(f"check-scripts: {name}: a shim has at most {SHIM_MAX_LINES} lines", file=sys.stderr)
            failed = True
    shell_files = sorted(p for p in (ROOT / "scripts").rglob("*.sh") if p.is_file())
    if shell_files:
        if not skip_shellcheck:
            need("shellcheck")
        for f in shell_files:
            if subprocess.run(["bash", "-n", str(f)], check=False).returncode != 0:
                print(f"check-scripts: bash -n failed: {rel(f)}", file=sys.stderr)
                failed = True
        print(f"check-scripts: bash -n on {len(shell_files)} scripts")
    else:
        print("check-scripts: no shell scripts under scripts/; bash -n and shellcheck skipped")

    gateway = ROOT / "scripts" / "bench" / "gateway"
    python_files = sorted(p for p in gateway.rglob("*.py") if p.is_file())
    if not python_files:
        print(f"check-scripts: no Python files found under {rel(gateway)}", file=sys.stderr)
        return 1
    own_python = sorted({
        p
        for d in (ROOT / "scripts", ROOT / "scripts" / "bench", ROOT / "scripts" / "tests")
        for p in d.glob("*.py")
        if p.is_file()
    })
    if not own_python:
        print("check-scripts: no Python files found under scripts/", file=sys.stderr)
        return 1
    python_files += own_python
    if subprocess.run(["ruff", "check", "--no-cache", str(gateway),
                       *map(str, own_python)], check=False).returncode != 0:
        print("check-scripts: ruff check failed", file=sys.stderr)
        failed = True
    with tempfile.TemporaryDirectory() as cache:
        for i, f in enumerate(python_files):
            try:
                py_compile.compile(str(f), cfile=os.path.join(cache, f"{i}.pyc"), doraise=True)
            except py_compile.PyCompileError as e:
                print(e.msg, file=sys.stderr)
                print(f"check-scripts: py_compile failed: {rel(f)}", file=sys.stderr)
                failed = True
        print(f"check-scripts: ruff and py_compile on {len(python_files)} Python files")

        env = {**os.environ, "PYTHONPYCACHEPREFIX": cache}

        def run_py(script: Path, *args: str) -> bool:
            return subprocess.run([py, str(script), *args], env=env, check=False).returncode == 0

        tests = ROOT / "scripts" / "tests"
        for t in sorted(tests.glob("*_test.py")):
            if t.name == "check_move_test.py":
                continue  # below, after the tools it needs are checked
            if not run_py(t):
                print(f"check-scripts: {t.name} failed", file=sys.stderr)
                failed = True
            print(f"check-scripts: {t.name} run")

        need("git", "the system package manager")
        need("rustfmt", "rustup component add rustfmt")
        if not run_py(tests / "check_move_test.py"):
            print("check-scripts: check-move.py self-test failed", file=sys.stderr)
            failed = True
        print("check-scripts: check-move.py self-test run")
        need("cargo", "rustup (the toolchain pinned in rust-toolchain.toml)")
        if not run_py(ROOT / "scripts" / "check_mir.py", "--self-test"):
            print("check-scripts: check_mir.py self-test failed", file=sys.stderr)
            failed = True

    if skip_shellcheck:
        if failed:
            print("check-scripts: failed", file=sys.stderr)
            print("shellcheck: SKIPPED")
            return 1
        print("check-scripts: ok")
        print("shellcheck: SKIPPED")
        return 0
    if shell_files and subprocess.run(["shellcheck", *map(str, shell_files)], check=False).returncode != 0:
        print("check-scripts: shellcheck failed", file=sys.stderr)
        failed = True
    if failed:
        print("check-scripts: failed", file=sys.stderr)
        return 1
    print(f"check-scripts: ok (shellcheck on {len(shell_files)} scripts)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
