#!/usr/bin/env python3
"""STO probe: composite ordered indexes (ASC/DESC, nullable, text/float/decimal components)
must answer range / prefix / IN / ORDER BY ... LIMIT queries exactly like an unindexed twin.

Usage: STO_ordered_bounds.py <server-binary> <data-dir> <port> [seed] [queries]
Rows are spread over memtable, level-0 and compacted runs with updates and deletes in between.
"""
import os, random, subprocess, sys, time
import psycopg
BIN, DATA, PORT = sys.argv[1], sys.argv[2], int(sys.argv[3])
rng = random.Random(int(sys.argv[4]) if len(sys.argv) > 4 else 1)
NQ = int(sys.argv[5]) if len(sys.argv) > 5 else 1500
DSN = f"host=127.0.0.1 port={PORT} user=x dbname=x"
proc = subprocess.Popen([BIN, "--data", DATA, "--listen", f"127.0.0.1:{PORT}", "--allow-maintenance"], stdout=open(DATA + ".log", "a"), stderr=subprocess.STDOUT)
for _ in range(100):
    try: c = psycopg.connect(DSN, autocommit=True); break
    except Exception: time.sleep(0.1)
A = [None, -1, 0, 1, 2, 9223372036854775807, -9223372036854775808]
B = [None, "", "a", "a\u0001", "aa", "ab", "b", "\u00ff", "\U0010ffff", "A"]
C = [None, "NaN", "-Infinity", "Infinity", "0", "-0", "1.5", "-1.5", "1e-300"]
D = [None, "0.00", "-0.01", "0.01", "99999999.99", "-99999999.99", "1.10"]
def lit(v, kind):
    if v is None: return "NULL"
    if kind in "bcd": return "'" + v + "'"
    return str(v)
for t in ("p", "q"):
    c.execute(f"CREATE TABLE {t} (id BIGINT PRIMARY KEY, a BIGINT, b TEXT, c DOUBLE PRECISION, d NUMERIC(10,2), e INT NOT NULL) WITH (storage = '{'row' if rng.random() < 0.5 else 'column'}')")
for ddl in ("CREATE INDEX p1 ON p USING ORDERED (a ASC, b DESC, c ASC)", "CREATE INDEX p2 ON p USING ORDERED (b DESC, d DESC)", "CREATE INDEX p3 ON p USING ORDERED (c DESC, a)",
            "CREATE INDEX p4 ON p USING ORDERED (d, e DESC, b)", "CREATE INDEX p5 ON p USING ORDERED (e, a DESC)"):
    c.execute(ddl)
def both(sql):
    for t in ("p", "q"): c.execute(sql.replace("$T", t))
nid = 1
for rnd in range(6):
    rows = []
    for _ in range(700):
        rows.append(f"({nid}, {lit(rng.choice(A),'a')}, {lit(rng.choice(B),'b')}, {lit(rng.choice(C),'c')}, {lit(rng.choice(D),'d')}, {rng.randrange(4)})"); nid += 1
    both("INSERT INTO $T VALUES " + ", ".join(rows))
    for _ in range(5):
        k = rng.randrange(2, 9); col = rng.choice("abcd")
        both(f"UPDATE $T SET {col} = {lit(rng.choice(dict(a=A, b=B, c=C, d=D)[col]), col)} WHERE id % {k} = {rng.randrange(k)}")
    both(f"DELETE FROM $T WHERE id % 13 = {rnd}")
    if rnd < 5:
        c.execute("CHECKPOINT")
        if rnd % 2 == 0: c.execute("COMPACT p"); c.execute("COMPACT q")
OPS = ["=", "<", "<=", ">", ">=", "<>"]
def pred(col):
    dom = dict(a=A, b=B, c=C, d=D)[col]
    k = rng.random()
    if k < 0.08: return f"{col} IS NULL"
    if k < 0.14: return f"{col} IS NOT NULL"
    vals = [v for v in dom if v is not None]
    if k < 0.24: return f"{col} IN ({', '.join(lit(v, col) for v in rng.sample(vals, rng.randint(1, 3)))})"
    if k < 0.34:
        x, y = rng.choice(vals), rng.choice(vals); return f"{col} BETWEEN {lit(x, col)} AND {lit(y, col)}"
    if k < 0.40: return f"{col} {rng.choice(['>', '>='])} {lit(rng.choice(vals), col)} AND {col} {rng.choice(['<', '<='])} {lit(rng.choice(vals), col)}"
    return f"{col} {rng.choice(OPS)} {lit(rng.choice(vals), col)}"
bad = 0; used = {}
for qn in range(NQ):
    cols = rng.sample("abcd", rng.randint(1, 3))
    where = " AND ".join(pred(x) for x in cols)
    if rng.random() < 0.3: where += f" AND e = {rng.randrange(4)}"
    k = rng.random()
    if k < 0.4: sql = f"SELECT id FROM $T WHERE {where} ORDER BY id"
    elif k < 0.8:
        oc = rng.sample("abcde", rng.randint(1, 3))
        order = ", ".join(f"{x}{rng.choice(['', ' DESC', ' ASC', ' DESC NULLS LAST', ' NULLS FIRST'])}" for x in oc)
        sql = f"SELECT id, {', '.join(oc)} FROM $T WHERE {where} ORDER BY {order}, id LIMIT {rng.choice([1, 3, 10, 50])}"
        if rng.random() < 0.3: sql = f"SELECT id, {', '.join(oc)} FROM $T ORDER BY {order}, id LIMIT {rng.choice([1, 5, 40])} OFFSET {rng.choice([0, 1, 30])}"
    else: sql = f"SELECT count(*), min(a), max(b), min(d) FROM $T WHERE {where}"
    try: rp = c.execute(sql.replace("$T", "p")).fetchall()
    except Exception as e: rp = "ERR " + str(e)[:150]
    try: rq = c.execute(sql.replace("$T", "q")).fetchall()
    except Exception as e: rq = "ERR " + str(e)[:150]
    try:
        pl = c.execute("EXPLAIN " + sql.replace("$T", "p")).fetchall()[-1][0].split()[0]; used[pl] = used.get(pl, 0) + 1
    except Exception: pass
    if str(rp) != str(rq):
        bad += 1
        if bad <= 12:
            print(f"DIVERGENCE: {sql.replace('$T', 'p')}\n   indexed  : {str(rp)[:300]}\n   unindexed: {str(rq)[:300]}\n   plan: {c.execute('EXPLAIN ' + sql.replace('$T', 'p')).fetchall()}")
print("plan leaf usage:", used)
print("VERIFY:", str(c.execute("VERIFY DATABASE").fetchall())[:300])
proc.terminate(); proc.wait()
print("DIVERGENCES:", bad, "of", NQ); sys.exit(1 if bad else 0)
