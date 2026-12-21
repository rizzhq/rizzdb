#!/usr/bin/env python3
"""TXN: rows loaded by COPY inside an explicit transaction silently vanish from the COMMIT.

`COPY ... FROM STDIN` inside BEGIN does not mark the transaction's snapshot as used
(`SessionState::txn_snapshot_used`). If the next statement waits on a row lock and the holder
commits, the server treats it as a "first statement", calls `Txn::rollback_to_fresh_snapshot()`
(which clears the whole write set) and re-executes only that statement. COPY reported `COPY n`,
COMMIT succeeds, but the copied rows were never written.

Usage: python3 TXN-copy-lost-on-lock-retry.py <port>
"""
import sys
import threading
import time

import psycopg

PORT = int(sys.argv[1])


def conn():
    return psycopg.connect(f"host=127.0.0.1 port={PORT} user=postgres dbname=postgres", autocommit=True,
                           cursor_factory=psycopg.ClientCursor)


a, b, s = conn(), conn(), conn()
for q in ("DROP TABLE IF EXISTS cl_audit", "DROP TABLE IF EXISTS cl_acct",
          "CREATE TABLE cl_acct (id INT PRIMARY KEY, bal INT NOT NULL)",
          "CREATE TABLE cl_audit (id INT PRIMARY KEY, note TEXT)",
          "INSERT INTO cl_acct VALUES (1, 100)"):
    s.execute(q)

# A holds the row lock on the account
a.execute("BEGIN")
a.execute("UPDATE cl_acct SET bal = bal + 1 WHERE id = 1")

# B: one transaction = COPY 3 audit rows + update the account
b.execute("BEGIN")
with b.cursor() as cur:
    with cur.copy("COPY cl_audit (id, note) FROM STDIN") as cp:
        for i in range(3):
            cp.write_row((i, f"audit {i}"))
    print("B: COPY status           ->", cur.statusmessage)
print("B: rows visible in own txn ->", b.execute("SELECT count(*) FROM cl_audit WHERE note <> ''").fetchall()
      if False else "(not read, so the snapshot stays 'unused')")
box = {}


def upd():
    try:
        box["r"] = ("ok", b.execute("UPDATE cl_acct SET bal = bal - 10 WHERE id = 1").rowcount)
    except psycopg.Error as e:
        box["r"] = ("err", e.sqlstate, str(e))


th = threading.Thread(target=upd)
th.start()
time.sleep(0.5)
a.execute("COMMIT")          # B's UPDATE now sees a write conflict and is transparently retried
th.join(10)
print("B: UPDATE after lock wait ->", box.get("r"))
try:
    b.execute("COMMIT")
    print("B: COMMIT                ->", "ok")
except psycopg.Error as e:
    print("B: COMMIT                ->", e.sqlstate, e)
acct = s.execute("SELECT * FROM cl_acct").fetchall()
audit = s.execute("SELECT * FROM cl_audit ORDER BY id").fetchall()
print("after commit: cl_acct =", acct, " cl_audit =", audit)
print("PASS" if len(audit) == 3 else "FAIL: transaction committed the UPDATE but lost its 3 COPY rows (atomicity violated)")
