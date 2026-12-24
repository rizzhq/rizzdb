#!/usr/bin/env python3
"""STO metamorphic probe: BM25 ranking after a history of updates/deletes/flushes/merges must
equal the ranking of a fresh table holding the same live rows.

Usage: STO_fts_metamorphic.py <server-binary> <data-dir> <port> [seed]
Table `h` goes through inserts, updates, deletes, CHECKPOINT/COMPACT and a restart; table `f`
receives h's final live rows in one go. For each query term the (id, bm25) lists and the match
sets must be identical; differences are printed. Exit code 1 if any.
"""
import os, random, subprocess, sys, time
import psycopg
BIN, DATA, PORT = sys.argv[1], sys.argv[2], int(sys.argv[3])
rng = random.Random(int(sys.argv[4]) if len(sys.argv) > 4 else 1)
STORAGE = sys.argv[5] if len(sys.argv) > 5 else "row"
DSN = f"host=127.0.0.1 port={PORT} user=x dbname=x"
def start():
    p = subprocess.Popen([BIN, "--data", DATA, "--listen", f"127.0.0.1:{PORT}", "--allow-maintenance"],
                         stdout=open(DATA + ".log", "a"), stderr=subprocess.STDOUT)
    for _ in range(100):
        try: return p, psycopg.connect(DSN, autocommit=True)
        except Exception: time.sleep(0.1)
    raise SystemExit("no server")
W = ["apple", "banana", "cherry", "delta", "echo", "foxtrot", "golf", "hotel", "india", "juliet", "kilo", "lima", "mike", "zebra", "Über", "naïve", "日本語", "東京", "ÅNGSTRÖM", "straße", "İstanbul", "co-op", "o'neil", "x1y2", "foo_bar", "C++", "e\u0301clair", "éclair", "ﬁne", "ǅ"]
def doc():
    return " ".join(rng.choice(W) for _ in range(rng.randint(1, 30)))
def lit(s): return "'" + s.replace("'", "''") + "'"
p, c = start()
for t in ("h", "f"):
    c.execute(f"CREATE TABLE {t} (id BIGINT PRIMARY KEY, title TEXT, body TEXT) WITH (storage = '{STORAGE}')")
    c.execute(f"CREATE INDEX {t}_ft ON {t} USING FULLTEXT (title, body)")
live = {}
nid = 1
for rnd in range(12):
    n = rng.choice([20, 200, 1500])
    rows = []
    for _ in range(n):
        live[nid] = (doc() if rng.random() > 0.1 else None, doc() if rng.random() > 0.1 else None); rows.append(nid); nid += 1
    for k in range(0, n, 300):
        c.execute("INSERT INTO h VALUES " + ", ".join(f"({i}, {'NULL' if live[i][0] is None else lit(live[i][0])}, {'NULL' if live[i][1] is None else lit(live[i][1])})" for i in rows[k:k + 300]))
    for i in rng.sample(sorted(live), min(len(live), rng.randint(0, 300))):
        nt, nb = (doc() if rng.random() > 0.2 else None), live[i][1]
        if rng.random() < 0.5: nb = doc()
        live[i] = (nt, nb)
        c.execute(f"UPDATE h SET title = {'NULL' if nt is None else lit(nt)}, body = {'NULL' if nb is None else lit(nb)} WHERE id = {i}")
    dead = rng.sample(sorted(live), min(len(live), rng.randint(0, 400)))
    if dead:
        c.execute(f"DELETE FROM h WHERE id IN ({', '.join(map(str, dead))})")
        for i in dead: del live[i]
    a = rng.choice(["checkpoint", "compact", "restart", "kill", "none"])
    if a == "checkpoint": c.execute("CHECKPOINT")
    if a == "compact": c.execute("CHECKPOINT"); c.execute("COMPACT h")
    if a in ("restart", "kill"):
        c.close(); (p.terminate() if a == "restart" else p.kill()); p.wait(); p, c = start()
ids = sorted(live)
for k in range(0, len(ids), 300):
    c.execute("INSERT INTO f VALUES " + ", ".join(f"({i}, {'NULL' if live[i][0] is None else lit(live[i][0])}, {'NULL' if live[i][1] is None else lit(live[i][1])})" for i in ids[k:k + 300]))
bad = 0
QS = W + ["apple banana", '"apple banana"', "zebra mike lima", "aple", "tokyo", "uber", "angstrom", "strasse", "istanbul", "coop", "co op", "oneil", "fine", "eclair", "日本", "x1y2 foo_bar"]
for stage in ("mem", "checkpointed"):
    for q in QS:
        for sql in (f"SELECT id FROM $T WHERE fts_match({lit(q)}) ORDER BY id",
                    f"SELECT id, round(bm25()::numeric, 4) FROM $T WHERE fts_match({lit(q)}) ORDER BY bm25() DESC, id LIMIT 25"):
            try:
                rh = c.execute(sql.replace("$T", "h")).fetchall(); rf = c.execute(sql.replace("$T", "f")).fetchall()
            except Exception as e:
                rh, rf = "err", str(e)[:200]
            if rh != rf:
                bad += 1
                print(f"DIFF[{stage}] {sql}\n  history: {str(rh)[:300]}\n  fresh  : {str(rf)[:300]}")
        # oracle for single plain ascii words: whole-word LIKE over the stored text
    c.execute("CHECKPOINT")
print("live rows:", len(live), "VERIFY:", str(c.execute("VERIFY DATABASE").fetchall())[:300])
c.close(); p.terminate(); p.wait()
print("TOTAL DIFFS:", bad); sys.exit(1 if bad else 0)
