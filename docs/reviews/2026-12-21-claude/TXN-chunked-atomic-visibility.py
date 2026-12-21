#!/usr/bin/env python3
"""TXN: atomic visibility of a chunked commit (ADR-0081) across access paths.

A large autocommit COPY into an FK child table commits through the chunked path while reader
threads repeatedly count the table through a full scan, the ordered index, the bitmap index and
the FTS index (each reader in one explicit transaction = one snapshot). Every snapshot must see
either 0 or all N rows of each COPY, identically on every path.

Usage: python3 TXN-chunked-atomic-visibility.py <port> [rows] [copies]
"""
import sys
import threading

import psycopg

PORT = int(sys.argv[1])
ROWS = int(sys.argv[2]) if len(sys.argv) > 2 else 12000
COPIES = int(sys.argv[3]) if len(sys.argv) > 3 else 3


def conn():
    return psycopg.connect(f"host=127.0.0.1 port={PORT} user=postgres dbname=postgres", autocommit=True,
                           cursor_factory=psycopg.ClientCursor)


a = conn()
for s in ("DROP TABLE IF EXISTS cav_child", "DROP TABLE IF EXISTS cav_parent",
          "CREATE TABLE cav_parent (id INT PRIMARY KEY)",
          "CREATE TABLE cav_child (id INT PRIMARY KEY, pid INT NOT NULL REFERENCES cav_parent(id), cat INT NOT NULL,"
          " tag TEXT NOT NULL, body TEXT NOT NULL, pad TEXT)",
          "CREATE INDEX cav_cat ON cav_child USING ORDERED (cat)",
          "CREATE INDEX cav_bm ON cav_child USING BITMAP (tag)",
          "CREATE INDEX cav_fts ON cav_child USING FULLTEXT (body)",
          "INSERT INTO cav_parent VALUES (1)"):
    a.execute(s)

stop = threading.Event()
bad = []
seen = set()
QUERIES = [
    ("scan", "SELECT count(*) FROM cav_child WHERE cat + 0 = 7"),
    ("ordered", "SELECT count(*) FROM cav_child WHERE cat = 7"),
    ("bitmap", "SELECT count(*) FROM cav_child WHERE tag = 'tagx'"),
    ("fts", "SELECT count(*) FROM cav_child WHERE fts_match('needle')"),
    ("all", "SELECT count(*) FROM cav_child"),
]


def reader():
    c = conn()
    while not stop.is_set():
        try:
            c.execute("BEGIN")
            got = tuple(c.execute(q).fetchall()[0][0] for _, q in QUERIES)
            c.execute("COMMIT")
        except psycopg.Error as e:
            bad.append(("error", e.sqlstate, str(e)))
            c.execute("ROLLBACK")
            continue
        seen.add(got)
        if len(set(got)) != 1 or got[0] % ROWS != 0:
            bad.append(got)


ts = [threading.Thread(target=reader) for _ in range(3)]
[t.start() for t in ts]
pad = "x" * 1000
for k in range(COPIES):
    with a.cursor() as cur:
        with cur.copy("COPY cav_child (id, pid, cat, tag, body, pad) FROM STDIN") as cp:
            for i in range(ROWS):
                cp.write_row((k * ROWS + i, 1, 7, "tagx", "needle hay", pad))
stop.set()
[t.join() for t in ts]
print("plans:", [(n, " | ".join(r[0].strip() for r in a.execute("EXPLAIN " + q).fetchall())) for n, q in QUERIES])
print("distinct snapshots observed:", sorted(seen))
print("final:", tuple(a.execute(q).fetchall()[0][0] for _, q in QUERIES))
print(f"{len(bad)} bad snapshots", bad[:10])
print("PASS" if not bad else "FAIL")
