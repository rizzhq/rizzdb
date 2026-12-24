#!/usr/bin/env python3
"""TXN: spurious 40P01 "deadlock detected" for transactions that lock exactly ONE row.

N sessions run `BEGIN; UPDATE t SET n = n + 1 WHERE k = 1; COMMIT` (or the documented
`SELECT ... FOR UPDATE` pattern). A single resource cannot deadlock, yet with >= 4 sessions most
attempts fail with 40P01. Cause: WaitGraph edges are captured when a waiter enqueues and are never
refreshed; the first-statement retry (`Txn::rollback_to_fresh_snapshot`) keeps the TxnId, so when
the retried transaction re-queues behind a waiter whose stale edge list still names it, the cycle
check fires.

Usage: python3 TXN-spurious-deadlock.py <port>
"""
import sys
import threading

import psycopg

PORT = int(sys.argv[1])


def conn():
    return psycopg.connect(f"host=127.0.0.1 port={PORT} user=postgres dbname=postgres", autocommit=True,
                           cursor_factory=psycopg.ClientCursor)


def run(label, stmts, n, ops=100):
    c0 = conn()
    c0.execute("DROP TABLE IF EXISTS sp")
    c0.execute("CREATE TABLE sp (k INT PRIMARY KEY, n INT NOT NULL)")
    c0.execute("INSERT INTO sp VALUES (1, 0)")
    errs, ok, lock = {}, [0], threading.Lock()

    def w():
        c = conn()
        for _ in range(ops):
            try:
                for s in stmts:
                    c.execute(s)
                with lock:
                    ok[0] += 1
            except psycopg.Error as e:
                with lock:
                    errs[e.sqlstate] = errs.get(e.sqlstate, 0) + 1
                c.execute("ROLLBACK")

    ts = [threading.Thread(target=w) for _ in range(n)]
    [t.start() for t in ts]
    [t.join() for t in ts]
    final = c0.execute("SELECT n FROM sp").fetchall()[0][0]
    print(f"{label:42s} sessions={n} attempts={n * ops} committed={ok[0]} final_n={final} errors={errs}", flush=True)


for n in (2, 3, 4, 8):
    run("BEGIN; UPDATE; COMMIT", ["BEGIN", "UPDATE sp SET n = n + 1 WHERE k = 1", "COMMIT"], n)
run("BEGIN; SELECT FOR UPDATE; UPDATE; COMMIT", ["BEGIN", "SELECT n FROM sp WHERE k = 1 FOR UPDATE", "UPDATE sp SET n = n + 1 WHERE k = 1", "COMMIT"], 8)
run("autocommit UPDATE (simple protocol)", ["UPDATE sp SET n = n + 1 WHERE k = 1"], 8)
