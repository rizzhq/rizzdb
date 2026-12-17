#!/usr/bin/env python3
"""The same synthetic data and queries on RizzDB, DuckDB, SQLite and ClickHouse.

Every engine is embedded in a process (no network), runs a query on one thread, and is timed
from the statement's text to all its rows in the caller's memory. RizzDB runs through
`rizzdb-sqlbench` (crates/rizzdb-bench), twice: tables row-primary (the default) and
column-primary. DuckDB and ClickHouse (chDB) need their Python packages (`duckdb`, `chdb`);
they are imported only by the engine that uses them.

    compare.py gen --out DATA [--rows 1000000] [--seed 1]
    compare.py build --data DATA --db DB [--engines a,b]
    compare.py run --data DATA --db DB --out results.jsonl [--engines a,b]
                   [--classes scan,serving,cold,write,mixed]
    compare.py report results.jsonl
    compare.py task          # a Cloud Run job task: the mode of CLOUD_RUN_TASK_INDEX

Classes: `scan` (aggregates, filters, GROUP BY, joins over the whole table), `serving` (point
and indexed reads; each repeat another key), `cold` (a fresh process per query: open, then
the first query), `write` (single-row commits, statements of 1000 and 5000 rows, updates and
deletes by key and by predicate, the engine's own bulk load) and `mixed` (reads timed while a
second thread writes at a fixed pace). The rows of every query are compared across the engines
(`digest`): a query whose rows differ has no ratio in the report. A `write` query's rows are
those of a check statement after its writes; a `mixed` query's rows depend on the moment and
are not compared.

The writing classes run on a copy of the engine's database, removed afterwards, with the
durability each engine would be deployed with for data that must survive a crash: RizzDB and
DuckDB as they are (a commit is synced to the log), SQLite in WAL mode with `synchronous=FULL`,
ClickHouse as it is (an insert is not synced: `fsync_after_insert = 0`).
"""

import argparse
import hashlib
import json
import os
import random
import re
import resource
import shutil
import sqlite3
import statistics
import subprocess
import sys
import threading
import time

ENGINES = ("rizzdb-row", "rizzdb-column", "duckdb", "sqlite", "clickhouse")
CLASSES = ("scan", "serving", "cold", "write", "mixed")
WRITING = ("write", "mixed")  # the classes that change the database: run on a copy of it
# The classes of the Cloud Run job: its file system is memory, where a write class would
# measure no disk and its copy of the database would count against the task's memory.
JOB_CLASSES = ("scan", "serving", "cold")
SQLBENCH = os.environ.get("RIZZDB_SQLBENCH", "rizzdb-sqlbench")

# ---- data --------------------------------------------------------------------------------------

# Column types: i integer, f float, t text, b boolean.
TABLES = {
    "dims": [("id", "i"), ("name", "t"), ("region", "t"), ("weight", "i")],
    "big_dims": [("id", "i"), ("name", "t"), ("segment", "t"), ("level", "i")],
    "facts": [
        ("id", "i"),
        ("dim_id", "i"),
        ("big_id", "i"),
        ("grp", "i"),
        ("ts", "i"),
        ("amount", "i"),
        ("qty", "i"),
        ("score", "f"),
        ("flag", "b"),
        ("status", "t"),
        ("tag", "t"),
        ("label", "t"),
        ("pad1", "i"),
        ("pad2", "i"),
        ("pad3", "t"),
        ("pad4", "t"),
    ],
}
# Secondary indexes, the same on every engine that has ordered indexes.
INDEXES = [
    ("facts_dim", "facts", ("dim_id", "id")),
    ("facts_grp_amount", "facts", ("grp", "amount", "id")),
    ("facts_ts", "facts", ("ts", "id")),
]
DIMS = 1000
BIG_DIMS = 100_000
STATUSES = ("new", "paid", "shipped", "delivered", "cancelled")
STATUS_WEIGHTS = (5, 15, 20, 50, 10)
WORDS = [
    f"{a}{b}"
    for a in ("al", "be", "ca", "do", "el", "fa", "go", "hi", "jo", "ku")
    for b in (
        "ba",
        "ce",
        "di",
        "fo",
        "gu",
        "ha",
        "je",
        "ki",
        "lo",
        "mu",
        "na",
        "pe",
        "qi",
        "ro",
        "su",
        "ta",
        "ve",
        "wi",
        "xo",
        "zu",
    )
]
TS0 = 1_700_000_000
AMOUNT_MAX = 1_000_000


def fact_row(i, rng):
    """Row `i` (from 1) of `facts`."""
    return (
        i,
        rng.randint(1, DIMS),
        rng.randint(1, BIG_DIMS),
        rng.randint(0, 9),
        TS0 + i * 60 + rng.randint(0, 3600),
        rng.randint(1, AMOUNT_MAX),
        rng.randint(1, 20),
        round(rng.random(), 4),
        "true" if rng.random() < 0.3 else "false",
        rng.choices(STATUSES, STATUS_WEIGHTS)[0],
        f"tag-{rng.randint(0, 999):04d}",
        f"item-{i} {rng.choice(WORDS)} {rng.choice(WORDS)}",
        rng.randint(0, 1 << 30),
        rng.randint(0, 99),
        f"pad-{rng.randint(0, 9999)}",
        rng.choice(WORDS) * 3,
    )


def table_rows(name, rows, seed):
    """The rows of table `name` for a `facts` table of `rows` rows."""
    rng = random.Random(f"{seed}/{name}")
    if name == "dims":
        for i in range(1, DIMS + 1):
            yield (i, f"dim-{i:04d}", f"region-{i % 10}", rng.randint(1, 100))
    elif name == "big_dims":
        for i in range(1, BIG_DIMS + 1):
            yield (i, f"big-{i:06d}", f"segment-{rng.randint(0, 19):02d}", rng.randint(1, 5))
    else:
        for i in range(1, rows + 1):
            yield fact_row(i, rng)


def generate(out, rows, seed):
    os.makedirs(out, exist_ok=True)
    for name in TABLES:
        with open(os.path.join(out, f"{name}.tsv"), "w", encoding="utf-8") as f:
            f.writelines("\t".join(map(str, row)) + "\n" for row in table_rows(name, rows, seed))
    with open(os.path.join(out, "meta.json"), "w", encoding="utf-8") as f:
        json.dump({"rows": rows, "seed": seed}, f)


def meta(data):
    with open(os.path.join(data, "meta.json"), encoding="utf-8") as f:
        return json.load(f)


# ---- queries -----------------------------------------------------------------------------------


def queries(rows, cls):
    """The queries of class `cls` for `rows` facts: (name, [statement, ...]). A serving query
    has one statement per repeat (another key each)."""
    rng = random.Random(f"queries/{rows}")
    if cls == "scan":
        sel = lambda share: max(1, int(AMOUNT_MAX * share))
        return [
            ("sum of one column", ["SELECT SUM(amount) AS s FROM facts"]),
            (
                "sum of three columns",
                ["SELECT SUM(amount) AS a, SUM(qty) AS q, MAX(ts) AS t FROM facts"],
            ),
            (
                "filter 0.01 %",
                [f"SELECT COUNT(*) AS n, SUM(qty) AS q FROM facts WHERE amount <= {sel(0.0001)}"],
            ),
            (
                "filter 1 %",
                [f"SELECT COUNT(*) AS n, SUM(qty) AS q FROM facts WHERE amount <= {sel(0.01)}"],
            ),
            (
                "filter 10 %",
                [f"SELECT COUNT(*) AS n, SUM(qty) AS q FROM facts WHERE amount <= {sel(0.1)}"],
            ),
            (
                "filter 50 %",
                [f"SELECT COUNT(*) AS n, SUM(qty) AS q FROM facts WHERE amount <= {sel(0.5)}"],
            ),
            ("two predicates", ["SELECT COUNT(*) AS n FROM facts WHERE flag = true AND qty >= 15"]),
            (
                "text equality",
                ["SELECT COUNT(*) AS n, SUM(amount) AS s FROM facts WHERE status = 'shipped'"],
            ),
            ("LIKE on a long text", ["SELECT COUNT(*) AS n FROM facts WHERE label LIKE '%kiba%'"]),
            (
                "group by 10 integers",
                ["SELECT grp, COUNT(*) AS n, SUM(amount) AS s FROM facts GROUP BY grp"],
            ),
            (
                "group by 5 texts",
                ["SELECT status, COUNT(*) AS n, AVG(amount) AS a FROM facts GROUP BY status"],
            ),
            (
                "group by 1000 texts",
                ["SELECT tag, COUNT(*) AS n, SUM(qty) AS q FROM facts GROUP BY tag"],
            ),
            (
                "group by 100k integers, top 10",
                [
                    (
                        "SELECT big_id, COUNT(*) AS n, SUM(amount) AS s FROM facts GROUP BY big_id "
                        "ORDER BY s DESC, big_id LIMIT 10"
                    )
                ],
            ),
            (
                "group by two keys",
                [
                    (
                        "SELECT grp, status, COUNT(*) AS n, MIN(amount) AS lo, MAX(amount) AS hi "
                        "FROM facts GROUP BY grp, status"
                    )
                ],
            ),
            (
                "top 10 by a column",
                ["SELECT id, amount FROM facts ORDER BY amount DESC, id LIMIT 10"],
            ),
            ("count distinct", ["SELECT COUNT(DISTINCT dim_id) AS n FROM facts"]),
            (
                "join to 1000 rows, group",
                [
                    (
                        "SELECT d.region, COUNT(*) AS n, SUM(f.amount) AS s FROM facts f JOIN dims d "
                        "ON d.id = f.dim_id GROUP BY d.region"
                    )
                ],
            ),
            (
                "join to 100k rows, group",
                [
                    (
                        "SELECT b.segment, COUNT(*) AS n, SUM(f.qty) AS q FROM facts f JOIN big_dims b "
                        "ON b.id = f.big_id GROUP BY b.segment"
                    )
                ],
            ),
            (
                "filtered join",
                [
                    (
                        "SELECT d.name, SUM(f.amount) AS s FROM facts f JOIN dims d ON d.id = f.dim_id "
                        f"WHERE f.amount <= {sel(0.01)} AND d.weight >= 90 GROUP BY d.name"
                    )
                ],
            ),
        ]
    if cls == "serving":
        n = 32
        ids = [rng.randint(1, rows) for _ in range(n)]
        dims = [rng.randint(1, DIMS) for _ in range(n)]
        times = [TS0 + rng.randint(1, rows) * 60 for _ in range(n)]
        groups = [rng.randint(0, 9) for _ in range(n)]
        lists = [sorted(rng.sample(range(1, rows + 1), 10)) for _ in range(n)]
        return [
            ("row by primary key", [f"SELECT * FROM facts WHERE id = {i}" for i in ids]),
            (
                "three columns by primary key",
                [f"SELECT id, amount, status FROM facts WHERE id = {i}" for i in ids],
            ),
            (
                "indexed equality, limit 20",
                [
                    f"SELECT id, amount, status FROM facts WHERE dim_id = {d} ORDER BY id LIMIT 20"
                    for d in dims
                ],
            ),
            (
                "indexed range, limit 50",
                [
                    f"SELECT id, ts, amount FROM facts WHERE ts >= {t} ORDER BY ts, id LIMIT 50"
                    for t in times
                ],
            ),
            (
                "filter, top 24 by amount",
                [
                    f"SELECT id, amount, label FROM facts WHERE grp = {g} ORDER BY amount DESC, id DESC LIMIT 24"
                    for g in groups
                ],
            ),
            (
                "ten rows by key list",
                [
                    f"SELECT id, amount FROM facts WHERE id IN ({', '.join(map(str, ids10))})"
                    for ids10 in lists
                ],
            ),
            (
                "row joined to its dimension",
                [
                    f"SELECT f.id, f.amount, d.name, d.region FROM facts f JOIN dims d ON d.id = f.dim_id "
                    f"WHERE f.id = {i}"
                    for i in ids
                ],
            ),
            (
                "indexed equality, aggregate",
                [
                    f"SELECT COUNT(*) AS n, SUM(amount) AS s FROM facts WHERE dim_id = {d}"
                    for d in dims
                ],
            ),
        ]
    if cls == "cold":
        i = rng.randint(1, rows)
        return [
            (
                "first query: aggregate",
                ["SELECT grp, COUNT(*) AS n, SUM(amount) AS s FROM facts GROUP BY grp"],
            ),
            ("first query: row by key", [f"SELECT * FROM facts WHERE id = {i}"]),
            (
                "first query: indexed range",
                [
                    f"SELECT id, ts, amount FROM facts WHERE ts >= {TS0 + i * 60} ORDER BY ts, id LIMIT 50"
                ],
            ),
        ]
    check = "SELECT COUNT(*) AS n, SUM(amount) AS a, SUM(qty) AS q FROM facts"
    if cls == "write":
        sel = lambda share: max(1, int(AMOUNT_MAX * share))
        new = iter(range(rows + 1, rows + 1_000_000))
        rows_sql = lambda n: ", ".join(fact_sql(next(new), rng) for _ in range(n))
        insert = lambda n: f"INSERT INTO facts VALUES {rows_sql(n)}"
        keys = rng.sample(range(1, rows + 1), 400)
        each = lambda sql: {"repeats": len(sql), "check": check}
        one = [insert(1) for _ in range(200)]
        thousand = [insert(WRITE_BATCH_1K_ROWS) for _ in range(WRITE_BATCH_1K_REPEATS)]
        five = [insert(WRITE_BATCH_5K_ROWS) for _ in range(WRITE_BATCH_5K_REPEATS)]
        update = [f"UPDATE facts SET amount = amount + 1 WHERE id = {k}" for k in keys[:200]]
        update_many = [f"UPDATE facts SET qty = qty + 1 WHERE amount <= {sel(0.01)}"] * 3
        delete = [f"DELETE FROM facts WHERE id = {k}" for k in keys[200:]]
        delete_many = [
            f"DELETE FROM facts WHERE amount > {sel(0.5 + 0.01 * k)} AND amount <= {sel(0.51 + 0.01 * k)}"
            for k in range(3)
        ]
        concurrent = [
            (
                f"insert a row, {w} writers at once",
                [insert(1) for _ in range(max(200, w * 64))],
                {"concurrent": w, "budget_ms": CONCURRENT_BUDGET_MS},
            )
            for w in CONCURRENT_WRITERS
        ]
        return [
            ("insert a row, a commit each", one, each(one)),
            ("insert 1000 rows in one statement", thousand, each(thousand)),
            ("insert 5000 rows in one statement", five, each(five)),
            ("update a row by key, a commit each", update, each(update)),
            ("update 1 % of the rows by a predicate", update_many, each(update_many)),
            ("delete a row by key, a commit each", delete, each(delete)),
            ("delete 1 % of the rows by a predicate", delete_many, each(delete_many)),
            *concurrent,
            (BULK_LOAD, [], {"build": True}),
        ]
    if cls == "mixed":
        n = 2048
        ids = [rng.randint(1, rows) for _ in range(n)]
        times = [TS0 + rng.randint(1, rows) * 60 for _ in range(n)]
        point = [f"SELECT * FROM facts WHERE id = {i}" for i in ids]
        ranged = [
            f"SELECT id, ts, amount FROM facts WHERE ts >= {t} ORDER BY ts, id LIMIT 50"
            for t in times
        ]
        group = ["SELECT grp, COUNT(*) AS n, SUM(amount) AS s FROM facts GROUP BY grp"]
        total = ["SELECT SUM(amount) AS s FROM facts"]
        new = iter(range(rows + 1, rows + 1_000_000))
        inserts = lambda: [
            f"INSERT INTO facts VALUES {fact_sql(next(new), rng)}" for _ in range(MIXED_WRITES)
        ]
        updates = lambda: [
            f"UPDATE facts SET amount = amount + 1 WHERE id = {rng.randint(1, rows)}"
            for _ in range(MIXED_WRITES)
        ]
        beside = lambda writes: {"background": writes, "pace_ms": MIXED_PACE_MS}
        return [
            ("row by primary key, inserts beside", point, beside(inserts())),
            ("indexed range, limit 50, inserts beside", ranged, beside(inserts())),
            ("row by primary key, updates beside", point, beside(updates())),
            ("group by 10 integers, inserts beside", group, beside(inserts())),
            ("sum of one column, updates beside", total, beside(updates())),
        ]
    raise ValueError(cls)


BULK_LOAD = "bulk load of the three tables"
WRITE_BATCH_1K_ROWS = 1000
WRITE_BATCH_5K_ROWS = 5000
WRITE_BATCH_1K_REPEATS = 5
WRITE_BATCH_5K_REPEATS = 4
# Concurrent single-row commits in the write class: 2, 8 and 32 connections at once, stopped
# after `CONCURRENT_BUDGET_MS` so slow engines still report a steady rate and tail latency.
CONCURRENT_WRITERS = (2, 8, 32)
CONCURRENT_BUDGET_MS = 3000
# A mixed query: a write starts every `MIXED_PACE_MS` at most (200 a second), for as long as
# the reads are measured (the plan's budget); `MIXED_WRITES` statements are more than that.
MIXED_PACE_MS = 5
MIXED_WRITES = 2000


def fact_sql(i, rng):
    """Row `i` of `facts` as the values of an INSERT."""
    types = [t for _, t in TABLES["facts"]]
    return (
        "("
        + ", ".join(f"'{v}'" if t == "t" else str(v) for t, v in zip(types, fact_row(i, rng)))
        + ")"
    )


PLANS = {  # class: warm-ups, measured repeats, the budget of one query in ms (`run_queries`)
    "scan": (2, 7, 4000),
    "serving": (2, 21, 4000),
    "cold": (0, 1, 0),
    "write": (0, 1, 0),  # each query states its repeats: every statement once
    "mixed": (2, 100_000, 3000),  # the reads repeat until the budget is spent
}


def plan(rows, cls, names=None):
    warmups, repeats, budget = PLANS[cls]
    qs = [
        {"name": q[0], "sql": q[1], **(q[2] if len(q) > 2 else {})}
        for q in queries(rows, cls)
        if names is None or q[0] in names
    ]
    return {
        "warmups": warmups,
        "repeats": repeats,
        "budget_ms": budget,
        "queries": qs,
        "writing": cls in WRITING,
    }


# ---- results -----------------------------------------------------------------------------------


def normal(v):
    """A value as every engine's result is compared: booleans as 0/1, numbers to nine
    significant digits, whole floats as integers."""
    if v is None:
        return None
    if isinstance(v, bool):
        return str(int(v))
    if isinstance(v, int):
        return str(v)
    if isinstance(v, float):
        if v == int(v) and abs(v) < 1e15:
            return str(int(v))
        return f"{v:.9g}"
    s = str(v)
    try:  # a decimal printed as text
        return normal(float(s)) if s[:1] in "-0123456789." and s.strip() == s else s
    except ValueError:
        return s


def digest(rows):
    """A hash of the rows in any order."""
    lines = sorted(json.dumps([normal(v) for v in row]) for row in rows)
    return hashlib.sha256("\n".join(lines).encode("utf-8")).hexdigest()[:16]


def is_read(sql):
    head = sql.lstrip()[:6].upper()
    return head == "SELECT" or head.startswith("WITH")


def background(execute, statements, pace_ms, stop, done):
    """The background statements of a mixed query, each once and in turn, a start every
    `pace_ms` at most, until `stop` or the last one (the first always runs). `done` gets the
    count, the seconds and the error, if any."""
    started, n, error = time.perf_counter(), 0, None
    try:
        for i, sql in enumerate(statements):
            if i > 0 and stop.is_set():
                break
            t = time.perf_counter()
            execute(sql)
            n += 1
            rest = pace_ms / 1000 - (time.perf_counter() - t)
            if rest > 0:
                time.sleep(rest)
    except Exception as e:  # noqa: BLE001 - an engine's own error type
        error = f"{type(e).__name__}: {e}"[:300]
    done.update(done=n, s=round(time.perf_counter() - started, 3), error=error)


def run_concurrent(beside, sql, writers, budget_ms, clock):
    """Runs `sql` partitioned across `writers` connections at once, synchronized at a barrier,
    stopping each worker past `budget_ms` (after at least one statement)."""
    if beside is None:
        raise RuntimeError("no second connection for concurrent statements")
    if writers < 1:
        raise RuntimeError("concurrent writers must be >= 1")
    conns = [beside() for _ in range(writers)]
    t0 = []
    barrier = threading.Barrier(writers, action=lambda: t0.append(clock()))
    per_worker = [[] for _ in range(writers)]
    errors = []

    def worker(tid, fn, mine):
        lat = per_worker[tid]
        try:
            barrier.wait()
            start = t0[0]
            for idx, stmt in enumerate(mine):
                if idx > 0 and budget_ms and (clock() - start) * 1000 >= budget_ms:
                    break
                t = clock()
                fn(stmt)
                lat.append(round((clock() - t) * 1000, 3))
        except Exception as e:  # noqa: BLE001 - an engine's own error type
            errors.append(f"{type(e).__name__}: {e}"[:300])

    threads = [
        threading.Thread(target=worker, args=(i, conns[i], sql[i::writers])) for i in range(writers)
    ]
    for th in threads:
        th.start()
    for th in threads:
        th.join()
    elapsed = round(max(clock() - t0[0], 0.0), 6) if t0 else 0.0
    if errors:
        raise RuntimeError(f"concurrent: {errors[0]}")
    times = [t for lat in per_worker for t in lat]
    return times, elapsed


def run_queries(execute, p, clock=time.perf_counter, beside=None):
    """Runs plan `p` with `execute(sql) -> rows`; one result per query. A query that is slow
    against the plan's `budget_ms` warms up less (until a quarter of the budget) and stops
    repeating once past the budget, with one reading at least. A query may state `warmups` and
    `repeats` of its own, a `check` statement (its rows are the query's, after the runs),
    `background` statements run by a thread through `beside()` while the query's own statements
    are timed, or `concurrent` writers running disjoint slices of `sql` at once through
    `beside()`."""
    out = []
    plan_budget = p.get("budget_ms") or 0
    for q in p["queries"]:
        if q.get("build"):
            continue  # the bulk load: `run_engine`
        budget = q.get("budget_ms", plan_budget) or 0
        if q.get("concurrent"):
            try:
                w = int(q["concurrent"])
                times, elapsed = run_concurrent(beside, q["sql"], w, budget, clock)
            except Exception as e:  # noqa: BLE001 - an engine's own error type
                out.append({"name": q["name"], "error": f"{type(e).__name__}: {e}"[:300]})
                continue
            out.append(
                {
                    "name": q["name"],
                    "ms": times,
                    "nrows": 0,
                    "concurrent": {"writers": w, "done": len(times), "s": elapsed},
                }
            )
            continue
        times, rows, started, k = [], [], clock(), 0
        warmups, repeats = q.get("warmups", p["warmups"]), q.get("repeats", p["repeats"])
        writer, stop, wrote = None, threading.Event(), {}
        try:
            if q.get("background"):
                if beside is None:
                    raise RuntimeError("no second connection for background statements")
                writer = threading.Thread(
                    target=background,
                    args=(beside(), q["background"], q.get("pace_ms", 0), stop, wrote),
                )
                writer.start()
            try:
                for measured in [False] * warmups + [True] * repeats:
                    spent = (clock() - started) * 1000
                    if budget and (
                        spent > budget / 4 if not measured else times and spent > budget
                    ):
                        if measured:
                            break
                        continue
                    t = clock()
                    got = execute(q["sql"][k % len(q["sql"])])
                    if measured:
                        times.append(round((clock() - t) * 1000, 3))
                    if k == 0:  # the rows compared are the first statement's on every engine
                        rows = got
                    k += 1
            finally:
                stop.set()
                if writer:
                    writer.join()
            if wrote.get("error"):
                raise RuntimeError(f"background: {wrote['error']}")
            if q.get("check"):
                rows = execute(q["check"])
        except Exception as e:  # noqa: BLE001 - an engine's own error type
            out.append({"name": q["name"], "error": f"{type(e).__name__}: {e}"[:300]})
            continue
        res = {"name": q["name"], "ms": times, "nrows": len(rows)}
        if writer:
            res["background"] = {"done": wrote["done"], "s": wrote["s"]}
        else:
            res["digest"] = digest(rows)
        out.append(res)
    return out


# ---- engines -----------------------------------------------------------------------------------

SQL_TYPES = {
    "rizzdb": {"i": "INT", "f": "FLOAT", "t": "TEXT", "b": "BOOL"},
    "duckdb": {"i": "BIGINT", "f": "DOUBLE", "t": "VARCHAR", "b": "BOOLEAN"},
    "sqlite": {"i": "INTEGER", "f": "REAL", "t": "TEXT", "b": "INTEGER"},
    "clickhouse": {"i": "Int64", "f": "Float64", "t": "String", "b": "Bool"},
}


def create_table(kind, name):
    cols = ", ".join(
        f"{c} {SQL_TYPES[kind][t]}"
        + (" PRIMARY KEY" if c == "id" and kind != "clickhouse" else " NOT NULL")
        for c, t in TABLES[name]
    )
    if kind == "clickhouse":
        return f"CREATE TABLE {name} ({cols}) ENGINE = MergeTree ORDER BY id"
    return f"CREATE TABLE {name} ({cols})"


def dir_bytes(path):
    if os.path.isfile(path):
        return os.path.getsize(path)
    return sum(os.path.getsize(os.path.join(d, f)) for d, _, fs in os.walk(path) for f in fs)


def peak_rss_kb():
    return resource.getrusage(resource.RUSAGE_SELF).ru_maxrss


def tsv(data, name):
    return os.path.join(data, f"{name}.tsv")


def parse_field(t, s):
    if t == "i":
        return int(s)
    if t == "f":
        return float(s)
    if t == "b":
        return 1 if s == "true" else 0
    return s


def tsv_rows(data, name):
    types = [t for _, t in TABLES[name]]
    with open(tsv(data, name), encoding="utf-8") as f:
        for line in f:
            yield [parse_field(t, s) for t, s in zip(types, line.rstrip("\n").split("\t"))]


class Rizz:
    def __init__(self, storage):
        self.storage = storage

    def build(self, data, db):
        work = db + ".build"
        os.makedirs(work, exist_ok=True)
        files = {
            "schema.sql": ";\n".join(create_table("rizzdb", n) for n in TABLES),
            "after.sql": ";\n".join(
                f"CREATE INDEX {n} ON {t} USING ORDERED ({', '.join(cols)})"
                for n, t, cols in INDEXES
            ),
        }
        for name, text in files.items():
            with open(os.path.join(work, name), "w", encoding="utf-8") as f:
                f.write(text)
        cmd = [
            SQLBENCH,
            "load",
            "--dir",
            db,
            "--storage",
            self.storage,
            "--schema",
            os.path.join(work, "schema.sql"),
            "--after",
            os.path.join(work, "after.sql"),
        ]
        for name, cols in TABLES.items():
            cmd += ["--table", f"{name}:{''.join(t for _, t in cols)}:{tsv(data, name)}"]
        subprocess.run(cmd, check=True, stdout=subprocess.DEVNULL)
        shutil.rmtree(work)

    def run(self, db, p, memory_mb):
        path = db + ".plan.json"
        with open(path, "w", encoding="utf-8") as f:
            json.dump({**p, "queries": [q for q in p["queries"] if not q.get("build")]}, f)
        cmd = [SQLBENCH, "run", "--dir", db, "--storage", self.storage, "--plan", path]
        if memory_mb:
            cmd += ["--memory-mb", str(memory_mb)]
        done = subprocess.run(cmd, check=True, stdout=subprocess.PIPE, text=True)
        os.remove(path)
        out = {"queries": []}
        for line in done.stdout.splitlines():
            r = json.loads(line)
            if "name" in r:
                if "rows" in r:
                    rows = r.pop("rows")
                    r.update(nrows=len(rows))
                    if (
                        "background" not in r and "concurrent" not in r
                    ):  # row count depends on the moment
                        r["digest"] = digest(rows)
                out["queries"].append(r)
            else:
                out.update(r)
        return out


class Duck:
    def build(self, data, db):
        import duckdb

        con = duckdb.connect(db)
        for name in TABLES:
            con.execute(create_table("duckdb", name))
            con.execute(
                f"COPY {name} FROM '{tsv(data, name)}' (DELIMITER '\t', HEADER false, QUOTE '')"
            )
        for n, t, cols in INDEXES:
            con.execute(f"CREATE INDEX {n} ON {t} ({', '.join(cols)})")
        con.execute("CHECKPOINT")
        con.close()

    def run(self, db, p, memory_mb):
        import duckdb

        config = {"threads": 1}
        if memory_mb:
            config["memory_limit"] = f"{memory_mb}MB"
        t = time.perf_counter()
        con = duckdb.connect(db, read_only=not p.get("writing"), config=config)
        open_ms = round((time.perf_counter() - t) * 1000, 3)

        def beside():  # a cursor is a connection of its own to the same database
            cur = con.cursor()
            return lambda sql: cur.execute(sql).fetchall()

        try:
            queries = run_queries(lambda sql: con.execute(sql).fetchall(), p, beside=beside)
            return {"open_ms": open_ms, "queries": queries}
        finally:
            con.close()


class Sqlite:
    def build(self, data, db):
        con = sqlite3.connect(db)
        for name, cols in TABLES.items():
            con.execute(create_table("sqlite", name))
            con.executemany(
                f"INSERT INTO {name} VALUES ({', '.join('?' * len(cols))})", tsv_rows(data, name)
            )
        for n, t, cols in INDEXES:
            con.execute(f"CREATE INDEX {n} ON {t} ({', '.join(cols)})")
        con.execute("ANALYZE")
        con.commit()
        con.close()

    def run(self, db, p, memory_mb):
        def connect():
            if not p.get("writing"):
                return sqlite3.connect(f"file:{db}?mode=ro", uri=True)
            # Every statement its own transaction, synced at its commit; a reader and a writer
            # do not block each other (WAL).
            con = sqlite3.connect(db, isolation_level=None, check_same_thread=False, timeout=60)
            con.execute("PRAGMA journal_mode = WAL").fetchall()
            con.execute("PRAGMA synchronous = FULL")
            return con

        t = time.perf_counter()
        con = connect()
        con.execute("SELECT COUNT(*) FROM dims").fetchall()  # the open reads the schema lazily
        open_ms = round((time.perf_counter() - t) * 1000, 3)
        others = []

        def beside():
            others.append(connect())
            return lambda sql: others[-1].execute(sql).fetchall()

        try:
            queries = run_queries(lambda sql: con.execute(sql).fetchall(), p, beside=beside)
            return {"open_ms": open_ms, "queries": queries}
        finally:
            for c in [con] + others:
                c.close()


class ClickHouse:
    def build(self, data, db):
        from chdb import session

        s = session.Session(db)
        for name in TABLES:
            s.query(create_table("clickhouse", name))
            s.query(f"INSERT INTO {name} SELECT * FROM file('{tsv(data, name)}', 'TSV')")
            s.query(f"OPTIMIZE TABLE {name} FINAL")
        s.close()

    def run(self, db, p, memory_mb):
        from chdb import session

        t = time.perf_counter()
        s = session.Session(db)
        s.query("SELECT count() FROM dims")
        open_ms = round((time.perf_counter() - t) * 1000, 3)
        settings = "max_threads = 1, output_format_json_quote_64bit_integers = 0"
        if memory_mb:
            settings += f", max_memory_usage = {memory_mb * 1024 * 1024}"

        def execute(sql):
            if is_read(sql):
                return json.loads(s.query(f"{sql} SETTINGS {settings}", "JSONCompact").bytes())[
                    "data"
                ]
            s.query(clickhouse_write(sql))
            return []

        return {"open_ms": open_ms, "queries": run_queries(execute, p, beside=lambda: execute)}


def clickhouse_write(sql):
    """A write statement as ClickHouse takes it: an UPDATE is a mutation of the table, waited
    for; INSERT and DELETE (a lightweight delete) as they are."""
    m = re.match(r"UPDATE (\w+) SET (.*) WHERE (.*)$", sql, re.DOTALL)
    if m:
        return f"ALTER TABLE {m[1]} UPDATE {m[2]} WHERE {m[3]} SETTINGS mutations_sync = 2"
    return sql


def engine(name):
    return {
        "rizzdb-row": lambda: Rizz("row"),
        "rizzdb-column": lambda: Rizz("column"),
        "duckdb": Duck,
        "sqlite": Sqlite,
        "clickhouse": ClickHouse,
    }[name]()


def db_path(db, name):
    return os.path.join(db, name)


def remove(path):
    """A database (a file or a directory) with the files an engine keeps beside it."""
    for p in [path] + [path + suffix for suffix in ("-wal", "-shm", ".wal", ".plan.json")]:
        if os.path.isdir(p):
            shutil.rmtree(p)
        elif os.path.exists(p):
            os.remove(p)


def run_engine(name, db, p, memory_mb, path=None, data=None):
    """One engine, one plan, in this process: the result with the process's peak memory. The
    database is `path` (a copy, for a plan that writes) or the engine's under `db`. A `build`
    query is the engine's own bulk load of `data` into a database of its own, timed whole."""
    out = engine(name).run(path or db_path(db, name), p, memory_mb)
    if data and any(q.get("build") for q in p["queries"]):
        scratch = (path or db_path(db, name)) + ".load"
        remove(scratch)
        t = time.perf_counter()
        engine(name).build(data, scratch)
        out["queries"].append(
            {"name": BULK_LOAD, "ms": [round((time.perf_counter() - t) * 1000, 3)], "nrows": 0}
        )
        remove(scratch)
    out.setdefault("peak_rss_kb", peak_rss_kb())
    out["disk_bytes"] = dir_bytes(db_path(db, name))
    return out


def run_fresh(name, db, cls, rows, memory_mb, names=None, data=None):
    """`run_engine` in a process of its own (its memory and its caches are its own). A class
    that writes runs on a copy of the engine's database, removed afterwards."""
    cmd = [
        sys.executable,
        os.path.abspath(__file__),
        "run-engine",
        "--engine",
        name,
        "--db",
        db,
        "--class",
        cls,
        "--rows",
        str(rows),
        "--memory-mb",
        str(memory_mb or 0),
    ]
    if names:
        cmd += ["--only", json.dumps(names)]
    work = None
    if cls in WRITING:
        source, work = db_path(db, name), db_path(db, name) + ".work"
        remove(work)
        if os.path.isdir(source):
            shutil.copytree(source, work, symlinks=True)  # ClickHouse links its tables relatively
        else:
            shutil.copyfile(source, work)
        cmd += ["--path", work]
        if data:
            cmd += ["--data", data]
    try:
        done = subprocess.run(cmd, stdout=subprocess.PIPE, text=True, check=False)
    finally:
        if work:
            remove(work)
    if done.returncode != 0:
        return {"error": f"exit {done.returncode}", "queries": []}
    return json.loads(done.stdout.splitlines()[-1])


def run_class(name, db, cls, rows, memory_mb, data=None):
    """The results of one engine and one class: `cold` runs each query in a fresh process."""
    if cls != "cold":
        return [run_fresh(name, db, cls, rows, memory_mb, data=data)]
    return [run_fresh(name, db, cls, rows, memory_mb, [q]) for q, _ in queries(rows, cls)]


# ---- report ------------------------------------------------------------------------------------


def collect(results):
    """{class: {query: {engine: [reading, ...] or {"error": ...}}}}, the digests by query, the
    per-engine figures, the background-write figures, and the concurrent-commit figures."""
    table, digests, figures, beside, conc = {}, {}, {}, {}, {}
    for r in results:
        eng, cls = r["engine"], r["class"]
        fig = figures.setdefault(eng, {"open_ms": [], "peak_rss_kb": [], "disk_bytes": None})
        if "open_ms" in r:
            fig["open_ms"].append(r["open_ms"])
        if r.get("peak_rss_kb"):
            fig["peak_rss_kb"].append(r["peak_rss_kb"])
        fig["disk_bytes"] = r.get("disk_bytes", fig["disk_bytes"])
        if r.get("error"):
            table.setdefault(cls, {}).setdefault("(the whole class)", {})[eng] = {
                "error": r["error"]
            }
        for q in r.get("queries", []):
            cell = table.setdefault(cls, {}).setdefault(q["name"], {})
            if "error" in q:
                cell[eng] = {"error": q["error"]}
                continue
            if not isinstance(cell.get(eng), list):
                cell[eng] = []
            # A warm class: the median of a task's repeats is one reading; cold: its one time.
            cell[eng].append(statistics.median(q["ms"]))
            if q.get("digest"):
                digests.setdefault((cls, q["name"]), {}).setdefault(q["digest"], []).append(eng)
            if q.get("background"):
                # The reads' 99th percentile and the background statements a second.
                tail = sorted(q["ms"])[min(len(q["ms"]) - 1, len(q["ms"]) * 99 // 100)]
                rate = q["background"]["done"] / max(q["background"]["s"], 1e-9)
                beside.setdefault((cls, q["name"]), {}).setdefault(eng, []).append((tail, rate))
            if q.get("concurrent"):
                # The commits' rows a second and 99th percentile latency.
                tail = sorted(q["ms"])[min(len(q["ms"]) - 1, len(q["ms"]) * 99 // 100)]
                rate = q["concurrent"]["done"] / max(q["concurrent"]["s"], 1e-9)
                conc.setdefault((cls, q["name"]), {}).setdefault(eng, []).append((tail, rate))
    return table, digests, figures, beside, conc


def fmt_ms(v):
    return f"{v:.3f}" if v < 1 else f"{v:.2f}" if v < 100 else f"{v:.0f}"


def report(results):
    table, digests, figures, beside, conc = collect(results)
    engines = [e for e in ENGINES if e in figures]
    lines = []
    for cls in CLASSES:
        if cls not in table:
            continue
        lines += [
            f"### {cls}",
            "",
            "| query | " + " | ".join(engines) + " | rows agree |",
            "| --- |" + " --- |" * (len(engines) + 1),
        ]
        for name, cell in table[cls].items():
            meds = {e: statistics.median(v) for e, v in cell.items() if isinstance(v, list)}
            best = min(meds.values()) if meds else None
            cols = []
            for e in engines:
                if e in meds:
                    ratio = meds[e] / best if best else 1
                    cols.append(
                        f"{fmt_ms(meds[e])} ({ratio:.1f}x)"
                        if ratio >= 1.05
                        else f"**{fmt_ms(meds[e])}**"
                    )
                elif e in cell:
                    cols.append("error")
                else:
                    cols.append("")
            groups = digests.get((cls, name), {})
            agree = "yes" if len(groups) == 1 else "no" if groups else ""
            if len(groups) > 1:
                agree += ": " + " / ".join(",".join(sorted(set(v))) for v in groups.values())
            lines.append(f"| {name} | " + " | ".join(cols) + f" | {agree} |")
        lines.append("")
        mixed = [(name, beside[(cls, name)]) for name in table[cls] if (cls, name) in beside]
        if mixed:
            lines += [
                f"### {cls}: the reads' 99th percentile (ms) and the writes done a second",
                "",
                "| query | " + " | ".join(engines) + " |",
                "| --- |" + " --- |" * len(engines),
            ]
            for name, cell in mixed:
                cols = []
                for e in engines:
                    if e in cell:
                        tail = statistics.median(t for t, _ in cell[e])
                        rate = statistics.median(r for _, r in cell[e])
                        cols.append(f"{fmt_ms(tail)}; {rate:.0f}/s")
                    else:
                        cols.append("")
                lines.append(f"| {name} | " + " | ".join(cols) + " |")
            lines.append("")
        grouped = [(name, conc[(cls, name)]) for name in table[cls] if (cls, name) in conc]
        if grouped:
            lines += [
                f"### {cls}: concurrent commits (rows/s; p99 ms)",
                "",
                "| query | " + " | ".join(engines) + " |",
                "| --- |" + " --- |" * len(engines),
            ]
            for name, cell in grouped:
                rates = {e: statistics.median(r for _, r in v) for e, v in cell.items()}
                best = max(rates.values()) if rates else None
                cols = []
                for e in engines:
                    if e in cell:
                        tail = statistics.median(t for t, _ in cell[e])
                        rate = rates[e]
                        label = (
                            f"**{rate:.0f}/s**" if best and rate >= best * 0.95 else f"{rate:.0f}/s"
                        )
                        cols.append(f"{label}; {fmt_ms(tail)} ms")
                    else:
                        cols.append("")
                lines.append(f"| {name} | " + " | ".join(cols) + " |")
            lines.append("")
    lines += [
        "### operation",
        "",
        "| engine | open (ms) | peak memory (MiB) | on disk (MiB) |",
        "| --- | --- | --- | --- |",
    ]
    for e in engines:
        f = figures[e]
        open_ms = fmt_ms(statistics.median(f["open_ms"])) if f["open_ms"] else ""
        rss = f"{max(f['peak_rss_kb']) / 1024:.0f}" if f["peak_rss_kb"] else ""
        disk = f"{f['disk_bytes'] / (1 << 20):.0f}" if f["disk_bytes"] else ""
        lines.append(f"| {e} | {open_ms} | {rss} | {disk} |")
    errors = [
        (r["engine"], r["class"], q["name"], q["error"])
        for r in results
        for q in r.get("queries", [])
        if "error" in q
    ]
    if errors:
        lines += ["", "### errors", ""] + [
            f"- {e}, {c}, {n}: {m}" for e, c, n, m in sorted(set(errors))
        ]
    return "\n".join(lines)


# ---- Cloud Run job -----------------------------------------------------------------------------

REPEATS = 3


def task_modes(engines=ENGINES, classes=JOB_CLASSES, repeats=REPEATS):
    """The (engine, class) of each task: every pair `repeats` times, the pairs interleaved."""
    return [(e, c) for _ in range(repeats) for c in classes for e in engines]


def task(index, data, db, memory_mb, out=sys.stdout):
    modes = task_modes()
    if index >= len(modes):
        raise SystemExit(f"task {index} outside {len(modes)} modes")
    name, cls = modes[index]
    rows = meta(data)["rows"]
    for r in run_class(name, db, cls, rows, memory_mb):
        r.update(
            bench=f"{name}/{cls}", engine=name, run=os.environ.get("BENCH_RUN", ""), task=index
        )
        r["class"] = cls
        out.write(json.dumps(r) + "\n")
        out.flush()


# ---- main --------------------------------------------------------------------------------------


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = parser.add_subparsers(dest="cmd", required=True)
    g = sub.add_parser("gen")
    g.add_argument("--out", required=True)
    g.add_argument("--rows", type=int, default=1_000_000)
    g.add_argument("--seed", type=int, default=1)
    for name in ("build", "run"):
        p = sub.add_parser(name)
        p.add_argument("--data", required=True)
        p.add_argument("--db", required=True)
        p.add_argument("--engines", default=",".join(ENGINES))
    p.add_argument("--classes", default=",".join(CLASSES))
    p.add_argument("--out", required=True)
    p.add_argument("--memory-mb", type=int, default=0)
    e = sub.add_parser("run-engine")
    e.add_argument("--engine", required=True)
    e.add_argument("--db", required=True)
    e.add_argument("--class", dest="cls", required=True)
    e.add_argument("--rows", type=int, required=True)
    e.add_argument("--memory-mb", type=int, default=0)
    e.add_argument("--only")
    e.add_argument("--path")
    e.add_argument("--data")
    r = sub.add_parser("report")
    r.add_argument("results")
    sub.add_parser("task")
    args = parser.parse_args(argv)
    if args.cmd == "gen":
        generate(args.out, args.rows, args.seed)
    elif args.cmd == "build":
        os.makedirs(args.db, exist_ok=True)
        for name in args.engines.split(","):
            t = time.perf_counter()
            engine(name).build(args.data, db_path(args.db, name))
            print(
                f"{name}: built in {time.perf_counter() - t:.1f} s, "
                f"{dir_bytes(db_path(args.db, name)) / (1 << 20):.0f} MiB",
                file=sys.stderr,
            )
    elif args.cmd == "run":
        rows = meta(args.data)["rows"]
        with open(args.out, "w", encoding="utf-8") as f:
            for cls in args.classes.split(","):
                for name in args.engines.split(","):
                    for res in run_class(name, args.db, cls, rows, args.memory_mb, data=args.data):
                        res.update(engine=name)
                        res["class"] = cls
                        f.write(json.dumps(res) + "\n")
                    print(f"{name}/{cls} done", file=sys.stderr)
    elif args.cmd == "run-engine":
        names = json.loads(args.only) if args.only else None
        print(
            json.dumps(
                run_engine(
                    args.engine,
                    args.db,
                    plan(args.rows, args.cls, names),
                    args.memory_mb,
                    path=args.path,
                    data=args.data,
                )
            )
        )
    elif args.cmd == "report":
        with open(args.results, encoding="utf-8") as f:
            print(report([json.loads(line) for line in f if line.strip()]))
    else:
        task(
            int(os.environ.get("CLOUD_RUN_TASK_INDEX", "0")),
            os.environ.get("BENCH_DATA", "/bench/data"),
            os.environ.get("BENCH_DB", "/bench/db"),
            int(os.environ.get("BENCH_MEMORY_MB", "0")),
        )
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
