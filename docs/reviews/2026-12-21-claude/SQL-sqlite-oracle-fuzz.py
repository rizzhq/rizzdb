#!/usr/bin/env python3
"""SQL: multi-table differential fuzz of RizzDB against SQLite (python stdlib) as an oracle.

Restricted to the SQL subset where SQLite and PostgreSQL semantics agree (integer + - *,
comparisons, three-valued logic, CASE/COALESCE, inner/left joins, GROUP BY with
count/sum/min/max, IN / NOT IN / EXISTS subqueries, UNION/INTERSECT/EXCEPT, DISTINCT). Results are
compared as multisets. Each query runs against a row-layout and a column-layout + indexed copy.

Usage: SQL-sqlite-oracle-fuzz.py [--port 55400] [--seed 1] [--queries 3000]
"""
import argparse, random, sqlite3, sys
import psycopg

ap = argparse.ArgumentParser()
ap.add_argument("--port", type=int, default=55400)
ap.add_argument("--seed", type=int, default=1)
ap.add_argument("--queries", type=int, default=3000)
args = ap.parse_args()
rnd = random.Random(args.seed)
pg = psycopg.connect(f"host=127.0.0.1 port={args.port} user=u password=pw dbname=postgres", autocommit=True)
cur = pg.cursor()
lite = sqlite3.connect(":memory:")

TABLES = {"t1": ["a", "b", "c", "s"], "t2": ["a", "b", "d", "s"], "t3": ["b", "e", "s"]}
def mk(suffix, storage, idx):
    for t, cols in TABLES.items():
        name = t + suffix
        cur.execute(f"DROP TABLE IF EXISTS {name}")
        defs = ", ".join(f"{c} {'text' if c == 's' else 'int'}" for c in cols)
        cur.execute(f"CREATE TABLE {name} (id int primary key, {defs}) WITH (storage = '{storage}')")
        if idx:
            cur.execute(f"CREATE INDEX {name}_i1 ON {name} USING ORDERED ({cols[0]})")
            cur.execute(f"CREATE INDEX {name}_i2 ON {name} USING ORDERED ({cols[1]} DESC, {cols[0]})")
for t, cols in TABLES.items():
    defs = ", ".join(f"{c} {'text' if c == 's' else 'int'}" for c in cols)
    lite.execute(f"CREATE TABLE {t} (id int primary key, {defs})")
mk("r", "row", False); mk("c", "column", True)
for t, cols in TABLES.items():
    n = rnd.randint(20, 60)
    rows = []
    for i in range(1, n + 1):
        r = [i]
        for c in cols:
            if c == "s": r.append(rnd.choice([None, "a", "b", "ab", "", "B", "zz"]))
            else: r.append(rnd.choice([None, None] + list(range(-3, 8))))
        rows.append(tuple(r))
    ph = ",".join("?" * (len(cols) + 1))
    lite.executemany(f"INSERT INTO {t} VALUES ({ph})", rows)
    for sfx in ("r", "c"):
        cur.executemany(f"INSERT INTO {t}{sfx} VALUES ({','.join(['%s'] * (len(cols) + 1))})", rows)

def col(aliases):
    al, t = rnd.choice(aliases)
    c = rnd.choice(["id"] + [x for x in TABLES[t] if x != "s"])
    return f"{al}.{c}"
def scol(aliases):
    al, t = rnd.choice(aliases); return f"{al}.s"
def expr(aliases, d=0):
    k = rnd.random()
    if d < 2 and k < 0.2: return f"({expr(aliases, d+1)} {rnd.choice(['+', '-', '*'])} {expr(aliases, d+1)})"
    if d < 2 and k < 0.3: return f"COALESCE({expr(aliases, d+1)}, {expr(aliases, d+1)})"
    if d < 2 and k < 0.38: return f"CASE WHEN {pred(aliases, d+1)} THEN {expr(aliases, d+1)} ELSE {expr(aliases, d+1)} END"
    if k < 0.55: return str(rnd.randint(-3, 8))
    return col(aliases)
def pred(aliases, d=0, sub=True):
    k = rnd.random()
    if d < 2 and k < 0.22: return f"({pred(aliases, d+1, sub)} {rnd.choice(['AND', 'OR'])} {pred(aliases, d+1, sub)})"
    if d < 2 and k < 0.30: return f"NOT ({pred(aliases, d+1, sub)})"
    if k < 0.55: return f"{expr(aliases, d+1)} {rnd.choice(['=', '<>', '<', '<=', '>', '>='])} {expr(aliases, d+1)}"
    if k < 0.63: return f"{col(aliases)} IS {rnd.choice(['', 'NOT '])}NULL"
    if k < 0.70: return f"{col(aliases)} {rnd.choice(['', 'NOT '])}BETWEEN {rnd.randint(-3, 3)} AND {rnd.randint(0, 8)}"
    if k < 0.78: return f"{col(aliases)} {rnd.choice(['', 'NOT '])}IN ({', '.join(rnd.choice(['NULL'] + [str(x) for x in range(-3, 8)]) for _ in range(rnd.randint(1, 4)))})"
    if k < 0.84: return f"{scol(aliases)} {rnd.choice(['=', '<>', '<', '>='])} '{rnd.choice(['a', 'b', 'ab', '', 'B'])}'"
    if sub and d < 2:
        t = rnd.choice(list(TABLES)); al = f"q{d}{rnd.randint(0, 99)}"
        inner_aliases = [(al, t)]
        c = rnd.choice([x for x in TABLES[t] if x != "s"])
        corr = f" WHERE {al}.{rnd.choice([x for x in TABLES[t] if x != 's'])} {rnd.choice(['=', '<', '>='])} {col(aliases)}" if rnd.random() < 0.5 else (f" WHERE {pred(inner_aliases, d+1, False)}" if rnd.random() < 0.5 else "")
        form = rnd.random()
        if form < 0.35: return f"{col(aliases)} {rnd.choice(['', 'NOT '])}IN (SELECT {al}.{c} FROM {t}@ {al}{corr})"
        if form < 0.7: return f"{rnd.choice(['', 'NOT '])}EXISTS (SELECT 1 FROM {t}@ {al}{corr})"
        return f"{expr(aliases, 2)} {rnd.choice(['=', '<', '>'])} (SELECT {rnd.choice(['count(*)', f'max({al}.{c})', f'min({al}.{c})', f'sum({al}.{c})', f'count({al}.{c})'])} FROM {t}@ {al}{corr})"
    return f"{col(aliases)} = {col(aliases)}"

def gen():
    nt = rnd.choice([1, 1, 2, 2, 3])
    ts = [rnd.choice(list(TABLES)) for _ in range(nt)]
    aliases = [(f"x{i}", t) for i, t in enumerate(ts)]
    frm = f"{ts[0]}@ x0"
    for i in range(1, nt):
        jt = rnd.choice(["JOIN", "LEFT JOIN", "JOIN", "LEFT JOIN", "CROSS JOIN"])
        left = aliases[:i]
        if jt == "CROSS JOIN": frm += f" CROSS JOIN {ts[i]}@ x{i}"
        else:
            lc = col(left); rc = f"x{i}.{rnd.choice([x for x in TABLES[ts[i]] if x != 's'] + ['id'])}"
            on = f"{lc} = {rc}"
            if rnd.random() < 0.3: on += f" AND {pred(aliases[:i+1], 1, False)}"
            if rnd.random() < 0.1: on = pred(aliases[:i+1], 1, False)
            frm += f" {jt} {ts[i]}@ x{i} ON {on}"
    where = f" WHERE {pred(aliases)}" if rnd.random() < 0.8 else ""
    k = rnd.random()
    if k < 0.4:
        sel = ", ".join(expr(aliases) if rnd.random() < 0.5 else col(aliases) for _ in range(rnd.randint(1, 3)))
        return f"SELECT {rnd.choice(['', '', 'DISTINCT '])}{sel} FROM {frm}{where}"
    if k < 0.75:
        g = [col(aliases) for _ in range(rnd.randint(1, 2))]
        aggs = ", ".join(rnd.choice([f"count(*)", f"count({col(aliases)})", f"sum({col(aliases)})", f"min({col(aliases)})", f"max({col(aliases)})", f"count(DISTINCT {col(aliases)})", f"min({scol(aliases)})"]) for _ in range(rnd.randint(1, 3)))
        having = f" HAVING {rnd.choice(['count(*)', f'sum({col(aliases)})', f'max({col(aliases)})'])} {rnd.choice(['>', '<=', '='])} {rnd.randint(0, 5)}" if rnd.random() < 0.3 else ""
        if rnd.random() < 0.25: return f"SELECT {aggs} FROM {frm}{where}{having}"
        return f"SELECT {', '.join(g)}, {aggs} FROM {frm}{where} GROUP BY {', '.join(g)}{having}"
    if k < 0.9:
        c1 = col(aliases); t2 = rnd.choice(list(TABLES)); c2 = rnd.choice([x for x in TABLES[t2] if x != "s"])
        op = rnd.choice(["UNION", "UNION ALL", "INTERSECT", "EXCEPT"])
        return f"SELECT {c1} FROM {frm}{where} {op} SELECT y.{c2} FROM {t2}@ y"
    o = col(aliases)
    return f"SELECT {o}, count(*) FROM {frm}{where} GROUP BY {o} ORDER BY 2 DESC, 1 LIMIT 100"

def norm(rows): return sorted(tuple(int(v) if isinstance(v, bool) else v for v in r) for r in map(tuple, rows)).__repr__() if False else sorted((tuple(r) for r in rows), key=repr)
bad = 0; errs = {}; ok = 0
for qi in range(args.queries):
    q = gen()
    try:
        want = norm(lite.execute(q.replace("@", "")).fetchall())
    except sqlite3.Error as e:
        continue
    for sfx in ("r", "c"):
        try:
            cur.execute(q.replace("@", sfx)); got = norm(cur.fetchall())
        except psycopg.Error as e:
            key = str(e).splitlines()[0][:70]; errs[key] = errs.get(key, 0) + 1
            if "internal error" in key or e.sqlstate in ("XX000",): print("INTERNAL:", q.replace("@", sfx)); bad += 1
            continue
        ok += 1
        if got != want:
            bad += 1
            print(f"MISMATCH[{sfx}]: {q.replace('@', sfx)}\n   sqlite n={len(want)} {want[:4]}\n   rizzdb n={len(got)} {got[:4]}")
    if bad >= 25: break
print(f"done queries={qi+1} compared={ok} mismatches={bad}")
for k, v in sorted(errs.items(), key=lambda x: -x[1])[:12]: print("  err", v, k)
sys.exit(1 if bad else 0)
