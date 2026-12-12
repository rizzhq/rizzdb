#!/usr/bin/env python3
"""Unit tests for scripts/bench/pg_extensions_bench.py (ISS-4v9c)."""

from __future__ import annotations

import sqlite3
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "bench"))
import pg_extensions_bench as bench


class _FakeTransientError(Exception):
    pass


class _FakeFatalError(RuntimeError):
    pass


class PgExtensionsBenchTest(unittest.TestCase):
    def test_exhausted_checkout_retries_excluded_from_confirmed_commits(self) -> None:
        calls = [0]

        def always_fail() -> bench.CheckoutDelta:
            calls[0] += 1
            raise _FakeTransientError("serialization conflict")

        ticks = iter([10.0, 10.05])
        committed, elapsed, retries, delta, exhausted, fatal = (
            bench.execute_checkout_with_retries(
                always_fail,
                max_attempts=5,
                retry_sleep_s=0.0,
                retryable_errors=(_FakeTransientError,),
                clock=lambda: next(ticks),
                sleep_fn=lambda _s: None,
            )
        )
        self.assertFalse(committed)
        self.assertIsNone(elapsed)
        self.assertIsNone(delta)
        self.assertEqual(calls[0], 5)
        self.assertEqual(retries, 5)
        self.assertTrue(exhausted)
        self.assertFalse(fatal)

        # Verify summary excludes exhausted attempts from confirmed_commits & wall_tx_sec
        summary = bench.summarize_concurrent_checkout(
            confirmed_latencies_ms=[12.0, 18.0],
            wall_s=2.0,
            attempted=5,
            total_retries=15,
            exhausted_retries=3,
            errors=0,
        )
        self.assertEqual(summary["n"], 2)
        self.assertEqual(summary["confirmed_commits"], 2)
        self.assertEqual(summary["attempted"], 5)
        self.assertEqual(summary["failed_tx"], 3)
        self.assertEqual(summary["exhausted_retries"], 3)
        self.assertEqual(summary["wall_tx_sec"], 1.0)

    def test_checkout_retries_then_commits_records_once(self) -> None:
        attempts = [0]
        expected_delta = bench.CheckoutDelta(
            pid=7, stock_delta=-2, oid=101, total_cents=2000, items_count=2, line_total_sum=2000
        )

        def flaky_then_ok() -> bench.CheckoutDelta:
            attempts[0] += 1
            if attempts[0] < 3:
                raise _FakeTransientError("retry")
            return expected_delta

        ticks = iter([1.0, 1.025])
        committed, elapsed, retries, delta, exhausted, fatal = (
            bench.execute_checkout_with_retries(
                flaky_then_ok,
                max_attempts=5,
                retry_sleep_s=0.0,
                retryable_errors=(_FakeTransientError,),
                clock=lambda: next(ticks),
                sleep_fn=lambda _s: None,
            )
        )
        self.assertTrue(committed)
        self.assertAlmostEqual(elapsed or 0.0, 25.0, places=3)
        self.assertEqual(retries, 2)
        self.assertEqual(delta, expected_delta)
        self.assertFalse(exhausted)
        self.assertFalse(fatal)

    def test_checkout_fatal_error_does_not_retry(self) -> None:
        attempts = [0]

        def fatal_fn() -> bench.CheckoutDelta:
            attempts[0] += 1
            raise _FakeFatalError("missing product")

        committed, elapsed, retries, delta, exhausted, fatal = (
            bench.execute_checkout_with_retries(
                fatal_fn,
                max_attempts=5,
                retry_sleep_s=0.0,
                retryable_errors=(_FakeTransientError,),
                sleep_fn=lambda _s: None,
            )
        )
        self.assertFalse(committed)
        self.assertIsNone(elapsed)
        self.assertIsNone(delta)
        self.assertEqual(attempts[0], 1)
        self.assertEqual(retries, 0)
        self.assertFalse(exhausted)
        self.assertTrue(fatal)

    def test_reconciliation_catches_inventory_order_and_line_mismatches(self) -> None:
        expected = bench.ReconciliationExpected(
            orders_count=10,
            orders_total_cents=50_000,
            items_count=20,
            items_line_total_cents=50_000,
            total_stock=1000,
            initial_orders_max_id=10,
        )
        expected.apply_checkout(
            bench.CheckoutDelta(
                pid=1, stock_delta=-2, oid=11, total_cents=4000, items_count=2, line_total_sum=4000
            )
        )

        exact_actual = bench.ReconciliationActual(
            orders_count=11,
            orders_total_cents=54_000,
            items_count=22,
            items_line_total_cents=54_000,
            total_stock=998,
            min_stock=0,
            mismatched_order_headers=0,
            orphan_items=0,
            wrong_line_count_orders=0,
        )
        ok_res = bench.reconcile_business_state(expected, exact_actual)
        self.assertTrue(ok_res["ok"])
        self.assertEqual(ok_res["mismatches"], [])

        # Deliberate drift in stock, order total, orphan item, and header-line total
        bad_actual = bench.ReconciliationActual(
            orders_count=11,
            orders_total_cents=53_000,
            items_count=23,
            items_line_total_cents=54_000,
            total_stock=999,
            min_stock=-1,
            mismatched_order_headers=1,
            orphan_items=1,
            wrong_line_count_orders=1,
        )
        bad_res = bench.reconcile_business_state(expected, bad_actual)
        self.assertFalse(bad_res["ok"])
        self.assertGreaterEqual(len(bad_res["mismatches"]), 6)

    def test_query_reconciliation_state_against_sqlite_catches_corrupt_order(self) -> None:
        conn = sqlite3.connect(":memory:", isolation_level=None)
        conn.execute(
            "CREATE TABLE products (id INT PRIMARY KEY, category_id INT, price_cents INT, "
            "stock INT, in_stock INT)"
        )
        conn.execute(
            "CREATE TABLE orders (id INT PRIMARY KEY, user_id INT, status TEXT, "
            "region TEXT, total_cents INT, week INT)"
        )
        conn.execute(
            "CREATE TABLE order_items (id INT PRIMARY KEY, order_id INT, product_id INT, "
            "category_id INT, qty INT, unit_price_cents INT, line_total_cents INT)"
        )
        conn.execute("INSERT INTO products VALUES (1, 1, 1500, 10, 1)")
        conn.execute("INSERT INTO orders VALUES (1, 1, 'paid', 'eu-west', 1500, 1)")
        conn.execute("INSERT INTO order_items VALUES (1, 1, 1, 1, 1, 1500, 1500)")

        expected = bench.ReconciliationExpected(
            orders_count=1,
            orders_total_cents=1500,
            items_count=1,
            items_line_total_cents=1500,
            total_stock=10,
            initial_orders_max_id=1,
        )
        delta = bench.run_checkout_tx(
            conn, pid=1, oid=2, iid_base=2, region="eu-west", week=2
        )
        expected.apply_checkout(delta)

        actual = bench.query_reconciliation_state(
            conn, initial_orders_max_id=1, fresh_order_id=None
        )
        self.assertTrue(bench.reconcile_business_state(expected, actual)["ok"])

        # Corrupt one line item total and verify reconciliation catches it
        conn.execute("UPDATE order_items SET line_total_cents = 1499 WHERE id = 2")
        actual_bad = bench.query_reconciliation_state(
            conn, initial_orders_max_id=1, fresh_order_id=None
        )
        res_bad = bench.reconcile_business_state(expected, actual_bad)
        self.assertFalse(res_bad["ok"])
        self.assertEqual(actual_bad.mismatched_order_headers, 1)
        conn.close()

    def test_container_limits_matched_and_phase_memory_sampler(self) -> None:
        limits = bench.ContainerLimits(memory="2g", cpus="2", sample_interval_ms=250)
        rizz_cmd = bench.build_docker_run_cmd(
            engine="rizzdb",
            cname="c_rizz",
            port=15432,
            image="ubuntu:24.04",
            limits=limits,
            rizzdb_bin=Path("/tmp/rizzdb-server"),
        )
        pg_cmd = bench.build_docker_run_cmd(
            engine="pg16",
            cname="c_pg",
            port=15433,
            image="postgres:16",
            limits=limits,
        )
        for cmd in (rizz_cmd, pg_cmd):
            self.assertIn("--memory", cmd)
            self.assertEqual(cmd[cmd.index("--memory") + 1], "2g")
            self.assertIn("--memory-swap", cmd)
            self.assertEqual(cmd[cmd.index("--memory-swap") + 1], "2g")
            self.assertIn("--cpus", cmd)
            self.assertEqual(cmd[cmd.index("--cpus") + 1], "2")
        self.assertIn("--backup-root /var/backups/rizzdb", rizz_cmd[-1])

        readings = iter(
            [
                64 * 1024 * 1024,
                128 * 1024 * 1024,
                200 * 1024 * 1024,
                150 * 1024 * 1024,
            ]
        )
        sampler = bench.MemorySampler(
            container="c_rizz",
            interval_s=0.25,
            sample_fn=lambda _c: next(readings, 150 * 1024 * 1024),
        )
        sampler.set_phase("queries")
        sampler.set_phase("compaction")
        sampler.set_phase("backup")
        summary = sampler.summary_mib()
        self.assertEqual(summary["overall_peak_mib"], 200.0)
        self.assertEqual(summary["phases_mib"]["queries"], 64.0)
        self.assertEqual(summary["phases_mib"]["compaction"], 128.0)
        self.assertEqual(summary["phases_mib"]["backup"], 200.0)

    def test_fingerprint_agreement_fails_when_any_engine_omits_or_differs(self) -> None:
        full_fps = {k: f"fp_{k}" for k in bench.REQUIRED_FINGERPRINT_KEYS}
        results = {
            "rizzdb": {"fingerprints": dict(full_fps)},
            "pg16": {"fingerprints": dict(full_fps)},
        }
        ok = bench.verify_fingerprint_agreement(["rizzdb", "pg16"], results)
        self.assertTrue(ok["all_agreed"])

        # Missing fingerprint on one participating system MUST fail agreement
        missing_results = {
            "rizzdb": {"fingerprints": dict(full_fps)},
            "pg16": {"fingerprints": {k: v for k, v in full_fps.items() if k != "json_attr_filter"}},
        }
        missing = bench.verify_fingerprint_agreement(["rizzdb", "pg16"], missing_results)
        self.assertFalse(missing["all_agreed"])
        self.assertFalse(missing["queries"]["json_attr_filter"]["agreed"])
        self.assertEqual(missing["queries"]["json_attr_filter"]["missing"], ["pg16"])

        # Missing entire engine MUST fail agreement
        dropped = bench.verify_fingerprint_agreement(["rizzdb", "pg16", "paradedb"], results)
        self.assertFalse(dropped["all_agreed"])
        self.assertEqual(dropped["queries"]["htap_revenue_by_cat"]["missing"], ["paradedb"])

        # Differing fingerprint MUST fail agreement
        diff_results = {
            "rizzdb": {"fingerprints": dict(full_fps)},
            "pg16": {"fingerprints": {**full_fps, "htap_top_products": "different_hash"}},
        }
        diff = bench.verify_fingerprint_agreement(["rizzdb", "pg16"], diff_results)
        self.assertFalse(diff["all_agreed"])
        self.assertFalse(diff["queries"]["htap_top_products"]["agreed"])
        self.assertEqual(diff["queries"]["htap_top_products"]["distinct_count"], 2)

    def test_relevance_scoring_exact_precision_ndcg_and_zero_hit(self) -> None:
        corpus = {
            1: "NordTech Pro Ultrabook OLED OLED #1",  # tf(oled)=2, exact phrase "pro ultrabook"
            2: "Aether Pro Ultrabook OLED HDR #2",  # tf(oled)=1, exact phrase "pro ultrabook"
            3: "Solis Air Ultrabook Pro OLED #3",  # non-adjacent pro + ultrabook
            4: "Kinetix Gaming Headphones ANC 4K #4",  # unrelated to oled/ultrabook
        }

        # Frequent with TF boost: ranking doc 1 (grade 2) before doc 2 (grade 1) gives NDCG = 1.0
        freq_spec = bench.RelevanceQuerySpec(
            name="q_oled",
            category="frequent",
            query="oled",
            target_terms=("oled",),
            tf_boost_term="oled",
        )
        ideal_res = bench.evaluate_relevance_query(freq_spec, [1, 2, 3], corpus, k=10)
        self.assertEqual(ideal_res["ndcg_at_10"], 1.0)
        self.assertEqual(ideal_res["p_at_10"], 1.0)

        # Reversing doc 2 before doc 1 lowers NDCG@10 below 1.0
        subopt_res = bench.evaluate_relevance_query(freq_spec, [2, 3, 1], corpus, k=10)
        self.assertLess(subopt_res["ndcg_at_10"], 1.0)
        self.assertEqual(subopt_res["p_at_10"], 1.0)

        # Exact phrase query distinguishes adjacent ("Pro Ultrabook") from non-adjacent ("Ultrabook Pro")
        phrase_spec = bench.RelevanceQuerySpec(
            name="q_phrase",
            category="phrase",
            query="pro ultrabook",
            target_terms=("pro", "ultrabook"),
            phrase_tokens=("pro", "ultrabook"),
        )
        phrase_good = bench.evaluate_relevance_query(phrase_spec, [1, 2], corpus, k=10)
        self.assertEqual(phrase_good["p_at_10"], 1.0)
        self.assertGreater(phrase_good["ndcg_at_10"], 0.9)
        phrase_non_adj = bench.evaluate_relevance_query(phrase_spec, [3, 4], corpus, k=10)
        self.assertEqual(phrase_non_adj["p_at_10"], 0.0)
        self.assertLess(phrase_non_adj["ndcg_at_10"], 0.4)

        # Typo query grades hits containing target token
        typo_spec = bench.RelevanceQuerySpec(
            name="q_typo", category="typo", query="headphnes", target_terms=("headphones",)
        )
        typo_res = bench.evaluate_relevance_query(typo_spec, [4], corpus, k=10)
        self.assertEqual(typo_res["ndcg_at_10"], 1.0)
        self.assertEqual(typo_res["p_at_10"], 1.0)

        # Zero-hit query: 0 hits passes, >=1 hit fails
        zero_spec = bench.RelevanceQuerySpec(
            name="q_zero", category="zero_hit", query="xyzzynonexistent99"
        )
        zero_ok = bench.evaluate_relevance_query(zero_spec, [], corpus, k=10)
        self.assertTrue(zero_ok["zero_hit_ok"])
        self.assertEqual(zero_ok["ndcg_at_10"], 1.0)
        zero_bad = bench.evaluate_relevance_query(zero_spec, [1], corpus, k=10)
        self.assertFalse(zero_bad["zero_hit_ok"])
        self.assertEqual(zero_bad["ndcg_at_10"], 0.0)

        # Suite summary aggregates cleanly
        summary = bench.summarize_relevance_suite(
            {"q_oled": ideal_res, "q_typo": typo_res, "q_zero": zero_ok}
        )
        self.assertEqual(summary["mean_ndcg_at_10"], 1.0)
        self.assertTrue(summary["zero_hit_all_clean"])


if __name__ == "__main__":
    unittest.main()
