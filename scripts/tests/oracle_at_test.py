#!/usr/bin/env python3
"""Unit tests for `scripts/oracle-at.py`: porting onto a toy repository, finding parsing."""

from __future__ import annotations

import importlib.util
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts/oracle-at.py"
SPEC = importlib.util.spec_from_file_location("oracle_at", SCRIPT)
assert SPEC is not None and SPEC.loader is not None
mod = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = mod
SPEC.loader.exec_module(mod)


def sh(repo: Path, *args: str) -> str:
    return subprocess.run(
        ["git", "-C", str(repo), *args], capture_output=True, text=True, check=True
    ).stdout.strip()


def commit(repo: Path, files: dict[str, str], msg: str) -> str:
    for path, text in files.items():
        p = repo / path
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(text)
    sh(repo, "add", "-A")
    sh(repo, "commit", "-q", "-m", msg)
    return sh(repo, "rev-parse", "HEAD")


class OracleAtTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        base = Path(self.tmp.name)
        self.repo = base / "repo"
        self.work = base / "work"
        self.repo.mkdir()
        sh(self.repo, "init", "-q")
        sh(self.repo, "config", "user.email", "t@example.com")
        sh(self.repo, "config", "user.name", "t")
        lib = "fn a() {}\nfn b() {}\nfn c() {}\n"
        self.old = commit(self.repo, {"src/lib.rs": lib}, "old")
        self.conflict_base = commit(
            self.repo, {"src/lib.rs": "fn a() {}\nfn b2() {}\nfn c() {}\n"}, "rename b"
        )
        sh(self.repo, "checkout", "-q", "--detach", self.old)
        self.intro = commit(
            self.repo,
            {
                "src/lib.rs": "fn a() {}\nfn b() { check(); }\nfn c() {}\n",
                "src/oracle.rs": "v1\n",
            },
            "intro",
        )
        self.later = commit(self.repo, {"src/oracle.rs": "v2\n"}, "oracle v2")
        self.oracle = mod.Oracle(
            intro=self.intro,
            marker="src/oracle.rs",
            wiring=("src/lib.rs",),
            files=("src/oracle.rs",),
            nextest=(),
            finding=r"^(\w+ case \d+: .*)$",
        )

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def test_port_applies_wiring_and_copies_current_files(self) -> None:
        wt = mod.worktree(self.repo, self.work, self.old)
        steps = mod.port(self.repo, wt, self.oracle, self.later)
        self.assertIn("check();", (wt / "src/lib.rs").read_text())
        self.assertEqual((wt / "src/oracle.rs").read_text(), "v2\n")
        self.assertEqual(len(steps), 2)
        # A second run resets the worktree first and ports again.
        wt2 = mod.worktree(self.repo, self.work, self.old)
        self.assertEqual(wt, wt2)
        self.assertNotIn("check();", (wt / "src/lib.rs").read_text())

    def test_present_oracle_only_gets_current_files(self) -> None:
        wt = mod.worktree(self.repo, self.work, self.intro)
        steps = mod.port(self.repo, wt, self.oracle, self.later)
        self.assertEqual(steps, ["src/oracle.rs copied"])
        self.assertEqual((wt / "src/oracle.rs").read_text(), "v2\n")

    def test_a_wiring_that_does_not_apply_is_reported(self) -> None:
        wt = mod.worktree(self.repo, self.work, self.conflict_base)
        with self.assertRaises(mod.PortError) as e:
            mod.port(self.repo, wt, self.oracle, self.later)
        self.assertIn("does not apply", str(e.exception))

    def test_findings_keep_continuations_and_deduplicate(self) -> None:
        log = (
            "noise\n"
            "Wide case 3: cap: allocation past 48 MiB\n"
            "  reproduce: RIZZDB_SEED=2 RIZZDB_RESOURCE_CASE=3 cargo nextest run\n"
            "  SQL: SELECT 1\n"
            "other\n"
            "Wide case 3: cap: allocation past 48 MiB\n"
            "  reproduce: RIZZDB_SEED=2 RIZZDB_RESOURCE_CASE=3 cargo nextest run\n"
            "  SQL: SELECT 1\n"
            "Deep case 9: crash: signal 11\n"
        )
        found = mod.findings(mod.ORACLES["resource"], log)
        self.assertEqual(len(found), 2)
        self.assertTrue(found[0].startswith("Wide case 3: cap"))
        self.assertIn("SQL: SELECT 1", found[0])
        self.assertEqual(found[1], "Deep case 9: crash: signal 11")

    def test_type_findings(self) -> None:
        log = (
            "thread 'x' panicked at crates/rizzdb-query/src/sql/agreement.rs:88:20:\n"
            "type/value agreement: column 0: described Numeric(4, 2), value 3.000\n"
            "SQL: SELECT 1.25 * 2.40\n"
            "note: run with `RUST_BACKTRACE=1`\n"
        )
        found = mod.findings(mod.ORACLES["type"], log)
        self.assertEqual(
            found,
            [
                "column 0: described Numeric(4, 2), value 3.000\n  SQL: SELECT 1.25 * 2.40"
            ],
        )

    def test_report_compares_consecutive_commits(self) -> None:
        a = mod.Outcome(
            "a" * 40, "ran", found=["X case 1: cap\n  SQL: s", "X case 2: cap"]
        )
        b = mod.Outcome("b" * 40, "ran", found=["X case 2: cap", "Y case 9: crash"])
        c = mod.Outcome("c" * 40, "port failed", "the wiring does not apply")
        d = mod.Outcome("d" * 40, "ran", "no test matched: the run checked nothing")
        text = mod.report("resource", [a, b, c, d], show=1)
        self.assertIn("aaaaaaaaa -> bbbbbbbbb: 1 gone, 1 new, 1 on both", text)
        self.assertIn("ccccccccc  port failed: the wiring does not apply", text)
        self.assertIn("... 1 more", text)
        self.assertIn("ddddddddd  0 finding(s) (no test matched", text)


if __name__ == "__main__":
    unittest.main()
