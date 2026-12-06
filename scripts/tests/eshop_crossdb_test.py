#!/usr/bin/env python3
"""Unit tests for scripts/bench/eshop_crossdb.py."""

from __future__ import annotations

import sqlite3
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "bench"))
import eshop_crossdb as bench


class EshopCrossDbTest(unittest.TestCase):
    def test_percentile_nearest_rank(self) -> None:
        vals = [1.0, 2.0, 3.0, 4.0, 5.0]
        self.assertEqual(bench.percentile(vals, 50.0), 3.0)
        self.assertEqual(bench.percentile(vals, 99.0), 5.0)
        self.assertEqual(bench.percentile([], 50.0), 0.0)

    def test_sqlite_end_to_end_and_deterministic_fingerprint(self) -> None:
        fps = []
        for _ in range(2):
            conn = sqlite3.connect(":memory:", isolation_level=None)
            client = bench.EngineClient("sqlite", conn, "sqlite")
            bench.create_schema(client)
            counters = bench.seed_eshop(client, n_products=40, n_users=25, n_orders=60, seed=42)
            bench.create_indexes(client)
            fps.append(bench.compute_fingerprint(client))
            summary = bench.run_workload(client, 40, 25, counters, ops_per_scenario=12, seed=101)
            self.assertEqual(len(summary), 7)
            for sc, stats in summary.items():
                self.assertGreater(stats["ops"], 0, sc)
                self.assertGreaterEqual(stats["p99_ms"], stats["p50_ms"], sc)
            client.close()
        self.assertEqual(fps[0], fps[1])


if __name__ == "__main__":
    unittest.main()
