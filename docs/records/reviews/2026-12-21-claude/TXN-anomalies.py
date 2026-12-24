#!/usr/bin/env python3
"""TXN area: classic isolation anomaly probes against a running rizzdb-server.

Usage: python3 TXN-anomalies.py <port> [test-name ...]
Each test prints PASS / FAIL(<detail>) / INFO lines. Needs `pip install "psycopg[binary]"`.
"""
import sys
import threading
import time
import traceback

import psycopg

PORT = int(sys.argv[1]) if len(sys.argv) > 1 else 55201
ONLY = set(sys.argv[2:])


def conn():
    c = psycopg.connect(f"host=127.0.0.1 port={PORT} user=postgres dbname=postgres", autocommit=True)
    return c


def q(c, sql, params=None):
    cur = c.execute(sql, params)
    if cur.description is not None:
        return cur.fetchall()
    return cur.rowcount


def tryq(c, sql, params=None):
    try:
        return ("ok", q(c, sql, params))
    except psycopg.Error as e:
        return ("err", e.sqlstate, str(e).strip().splitlines()[0])


RESULTS = []


def report(name, ok, detail=""):
    RESULTS.append((name, ok, detail))
    print(f"{'PASS' if ok else 'FAIL'} {name} {detail}", flush=True)


def reset(c, *tables):
    for t in tables:
        tryq(c, "ROLLBACK")
        tryq(c, f"DROP TABLE IF EXISTS {t}")


# ---------------------------------------------------------------------------
def t_lost_update():
    a, b = conn(), conn()
    reset(a, "lu")
    q(a, "CREATE TABLE lu (id INT PRIMARY KEY, v INT)")
    q(a, "INSERT INTO lu VALUES (1, 0)")
    q(a, "BEGIN")
    q(b, "BEGIN")
    q(a, "SELECT v FROM lu WHERE id=1")
    q(b, "SELECT v FROM lu WHERE id=1")
    r1 = tryq(a, "UPDATE lu SET v = v + 1 WHERE id=1")
    r2 = tryq(b, "UPDATE lu SET v = v + 10 WHERE id=1")
    c1 = tryq(a, "COMMIT")
    c2 = tryq(b, "COMMIT")
    tryq(b, "ROLLBACK")
    v = q(a, "SELECT v FROM lu WHERE id=1")[0][0]
    both = c1[0] == "ok" and c2[0] == "ok" and r1[0] == "ok" and r2[0] == "ok"
    report("lost_update", not both, f"upd={r1},{r2} commit={c1},{c2} final={v}")


def t_update_vs_delete():
    a, b = conn(), conn()
    reset(a, "ud")
    q(a, "CREATE TABLE ud (id INT PRIMARY KEY, v INT)")
    q(a, "INSERT INTO ud VALUES (1, 0)")
    q(a, "BEGIN")
    q(b, "BEGIN")
    q(a, "SELECT 1 FROM ud")
    q(b, "SELECT 1 FROM ud")
    r1 = tryq(a, "DELETE FROM ud WHERE id=1")
    r2 = tryq(b, "UPDATE ud SET v = 5 WHERE id=1")
    c1 = tryq(a, "COMMIT")
    c2 = tryq(b, "COMMIT")
    tryq(b, "ROLLBACK")
    rows = q(a, "SELECT * FROM ud")
    both = all(x[0] == "ok" for x in (r1, r2, c1, c2))
    report("update_vs_delete", not both, f"{r1},{r2},{c1},{c2} rows={rows}")
    # delete then re-insert by other txn
    reset(a, "ud")
    q(a, "CREATE TABLE ud (id INT PRIMARY KEY, v INT)")
    q(a, "INSERT INTO ud VALUES (1, 0)")
    q(a, "BEGIN")
    q(b, "BEGIN")
    q(a, "SELECT 1 FROM ud")
    q(b, "SELECT 1 FROM ud")
    r1 = tryq(a, "DELETE FROM ud WHERE id=1")
    r2 = tryq(b, "DELETE FROM ud WHERE id=1")
    r3 = tryq(b, "INSERT INTO ud VALUES (1, 7)")
    c1 = tryq(a, "COMMIT")
    c2 = tryq(b, "COMMIT")
    tryq(b, "ROLLBACK")
    rows = q(a, "SELECT * FROM ud")
    both = all(x[0] == "ok" for x in (r1, r2, r3, c1, c2))
    report("delete_vs_delete_reinsert", not both, f"{r1},{r2},{r3},{c1},{c2} rows={rows}")


def t_dup_pk():
    a, b = conn(), conn()
    reset(a, "dp")
    q(a, "CREATE TABLE dp (id INT PRIMARY KEY, v TEXT)")
    q(a, "BEGIN")
    q(b, "BEGIN")
    q(a, "SELECT count(*) FROM dp")
    q(b, "SELECT count(*) FROM dp")
    r1 = tryq(a, "INSERT INTO dp VALUES (1, 'a')")
    r2 = tryq(b, "INSERT INTO dp VALUES (1, 'b')")
    c1 = tryq(a, "COMMIT")
    c2 = tryq(b, "COMMIT")
    tryq(b, "ROLLBACK")
    rows = q(a, "SELECT * FROM dp")
    both = all(x[0] == "ok" for x in (r1, r2, c1, c2))
    report("dup_pk_concurrent_insert", not both and len(rows) == 1, f"{r1},{r2},{c1},{c2} rows={rows}")


def t_dup_unique():
    for kind in ("UNIQUE constraint", "UNIQUE INDEX"):
        a, b = conn(), conn()
        reset(a, "du")
        if kind == "UNIQUE constraint":
            q(a, "CREATE TABLE du (id INT PRIMARY KEY, email TEXT UNIQUE)")
        else:
            q(a, "CREATE TABLE du (id INT PRIMARY KEY, email TEXT)")
            q(a, "CREATE UNIQUE INDEX du_email ON du USING ORDERED (email)")
        q(a, "BEGIN")
        q(b, "BEGIN")
        q(a, "SELECT count(*) FROM du")
        q(b, "SELECT count(*) FROM du")
        r1 = tryq(a, "INSERT INTO du VALUES (1, 'x@y')")
        r2 = tryq(b, "INSERT INTO du VALUES (2, 'x@y')")
        c1 = tryq(a, "COMMIT")
        c2 = tryq(b, "COMMIT")
        tryq(b, "ROLLBACK")
        rows = q(a, "SELECT * FROM du")
        both = all(x[0] == "ok" for x in (r1, r2, c1, c2))
        report(f"dup_unique_insert[{kind}]", not both and len(rows) == 1, f"{r1},{r2},{c1},{c2} rows={rows}")
        # update-into-same-key
        reset(a, "du")
        q(a, "CREATE TABLE du (id INT PRIMARY KEY, email TEXT UNIQUE)")
        q(a, "INSERT INTO du VALUES (1,'a'),(2,'b')")
        q(a, "BEGIN")
        q(b, "BEGIN")
        q(a, "SELECT count(*) FROM du")
        q(b, "SELECT count(*) FROM du")
        r1 = tryq(a, "UPDATE du SET email='z' WHERE id=1")
        r2 = tryq(b, "UPDATE du SET email='z' WHERE id=2")
        c1 = tryq(a, "COMMIT")
        c2 = tryq(b, "COMMIT")
        tryq(b, "ROLLBACK")
        rows = q(a, "SELECT * FROM du ORDER BY id")
        both = all(x[0] == "ok" for x in (r1, r2, c1, c2))
        report(f"dup_unique_update[{kind}]", not both, f"{r1},{r2},{c1},{c2} rows={rows}")
    # unique key swap: txn A frees key 'a' (delete) -> txn B, with OLD snapshot, cannot see free
    # txn A: update row1 email a->c ; txn B (snapshot before): insert email 'c'
    a, b = conn(), conn()
    reset(a, "du")
    q(a, "CREATE TABLE du (id INT PRIMARY KEY, email TEXT UNIQUE)")
    q(a, "INSERT INTO du VALUES (1,'a')")
    q(b, "BEGIN")
    q(b, "SELECT count(*) FROM du")
    q(a, "UPDATE du SET email='c' WHERE id=1")  # autocommit, commits after b's snapshot
    r2 = tryq(b, "INSERT INTO du VALUES (2,'c')")
    c2 = tryq(b, "COMMIT")
    tryq(b, "ROLLBACK")
    rows = q(a, "SELECT * FROM du ORDER BY id")
    emails = [r[1] for r in rows]
    report("dup_unique_vs_committed_after_snapshot", len(emails) == len(set(emails)), f"{r2},{c2} rows={rows}")


def t_dirty_nonrepeatable_phantom():
    a, b = conn(), conn()
    reset(a, "dr")
    q(a, "CREATE TABLE dr (id INT PRIMARY KEY, v INT)")
    q(a, "INSERT INTO dr VALUES (1, 10),(2,20)")
    q(a, "BEGIN")
    q(a, "UPDATE dr SET v = 99 WHERE id=1")
    q(a, "INSERT INTO dr VALUES (3, 30)")
    dirty = q(b, "SELECT id, v FROM dr ORDER BY id")
    report("dirty_read", dirty == [(1, 10), (2, 20)], f"{dirty}")
    q(b, "BEGIN")
    s1 = q(b, "SELECT id, v FROM dr ORDER BY id")
    q(a, "COMMIT")
    q(a, "DELETE FROM dr WHERE id=2")
    q(a, "INSERT INTO dr VALUES (4, 40)")
    s2 = q(b, "SELECT id, v FROM dr ORDER BY id")
    s3 = q(b, "SELECT count(*), sum(v) FROM dr WHERE v >= 0")
    s4 = q(b, "SELECT id, v FROM dr WHERE id IN (1,2,3,4) ORDER BY id")
    q(b, "COMMIT")
    report("non_repeatable_read+phantom", s1 == s2 == s4 == [(1, 10), (2, 20)] and s3 == [(2, 30)], f"{s1} {s2} {s3} {s4}")


def t_snapshot_time():
    # When is the snapshot taken: at BEGIN or first statement?
    a, b = conn(), conn()
    reset(a, "st")
    q(a, "CREATE TABLE st (id INT PRIMARY KEY, v INT)")
    q(b, "BEGIN")
    q(a, "INSERT INTO st VALUES (1,1)")
    s = q(b, "SELECT count(*) FROM st")
    q(b, "COMMIT")
    print(f"INFO snapshot_time: row committed after BEGIN before first stmt visible={s[0][0] == 1}")


def t_fk():
    for parent_first in (True, False):
        a, b = conn(), conn()
        reset(a, "fk_child", "fk_parent")
        q(a, "CREATE TABLE fk_parent (id INT PRIMARY KEY, n TEXT)")
        q(a, "CREATE TABLE fk_child (id INT PRIMARY KEY, pid INT REFERENCES fk_parent(id))")
        q(a, "INSERT INTO fk_parent VALUES (1,'p')")
        q(a, "BEGIN")
        q(b, "BEGIN")
        q(a, "SELECT count(*) FROM fk_parent")
        q(b, "SELECT count(*) FROM fk_parent")
        r1 = tryq(a, "DELETE FROM fk_parent WHERE id=1")
        r2 = tryq(b, "INSERT INTO fk_child VALUES (10, 1)")
        if parent_first:
            c1 = tryq(a, "COMMIT")
            c2 = tryq(b, "COMMIT")
        else:
            c2 = tryq(b, "COMMIT")
            c1 = tryq(a, "COMMIT")
        tryq(a, "ROLLBACK")
        tryq(b, "ROLLBACK")
        orphans = q(a, "SELECT c.id FROM fk_child c LEFT JOIN fk_parent p ON p.id=c.pid WHERE p.id IS NULL")
        par = q(a, "SELECT * FROM fk_parent")
        ch = q(a, "SELECT * FROM fk_child")
        report(f"fk_parent_delete_vs_child_insert[parent_first={parent_first}]", len(ch) == 0 or len(par) == 1,
               f"{r1},{r2},{c1},{c2} parent={par} child={ch}")
    # child update to point to parent deleted concurrently
    a, b = conn(), conn()
    reset(a, "fk_child", "fk_parent")
    q(a, "CREATE TABLE fk_parent (id INT PRIMARY KEY, n TEXT)")
    q(a, "CREATE TABLE fk_child (id INT PRIMARY KEY, pid INT REFERENCES fk_parent(id))")
    q(a, "INSERT INTO fk_parent VALUES (1,'p'),(2,'q')")
    q(a, "INSERT INTO fk_child VALUES (10,1)")
    q(a, "BEGIN")
    q(b, "BEGIN")
    q(a, "SELECT count(*) FROM fk_parent")
    q(b, "SELECT count(*) FROM fk_parent")
    r1 = tryq(a, "DELETE FROM fk_parent WHERE id=2")
    r2 = tryq(b, "UPDATE fk_child SET pid=2 WHERE id=10")
    c2 = tryq(b, "COMMIT")
    c1 = tryq(a, "COMMIT")
    tryq(a, "ROLLBACK")
    par = q(a, "SELECT id FROM fk_parent ORDER BY id")
    ch = q(a, "SELECT * FROM fk_child")
    ok = all(any(p[0] == c[1] for p in par) for c in ch)
    report("fk_parent_delete_vs_child_update", ok, f"{r1},{r2},{c1},{c2} parent={par} child={ch}")
    # parent UNIQUE key update vs child insert (FK referencing a UNIQUE column)
    a, b = conn(), conn()
    reset(a, "fk_child", "fk_parent")
    q(a, "CREATE TABLE fk_parent (id INT PRIMARY KEY, code TEXT UNIQUE)")
    q(a, "CREATE TABLE fk_child (id INT PRIMARY KEY, pcode TEXT REFERENCES fk_parent(code))")
    q(a, "INSERT INTO fk_parent VALUES (1,'A')")
    q(a, "BEGIN")
    q(b, "BEGIN")
    q(a, "SELECT count(*) FROM fk_parent")
    q(b, "SELECT count(*) FROM fk_parent")
    r1 = tryq(a, "UPDATE fk_parent SET code='B' WHERE id=1")
    r2 = tryq(b, "INSERT INTO fk_child VALUES (10,'A')")
    c2 = tryq(b, "COMMIT")
    c1 = tryq(a, "COMMIT")
    tryq(a, "ROLLBACK")
    par = q(a, "SELECT code FROM fk_parent")
    ch = q(a, "SELECT * FROM fk_child")
    ok = all(any(p[0] == c[1] for p in par) for c in ch)
    report("fk_parent_unique_update_vs_child_insert", ok, f"{r1},{r2},{c1},{c2} parent={par} child={ch}")
    # CASCADE: parent delete (cascade) vs concurrent child insert
    a, b = conn(), conn()
    reset(a, "fk_child", "fk_parent")
    q(a, "CREATE TABLE fk_parent (id INT PRIMARY KEY)")
    q(a, "CREATE TABLE fk_child (id INT PRIMARY KEY, pid INT REFERENCES fk_parent(id) ON DELETE CASCADE)")
    q(a, "INSERT INTO fk_parent VALUES (1)")
    q(a, "BEGIN")
    q(b, "BEGIN")
    q(a, "SELECT count(*) FROM fk_parent")
    q(b, "SELECT count(*) FROM fk_parent")
    r1 = tryq(a, "DELETE FROM fk_parent WHERE id=1")
    r2 = tryq(b, "INSERT INTO fk_child VALUES (10, 1)")
    c1 = tryq(a, "COMMIT")
    c2 = tryq(b, "COMMIT")
    tryq(b, "ROLLBACK")
    par = q(a, "SELECT id FROM fk_parent")
    ch = q(a, "SELECT * FROM fk_child")
    ok = all(any(p[0] == c[1] for p in par) for c in ch)
    report("fk_cascade_delete_vs_child_insert", ok, f"{r1},{r2},{c1},{c2} parent={par} child={ch}")
    # parent inserted in an uncommitted/rolled-back txn
    a, b = conn(), conn()
    reset(a, "fk_child", "fk_parent")
    q(a, "CREATE TABLE fk_parent (id INT PRIMARY KEY)")
    q(a, "CREATE TABLE fk_child (id INT PRIMARY KEY, pid INT REFERENCES fk_parent(id))")
    q(a, "BEGIN")
    q(a, "INSERT INTO fk_parent VALUES (5)")
    r2 = tryq(b, "INSERT INTO fk_child VALUES (10, 5)")
    q(a, "ROLLBACK")
    ch = q(a, "SELECT * FROM fk_child")
    report("fk_child_sees_uncommitted_parent", len(ch) == 0, f"{r2} child={ch}")


def t_on_conflict_counter():
    c0 = conn()
    reset(c0, "occ")
    q(c0, "CREATE TABLE occ (k INT PRIMARY KEY, n INT)")
    N_THREADS, N_OPS = 8, 150
    succ = [0] * N_THREADS
    errs = {}
    lock = threading.Lock()

    def worker(i):
        c = conn()
        for _ in range(N_OPS):
            r = tryq(c, "INSERT INTO occ VALUES (1, 1) ON CONFLICT (k) DO UPDATE SET n = occ.n + 1")
            if r[0] == "ok":
                succ[i] += 1
            else:
                with lock:
                    errs[r[1]] = errs.get(r[1], 0) + 1
        c.close()

    ts = [threading.Thread(target=worker, args=(i,)) for i in range(N_THREADS)]
    [t.start() for t in ts]
    [t.join() for t in ts]
    rows = q(c0, "SELECT k, n FROM occ")
    total = sum(succ)
    report("on_conflict_counter", rows == [(1, total)], f"rows={rows} successes={total} errs={errs}")
    # DO NOTHING on unique key across threads
    reset(c0, "ocn")
    q(c0, "CREATE TABLE ocn (id INT PRIMARY KEY, u INT UNIQUE)")
    ins = [0] * N_THREADS
    errs2 = {}

    def worker2(i):
        c = conn()
        for j in range(N_OPS):
            r = tryq(c, f"INSERT INTO ocn VALUES ({i * 100000 + j}, {j}) ON CONFLICT DO NOTHING")
            if r[0] == "ok":
                ins[i] += max(r[1], 0)
            else:
                with lock:
                    errs2[r[1]] = errs2.get(r[1], 0) + 1
        c.close()

    ts = [threading.Thread(target=worker2, args=(i,)) for i in range(N_THREADS)]
    [t.start() for t in ts]
    [t.join() for t in ts]
    cnt, dist = q(c0, "SELECT count(*), count(DISTINCT u) FROM ocn")[0]
    report("on_conflict_do_nothing_unique", cnt == dist == sum(ins), f"count={cnt} distinct={dist} reported_inserts={sum(ins)} errs={errs2}")


def t_counter_update():
    c0 = conn()
    reset(c0, "ctr")
    q(c0, "CREATE TABLE ctr (k INT PRIMARY KEY, n INT)")
    q(c0, "INSERT INTO ctr VALUES (1, 0)")
    N_THREADS, N_OPS = 8, 200
    succ = [0] * N_THREADS
    errs = {}
    lock = threading.Lock()

    def worker(i):
        c = conn()
        for j in range(N_OPS):
            if j % 2 == 0:
                r = tryq(c, "UPDATE ctr SET n = n + 1 WHERE k = 1")
                ok = r[0] == "ok" and r[1] == 1
            else:
                q(c, "BEGIN")
                r = tryq(c, "UPDATE ctr SET n = n + 1 WHERE k = 1")
                if r[0] == "ok":
                    r = tryq(c, "COMMIT")
                    ok = r[0] == "ok"
                else:
                    ok = False
                if not ok:
                    tryq(c, "ROLLBACK")
            if ok:
                succ[i] += 1
            else:
                with lock:
                    key = r[1] if r[0] == "err" else f"rowcount={r[1]}"
                    errs[key] = errs.get(key, 0) + 1
        c.close()

    ts = [threading.Thread(target=worker, args=(i,)) for i in range(N_THREADS)]
    [t.start() for t in ts]
    [t.join() for t in ts]
    n = q(c0, "SELECT n FROM ctr")[0][0]
    report("counter_update_no_lost_update", n == sum(succ), f"n={n} successes={sum(succ)} errs={errs}")


def t_bank():
    c0 = conn()
    reset(c0, "bank")
    q(c0, "CREATE TABLE bank (id INT PRIMARY KEY, bal BIGINT)")
    NACC = 10
    q(c0, "INSERT INTO bank VALUES " + ",".join(f"({i},1000)" for i in range(NACC)))
    q(c0, "CREATE INDEX bank_bal ON bank USING ORDERED (bal)")
    stop = time.time() + 12
    bad = []
    stats = {"commit": 0, "abort": 0}
    lock = threading.Lock()

    def xfer(i):
        import random
        rnd = random.Random(i)
        c = conn()
        while time.time() < stop:
            x, y = rnd.sample(range(NACC), 2)
            amt = rnd.randint(1, 50)
            try:
                q(c, "BEGIN")
                if rnd.random() < 0.3:
                    q(c, "SELECT bal FROM bank WHERE id IN (%s,%s) FOR UPDATE", (x, y))
                q(c, "UPDATE bank SET bal = bal - %s WHERE id = %s", (amt, x))
                q(c, "UPDATE bank SET bal = bal + %s WHERE id = %s", (amt, y))
                q(c, "COMMIT")
                with lock:
                    stats["commit"] += 1
            except psycopg.Error as e:
                tryq(c, "ROLLBACK")
                with lock:
                    stats["abort"] += 1
                    stats[e.sqlstate] = stats.get(e.sqlstate, 0) + 1
        c.close()

    def reader(i):
        c = conn()
        k = 0
        while time.time() < stop:
            k += 1
            if k % 3 == 0:
                s = q(c, "SELECT sum(bal), count(*) FROM bank")[0]
            elif k % 3 == 1:
                s = q(c, "SELECT sum(bal), count(*) FROM bank WHERE bal > -1000000000")[0]
            else:
                q(c, "BEGIN")
                s1 = q(c, "SELECT sum(bal), count(*) FROM bank")[0]
                s2 = q(c, "SELECT sum(bal), count(*) FROM bank WHERE bal > -1000000000")[0]
                rows = q(c, "SELECT bal FROM bank WHERE id >= 0")
                q(c, "COMMIT")
                s = s1
                if s1 != s2 or sum(r[0] for r in rows) != s1[0]:
                    bad.append(("in-txn divergence", s1, s2, rows))
            if s != (1000 * NACC, NACC):
                bad.append((k % 3, s))
        c.close()

    ts = [threading.Thread(target=xfer, args=(i,)) for i in range(8)] + [threading.Thread(target=reader, args=(i,)) for i in range(3)]
    [t.start() for t in ts]
    [t.join() for t in ts]
    final = q(c0, "SELECT sum(bal), count(*) FROM bank")[0]
    report("bank_sum_invariant", not bad and final == (1000 * NACC, NACC), f"final={final} stats={stats} bad_reads={bad[:5]} nbad={len(bad)}")


TESTS = {k[2:]: v for k, v in list(globals().items()) if k.startswith("t_")}

if __name__ == "__main__":
    for name, fn in TESTS.items():
        if ONLY and name not in ONLY:
            continue
        try:
            fn()
        except Exception:
            print(f"ERROR {name}")
            traceback.print_exc()
    fails = [r for r in RESULTS if not r[1]]
    print(f"\n{len(RESULTS)} checks, {len(fails)} FAIL")
