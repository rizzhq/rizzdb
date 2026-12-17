#!/usr/bin/env python3
"""Unit tests for scripts/bench/standing_table.py."""

from __future__ import annotations

import importlib.util
import json
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts" / "bench" / "standing_table.py"


def load_mod():
    spec = importlib.util.spec_from_file_location("standing_table", SCRIPT)
    mod = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = mod
    spec.loader.exec_module(mod)
    return mod


st = load_mod()


class StandingTableTests(unittest.TestCase):
    def test_parse_duckdb_six_rounds_discards_first_and_takes_median_of_five(self):
        # 6 rounds of (Q1, Q2, Q3): round 1 is huge outlier and must be discarded.
        rounds = [
            (9.000, 8.000, 7.000),  # discarded
            (0.010, 0.050, 0.020),
            (0.030, 0.070, 0.040),
            (0.020, 0.060, 0.030),
            (0.050, 0.090, 0.060),
            (0.040, 0.080, 0.050),
        ]
        lines = []
        for q1, q2, q3 in rounds:
            for v in (q1, q2, q3):
                lines.append(f"Run Time (s): real {v:.3f} user 0.001 sys 0.000")
        parsed, medians = st.parse_duckdb_six_rounds("\n".join(lines) + "\n")
        self.assertEqual(len(parsed["q1"]), 6)
        self.assertAlmostEqual(medians["q1"], 30.0)
        self.assertAlmostEqual(medians["q2"], 70.0)
        self.assertAlmostEqual(medians["q3"], 40.0)

        with self.assertRaises(RuntimeError):
            st.parse_duckdb_six_rounds("Run Time (s): real 0.010\n")

    def test_du_helpers_separate_wal_from_non_wal(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            rz = root / "rz"
            rz.mkdir()
            (rz / "run-001.sst").write_bytes(b"a" * 1000)
            (rz / "wal.000001").write_bytes(b"b" * 400)
            tot, non_wal = st.du_rizzdb(rz)
            self.assertGreaterEqual(tot, 1400)
            self.assertEqual(tot - non_wal, 400)

            pg = root / "pg"
            (pg / "pg_wal").mkdir(parents=True)
            (pg / "base.dat").write_bytes(b"x" * 2000)
            (pg / "pg_wal" / "0001").write_bytes(b"y" * 500)
            pg_tot, pg_non_wal = st.du_postgres(pg)
            self.assertGreater(pg_tot, pg_non_wal)
            self.assertGreaterEqual(pg_tot - pg_non_wal, 500)

            sq = root / "sq"
            sq.mkdir()
            (sq / "accounts.db").write_bytes(b"z" * 3000)
            (sq / "accounts.db-wal").write_bytes(b"w" * 700)
            (sq / "accounts.db-shm").write_bytes(b"s" * 100)
            sq_tot, sq_non_wal = st.du_sqlite(sq)
            self.assertEqual(sq_tot - sq_non_wal, 800)

    def test_summarize_dir_formats_medians_ratios_and_wall_times(self):
        with tempfile.TemporaryDirectory() as td:
            out = Path(td)
            for i, (rz_t, pg_t, sq_t) in enumerate(
                ((1000.0, 500.0, 2000.0), (1200.0, 600.0, 2400.0), (1100.0, 550.0, 2200.0)), start=1
            ):
                for name, tps, total_b, non_wal_b in (
                    (f"standing-oltp-pg-rizzdb-s{i}.json", rz_t, 200 << 20, 150 << 20),
                    (f"standing-oltp-pg-postgres-s{i}.json", pg_t, 250 << 20, 180 << 20),
                    (f"standing-oltp-sqlite-rizzdb-s{i}.json", rz_t, 190 << 20, 140 << 20),
                    (f"standing-oltp-sqlite-sqlite-s{i}.json", sq_t, 170 << 20, 160 << 20),
                ):
                    (out / name).write_text(
                        json.dumps(
                            {
                                "tx_per_sec": tps,
                                "pooled": {
                                    "p50_us": 100.0 + i,
                                    "p99_us": 500.0 + i,
                                    "p999_us": 900.0 + i,
                                },
                                "du_total_bytes": total_b,
                                "du_non_wal_bytes": non_wal_b,
                            }
                        ),
                        encoding="utf-8",
                    )
                (out / f"standing-analytics-rizzdb-r{i}.json").write_text(
                    json.dumps(
                        {
                            "median_ms": {"q1": 10.0 + i, "q2": 20.0 + i, "q3": 30.0 + i},
                            "du_total_bytes": 400 << 20,
                            "du_non_wal_bytes": 380 << 20,
                        }
                    ),
                    encoding="utf-8",
                )
                (out / f"standing-analytics-duckdb-current-r{i}.json").write_text(
                    json.dumps(
                        {
                            "default_threads": {"median_ms": {"q1": 5.0, "q2": 10.0, "q3": 15.0}},
                            "one_thread": {"median_ms": {"q1": 10.0, "q2": 20.0, "q3": 30.0}},
                            "du_total_bytes": 300 << 20,
                        }
                    ),
                    encoding="utf-8",
                )
                (out / f"standing-analytics-duckdb-113-r{i}.json").write_text(
                    json.dumps(
                        {
                            "one_thread": {"median_ms": {"q1": 12.0, "q2": 24.0, "q3": 36.0}},
                        }
                    ),
                    encoding="utf-8",
                )
            (out / "standing-setup.time").write_text(
                "\tUser time (seconds): 12.50\n\tSystem time (seconds): 3.20\n"
                "\tMaximum resident set size (kbytes): 262144\nwall_seconds: 95\n",
                encoding="utf-8",
            )
            md = st.summarize_dir(out)
            self.assertIn("1. OLTP (4 threads) vs PostgreSQL", md)
            self.assertIn("ratio 2.00x", md)
            self.assertIn("2. Embedded (1 thread) vs SQLite", md)
            self.assertIn("ratio 0.50x", md)
            self.assertIn("3. Analytics (10M order_lines) vs DuckDB", md)
            self.assertIn("| `standing-setup` | 95 | 12.50s / 3.20s | 256 MiB |", md)


if __name__ == "__main__":
    unittest.main()
