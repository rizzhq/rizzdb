#!/usr/bin/env python3
"""Unit tests for `scripts/check-kani.py` CLI parsing and command construction."""

from __future__ import annotations

import importlib.util
import unittest
from pathlib import Path
from unittest import mock

SCRIPT = Path(__file__).resolve().parents[1] / "check-kani.py"


def load_module():
    spec = importlib.util.spec_from_file_location("check_kani", SCRIPT)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class CheckKaniTest(unittest.TestCase):
    def test_build_command_passes_harnesses_and_exact(self) -> None:
        mod = load_module()
        cmd = mod.build_command(
            ["-p", "rizzdb-core", "--no-default-features"],
            None,
            harnesses=["kani_key_roundtrip", "kani_range_bounds"],
            exact=True,
        )
        self.assertEqual(
            cmd,
            [
                "cargo",
                "kani",
                "-p",
                "rizzdb-core",
                "--no-default-features",
                "--output-format",
                "terse",
                "--harness",
                "kani_key_roundtrip",
                "--harness",
                "kani_range_bounds",
                "--exact",
            ],
        )

    def test_main_forwards_harness_to_single_crate(self) -> None:
        mod = load_module()
        seen: list[tuple[str, list[str] | None, bool]] = []

        def fake_run(
            name: str,
            _extra: list[str],
            _timeout: int,
            _mem: float | None,
            *,
            harnesses: list[str] | None = None,
            exact: bool = False,
        ) -> int:
            seen.append((name, harnesses, exact))
            return 0

        with mock.patch.object(mod, "run_suite", side_effect=fake_run):
            rc = mod.main(["--crates", "rizzdb-core", "--harness", "kani_key_roundtrip", "--exact"])
        self.assertEqual(rc, 0)
        self.assertEqual(seen, [("rizzdb-core", ["kani_key_roundtrip"], True)])

    def test_harness_requires_single_crate_and_exact_requires_harness(self) -> None:
        mod = load_module()
        with self.assertRaises(SystemExit) as ctx1:
            mod.main(["--harness", "kani_key_roundtrip"])
        self.assertNotEqual(ctx1.exception.code, 0)

        with self.assertRaises(SystemExit) as ctx2:
            mod.main(["--crates", "rizzdb-core,rizzdb-lsm", "--harness", "kani_key_roundtrip"])
        self.assertNotEqual(ctx2.exception.code, 0)

        with self.assertRaises(SystemExit) as ctx3:
            mod.main(["--crates", "rizzdb-core", "--exact"])
        self.assertNotEqual(ctx3.exception.code, 0)


if __name__ == "__main__":
    unittest.main()
