#!/usr/bin/env python3
"""TXN: SAVEPOINT before the first snapshot-using statement + lock-wait retry => engine assert.

Session B: BEGIN; SAVEPOINT s; UPDATE (blocks on A's row lock). A commits -> B's UPDATE hits
WriteConflict, and because no statement "used the snapshot" yet the server calls
Txn::rollback_to_fresh_snapshot(), which clears the transaction's savepoint stack while the
session still remembers savepoint "s". ROLLBACK TO SAVEPOINT s / RELEASE then act on a savepoint
the Txn no longer has.

Usage: python3 TXN-savepoint-retry-panic.py <port>
"""
import sys
import threading
import time

import psycopg

PORT = int(sys.argv[1])


def conn():
    return psycopg.connect(f"host=127.0.0.1 port={PORT} user=postgres dbname=postgres", autocommit=True,
                           cursor_factory=psycopg.ClientCursor)


def tryq(c, sql):
    try:
        cur = c.execute(sql)
        return ("ok", cur.fetchall() if cur.description is not None else cur.rowcount)
    except psycopg.Error as e:
        return ("err", e.sqlstate, str(e).strip()[:200])


a, b = conn(), conn()
for s in ("DROP TABLE IF EXISTS spr", "CREATE TABLE spr (id INT PRIMARY KEY, v INT NOT NULL)", "INSERT INTO spr VALUES (1, 0), (2, 0)"):
    a.execute(s)
a.execute("BEGIN")
a.execute("UPDATE spr SET v = 10 WHERE id = 1")
b.execute("BEGIN")
b.execute("SAVEPOINT s")
box = {}
th = threading.Thread(target=lambda: box.setdefault("r", tryq(b, "UPDATE spr SET v = v + 1 WHERE id = 1")))
th.start()
time.sleep(0.5)
a.execute("COMMIT")
th.join(10)
print("B: UPDATE after lock wait      ->", box.get("r"))
print("B: UPDATE spr id=2             ->", tryq(b, "UPDATE spr SET v = 99 WHERE id = 2"))
r = tryq(b, "ROLLBACK TO SAVEPOINT s")
print("B: ROLLBACK TO SAVEPOINT s     ->", r)
try:
    print("B: SELECT * (in txn)           ->", tryq(b, "SELECT * FROM spr ORDER BY id"))
    print("B: COMMIT                      ->", tryq(b, "COMMIT"))
except Exception as e:  # connection dropped
    print("B: connection state            ->", type(e).__name__, str(e)[:200])
try:
    c = conn()
    print("fresh session: SELECT *        ->", tryq(c, "SELECT * FROM spr ORDER BY id"))
    print("fresh session: UPDATE id=1     ->", tryq(c, "UPDATE spr SET v = v + 100 WHERE id = 1"))
    print("fresh session: UPDATE id=2     ->", tryq(c, "UPDATE spr SET v = v + 100 WHERE id = 2"))
except Exception as e:
    print("fresh session failed           ->", type(e).__name__, str(e)[:200])
