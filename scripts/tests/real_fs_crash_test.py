"""Unit tests for scripts/real-fs-crash.py."""

from __future__ import annotations

import importlib.util
import sys
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
MODULE_PATH = REPO_ROOT / "scripts" / "real-fs-crash.py"


def load_real_fs_crash():
    spec = importlib.util.spec_from_file_location("real_fs_crash", MODULE_PATH)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules["real_fs_crash"] = mod
    spec.loader.exec_module(mod)
    return mod


class RealFsCrashTest(unittest.TestCase):
    def test_parse_args_defaults_and_lazyfs_requirement(self) -> None:
        mod = load_real_fs_crash()
        args = mod.parse_args(["--cycles", "10", "--storage", "column", "--json"])
        self.assertEqual(args.mode, "kill9")
        self.assertEqual(args.cycles, 10)
        self.assertEqual(args.storage, "column")
        self.assertEqual(args.write_set_spill_bytes, 8192)
        self.assertTrue(args.json)

        args2 = mod.parse_args(["--write-set-spill-bytes", "0"])
        self.assertEqual(args2.write_set_spill_bytes, 0)

        with self.assertRaises(SystemExit):
            mod.parse_args(["--write-set-spill-bytes", "512"])

        with self.assertRaises(SystemExit):
            mod.parse_args(["--mode", "lazyfs"])

    def test_write_lazyfs_config_and_sql_escape(self) -> None:
        mod = load_real_fs_crash()
        self.assertEqual(mod.sql_escape("a'b''c"), "a''b''''c")
        with tempfile.TemporaryDirectory() as tmp:
            cfg = Path(tmp) / "lazyfs.toml"
            fifo = Path(tmp) / "fault.fifo"
            mod.write_lazyfs_config(cfg, fifo)
            text = cfg.read_text(encoding="utf-8")
            self.assertIn(f'fifo_path = "{fifo}"', text)
            self.assertIn("[faults]", text)


if __name__ == "__main__":
    unittest.main()
