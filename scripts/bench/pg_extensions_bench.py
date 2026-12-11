#!/usr/bin/env python3
"""Head-to-head benchmark: RizzDB vs PostgreSQL + search/analytics extensions (ISS-pntd).

Evaluates a realistic single-node cloud application workload (e-commerce / SaaS catalog +
ACID checkout + BM25 full-text search + faceted counts + JSON attributes + live HTAP
dashboards + post-commit cross-session freshness + mixed concurrent load) across:

  1. rizzdb       — RizzDB (`rizzdb-server` over TCP pgwire, column-primary tables,
                    ordered + bitmap/facet + JSON bitmap + FULLTEXT indexes on one MVCC core)
  2. pg16         — Vanilla PostgreSQL 16 (B-tree + tsvector GIN + pg_trgm + JSONB GIN)
  3. paradedb     — ParadeDB (PostgreSQL + `pg_search` Tantivy BM25/fuzzy/fast-field facets)
  4. pg_duckdb    — PostgreSQL + `pg_duckdb` (`duckdb.force_execution = true` over PG heap)
  5. pg_mooncake  — PostgreSQL + `pg_mooncake` (live Iceberg/Parquet columnstore mirror + DuckDB)

Runs one engine at a time against TCP loopback via `psycopg` v3 on the same host, recording
exact software versions, seed/index build time, disk footprint, peak RSS, per-scenario p50/p95/p99
latencies, concurrent checkout throughput, cross-session post-commit freshness lag, and
mixed HTAP-under-writes impact.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import random
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import Any

import psycopg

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
    "pg16": "postgres:16",
    "paradedb": "paradedb/paradedb:latest",
    "pg_duckdb": "pgduckdb/pgduckdb:16-main",
    "pg_mooncake": "mooncakelabs/pg_mooncake:latest",
}


def percentile(sorted_vals: list[float], pct: float) -> float:
    if not sorted_vals:
        return 0.0
    rank = max(1, math.ceil((pct / 100.0) * len(sorted_vals)))
    return sorted_vals[min(rank - 1, len(sorted_vals) - 1)]


def summarize_ms(samples_ms: list[float]) -> dict[str, float]:
    s = sorted(samples_ms)
    total_s = sum(s) / 1000.0
    return {
        "n": len(s),
        "p50_ms": round(percentile(s, 50.0), 3),
        "p95_ms": round(percentile(s, 95.0), 3),
        "p99_ms": round(percentile(s, 99.0), 3),
        "ops_sec": round(len(s) / total_s, 1) if total_s > 0 else 0.0,
    }


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def dir_size_bytes(path: Path) -> int:
    total = 0
    for root, _, files in os.walk(path):
        for f in files:
            try:
                total += (Path(root) / f).stat().st_size
            except OSError:
                pass
    return total


def proc_rss_bytes(pid: int) -> int:
    try:
        for line in Path(f"/proc/{pid}/status").read_text(encoding="utf-8").splitlines():
            if line.startswith("VmRSS:"):
                return int(line.split()[1]) * 1024
    except OSError:
        pass
    return 0


def proc_hwm_bytes(pid: int) -> int:
    try:
        for line in Path(f"/proc/{pid}/status").read_text(encoding="utf-8").splitlines():
            if line.startswith("VmHWM:"):
                return int(line.split()[1]) * 1024
    except OSError:
        pass
    return 0


def parse_docker_mem_bytes(raw: str) -> int:
    """Parse docker stats MemUsage left side like '142.3MiB / 7.77GiB'."""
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


def docker_pgdata_bytes(container: str) -> int:
    try:
        out = subprocess.check_output(
            ["docker", "exec", container, "sh", "-c", "du -sb /var/lib/postgresql | cut -f1"],
            text=True,
            stderr=subprocess.DEVNULL,
            timeout=15,
        ).strip()
        return int(out)
    except (subprocess.SubprocessError, ValueError):
        return 0


class MemorySampler:
    """Background sampler tracking peak RSS for either a local PID or a Docker container."""

    def __init__(self, *, pid: int | None = None, container: str | None = None) -> None:
        self.pid = pid
        self.container = container
        self.peak_bytes = 0
        self._stop = threading.Event()
        self._thread = threading.Thread(target=self._run, daemon=True)

    def start(self) -> None:
        self._thread.start()

    def stop(self) -> int:
        self._stop.set()
        self._thread.join(timeout=5)
        self.sample_once()
        return self.peak_bytes

    def sample_once(self) -> None:
        if self.pid is not None:
            cur = max(proc_rss_bytes(self.pid), proc_hwm_bytes(self.pid))
        elif self.container is not None:
            cur = docker_mem_bytes(self.container)
        else:
            cur = 0
        self.peak_bytes = max(self.peak_bytes, cur)

    def _run(self) -> None:
        while not self._stop.is_set():
            self.sample_once()
            self._stop.wait(1.0)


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
        display = "oled" if feat1 == "OLED" or feat2 == "OLED" else DISPLAYS[rng.randrange(len(DISPLAYS))]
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


def connect_pg(port: int, *, autocommit: bool = True) -> psycopg.Connection[Any]:
    return psycopg.connect(
        f"host=127.0.0.1 port={port} user=postgres password=bench dbname=postgres",
        autocommit=autocommit,
    )


def wait_pg_ready(port: int, timeout_s: float = 45.0) -> None:
    deadline = time.monotonic() + timeout_s
    last_err: Exception | None = None
    while time.monotonic() < deadline:
        try:
            with connect_pg(port) as c:
                c.execute("SELECT 1")
            return
        except (psycopg.Error, OSError) as exc:
            last_err = exc
            time.sleep(0.3)
    raise RuntimeError(f"server on port {port} did not become ready: {last_err}")


def start_engine(
    engine: str,
    port: int,
    rizzdb_bin: Path,
    images: dict[str, str],
) -> tuple[Any, Path | None, str | None]:
    """Start engine server; returns (handle_or_container_name, data_dir, container_name)."""
    if engine == "rizzdb":
        data_dir = Path(tempfile.mkdtemp(prefix="rizzdb-pgext-"))
        proc = subprocess.Popen(
            [
                str(rizzdb_bin),
                "--data",
                str(data_dir),
                "--listen",
                f"127.0.0.1:{port}",
                "--storage",
                "column",
                "--allow-maintenance",
                "--max-connections",
                "64",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            text=True,
        )
        wait_pg_ready(port)
        return proc, data_dir, None

    image = images[engine]
    cname = f"rizzdb_bench_{engine}_{os.getpid()}_{port}"
    cmd = [
        "docker",
        "run",
        "--rm",
        "--name",
        cname,
        "-e",
        "POSTGRES_PASSWORD=bench",
        "-p",
        f"127.0.0.1:{port}:5432",
        "-d",
        image,
    ]
    subprocess.check_call(cmd, stdout=subprocess.DEVNULL)
    wait_pg_ready(port)
    return cname, None, cname


def stop_engine(engine: str, handle: Any, data_dir: Path | None) -> None:
    if engine == "rizzdb":
        handle.terminate()
        try:
            handle.wait(timeout=10)
        except subprocess.TimeoutExpired:
            handle.kill()
        if data_dir is not None:
            shutil.rmtree(data_dir, ignore_errors=True)
    else:
        subprocess.run(
            ["docker", "stop", "-t", "5", str(handle)],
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
            info["version"] = "rizzdb-server (release)"
            info["extensions"] = ["native-column-lsm", "native-bitmap", "native-fulltext", "native-json-shredded"]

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

        t_load0 = time.perf_counter()
        if engine == "rizzdb":
            # Multi-row INSERT batches (fast over pgwire Simple Query)
            batch_sz = 500
            for start in range(0, len(products), batch_sz):
                chunk = products[start : start + batch_sz]
                vals = ",".join(
                    f"({p[0]},{sql_lit(p[1])},{sql_lit(p[2])},{p[3]},{sql_lit(p[4])},"
                    f"{p[5]},{p[6]},{sql_lit(p[7])},{p[8]},JSON {sql_lit(p[9])})"
                    for p in chunk
                )
                c.execute(f"INSERT INTO products VALUES {vals}")
            for start in range(0, len(orders), batch_sz):
                chunk = orders[start : start + batch_sz]
                vals = ",".join(
                    f"({o[0]},{o[1]},{sql_lit(o[2])},{sql_lit(o[3])},{o[4]},{o[5]})"
                    for o in chunk
                )
                c.execute(f"INSERT INTO orders VALUES {vals}")
            for start in range(0, len(items), batch_sz):
                chunk = items[start : start + batch_sz]
                vals = ",".join(
                    f"({it[0]},{it[1]},{it[2]},{it[3]},{it[4]},{it[5]},{it[6]})" for it in chunk
                )
                c.execute(f"INSERT INTO order_items VALUES {vals}")
        else:
            # Give PostgreSQL its fastest idiomatic bulk ingest (`COPY FROM STDIN`)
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
                # Wait for initial mirror catch-up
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
    conn: psycopg.Connection[Any],
    sql: str,
    reps: int,
    warmup: int = 3,
) -> tuple[dict[str, float], list[tuple[Any, ...]]]:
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
    conn: psycopg.Connection[Any],
    *,
    pid: int,
    oid: int,
    iid_base: int,
    region: str,
    week: int,
) -> None:
    conn.execute("BEGIN")
    try:
        row = conn.execute(
            f"SELECT category_id, price_cents, stock FROM products WHERE id = {pid}"
        ).fetchone()
        if row is None:
            conn.execute("ROLLBACK")
            return
        cat_id, price_cents, stock = int(row[0]), int(row[1]), int(row[2])
        new_stock = stock - 1 if stock > 1 else 100
        conn.execute(
            f"UPDATE products SET stock = {new_stock}, in_stock = true WHERE id = {pid}"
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
    except Exception:
        try:
            conn.execute("ROLLBACK")
        except (psycopg.Error, OSError):
            return
        raise


def run_benchmark_for_engine(
    engine: str,
    rizzdb_bin: Path,
    images: dict[str, str],
    products: list[tuple[Any, ...]],
    orders: list[tuple[Any, ...]],
    items: list[tuple[Any, ...]],
    read_reps: int,
    oltp_ops: int,
    conc_writers: int,
    conc_ops_per_writer: int,
) -> dict[str, Any]:
    port = free_port()
    print(f"\n=== Running {engine} on port {port} ===", flush=True)
    handle, data_dir, cname = start_engine(engine, port, rizzdb_bin, images)
    sampler = MemorySampler(
        pid=handle.pid if engine == "rizzdb" else None,
        container=cname,
    )
    sampler.start()

    try:
        setup = setup_and_load(engine, port, products, orders, items)
        print(
            f"  loaded in {setup['load_s']}s, indexed/settled in {setup['index_and_settle_s']}s",
            flush=True,
        )

        # Measure disk after initial load + index build
        if engine == "rizzdb" and data_dir is not None:
            disk_after_setup_bytes = dir_size_bytes(data_dir)
        elif cname is not None:
            disk_after_setup_bytes = docker_pgdata_bytes(cname)
        else:
            disk_after_setup_bytes = 0

        results: dict[str, Any] = {
            "engine": engine,
            "setup": setup,
            "disk_after_setup_mib": round(disk_after_setup_bytes / (1024 * 1024), 2),
            "scenarios": {},
            "fingerprints": {},
        }

        with connect_pg(port, autocommit=True) as c:
            # --- 1. Search & Facets & JSON ---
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
                # Vanilla PG16, pg_duckdb, pg_mooncake (standard tsvector GIN + pg_trgm + JSONB GIN)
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
                # Keep typo reps reasonable if PG trgm is slow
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

            # Bonus ParadeDB fast-field native pdb.agg facet API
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

            # --- 2. Live HTAP Analytics ---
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
                print(f"  {name:26s} p50={stats['p50_ms']:7.3f} ms  p99={stats['p99_ms']:7.3f} ms  fp={results['fingerprints'][name]}", flush=True)

            if engine == "pg_duckdb":
                c.execute("SET duckdb.force_execution = false")

            # --- 3. Transactional OLTP (1 client) ---
            rng = random.Random(101)
            pk_samples: list[float] = []
            for _ in range(oltp_ops):
                pid = rng.randrange(len(products)) + 1
                t0 = time.perf_counter()
                c.execute(f"SELECT id, name, price_cents, stock FROM products WHERE id = {pid}").fetchall()
                pk_samples.append((time.perf_counter() - t0) * 1000.0)
            results["scenarios"]["oltp_pk_read_1c"] = summarize_ms(pk_samples)
            print(
                f"  {'oltp_pk_read_1c':26s} p50={results['scenarios']['oltp_pk_read_1c']['p50_ms']:7.3f} ms  "
                f"p99={results['scenarios']['oltp_pk_read_1c']['p99_ms']:7.3f} ms",
                flush=True,
            )

            # Product update touching indexed text + price (measures FTS/mirror write amplification)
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
                run_checkout_tx(
                    c,
                    pid=pid,
                    oid=next_oid,
                    iid_base=next_iid,
                    region=REGIONS[i % len(REGIONS)],
                    week=i % 52,
                )
                chk_samples.append((time.perf_counter() - t0) * 1000.0)
                next_oid += 1
                next_iid += 2
            results["scenarios"]["oltp_checkout_1c"] = summarize_ms(chk_samples)
            print(
                f"  {'oltp_checkout_1c':26s} p50={results['scenarios']['oltp_checkout_1c']['p50_ms']:7.3f} ms  "
                f"p99={results['scenarios']['oltp_checkout_1c']['p99_ms']:7.3f} ms  "
                f"ops/s={results['scenarios']['oltp_checkout_1c']['ops_sec']}",
                flush=True,
            )

            # --- 4. Concurrent OLTP checkout (8 clients) ---
            base_oid = next_oid
            base_iid = next_iid
            next_oid += conc_writers * conc_ops_per_writer
            next_iid += conc_writers * conc_ops_per_writer * 2

            def writer_worker(wid: int) -> tuple[list[float], int]:
                local_rng = random.Random(1000 + wid)
                latencies: list[float] = []
                retries = 0
                slice_sz = max(1, len(products) // conc_writers)
                with connect_pg(port, autocommit=True) as wc:
                    for k in range(conc_ops_per_writer):
                        # Disjoint SKU slice per writer avoids synthetic row-lock hot-spot bias
                        # while exercising concurrent commits across the whole catalog + orders.
                        pid = wid * slice_sz + local_rng.randrange(min(500, slice_sz)) + 1
                        oid = base_oid + wid * conc_ops_per_writer + k
                        iid = base_iid + (wid * conc_ops_per_writer + k) * 2
                        t0 = time.perf_counter()
                        for _attempt in range(5):
                            try:
                                run_checkout_tx(
                                    wc,
                                    pid=pid,
                                    oid=oid,
                                    iid_base=iid,
                                    region=REGIONS[(wid + k) % len(REGIONS)],
                                    week=k % 52,
                                )
                                break
                            except psycopg.Error:
                                retries += 1
                                time.sleep(0.002)
                        latencies.append((time.perf_counter() - t0) * 1000.0)
                return latencies, retries

            t_conc0 = time.perf_counter()
            all_lat: list[float] = []
            total_retries = 0
            with ThreadPoolExecutor(max_workers=conc_writers) as ex:
                for lats, rets in ex.map(writer_worker, range(conc_writers)):
                    all_lat.extend(lats)
                    total_retries += rets
            conc_wall = time.perf_counter() - t_conc0
            conc_stats = summarize_ms(all_lat)
            conc_stats["wall_tx_sec"] = round(len(all_lat) / conc_wall, 1)
            conc_stats["retries"] = total_retries
            results["scenarios"][f"oltp_checkout_{conc_writers}c"] = conc_stats
            print(
                f"  {f'oltp_checkout_{conc_writers}c':26s} p50={conc_stats['p50_ms']:7.3f} ms  "
                f"p99={conc_stats['p99_ms']:7.3f} ms  tx/s={conc_stats['wall_tx_sec']}  retries={total_retries}",
                flush=True,
            )

            # --- 5. Cross-session post-commit freshness ---
            # Writer inserts a unique product + unique order_item; a separate reader connection
            # immediately queries FTS and HTAP analytics to measure real visibility lag.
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
                    f"INSERT INTO order_items VALUES ({fresh_iid}, {fresh_oid}, {fresh_pid}, "
                    f"1, 1, 7777777, 7777777)"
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
                            run_checkout_tx(
                                wc,
                                pid=pid,
                                oid=oid,
                                iid_base=iid,
                                region=REGIONS[seq % len(REGIONS)],
                                week=seq % 52,
                            )
                            with mixed_lock:
                                mixed_writes[0] += 1
                        except psycopg.Error:
                            with mixed_lock:
                                mixed_errors[0] += 1
                        seq += 1

            bg_threads = [threading.Thread(target=bg_writer, args=(w,), daemon=True) for w in range(4)]
            t_mix0 = time.perf_counter()
            for t in bg_threads:
                t.start()
            time.sleep(0.5)  # let writers saturate

            with connect_pg(port, autocommit=True) as rc:
                if engine == "pg_duckdb":
                    rc.execute("SET duckdb.force_execution = true")
                mixed_htap_stats, _ = time_query(rc, htap_queries[0][1], reps=15, warmup=2)
                if engine == "pg_duckdb":
                    rc.execute("SET duckdb.force_execution = false")
                mixed_fts_stats, _ = time_query(rc, q_fts_2term, reps=15, warmup=2)

            stop_mixed.set()
            for t in bg_threads:
                t.join(timeout=5)
            mix_wall = time.perf_counter() - t_mix0
            results["scenarios"]["mixed_htap_rev_under_4w"] = mixed_htap_stats
            results["scenarios"]["mixed_fts_2term_under_4w"] = mixed_fts_stats
            results["scenarios"]["mixed_bg_writers_tx_sec"] = round(mixed_writes[0] / mix_wall, 1)
            print(
                f"  mixed (4 writers @ {results['scenarios']['mixed_bg_writers_tx_sec']} tx/s): "
                f"htap p50={mixed_htap_stats['p50_ms']:.3f} ms, fts p50={mixed_fts_stats['p50_ms']:.3f} ms",
                flush=True,
            )

        peak_bytes = sampler.stop()
        if engine == "rizzdb" and data_dir is not None:
            disk_end_bytes = dir_size_bytes(data_dir)
        elif cname is not None:
            disk_end_bytes = docker_pgdata_bytes(cname)
        else:
            disk_end_bytes = 0
        results["peak_rss_mib"] = round(peak_bytes / (1024 * 1024), 1)
        results["disk_end_mib"] = round(disk_end_bytes / (1024 * 1024), 2)
        return results
    finally:
        sampler.stop()
        stop_engine(engine, handle, data_dir)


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

    print(
        f"Generating dataset: {args.products:,} products, {args.orders:,} orders, {args.items:,} order_items...",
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
        },
        "engines": {},
    }

    for eng in engines:
        all_results["engines"][eng] = run_benchmark_for_engine(
            eng,
            rizzdb_bin,
            DEFAULT_IMAGES,
            products,
            orders,
            items,
            read_reps=args.read_reps,
            oltp_ops=args.oltp_ops,
            conc_writers=args.conc_writers,
            conc_ops_per_writer=args.conc_ops_per_writer,
        )

    # Check analytical fingerprint agreement across all engines
    agreement: dict[str, bool] = {}
    for key in (
        "json_attr_filter",
        "htap_revenue_by_cat",
        "htap_weekly_funnel",
        "htap_join_cat_rev",
        "htap_top_products",
    ):
        fps = {
            eng: res["fingerprints"].get(key)
            for eng, res in all_results["engines"].items()
            if key in res["fingerprints"]
        }
        agreement[key] = len(set(fps.values())) <= 1
    all_results["results_agree"] = agreement
    print("\n=== Analytical Fingerprint Agreement ===", agreement, flush=True)

    if args.out_json:
        Path(args.out_json).write_text(json.dumps(all_results, indent=2) + "\n", encoding="utf-8")
        print(f"Wrote {args.out_json}", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
