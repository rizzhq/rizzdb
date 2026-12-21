#!/usr/bin/env python3
"""TXN: a long-lived snapshot (read-only use of an explicit txn, and a read-write txn with own
writes) must stay repeatable on every access path while writers churn every row many times and
CHECKPOINT / COMPACT / background GC run.

Usage: python3 TXN-long-snapshot-vs-gc.py <port> [seconds]   (server needs --allow-maintenance)
"""
import sys
import threading
import time

import psycopg

PORT = int(sys.argv[1])
SECS = int(sys.argv[2]) if len(sys.argv) > 2 else 25
N = 5000


def conn():
    return psycopg.connect(f"host=127.0.0.1 port={PORT} user=postgres dbname=postgres", autocommit=True,
                           cursor_factory=psycopg.ClientCursor)


def tryq(c, sql):
    try:
        cur = c.execute(sql)
        return ("ok", cur.fetchall() if cur.description is not None else cur.rowcount)
    except psycopg.Error as e:
        return ("err", e.sqlstate, str(e).strip()[:120])


s = conn()
for q in ("DROP TABLE IF EXISTS ls",
          "CREATE TABLE ls (id INT PRIMARY KEY, cat INT NOT NULL, tag TEXT NOT NULL, body TEXT NOT NULL, v INT NOT NULL)",
          "CREATE INDEX ls_cat ON ls USING ORDERED (cat, v)",
          "CREATE INDEX ls_bm ON ls USING BITMAP (tag)",
          "CREATE INDEX ls_fts ON ls USING FULLTEXT (body)",
          f"INSERT INTO ls SELECT g, g % 20, 'tag' || (g % 4), 'word' || (g % 6), g FROM generate_series(1, {N}) g"):
    s.execute(q)

QUERIES = [
    "SELECT count(*), sum(v), sum(cat) FROM ls",
    "SELECT count(*), sum(v) FROM ls WHERE cat = 3",
    "SELECT count(*), sum(v) FROM ls WHERE cat + 0 = 3",
    "SELECT count(*) FROM ls WHERE cat >= 5 AND cat < 9",
    "SELECT id FROM ls WHERE cat = 11 ORDER BY v DESC LIMIT 5",
    "SELECT count(*), sum(v) FROM ls WHERE tag = 'tag2'",
    "SELECT count(*), sum(v) FROM ls WHERE tag || '' = 'tag2'",
    "SELECT count(*), sum(v) FROM ls WHERE fts_match('word4')",
    "SELECT count(*), sum(v) FROM ls WHERE body || '' = 'word4'",
    "SELECT min(cat), max(cat) FROM ls",
    "SELECT id, cat, tag, body, v FROM ls WHERE id IN (1, 77, 2500, 4999, 100000)",
    "SELECT count(*) FROM ls WHERE id > 100000",
]
stop = threading.Event()
wstats = {}
lock = threading.Lock()


def writer(i):
    import random
    rnd = random.Random(i)
    c = conn()
    n = 0
    while not stop.is_set():
        n += 1
        k = rnd.randrange(1, N + 1)
        op = rnd.random()
        if op < 0.5:
            r = tryq(c, f"UPDATE ls SET cat = {rnd.randrange(20)}, tag = 'tag{rnd.randrange(4)}', body = 'word{rnd.randrange(6)}', v = v + 1 WHERE id = {k}")
        elif op < 0.6:
            lo = rnd.randrange(1, N)
            r = tryq(c, f"UPDATE ls SET v = v + 1, tag = 'tag{rnd.randrange(4)}' WHERE id >= {lo} AND id < {lo + 200}")
        elif op < 0.75:
            r = tryq(c, f"DELETE FROM ls WHERE id = {k}")
        elif op < 0.9:
            r = tryq(c, f"INSERT INTO ls VALUES ({k}, {rnd.randrange(20)}, 'tag{rnd.randrange(4)}', 'word{rnd.randrange(6)}', 1) ON CONFLICT (id) DO UPDATE SET v = ls.v + 1000")
        else:
            r = tryq(c, f"INSERT INTO ls VALUES ({200000 + i * 1000000 + n}, {rnd.randrange(20)}, 'tag{rnd.randrange(4)}', 'word{rnd.randrange(6)}', 1)")
        with lock:
            key = "ok" if r[0] == "ok" else r[1]
            wstats[key] = wstats.get(key, 0) + 1


def maint():
    c = conn()
    while not stop.is_set():
        for cmd in ("CHECKPOINT", "COMPACT"):
            r = tryq(c, cmd)
            with lock:
                key = cmd + ":" + (r[0] if r[0] == "ok" else r[1])
                wstats[key] = wstats.get(key, 0) + 1
        time.sleep(0.5)


bad = []


def long_reader(label, with_writes):
    c = conn()
    c.execute("BEGIN")
    if with_writes:
        c.execute("INSERT INTO ls VALUES (900000001, 3, 'tag2', 'word4', 5)")
    base = [tryq(c, q) for q in QUERIES]
    rounds = 0
    t_end = time.time() + SECS
    while time.time() < t_end:
        rounds += 1
        for q, b0 in zip(QUERIES, base):
            g = tryq(c, q)
            if g != b0:
                bad.append((label, rounds, q, f"first={str(b0)[:90]} now={str(g)[:90]}"))
                if len(bad) > 6:
                    c.execute("ROLLBACK")
                    return
        time.sleep(0.2)
    c.execute("ROLLBACK")
    print(f"{label}: {rounds} rounds, snapshot stable={not any(b[0] == label for b in bad)}", flush=True)


ws = [threading.Thread(target=writer, args=(i,)) for i in range(4)] + [threading.Thread(target=maint)]
rs = [threading.Thread(target=long_reader, args=("long txn (reads only)", False)),
      threading.Thread(target=long_reader, args=("long txn (own uncommitted insert)", True))]
[t.start() for t in rs]
time.sleep(0.3)
[t.start() for t in ws]
[t.join() for t in rs]
stop.set()
[t.join() for t in ws]
print("writer/maintenance stats:", wstats)
# final cross-path equivalence on a fresh snapshot
fin = [(q, tryq(s, q)) for q in QUERIES]
pairs = [(1, 2), (5, 6), (7, 8)]
for x, y in pairs:
    if fin[x][1] != fin[y][1]:
        bad.append(("final index-vs-scan", fin[x], fin[y]))
print(f"{len(bad)} violations")
for b in bad[:10]:
    print("VIOLATION", b)
print("PASS" if not bad else "FAIL")
