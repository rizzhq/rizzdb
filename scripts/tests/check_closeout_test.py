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
                "cargo check (experimental)",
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
            "shuttle tests",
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
        # Root-crate edit where clippy was cached but rustdoc/doctests recompiled is classified cold.
        self.assertIsNone(
            mod.budget_warning(
                "fast",
                165.0,
                {
                    "clippy (all targets)": 2.0,
                    "rustdoc (default)": 22.0,
                    "doctests": 38.0,
                    "nextest (ci)": 95.0,
                },
                junit_cpu_s=85.0,
            )
        )
        # Pre-push where clippy was cached but nextest recompiled test binaries is classified cold.
        self.assertIsNone(
            mod.budget_warning(
                "pre-push",
                120.0,
                {"clippy (all targets)": 1.5, "nextest (ci)": 115.0},
                junit_cpu_s=75.0,
            )
        )
        # Genuine warm test slowdown (nextest wall <= junit_cpu_s) still triggers the warm notice.
        warm_test_warn = mod.budget_warning(
            "pre-push",
            92.0,
            {"clippy (all targets)": 1.5, "nextest (ci)": 88.0},
            junit_cpu_s=120.0,
        )
        assert warm_test_warn is not None
        self.assertIn("--pre-push (warm)", warm_test_warn)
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
        self.assertEqual(tests, ["column_scan", "diff"])

        # Structural `[profile.differentials]` uses `binary_id(/::diff$/)`, zero per-test name lists.
        nextest_toml = (ROOT / ".config/nextest.toml").read_text(encoding="utf-8")
        diff_section = nextest_toml.split("[profile.differentials]", 1)[1]
        self.assertIn("binary_id(/::diff$/)", diff_section)
        self.assertNotIn("test(=", diff_section)

    def test_affected_packages_and_changed_steps(self) -> None:
        pkg_dirs = {
            "rizzdb-core": pathlib.Path("crates/rizzdb-core"),
            "rizzdb-log": pathlib.Path("crates/rizzdb-log"),
            "rizzdb-txn": pathlib.Path("crates/rizzdb-txn"),
            "rizzdb-query": pathlib.Path("crates/rizzdb-query"),
            "rizzdb": pathlib.Path("crates/rizzdb"),
            "rizzdb-otel": pathlib.Path("crates/rizzdb-otel"),
            "rizzdb-demo-shop": pathlib.Path("crates/rizzdb-demo-shop"),
            "rizzdb-model": pathlib.Path("tests/model"),
            "rizzdb-bench": pathlib.Path("crates/rizzdb-bench"),
        }
        normal_rdeps = {
            "rizzdb-core": {"rizzdb-log", "rizzdb-txn", "rizzdb-query", "rizzdb-model", "rizzdb"},
            "rizzdb-log": {"rizzdb-txn", "rizzdb"},
            "rizzdb-txn": {"rizzdb-query", "rizzdb", "rizzdb-bench"},
            "rizzdb-query": {"rizzdb", "rizzdb-bench"},
            "rizzdb": {"rizzdb-otel", "rizzdb-demo-shop", "rizzdb-bench"},
            "rizzdb-otel": {"rizzdb-demo-shop"},
        }
        dev_rdeps = {
            "rizzdb-model": {"rizzdb-log", "rizzdb-txn", "rizzdb-query"},
        }

        # Docs-only change skips Rust compilation/tests completely.
        affected, scripts = mod.affected_packages(["docs/testing.md"], pkg_dirs, normal_rdeps, dev_rdeps)
        self.assertEqual(affected, [])
        self.assertFalse(scripts)
        self.assertEqual(
            [lbl for lbl, _, _ in mod.changed_steps(affected, scripts)],
            ["records check"],
        )

        # Scripts-only change runs records + check-scripts without Rust.
        affected, scripts = mod.affected_packages(["scripts/records.py"], pkg_dirs, normal_rdeps, dev_rdeps)
        self.assertEqual(affected, [])
        self.assertTrue(scripts)
        self.assertEqual(
            [lbl for lbl, _, _ in mod.changed_steps(affected, scripts)],
            ["records check", "scripts check"],
        )

        # Query edit affects query + downstream facade/otel/demo-shop, NOT log/txn/model/bench.
        affected, scripts = mod.affected_packages(
            ["crates/rizzdb-query/src/plan/mod.rs"], pkg_dirs, normal_rdeps, dev_rdeps
        )
        self.assertEqual(affected, ["rizzdb", "rizzdb-demo-shop", "rizzdb-otel", "rizzdb-query"])
        self.assertFalse(scripts)
        plan = mod.changed_steps(affected, scripts, base_env={})
        self.assertEqual(
            [lbl for lbl, _, _ in plan],
            ["fmt", "records check", "xtask check-disallowed", "clippy (affected)", "nextest (affected ci)"],
        )
        clippy_cmd = plan[3][1]
        self.assertIn("--workspace", clippy_cmd)
        self.assertIn("rizzdb-bench", clippy_cmd)
        nextest_cmd = plan[4][1]
        self.assertIn("--workspace", nextest_cmd)
        self.assertIn("-E", nextest_cmd)
        self.assertEqual(
            nextest_cmd[nextest_cmd.index("-E") + 1],
            "package(rizzdb) | package(rizzdb-demo-shop) | package(rizzdb-otel) | package(rizzdb-query)",
        )
        self.assertEqual(plan[-1][2], {"PROPTEST_CASES": "32", "RIZZDB_SEED_CAP": "1"})

        # Dev-dep edit (rizzdb-model) includes its direct dev-dependents without cascading through
        # their libraries into unrelated crates.
        affected, _ = mod.affected_packages(["tests/model/src/query.rs"], pkg_dirs, normal_rdeps, dev_rdeps)
        self.assertEqual(affected, ["rizzdb-log", "rizzdb-model", "rizzdb-query", "rizzdb-txn"])

        # Workspace-wide config edit falls back to full pre-push.
        affected, scripts = mod.affected_packages(
            ["Cargo.toml", "scripts/check-closeout.py"], pkg_dirs, normal_rdeps, dev_rdeps
        )
        self.assertIsNone(affected)
        self.assertTrue(scripts)
        full_labels = [lbl for lbl, _, _ in mod.changed_steps(affected, scripts)]
        self.assertIn("nextest (ci)", full_labels)
        self.assertIn("scripts check", full_labels)

    def test_real_workspace_graph_keeps_model_and_query_decoupled(self) -> None:
        pkg_dirs, normal_rdeps, dev_rdeps = mod.load_workspace_graph()
        # `rizzdb-model` depends only on `rizzdb-core` + `rizzdb-seed`, never on `rizzdb-query`,
        # so edits to `rizzdb-query` do not force recompiling `rizzdb-log` or `rizzdb-txn` tests.
        self.assertNotIn("rizzdb-model", normal_rdeps.get("rizzdb-query", set()))
        affected, _ = mod.affected_packages(
            ["crates/rizzdb-query/src/lib.rs"], pkg_dirs, normal_rdeps, dev_rdeps
        )
        self.assertEqual(
            affected,
            ["rizzdb", "rizzdb-demo-shop", "rizzdb-query", "rizzdb-server"],
        )
        affected_demo, _ = mod.affected_packages(
            ["crates/rizzdb-demo-shop/src/seed.rs"], pkg_dirs, normal_rdeps, dev_rdeps
        )
        self.assertEqual(affected_demo, ["rizzdb-demo-shop"])

    def test_junit_slow_test_report_and_hard_budget(self) -> None:
        import contextlib
        import io
        import tempfile

        xml = (
            '<?xml version="1.0" encoding="UTF-8"?>\n'
            "<testsuites>\n"
            '  <testsuite name="rizzdb-demo-shop::suite">\n'
            '    <testcase classname="rizzdb-demo-shop::suite" name="fast_case" time="0.12" />\n'
            '    <testcase classname="rizzdb-demo-shop::suite" name="slow_case" time="1.75" />\n'
            '    <testcase classname="rizzdb-txn::fast" name="mid_case" time="0.80" />\n'
            "  </testsuite>\n"
            "</testsuites>\n"
        )
        with tempfile.TemporaryDirectory() as tmp:
            jpath = pathlib.Path(tmp) / "junit.xml"
            jpath.write_text(xml, encoding="utf-8")
            summary = pathlib.Path(tmp) / "summary.md"

            report, count, total_cpu, timings = mod.format_slow_tests_report(jpath, warn_s=1.0)
            self.assertEqual(count, 3)
            self.assertAlmostEqual(total_cpu, 2.67, places=2)
            self.assertEqual(timings[0][2], "slow_case")
            assert report is not None
            self.assertIn("1 test(s) in [profile.ci] took >= 1.0s", report)
            self.assertIn("slow_case", report)
            self.assertNotIn("fast_case", report)

            # Passes under hard ceiling and writes GitHub Step Summary table.
            out, err = io.StringIO(), io.StringIO()
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                rc = mod.check_junit(
                    jpath,
                    warn_s=1.0,
                    soft_cpu_s=2.0,
                    hard_cpu_s=5.0,
                    env={"GITHUB_ACTIONS": "true", "GITHUB_STEP_SUMMARY": str(summary)},
                )
            self.assertEqual(rc, 0)
            self.assertIn("::warning::", out.getvalue())
            md = summary.read_text(encoding="utf-8")
            self.assertIn("slow_case", md)
            self.assertIn("`1.75s`", md)

            # Fails (exit 1) when total CPU-slot sum exceeds hard ceiling.
            out2, err2 = io.StringIO(), io.StringIO()
            with contextlib.redirect_stdout(out2), contextlib.redirect_stderr(err2):
                rc = mod.check_junit(jpath, warn_s=1.0, hard_cpu_s=2.0, env={})
            self.assertEqual(rc, 1)
            self.assertIn("exceeded hard budget", err2.getvalue())

    def test_workflows_stay_aligned_with_closeout_script(self) -> None:
        nightly = (ROOT / ".github/workflows/nightly.yml").read_text(encoding="utf-8")
        self.assertIn("scripts/check-closeout.py --differentials", nightly)
        self.assertIn("scripts/check-closeout.py --lsm-tiny --cargo-profile release-checked", nightly)
        self.assertIn("scripts/check-closeout.py --storage-column --cargo-profile release-checked", nightly)
        self.assertNotIn("cargo nextest run --workspace --release --profile differentials", nightly)
        self.assertIn("pg-drivers:", nightly)
        self.assertFalse((ROOT / ".github/workflows/pg-drivers.yml").exists())
        ci = (ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8")
        self.assertIn("--exclude rizzdb-bench --profile ci", ci)
        self.assertIn('PROPTEST_CASES: "32"', ci)
        self.assertIn('RIZZDB_SEED_CAP: "1"', ci)
        self.assertIn("scripts/check-closeout.py --check-junit", ci)
        self.assertIn("scripts/check-closeout.py --nightly-smoke", ci)
        for path in [ROOT / ".config/nextest.toml", *(ROOT / ".github/workflows").glob("*.yml")]:
            text = path.read_text(encoding="utf-8")
            self.assertNotIn("Phase ", text, f"legacy phase comment in {path}")
            self.assertNotIn("decision log", text, f"legacy decision log comment in {path}")

    def test_storage_scoped_modes_and_nightly_smoke(self) -> None:
        pkgs = mod.storage_dependent_packages()
        self.assertEqual(
            pkgs,
            ["rizzdb", "rizzdb-bench", "rizzdb-demo-shop", "rizzdb-query", "rizzdb-server", "rizzdb-txn"],
        )
        for skipped in ("rizzdb-core", "rizzdb-sql", "rizzdb-log", "rizzdb-lsm", "rizzdb-index", "xtask"):
            self.assertNotIn(skipped, pkgs)

        lsm_plan = mod.steps(fast=False, lsm_tiny_only=True, cargo_profile="release-checked")
        self.assertEqual(len(lsm_plan), 1)
        label, cmd, env = lsm_plan[0]
        self.assertEqual(label, "nextest (RIZZDB_LSM_TINY=1)")
        self.assertEqual(env, {"RIZZDB_LSM_TINY": "1"})
        self.assertNotIn("--workspace", cmd)
        self.assertIn("--cargo-profile", cmd)
        self.assertIn("release-checked", cmd)
        for pkg in pkgs:
            self.assertIn(pkg, cmd)

        col_plan = mod.steps(fast=False, storage_column_only=True, cargo_profile="release-checked")
        self.assertEqual(len(col_plan), 1)
        self.assertEqual(col_plan[0][0], "nextest (RIZZDB_STORAGE=column)")
        self.assertEqual(col_plan[0][2], {"RIZZDB_STORAGE": "column"})
        self.assertNotIn("--workspace", col_plan[0][1])

        smoke = mod.steps(fast=False, nightly_smoke=True, base_env={})
        self.assertEqual(
            [lbl for lbl, _, _ in smoke],
            [
                "nextest (release-checked column smoke)",
                "nextest (release-checked lsm-tiny smoke)",
                "nextest (release-checked crash_loop smoke)",
            ],
        )
        self.assertEqual(smoke[0][2]["RIZZDB_STORAGE"], "column")
        self.assertIn("release-checked", smoke[0][1])
        self.assertEqual(smoke[1][2]["RIZZDB_LSM_TINY"], "1")
        self.assertEqual(smoke[2][2], {"RIZZDB_SEED_CAP": "1", "RIZZDB_CRASH_SEEDS": "2"})
        self.assertIn("rizzdb-bench", smoke[2][1])


    def test_fast_plan_adds_loom_and_shuttle_compile_checks_when_storage_crates_change(self) -> None:
        # Unrelated crates add neither loom nor shuttle checks.
        sql_only = [label for label, _, _ in mod.steps(fast=True, fast_affected=["rizzdb-sql"])]
        self.assertNotIn("cargo check (loom)", sql_only)
        self.assertNotIn("cargo check (shuttle)", sql_only)

        # Changing a loom-only crate (e.g. rizzdb-log) adds loom check only, before nextest.
        log_plan = mod.steps(fast=True, fast_affected=["rizzdb-log"])
        log_labels = [label for label, _, _ in log_plan]
        self.assertIn("cargo check (loom)", log_labels)
        self.assertNotIn("cargo check (shuttle)", log_labels)
        self.assertLess(log_labels.index("cargo check (loom)"), log_labels.index("nextest (ci)"))
        loom_cmd, loom_env = next((cmd, env) for lbl, cmd, env in log_plan if lbl == "cargo check (loom)")
        self.assertEqual(loom_cmd[:2], ["cargo", "check"])
        self.assertIn("--lib", loom_cmd)
        self.assertIn("--profile", loom_cmd)
        self.assertIn("test", loom_cmd)
        self.assertEqual(loom_env["CARGO_TARGET_DIR"], "target/loom")
        self.assertIn("--cfg loom", loom_env["RUSTFLAGS"])

        # Changing rizzdb-txn or a workspace-wide trigger (None) adds both loom and shuttle checks.
        for affected in (["rizzdb-txn"], None):
            plan = mod.steps(fast=True, fast_affected=affected)
            labels = [label for label, _, _ in plan]
            self.assertIn("cargo check (loom)", labels)
            self.assertIn("cargo check (shuttle)", labels)
            self.assertLess(labels.index("cargo check (shuttle)"), labels.index("nextest (ci)"))
            shuttle_cmd, shuttle_env = next(
                (cmd, env) for lbl, cmd, env in plan if lbl == "cargo check (shuttle)"
            )
            self.assertEqual(shuttle_cmd[:2], ["cargo", "check"])
            self.assertIn("rizzdb-txn", shuttle_cmd)
            self.assertEqual(shuttle_env["CARGO_TARGET_DIR"], "target/shuttle")
            self.assertIn("--cfg shuttle", shuttle_env["RUSTFLAGS"])

    def test_split_parallel_static_prefix_and_65s_pre_push_budget(self) -> None:
        plan = mod.steps(fast=False, pre_push=True)
        lanes, rest = mod.split_parallel_static_prefix(plan)
        self.assertEqual([[lbl for lbl, _, _ in lane] for lane in lanes], [["fmt"], ["records check", "xtask check-disallowed"]])
        self.assertEqual([lbl for lbl, _, _ in rest], ["clippy (all targets)", "nextest (ci)"])

        # Plans without the leading static triple stay sequential.
        diff_plan = mod.steps(fast=False, differentials_only=True)
        self.assertEqual(mod.split_parallel_static_prefix(diff_plan), ([], diff_plan))

        # Warm pre-push budget is 65s: 64s passes quietly, 66s warns.
        self.assertIsNone(
            mod.budget_warning(
                "pre-push",
                64.0,
                {"clippy (all targets)": 0.4, "nextest (ci)": 54.0},
                junit_cpu_s=95.0,
            )
        )
        warn = mod.budget_warning(
            "pre-push",
            66.0,
            {"clippy (all targets)": 0.4, "nextest (ci)": 56.0},
            junit_cpu_s=95.0,
        )
        assert warn is not None
        self.assertIn("target <= 65s", warn)


if __name__ == "__main__":
    unittest.main()
