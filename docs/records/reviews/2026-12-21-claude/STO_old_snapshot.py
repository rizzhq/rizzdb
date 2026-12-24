#!/usr/bin/env python3
"""STO probe: an old snapshot must keep answering identically on every access path while
updates, deletes, CHECKPOINT, COMPACT, index delta flush/merge and blob GC run underneath.

Usage: STO_old_snapshot.py <server-binary> <data-dir> <port> [storage] [rounds]
Connection A opens a transaction and records a battery of answers (scan, PK, ordered index,
bitmap, JSON bitmap, full-text, blob reads). Connection B then churns the table for several
rounds (update every indexed column, delete, reinsert, rewrite blobs) with CHECKPOINT and
COMPACT between rounds. After every round A re-runs the battery inside its still-open
transaction; any change is printed. Exit code 1 if any.
"""
import os, subprocess, sys, time, random
import psycopg
BIN, DATA, PORT = sys.argv[1], sys.argv[2], int(sys.argv[3])
STORAGE = sys.argv[4] if len(sys.argv) > 4 else "column"
ROUNDS = int(sys.argv[5]) if len(sys.argv) > 5 else 8
DSN = f"host=127.0.0.1 port={PORT} user=x dbname=x"
p = subprocess.Popen([BIN, "--data", DATA, "--listen", f"127.0.0.1:{PORT}", "--allow-maintenance", "--idle-in-txn-timeout-secs", "3000"],
                     stdout=open(DATA + ".log", "a"), stderr=subprocess.STDOUT)
for _ in range(100):
    try: B = psycopg.connect(DSN, autocommit=True); break
    except Exception: time.sleep(0.1)
A = psycopg.connect(DSN, autocommit=True)
rng = random.Random(7)
B.execute(f"""CREATE TABLE s (id BIGINT PRIMARY KEY, v BIGINT, grp INT NOT NULL, tag TEXT, j JSONB, pad TEXT)
    WITH (storage = '{STORAGE}')""")
B.execute("CREATE INDEX s_v ON s USING ORDERED (v DESC, tag)")
B.execute("CREATE INDEX s_g ON s USING BITMAP (grp)")
B.execute("CREATE INDEX s_j ON s USING BITMAP (j)")
B.execute("CREATE INDEX s_f ON s USING FULLTEXT (tag)")
N = 4000
def row(i, gen):
    pad = "NULL" if i % 25 else "'" + (f"g{gen}i{i}" * 1500) + "'"
    return f"({i}, {i * 7 % 1000 + gen}, {(i + gen) % 6}, 'word{(i + gen) % 9} gen{gen} common', '{{\"k\":\"v{(i + gen) % 5}\",\"n\":{i % 3}}}', {pad})"
for k in range(1, N + 1, 500):
    B.execute("INSERT INTO s VALUES " + ", ".join(row(i, 0) for i in range(k, k + 500)))
B.execute("CHECKPOINT")
Q = ["SELECT count(*), sum(v), sum(grp), count(tag), count(pad), sum(length(pad)) FROM s",
     "SELECT id, v, grp, tag, j::text FROM s ORDER BY id",
     "SELECT id, substr(pad, 1, 30), length(pad) FROM s WHERE pad IS NOT NULL ORDER BY id",
     "SELECT id, v FROM s WHERE v BETWEEN 100 AND 140 ORDER BY v DESC, tag, id",
     "SELECT id, v FROM s ORDER BY v DESC, tag, id LIMIT 50",
     "SELECT id FROM s WHERE v = 500 ORDER BY id",
     "SELECT grp, count(*) FROM s GROUP BY grp ORDER BY grp",
     "SELECT j->>'k', count(*) FROM s GROUP BY 1 ORDER BY 1",
     "SELECT id, tag FROM s WHERE id IN (1, 2, 25, 50, 1999, 2000, 3999, 4000)"]
Q += [f"SELECT id FROM s WHERE grp = {g} ORDER BY id" for g in range(6)]
Q += [f"SELECT id FROM s WHERE j->>'k' = 'v{g}' ORDER BY id" for g in range(5)]
Q += [f"SELECT id FROM s WHERE fts_match('word{g}') ORDER BY id" for g in range(9)]
Q += ["SELECT id FROM s WHERE fts_match('gen0') ORDER BY id", "SELECT count(*) FROM s WHERE fts_match('gen1')",
      "SELECT id, round(bm25()::numeric, 4) FROM s WHERE fts_match('word3 common') ORDER BY bm25() DESC, id LIMIT 20"]
def battery():
    out = []
    for q in Q:
        try: out.append(A.execute(q).fetchall())
        except Exception as e: out.append("ERR " + str(e).splitlines()[0][:200])
    return out
A.execute("BEGIN")
base = battery()
bad = 0
for r in range(1, ROUNDS + 1):
    B.execute(f"UPDATE s SET v = v + 1, grp = (grp + 1) % 6, tag = 'word' || ((id + {r}) % 9) || ' gen{r} common', j = ('{{\"k\":\"v' || ((id + {r}) % 5) || '\"}}')::jsonb WHERE id % 3 = {r % 3}")
    B.execute(f"UPDATE s SET pad = repeat('r{r}x', 2000) WHERE id % 50 = 0")
    B.execute(f"DELETE FROM s WHERE id % 17 = {r}")
    B.execute("INSERT INTO s VALUES " + ", ".join(row(N + r * 1000 + i, r) for i in range(300)))
    if r % 2 == 0:
        B.execute("INSERT INTO s VALUES " + ", ".join(row(i, r) for i in range(1, N + 1) if i % 17 == r - 1 and i % 2 == 0))
    B.execute("CHECKPOINT"); B.execute("COMPACT s"); B.execute("CHECKPOINT")
    time.sleep(1.5)  # let background GC / merges / blob GC run
    got = battery()
    diffs = [(q, b, g) for q, b, g in zip(Q, base, got) if b != g]
    for q, b, g in diffs[:6]:
        bad += 1
        print(f"ROUND {r}: OLD SNAPSHOT CHANGED: {q}\n   before: {str(b)[:300]}\n   after : {str(g)[:300]}")
    print(f"round {r}: {len(diffs)} changed answers; latest count={B.execute('SELECT count(*) FROM s').fetchone()[0]}", flush=True)
A.execute("COMMIT")
print("VERIFY:", str(B.execute("VERIFY DATABASE").fetchall())[:300])
print("blb files:", len([f for f in os.listdir(DATA) if f.endswith('.blb')]))
p.terminate(); p.wait()
print("TOTAL CHANGED:", bad); sys.exit(1 if bad else 0)
