#!/usr/bin/env python3
"""TXN: row-lock / deadlock-detector probes (SELECT ... FOR UPDATE/SHARE, DML row locks).

Usage: python3 TXN-locks.py <port> [test ...]
"""
import sys
import threading
import time
import traceback

import psycopg

PORT = int(sys.argv[1])
ONLY = set(sys.argv[2:])
RESULTS = []


def conn(**kw):
    c = psycopg.connect(f"host=127.0.0.1 port={PORT} user=postgres dbname=postgres", autocommit=True,
                        cursor_factory=psycopg.ClientCursor, **kw)
    return c


def q(c, sql):
    cur = c.execute(sql)
    return cur.fetchall() if cur.description is not None else cur.rowcount


def tryq(c, sql):
    t0 = time.time()
    try:
        return ("ok", q(c, sql), round(time.time() - t0, 2))
    except psycopg.Error as e:
        return ("err", e.sqlstate, str(e).strip().splitlines()[0][:90], round(time.time() - t0, 2))


def report(name, ok, detail=""):
    RESULTS.append((name, ok))
    print(f"{'PASS' if ok else 'FAIL'} {name} {detail}", flush=True)


def bg(c, sql):
    """Run sql on c in a thread; returns (thread, resultbox)."""
    box = {}
    th = threading.Thread(target=lambda: box.setdefault("r", tryq(c, sql)))
    th.start()
    return th, box


def setup(c, n=10):
    tryq(c, "ROLLBACK")
    tryq(c, "DROP TABLE IF EXISTS lk")
    q(c, "CREATE TABLE lk (id INT PRIMARY KEY, v INT NOT NULL)")
    q(c, f"INSERT INTO lk SELECT g, 0 FROM generate_series(1, {n}) g")


def t_deadlock_two():
    a, b = conn(), conn()
    setup(a)
    for s in (a, b):
        q(s, "SET lock_timeout = '20s'")
    q(a, "BEGIN")
    q(b, "BEGIN")
    q(a, "SELECT * FROM lk WHERE id = 1 FOR UPDATE")
    q(b, "SELECT * FROM lk WHERE id = 2 FOR UPDATE")
    th, box = bg(a, "SELECT * FROM lk WHERE id = 2 FOR UPDATE")
    time.sleep(0.5)
    r_b = tryq(b, "SELECT * FROM lk WHERE id = 1 FOR UPDATE")
    tryq(b, "ROLLBACK")
    th.join(25)
    r_a = box.get("r")
    tryq(a, "ROLLBACK")
    report("2-txn deadlock detected promptly", r_b[0] == "err" and r_b[1] == "40P01" and r_b[-1] < 2 and r_a and r_a[0] == "ok", f"b={r_b} a={r_a}")


def t_deadlock_three_and_upgrade():
    cs = [conn() for _ in range(3)]
    setup(cs[0])
    for i, c in enumerate(cs):
        q(c, "SET lock_timeout = '20s'")
        q(c, "BEGIN")
        q(c, f"UPDATE lk SET v = v + 1 WHERE id = {i + 1}")
    t1, b1 = bg(cs[0], "UPDATE lk SET v = v + 1 WHERE id = 2")
    time.sleep(0.3)
    t2, b2 = bg(cs[1], "UPDATE lk SET v = v + 1 WHERE id = 3")
    time.sleep(0.3)
    r3 = tryq(cs[2], "UPDATE lk SET v = v + 1 WHERE id = 1")
    tryq(cs[2], "ROLLBACK")
    t2.join(25)
    tryq(cs[1], "COMMIT")
    t1.join(25)
    tryq(cs[0], "COMMIT")
    report("3-txn deadlock cycle detected", r3[0] == "err" and r3[1] == "40P01" and r3[-1] < 2, f"closer={r3} t1={b1.get('r')} t2={b2.get('r')}")
    # shared -> exclusive upgrade deadlock
    a, b = cs[0], cs[1]
    setup(a)
    q(a, "BEGIN")
    q(b, "BEGIN")
    q(a, "SELECT * FROM lk WHERE id = 1 FOR SHARE")
    q(b, "SELECT * FROM lk WHERE id = 1 FOR SHARE")
    th, box = bg(a, "UPDATE lk SET v = 1 WHERE id = 1")
    time.sleep(0.5)
    r_b = tryq(b, "UPDATE lk SET v = 2 WHERE id = 1")
    tryq(b, "ROLLBACK")
    th.join(25)
    r_c = tryq(a, "COMMIT")
    v = q(a, "SELECT v FROM lk WHERE id = 1")
    report("share->exclusive upgrade deadlock detected", r_b[0] == "err" and r_b[1] == "40P01" and box.get("r", ("?",))[0] == "ok" and v == [(1,)],
           f"b={r_b} a={box.get('r')} commit={r_c[:2]} v={v}")


def t_lock_release_on_disconnect_and_errors():
    a, b = conn(), conn()
    setup(a)
    q(b, "SET lock_timeout = '10s'")
    # 1. abrupt disconnect of the holder
    h = conn()
    q(h, "BEGIN")
    q(h, "SELECT * FROM lk WHERE id = 1 FOR UPDATE")
    q(h, "UPDATE lk SET v = 5 WHERE id = 2")
    th, box = bg(b, "SELECT * FROM lk WHERE id IN (1, 2) FOR UPDATE")
    time.sleep(0.5)
    h.pgconn.finish()  # close the socket without Terminate/ROLLBACK
    th.join(15)
    r = box.get("r")
    report("locks released when the holder disconnects", r is not None and r[0] == "ok" and r[-1] < 5, f"waiter={r}")
    # 2. waiter that disconnects while queued must not block later requests
    h = conn()
    q(h, "BEGIN")
    q(h, "SELECT * FROM lk WHERE id = 3 FOR UPDATE")
    w = conn()
    q(w, "BEGIN")
    thw, boxw = bg(w, "SELECT * FROM lk WHERE id = 3 FOR UPDATE")
    time.sleep(0.5)
    w.pgconn.finish()
    time.sleep(0.5)
    q(h, "COMMIT")
    r = tryq(b, "SELECT * FROM lk WHERE id = 3 FOR UPDATE")
    thw.join(5)
    report("dead waiter does not block the queue", r[0] == "ok" and r[-1] < 5, f"next={r}")
    # 3. lock timeout of a waiter leaves the queue clean
    h = conn()
    q(h, "BEGIN")
    q(h, "SELECT * FROM lk WHERE id = 4 FOR UPDATE")
    q(b, "SET lock_timeout = '300ms'")
    q(b, "BEGIN")
    r1 = tryq(b, "SELECT * FROM lk WHERE id = 4 FOR UPDATE")
    tryq(b, "ROLLBACK")
    r2 = tryq(b, "SELECT * FROM lk WHERE id = 4 FOR UPDATE NOWAIT")
    r3 = tryq(b, "SELECT id FROM lk WHERE id IN (4, 5) ORDER BY id FOR UPDATE SKIP LOCKED")
    q(h, "COMMIT")
    r4 = tryq(b, "SELECT * FROM lk WHERE id = 4 FOR UPDATE NOWAIT")
    report("lock_timeout / NOWAIT / SKIP LOCKED", r1[:2] == ("err", "55P03") and r2[:2] == ("err", "55P03") and r3[:2] == ("ok", [(5,)]) and r4[0] == "ok",
           f"timeout={r1} nowait={r2} skip={r3} after_release={r4}")
    # 4. failed statement inside txn + ROLLBACK releases locks; statement error keeps earlier locks until rollback
    q(b, "SET lock_timeout = '500ms'")
    q(a, "BEGIN")
    q(a, "SELECT * FROM lk WHERE id = 6 FOR UPDATE")
    tryq(a, "SELECT 1/0")
    r_during = tryq(b, "SELECT * FROM lk WHERE id = 6 FOR UPDATE NOWAIT")
    q(a, "ROLLBACK")
    r_after = tryq(b, "SELECT * FROM lk WHERE id = 6 FOR UPDATE NOWAIT")
    # (PostgreSQL also releases locks when the transaction aborts, before the client's ROLLBACK.)
    report("failed txn's locks are free after ROLLBACK", r_after[0] == "ok", f"during-abort={r_during[:2]} after={r_after[:2]}")
    # 5. autocommit FOR UPDATE must not leak
    q(a, "SELECT * FROM lk WHERE id = 7 FOR UPDATE")
    r = tryq(b, "SELECT * FROM lk WHERE id = 7 FOR UPDATE NOWAIT")
    report("autocommit FOR UPDATE releases at statement end", r[0] == "ok", f"{r}")
    # 6. locks after ROLLBACK TO SAVEPOINT (PG releases locks taken after the savepoint)
    q(a, "BEGIN")
    q(a, "SAVEPOINT s")
    q(a, "SELECT * FROM lk WHERE id = 8 FOR UPDATE")
    q(a, "UPDATE lk SET v = 9 WHERE id = 9")
    q(a, "ROLLBACK TO SAVEPOINT s")
    r8 = tryq(b, "SELECT * FROM lk WHERE id = 8 FOR UPDATE NOWAIT")
    r9 = tryq(b, "UPDATE lk SET v = 1 WHERE id = 9")
    q(a, "COMMIT")
    print(f"INFO locks after ROLLBACK TO SAVEPOINT: for-update row={r8[:2]} updated row={r9[:2]} (PG: both free)")


def t_for_update_semantics():
    a, b = conn(), conn()
    setup(a)
    # waiter that is NOT on its first statement must fail with 40001 after the holder commits a change
    q(a, "BEGIN")
    q(a, "UPDATE lk SET v = 100 WHERE id = 1")
    q(b, "BEGIN")
    q(b, "SELECT count(*) FROM lk")
    th, box = bg(b, "SELECT v FROM lk WHERE id = 1 FOR UPDATE")
    time.sleep(0.5)
    q(a, "COMMIT")
    th.join(10)
    r = box.get("r")
    tryq(b, "ROLLBACK")
    report("FOR UPDATE waiter with older snapshot gets 40001 after holder commits", r is not None and r[:2] == ("err", "40001"), f"{r}")
    # first-statement waiter is retried on a fresh snapshot and must see the committed value
    q(a, "BEGIN")
    q(a, "UPDATE lk SET v = 200 WHERE id = 1")
    q(b, "BEGIN")
    th, box = bg(b, "SELECT v FROM lk WHERE id = 1 FOR UPDATE")
    time.sleep(0.5)
    q(a, "COMMIT")
    th.join(10)
    r = box.get("r")
    r2 = tryq(b, "UPDATE lk SET v = v + 1 WHERE id = 1")
    r3 = tryq(b, "COMMIT")
    v = q(a, "SELECT v FROM lk WHERE id = 1")
    report("first-statement FOR UPDATE waiter re-reads fresh snapshot", r is not None and r[:2] == ("ok", [(200,)]) and v == [(201,)], f"select={r} upd={r2[:2]} commit={r3[:2]} v={v}")
    # holder rolls back -> waiter proceeds with its snapshot
    q(a, "BEGIN")
    q(a, "UPDATE lk SET v = 999 WHERE id = 2")
    q(b, "BEGIN")
    q(b, "SELECT count(*) FROM lk")
    th, box = bg(b, "UPDATE lk SET v = v + 1 WHERE id = 2")
    time.sleep(0.5)
    q(a, "ROLLBACK")
    th.join(10)
    r3 = tryq(b, "COMMIT")
    v = q(a, "SELECT v FROM lk WHERE id = 2")
    report("waiter proceeds after holder rollback", box.get("r", ("?",))[0] == "ok" and v == [(1,)], f"{box.get('r')} commit={r3[:2]} v={v}")
    # FOR SHARE blocks writers, allows other sharers
    q(a, "BEGIN")
    q(a, "SELECT * FROM lk WHERE id = 3 FOR SHARE")
    q(b, "BEGIN")
    q(b, "SET lock_timeout = '300ms'")
    r_s = tryq(b, "SELECT * FROM lk WHERE id = 3 FOR SHARE")
    r_u = tryq(b, "UPDATE lk SET v = 1 WHERE id = 3")
    tryq(b, "ROLLBACK")
    r_d = tryq(b, "DELETE FROM lk WHERE id = 3")
    q(a, "COMMIT")
    q(b, "SET lock_timeout = 0")
    report("FOR SHARE: sharers ok, UPDATE/DELETE blocked", r_s[0] == "ok" and r_u[:2] == ("err", "55P03") and r_d[:2] == ("err", "55P03"), f"share={r_s[:2]} upd={r_u[:2]} del={r_d[:2]}")
    # FOR UPDATE must protect against a concurrent blind writer: locked row cannot be changed
    q(a, "BEGIN")
    q(a, "SELECT v FROM lk WHERE id = 4 FOR UPDATE")
    q(b, "SET lock_timeout = '300ms'")
    r_u = tryq(b, "UPDATE lk SET v = 5 WHERE id = 4")
    r_i = tryq(b, "INSERT INTO lk VALUES (4, 7) ON CONFLICT (id) DO UPDATE SET v = 7")
    r_a = tryq(a, "UPDATE lk SET v = v + 1 WHERE id = 4")
    r_c = tryq(a, "COMMIT")
    v = q(a, "SELECT v FROM lk WHERE id = 4")
    report("FOR UPDATE row protected from concurrent UPDATE / upsert", r_u[:2] == ("err", "55P03") and r_i[0] == "err" and r_c[0] == "ok" and v == [(1,)],
           f"upd={r_u[:2]} upsert={r_i[:3]} a.commit={r_c[:2]} v={v}")


def t_spurious_deadlock():
    """Single-row, single-statement autocommit transactions cannot deadlock; count 40P01."""
    c0 = conn()
    setup(c0, 1)
    N, OPS = 8, 150
    errs = {}
    ok = [0]
    lock = threading.Lock()

    def w(i):
        c = conn()
        for _ in range(OPS):
            r = tryq(c, "UPDATE lk SET v = v + 1 WHERE id = 1")
            with lock:
                if r[0] == "ok":
                    ok[0] += 1
                else:
                    errs[r[1]] = errs.get(r[1], 0) + 1
        c.close()

    ts = [threading.Thread(target=w, args=(i,)) for i in range(N)]
    [t.start() for t in ts]
    [t.join() for t in ts]
    v = q(c0, "SELECT v FROM lk WHERE id = 1")[0][0]
    report("no lost update on single-row counter", v == ok[0], f"v={v} ok={ok[0]}")
    report("no spurious 40P01 for single-row autocommit UPDATE (cannot deadlock)", errs.get("40P01", 0) == 0,
           f"{N} sessions x {OPS} updates: ok={ok[0]} errors={errs}")


def t_escalation():
    a, b = conn(), conn()
    setup(a, 70000)
    q(b, "SET lock_timeout = '500ms'")
    q(a, "BEGIN")
    r = tryq(a, "UPDATE lk SET v = v + 1 WHERE id <= 65000")
    # row > 65000 was not touched by A; after escalation to a table lock it is blocked too
    r_b = tryq(b, "UPDATE lk SET v = 5 WHERE id = 69999")
    r_s = tryq(b, "SELECT v FROM lk WHERE id = 69999")
    r_i = tryq(b, "INSERT INTO lk VALUES (80000, 1)")
    c = tryq(a, "COMMIT")
    r_b2 = tryq(b, "UPDATE lk SET v = 5 WHERE id = 69999")
    print(f"INFO escalation: big update={r} other-row update while held={r_b[:3]} read={r_s[:2]} insert={r_i[:2]} commit={c[:2]} after={r_b2[:2]}")
    # escalation against an existing row holder in another txn
    q(b, "BEGIN")
    q(b, "SELECT * FROM lk WHERE id = 69999 FOR UPDATE")
    q(a, "SET lock_timeout = '2s'")
    q(a, "BEGIN")
    r = tryq(a, "UPDATE lk SET v = v + 1 WHERE id <= 65000")
    r_b3 = tryq(b, "UPDATE lk SET v = 77 WHERE id = 69999")
    c_b = tryq(b, "COMMIT")
    c_a = tryq(a, "COMMIT")
    tryq(a, "ROLLBACK")
    v = q(a, "SELECT v FROM lk WHERE id = 69999")
    report("escalation honours an existing row holder", (r[0] == "err") or (c_b[0] == "ok" and v == [(77,)]), f"big update={r[:3]} holder upd={r_b3[:2]} holder commit={c_b[:2]} a.commit={c_a[:2]} v={v}")
    r = tryq(b, "UPDATE lk SET v = 1 WHERE id = 3")
    report("table lock released after commit/rollback", r[0] == "ok", f"{r}")


TESTS = {k[2:]: v for k, v in list(globals().items()) if k.startswith("t_")}
if __name__ == "__main__":
    for name, fn in TESTS.items():
        if ONLY and name not in ONLY:
            continue
        try:
            fn()
        except Exception:
            print(f"ERROR in {name}")
            traceback.print_exc()
    print(f"\n{len(RESULTS)} checks, {sum(1 for r in RESULTS if not r[1])} FAIL")
