#!/usr/bin/env python3
"""Cross-database e-shop domain benchmark: RizzDB (pgwire), PostgreSQL, and SQLite.

Runs the identical storefront + administration OLTP and live HTAP workload across engines,
verifies exact result agreement (`results_agree`), measures per-scenario latency percentiles
(p50/p95/p99 ms) and throughput, and optionally exports OTLP/HTTP JSON traces and metrics
to an OTLP/HTTP JSON collector (`--otlp-endpoint`, e.g., `demo/shop` `/v1/{traces,metrics}`).
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import random
import secrets
import socket
import sqlite3
import struct
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path
from typing import Any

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
WAREHOUSES = [
    (1, "PRG-1", "Prague Central Hub", "Prague", "CZ"),
    (2, "BER-1", "Berlin North Depot", "Berlin", "DE"),
    (3, "VIE-1", "Vienna South Hub", "Vienna", "AT"),
]
CARRIERS = ["DHL Express", "UPS Standard", "DPD Parcel", "FedEx Priority"]
CITIES = ["Prague", "Berlin", "Vienna", "Zurich", "London", "Amsterdam", "Warsaw", "Munich"]
ORDER_STATUSES = ["paid", "shipped", "delivered", "delivered", "cancelled"]


def sql_lit(val: Any) -> str:
    if val is None:
        return "NULL"
    if isinstance(val, bool):
        return "true" if val else "false"
    if isinstance(val, (int, float)):
        return str(val)
    s = str(val).replace("'", "''")
    return f"'{s}'"


def percentile(sorted_vals: list[float], pct: float) -> float:
    if not sorted_vals:
        return 0.0
    rank = max(1, math.ceil((pct / 100.0) * len(sorted_vals)))
    return sorted_vals[min(rank - 1, len(sorted_vals) - 1)]


class PurePgWireClient:
    """Zero-dependency PostgreSQL v3 Simple Query client (fallback when psycopg is absent)."""

    def __init__(self, host: str, port: int, user: str = "postgres", database: str = "postgres"):
        self.sock = socket.create_connection((host, port), timeout=30.0)
        self.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        self.buf = bytearray()
        payload = (
            b"user\x00" + user.encode() + b"\x00database\x00" + database.encode() + b"\x00\x00"
        )
        header = struct.pack("!II", 8 + len(payload), 196608)
        self.sock.sendall(header + payload)
        self._drain_until_ready()

    def _recv_exact(self, n: int) -> bytes:
        while len(self.buf) < n:
            chunk = self.sock.recv(65536)
            if not chunk:
                raise ConnectionError("pgwire connection closed unexpectedly")
            self.buf.extend(chunk)
        out = bytes(self.buf[:n])
        del self.buf[:n]
        return out

    def _read_msg(self) -> tuple[bytes, bytes]:
        mtype = self._recv_exact(1)
        (mlen,) = struct.unpack("!I", self._recv_exact(4))
        body = self._recv_exact(mlen - 4)
        return mtype, body

    def _drain_until_ready(self) -> None:
        err: str | None = None
        while True:
            mtype, body = self._read_msg()
            if mtype == b"E":
                err = self._parse_err(body)
            elif mtype == b"Z":
                if err is not None:
                    raise RuntimeError(err)
                return

    @staticmethod
    def _parse_err(body: bytes) -> str:
        parts = []
        i = 0
        while i < len(body) and body[i] != 0:
            code = chr(body[i])
            end = body.find(b"\x00", i + 1)
            if end < 0:
                break
            val = body[i + 1 : end].decode("utf-8", errors="replace")
            if code in ("M", "C", "D"):
                parts.append(f"{code}:{val}")
            i = end + 1
        return " ".join(parts) or "pgwire error"

    def query(self, sql: str) -> list[tuple[Any, ...]]:
        data = sql.encode("utf-8") + b"\x00"
        self.sock.sendall(b"Q" + struct.pack("!I", 4 + len(data)) + data)
        rows: list[tuple[Any, ...]] = []
        err: str | None = None
        while True:
            mtype, body = self._read_msg()
            if mtype == b"D":
                (ncols,) = struct.unpack("!H", body[:2])
                pos = 2
                row: list[Any] = []
                for _ in range(ncols):
                    (fl,) = struct.unpack("!i", body[pos : pos + 4])
                    pos += 4
                    if fl < 0:
                        row.append(None)
                    else:
                        raw = body[pos : pos + fl].decode("utf-8", errors="replace")
                        pos += fl
                        row.append(raw)
                rows.append(tuple(row))
            elif mtype == b"E":
                err = self._parse_err(body)
            elif mtype == b"Z":
                if err is not None:
                    raise RuntimeError(f"SQL error: {err} | query={sql[:120]}")
                return rows

    def execute(self, sql: str) -> None:
        self.query(sql)

    def close(self) -> None:
        try:
            self.sock.sendall(b"X" + struct.pack("!I", 4))
        except OSError:
            pass
        self.sock.close()


class EngineClient:
    """Uniform SQL interface over RizzDB (pgwire), PostgreSQL, or SQLite."""

    def __init__(self, kind: str, conn: Any, dialect: str):
        self.kind = kind
        self.conn = conn
        self.dialect = dialect  # "rizzdb", "postgres", or "sqlite"

    def query(self, sql: str) -> list[tuple[Any, ...]]:
        if self.dialect == "sqlite":
            cur = self.conn.execute(sql)
            return cur.fetchall()
        if isinstance(self.conn, PurePgWireClient):
            return self.conn.query(sql)
        with self.conn.cursor() as cur:
            cur.execute(sql)
            return cur.fetchall() if cur.description is not None else []

    def execute(self, sql: str) -> None:
        if self.dialect == "sqlite":
            self.conn.execute(sql)
            return
        if isinstance(self.conn, PurePgWireClient):
            self.conn.execute(sql)
            return
        with self.conn.cursor() as cur:
            cur.execute(sql)

    def begin(self) -> None:
        self.execute("BEGIN")

    def commit(self) -> None:
        self.execute("COMMIT")

    def rollback(self) -> None:
        self.execute("ROLLBACK")

    def close(self) -> None:
        self.conn.close()


def create_schema(db: EngineClient) -> None:
    col_suffix = " WITH (storage = 'column')" if db.dialect == "rizzdb" else ""
    int_t = "BIGINT" if db.dialect in ("rizzdb", "postgres") else "INTEGER"
    bool_t = "BOOL" if db.dialect in ("rizzdb", "postgres") else "INTEGER"
    ddls = [
        f"CREATE TABLE categories (id {int_t} PRIMARY KEY, slug TEXT NOT NULL, name TEXT NOT NULL)",
        (
            f"CREATE TABLE products (id {int_t} PRIMARY KEY, sku TEXT NOT NULL, name TEXT NOT NULL, "
            f"category_id {int_t} NOT NULL, brand TEXT NOT NULL, price_cents {int_t} NOT NULL, "
            f"stock {int_t} NOT NULL, in_stock {bool_t} NOT NULL, rating_tenths {int_t} NOT NULL){col_suffix}"
        ),
        (
            f"CREATE TABLE users (id {int_t} PRIMARY KEY, email TEXT NOT NULL, name TEXT NOT NULL, "
            f"city TEXT NOT NULL, role TEXT NOT NULL, status TEXT NOT NULL)"
        ),
        (
            f"CREATE TABLE warehouses (id {int_t} PRIMARY KEY, code TEXT NOT NULL, name TEXT NOT NULL, "
            f"city TEXT NOT NULL, country TEXT NOT NULL)"
        ),
        (
            f"CREATE TABLE orders (id {int_t} PRIMARY KEY, user_id {int_t} NOT NULL, status TEXT NOT NULL, "
            f"total_cents {int_t} NOT NULL, week {int_t} NOT NULL){col_suffix}"
        ),
        (
            f"CREATE TABLE order_items (id {int_t} PRIMARY KEY, order_id {int_t} NOT NULL, "
            f"product_id {int_t} NOT NULL, category_id {int_t} NOT NULL, qty {int_t} NOT NULL, "
            f"unit_price_cents {int_t} NOT NULL, line_total_cents {int_t} NOT NULL){col_suffix}"
        ),
        (
            f"CREATE TABLE shipments (id {int_t} PRIMARY KEY, order_id {int_t} NOT NULL, "
            f"warehouse_id {int_t} NOT NULL, carrier TEXT NOT NULL, tracking_no TEXT NOT NULL, "
            f"status TEXT NOT NULL, updated_at_ms {int_t} NOT NULL){col_suffix}"
        ),
        (
            f"CREATE TABLE order_events (id {int_t} PRIMARY KEY, order_id {int_t} NOT NULL, "
            f"from_status TEXT NOT NULL, to_status TEXT NOT NULL, actor TEXT NOT NULL, "
            f"note TEXT NOT NULL, created_at_ms {int_t} NOT NULL){col_suffix}"
        ),
        (
            f"CREATE TABLE inventory_movements (id {int_t} PRIMARY KEY, product_id {int_t} NOT NULL, "
            f"warehouse_id {int_t} NOT NULL, delta_qty {int_t} NOT NULL, reason TEXT NOT NULL, "
            f"ref_order_id {int_t} NOT NULL, created_at_ms {int_t} NOT NULL){col_suffix}"
        ),
        (
            f"CREATE TABLE reviews (id {int_t} PRIMARY KEY, product_id {int_t} NOT NULL, "
            f"user_id {int_t} NOT NULL, rating {int_t} NOT NULL, title TEXT NOT NULL, "
            f"body TEXT NOT NULL, verified_purchase {bool_t} NOT NULL, status TEXT NOT NULL, "
            f"created_at_ms {int_t} NOT NULL){col_suffix}"
        ),
    ]
    for ddl in ddls:
        db.execute(ddl)


def create_indexes(db: EngineClient) -> None:
    if db.dialect == "rizzdb":
        idxs = [
            "CREATE INDEX idx_prod_facets ON products USING BITMAP (category_id, brand, in_stock, rating_tenths)",
            "CREATE INDEX idx_prod_cat_rating ON products USING ORDERED (category_id, rating_tenths, id)",
            "CREATE INDEX idx_prod_stock ON products USING ORDERED (stock, id)",
            "CREATE INDEX idx_ord_user ON orders USING ORDERED (user_id, id)",
            "CREATE INDEX idx_ord_status ON orders USING BITMAP (status)",
            "CREATE INDEX idx_oi_order ON order_items USING ORDERED (order_id, id)",
            "CREATE INDEX idx_oi_cat ON order_items USING BITMAP (category_id)",
            "CREATE INDEX idx_ship_order ON shipments USING ORDERED (order_id, id)",
            "CREATE INDEX idx_ship_carrier ON shipments USING BITMAP (status, carrier)",
            "CREATE INDEX idx_rev_prod ON reviews USING ORDERED (product_id, id)",
            "CREATE INDEX idx_rev_status ON reviews USING BITMAP (status, rating)",
        ]
    else:
        idxs = [
            "CREATE INDEX idx_prod_cat_brand ON products (category_id, brand, in_stock, rating_tenths, id)",
            "CREATE INDEX idx_prod_stock ON products (stock, id)",
            "CREATE INDEX idx_ord_user ON orders (user_id, id)",
            "CREATE INDEX idx_ord_status ON orders (status)",
            "CREATE INDEX idx_oi_order ON order_items (order_id, id)",
            "CREATE INDEX idx_oi_cat ON order_items (category_id)",
            "CREATE INDEX idx_ship_order ON shipments (order_id, id)",
            "CREATE INDEX idx_ship_carrier ON shipments (status, carrier)",
            "CREATE INDEX idx_rev_prod ON reviews (product_id, id)",
            "CREATE INDEX idx_rev_status ON reviews (status, rating)",
        ]
    for ddl in idxs:
        db.execute(ddl)


def seed_eshop(
    db: EngineClient,
    n_products: int,
    n_users: int,
    n_orders: int,
    seed: int = 42,
) -> dict[str, int]:
    rng = random.Random(seed)
    bool_v = (
        (lambda b: "1" if b else "0")
        if db.dialect == "sqlite"
        else (lambda b: "true" if b else "false")
    )
    base_ts = 1_760_000_000_000

    db.begin()
    for cid, slug, name in CATEGORIES:
        db.execute(f"INSERT INTO categories VALUES ({cid}, {sql_lit(slug)}, {sql_lit(name)})")
    for wid, code, name, city, country in WAREHOUSES:
        db.execute(
            f"INSERT INTO warehouses VALUES ({wid}, {sql_lit(code)}, {sql_lit(name)}, "
            f"{sql_lit(city)}, {sql_lit(country)})"
        )
    db.commit()

    prod_meta: list[tuple[int, int]] = []
    batch = 500
    for start in range(0, n_products, batch):
        db.begin()
        for i in range(start, min(start + batch, n_products)):
            pid = i + 1
            cat_id = (i % len(CATEGORIES)) + 1
            brand = BRANDS[rng.randrange(len(BRANDS))]
            price = 4_900 + rng.randrange(250) * 1_000
            stock = 0 if rng.randrange(12) == 0 else (20 + rng.randrange(200))
            in_stock = stock > 0
            rating = 30 + rng.randrange(21)
            sku = f"RZ-{cat_id:02d}-{pid:06d}"
            name = f"{brand} Model {pid}"
            prod_meta.append((cat_id, price))
            db.execute(
                f"INSERT INTO products VALUES ({pid}, {sql_lit(sku)}, {sql_lit(name)}, "
                f"{cat_id}, {sql_lit(brand)}, {price}, {stock}, {bool_v(in_stock)}, {rating})"
            )
        db.commit()

    for start in range(0, n_users, batch):
        db.begin()
        for i in range(start, min(start + batch, n_users)):
            uid = i + 1
            city = CITIES[rng.randrange(len(CITIES))]
            role = "admin" if uid <= 3 else ("staff" if uid <= 10 else "customer")
            db.execute(
                f"INSERT INTO users VALUES ({uid}, {sql_lit(f'u{uid}@rizz.dev')}, "
                f"{sql_lit(f'User #{uid}')}, {sql_lit(city)}, {sql_lit(role)}, 'active')"
            )
        db.commit()

    next_item_id = 1
    next_ship_id = 1
    next_ev_id = 1
    paid_order_ids: list[int] = []
    for start in range(0, n_orders, batch):
        db.begin()
        for i in range(start, min(start + batch, n_orders)):
            oid = i + 1
            uid = rng.randrange(n_users) + 1
            status = ORDER_STATUSES[rng.randrange(len(ORDER_STATUSES))]
            if status == "paid":
                paid_order_ids.append(oid)
            week = rng.randrange(12)
            n_items = 1 + rng.randrange(3)
            total = 0
            for _ in range(n_items):
                pidx = rng.randrange(n_products)
                cat_id, unit_price = prod_meta[pidx]
                qty = 1 + rng.randrange(2)
                line = unit_price * qty
                total += line
                db.execute(
                    f"INSERT INTO order_items VALUES ({next_item_id}, {oid}, {pidx + 1}, "
                    f"{cat_id}, {qty}, {unit_price}, {line})"
                )
                next_item_id += 1
            db.execute(
                f"INSERT INTO orders VALUES ({oid}, {uid}, {sql_lit(status)}, {total}, {week})"
            )
            db.execute(
                f"INSERT INTO order_events VALUES ({next_ev_id}, {oid}, 'pending', "
                f"{sql_lit(status)}, 'system', 'seeded', {base_ts + oid * 1000})"
            )
            next_ev_id += 1
            if status in ("shipped", "delivered"):
                wh = (oid % len(WAREHOUSES)) + 1
                car = CARRIERS[rng.randrange(len(CARRIERS))]
                sh_st = "delivered" if status == "delivered" else "in_transit"
                db.execute(
                    f"INSERT INTO shipments VALUES ({next_ship_id}, {oid}, {wh}, "
                    f"{sql_lit(car)}, {sql_lit(f'RZ-{oid:07d}')}, {sql_lit(sh_st)}, "
                    f"{base_ts + oid * 1000})"
                )
                next_ship_id += 1
        db.commit()

    n_reviews = min(n_products * 2, 4_000)
    next_rev_id = 1
    for start in range(0, n_reviews, batch):
        db.begin()
        for i in range(start, min(start + batch, n_reviews)):
            pid = (i % n_products) + 1
            uid = rng.randrange(n_users) + 1
            rating = 3 + rng.randrange(3)
            ver = rng.randrange(10) < 8
            db.execute(
                f"INSERT INTO reviews VALUES ({next_rev_id}, {pid}, {uid}, {rating}, "
                f"'Solid product', 'Works great in daily engineering workflow.', "
                f"{bool_v(ver)}, 'published', {base_ts + next_rev_id * 1000})"
            )
            next_rev_id += 1
        db.commit()

    return {
        "next_order_id": n_orders + 1,
        "next_item_id": next_item_id,
        "next_ship_id": next_ship_id,
        "next_ev_id": next_ev_id,
        "next_mov_id": 1,
        "next_rev_id": next_rev_id,
        "paid_order_id_start": paid_order_ids[0] if paid_order_ids else 1,
        "paid_order_ids": len(paid_order_ids),
    }


def compute_fingerprint(db: EngineClient) -> dict[str, Any]:
    """Read-only deterministic fingerprint verified across all engines (both post-seed and post-workload)."""
    bool_true = "1" if db.dialect == "sqlite" else "true"
    cat_page = db.query(
        f"SELECT id, price_cents, rating_tenths FROM products "
        f"WHERE category_id = 1 AND brand = 'NordTech' AND in_stock = {bool_true} "
        f"ORDER BY rating_tenths DESC, id DESC LIMIT 10"
    )
    by_status = db.query(
        "SELECT status, COUNT(*) AS cnt, SUM(total_cents) AS rev "
        "FROM orders GROUP BY status ORDER BY status ASC"
    )
    by_cat = db.query(
        "SELECT c.id, c.name, SUM(oi.qty) AS units, SUM(oi.line_total_cents) AS rev "
        "FROM order_items oi JOIN categories c ON c.id = oi.category_id "
        "GROUP BY c.id, c.name ORDER BY c.id ASC"
    )
    low_stock = db.query("SELECT COUNT(*) AS c FROM products WHERE stock <= 10")
    shipments = db.query(
        "SELECT carrier, status, COUNT(*) AS cnt FROM shipments "
        "GROUP BY carrier, status ORDER BY carrier ASC, status ASC"
    )
    events = db.query("SELECT COUNT(*) AS cnt FROM order_events")
    movements = db.query(
        "SELECT COUNT(*) AS cnt, COALESCE(SUM(delta_qty), 0) AS net FROM inventory_movements"
    )
    reviews = db.query("SELECT COUNT(*) AS cnt, COALESCE(SUM(rating), 0) AS tot FROM reviews")
    return {
        "catalog_top10_ids": [int(r[0]) for r in cat_page],
        "orders_by_status": [(str(r[0]), int(r[1]), int(r[2])) for r in by_status],
        "revenue_by_category": [(int(r[0]), str(r[1]), int(r[2]), int(r[3])) for r in by_cat],
        "low_stock_count": int(low_stock[0][0]),
        "shipments_by_carrier": [(str(r[0]), str(r[1]), int(r[2])) for r in shipments],
        "order_events_count": int(events[0][0]),
        "inventory_movements": (int(movements[0][0]), int(movements[0][1])),
        "reviews_agg": (int(reviews[0][0]), int(reviews[0][1])),
    }


def run_workload(
    db: EngineClient,
    n_products: int,
    n_users: int,
    counters: dict[str, int],
    ops_per_scenario: int,
    seed: int = 101,
) -> dict[str, dict[str, float]]:
    rng = random.Random(seed)
    bool_v = (
        (lambda b: "1" if b else "0")
        if db.dialect == "sqlite"
        else (lambda b: "true" if b else "false")
    )
    bool_true = bool_v(True)
    results: dict[str, list[float]] = {
        "catalog_filter": [],
        "pdp_and_reviews": [],
        "checkout_hot_sku": [],
        "order_fulfillment": [],
        "inventory_restock": [],
        "review_submit": [],
        "admin_htap_dashboard": [],
    }

    # 1. Catalog filter + sort (storefront browse)
    for _ in range(ops_per_scenario):
        cat_id = (rng.randrange(len(CATEGORIES))) + 1
        brand = BRANDS[rng.randrange(len(BRANDS))]
        t0 = time.perf_counter()
        db.query(
            f"SELECT id, sku, name, price_cents, stock, rating_tenths "
            f"FROM products "
            f"WHERE category_id = {cat_id} AND brand = {sql_lit(brand)} AND in_stock = {bool_true} "
            f"ORDER BY rating_tenths DESC, id DESC LIMIT 24"
        )
        results["catalog_filter"].append((time.perf_counter() - t0) * 1000.0)

    # 2. PDP + joined reviews
    for _ in range(ops_per_scenario):
        pid = rng.randrange(n_products) + 1
        t0 = time.perf_counter()
        db.query(
            f"SELECT id, sku, name, price_cents, stock, rating_tenths FROM products WHERE id = {pid}"
        )
        db.query(
            f"SELECT r.id, r.rating, r.title, u.name "
            f"FROM reviews r JOIN users u ON u.id = r.user_id "
            f"WHERE r.product_id = {pid} AND r.status = 'published' "
            f"ORDER BY r.id DESC LIMIT 10"
        )
        results["pdp_and_reviews"].append((time.perf_counter() - t0) * 1000.0)

    # 3. Hot-SKU multi-table ACID checkout (top 20 hot SKUs receive 80% of checkouts)
    next_oid = counters["next_order_id"]
    next_iid = counters["next_item_id"]
    next_mid = counters["next_mov_id"]
    next_eid = counters["next_ev_id"]
    created_paid_orders: list[int] = []
    # Pre-stock hot SKUs so every checkout commits cleanly across engines.
    db.begin()
    for hot_pid in range(1, min(25, n_products + 1)):
        db.execute(f"UPDATE products SET stock = 5000, in_stock = {bool_true} WHERE id = {hot_pid}")
    db.commit()

    for i in range(ops_per_scenario):
        pid = (
            (rng.randrange(min(20, n_products)) + 1)
            if rng.randrange(10) < 8
            else (rng.randrange(n_products) + 1)
        )
        uid = rng.randrange(n_users) + 1
        ts = 1_765_000_000_000 + i * 100
        t0 = time.perf_counter()
        db.begin()
        row = db.query(f"SELECT category_id, price_cents, stock FROM products WHERE id = {pid}")[0]
        cat_id, price, stock = int(row[0]), int(row[1]), int(row[2])
        if stock >= 1:
            new_stock = stock - 1
            db.execute(
                f"UPDATE products SET stock = {new_stock}, in_stock = {bool_v(new_stock > 0)} WHERE id = {pid}"
            )
            oid = next_oid
            next_oid += 1
            db.execute(f"INSERT INTO orders VALUES ({oid}, {uid}, 'paid', {price}, 11)")
            db.execute(
                f"INSERT INTO order_items VALUES ({next_iid}, {oid}, {pid}, {cat_id}, 1, {price}, {price})"
            )
            next_iid += 1
            db.execute(
                f"INSERT INTO inventory_movements VALUES ({next_mid}, {pid}, 1, -1, 'order_checkout', {oid}, {ts})"
            )
            next_mid += 1
            db.execute(
                f"INSERT INTO order_events VALUES ({next_eid}, {oid}, 'pending', 'paid', 'bench', 'checkout', {ts})"
            )
            next_eid += 1
            created_paid_orders.append(oid)
        db.commit()
        results["checkout_hot_sku"].append((time.perf_counter() - t0) * 1000.0)

    # 4. Order fulfillment (paid -> shipped + shipment + audit event)
    next_sid = counters["next_ship_id"]
    for i, oid in enumerate(created_paid_orders[:ops_per_scenario]):
        wh = (oid % len(WAREHOUSES)) + 1
        car = CARRIERS[i % len(CARRIERS)]
        ts = 1_765_100_000_000 + i * 100
        t0 = time.perf_counter()
        db.begin()
        db.execute(f"UPDATE orders SET status = 'shipped' WHERE id = {oid}")
        db.execute(
            f"INSERT INTO shipments VALUES ({next_sid}, {oid}, {wh}, {sql_lit(car)}, "
            f"{sql_lit(f'RZ-FUL-{oid:07d}')}, 'in_transit', {ts})"
        )
        next_sid += 1
        db.execute(
            f"INSERT INTO order_events VALUES ({next_eid}, {oid}, 'paid', 'shipped', 'admin', 'dispatched', {ts})"
        )
        next_eid += 1
        db.commit()
        results["order_fulfillment"].append((time.perf_counter() - t0) * 1000.0)

    # 5. Inventory restock + movement ledger
    for i in range(ops_per_scenario):
        pid = rng.randrange(n_products) + 1
        wh = (i % len(WAREHOUSES)) + 1
        ts = 1_765_200_000_000 + i * 100
        t0 = time.perf_counter()
        db.begin()
        cur = int(db.query(f"SELECT stock FROM products WHERE id = {pid}")[0][0])
        new_stock = cur + 10
        db.execute(
            f"UPDATE products SET stock = {new_stock}, in_stock = {bool_true} WHERE id = {pid}"
        )
        db.execute(
            f"INSERT INTO inventory_movements VALUES ({next_mid}, {pid}, {wh}, 10, 'restock', 0, {ts})"
        )
        next_mid += 1
        db.commit()
        results["inventory_restock"].append((time.perf_counter() - t0) * 1000.0)

    # 6. Review submit + verified check + rating recompute
    next_rid = counters["next_rev_id"]
    for i in range(ops_per_scenario):
        pid = rng.randrange(min(100, n_products)) + 1
        uid = rng.randrange(n_users) + 1
        rating = 3 + (i % 3)
        ts = 1_765_300_000_000 + i * 100
        t0 = time.perf_counter()
        db.begin()
        ver_rows = db.query(
            f"SELECT oi.id FROM order_items oi JOIN orders o ON o.id = oi.order_id "
            f"WHERE o.user_id = {uid} AND oi.product_id = {pid} LIMIT 1"
        )
        verified = len(ver_rows) > 0
        db.execute(
            f"INSERT INTO reviews VALUES ({next_rid}, {pid}, {uid}, {rating}, "
            f"'Bench review', 'Consistent latency under load.', {bool_v(verified)}, 'published', {ts})"
        )
        next_rid += 1
        agg = db.query(
            f"SELECT COUNT(*) AS cnt, SUM(rating) AS tot FROM reviews "
            f"WHERE product_id = {pid} AND status = 'published'"
        )[0]
        cnt, tot = int(agg[0]), int(agg[1] or 0)
        new_r = max(10, min(50, (tot * 10 + cnt // 2) // max(cnt, 1)))
        db.execute(f"UPDATE products SET rating_tenths = {new_r} WHERE id = {pid}")
        db.commit()
        results["review_submit"].append((time.perf_counter() - t0) * 1000.0)

    # 7. Live Admin HTAP dashboard (zero-ETL analytical queries right after OLTP writes)
    htap_iters = max(10, ops_per_scenario // 4)
    for _ in range(htap_iters):
        t0 = time.perf_counter()
        db.query(
            "SELECT status, COUNT(*) AS cnt, SUM(total_cents) AS rev "
            "FROM orders GROUP BY status ORDER BY cnt DESC"
        )
        db.query(
            "SELECT c.name, SUM(oi.qty) AS units, SUM(oi.line_total_cents) AS rev "
            "FROM order_items oi JOIN categories c ON c.id = oi.category_id "
            "GROUP BY c.name ORDER BY rev DESC"
        )
        db.query(
            "SELECT carrier, COUNT(*) AS cnt FROM shipments GROUP BY carrier ORDER BY cnt DESC"
        )
        db.query("SELECT COUNT(*) AS c FROM products WHERE stock <= 10")
        results["admin_htap_dashboard"].append((time.perf_counter() - t0) * 1000.0)

    summary: dict[str, dict[str, float]] = {}
    for name, lats in results.items():
        s = sorted(lats)
        total_s = sum(lats) / 1000.0
        summary[name] = {
            "ops": len(lats),
            "p50_ms": round(percentile(s, 50.0), 3),
            "p95_ms": round(percentile(s, 95.0), 3),
            "p99_ms": round(percentile(s, 99.0), 3),
            "ops_per_sec": round(len(lats) / total_s, 1) if total_s > 0 else 0.0,
        }
    return summary


def export_otlp(endpoint: str, report: dict[str, Any]) -> None:
    """Emits benchmark scenario metrics & summary trace to an OTLP/HTTP JSON collector."""
    base = endpoint.rstrip("/")
    now_ns = time.time_ns()
    trace_id = secrets.token_hex(16)
    root_id = secrets.token_hex(8)
    spans = [
        {
            "traceId": trace_id,
            "spanId": root_id,
            "name": "eshop_crossdb_benchmark",
            "kind": 1,
            "startTimeUnixNano": str(now_ns - 1_000_000),
            "endTimeUnixNano": str(now_ns),
            "status": {"code": 1},
            "attributes": [
                {
                    "key": "benchmark.results_agree",
                    "value": {"boolValue": bool(report["results_agree"])},
                },
            ],
        }
    ]
    metric_points = []
    for engine, info in report["engines"].items():
        for sc_name, stats in info["scenarios"].items():
            dur_ns = max(1_000, int(stats["p50_ms"] * 1_000_000))
            spans.append(
                {
                    "traceId": trace_id,
                    "spanId": secrets.token_hex(8),
                    "parentSpanId": root_id,
                    "name": f"{engine}.{sc_name}",
                    "kind": 3,
                    "startTimeUnixNano": str(now_ns - dur_ns),
                    "endTimeUnixNano": str(now_ns),
                    "status": {"code": 1},
                    "attributes": [
                        {"key": "db.system", "value": {"stringValue": engine}},
                        {"key": "benchmark.scenario", "value": {"stringValue": sc_name}},
                        {"key": "benchmark.p50_ms", "value": {"doubleValue": stats["p50_ms"]}},
                        {"key": "benchmark.p99_ms", "value": {"doubleValue": stats["p99_ms"]}},
                    ],
                }
            )
            metric_points.append(
                {
                    "timeUnixNano": str(now_ns),
                    "asDouble": stats["p50_ms"],
                    "attributes": [
                        {"key": "engine", "value": {"stringValue": engine}},
                        {"key": "scenario", "value": {"stringValue": sc_name}},
                    ],
                }
            )
    traces_payload = {
        "resourceSpans": [
            {
                "resource": {
                    "attributes": [
                        {"key": "service.name", "value": {"stringValue": "eshop-crossdb-bench"}}
                    ]
                },
                "scopeSpans": [{"scope": {"name": "rizzdb-bench"}, "spans": spans}],
            }
        ]
    }
    metrics_payload = {
        "resourceMetrics": [
            {
                "resource": {
                    "attributes": [
                        {"key": "service.name", "value": {"stringValue": "eshop-crossdb-bench"}}
                    ]
                },
                "scopeMetrics": [
                    {
                        "scope": {"name": "rizzdb-bench"},
                        "metrics": [
                            {
                                "name": "eshop.bench.p50_ms",
                                "unit": "ms",
                                "gauge": {"dataPoints": metric_points},
                            }
                        ],
                    }
                ],
            }
        ]
    }
    for path, payload in [("/v1/traces", traces_payload), ("/v1/metrics", metrics_payload)]:
        req = urllib.request.Request(
            f"{base}{path}",
            data=json.dumps(payload).encode("utf-8"),
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        with urllib.request.urlopen(req, timeout=10) as resp:
            if resp.status >= 300:
                raise RuntimeError(f"OTLP export to {path} failed with HTTP {resp.status}")


def open_pg_connection(host: str, port: int, user: str, database: str, password: str | None) -> Any:
    try:
        import psycopg  # type: ignore[import-not-found]

        dsn = f"host={host} port={port} user={user} dbname={database}"
        if password:
            dsn += f" password={password}"
        conn = psycopg.connect(dsn, autocommit=True)
        return conn
    except ImportError:
        return PurePgWireClient(host, port, user=user, database=database)


def find_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def wait_tcp(host: str, port: int, timeout_s: float = 15.0) -> None:
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        try:
            with socket.create_connection((host, port), timeout=0.5):
                return
        except OSError:
            time.sleep(0.1)
    raise RuntimeError(f"timed out waiting for {host}:{port}")


def format_markdown(report: dict[str, Any]) -> str:
    engines = list(report["engines"].keys())
    scenarios = [
        "catalog_filter",
        "pdp_and_reviews",
        "checkout_hot_sku",
        "order_fulfillment",
        "inventory_restock",
        "review_submit",
        "admin_htap_dashboard",
    ]
    lines = [
        (
            f"## Cross-DB E-Shop Domain Benchmark (`products={report['scale']['products']}`, "
            f"`users={report['scale']['users']}`, `orders={report['scale']['orders']}`, "
            f"`ops={report['scale']['ops_per_scenario']}`)"
        ),
        "",
        f"- **Results agree across engines:** `{report['results_agree']}`",
        "",
        "| Scenario | " + " | ".join(f"{e} p50 / p99 (ms)" for e in engines) + " |",
        "|---|" + "|".join("---:" for _ in engines) + "|",
    ]
    for sc in scenarios:
        cols = []
        for e in engines:
            st = report["engines"][e]["scenarios"][sc]
            cols.append(f"{st['p50_ms']:.3f} / {st['p99_ms']:.3f} ({st['ops_per_sec']:.0f} op/s)")
        lines.append(f"| `{sc}` | " + " | ".join(cols) + " |")
    return "\n".join(lines) + "\n"


def fingerprints_agree(fps: dict[str, dict[str, Any]]) -> bool:
    if len(fps) < 2:
        return True
    vals = list(fps.values())
    return all(v == vals[0] for v in vals[1:])


def _fp_hash(fp: dict[str, Any]) -> str:
    return hashlib.sha256(json.dumps(fp, sort_keys=True).encode()).hexdigest()[:16]


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument(
        "--engines",
        default="rizzdb-pgwire,sqlite",
        help="Comma-separated engines: rizzdb-pgwire,sqlite,postgres",
    )
    ap.add_argument("--rizzdb-server-bin", default="target/release/rizzdb-server")
    ap.add_argument("--pg-host", default=os.environ.get("PGHOST", "127.0.0.1"))
    ap.add_argument("--pg-port", type=int, default=int(os.environ.get("PGPORT", "5432")))
    ap.add_argument("--pg-user", default=os.environ.get("PGUSER", "postgres"))
    ap.add_argument("--pg-db", default=os.environ.get("PGDATABASE", "eshop_bench"))
    ap.add_argument("--pg-password", default=os.environ.get("PGPASSWORD"))
    ap.add_argument("--products", type=int, default=1000)
    ap.add_argument("--users", type=int, default=1000)
    ap.add_argument("--orders", type=int, default=3000)
    ap.add_argument("--ops", type=int, default=100)
    ap.add_argument("--out-json", default="")
    ap.add_argument("--otlp-endpoint", default="")
    args = ap.parse_args()

    engine_list = [e.strip() for e in args.engines.split(",") if e.strip()]
    report: dict[str, Any] = {
        "scale": {
            "products": args.products,
            "users": args.users,
            "orders": args.orders,
            "ops_per_scenario": args.ops,
        },
        "engines": {},
        "results_agree": True,
    }
    fingerprints: dict[str, dict[str, Any]] = {}
    post_fingerprints: dict[str, dict[str, Any]] = {}

    for eng in engine_list:
        if eng == "sqlite":
            with tempfile.TemporaryDirectory() as tmp:
                db_path = Path(tmp) / "eshop.sqlite"
                conn = sqlite3.connect(str(db_path), isolation_level=None)
                conn.execute("PRAGMA journal_mode=WAL")
                conn.execute("PRAGMA synchronous=FULL")
                client = EngineClient("sqlite", conn, "sqlite")
                t_seed = time.perf_counter()
                create_schema(client)
                counters = seed_eshop(client, args.products, args.users, args.orders)
                create_indexes(client)
                seed_ms = round((time.perf_counter() - t_seed) * 1000.0, 1)
                fp = compute_fingerprint(client)
                fingerprints[eng] = fp
                scenarios = run_workload(client, args.products, args.users, counters, args.ops)
                post_fp = compute_fingerprint(client)
                post_fingerprints[eng] = post_fp
                client.close()
                report["engines"][eng] = {
                    "version": f"SQLite {sqlite3.sqlite_version} (WAL, synchronous=FULL)",
                    "seed_ms": seed_ms,
                    "fingerprint_sha256": _fp_hash(fp),
                    "post_fingerprint_sha256": _fp_hash(post_fp),
                    "scenarios": scenarios,
                }
        elif eng == "rizzdb-pgwire":
            with tempfile.TemporaryDirectory() as tmp:
                port = find_free_port()
                proc = subprocess.Popen(
                    [
                        args.rizzdb_server_bin,
                        "--data",
                        tmp,
                        "--listen",
                        f"127.0.0.1:{port}",
                    ],
                    stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT,
                    text=True,
                )
                try:
                    wait_tcp("127.0.0.1", port)
                    conn = open_pg_connection("127.0.0.1", port, "postgres", "postgres", None)
                    client = EngineClient("rizzdb-pgwire", conn, "rizzdb")
                    t_seed = time.perf_counter()
                    create_schema(client)
                    counters = seed_eshop(client, args.products, args.users, args.orders)
                    create_indexes(client)
                    seed_ms = round((time.perf_counter() - t_seed) * 1000.0, 1)
                    fp = compute_fingerprint(client)
                    fingerprints[eng] = fp
                    scenarios = run_workload(client, args.products, args.users, counters, args.ops)
                    post_fp = compute_fingerprint(client)
                    post_fingerprints[eng] = post_fp
                    client.close()
                    driver_lbl = "pure-pgwire" if isinstance(conn, PurePgWireClient) else "psycopg3"
                    report["engines"][eng] = {
                        "version": f"RizzDB pgwire ({driver_lbl}, Sync WAL)",
                        "seed_ms": seed_ms,
                        "fingerprint_sha256": _fp_hash(fp),
                        "post_fingerprint_sha256": _fp_hash(post_fp),
                        "scenarios": scenarios,
                    }
                finally:
                    proc.terminate()
                    try:
                        proc.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        proc.kill()
        elif eng == "postgres":
            conn = open_pg_connection(
                args.pg_host, args.pg_port, args.pg_user, args.pg_db, args.pg_password
            )
            client = EngineClient("postgres", conn, "postgres")
            for tbl in [
                "reviews",
                "inventory_movements",
                "order_events",
                "shipments",
                "order_items",
                "orders",
                "warehouses",
                "users",
                "products",
                "categories",
            ]:
                client.execute(f"DROP TABLE IF EXISTS {tbl}")
            ver_row = client.query("SHOW server_version")
            pg_ver = str(ver_row[0][0]) if ver_row else "unknown"
            t_seed = time.perf_counter()
            create_schema(client)
            counters = seed_eshop(client, args.products, args.users, args.orders)
            create_indexes(client)
            client.execute("ANALYZE")
            seed_ms = round((time.perf_counter() - t_seed) * 1000.0, 1)
            fp = compute_fingerprint(client)
            fingerprints[eng] = fp
            scenarios = run_workload(client, args.products, args.users, counters, args.ops)
            post_fp = compute_fingerprint(client)
            post_fingerprints[eng] = post_fp
            client.close()
            report["engines"][eng] = {
                "version": f"PostgreSQL {pg_ver} (synchronous_commit=on)",
                "seed_ms": seed_ms,
                "fingerprint_sha256": _fp_hash(fp),
                "post_fingerprint_sha256": _fp_hash(post_fp),
                "scenarios": scenarios,
            }
        else:
            raise ValueError(f"unsupported engine: {eng}")

    seed_agree = fingerprints_agree(fingerprints)
    post_agree = fingerprints_agree(post_fingerprints)
    report["results_agree"] = seed_agree and post_agree
    if not seed_agree:
        report["fingerprint_diff"] = fingerprints
    if not post_agree:
        report["post_fingerprint_diff"] = post_fingerprints

    if args.otlp_endpoint:
        export_otlp(args.otlp_endpoint, report)

    if args.out_json:
        Path(args.out_json).write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")

    print(format_markdown(report))
    if not report["results_agree"]:
        print("ERROR: cross-engine fingerprints diverged!", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
