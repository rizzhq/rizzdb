#!/usr/bin/env python3
"""Unit tests for the simplified `scripts/check-closeout.py` runner and CI workflow alignment."""

from __future__ import annotations

import contextlib
import importlib.util
import io
import json
import subprocess
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts/check-closeout.py"
SPEC = importlib.util.spec_from_file_location("check_closeout", SCRIPT)
assert SPEC is not None and SPEC.loader is not None
mod = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(mod)


class CheckCloseoutTests(unittest.TestCase):
    def test_script_stays_minimal(self) -> None:
        line_count = len(SCRIPT.read_text(encoding="utf-8").splitlines())
        self.assertLessEqual(line_count, 800, f"check-closeout.py grew to {line_count} lines")

    def test_a_run_that_stopped_mid_step_is_noted(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            status = Path(tmp) / "status"
            self.assertIsNone(mod.previous_run_note(status))
            mod.write_status("state=passed", status)
            self.assertIsNone(mod.previous_run_note(status))
            mod.write_status("state=running pid=999999999 step=3/13 label=clippy", status)
            note = mod.previous_run_note(status)
            self.assertIsNotNone(note)
            self.assertIn("step 3/13 clippy", note or "")
            # A live pid that is not a check-closeout run (this test) counts as gone on Linux.
            import os

            mod.write_status(f"state=running pid={os.getpid()} step=1/2 label=fmt", status)
            if Path("/proc/self").exists():
                self.assertIsNotNone(mod.previous_run_note(status))

    def test_pre_push_matches_ci_fast_gate(self) -> None:
        plan = mod.steps(pre_push=True, base_env={})
        labels = [label for label, _, _ in plan]
        self.assertEqual(
            labels,
            [
                "fmt",
                "check-closeout tests",
                "build xtask",
                "xtask check-disallowed",
                "xtask count-lines",
                "xtask health --check",
                "clippy (all targets)",
                "clippy (lib/bins)",
                "rustdoc (all features)",
                "cargo check (release demo-shop)",
                "cargo check (no_std)",
                "cargo check (loom)",
                "cargo check (kani)",
                "cargo test (shuttle --no-run)",
                "nextest (ci)",
                "nextest (sql::spill column)",
                "nextest (rizzdb-bench fast)",
                "nextest (rizzdb-bench sim column smoke)",
                "nextest (rizzdb-bench WideRows smoke)",
                "nextest (rizzdb-bench drift smoke)",
                "build runtime bins",
                "cargo test (shuttle)",
                "bench-smoke (quick)",
                "compat smoke",
            ],
        )
        by_label = {label: (cmd, env) for label, cmd, env in plan}
        cmd, env = by_label["nextest (ci)"]
        self.assertEqual(cmd, mod.ci_nextest_cmd())
        self.assertEqual(env, {"PROPTEST_CASES": "32", "RIZZDB_SEED_CAP": "1"})
        self.assertIn("--workspace", cmd)
        self.assertNotIn("--exclude", cmd)
        self.assertIn("resource", cmd)
        self.assertIn("drift_oracle", cmd)
        spill_cmd, spill_env = by_label["nextest (sql::spill column)"]
        self.assertEqual(
            spill_env, {"PROPTEST_CASES": "32", "RIZZDB_SEED_CAP": "1", "RIZZDB_STORAGE": "column"}
        )
        self.assertIn("--workspace", spill_cmd)
        self.assertIn("package(rizzdb-query) & test(sql::spill)", spill_cmd)
        for skipped in ("diff", "slow", "column_scan"):
            self.assertNotIn(skipped, cmd)
        cmd, env = by_label["cargo check (no_std)"]
        self.assertEqual(env["RUSTFLAGS"], "-D warnings")
        self.assertIn("--no-default-features", cmd)
        for pkg in mod.NO_STD_CRATES:
            self.assertIn(pkg, cmd)
        cmd, env = by_label["cargo check (loom)"]
        self.assertEqual(env["RUSTFLAGS"], "--cfg loom -D warnings")
        for pkg in mod.LOOM_CRATES:
            self.assertIn(pkg, cmd)
        kani_cmd, _ = by_label["cargo check (kani)"]
        self.assertEqual(kani_cmd[1:], ["scripts/check-kani.py", "--compile-only"])
        self.assertEqual(
            by_label["cargo test (shuttle)"][1]["RUSTFLAGS"], "--cfg shuttle -D warnings"
        )
        self.assertEqual(by_label["cargo check (release demo-shop)"][1]["RUSTFLAGS"], "-D warnings")
        bench_fast = by_label["nextest (rizzdb-bench fast)"][0]
        self.assertIn("--workspace", bench_fast)
        self.assertIn("--ignore-default-filter", bench_fast)
        self.assertIn("package(rizzdb-bench)", bench_fast)
        wide_smoke = by_label["nextest (rizzdb-bench WideRows smoke)"][0]
        self.assertEqual(wide_smoke, mod.bench_resource_smoke_cmd())
        self.assertIn("--workspace", wide_smoke)
        self.assertIn("pinned_wide_rows_smoke", " ".join(wide_smoke))
        drift_smoke = by_label["nextest (rizzdb-bench drift smoke)"][0]
        self.assertEqual(drift_smoke, mod.bench_drift_smoke_cmd())
        self.assertIn("--workspace", drift_smoke)
        self.assertIn("extended_sql_operators_n_vs_4n_drift_oracle", " ".join(drift_smoke))
        runtime_build = by_label["build runtime bins"][0]
        for bin_name in ("rizzdb-experiment", "rizzdb-sqlbench", "rizzdb-server"):
            self.assertIn(bin_name, runtime_build)
        bench_smoke = by_label["bench-smoke (quick)"][0]
        self.assertIn("--scale", bench_smoke)
        self.assertIn("quick", bench_smoke)
        self.assertIn("--ignore-timing", bench_smoke)
        self.assertIn("--server-bin", by_label["compat smoke"][0])

    def test_execution_waves_group_independent_steps_and_respect_serial(self) -> None:
        plan = mod.steps(pre_push=True, base_env={})
        waves = mod.execution_waves(plan)
        wave_sets = [[s[0] for _, s in w] for w, _ in waves]
        self.assertIn(["fmt", "check-closeout tests", "build xtask"], wave_sets)
        self.assertIn(
            ["xtask check-disallowed", "xtask count-lines", "xtask health --check"], wave_sets
        )
        self.assertIn(
            [
                "cargo check (no_std)",
                "cargo check (loom)",
                "cargo check (kani)",
                "cargo test (shuttle --no-run)",
            ],
            wave_sets,
        )
        self.assertIn(["cargo test (shuttle)", "bench-smoke (quick)", "compat smoke"], wave_sets)
        # `[profile.ci]` nextest steps must stay isolated to avoid 1s/5s timeout contention.
        for label in ("nextest (ci)", "nextest (sql::spill column)"):
            self.assertIn([label], wave_sets)
        serial_waves = mod.execution_waves(plan, serial=True)
        self.assertEqual(len(serial_waves), len(plan))

    def test_caller_sampling_env_is_preserved(self) -> None:
        env = mod.ci_nextest_env({"PROPTEST_CASES": "256"})
        self.assertEqual(env, {"RIZZDB_SEED_CAP": "1"})
        self.assertEqual(mod.ci_nextest_env({"PROPTEST_CASES": "8", "RIZZDB_SEED_CAP": "4"}), {})

    def test_pre_nightly_mode(self) -> None:
        plan = mod.steps(pre_nightly=True)
        self.assertEqual(
            [label for label, _, _ in plan],
            [
                "nextest (slow tier)",
                "nextest (rizzdb-query::fast column)",
                "nextest (lsm-tiny smoke)",
                "nextest (spill_oracle smoke)",
            ],
        )
        for _, cmd, _ in plan:
            self.assertIn("--workspace", cmd)
            self.assertEqual(cmd[cmd.index("--cargo-profile") + 1], "release-checked")
        slow_cmd = plan[0][1]
        self.assertIn("--no-fail-fast", slow_cmd)
        self.assertEqual(slow_cmd[slow_cmd.index("-E") + 1], mod.PRE_NIGHTLY_SLOW_FILTER)
        self.assertIn(
            "binary_id(rizzdb-store) & test(/colscan_tests::/)", mod.PRE_NIGHTLY_SLOW_FILTER
        )
        self.assertEqual(plan[1][2], {"RIZZDB_STORAGE": "column"})
        tiny_cmd, tiny_env = plan[2][1], plan[2][2]
        self.assertEqual(tiny_env, {"RIZZDB_LSM_TINY": "1"})
        self.assertEqual(tiny_cmd[tiny_cmd.index("-E") + 1], mod.PRE_NIGHTLY_LSM_TINY_FILTER)
        for target in (
            "rizzdb-query::fast",
            "rizzdb-bench::drift_oracle",
            "rizzdb-server::alloc_telemetry",
            "rizzdb-server::oom_drift_oracle",
            "rizzdb-server::adversarial_oom_oracle",
        ):
            self.assertIn(target, mod.PRE_NIGHTLY_LSM_TINY_FILTER)
        spill_cmd, spill_env = plan[3][1], plan[3][2]
        self.assertEqual(spill_env, {"RIZZDB_SEED_CAP": "1"})
        self.assertEqual(spill_cmd[spill_cmd.index("-E") + 1], mod.PRE_NIGHTLY_SPILL_ORACLE_FILTER)

        dev_plan = mod.steps(pre_nightly=True, cargo_profile="dev")
        for _, cmd, _ in dev_plan:
            self.assertEqual(cmd[cmd.index("--cargo-profile") + 1], "dev")

    def test_pre_push_build_split(self) -> None:
        build_plan = mod.steps(pre_push=True, build_only=True, base_env={})
        build_labels = [label for label, _, _ in build_plan]
        self.assertEqual(
            build_labels,
            [
                "fmt",
                "check-closeout tests",
                "build xtask",
                "xtask check-disallowed",
                "xtask count-lines",
                "xtask health --check",
                "clippy (all targets)",
                "clippy (lib/bins)",
                "rustdoc (all features)",
                "cargo check (release demo-shop)",
                "cargo check (no_std)",
                "cargo check (loom)",
                "cargo check (kani)",
                "cargo test (shuttle --no-run)",
                "nextest (ci --no-run)",
                "build runtime bins",
            ],
        )
        by_build = {label: cmd for label, cmd, _ in build_plan}
        self.assertIn("--no-run", by_build["cargo test (shuttle --no-run)"])
        self.assertIn("--no-run", by_build["nextest (ci --no-run)"])
        self.assertIn("rizzdb-server", by_build["build runtime bins"])

        run_plan = mod.steps(pre_push=True, no_build=True, base_env={})
        run_labels = [label for label, _, _ in run_plan]
        self.assertEqual(
            run_labels,
            [
                "nextest (ci)",
                "nextest (sql::spill column)",
                "nextest (rizzdb-bench fast)",
                "nextest (rizzdb-bench sim column smoke)",
                "nextest (rizzdb-bench WideRows smoke)",
                "nextest (rizzdb-bench drift smoke)",
                "cargo test (shuttle)",
                "bench-smoke (quick)",
                "compat smoke",
            ],
        )
        by_run_cmd = {label: cmd for label, cmd, _ in run_plan}
        by_run = {label: env for label, _, env in run_plan}
        self.assertEqual(by_run["nextest (ci)"], {"PROPTEST_CASES": "32", "RIZZDB_SEED_CAP": "1"})
        self.assertIn("--server-bin", by_run_cmd["compat smoke"])
        self.assertIn("target/debug/rizzdb-server", by_run_cmd["compat smoke"])

        for flag in ("--build-only", "--no-build"):
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                rc = mod.main(["--pre-push", flag, "--dry-run"])
            self.assertEqual(rc, 0)

    def test_differentials_build_split(self) -> None:
        build_plan = mod.steps(differentials_only=True, build_only=True)
        self.assertEqual(build_plan[0][0], "nextest (build release differentials archive)")
        self.assertEqual(build_plan[0][1][:3], ["cargo", "nextest", "archive"])
        self.assertIn("--release", build_plan[0][1])
        self.assertEqual(
            build_plan[0][1][build_plan[0][1].index("--archive-file") + 1],
            mod.DIFFERENTIALS_ARCHIVE,
        )

        run_plan = mod.steps(differentials_only=True, no_build=True)
        self.assertEqual(run_plan[0][0], "nextest (release differentials, no-build)")
        self.assertEqual(
            run_plan[0][1],
            [
                "cargo",
                "nextest",
                "run",
                "--archive-file",
                mod.DIFFERENTIALS_ARCHIVE,
                "--workspace-remap",
                ".",
                "--profile",
                "differentials",
            ],
        )

        custom = mod.steps(
            differentials_only=True, no_build=True, archive_file="target/custom.tar.zst"
        )
        self.assertEqual(
            custom[0][1][custom[0][1].index("--archive-file") + 1], "target/custom.tar.zst"
        )

        pn_build = mod.steps(pre_nightly=True, build_only=True)
        self.assertEqual(len(pn_build), 1)
        self.assertEqual(pn_build[0][0], "nextest (build pre-nightly archive)")
        expected_targets = [a for t in mod.PRE_NIGHTLY_TARGETS for a in ("--test", t)]
        self.assertEqual(
            pn_build[0][1],
            [
                "cargo",
                "nextest",
                "archive",
                "--workspace",
                "--lib",
                *expected_targets,
                "--cargo-profile",
                "release-checked",
                "--archive-file",
                mod.PRE_NIGHTLY_ARCHIVE,
            ],
        )

        pn_run = mod.steps(pre_nightly=True, no_build=True)
        self.assertEqual(len(pn_run), 4)
        for _label, cmd, _env in pn_run:
            self.assertIn("--archive-file", cmd)
            self.assertEqual(cmd[cmd.index("--archive-file") + 1], mod.PRE_NIGHTLY_ARCHIVE)
            self.assertIn("--workspace-remap", cmd)
        self.assertEqual(pn_run[1][2], {"RIZZDB_STORAGE": "column"})
        self.assertEqual(pn_run[2][2], {"RIZZDB_LSM_TINY": "1"})
        self.assertEqual(
            pn_run[2][1][pn_run[2][1].index("-E") + 1], mod.PRE_NIGHTLY_LSM_TINY_FILTER
        )
        self.assertEqual(pn_run[3][2], {"RIZZDB_SEED_CAP": "1"})
        self.assertEqual(
            pn_run[3][1][pn_run[3][1].index("-E") + 1], mod.PRE_NIGHTLY_SPILL_ORACLE_FILTER
        )

        err = io.StringIO()
        with contextlib.redirect_stderr(err), self.assertRaises(SystemExit) as cm:
            mod.main(["--build-only", "--dry-run"])
        self.assertEqual(cm.exception.code, 2)
        self.assertIn("require --pre-push, --differentials, or --pre-nightly", err.getvalue())

    def test_scoped_modes_and_full_closeout(self) -> None:
        diff_plan = mod.steps(differentials_only=True)
        self.assertEqual(len(diff_plan), 1)
        self.assertEqual(diff_plan[0][0], "nextest (release differentials)")
        self.assertIn("--release", diff_plan[0][1])
        self.assertIn("differentials", diff_plan[0][1])

        lsm_plan = mod.steps(lsm_tiny_only=True, cargo_profile="release-checked")
        self.assertEqual(lsm_plan[0][0], "nextest (RIZZDB_LSM_TINY=1)")
        self.assertEqual(lsm_plan[0][2], {"RIZZDB_LSM_TINY": "1"})
        self.assertIn("release-checked", lsm_plan[0][1])
        self.assertIn("--no-fail-fast", lsm_plan[0][1])

        col_plan = mod.steps(storage_column_only=True, cargo_profile="release-checked")
        self.assertEqual(col_plan[0][0], "nextest (RIZZDB_STORAGE=column)")
        self.assertEqual(col_plan[0][2], {"RIZZDB_STORAGE": "column"})
        self.assertIn("release-checked", col_plan[0][1])
        self.assertIn("--no-fail-fast", col_plan[0][1])

        full_plan = mod.steps()
        full_by_label = {label: (cmd, env) for label, cmd, env in full_plan}
        full_labels = [label for label, _, _ in full_plan]
        for required in (
            "fmt",
            "xtask check-disallowed",
            "cargo check -p rizzdb --no-default-features",
            "doctests",
            "rustdoc (all features)",
            "rustdoc (default)",
            "loom tests",
            "shuttle tests",
            "check-bench-plain",
            "clippy (release)",
            "nextest (workspace)",
            "nextest (release differentials)",
            "nextest (RIZZDB_LSM_TINY=1)",
            "nextest (RIZZDB_STORAGE=column)",
            "compat smoke",
        ):
            self.assertIn(required, full_labels)
        loom_cmd, _ = full_by_label["loom tests"]
        for pkg in mod.LOOM_CRATES:
            self.assertIn(pkg, loom_cmd, f"full loom tests missing {pkg}")

    def test_detect_fast_linker_env(self) -> None:
        env, linker = mod.detect_fast_linker_env(
            {},
            {},
            sys_platform="linux",
            machine="x86_64",
            which=lambda n: f"/usr/bin/{n}" if n == "mold" else None,
        )
        self.assertEqual(linker, "mold")
        self.assertEqual(env, {mod.LINUX_X86_RUSTFLAGS_VAR: "-C link-arg=-fuse-ld=mold"})

        env2, linker2 = mod.detect_fast_linker_env(
            {},
            {},
            sys_platform="linux",
            machine="x86_64",
            which=lambda n: f"/usr/bin/{n}" if n == "lld" else None,
        )
        self.assertEqual(linker2, "lld")
        self.assertEqual(env2, {mod.LINUX_X86_RUSTFLAGS_VAR: "-C link-arg=-fuse-ld=lld"})

        self.assertEqual(
            mod.detect_fast_linker_env(
                {"RUSTFLAGS": "-D warnings"}, {}, sys_platform="linux", machine="x86_64"
            ),
            ({}, None),
        )
        self.assertEqual(
            mod.detect_fast_linker_env({}, {}, sys_platform="darwin", machine="arm64"),
            ({}, None),
        )

    def test_detect_shm_tmpdir(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self.assertEqual(
                mod.detect_shm_tmpdir(
                    {},
                    sys_platform="linux",
                    shm_root=root,
                    free_bytes=lambda _: mod.SHM_MIN_FREE_BYTES,
                ),
                root,
            )
            self.assertIsNone(
                mod.detect_shm_tmpdir(
                    {},
                    sys_platform="linux",
                    shm_root=root,
                    free_bytes=lambda _: mod.SHM_MIN_FREE_BYTES - 1,
                )
            )
            self.assertIsNone(
                mod.detect_shm_tmpdir(
                    {"TMPDIR": "/custom"},
                    sys_platform="linux",
                    shm_root=root,
                    free_bytes=lambda _: mod.SHM_MIN_FREE_BYTES * 2,
                )
            )
            self.assertIsNone(
                mod.detect_shm_tmpdir(
                    {"CHECK_CLOSEOUT_NO_SHM_TMPDIR": "1"},
                    sys_platform="linux",
                    shm_root=root,
                    free_bytes=lambda _: mod.SHM_MIN_FREE_BYTES * 2,
                )
            )
            self.assertIsNone(
                mod.detect_shm_tmpdir(
                    {},
                    sys_platform="darwin",
                    shm_root=root,
                    free_bytes=lambda _: mod.SHM_MIN_FREE_BYTES * 2,
                )
            )

    def test_dry_run_exits_zero(self) -> None:
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            rc = mod.main(["--pre-push", "--dry-run"])
        self.assertEqual(rc, 0)
        self.assertIn("nextest (ci):", out.getvalue())

        out2 = io.StringIO()
        with contextlib.redirect_stdout(out2):
            rc2 = mod.main(["--pre-nightly", "--dry-run"])
        self.assertEqual(rc2, 0)
        self.assertIn("nextest (slow tier):", out2.getvalue())

    def test_explicit_target_lists_match_workspace_metadata(self) -> None:
        raw = subprocess.check_output(
            ["cargo", "metadata", "--no-deps", "--format-version", "1"], cwd=ROOT, text=True
        )
        meta = json.loads(raw)
        pkgs = {p["name"]: p for p in meta["packages"]}

        ci_targets: set[str] = set()
        diff_pkgs: set[str] = set()
        loom_pkgs: set[str] = set()
        for name, pkg in pkgs.items():
            pkg_dir = Path(pkg["manifest_path"]).parent
            src_dir = pkg_dir / "src"
            if src_dir.is_dir():
                is_crate = pkg_dir.parent == ROOT / "crates"
                for p in src_dir.rglob("*.rs"):
                    text = p.read_text(encoding="utf-8", errors="ignore")
                    if "mod diff {" in text:
                        diff_pkgs.add(name)
                    if is_crate and "fn loom_" in text:
                        loom_pkgs.add(name)
            for target in pkg.get("targets", []):
                if "test" not in target.get("kind", []):
                    continue
                tname = target["name"]
                if tname in ("diff", "column_scan"):
                    diff_pkgs.add(name)
                elif name != "rizzdb-bench" and tname != "slow":
                    ci_targets.add(tname)

        self.assertEqual(set(mod.CI_NEXTEST_TARGETS), ci_targets)
        self.assertEqual(set(mod.DIFFERENTIAL_CRATES), diff_pkgs)
        self.assertTrue(
            loom_pkgs.issubset(set(mod.LOOM_CRATES)),
            f"crates with `fn loom_` missing from LOOM_CRATES: {loom_pkgs - set(mod.LOOM_CRATES)}",
        )

    def test_workflows_stay_aligned(self) -> None:
        import sys

        ci = (ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8")
        ci_norm = (
            ci.replace("\n          ", " ")
            .replace('RUSTDOCFLAGS="-D warnings" ', "")
            .replace("'", "")
        )
        for target in (*mod.CI_NEXTEST_TARGETS, *mod.BENCH_CI_EXTRA_TARGETS):
            self.assertIn(f"--test {target}", ci)
        self.assertNotIn("--exclude rizzdb-bench", ci)
        self.assertIn("--profile ci", ci)
        # Every pre-push command runs in push CI (local-only build/xtask batching steps map 1:1).
        local_only = {
            "fmt",
            "build xtask",
            "xtask check-disallowed",
            "xtask count-lines",
            "xtask health --check",
            "cargo test (shuttle --no-run)",
            "build runtime bins",
            "compat smoke",
        }
        for label, cmd, _ in mod.steps(pre_push=True, base_env={}):
            if label in local_only:
                continue
            normalized = ["python3" if c == sys.executable else c for c in cmd]
            self.assertIn(" ".join(normalized), ci_norm, label)
        for xtask_sub in ("check-disallowed", "count-lines", "health --check"):
            self.assertIn(f"cargo xtask {xtask_sub}", ci)
        self.assertIn(
            "cargo build -p rizzdb-bench --bin rizzdb-experiment --bin rizzdb-sqlbench", ci
        )
        self.assertIn("scripts/compat-smoke.py --require", ci)
        self.assertNotIn("nightly-smoke", ci)
        self.assertNotIn("--check-junit", ci)

        nightly = (ROOT / ".github/workflows/nightly.yml").read_text(encoding="utf-8")
        self.assertIn("build-artifacts:", nightly)
        self.assertIn("cargo nextest archive --workspace --cargo-profile release-checked", nightly)
        self.assertIn("--no-fail-fast", nightly)
        self.assertIn("scripts/check-closeout.py --differentials", nightly)
        self.assertIn(
            "scripts/check-closeout.py --lsm-tiny --archive-file target/release-checked-tests.tar.zst",
            nightly,
        )
        self.assertIn(
            "scripts/check-closeout.py --storage-column --archive-file target/release-checked-tests.tar.zst",
            nightly,
        )
        # Loom and per-crate checks stay aligned between check-closeout.py and nightly.yml.
        expected_loom_flags = " ".join(f"-p {pkg}" for pkg in mod.LOOM_CRATES)
        self.assertIn(f"cargo test {expected_loom_flags} --release --lib loom_", nightly)
        expected_per_crate = " ".join(mod.PER_CRATE_CHECKS)
        self.assertIn(f"for p in {expected_per_crate}; do", nightly)
        # Only `build-artifacts` builds `rizzdb-server` (in release-checked) in `nightly.yml`.
        self.assertEqual(
            nightly.count(
                "cargo build -p rizzdb-server --bin rizzdb-server --profile release-checked"
            ),
            1,
        )
        self.assertNotIn("target/debug/rizzdb-server", nightly)
        self.assertNotIn("macos-latest", nightly)
        macos_wf = (ROOT / ".github/workflows/macos-smoke.yml").read_text(encoding="utf-8")
        self.assertIn("runs-on: macos-latest", macos_wf)
        self.assertIn("cargo nextest run -p rizzdb-server -p rizzdb --profile ci", macos_wf)

        for path in [ROOT / ".config/nextest.toml", *(ROOT / ".github/workflows").glob("*.yml")]:
            text = path.read_text(encoding="utf-8")
            self.assertNotIn("Phase ", text, f"legacy phase comment in {path}")
            self.assertNotIn("decision log", text, f"legacy decision log comment in {path}")

        nextest_toml = (ROOT / ".config/nextest.toml").read_text(encoding="utf-8")
        self.assertGreaterEqual(
            nextest_toml.count("terminate-after"),
            4,
            "expected terminate-after on default, ci, resource override, and differentials",
        )

    def test_archive_file_mode_uses_direct_cargo_nextest(self) -> None:
        plan = mod.steps(lsm_tiny_only=True, archive_file="target/release-checked-tests.tar.zst")
        label, cmd, env = plan[0]
        self.assertEqual(label, "nextest (RIZZDB_LSM_TINY=1)")
        self.assertEqual(env, {"RIZZDB_LSM_TINY": "1"})
        self.assertEqual(
            cmd[:5],
            [
                "cargo-nextest",
                "nextest",
                "run",
                "--archive-file",
                "target/release-checked-tests.tar.zst",
            ],
        )
        self.assertIn("--workspace-remap", cmd)
        self.assertIn("--no-fail-fast", cmd)
        self.assertIn("-E", cmd)
        self.assertEqual(cmd[cmd.index("-E") + 1], "rdeps(rizzdb-store)")

    def test_storage_modes_default_to_nightly_profile(self) -> None:
        _, cmd, env = mod.steps(storage_column_only=True)[0]
        self.assertEqual(env, {"RIZZDB_STORAGE": "column"})
        self.assertEqual(cmd[cmd.index("--cargo-profile") + 1], "release-checked")
        _, cmd, _ = mod.steps(lsm_tiny_only=True, cargo_profile="dev")[0]
        self.assertEqual(cmd[cmd.index("--cargo-profile") + 1], "dev")

    def test_nextest_steps_unify_workspace_features_and_targets(self) -> None:
        import re

        def test_targets(cmd: list[str]) -> set[str]:
            return {cmd[i + 1] for i, a in enumerate(cmd[:-1]) if a == "--test"}

        # Every non-archive `cargo nextest run` in `--pre-push` and `--pre-nightly` must use
        # `--workspace` (never `-p`/`--exclude`) so Cargo keeps one unified feature graph.
        for mode_name, plan in (
            ("pre-push", mod.steps(pre_push=True, base_env={})),
            ("pre-nightly", mod.steps(pre_nightly=True)),
        ):
            nextest_steps = [
                (label, cmd)
                for label, cmd, _ in plan
                if cmd[:3] == ["cargo", "nextest", "run"] and "--archive-file" not in cmd
            ]
            self.assertTrue(nextest_steps, mode_name)
            for label, cmd in nextest_steps:
                self.assertIn("--workspace", cmd, f"{mode_name} {label} must use --workspace")
                for bad in ("-p", "--package", "--exclude"):
                    self.assertNotIn(
                        bad,
                        cmd,
                        f"{mode_name} {label} must not use {bad} (causes feature-unification rebuilds)",
                    )
            if mode_name == "pre-push":
                primary_label, primary_cmd = nextest_steps[0]
                primary_targets = test_targets(primary_cmd)
                for label, cmd in nextest_steps[1:]:
                    extra = test_targets(cmd) - primary_targets
                    self.assertEqual(
                        extra,
                        set(),
                        f"{label} builds targets {extra} not already built by {primary_label}",
                    )
                    for flag in ("--lib", "--bins"):
                        if flag in cmd:
                            self.assertIn(flag, primary_cmd, f"{label} uses {flag}")

        # Push CI `fast` job must uphold the exact same `--workspace` nextest invariant.
        ci = (ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8")
        fast_job = ci.split("\n  fast:\n", 1)[1].split("\n  cfg-checks:\n", 1)[0]
        fast_norm = fast_job.replace("\n          ", " ")
        ci_nextest_lines = re.findall(r"cargo nextest run[^\n]*", fast_norm)
        self.assertGreaterEqual(len(ci_nextest_lines), 5)
        for line in ci_nextest_lines:
            tokens = line.split()
            self.assertIn("--workspace", tokens, line)
            for bad in ("-p", "--package", "--exclude"):
                self.assertNotIn(bad, tokens, line)

    def test_pre_push_single_no_dev_build_and_compat_reuses_server_bin(self) -> None:
        for build_only in (False, True):
            plan = mod.steps(pre_push=True, build_only=build_only, base_env={})
            builds = [
                label
                for label, cmd, _ in plan
                if cmd[:2] == ["cargo", "build"] and label != "build xtask"
            ]
            self.assertEqual(
                len(builds),
                1,
                f"expected a single unified no-dev cargo build (build_only={build_only}), got {builds}",
            )
        for no_build in (False, True):
            by_label = {
                label: cmd
                for label, cmd, _ in mod.steps(pre_push=True, no_build=no_build, base_env={})
            }
            self.assertIn(
                "--server-bin",
                by_label["compat smoke"],
                f"compat smoke must reuse prebuilt rizzdb-server (no_build={no_build})",
            )

    def test_parallel_wave_safety_invariants_across_modes(self) -> None:
        def cargo_target_dir(cmd: list[str], env: dict[str, str]) -> str | None:
            if not cmd or cmd[0] != "cargo" or (len(cmd) > 1 and cmd[1] == "fmt"):
                return None
            if "CARGO_TARGET_DIR" in env:
                return env["CARGO_TARGET_DIR"]
            if "--manifest-path" in cmd:
                manifest = Path(cmd[cmd.index("--manifest-path") + 1])
                return str(manifest.parent / "target")
            return "target"

        plans = (
            ("pre-push", mod.steps(pre_push=True, base_env={})),
            ("pre-push --build-only", mod.steps(pre_push=True, build_only=True, base_env={})),
            ("pre-push --no-build", mod.steps(pre_push=True, no_build=True, base_env={})),
            ("full", mod.steps(base_env={})),
        )
        for mode_name, plan in plans:
            for wave, _ in mod.execution_waves(plan):
                if len(wave) <= 1:
                    continue
                target_dirs: list[tuple[str, str]] = []
                for _, (label, cmd, env) in wave:
                    # `[profile.ci]` enforces strict 1s/5s timeouts and must never share CPU.
                    if cmd[:2] == ["cargo", "nextest"] and "--profile" in cmd:
                        profile = cmd[cmd.index("--profile") + 1]
                        self.assertNotEqual(
                            profile, "ci", f"{mode_name}: {label} must not run in a parallel wave"
                        )
                    tdir = cargo_target_dir(cmd, env)
                    if tdir is not None:
                        target_dirs.append((label, tdir))
                seen: dict[str, str] = {}
                for label, tdir in target_dirs:
                    self.assertNotIn(
                        tdir,
                        seen,
                        f"{mode_name}: {label} and {seen.get(tdir)} contend on target dir {tdir}",
                    )
                    seen[tdir] = label

        # Every declared parallel group must match real consecutive steps in `--pre-push`.
        pre_push_plan = mod.steps(pre_push=True, base_env={})
        pre_push_labels = {label for label, _, _ in pre_push_plan}
        pre_push_wave_sets = [
            frozenset(s[0] for _, s in w) for w, _ in mod.execution_waves(pre_push_plan)
        ]
        for members, _ in mod.PARALLEL_GROUPS:
            self.assertTrue(
                members.issubset(pre_push_labels),
                f"stale PARALLEL_GROUPS labels: {members - pre_push_labels}",
            )
            self.assertIn(
                members,
                pre_push_wave_sets,
                f"PARALLEL_GROUPS entry {sorted(members)} is not consecutive in pre_push_steps()",
            )

    def test_ci_rust_cache_covers_every_checked_workspace(self) -> None:
        import re

        ci = (ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8")
        fast_job = ci.split("\n  fast:\n", 1)[1].split("\n  cfg-checks:\n", 1)[0]
        checked_dirs = {
            str(Path(m).parent)
            for m in re.findall(r"--manifest-path\s+([^\s]+Cargo\.toml)", fast_job)
        }
        cache_match = re.search(
            r"Swatinem/rust-cache@[^\n]+\n\s+with:\n\s+workspaces:\s*\|\n((?:\s+[^\n]+\n)+)",
            fast_job,
        )
        self.assertIsNotNone(cache_match, "ci.yml fast job rust-cache must declare workspaces:")
        assert cache_match is not None
        cached = {line.strip() for line in cache_match.group(1).splitlines() if line.strip()}
        self.assertIn(".", cached)
        for ws in sorted(checked_dirs):
            self.assertIn(
                ws, cached, f"checked workspace {ws!r} missing from rust-cache workspaces"
            )

    def test_changed_cli_validation_and_dry_run(self) -> None:
        for bad_argv in (
            ["--changed", "--dry-run"],
            ["--since", "HEAD", "--dry-run"],
            ["--pre-nightly", "--changed", "--dry-run"],
            ["--pre-push", "--since", "nonexistent-ref-for-test-9999", "--dry-run"],
        ):
            err = io.StringIO()
            with contextlib.redirect_stderr(err), self.assertRaises(SystemExit) as cm:
                mod.main(bad_argv)
            self.assertEqual(cm.exception.code, 2, bad_argv)

        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            rc = mod.main(["--pre-push", "--changed", "--dry-run"])
        self.assertEqual(rc, 0)
        self.assertIn("changed-scope", out.getvalue())

    def test_changed_scoping_across_change_classes(self) -> None:
        cs = mod.closeout_scope
        graph = cs.load_workspace_graph(ROOT)
        full_plan = mod.steps(pre_push=True, base_env={})

        def scoped_for(
            files: list[str] | None, *, build_only: bool = False, no_build: bool = False
        ) -> tuple[list[tuple[str, list[str], dict[str, str]]], object]:
            base = mod.steps(pre_push=True, build_only=build_only, no_build=no_build, base_env={})
            plan, scope, err = cs.scope_pre_push_plan(
                base,
                root=ROOT,
                loom_crates=mod.LOOM_CRATES,
                no_std_crates=mod.NO_STD_CRATES,
                kani_crates=mod.KANI_CRATES,
                changed_files=files,
                graph=graph,
            )
            self.assertIsNone(err)
            # Invariant: every `cargo nextest run` step keeps `--workspace` (never `-p`/`--exclude`).
            for label, cmd, _ in plan:
                if cmd[:3] == ["cargo", "nextest", "run"]:
                    self.assertIn("--workspace", cmd, label)
                    for bad in ("-p", "--package", "--exclude"):
                        self.assertNotIn(bad, cmd, label)
            return plan, scope

        # 1. Pure non-doc / non-Rust file (e.g. LICENSE): no push checks.
        plan, _ = scoped_for(["LICENSE-MIT"])
        self.assertEqual([label for label, _, _ in plan], [])

        # 2. Docs / README: xtask only (no Rust build/clippy/nextest).
        for doc in ("README.md", "docs/internals/testing.md", "docs/adr/README.md"):
            plan, _ = scoped_for([doc])
            self.assertEqual(
                [label for label, _, _ in plan],
                [
                    "build xtask",
                    "xtask check-disallowed",
                    "xtask count-lines",
                    "xtask health --check",
                ],
            )

        # 3. `include_str!` user doc: triggers rizzdb-server tests + xtask, skips compat/loom/shuttle.
        plan, _ = scoped_for(["docs/user/reference/postgresql-compatibility.md"])
        labels = [label for label, _, _ in plan]
        self.assertIn("nextest (ci)", labels)
        self.assertIn("xtask check-disallowed", labels)
        self.assertNotIn("compat smoke", labels)
        self.assertNotIn("cargo check (loom)", labels)
        ci_cmd = {lbl: cmd for lbl, cmd, _ in plan}["nextest (ci)"]
        self.assertEqual(ci_cmd[ci_cmd.index("-E") + 1], "package(rizzdb-server)")

        # 4. Script edits: closeout script vs compat-smoke script vs bench-smoke script.
        plan, _ = scoped_for(["scripts/check-closeout.py"])
        self.assertEqual([lbl for lbl, _, _ in plan], ["check-closeout tests"])
        plan, _ = scoped_for(["scripts/compat-smoke.py"])
        self.assertEqual([lbl for lbl, _, _ in plan], ["build runtime bins", "compat smoke"])
        plan, _ = scoped_for(["scripts/bench-smoke.py"])
        self.assertEqual(
            [lbl for lbl, _, _ in plan],
            ["build runtime bins", "bench-smoke (quick)"],
        )

        # 5. Server lib edit: lib=[rizzdb-server], test=[rizzdb-demo-shop, rizzdb-server]
        # (demo-shop only dev-depends on rizzdb-server); skips loom/shuttle/no_std/bench/demo-shop release.
        plan, scope = scoped_for(["crates/rizzdb-server/src/session.rs"])
        labels = [lbl for lbl, _, _ in plan]
        by_label = {lbl: cmd for lbl, cmd, _ in plan}
        self.assertEqual(scope.lib_affected, frozenset({"rizzdb-server"}))
        self.assertEqual(scope.test_affected, frozenset({"rizzdb-server", "rizzdb-demo-shop"}))
        self.assertIn("compat smoke", labels)
        self.assertIn("build runtime bins", labels)
        self.assertIn("cargo check (kani)", labels)
        self.assertEqual(by_label["cargo check (kani)"][-2:], ["--crates", "rizzdb-server"])
        for skipped in (
            "cargo check (release demo-shop)",
            "cargo check (no_std)",
            "cargo check (loom)",
            "cargo test (shuttle --no-run)",
            "cargo test (shuttle)",
            "nextest (sql::spill column)",
            "nextest (rizzdb-bench fast)",
            "nextest (rizzdb-bench drift smoke)",
            "bench-smoke (quick)",
        ):
            self.assertNotIn(skipped, labels)
        self.assertEqual(
            by_label["nextest (ci)"][by_label["nextest (ci)"].index("-E") + 1],
            "package(rizzdb-demo-shop) | package(rizzdb-server)",
        )
        self.assertIn("-p", by_label["rustdoc (all features)"])
        self.assertNotIn("--workspace", by_label["rustdoc (all features)"])

        # 5b. `rizzdb` lib edit propagates normal-dep to demo-shop, server, and bench.
        plan, scope = scoped_for(["crates/rizzdb/src/lib.rs"])
        self.assertIn("rizzdb-demo-shop", scope.lib_affected)
        self.assertIn("cargo check (release demo-shop)", [lbl for lbl, _, _ in plan])

        # 6. Integration test edit in rizzdb-query: lib_affected empty; skips lib/bins, rustdoc, smokes.
        plan, scope = scoped_for(["crates/rizzdb-query/tests/fast/sqllogictest.rs"])
        labels = [lbl for lbl, _, _ in plan]
        self.assertEqual(scope.lib_affected, frozenset())
        self.assertEqual(scope.test_affected, frozenset({"rizzdb-query"}))
        self.assertIn("clippy (all targets)", labels)
        self.assertIn("nextest (ci)", labels)
        self.assertIn("nextest (sql::spill column)", labels)
        for skipped in (
            "clippy (lib/bins)",
            "rustdoc (all features)",
            "cargo check (release demo-shop)",
            "cargo check (loom)",
            "cargo check (kani)",
            "cargo test (shuttle)",
            "build runtime bins",
            "bench-smoke (quick)",
            "compat smoke",
        ):
            self.assertNotIn(skipped, labels)

        # 7. Bench-only edit: skips nextest (ci) and compat smoke, runs bench fast + smokes.
        plan, _ = scoped_for(["crates/rizzdb-bench/src/main.rs"])
        labels = [lbl for lbl, _, _ in plan]
        self.assertNotIn("nextest (ci)", labels)
        self.assertNotIn("compat smoke", labels)
        self.assertIn("nextest (rizzdb-bench fast)", labels)
        self.assertIn("nextest (rizzdb-bench WideRows smoke)", labels)
        self.assertIn("nextest (rizzdb-bench drift smoke)", labels)
        self.assertIn("bench-smoke (quick)", labels)

        # 8. SQL lib edit: scopes no_std to rizzdb-sql, skips loom/shuttle.
        plan, _ = scoped_for(["crates/rizzdb-sql/src/parser.rs"])
        by_label = {lbl: cmd for lbl, cmd, _ in plan}
        self.assertIn("cargo check (no_std)", by_label)
        self.assertIn("rizzdb-sql", by_label["cargo check (no_std)"])
        self.assertNotIn("rizzdb-wire", by_label["cargo check (no_std)"])
        self.assertNotIn("cargo check (loom)", by_label)

        # 9. Dev-dep crate (`tests/model`): triggers loom/shuttle/bench, skips server compat smoke.
        plan, scope = scoped_for(["tests/model/src/lib.rs"])
        labels = [lbl for lbl, _, _ in plan]
        self.assertIn("cargo check (loom)", labels)
        self.assertIn("cargo test (shuttle)", labels)
        self.assertIn("bench-smoke (quick)", labels)
        self.assertNotIn("compat smoke", labels)
        self.assertNotIn("rizzdb-server", scope.lib_affected)

        # 10. Fixtures and shared txn test helper propagate to their test consumers.
        _, fix_scope = scoped_for(["tests/fixtures/wal.bin"])
        self.assertEqual(fix_scope.test_affected, frozenset({"rizzdb-log", "rizzdb-txn"}))
        _, common_scope = scoped_for(["crates/rizzdb-txn/tests/common/mod.rs"])
        self.assertEqual(common_scope.test_affected, frozenset({"rizzdb-txn", "rizzdb-query"}))

        # 11. Build-split compatibility (`--build-only` / `--no-build`).
        b_plan, _ = scoped_for(["crates/rizzdb-query/tests/fast/foo.rs"], build_only=True)
        self.assertIn("nextest (ci --no-run)", [lbl for lbl, _, _ in b_plan])
        self.assertNotIn("build runtime bins", [lbl for lbl, _, _ in b_plan])
        r_plan, _ = scoped_for(["crates/rizzdb-query/tests/fast/foo.rs"], no_build=True)
        self.assertEqual(
            [lbl for lbl, _, _ in r_plan], ["nextest (ci)", "nextest (sql::spill column)"]
        )

        # 12. Root config files fall back to exact unmodified full `--pre-push`.
        for root_cfg in ("Cargo.toml", "Cargo.lock", ".cargo/config.toml", ".config/nextest.toml"):
            plan, scope = scoped_for([root_cfg])
            self.assertIsNotNone(scope.fallback_reason, root_cfg)
            self.assertEqual(plan, full_plan, root_cfg)

    def test_kani_crates_stay_aligned_and_slow_fast_tier_warning(self) -> None:
        import tempfile

        kani_spec = importlib.util.spec_from_file_location(
            "check_kani_align", ROOT / "scripts/check-kani.py"
        )
        assert kani_spec is not None and kani_spec.loader is not None
        kani_mod = importlib.util.module_from_spec(kani_spec)
        kani_spec.loader.exec_module(kani_mod)
        self.assertEqual(mod.KANI_CRATES, tuple(name for name, _ in kani_mod.SUITES))

        with tempfile.TemporaryDirectory() as tmp:
            junit = Path(tmp) / "junit.xml"
            junit.write_text(
                "<testsuites><testsuite>"
                '<testcase classname="rizzdb-txn::fast" name="quick_test" time="0.25"/>'
                '<testcase classname="rizzdb-txn::fast" name="slow_unrelaxed" time="1.45"/>'
                '<testcase classname="rizzdb-txn::fast" name="real_fs_durability::ok" time="2.20"/>'
                '<testcase classname="rizzdb-server::suite" name="pgwire_ok" time="3.10"/>'
                "</testsuite></testsuites>",
                encoding="utf-8",
            )
            err = io.StringIO()
            with contextlib.redirect_stderr(err):
                slow = mod.warn_slow_fast_tier_tests(junit, threshold_s=1.0)
            self.assertEqual(slow, [(1.45, "rizzdb-txn::fast", "slow_unrelaxed")])
            self.assertIn("slow_unrelaxed", err.getvalue())
            self.assertNotIn("real_fs_durability", err.getvalue())
            self.assertNotIn("pgwire_ok", err.getvalue())


if __name__ == "__main__":
    unittest.main()
