#!/usr/bin/env python3
"""STO probe: indexes created while writers and CHECKPOINT/COMPACT run must match the table.

Usage: STO_online_index_build.py <server-binary> <data-dir> <port> [storage] [cycles]
Writers update/delete/insert continuously; a DDL thread repeatedly creates ordered, unique
ordered, bitmap, JSON-bitmap and full-text indexes, checks each index answer against the same
predicate written so that it cannot use the index (`v + 0 = ...`, LIKE, ...), inside one
transaction (one snapshot), then drops the indexes. A maintenance thread loops
CHECKPOINT/COMPACT. Mismatches are printed; exit code 1 if any.
"""
import os, random, subprocess, sys, threading, time
import psycopg
BIN, DATA, PORT = sys.argv[1], sys.argv[2], int(sys.argv[3])
STORAGE = sys.argv[4] if len(sys.argv) > 4 else "column"
CYCLES = int(sys.argv[5]) if len(sys.argv) > 5 else 12
DSN = f"host=127.0.0.1 port={PORT} user=x dbname=x"
proc = subprocess.Popen([BIN, "--data", DATA, "--listen", f"127.0.0.1:{PORT}", "--allow-maintenance"],
                        stdout=open(DATA + ".log", "a"), stderr=subprocess.STDOUT)
for _ in range(100):
    try: c0 = psycopg.connect(DSN, autocommit=True); break
    except Exception: time.sleep(0.1)
c0.execute(f"""CREATE TABLE o (id BIGINT PRIMARY KEY, v BIGINT, w BIGINT NOT NULL, grp INT NOT NULL, tag TEXT NOT NULL, j JSONB NOT NULL)
    WITH (storage = '{STORAGE}')""")
N = 6000
def row(i, r): return f"({i}, {r.choice(['NULL', str(r.randrange(200))])}, {i}, {r.randrange(7)}, 'tok{r.randrange(12)} pad', '{{\"k\":\"v{r.randrange(6)}\"}}')"
r0 = random.Random(1)
for k in range(1, N + 1, 500):
    c0.execute("INSERT INTO o VALUES " + ", ".join(row(i, r0) for i in range(k, k + 500)))
done = threading.Event(); bad = []; stats = {"w": 0, "werr": {}, "checks": 0, "ddlerr": {}}; lock = threading.Lock(); nid = [N + 1]
def writer(seed):
    r = random.Random(seed); c = psycopg.connect(DSN, autocommit=True)
    while not done.is_set():
        try:
            k = r.random(); i = r.randrange(1, nid[0])
            if k < 0.5: c.execute(f"UPDATE o SET v = {r.choice(['NULL', str(r.randrange(200))])}, grp = {r.randrange(7)}, tag = 'tok{r.randrange(12)} pad', j = '{{\"k\":\"v{r.randrange(6)}\"}}' WHERE id = {i}")
            elif k < 0.7: c.execute(f"DELETE FROM o WHERE id = {i}")
            else:
                with lock: n = nid[0]; nid[0] += 1
                c.execute("INSERT INTO o VALUES " + row(n, r))
            with lock: stats["w"] += 1
        except Exception as e:
            with lock: stats["werr"][str(e)[:60]] = stats["werr"].get(str(e)[:60], 0) + 1
def maint():
    c = psycopg.connect(DSN, autocommit=True)
    while not done.is_set():
        try: c.execute("CHECKPOINT"); c.execute("COMPACT o")
        except Exception as e:
            with lock: stats["ddlerr"]["maint " + str(e)[:60]] = 1
        time.sleep(0.3)
ths = [threading.Thread(target=writer, args=(s,)) for s in range(3)] + [threading.Thread(target=maint)]
for t in ths: t.start()
c = psycopg.connect(DSN, autocommit=True)
rng = random.Random(9)
PAIRS = [("SELECT id FROM o WHERE v = {a} ORDER BY id", "SELECT id FROM o WHERE v + 0 = {a} ORDER BY id"),
         ("SELECT id FROM o WHERE v >= {a} AND v < {a} + 9 ORDER BY id", "SELECT id FROM o WHERE v + 0 >= {a} AND v + 0 < {a} + 9 ORDER BY id"),
         ("SELECT id FROM o WHERE v IS NULL ORDER BY id", "SELECT id FROM o WHERE coalesce(v, -1) = -1 ORDER BY id"),
         ("SELECT id, v FROM o WHERE v IS NOT NULL ORDER BY v DESC, id LIMIT 40", "SELECT id, v FROM o WHERE v IS NOT NULL ORDER BY v + 0 DESC, id LIMIT 40"),
         ("SELECT id FROM o WHERE w = {w}", "SELECT id FROM o WHERE w + 0 = {w}"),
         ("SELECT id FROM o WHERE grp = {g} ORDER BY id", "SELECT id FROM o WHERE grp + 0 = {g} ORDER BY id"),
         ("SELECT id FROM o WHERE j->>'k' = 'v{k}' ORDER BY id", "SELECT id FROM o WHERE j::text LIKE '%\"v{k}\"%' ORDER BY id"),
         ("SELECT id FROM o WHERE fts_match('tok{t}') ORDER BY id", "SELECT id FROM o WHERE tag LIKE 'tok{t} %' ORDER BY id")]
for cyc in range(CYCLES):
    try:
        for ddl in ("CREATE INDEX o_v ON o USING ORDERED (v DESC, grp)", "CREATE UNIQUE INDEX o_w ON o USING ORDERED (w)", "CREATE INDEX o_g ON o USING BITMAP (grp)",
                    "CREATE INDEX o_j ON o USING BITMAP (j)", "CREATE INDEX o_f ON o USING FULLTEXT (tag)"):
            c.execute(ddl)
            if rng.random() < 0.3: time.sleep(0.2)
    except Exception as e:
        stats["ddlerr"][str(e)[:80]] = stats["ddlerr"].get(str(e)[:80], 0) + 1
    for rep in range(6):
        try:
            c.execute("BEGIN")
            p = dict(a=rng.randrange(200), w=rng.randrange(1, nid[0]), g=rng.randrange(7), k=rng.randrange(6), t=rng.randrange(12))
            for qi, qs in PAIRS:
                a = c.execute(qi.format(**p)).fetchall(); b = c.execute(qs.format(**p)).fetchall()
                stats["checks"] += 1
                if a != b:
                    bad.append(qi.format(**p))
                    if len(bad) <= 10: print(f"MISMATCH cycle {cyc}: {qi.format(**p)}\n   index: {len(a)} rows {str(a)[:200]}\n   scan : {len(b)} rows {str(b)[:200]}", flush=True)
            c.execute("COMMIT")
        except Exception as e:
            stats["ddlerr"]["check " + str(e)[:80]] = stats["ddlerr"].get("check " + str(e)[:80], 0) + 1
            try: c.execute("ROLLBACK")
            except Exception: pass
        time.sleep(0.1)
    if cyc < CYCLES - 1:
        for ix in ("o_v", "o_w", "o_g", "o_j", "o_f"):
            try: c.execute(f"DROP INDEX {ix}")
            except Exception as e: stats["ddlerr"]["drop " + str(e)[:60]] = 1
done.set()
for t in ths: t.join()
print("plans:", [c.execute("EXPLAIN " + qi.format(a=1, w=1, g=1, k=1, t=1)).fetchall()[-1][0][:60] for qi, _ in PAIRS])
print("stats:", stats)
print("VERIFY:", str(c.execute("VERIFY DATABASE").fetchall())[:500])
proc.terminate(); proc.wait()
print("MISMATCHES:", len(bad)); sys.exit(1 if bad else 0)
