"""Unit tests for scripts/fuzz-smoke.py."""

from __future__ import annotations

import importlib.util
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
MODULE_PATH = REPO_ROOT / "scripts" / "fuzz-smoke.py"


def load_fuzz_smoke():
    spec = importlib.util.spec_from_file_location("fuzz_smoke", MODULE_PATH)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class FuzzSmokeTest(unittest.TestCase):
    def test_repo_fuzz_layout_is_valid(self) -> None:
        mod = load_fuzz_smoke()
        mod.validate_layout(REPO_ROOT)
        gated = {name for name, _, _ in mod.COVERAGE_GATES}
        self.assertEqual(gated, set(mod.EXPECTED_TARGETS))

    def test_validate_layout_rejects_empty_corpus(self) -> None:
        mod = load_fuzz_smoke()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "fuzz" / "fuzz_targets").mkdir(parents=True)
            bins_toml = ['[package]\nname = "t"\nversion = "0.0.0"\n']
            for t in mod.EXPECTED_TARGETS:
                bins_toml.append(f'[[bin]]\nname = "{t}"\npath = "fuzz_targets/{t}.rs"\n')
                (root / "fuzz" / "fuzz_targets" / f"{t}.rs").write_text(
                    "// stub\n", encoding="utf-8"
                )
                (root / "fuzz" / "corpus" / t).mkdir(parents=True)
            (root / "fuzz" / "Cargo.toml").write_text("\n".join(bins_toml), encoding="utf-8")

            with self.assertRaisesRegex(RuntimeError, "seed corpus directory is empty"):
                mod.validate_layout(root)

    def test_build_commands_and_env(self) -> None:
        mod = load_fuzz_smoke()
        cmds = mod.build_commands(skip_cargo_fuzz_check=False)
        self.assertEqual(
            cmds[0], ["cargo", "check", "--manifest-path", "fuzz/Cargo.toml", "--bins"]
        )
        self.assertEqual(len(cmds), 1 + len(mod.TARGET_SUITES))
        env = mod.build_env({}, seconds_per_target=3, seed="0x1234")
        self.assertEqual(env["RIZZDB_FUZZ_SMOKE_SECS"], "3")
        self.assertEqual(env["RIZZDB_SEED"], "0x1234")

    def test_evaluate_coverage_gates_passes_and_catches_shallow_corpus(self) -> None:
        mod = load_fuzz_smoke()
        sample = {
            "data": [
                {
                    "files": [
                        {
                            "filename": "/repo/crates/rizzdb-sql/src/parser.rs",
                            "summary": {"lines": {"covered": 520, "count": 900}},
                        },
                        {
                            "filename": "/repo/crates/rizzdb-log/src/blob.rs",
                            "summary": {"lines": {"covered": 12, "count": 200}},
                        },
                    ]
                }
            ]
        }
        gates = (
            ("sql_frontend", ("crates/rizzdb-sql/src/",), 400),
            ("blob_decoder", ("crates/rizzdb-log/src/blob.rs",), 40),
        )
        report, failures = mod.evaluate_coverage_gates(sample, gates)
        self.assertEqual(report[0], ("sql_frontend", 520, 900, 400))
        self.assertEqual(report[1], ("blob_decoder", 12, 200, 40))
        self.assertEqual(len(failures), 1)
        self.assertIn("blob_decoder: covered 12/200 lines < required floor 40", failures[0])

    def test_parse_args_supports_coverage_flags(self) -> None:
        mod = load_fuzz_smoke()
        args = mod.parse_args(["--seconds-per-target", "2", "--check-coverage"])
        self.assertTrue(args.check_coverage)
        self.assertFalse(args.coverage_only)
        args2 = mod.parse_args(["--coverage-only"])
        self.assertTrue(args2.coverage_only)


if __name__ == "__main__":
    unittest.main()
