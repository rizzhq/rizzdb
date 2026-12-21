#!/usr/bin/env python3
"""TXN: direct-run bulk load (autocommit COPY, no FKs, > 4096 rows) vs concurrent transactions.

Usage: python3 TXN-bulk-load-isolation.py <port>
"""
import sys

import psycopg

PORT = int(sys.argv[1])
N = 20000


def conn():
    return psycopg.connect(f"host=127.0.0.1 port={PORT} user=postgres dbname=postgres", autocommit=True,
                           cursor_factory=psycopg.ClientCursor)


def tryq(c, sql):
    try:
        cur = c.execute(sql)
        return ("ok", cur.fetchall() if cur.description is not None else cur.rowcount)
    except psycopg.Error as e:
        return ("err", e.sqlstate, str(e).strip()[:120])


def setup(c, with_unique=False):
    tryq(c, "DROP TABLE IF EXISTS bl")
    c.execute("CREATE TABLE bl (id INT PRIMARY KEY, cat INT NOT NULL, tag TEXT NOT NULL" + (", u INT NOT NULL UNIQUE" if with_unique else ", u INT NOT NULL") + ")")
    c.execute("CREATE INDEX bl_cat ON bl USING ORDERED (cat)")
    c.execute("CREATE INDEX bl_bm ON bl USING BITMAP (tag)")
    c.execute("INSERT INTO bl SELECT g, 7, 'old', g FROM generate_series(1000001, 1003000) g")


def copy(c, rows, mid=None):
    try:
        with c.cursor() as cur:
            with cur.copy("COPY bl (id, cat, tag, u) FROM STDIN") as cp:
                for k, r in enumerate(rows):
                    if mid and k == len(rows) // 2:
                        mid()
                    cp.write_row(r)
            return ("ok", cur.statusmessage)
    except psycopg.Error as e:
        return ("err", e.sqlstate, str(e).strip()[:120])


COUNTS = ["SELECT count(*) FROM bl", "SELECT count(*) FROM bl WHERE cat = 7", "SELECT count(*) FROM bl WHERE cat + 0 = 7",
          "SELECT count(*) FROM bl WHERE tag = 'new'", "SELECT count(*) FROM bl WHERE tag || '' = 'new'",
          "SELECT count(*) FROM bl WHERE id = 5", "SELECT count(*) FROM bl WHERE id + 0 = 5"]


def counts(c):
    return [tryq(c, q)[1][0][0] for q in COUNTS]


a, b, r = conn(), conn(), conn()
rows = [(i, 7, "new", i) for i in range(1, N + 1)]

# 1. snapshot opened before the bulk load must not see it on any path
setup(a)
r.execute("BEGIN")
before = counts(r)
res = copy(a, rows)
during = counts(r)
r.execute("COMMIT")
after = counts(r)
print("1. reader snapshot across bulk load:", "PASS" if before == during else "FAIL", f"copy={res} before={before} same-snapshot-after-load={during} new-snapshot={after}")

# 2. concurrent autocommit insert of a PK that the COPY also contains, committed mid-stream
setup(a)
ins = {}
res = copy(a, rows, mid=lambda: ins.setdefault("r", tryq(b, "INSERT INTO bl VALUES (19999, 1, 'mid', -1)")))
dups = tryq(a, "SELECT id + 0, count(*) FROM bl GROUP BY id + 0 HAVING count(*) > 1")
pk = tryq(a, "SELECT id, tag FROM bl WHERE id = 19999")
sc = tryq(a, "SELECT id, tag FROM bl WHERE id + 0 = 19999")
print("2. PK inserted+committed during COPY stream:", "FAIL" if dups[1] or len(sc[1]) > 1 else "PASS", f"insert={ins.get('r')} copy={res} dups={dups} pk-path={pk} scan={sc}")

# 3. open txn inserted a PK (uncommitted) that the bulk load then loads; txn commits afterwards
setup(a)
b.execute("BEGIN")
r1 = tryq(b, "INSERT INTO bl VALUES (5, 1, 'txn', -5)")
res = copy(a, rows)
r2 = tryq(b, "COMMIT")
tryq(b, "ROLLBACK")
dups = tryq(a, "SELECT id + 0, count(*) FROM bl GROUP BY id + 0 HAVING count(*) > 1")
print("3. open txn's uncommitted PK vs bulk load:", "FAIL" if dups[1] else "PASS", f"txn-insert={r1} copy={res} txn-commit={r2} dups={dups} counts={counts(a)}")

# 4. open txn updated/deleted rows of the table, bulk load commits, txn commits
setup(a)
b.execute("BEGIN")
r1 = tryq(b, "UPDATE bl SET tag = 'upd' WHERE id = 1000001")
r1d = tryq(b, "DELETE FROM bl WHERE id = 1000002")
res = copy(a, rows)
r2 = tryq(b, "COMMIT")
tryq(b, "ROLLBACK")
print("4. open txn update/delete vs bulk load: INFO", f"upd={r1} del={r1d} copy={res} commit={r2}",
      "index==scan:", tryq(a, "SELECT count(*) FROM bl WHERE tag = 'upd'"), tryq(a, "SELECT count(*) FROM bl WHERE tag || '' = 'upd'"))

# 5. UNIQUE secondary index: duplicate u between bulk load and a concurrently committing txn
setup(a, with_unique=True)
b.execute("BEGIN")
r1 = tryq(b, "INSERT INTO bl VALUES (900000001, 1, 'txn', 77)")   # u = 77 also in the COPY (id 77)
res = copy(a, rows)
r2 = tryq(b, "COMMIT")
tryq(b, "ROLLBACK")
dups = tryq(a, "SELECT u + 0, count(*) FROM bl GROUP BY u + 0 HAVING count(*) > 1")
print("5. UNIQUE(u) open txn vs bulk load:", "FAIL" if dups[1] else "PASS", f"txn-insert={r1} copy={res} txn-commit={r2} dups={dups}")
setup(a, with_unique=True)
ins = {}
res = copy(a, rows, mid=lambda: ins.setdefault("r", tryq(b, "INSERT INTO bl VALUES (900000001, 1, 'mid', 19998)")))
dups = tryq(a, "SELECT u + 0, count(*) FROM bl GROUP BY u + 0 HAVING count(*) > 1")
print("6. UNIQUE(u) value committed during COPY stream:", "FAIL" if dups[1] else "PASS", f"insert={ins.get('r')} copy={res} dups={dups}")
