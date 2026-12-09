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
    def test_full_and_fast_plans_are_fail_fast_and_complete(self) -> None:
        full = mod.steps(fast=False)
        fast = mod.steps(fast=True)
        full_labels = [label for label, _, _ in full]
        fast_labels = [label for label, _, _ in fast]

        # Fail-fast ordering: cheap static lints run before clippy/release/test matrices.
        self.assertEqual(fast_labels[:3], ["fmt", "records check", "xtask check-disallowed"])
        self.assertEqual(full_labels[:3], ["fmt", "records check", "xtask check-disallowed"])
        self.assertLess(full_labels.index("xtask check-disallowed"), full_labels.index("clippy (release)"))
        self.assertLess(
            fast_labels.index("cargo check -p rizzdb --no-default-features"),
            fast_labels.index("nextest (ci)"),
        )
        self.assertLess(full_labels.index("loom tests"), full_labels.index("nextest (workspace)"))

        # `--fast` stays in the dev profile (all CI `fast` Rust checks + `--no-default-features` +
        # doctests + `ci` nextest), leaving cold `--release`, per-crate, and nightly matrices in
        # the full closeout plan.
        self.assertEqual(
            fast_labels,
            [
                "fmt",
                "records check",
                "xtask check-disallowed",
                "clippy (all targets)",
                "clippy (lib/bins)",
                "rustdoc (default)",
                "cargo check -p rizzdb --no-default-features",
                "doctests",
                "nextest (ci)",
            ],
        )
        for crate in mod.PER_CRATE:
            self.assertNotIn(f"cargo check -p {crate}", fast_labels)
            self.assertIn(f"cargo check -p {crate}", full_labels)
        for heavy in (
            "rustdoc (all features)",
            "loom tests",
            "check-bench-plain",
            "clippy (release)",
            "nextest (workspace)",
            "nextest (release differentials)",
            "nextest (RIZZDB_LSM_TINY=1)",
            "nextest (RIZZDB_STORAGE=column)",
        ):
            self.assertNotIn(heavy, fast_labels)
            self.assertIn(heavy, full_labels)

        fast_doctests = next(cmd for label, cmd, _ in fast if label == "doctests")
        full_doctests = next(cmd for label, cmd, _ in full if label == "doctests")
        self.assertIn("rizzdb-bench", fast_doctests)
        self.assertNotIn("rizzdb-bench", full_doctests)

    def test_pre_push_plan_is_streamlined_and_fail_fast(self) -> None:
        pre = mod.steps(fast=False, pre_push=True)
        labels = [label for label, _, _ in pre]
        self.assertEqual(
            labels,
            ["fmt", "records check", "xtask check-disallowed", "clippy (all targets)", "nextest (ci)"],
        )
        _, ci_cmd, _ = pre[-1]
        self.assertIn("--exclude", ci_cmd)
        self.assertIn("rizzdb-bench", ci_cmd)

    def test_slice_from_step_resumes_and_rejects_unknown(self) -> None:
        plan = mod.steps(fast=False)
        resumed = mod.slice_from_step(plan, "LOOM")
        self.assertEqual(resumed[0][0], "loom tests")
        self.assertEqual(resumed[-1][0], "nextest (RIZZDB_STORAGE=column)")
        self.assertEqual(mod.slice_from_step(plan, None), plan)
        with self.assertRaises(ValueError):
            mod.slice_from_step(plan, "nonexistent-step")

    def test_detect_fast_linker_env(self) -> None:
        # Prefers mold over lld on Linux x86_64 when no RUSTFLAGS are set.
        env, name = mod.detect_fast_linker_env(
            {},
            {},
            sys_platform="linux",
            machine="x86_64",
            which=lambda tool: f"/usr/bin/{tool}" if tool in {"mold", "lld"} else None,
        )
        self.assertEqual(name, "mold")
        self.assertEqual(env, {mod.LINUX_X86_RUSTFLAGS_VAR: "-C link-arg=-fuse-ld=mold"})

        # Falls back to lld when mold is unavailable.
        env, name = mod.detect_fast_linker_env(
            {},
            {},
            sys_platform="linux",
            machine="x86_64",
            which=lambda tool: "/usr/bin/lld" if tool == "lld" else None,
        )
        self.assertEqual(name, "lld")
        self.assertEqual(env, {mod.LINUX_X86_RUSTFLAGS_VAR: "-C link-arg=-fuse-ld=lld"})

        # Never overrides user or step RUSTFLAGS (e.g. loom) and stays inactive off Linux x86_64.
        self.assertEqual(
            mod.detect_fast_linker_env(
                {},
                {"RUSTFLAGS": "--cfg loom -D warnings"},
                sys_platform="linux",
                machine="x86_64",
                which=lambda _: "/usr/bin/mold",
            ),
            ({}, None),
        )
        self.assertEqual(
            mod.detect_fast_linker_env(
                {mod.LINUX_X86_RUSTFLAGS_VAR: "-C target-cpu=native"},
                {},
                sys_platform="linux",
                machine="x86_64",
                which=lambda _: "/usr/bin/mold",
            ),
            ({}, None),
        )
        self.assertEqual(
            mod.detect_fast_linker_env(
                {},
                {},
                sys_platform="darwin",
                machine="arm64",
                which=lambda _: "/opt/bin/mold",
            ),
            ({}, None),
        )

    def test_ci_nextest_env_defaults_and_overrides(self) -> None:
        self.assertEqual(
            mod.ci_nextest_env({}),
            {"PROPTEST_CASES": "32", "RIZZDB_SEED_CAP": "1"},
        )
        self.assertEqual(
            mod.ci_nextest_env({"PROPTEST_CASES": "256"}),
            {"RIZZDB_SEED_CAP": "1"},
        )
        self.assertEqual(
            mod.ci_nextest_env({"PROPTEST_CASES": "128", "RIZZDB_SEED_CAP": "4"}),
            {},
        )
        pre = mod.steps(fast=False, pre_push=True, base_env={})
        self.assertEqual(pre[-1][2], {"PROPTEST_CASES": "32", "RIZZDB_SEED_CAP": "1"})
        fast = mod.steps(fast=True, base_env={"RIZZDB_SEED_CAP": "3"})
        self.assertEqual(fast[-1][2], {"PROPTEST_CASES": "32"})
        # Full closeout runs workspace tests uncapped.
        full = mod.steps(fast=False, base_env={})
        workspace_env = next(env for label, _, env in full if label == "nextest (workspace)")
        self.assertEqual(workspace_env, {})

    def test_budget_warning(self) -> None:
        # Warm run within budget: no warning.
        self.assertIsNone(
            mod.budget_warning("fast", 70.0, {"clippy (all targets)": 0.5, "nextest (ci)": 55.0})
        )
        # Warm run over budget: warns with slowest steps and points to docs/testing.md.
        warn = mod.budget_warning(
            "fast",
            105.0,
            {"clippy (all targets)": 0.5, "rustdoc (default)": 11.0, "nextest (ci)": 85.0},
        )
        assert warn is not None
        self.assertIn("--fast (warm)", warn)
        self.assertIn("nextest (ci) 85.0s", warn)
        self.assertIn("docs/testing.md", warn)
        self.assertIn("records.py suggest", warn)
        # Cold run (slow clippy) uses the cold ceiling.
        self.assertIsNone(
            mod.budget_warning("fast", 375.0, {"clippy (all targets)": 65.0, "nextest (ci)": 155.0})
        )
        cold_warn = mod.budget_warning(
            "pre-push", 350.0, {"clippy (all targets)": 70.0, "nextest (ci)": 180.0}
        )
        assert cold_warn is not None
        self.assertIn("--pre-push (cold)", cold_warn)
        # Full mode has no local cap.
        self.assertIsNone(mod.budget_warning("full", 1200.0, {"nextest (workspace)": 600.0}))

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
        self.assertIn('PROPTEST_CASES: "32"', ci)
        self.assertIn('RIZZDB_SEED_CAP: "1"', ci)


if __name__ == "__main__":
    unittest.main()
