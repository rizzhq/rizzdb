#!/usr/bin/env python3
"""STO differential probe: same DML on row/column tables with and without derived indexes.

Usage: STO_diff_storage.py <server-binary> <data-dir> <port> [seed] [rounds]
Starts its own rizzdb-server (--allow-maintenance), applies identical random
insert/update/delete rounds to four tables (row, column, row+indexes, column+indexes),
forces CHECKPOINT / COMPACT / restart between rounds, and asserts that a battery of
queries answers identically on all four tables and identically before/after maintenance.
Prints every divergence with the SQL that shows it; exit code 1 if any.
"""
import os, random, subprocess, sys, time, json
import psycopg

BIN, DATA, PORT = sys.argv[1], sys.argv[2], int(sys.argv[3])
SEED = int(sys.argv[4]) if len(sys.argv) > 4 else 1
ROUNDS = int(sys.argv[5]) if len(sys.argv) > 5 else 12
rng = random.Random(SEED)
TABLES = ["t_row", "t_col", "t_rowi", "t_coli"]
COLS = "id, i, s, d, f, n, n2, t, b, dt, ts, j, u, cat, big, nb, ni, nd"
SCHEMA = """(id BIGINT PRIMARY KEY, i BIGINT, s SMALLINT, d DOUBLE PRECISION, f REAL,
 n NUMERIC(38,10), n2 NUMERIC(12,2), t TEXT, b BOOLEAN, dt DATE, ts TIMESTAMP, j JSONB, u UUID,
 cat INT NOT NULL, big TEXT, nb BOOLEAN NOT NULL, ni BIGINT NOT NULL, nd DATE NOT NULL)"""
proc = None

def start():
    global proc
    os.makedirs(DATA, exist_ok=True)
    proc = subprocess.Popen([BIN, "--data", DATA, "--listen", f"127.0.0.1:{PORT}", "--allow-maintenance",
                             "--statement-timeout-secs", "120"],
                            stdout=open(DATA + ".log", "a"), stderr=subprocess.STDOUT)
    for _ in range(100):
        try:
            c = psycopg.connect(f"host=127.0.0.1 port={PORT} user=x dbname=x", autocommit=True)
            return c
        except Exception:
            time.sleep(0.1)
    raise SystemExit("server did not start")

def stop():
    proc.terminate(); proc.wait()

def kill():
    proc.kill(); proc.wait()

WORDS = ["alpha", "beta", "gamma", "delta", "Über", "naïve", "日本語", "x", "the", "quick", "brown", "fox", "ÅNGSTRÖM", "ß", "İstanbul", "e\u0301clair"]
COLORS = ["red", "green", "blue", None, 7, 7.5, True, {"a": 1}, [1, 2], ""]

def lit(v):
    if v is None: return "NULL"
    if isinstance(v, bool): return "true" if v else "false"
    if isinstance(v, (int,)): return str(v)
    return "'" + str(v).replace("'", "''") + "'"

def rnd_i():
    return rng.choice([None, 0, 1, -1, 5, 10, 99, 100, 101, 2**63 - 1, -2**63, 2**31, -2**31, rng.randint(-1000, 1000), rng.randint(-2**62, 2**62)])
def rnd_s():
    return rng.choice([None, 0, 1, -1, 32767, -32768, rng.randint(-100, 100)])
def rnd_d():
    return rng.choice([None, "NaN", "0", "-0", "Infinity", "-Infinity", "1e308", "-1e308", "5e-324", "1.5", "-1.5", "2.2250738585072014e-308", str(rng.uniform(-10, 10)), str(rng.randint(-5, 5))])
def rnd_f():
    return rng.choice([None, "NaN", "0", "-0", "Infinity", "-Infinity", "3.4e38", "1.5", "-1.5", str(rng.randint(-5, 5))])
def rnd_n():
    return rng.choice([None, "0", "-0.0000000001", "0.0000000001", "9999999999999999999999999999.9999999999", "-9999999999999999999999999999.9999999999", "1", "-1", "9223372036.8547758070", "9223372036.8547758080", "922337203.6854775807", "922337203.6854775808", "-922337203.6854775808", "-922337203.6854775809", str(rng.randint(-10**6, 10**6)) + "." + str(rng.randint(0, 999))])
def rnd_n2():
    return rng.choice([None, "0", "9999999999.99", "-9999999999.99", "0.01", "-0.01", f"{rng.randint(-1000,1000)}.{rng.randint(0,99):02d}"])
def rnd_t():
    k = rng.random()
    if k < 0.08: return None
    if k < 0.16: return ""
    if k < 0.20: return "x" * rng.choice([255, 256, 257, 4095, 4096, 4097, 5000, 12000])
    if k < 0.25: return rng.choice(["a", "a ", "A", "aa", "\u00ff", "\uffff", "\U0010ffff", "a\u0001", "ab", "b"])
    return " ".join(rng.choice(WORDS) for _ in range(rng.randint(1, 6)))
def rnd_b(): return rng.choice([None, True, False])
def rnd_dt(): return rng.choice([None, "0001-01-01", "9999-12-31", "1970-01-01", "1969-12-31", "2024-02-29", f"20{rng.randint(10,30)}-{rng.randint(1,12):02d}-{rng.randint(1,28):02d}"])
def rnd_ts(): return rng.choice([None, "0001-01-01 00:00:00", "9999-12-31 23:59:59.999999", "1970-01-01 00:00:00", "1969-12-31 23:59:59.999999", f"2024-{rng.randint(1,12):02d}-{rng.randint(1,28):02d} {rng.randint(0,23):02d}:{rng.randint(0,59):02d}:{rng.randint(0,59):02d}"])
def rnd_j():
    k = rng.random()
    if k < 0.1: return None
    o = {}
    if rng.random() < 0.8: o["color"] = rng.choice(COLORS)
    if rng.random() < 0.7: o["n"] = rng.choice([1, 2, 3, 2.5, "2", None, -1, 2**53, 10**18, 1e300, True])
    if rng.random() < 0.5: o["tag"] = rng.choice(WORDS)
    if rng.random() < 0.2: o["nested"] = {"k": rng.choice([1, "one", None]), "arr": [rng.randint(0, 3) for _ in range(rng.randint(0, 3))]}
    if rng.random() < 0.05: o["pad"] = "p" * rng.choice([100, 5000])
    if k < 0.15: return json.dumps(rng.choice([1, "str", [1, 2], None, True]))
    return json.dumps(o, ensure_ascii=False)
def rnd_u(): return rng.choice([None, "00000000-0000-0000-0000-000000000000", "ffffffff-ffff-ffff-ffff-ffffffffffff", "%08x-0000-4000-8000-%012x" % (rng.randint(0, 2**32 - 1), rng.randint(0, 2**48 - 1))])
def rnd_cat(): return rng.choice([0, 1, 2, 3, 4, 5, 2**31 - 1, -2**31])
def rnd_big():
    k = rng.random()
    if k < 0.7: return None
    return rng.choice(WORDS) * rng.choice([1, 500, 2000, 30000])

def nn(f):
    def g():
        while True:
            v = f()
            if v is not None: return v
    return g
GEN = dict(nb=nn(rnd_b), ni=nn(rnd_i), nd=nn(rnd_dt), i=rnd_i, s=rnd_s, d=rnd_d, f=rnd_f, n=rnd_n, n2=rnd_n2, t=rnd_t, b=rnd_b, dt=rnd_dt, ts=rnd_ts, j=rnd_j, u=rnd_u, cat=rnd_cat, big=rnd_big)
ORDER = ["i", "s", "d", "f", "n", "n2", "t", "b", "dt", "ts", "j", "u", "cat", "big", "nb", "ni", "nd"]

def row_sql(id_):
    return "(" + ", ".join([str(id_)] + [lit(GEN[c]()) for c in ORDER]) + ")"

def run_all(conn, sql_tmpl):
    for t in TABLES:
        conn.execute(sql_tmpl.replace("$T", t))

def setup(conn):
    for t in TABLES:
        st = "column" if "col" in t else "row"
        conn.execute(f"CREATE TABLE {t} {SCHEMA} WITH (storage = '{st}')")
    for t in ("t_rowi", "t_coli"):
        conn.execute(f"CREATE INDEX {t}_i ON {t} USING ORDERED (i)")
        conn.execute(f"CREATE INDEX {t}_dt ON {t} USING ORDERED (d DESC, t ASC)")
        conn.execute(f"CREATE INDEX {t}_n ON {t} USING ORDERED (n, s DESC)")
        conn.execute(f"CREATE INDEX {t}_tt ON {t} USING ORDERED (t DESC)")
        conn.execute(f"CREATE INDEX {t}_f ON {t} USING ORDERED (f, dt, ts)")
        conn.execute(f"CREATE INDEX {t}_u ON {t} USING ORDERED (u, b)")
        conn.execute(f"CREATE INDEX {t}_bm ON {t} USING BITMAP (cat, nb, ni BANDS (0, 10, 100))")
        conn.execute(f"CREATE INDEX {t}_bm2 ON {t} USING BITMAP (nd)")
        conn.execute(f"CREATE INDEX {t}_jb ON {t} USING BITMAP (j)")
        conn.execute(f"CREATE INDEX {t}_ft ON {t} USING FULLTEXT (t, j)")

QUERIES = []
def q(s): QUERIES.append(s)
q(f"SELECT {COLS} FROM $T ORDER BY id")
q("SELECT count(*), count(i), count(d), count(t), count(j), count(big) FROM $T")
q("SELECT min(i), max(i), min(s), max(s), min(n), max(n), min(n2), max(n2), min(t), max(t), min(dt), max(dt), min(ts), max(ts), min(u), max(u), min(d), max(d), min(f), max(f) FROM $T")
q("SELECT sum(n2), sum(s), count(*) FILTER (WHERE b), sum(length(big)) FROM $T")
for c, vals in dict(
    i=["0", "1", "-1", "10", "99", "100", "101", "9223372036854775807", "-9223372036854775808", "2147483648", "500"],
    s=["0", "32767", "-32768", "1"],
    d=["0", "'NaN'", "'Infinity'", "'-Infinity'", "1.5", "-1.5", "1e308", "5e-324"],
    f=["0", "'NaN'", "'Infinity'", "'-Infinity'", "1.5", "3.4e38"],
    n=["0", "1", "-1", "0.0000000001", "-0.0000000001", "9999999999999999999999999999.9999999999", "-9999999999999999999999999999.9999999999", "922337203.6854775807", "922337203.6854775808", "-922337203.6854775808", "9223372036.8547758070"],
    n2=["0", "0.01", "-0.01", "9999999999.99", "-9999999999.99"],
    t=["''", "'a'", "'a '", "'A'", "'alpha'", "'b'", "'x'", "'\u00ff'", "'\U0010ffff'", "'" + "x" * 256 + "'", "'" + "x" * 4096 + "'", "'日本語'"],
    dt=["'0001-01-01'", "'9999-12-31'", "'1970-01-01'", "'2024-02-29'", "'2020-06-15'"],
    ts=["'0001-01-01 00:00:00'", "'9999-12-31 23:59:59.999999'", "'1970-01-01 00:00:00'", "'2024-06-15 12:00:00'"],
    u=["'00000000-0000-0000-0000-000000000000'", "'ffffffff-ffff-ffff-ffff-ffffffffffff'", "'80000000-0000-4000-8000-000000000000'"],
    cat=["0", "3", "5", "2147483647", "-2147483648"],
).items():
    for v in vals:
        for op in ["=", "<", "<=", ">", ">=", "<>"]:
            q(f"SELECT id FROM $T WHERE {c} {op} {v} ORDER BY id")
    q(f"SELECT id FROM $T WHERE {c} IS NULL ORDER BY id")
    q(f"SELECT id FROM $T WHERE {c} IS NOT NULL ORDER BY id")
    q(f"SELECT id FROM $T WHERE {c} BETWEEN {vals[0]} AND {vals[-1]} ORDER BY id")
    q(f"SELECT id FROM $T WHERE {c} IN ({', '.join(vals[:4])}) ORDER BY id")
    q(f"SELECT id, {c} FROM $T ORDER BY {c}, id LIMIT 15")
    q(f"SELECT id, {c} FROM $T ORDER BY {c} DESC, id LIMIT 15")
    q(f"SELECT id, {c} FROM $T ORDER BY {c} NULLS FIRST, id LIMIT 15")
    q(f"SELECT id, {c} FROM $T ORDER BY {c} DESC NULLS LAST, id DESC LIMIT 15")
    q(f"SELECT {c}, count(*) FROM $T GROUP BY {c} ORDER BY 2 DESC, 1 LIMIT 50")
for v in ["0", "1", "-1", "10", "9", "99", "100", "101", "9223372036854775807", "-9223372036854775808"]:
    for op in ["=", "<", "<=", ">", ">="]:
        q(f"SELECT id FROM $T WHERE ni {op} {v} ORDER BY id")
        q(f"SELECT count(*) FROM $T WHERE cat = 1 AND ni {op} {v}")
for v in ["'0001-01-01'", "'9999-12-31'", "'1970-01-01'", "'2024-02-29'"]:
    for op in ["=", "<", ">="]:
        q(f"SELECT id FROM $T WHERE nd {op} {v} ORDER BY id")
q("SELECT id FROM $T WHERE nb ORDER BY id")
q("SELECT id FROM $T WHERE NOT nb AND cat = 2 ORDER BY id")
q("SELECT id FROM $T WHERE cat = 3 AND nb ORDER BY id")
q("SELECT id FROM $T WHERE cat IN (1, 2) OR nb = false ORDER BY id")
q("SELECT id FROM $T WHERE cat = 1 AND ni >= 10 AND ni < 100 ORDER BY id")
q("SELECT id FROM $T WHERE ni >= 0 AND ni < 10 ORDER BY id")
q("SELECT cat, nb, count(*) FROM $T GROUP BY cat, nb ORDER BY 1, 2")
q("SELECT id FROM $T WHERE b ORDER BY id")
q("SELECT id FROM $T WHERE NOT b ORDER BY id")
q("SELECT id FROM $T WHERE b IS NULL ORDER BY id")
q("SELECT id FROM $T WHERE cat = 3 AND b ORDER BY id")
q("SELECT id FROM $T WHERE cat IN (1, 2) OR b = false ORDER BY id")
q("SELECT id FROM $T WHERE cat = 1 AND i >= 10 AND i < 100 ORDER BY id")
q("SELECT id FROM $T WHERE i >= 0 AND i < 10 ORDER BY id")
q("SELECT id FROM $T WHERE i >= 100 ORDER BY id")
q("SELECT id FROM $T WHERE i < 0 AND s = 0 ORDER BY id")
q("SELECT id FROM $T WHERE d > 0 AND t >= 'b' ORDER BY id")
q("SELECT id FROM $T WHERE d = 1.5 AND t = 'x' ORDER BY id")
q("SELECT id, d, t FROM $T ORDER BY d DESC, t ASC, id LIMIT 30")
q("SELECT id FROM $T WHERE n > 0 AND s < 0 ORDER BY id")
q("SELECT id FROM $T WHERE t LIKE 'a%' ORDER BY id")
q("SELECT id FROM $T WHERE t LIKE 'x%' ORDER BY id")
q("SELECT id FROM $T WHERE t LIKE '%fox%' ORDER BY id")
q("SELECT id FROM $T WHERE big LIKE 'alpha%' ORDER BY id")
q("SELECT id, length(t), length(big) FROM $T WHERE length(t) > 200 OR big IS NOT NULL ORDER BY id")
q("SELECT id, md5(big) FROM $T WHERE big IS NOT NULL ORDER BY id")
for path, vals in {"color": ["'red'", "'green'", "''", "'7'", "'true'"], "n": ["'1'", "'2'", "'2.5'"], "tag": ["'alpha'", "'日本語'"]}.items():
    for v in vals:
        q(f"SELECT id FROM $T WHERE j->>'{path}' = {v} ORDER BY id")
    q(f"SELECT id FROM $T WHERE j->>'{path}' IS NULL ORDER BY id")
    q(f"SELECT id FROM $T WHERE j->'{path}' IS NOT NULL ORDER BY id")
    q(f"SELECT j->>'{path}', count(*) FROM $T GROUP BY 1 ORDER BY 2 DESC, 1")
q("SELECT id FROM $T WHERE (j->>'n')::text > '1' ORDER BY id")
q("SELECT id FROM $T WHERE j->'nested'->>'k' = 'one' ORDER BY id")
q("SELECT id, j->'nested'->'arr'->0 FROM $T WHERE j->'nested' IS NOT NULL ORDER BY id")
FTS = ["alpha", "fox", "quick brown", '"quick brown"', "über", "naïve", "日本語", "ångström", "istanbul", "red", "x", "the", "éclair", "alpah", "ß"]

def fetch(conn, sql):
    try:
        return ("ok", conn.execute(sql).fetchall())
    except Exception as e:
        return ("err", str(e).splitlines()[0])

def norm(rows):
    return [tuple(str(c) for c in r) for r in rows]

bad = 0
def compare(conn, label, snap=None):
    global bad
    out = {}
    qs = list(QUERIES)
    for t in ("t_rowi", "t_coli"):
        pass
    for sql in qs:
        res = {t: fetch(conn, sql.replace("$T", t)) for t in TABLES}
        base = res["t_row"]
        key = base if base[0] == "err" else ("ok", norm(base[1]))
        out[sql] = key
        for t in TABLES[1:]:
            r = res[t]
            k = r if r[0] == "err" else ("ok", norm(r[1]))
            if k != key:
                bad += 1
                print(f"DIVERGENCE[{label}] {sql.replace('$T', t)}\n   t_row : {str(key)[:600]}\n   {t}: {str(k)[:600]}")
    # FTS: indexed tables only (row-indexed vs column-indexed)
    for term in FTS:
        sql = f"SELECT id FROM $T WHERE fts_match({lit(term)}) ORDER BY id"
        a = fetch(conn, sql.replace("$T", "t_rowi")); b = fetch(conn, sql.replace("$T", "t_coli"))
        out[sql] = a if a[0] == "err" else ("ok", norm(a[1]))
        if a != b:
            bad += 1
            print(f"DIVERGENCE[{label}] {sql}\n   t_rowi: {str(a)[:400]}\n   t_coli: {str(b)[:400]}")
        sql2 = f"SELECT id, bm25() FROM $T WHERE fts_match({lit(term)}) ORDER BY bm25() DESC, id LIMIT 10"
        a = fetch(conn, sql2.replace("$T", "t_rowi")); b = fetch(conn, sql2.replace("$T", "t_coli"))
        out[sql2] = a if a[0] == "err" else ("ok", norm(a[1]))
        if a != b:
            bad += 1
            print(f"DIVERGENCE[{label}] {sql2}\n   t_rowi: {str(a)[:400]}\n   t_coli: {str(b)[:400]}")
    if snap is not None:
        for sql, v in out.items():
            if snap.get(sql) != v:
                bad += 1
                print(f"CHANGED-BY-MAINTENANCE[{label}] {sql}\n   before: {str(snap.get(sql))[:600]}\n   after : {str(v)[:600]}")
    return out

conn = start()
import atexit
atexit.register(lambda: proc.poll() is None and proc.kill())
setup(conn)
next_id = 1
live = set()
for rnd in range(ROUNDS):
    # inserts
    n = rng.choice([5, 50, 300, 1500])
    ids = list(range(next_id, next_id + n)); next_id += n
    for chunk in range(0, n, 100):
        vals = ", ".join(row_sql(i) for i in ids[chunk:chunk + 100])
        run_all(conn, f"INSERT INTO $T ({COLS}) VALUES {vals}")
    live.update(ids)
    # updates
    for _ in range(rng.randint(1, 12)):
        if not live: break
        c = rng.choice(ORDER)
        k = rng.random()
        if k < 0.5:
            tgt = rng.sample(sorted(live), min(len(live), rng.randint(1, 20)))
            where = f"id IN ({', '.join(map(str, tgt))})"
        elif k < 0.8:
            lo = rng.randint(1, next_id); where = f"id BETWEEN {lo} AND {lo + rng.randint(0, 200)}"
        else:
            where = f"id % {rng.randint(2, 9)} = 0"
        cs = [c] + ([rng.choice(ORDER)] if rng.random() < 0.3 else [])
        sets = ", ".join(f"{x} = {lit(GEN[x]())}" for x in dict.fromkeys(cs))
        run_all(conn, f"UPDATE $T SET {sets} WHERE {where}")
    # deletes
    for _ in range(rng.randint(0, 3)):
        k = rng.random()
        if k < 0.5 and live:
            tgt = rng.sample(sorted(live), min(len(live), rng.randint(1, 30)))
        elif k < 0.9:
            lo = rng.randint(1, next_id); tgt = [x for x in range(lo, lo + rng.randint(0, 100)) if x in live]
        else:
            tgt = [x for x in live if x % 7 == 3]
        if tgt:
            run_all(conn, f"DELETE FROM $T WHERE id IN ({', '.join(map(str, tgt))})")
            live.difference_update(tgt)
    # re-insert some deleted ids (row-id / key reuse)
    dead = [x for x in range(1, next_id) if x not in live]
    if dead and rng.random() < 0.6:
        back = rng.sample(dead, min(len(dead), 20))
        run_all(conn, f"INSERT INTO $T ({COLS}) VALUES " + ", ".join(row_sql(i) for i in back))
        live.update(back)
    snap = compare(conn, f"round {rnd} pre-maint")
    act = rng.choice(["checkpoint", "compact", "both", "restart", "kill", "none"])
    if act in ("checkpoint", "both"):
        conn.execute("CHECKPOINT")
    if act in ("compact", "both"):
        for t in TABLES: conn.execute(f"COMPACT {t}")
    if act == "restart":
        conn.close(); stop(); conn = start()
    if act == "kill":
        conn.close(); kill(); conn = start()
    if act != "none":
        compare(conn, f"round {rnd} post-{act}", snap)
    print(f"round {rnd}: rows={len(live)} act={act} divergences so far={bad}", flush=True)
r = fetch(conn, "VERIFY DATABASE")
print("VERIFY DATABASE:", str(r)[:500])
conn.close(); stop()
print("TOTAL DIVERGENCES:", bad)
sys.exit(1 if bad else 0)
