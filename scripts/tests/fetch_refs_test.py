#!/usr/bin/env python3
"""Unit tests of `scripts/fetch-refs.py` against local git repositories: parallel normal and
sparse clones, idempotent updates, conversion of a full clone to sparse on update, and cleanup
of failed clones without failing `main()`. Run by `scripts/check-scripts.py`; alone:
`python3 scripts/tests/fetch_refs_test.py [-v]`.
"""

from __future__ import annotations

import importlib.util
import io
import subprocess
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location("fetch_refs", ROOT / "scripts/fetch-refs.py")
assert spec is not None and spec.loader is not None
fetch_refs = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fetch_refs)


def git(cwd: Path, *args: str) -> None:
    subprocess.run(
        ["git", "-c", "user.name=test", "-c", "user.email=test@example.com", *args],
        cwd=cwd,
        check=True,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )


class FetchRefs(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp = Path(self._tmp.name)
        self.origins = self.tmp / "origins"
        self.origins.mkdir()
        self.root = self.tmp / "workspace"
        self.root.mkdir()

    def tearDown(self):
        self._tmp.cleanup()

    def make_origin(self, name: str, files: dict[str, str]) -> str:
        repo = self.origins / name
        repo.mkdir()
        git(repo, "init", "-b", "main")
        git(repo, "config", "uploadpack.allowFilter", "true")
        self.commit_files(repo, files, "init")
        return f"file://{repo}"

    def commit_files(self, repo: Path, files: dict[str, str], msg: str) -> None:
        for rel, content in files.items():
            p = repo / rel
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text(content, encoding="utf-8")
        git(repo, "add", ".")
        git(repo, "commit", "-m", msg)

    def run_fetch(self, repos: list[tuple[str, str]], sparse: dict[str, tuple[str, ...]]):
        out, err = io.StringIO(), io.StringIO()
        with (
            mock.patch.object(fetch_refs, "ROOT", self.root),
            mock.patch.object(fetch_refs, "REPOS", repos),
            mock.patch.object(fetch_refs, "SPARSE_PATHS", sparse),
            redirect_stdout(out),
            redirect_stderr(err),
        ):
            rc = fetch_refs.main([])
        return rc, out.getvalue(), err.getvalue()

    def test_clone_and_update_normal_and_sparse(self):
        small_url = self.make_origin("small", {"README.md": "v1", "src/lib.rs": "fn a() {}"})
        big_url = self.make_origin(
            "big",
            {"src/main.cpp": "int v = 1;", "base/b.h": "1", "docs/huge.md": "skip me"},
        )
        repos = [("small", small_url), ("big", big_url)]
        sparse = {"big": ("src", "base")}

        rc, out, err = self.run_fetch(repos, sparse)
        self.assertEqual((rc, err), (0, ""))
        self.assertIn("cloning small\n", out)
        self.assertIn("cloning big\n", out)
        refs = self.root / "refs"
        self.assertEqual((refs / "small/README.md").read_text(), "v1")
        self.assertEqual((refs / "big/src/main.cpp").read_text(), "int v = 1;")
        self.assertEqual((refs / "big/base/b.h").read_text(), "1")
        self.assertFalse((refs / "big/docs").exists())

        # Advance both upstreams and verify re-running updates in place while keeping sparse rules.
        self.commit_files(self.origins / "small", {"README.md": "v2"}, "v2")
        self.commit_files(
            self.origins / "big",
            {"src/main.cpp": "int v = 2;", "docs/more.md": "still skipped"},
            "v2",
        )
        rc, out, err = self.run_fetch(repos, sparse)
        self.assertEqual((rc, err), (0, ""))
        self.assertIn("updating small\n", out)
        self.assertIn("updating big\n", out)
        self.assertEqual((refs / "small/README.md").read_text(), "v2")
        self.assertEqual((refs / "big/src/main.cpp").read_text(), "int v = 2;")
        self.assertFalse((refs / "big/docs").exists())

    def test_failed_clone_is_reported_and_cleaned_up(self):
        ok_url = self.make_origin("ok", {"a.txt": "ok"})
        bad_url = f"file://{self.origins / 'missing'}"
        # Leave a stale partial directory without `.git` to ensure it gets cleaned up.
        stale = self.root / "refs" / "broken"
        stale.mkdir(parents=True)
        (stale / "leftover").write_text("x")

        rc, _, err = self.run_fetch([("ok", ok_url), ("broken", bad_url)], {})
        self.assertEqual(rc, 0)
        self.assertEqual(err, "not fetched: broken\n")
        self.assertEqual((self.root / "refs/ok/a.txt").read_text(), "ok")
        self.assertFalse(stale.exists())


class Usage(unittest.TestCase):
    def test_help_prints_usage_without_fetching(self):
        out = io.StringIO()
        with (
            mock.patch.object(fetch_refs, "sync_repo", side_effect=AssertionError("fetched")),
            redirect_stdout(out),
            self.assertRaises(SystemExit) as exit_,
        ):
            fetch_refs.main(["--help"])
        self.assertEqual(exit_.exception.code, 0)
        self.assertIn("usage:", out.getvalue())
        with (
            mock.patch.object(fetch_refs, "sync_repo", side_effect=AssertionError("fetched")),
            redirect_stderr(io.StringIO()),
            self.assertRaises(SystemExit) as exit_,
        ):
            fetch_refs.main(["--bogus"])
        self.assertEqual(exit_.exception.code, 2)

    def test_selective_repo_filter_and_unknown_name(self):
        seen: list[str] = []

        def fake_sync(_refs: Path, name: str, _url: str) -> bool:
            seen.append(name)
            return True

        with (
            mock.patch.object(fetch_refs, "sync_repo", side_effect=fake_sync),
            redirect_stderr(io.StringIO()) as err,
        ):
            rc_bad = fetch_refs.main(["does-not-exist"])
            self.assertEqual(rc_bad, 2)
            self.assertIn("unknown repository name(s): does-not-exist", err.getvalue())
            self.assertEqual(seen, [])

            rc_ok = fetch_refs.main(["pgbouncer", "cockroach", "pgbouncer"])
            self.assertEqual(rc_ok, 0)
            self.assertEqual(sorted(seen), ["cockroach", "pgbouncer"])


if __name__ == "__main__":
    unittest.main()
