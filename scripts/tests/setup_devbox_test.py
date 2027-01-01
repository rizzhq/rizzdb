#!/usr/bin/env python3
"""Unit tests for scripts/setup-devbox.py."""

from __future__ import annotations

import importlib.util
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts" / "setup-devbox.py"


def load_module():
    spec = importlib.util.spec_from_file_location("setup_devbox", SCRIPT)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules["setup_devbox"] = mod
    spec.loader.exec_module(mod)
    return mod


class SetupDevboxTests(unittest.TestCase):
    def test_missing_items_and_install_plan_when_empty(self) -> None:
        mod = load_module()
        with tempfile.TemporaryDirectory() as tmp:
            pg_bin = Path(tmp) / "pg19"
            missing = mod.missing_items(
                pg_bin_dir=pg_bin,
                find_spec=lambda _: None,
                which=lambda _: None,
            )
            self.assertTrue(any("initdb" in m for m in missing))
            self.assertTrue(any("postgres" in m for m in missing))
            self.assertTrue(any("psql" in m for m in missing))
            self.assertTrue(any("psycopg" in m for m in missing))
            self.assertTrue(any("sqlalchemy" in m for m in missing))
            self.assertTrue(any("alembic" in m for m in missing))
            self.assertTrue(any("pytest" in m for m in missing))

            plan = mod.build_install_plan(
                pg_bin_dir=pg_bin,
                with_lints=True,
                repo_root=Path(tmp),
                use_sudo=True,
                find_spec=lambda _: None,
                pgdg_script=Path(tmp) / "missing-pgdg.sh",
                python_exe="python3",
            )
            labels = [label for label, _ in plan]
            self.assertEqual(
                labels,
                [
                    "apt-get update",
                    "install postgresql-common and ca-certificates",
                    "configure PGDG apt repository",
                    "install postgresql-19 and postgresql-client-19",
                    "install Python packages",
                ],
            )
            pip_cmd = plan[-1][1]
            self.assertIn("psycopg[binary]>=3.2", pip_cmd)
            self.assertIn("sqlalchemy>=2.0", pip_cmd)
            self.assertIn("alembic>=1.14", pip_cmd)
            self.assertIn("pytest>=8.0", pip_cmd)
            self.assertIn("ruff==0.16.9", pip_cmd)

    def test_no_work_when_provisioned(self) -> None:
        mod = load_module()
        with tempfile.TemporaryDirectory() as tmp:
            pg_bin = Path(tmp)
            for name in ("initdb", "postgres", "psql"):
                (pg_bin / name).write_text("", encoding="utf-8")
            missing = mod.missing_items(
                pg_bin_dir=pg_bin,
                find_spec=lambda _: object(),
                which=lambda _: str(pg_bin / "psql"),
            )
            self.assertEqual(missing, [])
            plan = mod.build_install_plan(
                pg_bin_dir=pg_bin,
                with_lints=False,
                repo_root=Path(tmp),
                use_sudo=False,
                find_spec=lambda _: object(),
            )
            self.assertEqual(plan, [])

    def test_with_cache_installs_zstd_and_restores_cache(self) -> None:
        mod = load_module()
        with tempfile.TemporaryDirectory() as tmp:
            pg_bin = Path(tmp)
            for name in ("initdb", "postgres", "psql"):
                (pg_bin / name).write_text("", encoding="utf-8")
            plan = mod.build_install_plan(
                pg_bin_dir=pg_bin,
                with_cache=True,
                repo_root=Path(tmp),
                use_sudo=True,
                find_spec=lambda _: object(),
                which=lambda tool: None if tool == "zstd" else f"/usr/bin/{tool}",
                python_exe="python3",
            )
            labels = [label for label, _ in plan]
            self.assertEqual(
                labels,
                ["apt-get update", "install zstd", "restore CI Cargo build cache"],
            )
            self.assertEqual(
                plan[-1][1],
                ["python3", str(mod.DEVBOX_CACHE_SCRIPT), "restore", "--best-effort"],
            )

            plan_with_zstd = mod.build_install_plan(
                pg_bin_dir=pg_bin,
                with_cache=True,
                repo_root=Path(tmp),
                use_sudo=True,
                find_spec=lambda _: object(),
                which=lambda tool: f"/usr/bin/{tool}",
                python_exe="python3",
            )
            self.assertEqual(
                [label for label, _ in plan_with_zstd],
                ["restore CI Cargo build cache"],
            )

    def test_with_kani_installs_and_sets_up_kani_verifier_idempotently(self) -> None:
        mod = load_module()
        with tempfile.TemporaryDirectory() as tmp:
            pg_bin = Path(tmp) / "pg"
            pg_bin.mkdir()
            for name in ("initdb", "postgres", "psql"):
                (pg_bin / name).write_text("", encoding="utf-8")
            kani_home = Path(tmp) / "kani_home"

            plan = mod.build_install_plan(
                pg_bin_dir=pg_bin,
                with_kani=True,
                repo_root=Path(tmp),
                use_sudo=False,
                find_spec=lambda _: object(),
                which=lambda tool: None if tool == "cargo-kani" else f"/usr/bin/{tool}",
                kani_home=kani_home,
            )
            self.assertEqual(
                [label for label, _ in plan],
                [f"install kani-verifier {mod.KANI_VERSION}", "setup kani-verifier"],
            )
            self.assertEqual(
                plan[0][1],
                ["cargo", "install", "--locked", "kani-verifier", "--version", mod.KANI_VERSION],
            )
            self.assertEqual(plan[1][1], ["cargo", "kani", "setup"])

            rustc = kani_home / f"kani-{mod.KANI_VERSION}" / "toolchain" / "bin" / "rustc"
            rustc.parent.mkdir(parents=True)
            rustc.write_text("", encoding="utf-8")
            plan_ready = mod.build_install_plan(
                pg_bin_dir=pg_bin,
                with_kani=True,
                repo_root=Path(tmp),
                use_sudo=False,
                find_spec=lambda _: object(),
                which=lambda tool: f"/usr/bin/{tool}",
                kani_home=kani_home,
            )
            self.assertEqual(plan_ready, [])

    def test_shallow_git_deepen_unshallow_and_with_web(self) -> None:
        mod = load_module()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            pg_bin = root / "pg"
            pg_bin.mkdir()
            for name in ("initdb", "postgres", "psql"):
                (pg_bin / name).write_text("", encoding="utf-8")
            (root / ".git").mkdir()
            (root / "demo" / "web").mkdir(parents=True)
            (root / "demo" / "web" / "package-lock.json").write_text("{}", encoding="utf-8")

            # Full clone (no `.git/shallow`): no git fetch even with default git_depth.
            full_plan = mod.build_install_plan(
                pg_bin_dir=pg_bin,
                repo_root=root,
                use_sudo=False,
                find_spec=lambda _: object(),
            )
            self.assertEqual(full_plan, [])

            # Shallow clone deepens by default to `--depth=200`.
            (root / ".git" / "shallow").write_text("abc\n", encoding="utf-8")
            shallow_plan = mod.build_install_plan(
                pg_bin_dir=pg_bin,
                repo_root=root,
                use_sudo=False,
                find_spec=lambda _: object(),
            )
            self.assertEqual(
                shallow_plan,
                [
                    (
                        f"deepen git history (--depth={mod.DEFAULT_GIT_DEPTH})",
                        ["git", "-C", str(root), "fetch", f"--depth={mod.DEFAULT_GIT_DEPTH}"],
                    )
                ],
            )

            # `--unshallow` + `--with-web` emits unshallow + `npm --prefix demo/web ci`.
            web_plan = mod.build_install_plan(
                pg_bin_dir=pg_bin,
                repo_root=root,
                unshallow=True,
                with_web=True,
                use_sudo=False,
                find_spec=lambda _: object(),
            )
            self.assertEqual(
                [label for label, _ in web_plan],
                ["unshallow git history", "install demo/web npm dependencies"],
            )
            self.assertEqual(web_plan[0][1], ["git", "-C", str(root), "fetch", "--unshallow"])
            self.assertEqual(web_plan[1][1], ["npm", "--prefix", str(root / "demo" / "web"), "ci"])

            # `--git-depth 0` disables deepening.
            disabled_plan = mod.build_install_plan(
                pg_bin_dir=pg_bin,
                repo_root=root,
                git_depth=0,
                use_sudo=False,
                find_spec=lambda _: object(),
            )
            self.assertEqual(disabled_plan, [])


if __name__ == "__main__":
    unittest.main()
