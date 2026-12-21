#!/usr/bin/env python3
"""TXN: access-path equivalence inside an open transaction (read-your-writes + snapshot).

One session runs random INSERT/UPDATE/DELETE (+ SAVEPOINT / ROLLBACK TO / RELEASE) in an explicit
transaction while a second session commits changes to a disjoint id range. After every step the
same logical question is asked through the PK path, ordered index, IndexCount, Top-N, index
extremes, unique index, bitmap index, FTS index and a forced full scan, and compared with a Python
model of what the transaction must see. Prints every divergence.

Usage: python3 TXN-path-equivalence.py <port> [seed] [steps] [rows] [literal|bind]
"""
import random
import sys

import psycopg

PORT = int(sys.argv[1])
SEED = int(sys.argv[2]) if len(sys.argv) > 2 else 1
STEPS = int(sys.argv[3]) if len(sys.argv) > 3 else 120
ROWS = int(sys.argv[4]) if len(sys.argv) > 4 else 6000
NCAT, NTAG, NWORD = 40, 5, 7
rnd = random.Random(SEED)


CLIENT_SIDE = (sys.argv[5] if len(sys.argv) > 5 else "literal") == "literal"


def conn():
    # "literal": parameters are inlined client-side (planner sees constants, index paths are
    # chosen); "bind": extended protocol with $n parameters.
    return psycopg.connect(f"host=127.0.0.1 port={PORT} user=postgres dbname=postgres", autocommit=True,
                           cursor_factory=psycopg.ClientCursor if CLIENT_SIDE else psycopg.Cursor)


def rows_of(c, sql, params=None):
    return c.execute(sql, params).fetchall()


def mkrow(i):
    return {"id": i, "cat": i % NCAT, "price": i * 3, "tag": f"tag{i % NTAG}", "body": f"word{i % NWORD} common", "u": i}


a, b = conn(), conn()
a.execute("DROP TABLE IF EXISTS eq")
a.execute("CREATE TABLE eq (id INT PRIMARY KEY, cat INT NOT NULL, price INT NOT NULL, tag TEXT NOT NULL,"
          " body TEXT NOT NULL, u INT NOT NULL UNIQUE)")
a.execute("CREATE INDEX eq_cat ON eq USING ORDERED (cat ASC, price DESC)")
a.execute("CREATE INDEX eq_bm ON eq USING BITMAP (tag, cat)")
a.execute("CREATE INDEX eq_fts ON eq USING FULLTEXT (body)")
a.execute(f"INSERT INTO eq SELECT g, g % {NCAT}, g * 3, 'tag' || (g % {NTAG}), 'word' || (g % {NWORD}) || ' common', g"
          f" FROM generate_series(1, {ROWS}) g")
model = {i: mkrow(i) for i in range(1, ROWS + 1)}
divergences = []
plans_seen = {}


def note_plan(c, label, sql, params=None):
    if label in plans_seen:
        return
    plan = " | ".join(r[0].strip() for r in rows_of(c, "EXPLAIN " + sql, params))
    plans_seen[label] = plan


def check(c, m, where):
    """Compare all access paths in session c against model m."""
    def cmp(label, sql, expect, params=None, norm=sorted):
        note_plan(c, label, sql, params)
        try:
            got = rows_of(c, sql, params)
        except psycopg.Error as e:
            divergences.append((where, label, f"ERROR {e.sqlstate} {e}"))
            raise
        g, e = norm(got), norm(expect)
        if g != e:
            gs, es = set(map(tuple, g)), set(map(tuple, e))
            divergences.append((where, label, f"extra={sorted(gs - es)[:6]} missing={sorted(es - gs)[:6]} n_got={len(g)} n_exp={len(e)}"))

    vals = list(m.values())
    cat = rnd.randrange(NCAT)
    tag = f"tag{rnd.randrange(NTAG)}"
    word = f"word{rnd.randrange(NWORD)}"
    in_cat = [(r["id"],) for r in vals if r["cat"] == cat]
    cmp("scan cat", "SELECT id FROM eq WHERE cat + 0 = %s", in_cat, (cat,))
    cmp("ordered cat", "SELECT id FROM eq WHERE cat = %s", in_cat, (cat,))
    cmp("indexcount cat", "SELECT count(*) FROM eq WHERE cat = %s", [(len(in_cat),)], (cat,))
    cmp("count(*)", "SELECT count(*) FROM eq", [(len(vals),)])
    top = sorted((r for r in vals if r["cat"] == cat), key=lambda r: -r["price"])[:5]
    cmp("topn cat/price", "SELECT price FROM eq WHERE cat = %s ORDER BY price DESC LIMIT 5",
        [(r["price"],) for r in top], (cat,), norm=list)
    if vals:
        cmp("extremes", "SELECT min(cat), max(cat) FROM eq", [(min(r["cat"] for r in vals), max(r["cat"] for r in vals))])
    first = sorted(vals, key=lambda r: (r["cat"], -r["price"]))[:3]
    cmp("global order limit", "SELECT cat, price FROM eq ORDER BY cat, price DESC LIMIT 3",
        [(r["cat"], r["price"]) for r in first], norm=list)
    lo = rnd.randrange(NCAT)
    cmp("ordered range", "SELECT id FROM eq WHERE cat >= %s AND cat < %s AND price < 3000",
        [(r["id"],) for r in vals if lo <= r["cat"] < lo + 3 and r["price"] < 3000], (lo, lo + 3))
    in_tag = [(r["id"],) for r in vals if r["tag"] == tag]
    cmp("bitmap tag", "SELECT id FROM eq WHERE tag = %s", in_tag, (tag,))
    cmp("scan tag", "SELECT id FROM eq WHERE tag || '' = %s", in_tag, (tag,))
    grp = {}
    for r in vals:
        if r["tag"] == tag:
            grp[r["cat"]] = grp.get(r["cat"], 0) + 1
    cmp("bitmap group", "SELECT cat, count(*) FROM eq WHERE tag = %s GROUP BY cat", list(grp.items()), (tag,))
    cmp("bitmap tag+cat", "SELECT id FROM eq WHERE tag = %s AND cat IN (%s, %s)",
        [(r["id"],) for r in vals if r["tag"] == tag and r["cat"] in (cat, (cat + 1) % NCAT)], (tag, cat, (cat + 1) % NCAT))
    in_fts = [(r["id"],) for r in vals if word in r["body"].split()]
    cmp("fts", f"SELECT id FROM eq WHERE fts_match('{word}')", in_fts)
    cmp("fts count", f"SELECT count(*) FROM eq WHERE fts_match('{word}')", [(len(in_fts),)])
    # sample point lookups: touched rows + random
    ids = rnd.sample(sorted(m), min(6, len(m))) + [rnd.randrange(1, ROWS * 3) for _ in range(4)] + list(recent)[-6:]
    for i in ids:
        exp = [(m[i]["id"], m[i]["cat"], m[i]["price"], m[i]["tag"], m[i]["body"], m[i]["u"])] if i in m else []
        cmp("pk point", "SELECT id, cat, price, tag, body, u FROM eq WHERE id = %s", exp, (i,))
        uval = m[i]["u"] if i in m else i
        cmp("unique point", "SELECT id FROM eq WHERE u = %s", [(r["id"],) for r in vals if r["u"] == uval], (uval,))


recent = []
next_id = [ROWS + 1]
next_u = [10 * ROWS]


def mutate(c, m, lo, hi):
    """One random DML in id range [lo, hi) applied to session c and model m."""
    op = rnd.choice(["ins", "upd_cat", "upd_price", "upd_tag", "upd_body", "upd_u", "del", "del_reins", "upd_multi", "upd_range"])
    live = [i for i in m if lo <= i < hi]
    if op == "ins" or not live:
        i = next_id[0] if lo == 1 else next_id[0] + 10_000_000
        next_id[0] += 1
        r = mkrow(i)
        r["u"] = next_u[0]
        next_u[0] += 1
        c.execute("INSERT INTO eq VALUES (%s,%s,%s,%s,%s,%s)", (r["id"], r["cat"], r["price"], r["tag"], r["body"], r["u"]))
        m[i] = r
        recent.append(i)
        return op
    i = rnd.choice(live)
    recent.append(i)
    if op == "upd_cat":
        v = rnd.randrange(NCAT)
        c.execute("UPDATE eq SET cat = %s WHERE id = %s", (v, i))
        m[i]["cat"] = v
    elif op == "upd_price":
        v = rnd.randrange(100000)
        c.execute("UPDATE eq SET price = %s WHERE id = %s", (v, i))
        m[i]["price"] = v
    elif op == "upd_tag":
        v = f"tag{rnd.randrange(NTAG)}"
        c.execute("UPDATE eq SET tag = %s WHERE id = %s", (v, i))
        m[i]["tag"] = v
    elif op == "upd_body":
        v = f"word{rnd.randrange(NWORD)} common"
        c.execute("UPDATE eq SET body = %s WHERE id = %s", (v, i))
        m[i]["body"] = v
    elif op == "upd_u":
        v = next_u[0]
        next_u[0] += 1
        c.execute("UPDATE eq SET u = %s WHERE id = %s", (v, i))
        m[i]["u"] = v
    elif op == "del":
        c.execute("DELETE FROM eq WHERE id = %s", (i,))
        del m[i]
    elif op == "del_reins":
        old = m[i]
        c.execute("DELETE FROM eq WHERE id = %s", (i,))
        r = dict(old, cat=rnd.randrange(NCAT), tag=f"tag{rnd.randrange(NTAG)}", body=f"word{rnd.randrange(NWORD)} common")
        c.execute("INSERT INTO eq VALUES (%s,%s,%s,%s,%s,%s)", (r["id"], r["cat"], r["price"], r["tag"], r["body"], r["u"]))
        m[i] = r
    elif op == "upd_multi":
        v, t = rnd.randrange(NCAT), f"tag{rnd.randrange(NTAG)}"
        c.execute("UPDATE eq SET cat = %s, tag = %s, price = price + 1 WHERE id = %s", (v, t, i))
        m[i].update(cat=v, tag=t, price=m[i]["price"] + 1)
    elif op == "upd_range":
        cat = m[i]["cat"]
        t = f"tag{rnd.randrange(NTAG)}"
        n = c.execute("UPDATE eq SET tag = %s WHERE cat = %s AND id >= %s AND id < %s AND id %% 7 = 0", (t, cat, lo, hi)).rowcount
        k = 0
        for r in m.values():
            if r["cat"] == cat and lo <= r["id"] < hi and r["id"] % 7 == 0:
                r["tag"] = t
                k += 1
        if n != k:
            divergences.append(("upd_range", "rowcount", f"got {n} expected {k}"))
    return op


import copy

HALF = ROWS // 2
for rnd_round in range(3):
    a.execute("BEGIN")
    rows_of(a, "SELECT count(*) FROM eq")
    snap = copy.deepcopy(model)          # what A sees: snapshot + own writes
    committed = model                    # what B commits concurrently (ids >= HALF)
    sp_stack = []
    for step in range(STEPS):
        r = rnd.random()
        if r < 0.08:
            a.execute(f"SAVEPOINT s{len(sp_stack)}")
            sp_stack.append(copy.deepcopy(snap))
            what = "SAVEPOINT"
        elif r < 0.14 and sp_stack:
            k = rnd.randrange(len(sp_stack))
            a.execute(f"ROLLBACK TO SAVEPOINT s{k}")
            snap = copy.deepcopy(sp_stack[k])
            del sp_stack[k + 1:]
            what = f"ROLLBACK TO s{k}"
        elif r < 0.17 and sp_stack:
            k = rnd.randrange(len(sp_stack))
            a.execute(f"RELEASE SAVEPOINT s{k}")
            del sp_stack[k:]
            what = f"RELEASE s{k}"
        elif r < 0.35:
            what = "B:" + mutate(b, committed, HALF, 10**9)   # concurrent committed change, invisible to A
        else:
            what = "A:" + mutate(a, snap, 1, HALF)
        check(a, snap, f"round{rnd_round} step{step} after {what}")
        if len(divergences) > 12:
            break
    if len(divergences) > 12:
        a.execute("ROLLBACK")
        break
    if rnd_round == 1:
        a.execute("ROLLBACK")
    else:
        a.execute("COMMIT")
        for i in list(committed):
            if i < HALF:
                del committed[i]
        for i, r in snap.items():
            if i < HALF or (i > ROWS and i < 10_000_000):
                committed[i] = r
    model = committed
    check(a, model, f"round{rnd_round} after end (fresh snapshot)")
    check(b, model, f"round{rnd_round} after end (session B)")

print("plans used:")
for k, v in plans_seen.items():
    print(f"  {k}: {v}")
print(f"\n{len(divergences)} divergences (seed={SEED})")
for d in divergences[:40]:
    print("DIVERGENCE", d)
