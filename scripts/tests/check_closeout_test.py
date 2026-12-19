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
        self.assertLessEqual(line_count, 550, f"check-closeout.py grew to {line_count} lines")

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
                "records check",
                "xtask check-disallowed",
                "xtask count-lines",
                "clippy (all targets)",
                "clippy (lib/bins)",
                "rustdoc (all features)",
                "cargo check (experimental)",
                "cargo check (loom)",
                "cargo test (shuttle)",
                "nextest (ci)",
                "cargo test (rizzdb-bench --no-run)",
                "nextest (rizzdb-bench fast)",
                "compat smoke",
            ],
        )
        by_label = {label: (cmd, env) for label, cmd, env in plan}
        cmd, env = by_label["nextest (ci)"]
        self.assertEqual(cmd, mod.ci_nextest_cmd())
        self.assertEqual(env, {"PROPTEST_CASES": "32", "RIZZDB_SEED_CAP": "1"})
        for skipped in ("diff", "slow", "column_scan"):
            self.assertNotIn(skipped, cmd)
        cmd, env = by_label["cargo check (loom)"]
        self.assertEqual(env["RUSTFLAGS"], "--cfg loom -D warnings")
        for pkg in mod.LOOM_CRATES:
            self.assertIn(pkg, cmd)
        self.assertEqual(
            by_label["cargo test (shuttle)"][1]["RUSTFLAGS"], "--cfg shuttle -D warnings"
        )
        self.assertEqual(
            by_label["cargo test (rizzdb-bench --no-run)"][0],
            ["cargo", "test", "-p", "rizzdb-bench", "--no-run"],
        )
        bench_fast = by_label["nextest (rizzdb-bench fast)"][0]
        self.assertIn("--ignore-default-filter", bench_fast)
        self.assertIn("--test", bench_fast)
        self.assertIn("fast", bench_fast)

    def test_caller_sampling_env_is_preserved(self) -> None:
        env = mod.ci_nextest_env({"PROPTEST_CASES": "256"})
        self.assertEqual(env, {"RIZZDB_SEED_CAP": "1"})
        self.assertEqual(mod.ci_nextest_env({"PROPTEST_CASES": "8", "RIZZDB_SEED_CAP": "4"}), {})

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

        full_labels = [label for label, _, _ in mod.steps()]
        for required in (
            "fmt",
            "records check",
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

    def test_dry_run_exits_zero(self) -> None:
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            rc = mod.main(["--pre-push", "--dry-run"])
        self.assertEqual(rc, 0)
        self.assertIn("nextest (ci):", out.getvalue())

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
        ci = (ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8")
        for target in mod.CI_NEXTEST_TARGETS:
            self.assertIn(f"--test {target}", ci)
        self.assertIn("--exclude rizzdb-bench", ci)
        self.assertIn("--profile ci", ci)
        # Every pre-push command runs in push CI.
        for label, cmd, _ in mod.steps(pre_push=True, base_env={}):
            if label in ("fmt", "records check", "xtask check-disallowed", "compat smoke"):
                continue
            self.assertIn(
                " ".join(cmd),
                ci.replace("\n          ", " ").replace('RUSTDOCFLAGS="-D warnings" ', ""),
                label,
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
        # Only `build-artifacts` builds `rizzdb-server` in `nightly.yml`.
        self.assertEqual(nightly.count("cargo build -p rizzdb-server --bin rizzdb-server"), 1)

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


if __name__ == "__main__":
    unittest.main()
