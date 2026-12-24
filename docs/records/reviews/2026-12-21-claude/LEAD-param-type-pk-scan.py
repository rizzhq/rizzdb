#!/usr/bin/env python3
"""Point queries lose the primary-key access path when the compared integer type differs.

`WHERE int_col = $1` plans `RowPointLookup` only when the parameter (or cast literal) has exactly
the column's integer type. psycopg 3 sends Python ints below 32768 as int2, so the default
`cur.execute("... WHERE id = %s", (77,))` on an INT or BIGINT key is a full `TableColumnsScan`,
and so is the matching UPDATE. Prints median latency and the EXPLAIN plan per case.

Usage: LEAD-param-type-pk-scan.py <port> [rows]     (fresh server, pip install "psycopg[binary]")
"""
import statistics
import sys
import time

import psycopg
from psycopg.types.numeric import Int4, Int8

PORT = int(sys.argv[1])
N = int(sys.argv[2]) if len(sys.argv) > 2 else 20000
c = psycopg.connect(f"postgres://127.0.0.1:{PORT}/rizzdb", autocommit=True)
for q in ("DROP TABLE IF EXISTS pt", "DROP TABLE IF EXISTS ptb",
          "CREATE TABLE pt (id INT PRIMARY KEY, v BIGINT NOT NULL)",
          "CREATE TABLE ptb (id BIGINT PRIMARY KEY, v BIGINT NOT NULL)"):
    c.execute(q)
with c.transaction():
    cur = c.cursor()
    cur.executemany("INSERT INTO pt VALUES (%s, 0)", [(i,) for i in range(N)])
    cur.executemany("INSERT INTO ptb VALUES (%s, 0)", [(i,) for i in range(N)])


def median_ms(sql, args, n=100):
    xs = []
    for _ in range(n):
        t0 = time.perf_counter()
        c.execute(sql, args).fetchall()
        xs.append(time.perf_counter() - t0)
    return statistics.median(xs) * 1000


def plan(sql, args):
    return " | ".join(r[0] for r in c.execute("EXPLAIN " + sql, args).fetchall())


CASES = [
    ("INT key, Python int 77 (sent as int2)", "SELECT v FROM pt WHERE id = %s", (77,)),
    ("INT key, Int4(77)", "SELECT v FROM pt WHERE id = %s", (Int4(77),)),
    ("INT key, Int8(77)", "SELECT v FROM pt WHERE id = %s", (Int8(77),)),
    ("INT key, $1::int", "SELECT v FROM pt WHERE id = %s::int", (77,)),
    ("INT key, literal 77", "SELECT v FROM pt WHERE id = 77", None),
    ("INT key, literal 77::bigint", "SELECT v FROM pt WHERE id = 77::bigint", None),
    ("BIGINT key, Python int 77 (sent as int2)", "SELECT v FROM ptb WHERE id = %s", (77,)),
    ("BIGINT key, Int8(77)", "SELECT v FROM ptb WHERE id = %s", (Int8(77),)),
    ("INT key, IN (Python ints)", "SELECT v FROM pt WHERE id IN (%s, %s)", (5, 6)),
    ("UPDATE INT key, Python int", "UPDATE pt SET v = v + 1 WHERE id = %s RETURNING v", (77,)),
    ("UPDATE INT key, Int4", "UPDATE pt SET v = v + 1 WHERE id = %s RETURNING v", (Int4(77),)),
]
print(f"rows={N}")
bad = 0
for name, sql, args in CASES:
    p = "" if sql.startswith("UPDATE") else plan(sql, args)
    bad += "TableColumnsScan" in p
    print(f"{median_ms(sql, args):9.3f} ms  {name:42s} {p}")
print("FAIL: %d point queries planned a full table scan" % bad if bad else "PASS")
