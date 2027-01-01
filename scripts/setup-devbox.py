#!/usr/bin/env python3
"""Provision a Debian/Ubuntu devbox with PostgreSQL 19, psql, and Python ORM test clients.

Idempotently installs the exact PostgreSQL 19 server/client binaries and Python packages required
by `scripts/compat-smoke.py`, `scripts/verify-pg-compat.py`, and `scripts/verify-orm-compat.py` so
`scripts/check-closeout.py --pre-push` runs step 18 (`compat-smoke`) locally with zero skips.

Usage:
  scripts/setup-devbox.py                 # install PostgreSQL 19 + psql + Python compat clients
  scripts/setup-devbox.py --with-cache    # also install zstd and hydrate CI-warmed Cargo cache
  scripts/setup-devbox.py --check         # exit 0 if all prerequisites are present, 1 otherwise
  scripts/setup-devbox.py --dry-run       # print commands without executing
  scripts/setup-devbox.py --with-lints    # also install ruff and shellcheck-py
  scripts/setup-devbox.py --with-kani     # also install and set up kani-verifier (CBMC)
"""

from __future__ import annotations

import argparse
import importlib.util
import os
import shutil
import subprocess
import sys
from collections.abc import Callable
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
PG_MAJOR = 19
PG_BIN_DIR = Path(f"/usr/lib/postgresql/{PG_MAJOR}/bin")
PGDG_SCRIPT = Path("/usr/share/postgresql-common/pgdg/apt.postgresql.org.sh")
DEVBOX_CACHE_SCRIPT = ROOT / "scripts" / "devbox-cache.py"
KANI_VERSION = "0.69.0"

COMPAT_PYTHON_PACKAGES: tuple[str, ...] = (
    "psycopg[binary]>=3.2",
    "psycopg_pool>=3.2",
    "sqlalchemy>=2.0",
    "alembic>=1.14",
    "pytest>=8.0",
)
COMPAT_PYTHON_MODULES: tuple[str, ...] = (
    "psycopg",
    "psycopg_pool",
    "sqlalchemy",
    "alembic",
    "pytest",
)
LINT_PYTHON_PACKAGES: tuple[str, ...] = ("ruff==0.16.9", "shellcheck-py")


def missing_items(
    *,
    pg_bin_dir: Path = PG_BIN_DIR,
    find_spec: Callable[[str], object] = importlib.util.find_spec,
    which: Callable[[str], str | None] = shutil.which,
) -> list[str]:
    """Return missing PostgreSQL 19 binaries or Python compat modules."""
    missing: list[str] = []
    for binary in ("initdb", "postgres", "psql"):
        if not (pg_bin_dir / binary).is_file():
            missing.append(f"postgresql-{PG_MAJOR} binary ({pg_bin_dir / binary})")
    if which("psql") is None and not (pg_bin_dir / "psql").is_file():
        missing.append("psql on PATH")
    for mod in COMPAT_PYTHON_MODULES:
        if find_spec(mod) is None:
            missing.append(f"python module {mod}")
    return missing


DEFAULT_GIT_DEPTH = 200
WEB_DIR = ROOT / "demo" / "web"


def build_install_plan(
    *,
    pg_bin_dir: Path = PG_BIN_DIR,
    with_lints: bool = False,
    with_cache: bool = False,
    with_kani: bool = False,
    with_web: bool = False,
    git_depth: int | None = DEFAULT_GIT_DEPTH,
    unshallow: bool = False,
    repo_root: Path = ROOT,
    use_sudo: bool | None = None,
    find_spec: Callable[[str], object] = importlib.util.find_spec,
    which: Callable[[str], str | None] = shutil.which,
    pgdg_script: Path = PGDG_SCRIPT,
    kani_home: Path | None = None,
    python_exe: str = sys.executable,
) -> list[tuple[str, list[str]]]:
    """Return `(label, argv)` commands needed to provision missing dependencies."""
    sudo = (
        use_sudo
        if use_sudo is not None
        else (hasattr(os, "geteuid") and os.geteuid() != 0 and which("sudo") is not None)
    )
    prefix = ["sudo"] if sudo else []
    plan: list[tuple[str, list[str]]] = []

    if (repo_root / ".git" / "shallow").is_file():
        if unshallow:
            plan.append(
                ("unshallow git history", ["git", "-C", str(repo_root), "fetch", "--unshallow"])
            )
        elif git_depth is not None and git_depth > 0:
            plan.append(
                (
                    f"deepen git history (--depth={git_depth})",
                    ["git", "-C", str(repo_root), "fetch", f"--depth={git_depth}"],
                )
            )

    need_pg = any(not (pg_bin_dir / b).is_file() for b in ("initdb", "postgres", "psql"))
    need_zstd = with_cache and which("zstd") is None
    if need_pg or need_zstd:
        plan.append(("apt-get update", [*prefix, "apt-get", "update", "-qq"]))
    if need_zstd:
        plan.append(("install zstd", [*prefix, "apt-get", "install", "-y", "-qq", "zstd"]))
    if need_pg:
        if not pgdg_script.is_file():
            plan.append(
                (
                    "install postgresql-common and ca-certificates",
                    [
                        *prefix,
                        "apt-get",
                        "install",
                        "-y",
                        "-qq",
                        "postgresql-common",
                        "ca-certificates",
                    ],
                )
            )
        plan.append(
            (
                "configure PGDG apt repository",
                [*prefix, str(pgdg_script), "-y"],
            )
        )
        plan.append(
            (
                f"install postgresql-{PG_MAJOR} and postgresql-client-{PG_MAJOR}",
                [
                    *prefix,
                    "apt-get",
                    "install",
                    "-y",
                    "-qq",
                    f"postgresql-{PG_MAJOR}",
                    f"postgresql-client-{PG_MAJOR}",
                ],
            )
        )

    need_py = any(find_spec(mod) is None for mod in COMPAT_PYTHON_MODULES)
    pip_pkgs: list[str] = list(COMPAT_PYTHON_PACKAGES) if need_py else []
    if with_lints:
        pip_pkgs.extend(LINT_PYTHON_PACKAGES)
    if pip_pkgs:
        plan.append(
            (
                "install Python packages",
                [python_exe, "-m", "pip", "install", "--quiet", *pip_pkgs],
            )
        )

    if with_cache:
        plan.append(
            (
                "restore CI Cargo build cache",
                [python_exe, str(DEVBOX_CACHE_SCRIPT), "restore", "--best-effort"],
            )
        )

    if with_kani:
        if which("cargo-kani") is None:
            plan.append(
                (
                    f"install kani-verifier {KANI_VERSION}",
                    ["cargo", "install", "--locked", "kani-verifier", "--version", KANI_VERSION],
                )
            )
        kani_root = (Path.home() / ".kani") if kani_home is None else kani_home
        if not (kani_root / f"kani-{KANI_VERSION}" / "toolchain" / "bin" / "rustc").is_file():
            plan.append(("setup kani-verifier", ["cargo", "kani", "setup"]))

    if with_web:
        web_dir = repo_root / "demo" / "web"
        if (web_dir / "package-lock.json").is_file():
            plan.append(
                ("install demo/web npm dependencies", ["npm", "--prefix", str(web_dir), "ci"])
            )

    return plan


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument(
        "--check",
        action="store_true",
        help="Check prerequisites without installing (exit 0 when ready, 1 when missing).",
    )
    p.add_argument(
        "--dry-run",
        action="store_true",
        help="Print installation commands without executing them.",
    )
    p.add_argument(
        "--with-lints",
        action="store_true",
        help="Also install script lint tools (ruff==0.16.9, shellcheck-py).",
    )
    p.add_argument(
        "--with-cache",
        action="store_true",
        help="Also install zstd and hydrate the latest CI-warmed Cargo build cache.",
    )
    p.add_argument(
        "--with-kani",
        action="store_true",
        help=f"Also install and set up kani-verifier {KANI_VERSION} for local CBMC proofs.",
    )
    p.add_argument(
        "--with-web",
        action="store_true",
        help="Also run `npm ci` in `demo/web` to provision frontend check/build dependencies.",
    )
    p.add_argument(
        "--git-depth",
        type=int,
        default=DEFAULT_GIT_DEPTH,
        help=(
            f"When the repo is a shallow clone, fetch `--depth=N` commits (default: {DEFAULT_GIT_DEPTH}; "
            "0 disables deepening)."
        ),
    )
    p.add_argument(
        "--unshallow",
        action="store_true",
        help="When the repo is a shallow clone, fetch full history via `git fetch --unshallow`.",
    )
    return p.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    missing = missing_items()
    if args.check:
        if missing:
            print(f"setup-devbox: missing {'; '.join(missing)}", file=sys.stderr)
            return 1
        print(f"setup-devbox: ok (PostgreSQL {PG_MAJOR}, psql, and Python compat clients ready)")
        return 0

    plan = build_install_plan(
        with_lints=args.with_lints,
        with_cache=args.with_cache,
        with_kani=args.with_kani,
        with_web=args.with_web,
        git_depth=args.git_depth,
        unshallow=args.unshallow,
    )
    if not plan:
        print(
            f"setup-devbox: already provisioned (PostgreSQL {PG_MAJOR} and Python compat clients)"
        )
        return 0

    for i, (label, cmd) in enumerate(plan, 1):
        print(f"[{i}/{len(plan)}] {label}: {' '.join(cmd)}", flush=True)
        if args.dry_run:
            continue
        res = subprocess.run(cmd, check=False)
        if res.returncode != 0:
            print(
                f"setup-devbox: step failed ({label}, exit {res.returncode})",
                file=sys.stderr,
                flush=True,
            )
            return res.returncode

    if not args.dry_run:
        still_missing = missing_items()
        if still_missing:
            print(
                f"setup-devbox: still missing after install: {'; '.join(still_missing)}",
                file=sys.stderr,
            )
            return 1
        print(f"setup-devbox: ok (PostgreSQL {PG_MAJOR}, psql, and Python compat clients ready)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
