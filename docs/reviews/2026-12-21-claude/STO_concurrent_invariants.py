#!/usr/bin/env python3
"""STO concurrency probe: snapshot equivalence of every access path under flush/compaction/merge.

Usage: STO_concurrent_invariants.py <server-binary> <data-dir> <port> [seconds] [storage]
Writers run invariant-preserving transactions (move balance between two rows, swap grp/tag/json
of two rows, delete+reinsert a row under a new id) while a maintenance thread loops
CHECKPOINT / COMPACT and readers assert, in single statements, that every access path
(table scan, ordered index, bitmap, JSON bitmap, full-text) sees the invariant totals.
Any violated invariant is printed; exit code 1 if any.
"""
import os, random, subprocess, sys, threading, time
import psycopg

BIN, DATA, PORT = sys.argv[1], sys.argv[2], int(sys.argv[3])
SECS = int(sys.argv[4]) if len(sys.argv) > 4 else 60
STORAGE = sys.argv[5] if len(sys.argv) > 5 else "column"
N, GROUPS, TAGS = 2000, 8, 10
DSN = f"host=127.0.0.1 port={PORT} user=x dbname=x"
proc = subprocess.Popen([BIN, "--data", DATA, "--listen", f"127.0.0.1:{PORT}", "--allow-maintenance"],
                        stdout=open(DATA + ".log", "a"), stderr=subprocess.STDOUT)
for _ in range(100):
    try:
        c0 = psycopg.connect(DSN, autocommit=True); break
    except Exception: time.sleep(0.1)
c0.execute(f"""CREATE TABLE acct (id BIGINT PRIMARY KEY, bal BIGINT NOT NULL, grp INT NOT NULL,
    tag TEXT NOT NULL, j JSONB NOT NULL, pad TEXT) WITH (storage = '{STORAGE}')""")
c0.execute("CREATE INDEX acct_bal ON acct USING ORDERED (bal)")
c0.execute("CREATE INDEX acct_grp ON acct USING BITMAP (grp)")
c0.execute("CREATE INDEX acct_j ON acct USING BITMAP (j)")
c0.execute("CREATE INDEX acct_ft ON acct USING FULLTEXT (tag)")
rows = [f"({i}, 1000, {i % GROUPS}, 'tag{i % TAGS} filler', '{{\"c\":\"v{i % TAGS}\"}}', {'NULL' if i % 20 else repr('p' * 6000)})" for i in range(1, N + 1)]
for k in range(0, N, 500):
    c0.execute("INSERT INTO acct VALUES " + ", ".join(rows[k:k + 500]))
TOTAL = N * 1000
GRP = {g: sum(1 for i in range(1, N + 1) if i % GROUPS == g) for g in range(GROUPS)}
TAG = {t: sum(1 for i in range(1, N + 1) if i % TAGS == t) for t in range(TAGS)}
stop = time.time() + SECS
violations, stats, lock = [], {"commits": 0, "conflicts": 0, "reads": 0, "maint": 0, "errors": {}}, threading.Lock()
next_id = [N + 1]

def note(msg):
    with lock:
        violations.append(msg)
        if len(violations) <= 40: print("VIOLATION:", msg, flush=True)

def err(e):
    k = str(e).splitlines()[0][:90]
    with lock: stats["errors"][k] = stats["errors"].get(k, 0) + 1

def writer(seed):
    rng = random.Random(seed)
    c = psycopg.connect(DSN, autocommit=True)
    while time.time() < stop:
        try:
            ids = [r[0] for r in c.execute("SELECT id FROM acct ORDER BY id LIMIT 1 OFFSET %s" % rng.randrange(N)).fetchall()]
            ids += [r[0] for r in c.execute("SELECT id FROM acct ORDER BY id LIMIT 1 OFFSET %s" % rng.randrange(N)).fetchall()]
            if len(ids) < 2 or ids[0] == ids[1]: continue
            a, b = ids
            c.execute("BEGIN")
            k = rng.random()
            if k < 0.4:
                x = rng.randint(1, 50)
                n1 = c.execute(f"UPDATE acct SET bal = bal - {x} WHERE id = {a}").rowcount
                n2 = c.execute(f"UPDATE acct SET bal = bal + {x} WHERE id = {b}").rowcount
                if (n1, n2) != (1, 1): c.execute("ROLLBACK"); continue  # a row vanished before BEGIN
            elif k < 0.7:
                ra = c.execute(f"SELECT grp, tag, j::text FROM acct WHERE id = {a}").fetchone()
                rb = c.execute(f"SELECT grp, tag, j::text FROM acct WHERE id = {b}").fetchone()
                if ra is None or rb is None: c.execute("ROLLBACK"); continue
                c.execute(f"UPDATE acct SET grp = {rb[0]}, tag = '{rb[1]}', j = '{rb[2]}' WHERE id = {a}")
                c.execute(f"UPDATE acct SET grp = {ra[0]}, tag = '{ra[1]}', j = '{ra[2]}' WHERE id = {b}")
            else:
                r = c.execute(f"SELECT bal, grp, tag, j::text, pad FROM acct WHERE id = {a}").fetchone()
                if r is None: c.execute("ROLLBACK"); continue
                with lock:
                    nid = next_id[0]; next_id[0] += 1
                c.execute(f"DELETE FROM acct WHERE id = {a}")
                pad = "NULL" if r[4] is None else "'" + r[4] + "'"
                c.execute(f"INSERT INTO acct VALUES ({nid}, {r[0]}, {r[1]}, '{r[2]}', '{r[3]}', {pad})")
            c.execute("COMMIT")
            with lock: stats["commits"] += 1
        except Exception as e:
            with lock: stats["conflicts"] += 1
            err(e)
            try: c.execute("ROLLBACK")
            except Exception: pass

def reader(seed):
    rng = random.Random(seed)
    c = psycopg.connect(DSN, autocommit=True)
    while time.time() < stop:
        try:
            k = rng.randrange(8)
            if k == 0:
                r = c.execute("SELECT count(*), sum(bal) FROM acct").fetchone()
                if r != (N, TOTAL): note(f"scan count/sum {r}")
            elif k == 1:
                r = c.execute("SELECT count(*), sum(bal) FROM acct WHERE bal >= -1000000000 AND bal <= 1000000000").fetchone()
                if r != (N, TOTAL): note(f"ordered-index range count/sum {r}")
            elif k == 2:
                g = rng.randrange(GROUPS)
                r = c.execute(f"SELECT count(*) FROM acct WHERE grp = {g}").fetchone()
                if r[0] != GRP[g]: note(f"bitmap grp={g} count {r[0]} want {GRP[g]}")
            elif k == 3:
                t = rng.randrange(TAGS)
                r = c.execute(f"SELECT count(*) FROM acct WHERE fts_match('tag{t}')").fetchone()
                if r[0] != TAG[t]: note(f"fts tag{t} count {r[0]} want {TAG[t]}")
            elif k == 4:
                t = rng.randrange(TAGS)
                r = c.execute(f"SELECT count(*) FROM acct WHERE j->>'c' = 'v{t}'").fetchone()
                if r[0] != TAG[t]: note(f"json bitmap v{t} count {r[0]} want {TAG[t]}")
            elif k == 5:
                r = c.execute("SELECT grp, count(*) FROM acct GROUP BY grp ORDER BY grp").fetchall()
                if dict(r) != GRP: note(f"group-by grp {r}")
            elif k == 6:
                r = c.execute("SELECT count(*), sum(length(pad)) FROM acct WHERE pad IS NOT NULL").fetchone()
                if r != (N // 20, (N // 20) * 6000): note(f"blob pad count/len {r}")
            else:
                # a multi-statement read-only transaction must see one snapshot on every path
                c.execute("BEGIN")
                a = c.execute("SELECT count(*), sum(bal) FROM acct").fetchone()
                g = rng.randrange(GROUPS); t = rng.randrange(TAGS)
                b = c.execute(f"SELECT count(*) FROM acct WHERE grp = {g}").fetchone()[0]
                d = c.execute(f"SELECT count(*) FROM acct WHERE fts_match('tag{t}')").fetchone()[0]
                e = c.execute("SELECT count(*) FROM (SELECT id FROM acct ORDER BY bal DESC LIMIT 100000) s").fetchone()[0]
                c.execute("COMMIT")
                if a != (N, TOTAL) or b != GRP[g] or d != TAG[t] or e != N: note(f"txn snapshot {a} grp{g}={b} tag{t}={d} ordered={e}")
            with lock: stats["reads"] += 1
        except Exception as e:
            err(e)
            try: c.execute("ROLLBACK")
            except Exception: pass

def maint():
    c = psycopg.connect(DSN, autocommit=True)
    while time.time() < stop:
        try:
            c.execute("CHECKPOINT"); c.execute("COMPACT acct")
            with lock: stats["maint"] += 1
        except Exception as e:
            err(e)
        time.sleep(0.2)

ths = [threading.Thread(target=writer, args=(s,)) for s in range(4)] + [threading.Thread(target=reader, args=(100 + s,)) for s in range(4)] + [threading.Thread(target=maint)]
for t in ths: t.start()
for t in ths: t.join()
print("stats:", stats)
print("server alive:", proc.poll() is None)
try:
    c0 = psycopg.connect(DSN, autocommit=True)
    print("final:", c0.execute("SELECT count(*), sum(bal) FROM acct").fetchone(), "expected", (N, TOTAL))
    print("VERIFY:", str(c0.execute("VERIFY DATABASE").fetchall())[:400])
except Exception as e:
    print("final check failed:", e)
proc.terminate(); proc.wait()
print("VIOLATIONS:", len(violations))
sys.exit(1 if violations else 0)
