#!/usr/bin/env python3
"""Unit tests for `scripts/lib/harness.py`."""

from __future__ import annotations

import socket
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts"))
from lib import harness


class HarnessTests(unittest.TestCase):
    def test_free_port_and_wait_port(self) -> None:
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as srv:
            srv.bind(("127.0.0.1", 0))
            srv.listen(1)
            port = int(srv.getsockname()[1])
            self.assertTrue(harness.port_open(port))
            harness.wait_port("127.0.0.1", port, timeout_s=1.0)

        unused = harness.free_port()
        self.assertGreater(unused, 0)
        self.assertFalse(harness.port_open(unused))

    def test_wait_port_fails_fast_on_exited_process(self) -> None:
        proc = subprocess.Popen([sys.executable, "-c", "import sys; sys.exit(7)"])
        proc.wait()
        with self.assertRaisesRegex(RuntimeError, "exited prematurely with status 7"):
            harness.wait_port("127.0.0.1", harness.free_port(), timeout_s=5.0, proc=proc)

    def test_default_server_bin_prefers_debug_then_release(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self.assertEqual(harness.default_server_bin(root), root / "target/debug/rizzdb-server")
            rel = root / "target/release/rizzdb-server"
            rel.parent.mkdir(parents=True)
            rel.write_text("", encoding="utf-8")
            self.assertEqual(harness.default_server_bin(root), rel)
            dbg = root / "target/debug/rizzdb-server"
            dbg.parent.mkdir(parents=True)
            dbg.write_text("", encoding="utf-8")
            self.assertEqual(harness.default_server_bin(root), dbg)

    def test_find_pg_bin_explicit_validation(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            d = Path(tmp)
            with self.assertRaises(RuntimeError):
                harness.find_pg_bin(d)
            (d / "initdb").write_text("", encoding="utf-8")
            (d / "postgres").write_text("", encoding="utf-8")
            self.assertEqual(harness.find_pg_bin(d), d)


if __name__ == "__main__":
    unittest.main()
