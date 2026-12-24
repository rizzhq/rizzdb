#!/usr/bin/env python3
"""Lints the repository's scripts: `bash -n` and `shellcheck` on every `scripts/**/*.sh`
(skipped when none is left), and no tracked shell file beyond the listed entry shims;
`ruff check`, `ruff format --check`, and a byte-compile (into a temporary directory, nothing
written beside the sources) on every `scripts/**/*.py`, the bench gateway's included; then every
`*_test.py` unit test under `scripts/tests/`. A missing tool is an error, never a silent skip.
Run it when `scripts/` changes (CI: `.github/workflows/scripts.yml`).

CHECK_SCRIPTS_SKIP_SHELLCHECK=1 runs everything but `shellcheck` and ends with the line
`shellcheck: SKIPPED`; it is the only way to pass without the tool, and a claim resting on
such a run says "shellcheck not run".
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
            start_line = i + 2  # 1-indexed first line of the Python body
            i += 1
            body: list[str] = []
            while i < len(lines) and lines[i].strip() != marker:
                body.append(lines[i])
                i += 1
            if i < len(lines):
                blocks.append((wf, start_line, textwrap.dedent("\n".join(body)) + "\n"))
            i += 1
    return blocks


def check_workflow_python(workflows_dir: Path, cache_dir: str) -> tuple[int, bool]:
    """Lint (`ruff check`) and byte-compile (`py_compile`) all inline Python heredocs under
    `workflows_dir`. Returns `(block_count, ok)`."""
    blocks = extract_workflow_python_heredocs(workflows_dir)
    if not blocks:
        return 0, True
    ok = True
    staged: list[Path] = []
    stage_dir = Path(cache_dir) / "workflow_python"
    stage_dir.mkdir(parents=True, exist_ok=True)
    for idx, (wf, start_line, src) in enumerate(blocks):
        out = stage_dir / f"{wf.stem}_line{start_line}_{idx}.py"
        out.write_text(src, encoding="utf-8")
        staged.append(out)
        try:
            py_compile.compile(
                str(out), cfile=os.path.join(cache_dir, f"wf_{idx}.pyc"), doraise=True
            )
        except py_compile.PyCompileError as e:
            print(e.msg, file=sys.stderr)
            print(
                f"check-scripts: workflow inline Python py_compile failed: {wf.name}:{start_line}",
                file=sys.stderr,
            )
            ok = False
    if (
        subprocess.run(
            ["ruff", "check", "--no-cache", "--config", str(ROOT / "ruff.toml"), *map(str, staged)],
            check=False,
        ).returncode
        != 0
    ):
        print("check-scripts: ruff check failed on workflow inline Python blocks", file=sys.stderr)
        ok = False
    return len(blocks), ok


def check_workflow_yaml(workflows_dir: Path) -> tuple[int, bool]:
    """Validate YAML syntax for every `.yml`/`.yaml` file under `workflows_dir`.

    Uses `PyYAML` when available, otherwise falls back to `ruby -ryaml`. A missing parser is an
    error so broken workflow YAML never slips past silently. Returns `(file_count, ok)`.
    """
    if not workflows_dir.is_dir():
        return 0, True
    files = sorted(
        p for p in workflows_dir.iterdir() if p.is_file() and p.suffix in {".yml", ".yaml"}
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
    skip_shellcheck = os.environ.get("CHECK_SCRIPTS_SKIP_SHELLCHECK", "0") == "1"
    failed = False
    py = sys.executable
    need("bash")
    need("ruff")

    # docs/project/development-process.md, "Tooling": no shell beyond the listed entry shims.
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
        if name not in SHELL_SHIMS:
            print(
                f"check-scripts: {name}: a new shell script; write it in Python, or in tools/xtask "
                "if it reads Rust sources (docs/project/development-process.md, Tooling)",
                file=sys.stderr,
            )
            failed = True
        elif len((ROOT / name).read_text(encoding="utf-8").splitlines()) > SHIM_MAX_LINES:
            print(
                f"check-scripts: {name}: a shim has at most {SHIM_MAX_LINES} lines", file=sys.stderr
            )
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
    # Every Python file under scripts/, at any depth, so a new directory is linted too.
    own_python = sorted(
        p for p in (ROOT / "scripts").rglob("*.py") if p.is_file() and gateway not in p.parents
    )
    if not own_python:
        print("check-scripts: no Python files found under scripts/", file=sys.stderr)
        return 1
    python_files += own_python
    if (
        subprocess.run(
            ["ruff", "check", "--no-cache", str(gateway), *map(str, own_python)], check=False
        ).returncode
        != 0
    ):
        print("check-scripts: ruff check failed", file=sys.stderr)
        failed = True
    if (
        subprocess.run(
            ["ruff", "format", "--check", "--no-cache", str(gateway), *map(str, own_python)],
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
        yaml_count, yaml_ok = check_workflow_yaml(ROOT / ".github" / "workflows")
        if not yaml_ok:
            failed = True
        print(f"check-scripts: YAML syntax ok on {yaml_count} workflow file(s)")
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
                [py, str(script)], env=env, capture_output=True, text=True, check=False
            )
            return script, proc.returncode, time.monotonic() - t0, proc.stdout, proc.stderr

        test_files = sorted((ROOT / "scripts" / "tests").glob("*_test.py"))
        workers = max(1, min(len(test_files), os.cpu_count() or 2))
        with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
            results = list(pool.map(run_test, test_files))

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

    if skip_shellcheck:
        if failed:
            print("check-scripts: failed", file=sys.stderr)
            print("shellcheck: SKIPPED")
            return 1
        print("check-scripts: ok")
        print("shellcheck: SKIPPED")
        return 0
    if (
        shell_files
        and subprocess.run(["shellcheck", *map(str, shell_files)], check=False).returncode != 0
    ):
        print("check-scripts: shellcheck failed", file=sys.stderr)
        failed = True
    if failed:
        print("check-scripts: failed", file=sys.stderr)
        return 1
    print(f"check-scripts: ok (shellcheck on {len(shell_files)} scripts)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
