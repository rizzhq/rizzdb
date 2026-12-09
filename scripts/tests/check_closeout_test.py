#!/usr/bin/env python3
"""Unit tests for `scripts/check-closeout.py` plan construction."""

from __future__ import annotations

import importlib.util
import pathlib
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("check_closeout", ROOT / "scripts/check-closeout.py")
assert SPEC is not None and SPEC.loader is not None
mod = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(mod)


class CloseoutPlanTest(unittest.TestCase):
    def test_full_and_fast_plans_contain_expected_steps(self) -> None:
        full = mod.steps(fast=False)
        fast = mod.steps(fast=True)
        full_labels = [label for label, _, _ in full]
        fast_labels = [label for label, _, _ in fast]

        self.assertEqual(len(full) - len(fast), 2)
        self.assertIn("loom tests", full_labels)
        self.assertIn("rustdoc (all features)", full_labels)
        self.assertIn("nextest (release differentials)", full_labels)
        self.assertIn("cargo check -p rizzdb --no-default-features", full_labels)
        self.assertIn("nextest (RIZZDB_LSM_TINY=1)", full_labels)
        self.assertIn("nextest (RIZZDB_STORAGE=column)", full_labels)
        self.assertNotIn("nextest (RIZZDB_LSM_TINY=1)", fast_labels)
        self.assertNotIn("nextest (RIZZDB_STORAGE=column)", fast_labels)
        for crate in mod.PER_CRATE:
            self.assertIn(f"cargo check -p {crate}", fast_labels)

    def test_pre_push_plan_is_streamlined(self) -> None:
        pre = mod.steps(fast=False, pre_push=True)
        labels = [label for label, _, _ in pre]
        self.assertEqual(
            labels,
            ["fmt", "clippy (all targets)", "xtask check-disallowed", "records check", "nextest (ci)"],
        )
        _, ci_cmd, _ = pre[-1]
        self.assertIn("--exclude", ci_cmd)
        self.assertIn("rizzdb-bench", ci_cmd)

    def test_differentials_only_scopes_exact_targets_from_nextest_toml(self) -> None:
        only = mod.steps(fast=False, differentials_only=True)
        self.assertEqual(len(only), 1)
        label, cmd, extra_env = only[0]
        self.assertEqual(label, "nextest (release differentials)")
        self.assertEqual(extra_env, {})
        self.assertNotIn("--workspace", cmd)
        self.assertIn("--lib", cmd)
        self.assertIn("--release", cmd)
        self.assertIn("differentials", cmd)

        packages, include_lib, tests = mod.differentials_targets()
        self.assertEqual(packages, ["rizzdb-bench", "rizzdb-lsm", "rizzdb-query", "rizzdb-txn"])
        self.assertTrue(include_lib)
        self.assertEqual(tests, ["column_scan", "correctness", "diff"])

    def test_workflows_stay_aligned_with_closeout_script(self) -> None:
        nightly = (ROOT / ".github/workflows/nightly.yml").read_text(encoding="utf-8")
        self.assertIn("scripts/check-closeout.py --differentials", nightly)
        self.assertNotIn("cargo nextest run --workspace --release --profile differentials", nightly)
        ci = (ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8")
        self.assertIn("--exclude rizzdb-bench --profile ci", ci)


if __name__ == "__main__":
    unittest.main()
