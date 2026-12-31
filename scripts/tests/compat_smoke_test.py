#!/usr/bin/env python3
"""Unit tests for `scripts/compat-smoke.py`: prerequisites, skip versus `--require`, commands."""

from __future__ import annotations

import contextlib
import importlib.util
import io
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts/compat-smoke.py"
SPEC = importlib.util.spec_from_file_location("compat_smoke", SCRIPT)
assert SPEC is not None and SPEC.loader is not None
mod = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(mod)


class CompatSmokeTests(unittest.TestCase):
    def test_pg_bin_dir_needs_initdb_and_postgres(self) -> None:
        with tempfile.TemporaryDirectory() as d:
            self.assertIsNone(mod.pg_bin_dir(d, 19))
            (Path(d) / "initdb").write_text("", encoding="utf-8")
            self.assertIsNone(mod.pg_bin_dir(d, 19))
            (Path(d) / "postgres").write_text("", encoding="utf-8")
            self.assertEqual(mod.pg_bin_dir(d, 19), Path(d))

    def test_missing_prerequisites_name_what_is_missing(self) -> None:
        with (
            mock.patch.object(mod.importlib.util, "find_spec", return_value=None),
            mock.patch.object(mod.os, "geteuid", return_value=0, create=True),
        ):
            missing = mod.missing_prerequisites(None, 19)
        self.assertEqual(len(missing), 6)
        self.assertIn("PostgreSQL 19", missing[0])
        self.assertIn("python module sqlalchemy", missing)
        self.assertIn("python module alembic", missing)
        self.assertIn("non-root", missing[-1])

    def test_a_missing_prerequisite_skips_unless_required(self) -> None:
        with mock.patch.object(
            mod, "missing_prerequisites", return_value=["PostgreSQL 19 binaries"]
        ):
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                self.assertEqual(mod.main([]), 0)
            self.assertIn("SKIPPED", out.getvalue())
            with contextlib.redirect_stderr(io.StringIO()):
                self.assertEqual(mod.main(["--require"]), 1)

    def test_commands_run_pg_regress_pgwire_and_the_orm_subset(self) -> None:
        pg, orm = mod.smoke_commands(Path("server"), Path("pg/bin"), 19)
        self.assertEqual(pg[pg.index("--expect-pg-major") + 1], "19")
        suites = [pg[i + 1] for i, arg in enumerate(pg) if arg == "--suite"]
        self.assertEqual(suites, ["pg-regress", "pgwire"])
        self.assertEqual(
            orm[orm.index("--only") + 1], "sqlalchemy-upstream,sqlalchemy-orm,alembic,psycopg"
        )
        self.assertIn("server", orm)


if __name__ == "__main__":
    unittest.main()
