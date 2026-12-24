#!/usr/bin/env python3
"""Unit tests for scripts/bench/catalog_bench.py."""

from __future__ import annotations

import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "bench"))
import catalog_bench


class CatalogBenchTests(unittest.TestCase):
    def test_generate_dataset_deterministic(self) -> None:
        with tempfile.TemporaryDirectory() as tmp1, tempfile.TemporaryDirectory() as tmp2:
            d1, d2 = Path(tmp1), Path(tmp2)
            r1 = catalog_bench.generate_dataset(d1, rows=200, seed=46)
            r2 = catalog_bench.generate_dataset(d2, rows=200, seed=46)
            self.assertEqual(r1["rows"], 200)
            self.assertEqual(r1["line_records"], r2["line_records"])
            self.assertEqual(
                (d1 / "entries.tsv").read_bytes(),
                (d2 / "entries.tsv").read_bytes(),
            )
            self.assertEqual(
                (d1 / "line_records.tsv").read_bytes(),
                (d2 / "line_records.tsv").read_bytes(),
            )
            first = (d1 / "entries.tsv").read_text(encoding="utf-8").splitlines()[0].split("\t")
            self.assertEqual(len(first), 13)
            attrs = json.loads(first[9])
            self.assertIn("k0", attrs)
            self.assertIn("b0", attrs)

    def test_sql_translations_and_digest(self) -> None:
        sql = "SELECT attrs->>'k0' FROM entries WHERE fts_match('alpha') AND group_id = 1"
        pg_sql = catalog_bench.translate_sql_pg(sql)
        self.assertIn("fts_vec @@ plainto_tsquery('simple', 'alpha')", pg_sql)
        self.assertIsNone(catalog_bench.translate_sql_duckdb(sql))
        duck_sql = catalog_bench.translate_sql_duckdb(
            "SELECT attrs->>'k0' AS v, COUNT(*) FROM entries GROUP BY attrs->>'k0'"
        )
        self.assertEqual(
            duck_sql,
            "SELECT json_extract_string(attrs, '$.k0') AS v, COUNT(*) FROM entries GROUP BY json_extract_string(attrs, '$.k0')",
        )
        self.assertEqual(
            catalog_bench.rows_digest([["t", "42", "1.0"]]),
            catalog_bench.rows_digest([[True, 42, 1]]),
        )

    def test_markdown_report_parity(self) -> None:
        report = {
            "dataset": {"rows": 1000, "line_records": 125},
            "engines": {
                "rizzdb-column": {
                    "load": {
                        "load_s": 0.1,
                        "total_s": 0.3,
                        "peak_rss_kb": 10240,
                        "per_index_s": [["CREATE INDEX idx_fts ON entries USING FULLTEXT", 0.18]],
                    },
                    "disk_bytes": 1048576,
                    "queries": {
                        "q1": {"p50_ms": 1.2, "digest": "abcdef0123456789"},
                    },
                },
                "postgres": {
                    "load": {"load_s": 0.2, "index_s": 0.2, "total_s": 0.4},
                    "disk_bytes": 2097152,
                    "queries": {
                        "q1": {"p50_ms": 2.4, "digest": "abcdef0123456789"},
                    },
                },
            },
        }
        md = catalog_bench.format_markdown_report(report)
        self.assertIn("OK (abcdef01)", md)
        self.assertIn("`q1`", md)
        self.assertIn("## Index Build Breakdown (s)", md)
        self.assertIn("CREATE INDEX idx_fts ON entries USING FULLTEXT", md)


if __name__ == "__main__":
    unittest.main()
