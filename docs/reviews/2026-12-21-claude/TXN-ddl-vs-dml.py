#!/usr/bin/env python3
"""TXN: DDL-vs-DML interleavings (deterministic two-session schedules + threaded online builds).

Usage: python3 TXN-ddl-vs-dml.py <port> [test ...]
"""
import sys
import threading
import time
import traceback

import psycopg

PORT = int(sys.argv[1])
ONLY = set(sys.argv[2:])
RESULTS = []


def conn():
    return psycopg.connect(f"host=127.0.0.1 port={PORT} user=postgres dbname=postgres", autocommit=True,
                           cursor_factory=psycopg.ClientCursor)


def q(c, sql, params=None):
    cur = c.execute(sql, params)
    return cur.fetchall() if cur.description is not None else cur.rowcount


def tryq(c, sql, params=None):
    try:
        return ("ok", q(c, sql, params))
    except psycopg.Error as e:
        return ("err", e.sqlstate, str(e).strip().splitlines()[0][:110])


def report(name, ok, detail=""):
    RESULTS.append((name, ok))
    print(f"{'PASS' if ok else 'FAIL'} {name} {detail}", flush=True)


def plan(c, sql):
    return " | ".join(r[0].strip() for r in q(c, "EXPLAIN " + sql))


def fresh(c, *tables):
    tryq(c, "ROLLBACK")
    for t in tables:
        tryq(c, f"DROP TABLE IF EXISTS {t}")


def fill(c, t, n):
    q(c, f"INSERT INTO {t} SELECT g, g, 'tag' || (g % 5), 'word' || (g % 7) FROM generate_series(1, {n}) g")


def index_vs_scan(c, t, label):
    """Compare index paths with forced scans on table t(id, v, tag, body)."""
    out = []
    checks = [
        ("ordered v", f"SELECT id FROM {t} WHERE v >= 0 AND v < 1000000000 ORDER BY v", f"SELECT id FROM {t} WHERE v + 0 >= 0 ORDER BY v"),
        ("v points", f"SELECT count(*) FROM {t} WHERE v = 777777", f"SELECT count(*) FROM {t} WHERE v + 0 = 777777"),
        ("bitmap tag", f"SELECT id FROM {t} WHERE tag = 'tag1'", f"SELECT id FROM {t} WHERE tag || '' = 'tag1'"),
        ("fts body", f"SELECT id FROM {t} WHERE fts_match('word3')", f"SELECT id FROM {t} WHERE body || '' = 'word3'"),
    ]
    ok = True
    for name, ix, scan in checks:
        ri, rs = tryq(c, ix), tryq(c, scan)
        if ri[0] != "ok" or rs[0] != "ok":
            if "fts_match" in ix and ri[0] == "err":
                continue  # no FTS index in this scenario
            out.append(f"{name}: {ri} / {rs}")
            ok = False
            continue
        a, b = sorted(ri[1]), sorted(rs[1])
        if a != b:
            ok = False
            out.append(f"{name}: index n={len(a)} scan n={len(b)} missing_in_index={sorted(set(b) - set(a))[:5]} extra_in_index={sorted(set(a) - set(b))[:5]} plan={plan(c, ix)}")
    report(label, ok, "; ".join(out))


# ---------------------------------------------------------------------------
def t_staged_index_vs_concurrent_insert():
    """A: BEGIN; CREATE INDEX (staged).  B: INSERT/UPDATE/DELETE + commit.  A: COMMIT."""
    for kind, ddl in (("ordered", "CREATE INDEX dd_v ON dd USING ORDERED (v)"),
                      ("unique", "CREATE UNIQUE INDEX dd_v ON dd USING ORDERED (v)"),
                      ("bitmap", "CREATE INDEX dd_bm ON dd USING BITMAP (tag)"),
                      ("fts", "CREATE INDEX dd_fts ON dd USING FULLTEXT (body)")):
        a, b = conn(), conn()
        fresh(a, "dd")
        q(a, "CREATE TABLE dd (id INT PRIMARY KEY, v INT NOT NULL, tag TEXT NOT NULL, body TEXT NOT NULL)")
        fill(a, "dd", 3000)
        q(a, "BEGIN")
        r_ddl = tryq(a, ddl)
        r_b = [tryq(b, "INSERT INTO dd VALUES (900001, 777777, 'tag1', 'word3')"),
               tryq(b, "UPDATE dd SET v = 777777 + id, tag = 'tag1', body = 'word3' WHERE id = 10"),
               tryq(b, "DELETE FROM dd WHERE id = 11")]
        if kind == "unique":
            r_b.append(tryq(b, "INSERT INTO dd VALUES (900002, 5, 'tag1', 'word3')"))  # duplicate of v=5
        r_c = tryq(a, "COMMIT")
        tryq(a, "ROLLBACK")
        dups = q(a, "SELECT v + 0, count(*) FROM dd GROUP BY v + 0 HAVING count(*) > 1")
        index_vs_scan(a, "dd", f"staged CREATE INDEX[{kind}] vs concurrent committed DML (ddl={r_ddl[0]} b={[x[0] if x[0]=='ok' else x[1] for x in r_b]} commit={r_c[:2]})")
        if kind == "unique":
            ixs = q(a, "SELECT count(*) FROM pg_indexes WHERE indexname = 'dd_v'")
            report("staged CREATE UNIQUE INDEX never commits over duplicates", not (dups and ixs[0][0] > 0), f"dups={dups} index_exists={ixs} commit={r_c}")


def t_autocommit_index_vs_open_txn():
    """A: BEGIN; INSERT (uncommitted).  B: CREATE INDEX (autocommit).  A: COMMIT."""
    for kind, ddl in (("ordered", "CREATE INDEX dd_v ON dd USING ORDERED (v)"),
                      ("unique", "CREATE UNIQUE INDEX dd_v ON dd USING ORDERED (v)"),
                      ("bitmap", "CREATE INDEX dd_bm ON dd USING BITMAP (tag)"),
                      ("fts", "CREATE INDEX dd_fts ON dd USING FULLTEXT (body)")):
        a, b = conn(), conn()
        fresh(a, "dd")
        q(a, "CREATE TABLE dd (id INT PRIMARY KEY, v INT NOT NULL, tag TEXT NOT NULL, body TEXT NOT NULL)")
        fill(a, "dd", 3000)
        q(a, "BEGIN")
        q(a, "INSERT INTO dd VALUES (900001, 777777, 'tag1', 'word3')")
        q(a, "UPDATE dd SET v = 777777, tag = 'tag1', body = 'word3' WHERE id = 10")  # dup of the insert's v
        q(a, "DELETE FROM dd WHERE id = 11")
        res = {}
        th = threading.Thread(target=lambda: res.setdefault("ddl", tryq(b, ddl)))
        th.start()
        th.join(3)
        blocked = th.is_alive()
        r_c = tryq(a, "COMMIT")
        th.join(60)
        tryq(a, "ROLLBACK")
        dups = q(a, "SELECT v + 0, count(*) FROM dd GROUP BY v + 0 HAVING count(*) > 1")
        index_vs_scan(a, "dd", f"autocommit CREATE INDEX[{kind}] vs open txn (ddl_blocked={blocked} ddl={res.get('ddl')} commit={r_c[:2]})")
        if kind == "unique":
            ixs = q(a, "SELECT count(*) FROM pg_indexes WHERE indexname = 'dd_v'")
            report("autocommit CREATE UNIQUE INDEX never coexists with duplicates", not (dups and ixs[0][0] > 0), f"dups={dups} index_exists={ixs}")


def t_online_build_under_load():
    """Writers hammer the table while CREATE INDEX runs repeatedly; afterwards index == scan."""
    c0 = conn()
    fresh(c0, "ob")
    q(c0, "CREATE TABLE ob (id INT PRIMARY KEY, v INT NOT NULL, tag TEXT NOT NULL, body TEXT NOT NULL)")
    fill(c0, "ob", 20000)
    stop = threading.Event()
    stats = {}
    lock = threading.Lock()

    def writer(i):
        import random
        rnd = random.Random(i)
        c = conn()
        n = 0
        while not stop.is_set():
            n += 1
            k = rnd.randrange(1, 20001)
            op = rnd.random()
            if op < 0.4:
                r = tryq(c, f"UPDATE ob SET v = {rnd.randrange(10**6)}, tag = 'tag{rnd.randrange(5)}', body = 'word{rnd.randrange(7)}' WHERE id = {k}")
            elif op < 0.6:
                r = tryq(c, f"DELETE FROM ob WHERE id = {k}")
            elif op < 0.9:
                r = tryq(c, f"INSERT INTO ob VALUES ({1000000 * (i + 1) + n}, {rnd.randrange(10**6)}, 'tag{rnd.randrange(5)}', 'word{rnd.randrange(7)}')")
            else:
                r = tryq(c, f"INSERT INTO ob VALUES ({k}, {rnd.randrange(10**6)}, 'tag1', 'word3') ON CONFLICT (id) DO UPDATE SET v = EXCLUDED.v, tag = 'tag2', body = 'word4'")
            key = "ok" if r[0] == "ok" else r[1]
            with lock:
                stats[key] = stats.get(key, 0) + 1
        c.close()

    ws = [threading.Thread(target=writer, args=(i,)) for i in range(4)]
    [w.start() for w in ws]
    ddl_res = []
    for rnd_i in range(3):
        for ddl in ("CREATE INDEX ob_v ON ob USING ORDERED (v)", "CREATE INDEX ob_bm ON ob USING BITMAP (tag)",
                    "CREATE INDEX ob_fts ON ob USING FULLTEXT (body)"):
            for attempt in range(20):
                r = tryq(c0, ddl)
                if r[0] == "ok" or r[1] not in ("40001",):
                    break
            ddl_res.append((ddl.split()[2], r[0] if r[0] == "ok" else r[1:]))
        time.sleep(0.5)
        if rnd_i < 2:
            # check while writers still run: one snapshot
            c = conn()
            q(c, "BEGIN")
            index_vs_scan(c, "ob", f"online build round {rnd_i} (writers running, single snapshot)")
            q(c, "COMMIT")
            for ix in ("ob_v", "ob_bm", "ob_fts"):
                for attempt in range(20):
                    r = tryq(c0, f"DROP INDEX {ix}")
                    if r[0] == "ok" or r[1] != "40001":
                        break
                ddl_res.append((f"drop {ix}", r[0] if r[0] == "ok" else r[1:]))
    stop.set()
    [w.join() for w in ws]
    index_vs_scan(c0, "ob", f"online build final (quiesced) ddl={ddl_res} writer_stats={stats}")


def t_drop_alter_vs_open_txn():
    a, b = conn(), conn()
    # DROP COLUMN while A has an uncommitted insert/update
    for label, ddl in (("DROP COLUMN", "ALTER TABLE da DROP COLUMN tag"),
                       ("ADD COLUMN", "ALTER TABLE da ADD COLUMN extra INT NOT NULL DEFAULT 7"),
                       ("DROP TABLE", "DROP TABLE da"),
                       ("TRUNCATE", "TRUNCATE da"),
                       ("RENAME COLUMN", "ALTER TABLE da RENAME COLUMN v TO w")):
        fresh(a, "da")
        q(a, "CREATE TABLE da (id INT PRIMARY KEY, v INT NOT NULL, tag TEXT NOT NULL, body TEXT NOT NULL)")
        fill(a, "da", 100)
        q(a, "BEGIN")
        q(a, "INSERT INTO da VALUES (1001, 1, 'tagA', 'x')")
        q(a, "UPDATE da SET tag = 'tagB' WHERE id = 5")
        q(a, "DELETE FROM da WHERE id = 6")
        res = {}
        th = threading.Thread(target=lambda: res.setdefault("ddl", tryq(b, ddl)))
        th.start()
        th.join(3)
        blocked = th.is_alive()
        r_read = tryq(a, "SELECT count(*), min(tag), max(tag) FROM da")
        r_c = tryq(a, "COMMIT")
        th.join(30)
        tryq(a, "ROLLBACK")
        after = tryq(a, "SELECT * FROM da WHERE id IN (5, 6, 1001) ORDER BY id")
        cnt = tryq(a, "SELECT count(*) FROM da")
        both_ok = res.get("ddl", ("?",))[0] == "ok" and r_c[0] == "ok"
        # If both succeeded, the result must look like "A then DDL" or "DDL then A" consistently.
        report(f"{label} vs open txn", True, f"INFO ddl_blocked={blocked} ddl={res.get('ddl')} A.read={r_read} A.commit={r_c} both_committed={both_ok} rows={after} count={cnt}")


def t_txn_ddl_fcw():
    a, b = conn(), conn()
    fresh(a, "fa", "fb", "fc")
    q(a, "BEGIN")
    q(b, "BEGIN")
    r1 = tryq(a, "CREATE TABLE fa (id INT PRIMARY KEY)")
    r2 = tryq(b, "CREATE TABLE fb (id INT PRIMARY KEY)")
    r1i = tryq(a, "INSERT INTO fa VALUES (1)")
    r2i = tryq(b, "INSERT INTO fb VALUES (1)")
    c1 = tryq(a, "COMMIT")
    c2 = tryq(b, "COMMIT")
    tryq(b, "ROLLBACK")
    ra, rb = tryq(a, "SELECT * FROM fa"), tryq(a, "SELECT * FROM fb")
    ok = ra == ("ok", [(1,)]) and (rb == ("ok", [(1,)]) if c2[0] == "ok" else rb[0] == "err")
    report("concurrent CREATE TABLE in two txns (virtual ids)", ok, f"{r1},{r2},{r1i},{r2i} commits={c1},{c2} fa={ra} fb={rb}")
    # same name in both
    fresh(a, "fa", "fb")
    q(a, "BEGIN")
    q(b, "BEGIN")
    tryq(a, "CREATE TABLE fa (id INT PRIMARY KEY, who TEXT)")
    tryq(b, "CREATE TABLE fa (id INT PRIMARY KEY, who TEXT, extra INT)")
    tryq(a, "INSERT INTO fa VALUES (1, 'a')")
    tryq(b, "INSERT INTO fa VALUES (1, 'b', 2)")
    c1 = tryq(a, "COMMIT")
    c2 = tryq(b, "COMMIT")
    tryq(b, "ROLLBACK")
    ra = tryq(a, "SELECT * FROM fa")
    report("concurrent CREATE TABLE same name", not (c1[0] == "ok" and c2[0] == "ok") and ra == ("ok", [(1, "a")]), f"commits={c1},{c2} fa={ra}")
    # DDL txn + concurrent DML on the altered table
    fresh(a, "fa")
    q(a, "CREATE TABLE fa (id INT PRIMARY KEY, v INT NOT NULL)")
    q(a, "INSERT INTO fa VALUES (1, 1), (2, 2)")
    q(a, "BEGIN")
    r1 = tryq(a, "ALTER TABLE fa ADD COLUMN w INT NOT NULL DEFAULT 5")
    r1u = tryq(a, "UPDATE fa SET w = 9 WHERE id = 1")
    r2 = tryq(b, "INSERT INTO fa VALUES (3, 3)")
    r2u = tryq(b, "UPDATE fa SET v = 20 WHERE id = 2")
    c1 = tryq(a, "COMMIT")
    tryq(a, "ROLLBACK")
    ra = tryq(a, "SELECT * FROM fa ORDER BY id")
    report("txn ALTER ADD COLUMN + UPDATE vs concurrent autocommit DML", True, f"INFO {r1},{r1u} b={r2},{r2u} commit={c1} rows={ra}")
    # savepoint rollback of DDL
    fresh(a, "fa", "fb")
    q(a, "BEGIN")
    q(a, "CREATE TABLE fa (id INT PRIMARY KEY, v INT NOT NULL)")
    q(a, "INSERT INTO fa VALUES (1, 1)")
    q(a, "SAVEPOINT s1")
    q(a, "CREATE TABLE fb (id INT PRIMARY KEY)")
    q(a, "INSERT INTO fb VALUES (1)")
    q(a, "CREATE INDEX fa_v ON fa USING ORDERED (v)")
    q(a, "ALTER TABLE fa ADD COLUMN w INT")
    q(a, "INSERT INTO fa VALUES (2, 2, 2)")
    q(a, "ROLLBACK TO SAVEPOINT s1")
    r_fb = tryq(a, "SELECT * FROM fb")
    if r_fb[0] == "err":
        q(a, "ROLLBACK TO SAVEPOINT s1")
    r_fa = tryq(a, "SELECT * FROM fa")
    q(a, "CREATE TABLE fb (id INT PRIMARY KEY, z TEXT)")
    q(a, "INSERT INTO fb VALUES (5, 'z')")
    c = tryq(a, "COMMIT")
    ra, rb = tryq(a, "SELECT * FROM fa"), tryq(a, "SELECT * FROM fb")
    ix = q(a, "SELECT count(*) FROM pg_indexes WHERE indexname = 'fa_v'")
    report("ROLLBACK TO SAVEPOINT undoes staged DDL", r_fb[0] == "err" and r_fa == ("ok", [(1, 1)]) and ra == ("ok", [(1, 1)]) and rb == ("ok", [(5, "z")]) and ix == [(0,)],
           f"in-txn fb={r_fb[:2]} fa={r_fa} commit={c} fa={ra} fb={rb} fa_v_exists={ix}")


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
