#!/usr/bin/env python3
"""Head-to-head benchmark: RizzDB vs PostgreSQL + search/analytics extensions.

Evaluates a realistic single-node cloud application workload (e-commerce / SaaS catalog +
ACID checkout + BM25 full-text search + judged top-10 relevance + faceted counts + JSON
attributes + live HTAP dashboards + post-commit cross-session freshness + mixed concurrent
load + maintenance compaction and backup) across:

  1. rizzdb       — RizzDB (`rizzdb-server` over TCP pgwire inside a matched Docker container,
                    column-primary tables + ordered/bitmap/JSON-bitmap/FULLTEXT indexes)
  2. pg16         — Vanilla PostgreSQL 16 (B-tree + tsvector GIN + pg_trgm + JSONB GIN)
  3. paradedb     — ParadeDB (PostgreSQL + `pg_search` Tantivy BM25/fuzzy/fast-field facets)
  4. pg_duckdb    — PostgreSQL + `pg_duckdb` (`duckdb.force_execution = true` over PG heap)
  5. pg_mooncake  — PostgreSQL + `pg_mooncake` (live Iceberg/Parquet columnstore mirror + DuckDB)

Runs one engine at a time inside identically constrained Docker containers over TCP loopback
via `psycopg` v3 on the same host, recording exact software versions, seed/index build time,
disk footprint, container peak memory by phase (including compaction and backup), per-scenario
p50/p95/p99 latencies, confirmed-commit checkout throughput, post-run inventory/order
reconciliation, mandatory cross-engine analytical fingerprints, and judged top-10 search
relevance.
"""

from __future__ import annotations

import argparse
import contextlib
import hashlib
import json
import math
import os
import random
import re
import socket
import subprocess
import sys
import threading
import time
from collections.abc import Callable
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

try:
    import psycopg  # type: ignore[import-not-found]
except ImportError:  # pragma: no cover - optional for pure unit tests
    psycopg = None  # type: ignore[assignment]

DB_ERRORS: tuple[type[BaseException], ...] = (
    (psycopg.Error, OSError, RuntimeError) if psycopg is not None else (OSError, RuntimeError)
)

CATEGORIES = [
    (1, "laptops", "Laptops & Ultrabooks"),
    (2, "audio", "Headphones & Audio"),
    (3, "monitors", "Monitors & Displays"),
    (4, "keyboards", "Mechanical Keyboards"),
    (5, "storage", "SSDs & Storage"),
    (6, "networking", "Routers & Networking"),
    (7, "cameras", "Cameras & Optics"),
    (8, "smart-home", "Smart Home & IoT"),
]
BRANDS = [
    "NordTech",
    "Aether",
    "Kinetix",
    "Solis",
    "Vektor",
    "PrismLab",
    "Monolith",
    "Stratos",
]
ADJECTIVES = [
    "Pro",
    "Air",
    "Ultra",
    "Studio",
    "Gaming",
    "Wireless",
    "Compact",
    "Creator",
    "Silent",
    "Carbon",
]
NOUNS_BY_CAT = {
    1: ["Ultrabook", "Laptop", "Workstation", "Notebook"],
    2: ["Headphones", "Earbuds", "DAC", "Speaker"],
    3: ["Monitor", "Display", "Screen", "Panel"],
    4: ["Keyboard", "Keycap", "Numpad", "Controller"],
    5: ["NVMe", "SSD", "Enclosure", "Drive"],
    6: ["Router", "Switch", "Gateway", "Mesh"],
    7: ["Camera", "Lens", "Gimbal", "Tripod"],
    8: ["Hub", "Sensor", "Thermostat", "Bridge"],
}
FEATURES = [
    "OLED",
    "4K",
    "USB-C",
    "Bluetooth",
    "Mechanical",
    "Thunderbolt",
    "ANC",
    "HDR",
    "WiFi7",
    "Ergonomic",
]
DISPLAYS = ["oled", "ips", "mini-led", "va", "none"]
COLORS = ["black", "silver", "graphite", "white", "navy"]
REGIONS = ["eu-central", "eu-west", "us-east", "us-west", "apac"]
ORDER_STATUSES = ["paid", "shipped", "delivered", "delivered", "cancelled"]

DEFAULT_IMAGES = {
    "rizzdb": "ubuntu:24.04",
    "pg16": "postgres:16",
    "paradedb": "paradedb/paradedb:latest",
    "pg_duckdb": "pgduckdb/pgduckdb:16-main",
    "pg_mooncake": "mooncakelabs/pg_mooncake:latest",
}

REQUIRED_FINGERPRINT_KEYS: tuple[str, ...] = (
    "fts_plus_facets",
    "json_attr_filter",
    "htap_revenue_by_cat",
    "htap_weekly_funnel",
    "htap_join_cat_rev",
    "htap_top_products",
)

TOKEN_RE = re.compile(r"[a-z0-9]+")


@dataclass(frozen=True)
class ContainerLimits:
    """Identical Docker resource limits enforced across every participating engine."""

    memory: str = "2g"
    cpus: str = "2"
    sample_interval_ms: int = 250


@dataclass(frozen=True)
class CheckoutDelta:
    """Exact committed business-state delta produced by one confirmed checkout transaction."""

    pid: int
    stock_delta: int
    oid: int
    total_cents: int
    items_count: int
    line_total_sum: int


@dataclass
class ReconciliationExpected:
    """Expected post-run aggregate business state tracked from seed + confirmed commits."""

    orders_count: int
    orders_total_cents: int
    items_count: int
    items_line_total_cents: int
    total_stock: int
    initial_orders_max_id: int
    confirmed_checkouts: int = 0
    fresh_order_id: int | None = None

    def apply_checkout(self, delta: CheckoutDelta) -> None:
        self.orders_count += 1
        self.orders_total_cents += delta.total_cents
        self.items_count += delta.items_count
        self.items_line_total_cents += delta.line_total_sum
        self.total_stock += delta.stock_delta
        self.confirmed_checkouts += 1

    def apply_freshness_probe(self, *, fresh_oid: int, stock_added: int, total_cents: int) -> None:
        self.orders_count += 1
        self.orders_total_cents += total_cents
        self.items_count += 1
        self.items_line_total_cents += total_cents
        self.total_stock += stock_added
        self.fresh_order_id = fresh_oid


@dataclass(frozen=True)
class ReconciliationActual:
    """Observed post-run business state queried directly from the database."""

    orders_count: int
    orders_total_cents: int
    items_count: int
    items_line_total_cents: int
    total_stock: int
    min_stock: int
    mismatched_order_headers: int
    orphan_items: int
    wrong_line_count_orders: int


@dataclass(frozen=True)
class RelevanceQuerySpec:
    """Judged search relevance test case spanning frequent, multi-term, phrase, typo, and zero-hit."""

    name: str
    category: str  # "frequent" | "multi_term" | "phrase" | "typo" | "zero_hit"
    query: str
    target_terms: tuple[str, ...] = ()
    phrase_tokens: tuple[str, ...] = ()
    tf_boost_term: str | None = None


DEFAULT_RELEVANCE_QUERIES: tuple[RelevanceQuerySpec, ...] = (
    RelevanceQuerySpec(
        name="rel_freq_oled",
        category="frequent",
        query="oled",
        target_terms=("oled",),
        tf_boost_term="oled",
    ),
    RelevanceQuerySpec(
        name="rel_freq_pro",
        category="frequent",
        query="pro",
        target_terms=("pro",),
    ),
    RelevanceQuerySpec(
        name="rel_multi_oled_ultrabook",
        category="multi_term",
        query="oled ultrabook",
        target_terms=("oled", "ultrabook"),
        tf_boost_term="oled",
    ),
    RelevanceQuerySpec(
        name="rel_multi_nordtech_wireless_headphones",
        category="multi_term",
        query="nordtech wireless headphones",
        target_terms=("nordtech", "wireless", "headphones"),
    ),
    RelevanceQuerySpec(
        name="rel_phrase_pro_ultrabook",
        category="phrase",
        query="pro ultrabook",
        target_terms=("pro", "ultrabook"),
        phrase_tokens=("pro", "ultrabook"),
    ),
    RelevanceQuerySpec(
        name="rel_phrase_wireless_headphones",
        category="phrase",
        query="wireless headphones",
        target_terms=("wireless", "headphones"),
        phrase_tokens=("wireless", "headphones"),
    ),
    RelevanceQuerySpec(
        name="rel_typo_ultrabok",
        category="typo",
        query="ultrabok",
        target_terms=("ultrabook",),
    ),
    RelevanceQuerySpec(
        name="rel_typo_headphnes",
        category="typo",
        query="headphnes",
        target_terms=("headphones",),
    ),
    RelevanceQuerySpec(
        name="rel_zero_xyzzynonexistent99",
        category="zero_hit",
        query="xyzzynonexistent99",
        target_terms=(),
    ),
    RelevanceQuerySpec(
        name="rel_zero_unobtaniumwidget",
        category="zero_hit",
        query="unobtaniumwidget",
        target_terms=(),
    ),
)


def percentile(sorted_vals: list[float], pct: float) -> float:
    if not sorted_vals:
        return 0.0
    rank = max(1, math.ceil((pct / 100.0) * len(sorted_vals)))
    return sorted_vals[min(rank - 1, len(sorted_vals) - 1)]


def summarize_ms(samples_ms: list[float]) -> dict[str, Any]:
    s = sorted(samples_ms)
    total_s = sum(s) / 1000.0
    return {
        "n": len(s),
        "p50_ms": round(percentile(s, 50.0), 3),
        "p95_ms": round(percentile(s, 95.0), 3),
        "p99_ms": round(percentile(s, 99.0), 3),
        "ops_sec": round(len(s) / total_s, 1) if total_s > 0 else 0.0,
    }


def summarize_concurrent_checkout(
    confirmed_latencies_ms: list[float],
    wall_s: float,
    *,
    attempted: int,
    total_retries: int,
    exhausted_retries: int,
    errors: int,
) -> dict[str, Any]:
    """Summarize concurrent checkout strictly from confirmed commits."""
    stats = summarize_ms(confirmed_latencies_ms)
    confirmed = len(confirmed_latencies_ms)
    stats["confirmed_commits"] = confirmed
    stats["attempted"] = attempted
    stats["failed_tx"] = attempted - confirmed
    stats["exhausted_retries"] = exhausted_retries
    stats["errors"] = errors
    stats["retries"] = total_retries
    stats["wall_tx_sec"] = round(confirmed / wall_s, 1) if wall_s > 0 else 0.0
    return stats


def execute_checkout_with_retries(
    run_fn: Callable[[], CheckoutDelta],
    *,
    max_attempts: int = 5,
    retry_sleep_s: float = 0.002,
    retryable_errors: tuple[type[BaseException], ...] | None = None,
    fatal_errors: tuple[type[BaseException], ...] = DB_ERRORS,
    clock: Callable[[], float] = time.perf_counter,
    sleep_fn: Callable[[float], None] = time.sleep,
) -> tuple[bool, float | None, int, CheckoutDelta | None, bool, bool]:
    """Run one checkout transaction with bounded retries.

    Returns `(committed, elapsed_ms_if_committed, retries_used, delta, exhausted, non_retryable_err)`.
    Failed/exhausted attempts never return a latency sample or a delta.
    """
    if retryable_errors is None:
        retryable_errors = (psycopg.Error,) if psycopg is not None else (RuntimeError,)
    retries = 0
    t0 = clock()
    for attempt in range(max_attempts):
        try:
            delta = run_fn()
            elapsed_ms = (clock() - t0) * 1000.0
            return True, elapsed_ms, retries, delta, False, False
        except retryable_errors:
            retries += 1
            if attempt + 1 < max_attempts:
                sleep_fn(retry_sleep_s)
        except fatal_errors:
            return False, None, retries, None, False, True
    return False, None, retries, None, True, False


def reconcile_business_state(
    expected: ReconciliationExpected,
    actual: ReconciliationActual,
) -> dict[str, Any]:
    """Verify exact consistency across inventory, order headers, and order line items."""
    mismatches: list[str] = []
    if actual.orders_count != expected.orders_count:
        mismatches.append(
            f"orders_count mismatch: expected {expected.orders_count}, got {actual.orders_count}"
        )
    if actual.orders_total_cents != expected.orders_total_cents:
        mismatches.append(
            "orders_total_cents mismatch: "
            f"expected {expected.orders_total_cents}, got {actual.orders_total_cents}"
        )
    if actual.items_count != expected.items_count:
        mismatches.append(
            f"items_count mismatch: expected {expected.items_count}, got {actual.items_count}"
        )
    if actual.items_line_total_cents != expected.items_line_total_cents:
        mismatches.append(
            "items_line_total_cents mismatch: "
            f"expected {expected.items_line_total_cents}, got {actual.items_line_total_cents}"
        )
    if actual.total_stock != expected.total_stock:
        mismatches.append(
            f"total_stock mismatch: expected {expected.total_stock}, got {actual.total_stock}"
        )
    if actual.min_stock < 0:
        mismatches.append(f"negative stock detected: min_stock={actual.min_stock}")
    if actual.mismatched_order_headers != 0:
        mismatches.append(
            f"order header vs line-item total mismatches: {actual.mismatched_order_headers}"
        )
    if actual.orphan_items != 0:
        mismatches.append(f"orphan order_items without order header: {actual.orphan_items}")
    if actual.wrong_line_count_orders != 0:
        mismatches.append(
            f"checkout orders with line count != 2: {actual.wrong_line_count_orders}"
        )

    return {
        "ok": len(mismatches) == 0,
        "mismatches": mismatches,
        "expected": {
            "orders_count": expected.orders_count,
            "orders_total_cents": expected.orders_total_cents,
            "items_count": expected.items_count,
            "items_line_total_cents": expected.items_line_total_cents,
            "total_stock": expected.total_stock,
            "confirmed_checkouts": expected.confirmed_checkouts,
        },
        "actual": {
            "orders_count": actual.orders_count,
            "orders_total_cents": actual.orders_total_cents,
            "items_count": actual.items_count,
            "items_line_total_cents": actual.items_line_total_cents,
            "total_stock": actual.total_stock,
            "min_stock": actual.min_stock,
            "mismatched_order_headers": actual.mismatched_order_headers,
            "orphan_items": actual.orphan_items,
            "wrong_line_count_orders": actual.wrong_line_count_orders,
        },
    }


def query_reconciliation_state(
    conn: Any,
    *,
    initial_orders_max_id: int,
    fresh_order_id: int | None,
) -> ReconciliationActual:
    """Query live business state and check header-vs-line integrity for created orders."""
    ord_row = conn.execute("SELECT COUNT(*), COALESCE(SUM(total_cents), 0) FROM orders").fetchone()
    itm_row = conn.execute(
        "SELECT COUNT(*), COALESCE(SUM(line_total_cents), 0) FROM order_items"
    ).fetchone()
    stk_row = conn.execute(
        "SELECT COALESCE(SUM(stock), 0), COALESCE(MIN(stock), 0) FROM products"
    ).fetchone()

    created_orders = {
        int(oid): int(total)
        for oid, total in conn.execute(
            f"SELECT id, total_cents FROM orders WHERE id > {initial_orders_max_id}"
        ).fetchall()
    }
    created_items_by_order = {
        int(oid): (int(cnt), int(line_sum))
        for oid, cnt, line_sum in conn.execute(
            "SELECT order_id, COUNT(*), COALESCE(SUM(line_total_cents), 0) "
            f"FROM order_items WHERE order_id > {initial_orders_max_id} GROUP BY order_id"
        ).fetchall()
    }

    mismatched_headers = 0
    wrong_line_count = 0
    for oid, expected_total in created_orders.items():
        cnt, line_sum = created_items_by_order.get(oid, (0, 0))
        if line_sum != expected_total:
            mismatched_headers += 1
        expected_lines = 1 if (fresh_order_id is not None and oid == fresh_order_id) else 2
        if cnt != expected_lines:
            wrong_line_count += 1

    orphan_items = sum(
        cnt for oid, (cnt, _) in created_items_by_order.items() if oid not in created_orders
    )

    return ReconciliationActual(
        orders_count=int(ord_row[0]),
        orders_total_cents=int(ord_row[1]),
        items_count=int(itm_row[0]),
        items_line_total_cents=int(itm_row[1]),
        total_stock=int(stk_row[0]),
        min_stock=int(stk_row[1]),
        mismatched_order_headers=mismatched_headers,
        orphan_items=orphan_items,
        wrong_line_count_orders=wrong_line_count,
    )


def verify_fingerprint_agreement(
    engines: list[str],
    engines_results: dict[str, dict[str, Any]],
    required_keys: tuple[str, ...] = REQUIRED_FINGERPRINT_KEYS,
) -> dict[str, Any]:
    """Require every participating engine to supply an identical non-empty fingerprint per query."""
    queries: dict[str, dict[str, Any]] = {}
    for key in required_keys:
        fps: dict[str, str] = {}
        missing: list[str] = []
        for eng in engines:
            res = engines_results.get(eng)
            fp = res.get("fingerprints", {}).get(key) if isinstance(res, dict) else None
            if not isinstance(fp, str) or not fp.strip():
                missing.append(eng)
            else:
                fps[eng] = fp
        distinct = len(set(fps.values()))
        agreed = len(engines) > 0 and len(missing) == 0 and distinct == 1
        queries[key] = {
            "agreed": agreed,
            "missing": missing,
            "distinct_count": distinct,
            "fingerprints": fps,
        }
    return {
        "all_agreed": len(engines) > 0 and all(q["agreed"] for q in queries.values()),
        "queries": queries,
    }


def tokenize_text(text: str) -> list[str]:
    return TOKEN_RE.findall(text.lower())


def contains_contiguous_phrase(tokens: list[str], phrase: tuple[str, ...]) -> bool:
    if not phrase or len(tokens) < len(phrase):
        return False
    plen = len(phrase)
    for i in range(len(tokens) - plen + 1):
        if tuple(tokens[i : i + plen]) == phrase:
            return True
    return False


def judge_doc_grade(text: str, spec: RelevanceQuerySpec) -> int:
    """Objective graded relevance (0..3) for a document text against a RelevanceQuerySpec."""
    if spec.category == "zero_hit":
        return 0
    tokens = tokenize_text(text)
    if not tokens:
        return 0
    counts: dict[str, int] = {}
    for tok in tokens:
        counts[tok] = counts.get(tok, 0) + 1

    if spec.category == "phrase":
        if contains_contiguous_phrase(tokens, spec.phrase_tokens):
            return 2
        if spec.target_terms and all(counts.get(t, 0) > 0 for t in spec.target_terms):
            return 1
        return 0

    if spec.category == "typo":
        if spec.target_terms and all(counts.get(t, 0) > 0 for t in spec.target_terms):
            return 2
        return 0

    if spec.category == "frequent":
        term = spec.target_terms[0] if spec.target_terms else ""
        tf = counts.get(term, 0)
        if tf == 0:
            return 0
        if spec.tf_boost_term == term and tf >= 2:
            return 2
        return 1

    if spec.category == "multi_term":
        matched = sum(1 for t in spec.target_terms if counts.get(t, 0) > 0)
        if matched == 0:
            return 0
        if matched < len(spec.target_terms):
            return 1
        if spec.tf_boost_term and counts.get(spec.tf_boost_term, 0) >= 2:
            return 3
        return 2

    return 0


def dcg_at_k(grades: list[int], k: int = 10) -> float:
    total = 0.0
    for idx, grade in enumerate(grades[:k]):
        if grade > 0:
            total += ((2**grade) - 1) / math.log2(idx + 2)
    return total


def ndcg_at_k(returned_grades: list[int], ideal_grades: list[int], k: int = 10) -> float:
    ideal = sorted(ideal_grades, reverse=True)[:k]
    idcg = dcg_at_k(ideal, k)
    if idcg <= 0.0:
        return 1.0 if len(returned_grades[:k]) == 0 else 0.0
    return dcg_at_k(returned_grades, k) / idcg


def precision_at_k(returned_grades: list[int], k: int = 10, min_grade: int = 1) -> float:
    top = returned_grades[:k]
    if not top:
        return 0.0
    hits = sum(1 for g in top if g >= min_grade)
    return hits / len(top)


def evaluate_relevance_query(
    spec: RelevanceQuerySpec,
    returned_ids: list[int],
    corpus_by_id: dict[int, str],
    *,
    k: int = 10,
) -> dict[str, Any]:
    """Score top-k returned document IDs against the objective relevance judge."""
    top_ids = returned_ids[:k]
    returned_grades = [
        judge_doc_grade(corpus_by_id[doc_id], spec) if doc_id in corpus_by_id else 0
        for doc_id in top_ids
    ]
    if spec.category == "zero_hit":
        zero_ok = len(top_ids) == 0
        return {
            "name": spec.name,
            "category": spec.category,
            "query": spec.query,
            "hits_returned": len(top_ids),
            "zero_hit_ok": zero_ok,
            "p_at_10": 1.0 if zero_ok else 0.0,
            "ndcg_at_10": 1.0 if zero_ok else 0.0,
            "top10_ids": top_ids,
            "top10_grades": returned_grades,
        }

    ideal_grades = [judge_doc_grade(text, spec) for text in corpus_by_id.values()]
    ideal_top = sorted((g for g in ideal_grades if g > 0), reverse=True)[:k]
    min_rel_grade = 2 if spec.category == "phrase" else 1
    p_at_k = precision_at_k(returned_grades, k=k, min_grade=min_rel_grade)
    ndcg = ndcg_at_k(returned_grades, ideal_top, k=k)
    return {
        "name": spec.name,
        "category": spec.category,
        "query": spec.query,
        "hits_returned": len(top_ids),
        "p_at_10": round(p_at_k, 4),
        "ndcg_at_10": round(ndcg, 4),
        "top10_ids": top_ids,
        "top10_grades": returned_grades,
    }


def summarize_relevance_suite(per_query: dict[str, dict[str, Any]]) -> dict[str, Any]:
    """Aggregate relevance metrics overall and by query category."""
    non_zero = [r for r in per_query.values() if r["category"] != "zero_hit"]
    zero = [r for r in per_query.values() if r["category"] == "zero_hit"]
    by_cat: dict[str, dict[str, Any]] = {}
    for res in per_query.values():
        cat = res["category"]
        by_cat.setdefault(cat, []).append(res)

    cat_summary: dict[str, dict[str, Any]] = {}
    for cat, rows in sorted(by_cat.items()):
        cat_summary[cat] = {
            "queries": len(rows),
            "mean_p_at_10": round(sum(r["p_at_10"] for r in rows) / len(rows), 4),
            "mean_ndcg_at_10": round(sum(r["ndcg_at_10"] for r in rows) / len(rows), 4),
        }
        if cat == "zero_hit":
            cat_summary[cat]["all_clean"] = all(r.get("zero_hit_ok", False) for r in rows)

    return {
        "mean_p_at_10": (
            round(sum(r["p_at_10"] for r in non_zero) / len(non_zero), 4) if non_zero else 0.0
        ),
        "mean_ndcg_at_10": (
            round(sum(r["ndcg_at_10"] for r in non_zero) / len(non_zero), 4) if non_zero else 0.0
        ),
        "zero_hit_all_clean": all(r.get("zero_hit_ok", False) for r in zero),
        "by_category": cat_summary,
    }


def compute_top_k_overlap(ids_a: list[int], ids_b: list[int], k: int = 10) -> float:
    set_a = set(ids_a[:k])
    set_b = set(ids_b[:k])
    if not set_a and not set_b:
        return 1.0
    union = set_a | set_b
    return round(len(set_a & set_b) / len(union), 4) if union else 0.0


def build_relevance_sql(engine: str, spec: RelevanceQuerySpec, k: int = 10) -> str:
    """Build idiomatic top-k ranked search SQL for an engine and RelevanceQuerySpec."""
    q = spec.query
    if engine == "rizzdb":
        if spec.category == "phrase":
            escaped = q.replace("'", "''")
            return (
                "SELECT id, bm25() AS score FROM products "
                f"WHERE fts_match('\"{escaped}\"') ORDER BY bm25() DESC, id ASC LIMIT {k}"
            )
        escaped = q.replace("'", "''")
        return (
            "SELECT id, bm25() AS score FROM products "
            f"WHERE fts_match('{escaped}') ORDER BY bm25() DESC, id ASC LIMIT {k}"
        )

    if engine == "paradedb":
        escaped = q.replace("'", "''")
        if spec.category == "phrase":
            return (
                "SELECT id, pdb.score(id) AS score FROM products "
                f"WHERE name ### '{escaped}' ORDER BY score DESC, id ASC LIMIT {k}"
            )
        if spec.category == "typo":
            return (
                "SELECT id, pdb.score(id) AS score FROM products "
                f"WHERE name ||| '{escaped}'::pdb.fuzzy(1) ORDER BY score DESC, id ASC LIMIT {k}"
            )
        if spec.category == "multi_term":
            return (
                "SELECT id, pdb.score(id) AS score FROM products "
                f"WHERE name &&& '{escaped}' ORDER BY score DESC, id ASC LIMIT {k}"
            )
        return (
            "SELECT id, pdb.score(id) AS score FROM products "
            f"WHERE name ||| '{escaped}' ORDER BY score DESC, id ASC LIMIT {k}"
        )

    # Vanilla PG 16, pg_duckdb, pg_mooncake
    escaped = q.replace("'", "''")
    if spec.category == "phrase":
        return (
            "SELECT id, ts_rank_cd(to_tsvector('english', name), "
            f"phraseto_tsquery('english', '{escaped}')) AS score "
            "FROM products WHERE to_tsvector('english', name) @@ "
            f"phraseto_tsquery('english', '{escaped}') "
            f"ORDER BY score DESC, id ASC LIMIT {k}"
        )
    if spec.category == "typo":
        return (
            f"SELECT id, word_similarity('{escaped}', name) AS score "
            f"FROM products WHERE '{escaped}' <% name "
            f"ORDER BY score DESC, id ASC LIMIT {k}"
        )
    ts_expr = " & ".join(tokenize_text(q)) or escaped
    return (
        "SELECT id, ts_rank_cd(to_tsvector('english', name), "
        f"to_tsquery('english', '{ts_expr}')) AS score "
        "FROM products WHERE to_tsvector('english', name) @@ "
        f"to_tsquery('english', '{ts_expr}') "
        f"ORDER BY score DESC, id ASC LIMIT {k}"
    )


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def parse_docker_mem_bytes(raw: str) -> int:
    """Parse docker stats MemUsage left side like '142.3MiB / 2GiB'."""
    part = raw.split("/")[0].strip()
    units = [
        ("GiB", 1024**3),
        ("MiB", 1024**2),
        ("KiB", 1024),
        ("GB", 1000**3),
        ("MB", 1000**2),
        ("kB", 1000),
        ("B", 1),
    ]
    for suffix, mult in units:
        if part.endswith(suffix):
            try:
                return int(float(part[: -len(suffix)].strip()) * mult)
            except ValueError:
                return 0
    return 0


def docker_mem_bytes(container: str) -> int:
    try:
        out = subprocess.check_output(
            ["docker", "stats", "--no-stream", "--format", "{{.MemUsage}}", container],
            text=True,
            stderr=subprocess.DEVNULL,
            timeout=10,
        ).strip()
        return parse_docker_mem_bytes(out)
    except (subprocess.SubprocessError, ValueError):
        return 0


def docker_dir_bytes(container: str, path: str) -> int:
    try:
        out = subprocess.check_output(
            ["docker", "exec", container, "sh", "-c", f"du -sb {path} | cut -f1"],
            text=True,
            stderr=subprocess.DEVNULL,
            timeout=15,
        ).strip()
        return int(out)
    except (subprocess.SubprocessError, ValueError):
        return 0


def build_docker_run_cmd(
    *,
    engine: str,
    cname: str,
    port: int,
    image: str,
    limits: ContainerLimits,
    rizzdb_bin: Path | None = None,
) -> list[str]:
    """Build identical resource-bounded `docker run` commands for every engine."""
    base = [
        "docker",
        "run",
        "--rm",
        "--name",
        cname,
        "--memory",
        limits.memory,
        "--memory-swap",
        limits.memory,
        "--cpus",
        limits.cpus,
        "-p",
        f"127.0.0.1:{port}:5432",
        "-d",
    ]
    if engine == "rizzdb":
        if rizzdb_bin is None:
            raise ValueError("rizzdb_bin is required for containerized rizzdb")
        resolved = str(rizzdb_bin.resolve())
        return [
            *base,
            "-e",
            "RIZZDB_PASSWORD=bench",
            "-v",
            f"{resolved}:/usr/local/bin/rizzdb-server:ro",
            image,
            "sh",
            "-c",
            (
                "mkdir -p /var/lib/rizzdb /var/backups/rizzdb && "
                "exec /usr/local/bin/rizzdb-server "
                "--data /var/lib/rizzdb "
                "--backup-root /var/backups/rizzdb "
                "--listen 0.0.0.0:5432 "
                "--storage column "
                "--user postgres "
                "--allow-maintenance "
                "--max-connections 64"
            ),
        ]

    return [
        *base,
        "-e",
        "POSTGRES_PASSWORD=bench",
        image,
    ]


class MemorySampler:
    """Background container memory sampler with identical interval and per-phase peaks."""

    def __init__(
        self,
        *,
        container: str,
        interval_s: float = 0.25,
        sample_fn: Callable[[str], int] = docker_mem_bytes,
    ) -> None:
        self.container = container
        self.interval_s = max(0.05, interval_s)
        self._sample_fn = sample_fn
        self._lock = threading.Lock()
        self._phase = "startup"
        self.peak_bytes = 0
        self.phase_peak_bytes: dict[str, int] = {}
        self.sample_count = 0
        self._stop = threading.Event()
        self._thread = threading.Thread(target=self._run, daemon=True)

    def start(self) -> None:
        self.sample_once()
        self._thread.start()

    def set_phase(self, phase: str) -> None:
        with self._lock:
            self._phase = phase
        self.sample_once()

    def stop(self) -> dict[str, Any]:
        self._stop.set()
        if self._thread.is_alive():
            self._thread.join(timeout=5)
        self.sample_once()
        return self.summary_mib()

    def sample_once(self) -> int:
        cur = self._sample_fn(self.container)
        with self._lock:
            self.sample_count += 1
            self.peak_bytes = max(self.peak_bytes, cur)
            self.phase_peak_bytes[self._phase] = max(
                self.phase_peak_bytes.get(self._phase, 0), cur
            )
        return cur

    def summary_mib(self) -> dict[str, Any]:
        with self._lock:
            return {
                "overall_peak_mib": round(self.peak_bytes / (1024 * 1024), 1),
                "sample_count": self.sample_count,
                "sample_interval_ms": round(self.interval_s * 1000),
                "phases_mib": {
                    phase: round(val / (1024 * 1024), 1)
                    for phase, val in sorted(self.phase_peak_bytes.items())
                },
            }

    def _run(self) -> None:
        while not self._stop.is_set():
            self.sample_once()
            self._stop.wait(self.interval_s)


def generate_dataset(
    n_products: int,
    n_orders: int,
    n_items: int,
    seed: int = 42,
) -> tuple[list[tuple[Any, ...]], list[tuple[Any, ...]], list[tuple[Any, ...]]]:
    rng = random.Random(seed)
    products: list[tuple[Any, ...]] = []
    prod_meta: list[tuple[int, int]] = []
    for i in range(n_products):
        pid = i + 1
        cat_id = (i % len(CATEGORIES)) + 1
        brand = BRANDS[rng.randrange(len(BRANDS))]
        adj = ADJECTIVES[rng.randrange(len(ADJECTIVES))]
        noun = NOUNS_BY_CAT[cat_id][rng.randrange(len(NOUNS_BY_CAT[cat_id]))]
        feat1 = FEATURES[rng.randrange(len(FEATURES))]
        feat2 = FEATURES[rng.randrange(len(FEATURES))]
        name = f"{brand} {adj} {noun} {feat1} {feat2} #{pid}"
        price = 4_900 + rng.randrange(250) * 1_000
        stock = 0 if rng.randrange(12) == 0 else (50 + rng.randrange(500))
        in_stock = stock > 0
        rating = 30 + rng.randrange(21)
        display = (
            "oled"
            if feat1 == "OLED" or feat2 == "OLED"
            else DISPLAYS[rng.randrange(len(DISPLAYS))]
        )
        specs_obj = {
            "display": display,
            "ram_gb": [8, 16, 32, 64][rng.randrange(4)],
            "color": COLORS[rng.randrange(len(COLORS))],
            "wireless": feat1 in ("Wireless", "Bluetooth", "WiFi7") or rng.randrange(3) == 0,
        }
        specs_json = json.dumps(specs_obj, separators=(",", ":"))
        sku = f"RZ-{cat_id:02d}-{pid:06d}"
        products.append(
            (pid, sku, name, cat_id, brand, price, stock, in_stock, rating, specs_json)
        )
        prod_meta.append((cat_id, price))

    orders: list[tuple[Any, ...]] = []
    order_totals = [0] * n_orders
    items: list[tuple[Any, ...]] = []
    for i in range(n_items):
        iid = i + 1
        oidx = rng.randrange(n_orders)
        oid = oidx + 1
        pidx = rng.randrange(n_products)
        cat_id, unit_price = prod_meta[pidx]
        qty = 1 + rng.randrange(3)
        line_total = unit_price * qty
        order_totals[oidx] += line_total
        items.append((iid, oid, pidx + 1, cat_id, qty, unit_price, line_total))

    for i in range(n_orders):
        oid = i + 1
        uid = rng.randrange(20_000) + 1
        status = ORDER_STATUSES[rng.randrange(len(ORDER_STATUSES))]
        region = REGIONS[rng.randrange(len(REGIONS))]
        week = rng.randrange(52)
        total = order_totals[i] if order_totals[i] > 0 else 9_900
        orders.append((oid, uid, status, region, total, week))

    return products, orders, items


def sql_lit(val: Any) -> str:
    if val is None:
        return "NULL"
    if isinstance(val, bool):
        return "true" if val else "false"
    if isinstance(val, (int, float)):
        return str(val)
    s = str(val).replace("'", "''")
    return f"'{s}'"


def connect_pg(port: int, *, autocommit: bool = True) -> Any:
    if psycopg is None:
        raise RuntimeError("psycopg is required for live benchmark execution")
    return psycopg.connect(
        f"host=127.0.0.1 port={port} user=postgres password=bench dbname=postgres",
        autocommit=autocommit,
    )


def wait_pg_ready(port: int, timeout_s: float = 45.0) -> None:
    deadline = time.monotonic() + timeout_s
    last_err: BaseException | None = None
    while time.monotonic() < deadline:
        try:
            with connect_pg(port) as c:
                c.execute("SELECT 1")
            return
        except DB_ERRORS as exc:
            last_err = exc
            time.sleep(0.3)
    raise RuntimeError(f"server on port {port} did not become ready: {last_err}")


def start_engine(
    engine: str,
    port: int,
    rizzdb_bin: Path,
    images: dict[str, str],
    limits: ContainerLimits,
) -> str:
    """Start engine inside a resource-bounded Docker container; returns container name."""
    image = images[engine]
    cname = f"rizzdb_bench_{engine}_{os.getpid()}_{port}"
    cmd = build_docker_run_cmd(
        engine=engine,
        cname=cname,
        port=port,
        image=image,
        limits=limits,
        rizzdb_bin=rizzdb_bin if engine == "rizzdb" else None,
    )
    subprocess.check_call(cmd, stdout=subprocess.DEVNULL)
    try:
        wait_pg_ready(port)
    except Exception:
        stop_engine(cname)
        raise
    return cname


def stop_engine(cname: str) -> None:
    subprocess.run(
        ["docker", "stop", "-t", "5", cname],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        check=False,
    )


def setup_and_load(
    engine: str,
    port: int,
    products: list[tuple[Any, ...]],
    orders: list[tuple[Any, ...]],
    items: list[tuple[Any, ...]],
) -> dict[str, Any]:
    t_start = time.perf_counter()
    info: dict[str, Any] = {}

    with connect_pg(port, autocommit=True) as c:
        if engine != "rizzdb":
            info["version"] = c.execute("SELECT version()").fetchone()[0]
            if engine == "pg_mooncake":
                c.execute("CREATE EXTENSION IF NOT EXISTS pg_mooncake CASCADE")
            c.execute("CREATE EXTENSION IF NOT EXISTS pg_trgm")
            info["extensions"] = [
                f"{n} {v}"
                for n, v in c.execute(
                    "SELECT extname, extversion FROM pg_extension ORDER BY extname"
                ).fetchall()
            ]
        else:
            info["version"] = "rizzdb-server (release, container)"
            info["extensions"] = [
                "native-column-lsm",
                "native-bitmap",
                "native-fulltext",
                "native-json-shredded",
            ]

        # Schema creation
        if engine == "rizzdb":
            c.execute(
                "CREATE TABLE products ("
                "id INT PRIMARY KEY, sku TEXT NOT NULL, name TEXT NOT NULL, "
                "category_id INT NOT NULL, brand TEXT NOT NULL, price_cents INT NOT NULL, "
                "stock INT NOT NULL, in_stock BOOL NOT NULL, rating_tenths INT NOT NULL, "
                "specs JSON NOT NULL) WITH (storage = 'column')"
            )
            c.execute(
                "CREATE TABLE orders ("
                "id INT PRIMARY KEY, user_id INT NOT NULL, status TEXT NOT NULL, "
                "region TEXT NOT NULL, total_cents INT NOT NULL, week INT NOT NULL) "
                "WITH (storage = 'column')"
            )
            c.execute(
                "CREATE TABLE order_items ("
                "id INT PRIMARY KEY, order_id INT NOT NULL, product_id INT NOT NULL, "
                "category_id INT NOT NULL, qty INT NOT NULL, unit_price_cents INT NOT NULL, "
                "line_total_cents INT NOT NULL) WITH (storage = 'column')"
            )
        else:
            c.execute(
                "CREATE TABLE products ("
                "id BIGINT PRIMARY KEY, sku TEXT NOT NULL, name TEXT NOT NULL, "
                "category_id BIGINT NOT NULL, brand TEXT NOT NULL, price_cents BIGINT NOT NULL, "
                "stock BIGINT NOT NULL, in_stock BOOL NOT NULL, rating_tenths BIGINT NOT NULL, "
                "specs JSONB NOT NULL)"
            )
            c.execute(
                "CREATE TABLE orders ("
                "id BIGINT PRIMARY KEY, user_id BIGINT NOT NULL, status TEXT NOT NULL, "
                "region TEXT NOT NULL, total_cents BIGINT NOT NULL, week BIGINT NOT NULL)"
            )
            c.execute(
                "CREATE TABLE order_items ("
                "id BIGINT PRIMARY KEY, order_id BIGINT NOT NULL, product_id BIGINT NOT NULL, "
                "category_id BIGINT NOT NULL, qty BIGINT NOT NULL, unit_price_cents BIGINT NOT NULL, "
                "line_total_cents BIGINT NOT NULL)"
            )

        # Identical idiomatic bulk ingest (`COPY ... FROM STDIN`) on every engine
        t_load0 = time.perf_counter()
        with c.cursor() as cur:
            with cur.copy(
                "COPY products (id, sku, name, category_id, brand, price_cents, stock, "
                "in_stock, rating_tenths, specs) FROM STDIN"
            ) as cp:
                for row in products:
                    cp.write_row(row)
            with cur.copy(
                "COPY orders (id, user_id, status, region, total_cents, week) FROM STDIN"
            ) as cp:
                for row in orders:
                    cp.write_row(row)
            with cur.copy(
                "COPY order_items (id, order_id, product_id, category_id, qty, "
                "unit_price_cents, line_total_cents) FROM STDIN"
            ) as cp:
                for row in items:
                    cp.write_row(row)
        info["load_s"] = round(time.perf_counter() - t_load0, 3)

        # Create indexes / mirrors
        t_idx0 = time.perf_counter()
        if engine == "rizzdb":
            c.execute(
                "CREATE INDEX idx_prod_cat_price ON products USING ORDERED "
                "(category_id ASC, price_cents ASC, id ASC)"
            )
            c.execute(
                "CREATE INDEX idx_prod_facets ON products USING BITMAP "
                "(category_id, brand, in_stock, price_cents BANDS (20000, 50000, 100000, 150000))"
            )
            c.execute("CREATE INDEX idx_prod_specs ON products USING BITMAP (specs)")
            c.execute("CREATE INDEX idx_prod_fts ON products USING FULLTEXT (name)")
            c.execute("CREATE INDEX idx_ord_status ON orders USING BITMAP (status)")
            c.execute("CREATE INDEX idx_oi_order ON order_items USING ORDERED (order_id ASC, id ASC)")
            c.execute("CREATE INDEX idx_oi_cat ON order_items USING BITMAP (category_id)")
            c.execute("CHECKPOINT")
            c.execute("COMPACT TABLE products")
            c.execute("COMPACT TABLE orders")
            c.execute("COMPACT TABLE order_items")
            c.execute("CHECKPOINT")
        else:
            c.execute(
                "CREATE INDEX idx_prod_cat_price ON products (category_id, price_cents, id)"
            )
            c.execute("CREATE INDEX idx_prod_specs_gin ON products USING GIN (specs jsonb_path_ops)")
            c.execute("CREATE INDEX idx_ord_status ON orders (status)")
            c.execute("CREATE INDEX idx_oi_order ON order_items (order_id, id)")
            c.execute("CREATE INDEX idx_oi_cat ON order_items (category_id)")
            if engine == "paradedb":
                c.execute(
                    "CREATE INDEX idx_prod_bm25 ON products USING bm25 "
                    "(id, name, (brand::pdb.literal), category_id, price_cents, in_stock, specs) "
                    "WITH (key_field = 'id')"
                )
            else:
                c.execute(
                    "CREATE INDEX idx_prod_fts_gin ON products "
                    "USING GIN (to_tsvector('english', name))"
                )
                c.execute("CREATE INDEX idx_prod_name_trgm ON products USING GIN (name gin_trgm_ops)")
            if engine == "pg_mooncake":
                c.execute("CALL mooncake.create_table('orders_col', 'orders')")
                c.execute("CALL mooncake.create_table('order_items_col', 'order_items')")
                for tbl, expected in [
                    ("orders_col", len(orders)),
                    ("order_items_col", len(items)),
                ]:
                    deadline = time.monotonic() + 60.0
                    while time.monotonic() < deadline:
                        if c.execute(f"SELECT COUNT(*) FROM {tbl}").fetchone()[0] >= expected:
                            break
                        time.sleep(0.05)
            c.execute("ANALYZE")
            c.execute("CHECKPOINT")

        info["index_and_settle_s"] = round(time.perf_counter() - t_idx0, 3)
        info["total_setup_s"] = round(time.perf_counter() - t_start, 3)

    return info


def time_query(
    conn: Any,
    sql: str,
    reps: int,
    warmup: int = 3,
) -> tuple[dict[str, Any], list[tuple[Any, ...]]]:
    last_rows: list[tuple[Any, ...]] = []
    for _ in range(warmup):
        last_rows = conn.execute(sql).fetchall()
    samples: list[float] = []
    for _ in range(reps):
        t0 = time.perf_counter()
        last_rows = conn.execute(sql).fetchall()
        samples.append((time.perf_counter() - t0) * 1000.0)
    return summarize_ms(samples), last_rows


def fingerprint_rows(rows: list[tuple[Any, ...]]) -> str:
    norm = [[str(int(v)) if hasattr(v, "as_tuple") else str(v) for v in r] for r in rows]
    return hashlib.sha256(json.dumps(norm).encode("utf-8")).hexdigest()[:16]


def run_checkout_tx(
    conn: Any,
    *,
    pid: int,
    oid: int,
    iid_base: int,
    region: str,
    week: int,
) -> CheckoutDelta:
    """Execute one ACID checkout transaction and return its committed delta."""
    conn.execute("BEGIN")
    try:
        row = conn.execute(
            f"SELECT category_id, price_cents, stock FROM products WHERE id = {pid}"
        ).fetchone()
        if row is None:
            conn.execute("ROLLBACK")
            raise RuntimeError(f"missing product id={pid}")
        cat_id, price_cents, stock = int(row[0]), int(row[1]), int(row[2])
        if stock >= 2:
            new_stock = stock - 2
            stock_delta = -2
        else:
            new_stock = stock + 98  # +100 restock minus 2 units sold
            stock_delta = 98
        in_stock_lit = "true" if new_stock > 0 else "false"
        conn.execute(
            f"UPDATE products SET stock = {new_stock}, in_stock = {in_stock_lit} WHERE id = {pid}"
        )
        total = price_cents * 2
        conn.execute(
            f"INSERT INTO orders VALUES ({oid}, {(oid % 20000) + 1}, 'paid', "
            f"{sql_lit(region)}, {total}, {week})"
        )
        conn.execute(
            f"INSERT INTO order_items VALUES ({iid_base}, {oid}, {pid}, {cat_id}, 1, "
            f"{price_cents}, {price_cents})"
        )
        conn.execute(
            f"INSERT INTO order_items VALUES ({iid_base + 1}, {oid}, {pid}, {cat_id}, 1, "
            f"{price_cents}, {price_cents})"
        )
        conn.execute("COMMIT")
        return CheckoutDelta(
            pid=pid,
            stock_delta=stock_delta,
            oid=oid,
            total_cents=total,
            items_count=2,
            line_total_sum=total,
        )
    except Exception:
        with contextlib.suppress(*DB_ERRORS):
            conn.execute("ROLLBACK")
        raise


def run_maintenance_phases(
    engine: str,
    conn: Any,
    cname: str,
    sampler: MemorySampler,
) -> dict[str, Any]:
    """Run active compaction and online backup while capturing container memory peaks."""
    maint: dict[str, Any] = {}

    sampler.set_phase("compaction")
    t_comp0 = time.perf_counter()
    if engine == "rizzdb":
        conn.execute("CHECKPOINT")
        conn.execute("COMPACT TABLE products")
        conn.execute("COMPACT TABLE orders")
        conn.execute("COMPACT TABLE order_items")
        conn.execute("CHECKPOINT")
    else:
        conn.execute("VACUUM ANALYZE products")
        conn.execute("VACUUM ANALYZE orders")
        conn.execute("VACUUM ANALYZE order_items")
        conn.execute("CHECKPOINT")
    sampler.sample_once()
    maint["compaction_s"] = round(time.perf_counter() - t_comp0, 3)

    sampler.set_phase("backup")
    t_bak0 = time.perf_counter()
    if engine == "rizzdb":
        conn.execute("BACKUP TO '/var/backups/rizzdb/snap1'")
        sampler.sample_once()
        backup_bytes = docker_dir_bytes(cname, "/var/backups/rizzdb/snap1")
    else:
        subprocess.check_call(
            [
                "docker",
                "exec",
                cname,
                "sh",
                "-c",
                "rm -rf /tmp/pg_backup && pg_basebackup -U postgres -D /tmp/pg_backup -X stream -c fast",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        sampler.sample_once()
        backup_bytes = docker_dir_bytes(cname, "/tmp/pg_backup")
    maint["backup_s"] = round(time.perf_counter() - t_bak0, 3)
    maint["backup_mib"] = round(backup_bytes / (1024 * 1024), 2)
    return maint


def run_benchmark_for_engine(
    engine: str,
    rizzdb_bin: Path,
    images: dict[str, str],
    limits: ContainerLimits,
    products: list[tuple[Any, ...]],
    orders: list[tuple[Any, ...]],
    items: list[tuple[Any, ...]],
    read_reps: int,
    oltp_ops: int,
    conc_writers: int,
    conc_ops_per_writer: int,
) -> dict[str, Any]:
    port = free_port()
    print(
        f"\n=== Running {engine} in Docker ({limits.memory} RAM, {limits.cpus} CPUs) on port {port} ===",
        flush=True,
    )
    cname = start_engine(engine, port, rizzdb_bin, images, limits)
    sampler = MemorySampler(
        container=cname,
        interval_s=limits.sample_interval_ms / 1000.0,
    )
    sampler.start()

    expected = ReconciliationExpected(
        orders_count=len(orders),
        orders_total_cents=sum(int(o[4]) for o in orders),
        items_count=len(items),
        items_line_total_cents=sum(int(it[6]) for it in items),
        total_stock=sum(int(p[6]) for p in products),
        initial_orders_max_id=len(orders),
    )
    corpus_by_id = {int(p[0]): str(p[2]) for p in products}
    data_dir_in_container = "/var/lib/rizzdb" if engine == "rizzdb" else "/var/lib/postgresql"

    try:
        sampler.set_phase("setup")
        setup = setup_and_load(engine, port, products, orders, items)
        print(
            f"  loaded in {setup['load_s']}s, indexed/settled in {setup['index_and_settle_s']}s",
            flush=True,
        )
        disk_after_setup_bytes = docker_dir_bytes(cname, data_dir_in_container)

        results: dict[str, Any] = {
            "engine": engine,
            "container_limits": {
                "memory": limits.memory,
                "cpus": limits.cpus,
                "sample_interval_ms": limits.sample_interval_ms,
            },
            "setup": setup,
            "disk_after_setup_mib": round(disk_after_setup_bytes / (1024 * 1024), 2),
            "scenarios": {},
            "fingerprints": {},
            "relevance": {"queries": {}, "summary": {}},
        }

        with connect_pg(port, autocommit=True) as c:
            # --- 1. Search & Facets & JSON ---
            sampler.set_phase("queries")
            if engine == "rizzdb":
                q_fts_2term = (
                    "SELECT id, name, bm25() AS score FROM products "
                    "WHERE fts_match('oled ultrabook') ORDER BY bm25() DESC, id ASC LIMIT 20"
                )
                q_fts_broad = (
                    "SELECT id, name, bm25() AS score FROM products "
                    "WHERE fts_match('pro') ORDER BY bm25() DESC, id ASC LIMIT 20"
                )
                q_fts_typo = (
                    "SELECT id, name, bm25() AS score FROM products "
                    "WHERE fts_match('ultrabok') ORDER BY bm25() DESC, id ASC LIMIT 20"
                )
                q_fts_facets = (
                    "SELECT brand, COUNT(*) AS cnt FROM products "
                    "WHERE fts_match('oled ultrabook') GROUP BY brand ORDER BY brand ASC"
                )
                q_json_filter = (
                    "SELECT id, name, price_cents FROM products "
                    "WHERE category_id = 1 AND specs->>'display' = 'oled' "
                    "ORDER BY price_cents ASC, id ASC LIMIT 20"
                )
            elif engine == "paradedb":
                q_fts_2term = (
                    "SELECT id, name, pdb.score(id) AS score FROM products "
                    "WHERE name &&& 'oled ultrabook' ORDER BY score DESC, id ASC LIMIT 20"
                )
                q_fts_broad = (
                    "SELECT id, name, pdb.score(id) AS score FROM products "
                    "WHERE name ||| 'pro' ORDER BY score DESC, id ASC LIMIT 20"
                )
                q_fts_typo = (
                    "SELECT id, name, pdb.score(id) AS score FROM products "
                    "WHERE name ||| 'ultrabok'::pdb.fuzzy(1) ORDER BY score DESC, id ASC LIMIT 20"
                )
                q_fts_facets = (
                    "SELECT brand, COUNT(*) AS cnt FROM products "
                    "WHERE name &&& 'oled ultrabook' GROUP BY brand ORDER BY brand ASC"
                )
                q_json_filter = (
                    "SELECT id, name, price_cents FROM products "
                    "WHERE category_id = 1 AND specs @> '{\"display\":\"oled\"}'::jsonb "
                    "ORDER BY price_cents ASC, id ASC LIMIT 20"
                )
            else:
                q_fts_2term = (
                    "SELECT id, name, ts_rank_cd(to_tsvector('english', name), "
                    "to_tsquery('english', 'oled & ultrabook')) AS score "
                    "FROM products WHERE to_tsvector('english', name) @@ "
                    "to_tsquery('english', 'oled & ultrabook') "
                    "ORDER BY score DESC, id ASC LIMIT 20"
                )
                q_fts_broad = (
                    "SELECT id, name, ts_rank_cd(to_tsvector('english', name), "
                    "to_tsquery('english', 'pro')) AS score "
                    "FROM products WHERE to_tsvector('english', name) @@ "
                    "to_tsquery('english', 'pro') "
                    "ORDER BY score DESC, id ASC LIMIT 20"
                )
                q_fts_typo = (
                    "SELECT id, name, word_similarity('ultrabok', name) AS score "
                    "FROM products WHERE 'ultrabok' <% name "
                    "ORDER BY score DESC, id ASC LIMIT 20"
                )
                q_fts_facets = (
                    "SELECT brand, COUNT(*) AS cnt FROM products "
                    "WHERE to_tsvector('english', name) @@ "
                    "to_tsquery('english', 'oled & ultrabook') "
                    "GROUP BY brand ORDER BY brand ASC"
                )
                q_json_filter = (
                    "SELECT id, name, price_cents FROM products "
                    "WHERE category_id = 1 AND specs @> '{\"display\":\"oled\"}'::jsonb "
                    "ORDER BY price_cents ASC, id ASC LIMIT 20"
                )

            for name, sql in [
                ("fts_2term_bm25", q_fts_2term),
                ("fts_broad_bm25", q_fts_broad),
                ("fts_typo_bm25", q_fts_typo),
                ("fts_plus_facets", q_fts_facets),
                ("json_attr_filter", q_json_filter),
            ]:
                reps = (
                    min(read_reps, 10)
                    if (name == "fts_typo_bm25" and engine not in ("rizzdb", "paradedb"))
                    else read_reps
                )
                stats, rows = time_query(c, sql, reps=reps, warmup=2)
                stats["rows_returned"] = len(rows)
                results["scenarios"][name] = stats
                if name in ("fts_plus_facets", "json_attr_filter"):
                    results["fingerprints"][name] = fingerprint_rows(rows)
                print(
                    f"  {name:26s} p50={stats['p50_ms']:7.3f} ms  "
                    f"p99={stats['p99_ms']:7.3f} ms  rows={len(rows)}",
                    flush=True,
                )

            if engine == "paradedb":
                q_pdb_agg = (
                    "SELECT pdb.agg('{\"terms\": {\"field\": \"brand\"}}') "
                    "FROM products WHERE name &&& 'oled ultrabook'"
                )
                stats_agg, _ = time_query(c, q_pdb_agg, reps=read_reps, warmup=2)
                results["scenarios"]["fts_plus_facets_pdb_agg"] = stats_agg
                print(
                    f"  {'fts_plus_facets_pdb_agg':26s} p50={stats_agg['p50_ms']:7.3f} ms  "
                    f"p99={stats_agg['p99_ms']:7.3f} ms",
                    flush=True,
                )

            # --- 1b. Judged Top-10 Search Relevance ---
            sampler.set_phase("relevance")
            rel_queries: dict[str, dict[str, Any]] = {}
            for spec in DEFAULT_RELEVANCE_QUERIES:
                sql = build_relevance_sql(engine, spec, k=10)
                rel_reps = (
                    min(read_reps, 5)
                    if (spec.category == "typo" and engine not in ("rizzdb", "paradedb"))
                    else min(read_reps, 10)
                )
                q_stats, q_rows = time_query(c, sql, reps=rel_reps, warmup=1)
                returned_ids = [int(r[0]) for r in q_rows]
                eval_res = evaluate_relevance_query(spec, returned_ids, corpus_by_id, k=10)
                eval_res["p50_ms"] = q_stats["p50_ms"]
                eval_res["p99_ms"] = q_stats["p99_ms"]
                rel_queries[spec.name] = eval_res
            rel_summary = summarize_relevance_suite(rel_queries)
            results["relevance"] = {"queries": rel_queries, "summary": rel_summary}
            print(
                f"  relevance: mean_ndcg@10={rel_summary['mean_ndcg_at_10']:.4f}  "
                f"mean_p@10={rel_summary['mean_p_at_10']:.4f}  "
                f"zero_hit_clean={rel_summary['zero_hit_all_clean']}",
                flush=True,
            )

            # --- 2. Live HTAP Analytics ---
            sampler.set_phase("queries")
            if engine == "pg_duckdb":
                c.execute("SET duckdb.force_execution = true")
            tbl_orders = "orders_col" if engine == "pg_mooncake" else "orders"
            tbl_items = "order_items_col" if engine == "pg_mooncake" else "order_items"

            htap_queries = [
                (
                    "htap_revenue_by_cat",
                    (
                        "SELECT category_id, COUNT(*) AS lines, SUM(qty) AS units, "
                        f"SUM(line_total_cents) AS rev FROM {tbl_items} "
                        "GROUP BY category_id ORDER BY category_id ASC"
                    ),
                ),
                (
                    "htap_weekly_funnel",
                    (
                        "SELECT week, status, COUNT(*) AS orders_cnt, SUM(total_cents) AS rev "
                        f"FROM {tbl_orders} GROUP BY week, status ORDER BY week ASC, status ASC"
                    ),
                ),
                (
                    "htap_join_cat_rev",
                    (
                        "SELECT oi.category_id, COUNT(*) AS lines, SUM(oi.line_total_cents) AS rev "
                        f"FROM {tbl_items} oi JOIN {tbl_orders} o ON oi.order_id = o.id "
                        "WHERE o.status = 'delivered' GROUP BY oi.category_id ORDER BY oi.category_id ASC"
                    ),
                ),
                (
                    "htap_top_products",
                    (
                        "SELECT product_id, SUM(qty) AS units, SUM(line_total_cents) AS rev "
                        f"FROM {tbl_items} GROUP BY product_id ORDER BY rev DESC, product_id ASC LIMIT 20"
                    ),
                ),
            ]
            for name, sql in htap_queries:
                stats, rows = time_query(c, sql, reps=read_reps, warmup=2)
                stats["rows_returned"] = len(rows)
                results["scenarios"][name] = stats
                results["fingerprints"][name] = fingerprint_rows(rows)
                print(
                    f"  {name:26s} p50={stats['p50_ms']:7.3f} ms  "
                    f"p99={stats['p99_ms']:7.3f} ms  fp={results['fingerprints'][name]}",
                    flush=True,
                )

            if engine == "pg_duckdb":
                c.execute("SET duckdb.force_execution = false")

            # --- 3. Transactional OLTP (1 client) ---
            sampler.set_phase("oltp_and_mixed")
            rng = random.Random(101)
            pk_samples: list[float] = []
            for _ in range(oltp_ops):
                pid = rng.randrange(len(products)) + 1
                t0 = time.perf_counter()
                c.execute(
                    f"SELECT id, name, price_cents, stock FROM products WHERE id = {pid}"
                ).fetchall()
                pk_samples.append((time.perf_counter() - t0) * 1000.0)
            results["scenarios"]["oltp_pk_read_1c"] = summarize_ms(pk_samples)
            print(
                f"  {'oltp_pk_read_1c':26s} p50={results['scenarios']['oltp_pk_read_1c']['p50_ms']:7.3f} ms  "
                f"p99={results['scenarios']['oltp_pk_read_1c']['p99_ms']:7.3f} ms",
                flush=True,
            )

            upd_samples: list[float] = []
            for i in range(oltp_ops):
                pid = rng.randrange(len(products)) + 1
                new_price = 10_000 + (i % 100) * 500
                new_name = f"NordTech Pro Ultrabook OLED Updated {i} #{pid}"
                t0 = time.perf_counter()
                c.execute(
                    f"UPDATE products SET price_cents = {new_price}, name = {sql_lit(new_name)} "
                    f"WHERE id = {pid}"
                )
                upd_samples.append((time.perf_counter() - t0) * 1000.0)
            results["scenarios"]["oltp_product_update_1c"] = summarize_ms(upd_samples)
            print(
                f"  {'oltp_product_update_1c':26s} p50={results['scenarios']['oltp_product_update_1c']['p50_ms']:7.3f} ms  "
                f"p99={results['scenarios']['oltp_product_update_1c']['p99_ms']:7.3f} ms  "
                f"ops/s={results['scenarios']['oltp_product_update_1c']['ops_sec']}",
                flush=True,
            )

            # Single-client ACID checkout
            next_oid = len(orders) + 1
            next_iid = len(items) + 1
            chk_samples: list[float] = []
            for i in range(oltp_ops):
                pid = rng.randrange(len(products)) + 1
                t0 = time.perf_counter()
                delta = run_checkout_tx(
                    c,
                    pid=pid,
                    oid=next_oid,
                    iid_base=next_iid,
                    region=REGIONS[i % len(REGIONS)],
                    week=i % 52,
                )
                chk_samples.append((time.perf_counter() - t0) * 1000.0)
                expected.apply_checkout(delta)
                next_oid += 1
                next_iid += 2
            results["scenarios"]["oltp_checkout_1c"] = summarize_ms(chk_samples)
            print(
                f"  {'oltp_checkout_1c':26s} p50={results['scenarios']['oltp_checkout_1c']['p50_ms']:7.3f} ms  "
                f"p99={results['scenarios']['oltp_checkout_1c']['p99_ms']:7.3f} ms  "
                f"ops/s={results['scenarios']['oltp_checkout_1c']['ops_sec']}",
                flush=True,
            )

            # --- 4. Concurrent OLTP checkout (8 clients, confirmed commits only) ---
            base_oid = next_oid
            base_iid = next_iid
            next_oid += conc_writers * conc_ops_per_writer
            next_iid += conc_writers * conc_ops_per_writer * 2

            @dataclass
            class _WorkerResult:
                latencies: list[float] = field(default_factory=list)
                deltas: list[CheckoutDelta] = field(default_factory=list)
                retries: int = 0
                exhausted: int = 0
                errors: int = 0

            def writer_worker(wid: int) -> _WorkerResult:
                local_rng = random.Random(1000 + wid)
                res = _WorkerResult()
                slice_sz = max(1, len(products) // conc_writers)
                with connect_pg(port, autocommit=True) as wc:
                    for k in range(conc_ops_per_writer):
                        pid = wid * slice_sz + local_rng.randrange(min(500, slice_sz)) + 1
                        oid = base_oid + wid * conc_ops_per_writer + k
                        iid = base_iid + (wid * conc_ops_per_writer + k) * 2

                        def _attempt(
                            _wc: Any = wc,
                            _pid: int = pid,
                            _oid: int = oid,
                            _iid: int = iid,
                            _k: int = k,
                        ) -> CheckoutDelta:
                            return run_checkout_tx(
                                _wc,
                                pid=_pid,
                                oid=_oid,
                                iid_base=_iid,
                                region=REGIONS[(wid + _k) % len(REGIONS)],
                                week=_k % 52,
                            )

                        committed, elapsed_ms, retries, delta, exhausted, err = (
                            execute_checkout_with_retries(_attempt, max_attempts=5)
                        )
                        res.retries += retries
                        if committed and elapsed_ms is not None and delta is not None:
                            res.latencies.append(elapsed_ms)
                            res.deltas.append(delta)
                        elif exhausted:
                            res.exhausted += 1
                        elif err:
                            res.errors += 1
                return res

            t_conc0 = time.perf_counter()
            all_lat: list[float] = []
            total_retries = 0
            total_exhausted = 0
            total_errors = 0
            with ThreadPoolExecutor(max_workers=conc_writers) as ex:
                for wres in ex.map(writer_worker, range(conc_writers)):
                    all_lat.extend(wres.latencies)
                    for delta in wres.deltas:
                        expected.apply_checkout(delta)
                    total_retries += wres.retries
                    total_exhausted += wres.exhausted
                    total_errors += wres.errors
            conc_wall = time.perf_counter() - t_conc0
            conc_stats = summarize_concurrent_checkout(
                all_lat,
                conc_wall,
                attempted=conc_writers * conc_ops_per_writer,
                total_retries=total_retries,
                exhausted_retries=total_exhausted,
                errors=total_errors,
            )
            results["scenarios"][f"oltp_checkout_{conc_writers}c"] = conc_stats
            print(
                f"  {f'oltp_checkout_{conc_writers}c':26s} p50={conc_stats['p50_ms']:7.3f} ms  "
                f"p99={conc_stats['p99_ms']:7.3f} ms  tx/s={conc_stats['wall_tx_sec']}  "
                f"confirmed={conc_stats['confirmed_commits']}/{conc_stats['attempted']}  "
                f"retries={total_retries} exhausted={total_exhausted} errors={total_errors}",
                flush=True,
            )

            # --- 5. Cross-session post-commit freshness ---
            fresh_pid = len(products) + 999
            fresh_oid = next_oid + 999
            fresh_iid = next_iid + 999
            unique_token = "quantumx9942"
            with connect_pg(port, autocommit=True) as reader:
                if engine == "pg_duckdb":
                    reader.execute("SET duckdb.force_execution = true")
                if engine == "rizzdb":
                    c.execute(
                        f"INSERT INTO products VALUES ({fresh_pid}, 'RZ-FRESH', "
                        f"'NordTech {unique_token} Ultrabook', 1, 'NordTech', 199900, 10, true, 50, "
                        f"JSON '{{\"display\":\"oled\"}}')"
                    )
                else:
                    c.execute(
                        f"INSERT INTO products (id, sku, name, category_id, brand, price_cents, "
                        f"stock, in_stock, rating_tenths, specs) VALUES ({fresh_pid}, 'RZ-FRESH', "
                        f"'NordTech {unique_token} Ultrabook', 1, 'NordTech', 199900, 10, true, 50, "
                        f"'{{\"display\":\"oled\"}}')"
                    )
                t_fts_commit = time.perf_counter()
                if engine == "rizzdb":
                    q_fresh_fts = f"SELECT id FROM products WHERE fts_match('{unique_token}')"
                elif engine == "paradedb":
                    q_fresh_fts = f"SELECT id FROM products WHERE name ||| '{unique_token}'"
                else:
                    q_fresh_fts = (
                        f"SELECT id FROM products WHERE to_tsvector('english', name) @@ "
                        f"to_tsquery('english', '{unique_token}')"
                    )
                fts_rows = reader.execute(q_fresh_fts).fetchall()
                fts_immediate = len(fts_rows) == 1
                fts_lag_ms = 0.0
                if not fts_immediate:
                    for _ in range(250):
                        time.sleep(0.02)
                        if len(reader.execute(q_fresh_fts).fetchall()) == 1:
                            fts_lag_ms = round((time.perf_counter() - t_fts_commit) * 1000.0, 1)
                            break
                    else:
                        fts_lag_ms = -1.0

                c.execute(
                    f"INSERT INTO orders VALUES ({fresh_oid}, 1, 'paid', 'eu-central', 7777777, 0)"
                )
                c.execute(
                    f"INSERT INTO order_items VALUES ({fresh_iid}, {fresh_oid}, {fresh_pid}, "
                    f"1, 1, 7777777, 7777777)"
                )
                expected.apply_freshness_probe(
                    fresh_oid=fresh_oid, stock_added=10, total_cents=7777777
                )
                t_htap_commit = time.perf_counter()
                q_fresh_htap = f"SELECT COUNT(*) FROM {tbl_items} WHERE line_total_cents = 7777777"
                htap_cnt = int(reader.execute(q_fresh_htap).fetchone()[0])
                htap_immediate = htap_cnt == 1
                htap_lag_ms = 0.0
                if not htap_immediate:
                    for _ in range(250):
                        time.sleep(0.02)
                        if int(reader.execute(q_fresh_htap).fetchone()[0]) == 1:
                            htap_lag_ms = round((time.perf_counter() - t_htap_commit) * 1000.0, 1)
                            break
                    else:
                        htap_lag_ms = -1.0

                results["freshness"] = {
                    "fts_immediate": fts_immediate,
                    "fts_lag_ms": fts_lag_ms,
                    "htap_immediate": htap_immediate,
                    "htap_lag_ms": htap_lag_ms,
                }
                print(
                    f"  freshness: fts_immediate={fts_immediate} ({fts_lag_ms} ms), "
                    f"htap_immediate={htap_immediate} ({htap_lag_ms} ms)",
                    flush=True,
                )

            # --- 6. Mixed HTAP under concurrent writers (4 writers + 1 HTAP/FTS reader) ---
            stop_mixed = threading.Event()
            mixed_writes = [0]
            mixed_errors = [0]
            mixed_deltas: list[CheckoutDelta] = []
            mixed_lock = threading.Lock()
            mixed_oid_base = next_oid + 50_000
            mixed_iid_base = next_iid + 100_000

            def bg_writer(wid: int) -> None:
                lrng = random.Random(5000 + wid)
                seq = 0
                slice_sz = max(1, len(products) // 4)
                with connect_pg(port, autocommit=True) as wc:
                    while not stop_mixed.is_set():
                        pid = wid * slice_sz + lrng.randrange(min(500, slice_sz)) + 1
                        oid = mixed_oid_base + wid * 100_000 + seq
                        iid = mixed_iid_base + (wid * 100_000 + seq) * 2
                        try:
                            delta = run_checkout_tx(
                                wc,
                                pid=pid,
                                oid=oid,
                                iid_base=iid,
                                region=REGIONS[seq % len(REGIONS)],
                                week=seq % 52,
                            )
                            with mixed_lock:
                                mixed_writes[0] += 1
                                mixed_deltas.append(delta)
                        except DB_ERRORS:
                            with mixed_lock:
                                mixed_errors[0] += 1
                        seq += 1

            bg_threads = [
                threading.Thread(target=bg_writer, args=(w,), daemon=True) for w in range(4)
            ]
            t_mix0 = time.perf_counter()
            for t in bg_threads:
                t.start()
            time.sleep(0.5)

            with connect_pg(port, autocommit=True) as rc:
                if engine == "pg_duckdb":
                    rc.execute("SET duckdb.force_execution = true")
                mixed_htap_stats, _ = time_query(rc, htap_queries[0][1], reps=15, warmup=2)
                if engine == "pg_duckdb":
                    rc.execute("SET duckdb.force_execution = false")
                mixed_fts_stats, _ = time_query(rc, q_fts_2term, reps=15, warmup=2)

            stop_mixed.set()
            for t in bg_threads:
                t.join(timeout=10)
            mix_wall = time.perf_counter() - t_mix0
            for delta in mixed_deltas:
                expected.apply_checkout(delta)

            results["scenarios"]["mixed_htap_rev_under_4w"] = mixed_htap_stats
            results["scenarios"]["mixed_fts_2term_under_4w"] = mixed_fts_stats
            results["scenarios"]["mixed_bg_writers_tx_sec"] = round(mixed_writes[0] / mix_wall, 1)
            results["scenarios"]["mixed_bg_writers_confirmed"] = mixed_writes[0]
            results["scenarios"]["mixed_bg_writers_errors"] = mixed_errors[0]
            print(
                f"  mixed (4 writers @ {results['scenarios']['mixed_bg_writers_tx_sec']} tx/s, "
                f"errors={mixed_errors[0]}): "
                f"htap p50={mixed_htap_stats['p50_ms']:.3f} ms, "
                f"fts p50={mixed_fts_stats['p50_ms']:.3f} ms",
                flush=True,
            )

            # --- 7. Post-workload business-state reconciliation ---
            actual_state = query_reconciliation_state(
                c,
                initial_orders_max_id=expected.initial_orders_max_id,
                fresh_order_id=expected.fresh_order_id,
            )
            reconcil = reconcile_business_state(expected, actual_state)
            results["reconciliation"] = reconcil
            print(
                f"  reconciliation: ok={reconcil['ok']} "
                f"(orders={actual_state.orders_count}, items={actual_state.items_count}, "
                f"stock={actual_state.total_stock}, mismatches={len(reconcil['mismatches'])})",
                flush=True,
            )

            # --- 8. Maintenance phases (compaction + online backup) ---
            results["maintenance"] = run_maintenance_phases(engine, c, cname, sampler)
            print(
                f"  maintenance: compaction={results['maintenance']['compaction_s']}s, "
                f"backup={results['maintenance']['backup_s']}s "
                f"({results['maintenance']['backup_mib']} MiB)",
                flush=True,
            )

        mem_summary = sampler.stop()
        disk_end_bytes = docker_dir_bytes(cname, data_dir_in_container)
        results["memory"] = mem_summary
        results["peak_rss_mib"] = mem_summary["overall_peak_mib"]
        results["disk_end_mib"] = round(disk_end_bytes / (1024 * 1024), 2)
        print(
            f"  memory (container): overall={mem_summary['overall_peak_mib']} MiB  "
            f"phases={mem_summary['phases_mib']}",
            flush=True,
        )
        return results
    finally:
        sampler.stop()
        stop_engine(cname)


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument(
        "--engines",
        default="rizzdb,pg16,paradedb,pg_duckdb,pg_mooncake",
        help="Comma-separated engines to benchmark",
    )
    ap.add_argument(
        "--rizzdb-bin",
        default="target/release/rizzdb-server",
        help="Path to release rizzdb-server binary",
    )
    ap.add_argument("--rizzdb-image", default=DEFAULT_IMAGES["rizzdb"])
    ap.add_argument("--container-memory", default="2g")
    ap.add_argument("--container-cpus", default="2")
    ap.add_argument("--mem-sample-interval-ms", type=int, default=250)
    ap.add_argument("--products", type=int, default=50_000)
    ap.add_argument("--orders", type=int, default=100_000)
    ap.add_argument("--items", type=int, default=250_000)
    ap.add_argument("--read-reps", type=int, default=20)
    ap.add_argument("--oltp-ops", type=int, default=200)
    ap.add_argument("--conc-writers", type=int, default=8)
    ap.add_argument("--conc-ops-per-writer", type=int, default=100)
    ap.add_argument("--out-json", default="")
    args = ap.parse_args()

    engines = [e.strip() for e in args.engines.split(",") if e.strip()]
    rizzdb_bin = Path(args.rizzdb_bin)
    if "rizzdb" in engines and not rizzdb_bin.exists():
        print(f"error: {rizzdb_bin} does not exist; build it first", file=sys.stderr)
        return 2

    images = {**DEFAULT_IMAGES, "rizzdb": args.rizzdb_image}
    limits = ContainerLimits(
        memory=args.container_memory,
        cpus=args.container_cpus,
        sample_interval_ms=args.mem_sample_interval_ms,
    )

    print(
        f"Generating dataset: {args.products:,} products, {args.orders:,} orders, "
        f"{args.items:,} order_items...",
        flush=True,
    )
    products, orders, items = generate_dataset(args.products, args.orders, args.items)

    all_results: dict[str, Any] = {
        "config": {
            "products": args.products,
            "orders": args.orders,
            "items": args.items,
            "read_reps": args.read_reps,
            "oltp_ops": args.oltp_ops,
            "conc_writers": args.conc_writers,
            "conc_ops_per_writer": args.conc_ops_per_writer,
            "container_memory": limits.memory,
            "container_cpus": limits.cpus,
            "mem_sample_interval_ms": limits.sample_interval_ms,
        },
        "engines": {},
    }

    for eng in engines:
        all_results["engines"][eng] = run_benchmark_for_engine(
            eng,
            rizzdb_bin,
            images,
            limits,
            products,
            orders,
            items,
            read_reps=args.read_reps,
            oltp_ops=args.oltp_ops,
            conc_writers=args.conc_writers,
            conc_ops_per_writer=args.conc_ops_per_writer,
        )

    agreement = verify_fingerprint_agreement(engines, all_results["engines"])
    all_results["results_agree"] = agreement

    reconcil_ok = all(
        bool(all_results["engines"][eng].get("reconciliation", {}).get("ok", False))
        for eng in engines
    )
    all_results["reconciliation_all_ok"] = reconcil_ok

    # Pairwise top-10 search overlap vs. ParadeDB when both are present
    if "rizzdb" in all_results["engines"] and "paradedb" in all_results["engines"]:
        overlaps: dict[str, float] = {}
        r_rel = all_results["engines"]["rizzdb"]["relevance"]["queries"]
        p_rel = all_results["engines"]["paradedb"]["relevance"]["queries"]
        for spec in DEFAULT_RELEVANCE_QUERIES:
            if spec.name in r_rel and spec.name in p_rel:
                overlaps[spec.name] = compute_top_k_overlap(
                    r_rel[spec.name]["top10_ids"], p_rel[spec.name]["top10_ids"], k=10
                )
        all_results["relevance_overlap_rizzdb_vs_paradedb"] = overlaps

    print("\n=== Analytical Fingerprint Agreement ===", flush=True)
    print(f"  all_agreed={agreement['all_agreed']}", flush=True)
    for key, info in agreement["queries"].items():
        print(
            f"  {key:24s} agreed={info['agreed']} missing={info['missing']} "
            f"distinct={info['distinct_count']}",
            flush=True,
        )
    print(f"=== Post-Run Business Reconciliation: all_ok={reconcil_ok} ===", flush=True)

    if args.out_json:
        Path(args.out_json).write_text(json.dumps(all_results, indent=2) + "\n", encoding="utf-8")
        print(f"Wrote {args.out_json}", flush=True)

    if not agreement["all_agreed"] or not reconcil_ok:
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
