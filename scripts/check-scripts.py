#!/usr/bin/env python3
"""Lints the repository's scripts and GitHub Actions workflows:
- rejects any tracked `*.sh` shell scripts (policy: write scripts in Python, or Rust in `tools/xtask`),
- runs `ruff check`, `ruff format --check`, and byte-compilation on every `scripts/**/*.py`,
- validates YAML syntax on `.github/workflows/` and `.github/actions/`, plus inline Python heredocs,
- runs every `*_test.py` unit test under `scripts/tests/`.

Run it when `scripts/` or `.github/` changes (CI: `.github/workflows/scripts.yml`).
"""

from __future__ import annotations

import concurrent.futures
import os
import py_compile
import re
import shutil
import subprocess
import sys
import tempfile
import textwrap
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
INSTALL = "pip install ruff==0.16.9"
SLOW_SCRIPT_TEST_SECONDS = 1.0
HEREDOC_START_RE = re.compile(r"\bpython3\b[^\n]*<<-?\s*(['\"]?)([A-Za-z_][A-Za-z0-9_]*)\1\s*$")


def extract_workflow_python_heredocs(workflows_dir: Path) -> list[tuple[Path, int, str]]:
    """Return `(workflow_path, start_line, dedented_source)` for every inline `python3 <<MARKER`
    heredoc under `workflows_dir` (`*.yml` / `*.yaml`)."""
    blocks: list[tuple[Path, int, str]] = []
    if not workflows_dir.is_dir():
        return blocks
    files = sorted(
        p for p in workflows_dir.iterdir() if p.is_file() and p.suffix in {".yml", ".yaml"}
    )
    for wf in files:
        lines = wf.read_text(encoding="utf-8").splitlines()
        i = 0
        while i < len(lines):
            m = HEREDOC_START_RE.search(lines[i])
            if not m:
                i += 1
                continue
            marker = m.group(2)
            start_line = i + 2
            body: list[str] = []
            i += 1
            while i < len(lines) and lines[i].strip() != marker:
                body.append(lines[i])
                i += 1
            blocks.append((wf, start_line, textwrap.dedent("\n".join(body)) + "\n"))
            i += 1
    return blocks


def check_workflow_python(workflows_dir: Path, cache_dir: str) -> tuple[int, bool]:
    """Syntax-check and `ruff check` every inline Python heredoc embedded in workflows under
    `workflows_dir`. Returns `(block_count, ok)`."""
    blocks = extract_workflow_python_heredocs(workflows_dir)
    if not blocks:
        return 0, True
    ok = True
    extracted: list[Path] = []
    for idx, (wf, start_line, src) in enumerate(blocks):
        tmp_py = Path(cache_dir) / f"wf_{idx}_{wf.stem}_L{start_line}.py"
        tmp_py.write_text(src, encoding="utf-8")
        extracted.append(tmp_py)
        try:
            py_compile.compile(
                str(tmp_py),
                cfile=os.path.join(cache_dir, f"wf_{idx}.pyc"),
                dfile=f"{wf.name}:{start_line}",
                doraise=True,
            )
        except py_compile.PyCompileError as e:
            print(e.msg, file=sys.stderr)
            print(
                f"check-scripts: workflow inline Python syntax error: {wf.name}:{start_line}",
                file=sys.stderr,
            )
            ok = False
    if (
        subprocess.run(
            ["ruff", "check", "--no-cache", *map(str, extracted)], check=False
        ).returncode
        != 0
    ):
        print("check-scripts: ruff check failed on workflow inline Python blocks", file=sys.stderr)
        ok = False
    return len(blocks), ok


def check_workflow_yaml(workflows_dir: Path) -> tuple[int, bool]:
    """Validate YAML syntax for every `.yml`/`.yaml` file under `workflows_dir` (recursive).

    Uses `PyYAML` when available, otherwise falls back to `ruby -ryaml`. A missing parser is an
    error so broken workflow YAML never slips past silently. Returns `(file_count, ok)`.
    """
    if not workflows_dir.is_dir():
        return 0, True
    files = sorted(
        p for p in workflows_dir.rglob("*") if p.is_file() and p.suffix in {".yml", ".yaml"}
    )
    if not files:
        return 0, True
    try:
        import yaml  # type: ignore[import-not-found]
    except ImportError:
        yaml = None
    if yaml is not None:
        ok = True
        for wf in files:
            try:
                yaml.safe_load(wf.read_text(encoding="utf-8"))
            except Exception as exc:  # noqa: BLE001
                print(
                    f"check-scripts: workflow YAML syntax error in {wf.name}: {exc}",
                    file=sys.stderr,
                )
                ok = False
        return len(files), ok
    ruby = shutil.which("ruby")
    if ruby is None:
        print(
            "check-scripts: neither PyYAML nor ruby is installed to validate workflow YAML",
            file=sys.stderr,
        )
        return len(files), False
    script = (
        "require 'yaml'; ok = true; "
        "ARGV.each { |f| begin; YAML.load_file(f); "
        'rescue StandardError => e; warn "#{f}: #{e.message}"; ok = false; end }; '
        "exit(ok ? 0 : 1)"
    )
    proc = subprocess.run(
        [ruby, "-e", script, *map(str, files)],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        if proc.stderr:
            sys.stderr.write(proc.stderr)
        print("check-scripts: workflow YAML syntax check failed", file=sys.stderr)
        return len(files), False
    return len(files), True


def need(tool: str, install: str = INSTALL) -> None:
    if shutil.which(tool) is None:
        print(f"check-scripts: '{tool}' is not installed (install: {install})", file=sys.stderr)
        sys.exit(1)


def rel(p: Path) -> str:
    return str(p.relative_to(ROOT))


def main() -> int:
    failed = False
    py = sys.executable
    need("ruff")

    # Policy: keep repository scripts in Python (or tools/xtask for Rust source checks); zero *.sh.
    tracked = subprocess.run(
        ["git", "-C", str(ROOT), "ls-files", "--", "*.sh"],
        check=False,
        capture_output=True,
        text=True,
    )
    if tracked.returncode != 0:
        print("check-scripts: git ls-files failed", file=sys.stderr)
        failed = True
    for name in tracked.stdout.split():
        print(
            f"check-scripts: {name}: shell scripts are disallowed; write it in Python, or in "
            "tools/xtask if it reads Rust sources",
            file=sys.stderr,
        )
        failed = True

    # Every Python file under scripts/, at any depth, so a new directory is linted too.
    python_files = sorted(p for p in (ROOT / "scripts").rglob("*.py") if p.is_file())
    if not python_files:
        print("check-scripts: no Python files found under scripts/", file=sys.stderr)
        return 1
    if (
        subprocess.run(
            ["ruff", "check", "--no-cache", *map(str, python_files)], check=False
        ).returncode
        != 0
    ):
        print("check-scripts: ruff check failed", file=sys.stderr)
        failed = True
    if (
        subprocess.run(
            ["ruff", "format", "--check", "--no-cache", *map(str, python_files)],
            check=False,
        ).returncode
        != 0
    ):
        print(
            "check-scripts: ruff format --check failed (run: ruff format scripts/)", file=sys.stderr
        )
        failed = True
    with tempfile.TemporaryDirectory() as cache:
        for i, f in enumerate(python_files):
            try:
                py_compile.compile(str(f), cfile=os.path.join(cache, f"{i}.pyc"), doraise=True)
            except py_compile.PyCompileError as e:
                print(e.msg, file=sys.stderr)
                print(f"check-scripts: py_compile failed: {rel(f)}", file=sys.stderr)
                failed = True
        print(
            f"check-scripts: ruff check, ruff format --check, and py_compile on {len(python_files)} Python files"
        )
        wf_yaml_count, wf_yaml_ok = check_workflow_yaml(ROOT / ".github" / "workflows")
        act_yaml_count, act_yaml_ok = check_workflow_yaml(ROOT / ".github" / "actions")
        if not (wf_yaml_ok and act_yaml_ok):
            failed = True
        print(
            f"check-scripts: YAML syntax ok on {wf_yaml_count} workflow and {act_yaml_count} action file(s)"
        )
        wf_count, wf_ok = check_workflow_python(ROOT / ".github" / "workflows", cache)
        if not wf_ok:
            failed = True
        print(
            f"check-scripts: ruff check and py_compile on {wf_count} workflow inline Python block(s)"
        )

        env = {**os.environ, "PYTHONDONTWRITEBYTECODE": "1"}
        env.pop("PYTHONPYCACHEPREFIX", None)

        def run_test(script: Path) -> tuple[Path, int, float, str, str]:
            t0 = time.monotonic()
            proc = subprocess.run(
                [py, str(script)],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            return script, proc.returncode, time.monotonic() - t0, proc.stdout, proc.stderr

        test_scripts = sorted((ROOT / "scripts/tests").glob("*_test.py"))
        workers = max(1, min(len(test_scripts), os.cpu_count() or 4))
        with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
            results = list(pool.map(run_test, test_scripts))

        slow: list[tuple[str, float]] = []
        for script, rc, elapsed, out, err in results:
            if rc != 0:
                if out:
                    sys.stdout.write(out)
                if err:
                    sys.stderr.write(err)
                print(f"check-scripts: {script.name} failed ({elapsed:.2f}s)", file=sys.stderr)
                failed = True
            else:
                print(f"check-scripts: {script.name} ok ({elapsed:.2f}s)")
                if elapsed >= SLOW_SCRIPT_TEST_SECONDS:
                    slow.append((script.name, elapsed))
        if slow:
            items = ", ".join(
                f"{name} {sec:.2f}s" for name, sec in sorted(slow, key=lambda x: x[1], reverse=True)
            )
            print(
                f"check-scripts: note: slow script test module(s) >= {SLOW_SCRIPT_TEST_SECONDS:.1f}s "
                f"({items}) — prefer in-process unit tests (docs/internals/testing.md)"
            )

    if failed:
        print("check-scripts: failed", file=sys.stderr)
        return 1
    print("check-scripts: ok")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
