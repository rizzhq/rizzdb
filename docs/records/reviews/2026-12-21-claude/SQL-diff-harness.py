#!/usr/bin/env python3
"""SQL optimizer-equivalence differential harness (review 2026-12-21, area SQL).

Builds the same data in four table variants (row/column x with/without ordered+bitmap
indexes) and checks that every generated query returns the same multiset in all variants.

Usage: SQL-diff-harness.py [--port 55400] [--seed N] [--queries N] [--rows N]
Needs a running rizzdb-server (user u / password pw) and psycopg.
"""
import argparse, random, sys
import psycopg

ap = argparse.ArgumentParser()
ap.add_argument("--port", type=int, default=55400)
ap.add_argument("--seed", type=int, default=1)
ap.add_argument("--queries", type=int, default=2000)
ap.add_argument("--rows", type=int, default=600)
ap.add_argument("--checkpoint", action="store_true")
args = ap.parse_args()
rnd = random.Random(args.seed)
conn = psycopg.connect(f"host=127.0.0.1 port={args.port} user=u password=pw dbname=postgres", autocommit=True)
cur = conn.cursor()

VARIANTS = {"r0": ("row", False), "r1": ("row", True), "c0": ("column", False), "c1": ("column", True)}
COLS = "id int primary key, a int, b int not null, c int, d text, e int, f float8, n numeric(10,2), t text, s smallint, g bigint, tn text not null, en int not null"

def lit(v):
    if v is None: return "NULL"
    if isinstance(v, str): return "'" + v.replace("'", "''") + "'"
    return str(v)

def setup():
    for name, (storage, idx) in VARIANTS.items():
        cur.execute(f"DROP TABLE IF EXISTS {name}")
        cur.execute(f"CREATE TABLE {name} ({COLS}) WITH (storage = '{storage}')")
        if idx:
            cur.execute(f"CREATE INDEX {name}_a ON {name} USING ORDERED (a)")
            cur.execute(f"CREATE INDEX {name}_bc ON {name} USING ORDERED (b ASC, c DESC)")
            cur.execute(f"CREATE INDEX {name}_d ON {name} USING ORDERED (d DESC)")
            cur.execute(f"CREATE INDEX {name}_n ON {name} USING ORDERED (n)")
            cur.execute(f"CREATE INDEX {name}_f ON {name} USING ORDERED (f)")
            cur.execute(f"CREATE INDEX {name}_g ON {name} USING ORDERED (g DESC, s)")
            cur.execute(f"CREATE INDEX {name}_bm ON {name} USING BITMAP (tn, en BANDS (10, 20, 50))")
    rows = []
    words = ["", "a", "A", "ab", "abc", "abd", "b", "ba", "z", "é", "a%", "a_c", "ab ", " ab"]
    for i in range(1, args.rows + 1):
        a = rnd.choice([None] + list(range(-5, 30)))
        b = rnd.randint(0, 9)
        c = rnd.choice([None, None] + list(range(0, 12)))
        d = rnd.choice([None] + words)
        e = rnd.choice([None, 0, 5, 9, 10, 11, 19, 20, 21, 49, 50, 51, 100, -1])
        f = rnd.choice([None, 0.0, 1.5, -1.5, 2.0, 1e300, -1e300, "'NaN'", "'Infinity'", "'-Infinity'", 0.1, 3.0])
        n = rnd.choice([None, "0.00", "1.50", "-1.50", "2.00", "99999999.99", "-99999999.99", "0.01", "10.10"])
        t = rnd.choice([None, "red", "green", "blue", "Red", ""])
        s = rnd.choice([None, -32768, 32767, 0, 1, 2, 3])
        g = rnd.choice([None, -9223372036854775808, 9223372036854775807, 0, 1, 2, 2147483648, -2147483649])
        rows.append((i, a, b, c, d, e, f, n, t, s, g, t or "none", e if e is not None else 7))
    def fmt(r):
        i, a, b, c, d, e, f, n, t, s, g, tn, en = r
        fs = "NULL" if f is None else (f if isinstance(f, str) else repr(f))
        return f"({i},{lit(a)},{b},{lit(c)},{lit(d)},{lit(e)},{fs},{'NULL' if n is None else n},{lit(t)},{lit(s)},{lit(g)},{lit(tn)},{en})"
    for name in VARIANTS:
        for k in range(0, len(rows), 200):
            cur.execute(f"INSERT INTO {name} VALUES " + ",".join(fmt(r) for r in rows[k:k+200]))
        if args.checkpoint and name.endswith("1"):
            pass
    if args.checkpoint:
        cur.execute("CHECKPOINT")
        # more rows + updates + deletes after checkpoint so memtable and SST both hold data
        for name in VARIANTS:
            cur.execute(f"UPDATE {name} SET a = a + 1, c = NULL WHERE id % 7 = 0")
            cur.execute(f"DELETE FROM {name} WHERE id % 11 = 0")
            cur.execute(f"UPDATE {name} SET d = 'abc', t = 'blue', tn = 'blue', en = 20, e = 20, n = 1.50, f = 1.5, g = 1, s = 1 WHERE id % 13 = 0")

CMP = ["=", "<>", "<", "<=", ">", ">="]
def pred(depth=0):
    k = rnd.random()
    if depth < 2 and k < 0.25:
        return f"({pred(depth+1)} {rnd.choice(['AND','OR'])} {pred(depth+1)})"
    if depth < 2 and k < 0.30:
        return f"NOT ({pred(depth+1)})"
    col = rnd.choice(["id", "a", "b", "c", "d", "e", "f", "n", "t", "s", "g", "a", "b", "c", "d", "tn", "en", "tn", "en"])
    op = rnd.choice(CMP)
    form = rnd.random()
    if col in ("id", "a", "b", "c", "e", "s", "g", "en"):
        vals = {"id": [0, 1, 2, 300, 600, 601, -1], "a": [-6, -5, 0, 5, 29, 30, 31], "b": [-1, 0, 5, 9, 10],
                "c": [-1, 0, 6, 11, 12], "e": [-1, 0, 9, 10, 11, 19, 20, 21, 49, 50, 51, 100, 101], "en": [-1, 0, 7, 9, 10, 11, 19, 20, 21, 49, 50, 51, 100, 101],
                "s": [-32768, 32767, 0, 1, 2, 3], "g": [-9223372036854775808, 9223372036854775807, 0, 1, 2, 2147483648, -2147483649]}[col]
        v = rnd.choice(vals)
        if form < 0.45:
            alt = rnd.choice([str(v), str(v), f"'{v}'", f"{v}.0", f"{v}.5", f"{v}::bigint", f"{v}::numeric", f"{v}.5::float8"])
            if col == "g" and abs(v) > 2**62: alt = rnd.choice([str(v), f"'{v}'"])
            if col == "s" and "bigint" in alt: alt = str(v)
            return f"{col} {op} {alt}"
        if form < 0.6:
            v2 = rnd.choice(vals)
            return f"{col} {rnd.choice(['BETWEEN','NOT BETWEEN'])} {v} AND {v2}"
        if form < 0.8:
            lst = ",".join(rnd.choice([str(x) for x in vals] + ["NULL"]) for _ in range(rnd.randint(1, 4)))
            return f"{col} {rnd.choice(['IN','NOT IN'])} ({lst})"
        if form < 0.9:
            return f"{col} IS {rnd.choice(['', 'NOT '])}NULL"
        if form < 0.95:
            return f"{col} IS {rnd.choice(['', 'NOT '])}DISTINCT FROM {rnd.choice([str(v), 'NULL'])}"
        return f"{col} {op} {rnd.choice(['b', 'c', 'a', 'e'])}"
    if col in ("d", "t", "tn"):
        vals = ["", "a", "A", "ab", "abc", "abd", "b", "ba", "z", "é", "a%", "a_c", "ab ", " ab", "red", "green", "blue", "Red", "zz"]
        v = rnd.choice(vals)
        if form < 0.4: return f"{col} {op} {lit(v)}"
        if form < 0.6:
            pat = rnd.choice(["a%", "ab%", "%b", "a_", "a\\%%", "a\\_c", "%", "", "_", "ab", "A%", "é%", "re%", "%e%", "a%c"])
            return f"{col} {rnd.choice(['LIKE','NOT LIKE','ILIKE'])} {lit(pat)}"
        if form < 0.75:
            return f"{col} {rnd.choice(['BETWEEN','NOT BETWEEN'])} {lit(v)} AND {lit(rnd.choice(vals))}"
        if form < 0.9:
            lst = ",".join(rnd.choice([lit(x) for x in vals] + ["NULL"]) for _ in range(rnd.randint(1, 4)))
            return f"{col} {rnd.choice(['IN','NOT IN'])} ({lst})"
        return f"{col} IS {rnd.choice(['', 'NOT '])}NULL"
    if col == "f":
        v = rnd.choice(["0", "1.5", "-1.5", "2", "1e300", "-1e300", "'NaN'", "'Infinity'", "'-Infinity'", "0.1", "3", "1", "0.1::numeric", "2::int"])
        if form < 0.7: return f"f {op} {v}"
        if form < 0.85: return f"f BETWEEN {v} AND {rnd.choice(['2', '1e300', chr(39)+'NaN'+chr(39), chr(39)+'Infinity'+chr(39)])}"
        return f"f IS {rnd.choice(['', 'NOT '])}NULL"
    if col == "n":
        v = rnd.choice(["0", "1.5", "-1.5", "2", "99999999.99", "-99999999.99", "0.01", "10.1", "1.505", "1.495", "1.5::float8", "2::int", "0.001", "100000000"])
        if form < 0.7: return f"n {op} {v}"
        if form < 0.85: return f"n BETWEEN {v} AND {rnd.choice(['2', '10.10', '99999999.99', '1.505'])}"
        return f"n IS {rnd.choice(['', 'NOT '])}NULL"

ORDER_COLS = ["a", "b", "c", "d", "e", "f", "n", "t", "s", "g", "id"]
def gen_query(tbl):
    """Return (sql template with {T}, mode). mode: 'set' multiset compare; 'ord' exact."""
    k = rnd.random()
    where = "" if rnd.random() < 0.1 else "WHERE " + pred()
    if k < 0.35:
        return f"SELECT id, a, b, c, d, e, f::text, n, t, s, g FROM {{T}} {where}", "set"
    if k < 0.65:
        ocs = rnd.sample(ORDER_COLS, rnd.randint(1, 3))
        ob = []
        for c in ocs:
            ob.append(c + rnd.choice(["", " ASC", " DESC"]) + rnd.choice(["", "", " NULLS FIRST", " NULLS LAST"]))
        if "id" not in ocs: ob.append("id" + rnd.choice(["", " DESC"]))
        lim = rnd.choice(["", "LIMIT 0", "LIMIT 1", "LIMIT 3", "LIMIT 10", "LIMIT 50", "LIMIT 1000"])
        off = rnd.choice(["", "", "OFFSET 0", "OFFSET 1", "OFFSET 5", "OFFSET 100000"])
        return f"SELECT id, a, b, c, d, e, f::text, n, t, s, g FROM {{T}} {where} ORDER BY {', '.join(ob)} {lim} {off}", "ord"
    if k < 0.8:
        agg = rnd.choice(["count(*)", "count(a)", "min(a)", "max(a)", "min(c)", "max(c)", "min(d)", "max(d)", "min(n)", "max(n)", "sum(a)", "min(g)", "max(g)",
                          "min(f)::text", "max(f)::text", "min(id)", "max(id)", "min(b)", "max(b)", "count(distinct a)", "sum(n)", "avg(n)", "min(s)", "max(s)", "min(t)", "max(t)", "min(e)", "max(e)"])
        agg2 = rnd.choice(["count(*)", "min(a)", "max(c)", "max(d)", "min(n)"])
        return f"SELECT {agg}, {agg2} FROM {{T}} {where}", "set"
    if k < 0.92:
        gc = rnd.choice(["a", "b", "c", "d", "e", "t", "s", "g", "n", "f::text"])
        agg = rnd.choice(["count(*)", "min(a)", "max(c)", "sum(b)", "count(d)", "min(n)", "max(g)"])
        return f"SELECT {gc}, {agg} FROM {{T}} {where} GROUP BY 1", "set"
    gc = rnd.choice(["a", "b", "c", "d", "e", "t", "s", "g", "n"])
    return f"SELECT DISTINCT {gc} FROM {{T}} {where}", "set"

def run(sql):
    try:
        cur.execute(sql)
        return ("ok", cur.fetchall())
    except psycopg.Error as e:
        return ("err", (e.sqlstate, str(e).splitlines()[0]))

def norm(mode, res):
    st, rows = res
    if st == "err": return ("err", rows[0])
    if mode == "set": return ("ok", sorted(rows, key=repr))
    return ("ok", rows)

setup()
bad = 0
errs = {}
for qi in range(args.queries):
    tmpl, mode = gen_query("x")
    out = {}
    for name in VARIANTS:
        out[name] = norm(mode, run(tmpl.format(T=name)))
    base = out["r0"]
    if base[0] == "err":
        errs[base[1]] = errs.get(base[1], 0) + 1
    if any(out[n] != base for n in VARIANTS):
        bad += 1
        print("MISMATCH:", tmpl)
        for n in VARIANTS:
            r = out[n]
            desc = f"{r[0]} n={len(r[1]) if r[0]=='ok' else r[1]}"
            print("   ", n, desc, "" if out[n] == base else "<-- differs")
            if r[0] == "ok" and base[0] == "ok" and out[n] != base:
                sa, sb = set(map(repr, base[1])), set(map(repr, r[1]))
                print("      only r0:", list(sa - sb)[:3], " only", n, ":", list(sb - sa)[:3])
        if bad >= 40: break
print(f"done queries={qi+1} mismatches={bad} errors={errs}")
sys.exit(1 if bad else 0)
