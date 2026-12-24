#!/usr/bin/env python3
"""TXN: FK violation (orphan child rows) when the child-inserting transaction commits through the
chunked path (ADR-0081: write set spilled above write_set_spill_bytes = 4 MiB) and a concurrent
transaction that deleted the referenced parent row commits AFTER it.

The chunked commit validates its own key references but never records them in the ConflictTable
(`record_chunked` keeps only row bitmaps + key tables), so the parent delete's
`index_referenced_after` check finds nothing.

SQL reachability: an autocommit `COPY child FROM STDIN` into a table with a FOREIGN KEY runs in a
plain transaction without a statement savepoint, so it spills and commits chunked.

Usage: python3 TXN-fk-chunked-commit-orphans.py <port> [rows] (default 12000 rows x ~1 KiB)
Control: with a small COPY (10 rows, single-frame commit) the parent delete fails with 40001.
"""
import sys

import psycopg

PORT = int(sys.argv[1])
ROWS = int(sys.argv[2]) if len(sys.argv) > 2 else 12000


def conn():
    return psycopg.connect(f"host=127.0.0.1 port={PORT} user=postgres dbname=postgres", autocommit=True)


def run(rows):
    a, b = conn(), conn()
    for s in ("DROP TABLE IF EXISTS fkc_child", "DROP TABLE IF EXISTS fkc_parent",
              "CREATE TABLE fkc_parent (id INT PRIMARY KEY)",
              "CREATE TABLE fkc_child (id INT PRIMARY KEY, pid INT NOT NULL REFERENCES fkc_parent(id), pad TEXT)",
              "INSERT INTO fkc_parent VALUES (1), (2)"):
        a.execute(s)
    # B: delete the parent inside an open transaction (no children exist yet)
    b.execute("BEGIN")
    b.execute("DELETE FROM fkc_parent WHERE id = 1")
    # A: autocommit COPY of child rows referencing parent 1; commits while B is still open
    pad = "x" * 1000
    with a.cursor() as cur:
        with cur.copy("COPY fkc_child (id, pid, pad) FROM STDIN") as cp:
            for i in range(rows):
                cp.write_row((i, 1, pad))
    try:
        b.execute("COMMIT")
        b_res = "COMMIT ok"
    except psycopg.Error as e:
        b_res = f"COMMIT failed {e.sqlstate}: {e}"
        b.execute("ROLLBACK")
    parents = a.execute("SELECT id FROM fkc_parent ORDER BY id").fetchall()
    orphans = a.execute(
        "SELECT count(*) FROM fkc_child c WHERE NOT EXISTS (SELECT 1 FROM fkc_parent p WHERE p.id = c.pid)"
    ).fetchall()[0][0]
    children = a.execute("SELECT count(*) FROM fkc_child").fetchall()[0][0]
    verdict = "FAIL (FK violated: orphan children committed)" if orphans else "PASS"
    print(f"copy rows={rows}: parent-delete {b_res}; parents={parents} children={children} orphans={orphans} -> {verdict}")


run(10)
run(ROWS)
