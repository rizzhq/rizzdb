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
        self.assertIn("nextest (RIZZDB_LSM_TINY=1)", full_labels)
        self.assertIn("nextest (RIZZDB_STORAGE=column)", full_labels)
        self.assertNotIn("nextest (RIZZDB_LSM_TINY=1)", fast_labels)
        self.assertNotIn("nextest (RIZZDB_STORAGE=column)", fast_labels)
        for crate in mod.PER_CRATE:
            self.assertIn(f"cargo check -p {crate}", fast_labels)


if __name__ == "__main__":
    unittest.main()
