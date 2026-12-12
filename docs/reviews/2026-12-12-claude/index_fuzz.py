"""Randomized differential: indexed rizzdb tables (row + column) vs PostgreSQL.

Usage: python3 docs/reviews/2026-12-12-claude/index_fuzz.py [--seed S] [--rounds N]

Applies the same random INSERT/UPDATE/DELETE stream (with NULLs, boundary values and
occasional CHECKPOINT / COMPACT / SIGKILL+restart on rizzdb) to PostgreSQL and to two
rizzdb tables carrying ordered, bitmap (with BANDS) and unique indexes, then compares
random filtered / ordered / limited / aggregated queries. Every ORDER BY is total
(ends in the primary key) so results must match exactly.
"""

from __future__ import annotations

import argparse
import random
import sys

import psycopg

from common import Postgres, Rizz

VALS_A = [None, -5, -1, 0, 1, 2, 3, 5, 9, 10, 11, 19, 20, 21, 50, 1000000, -1000000]
VALS_B = [None, 0, 1, 2, 3, 4]
VALS_S = [None, "", "a", "A", "ab", "abc", "b", "B", "é", "z", "aa", "a b", "Zebra", "10", "9"]
VALS_D = [None, "0.00", "-0.01", "1.50", "1.05", "10.00", "99.99", "-99.99"]


def lit(v) -> str:
    if v is None:
        return "NULL"
    if isinstance(v, str):
        return "'" + v.replace("'", "''") + "'"
    return str(v)


def pred(rnd: random.Random) -> str:
    def atom() -> str:
        k = rnd.randrange(20)
        if k == 16:
            return f"c {rnd.choice(['=', '<>', '<', '>='])} {rnd.randint(0, 4)}"
        if k == 17:
            return f"c IN ({rnd.randint(0, 4)}, {rnd.randint(0, 5)})"
        if k == 18:
            return f"n {rnd.choice(['<', '<=', '>', '>=', '=', '<>'])} {rnd.choice([-1, 0, 1, 9, 10, 11, 19, 20, 21])}"
        if k == 19:
            return f"c = {rnd.randint(0, 4)} AND n BETWEEN {rnd.choice([-5, 0, 1, 10])} AND {rnd.choice([9, 10, 19, 20, 50])}"
        a, a2 = rnd.choice(VALS_A[1:]), rnd.choice(VALS_A[1:])
        if k == 0:
            return f"a {rnd.choice(['<', '<=', '>', '>=', '=', '<>'])} {a}"
        if k == 1:
            return f"a BETWEEN {min(a, a2)} AND {max(a, a2)}"
        if k == 2:
            return f"a IN ({', '.join(lit(rnd.choice(VALS_A)) for _ in range(rnd.randint(1, 4)))})"
        if k == 3:
            return rnd.choice(["a IS NULL", "a IS NOT NULL", "b IS NULL", "s IS NULL", "d IS NOT NULL"])
        if k == 4:
            return f"b {rnd.choice(['=', '<>', '<', '>='])} {rnd.choice(VALS_B[1:])}"
        if k == 5:
            return f"b IN ({', '.join(lit(rnd.choice(VALS_B)) for _ in range(rnd.randint(1, 3)))})"
        if k == 6:
            return f"s {rnd.choice(['<', '<=', '>', '>=', '=', '<>'])} {lit(rnd.choice(VALS_S[1:]))}"
        if k == 7:
            return f"s LIKE {lit(rnd.choice(['a%', '%a', '%', 'a_', '', 'A%', '_']))}"
        if k == 8:
            return f"d {rnd.choice(['<', '<=', '>', '>=', '=', '<>'])} {rnd.choice(VALS_D[1:])}"
        if k == 9:
            return f"a {rnd.choice(['<', '>', '=', '<=', '>='])} {rnd.choice(['2.5', '10.0', '-0.5', '1e1', '20.000'])}"
        if k == 10:
            return f"a = b + {rnd.randint(-1, 9)}"
        if k == 11:
            return f"a NOT IN ({', '.join(lit(rnd.choice(VALS_A)) for _ in range(rnd.randint(1, 3)))})"
        if k == 12:
            return f"a IS DISTINCT FROM {lit(rnd.choice(VALS_A))}"
        if k == 13:
            return f"u {rnd.choice(['=', '<', '>='])} {rnd.randint(0, 400)}"
        if k == 14:
            return f"id {rnd.choice(['=', '<', '>=', '<>'])} {rnd.randint(0, 300)}"
        return f"a = {a} AND b = {rnd.choice(VALS_B[1:])}"

    p = atom()
    for _ in range(rnd.randint(0, 2)):
        p = f"({p}) {rnd.choice(['AND', 'OR'])} ({atom()})"
        if rnd.random() < 0.15:
            p = f"NOT ({p})"
    return p


def query(rnd: random.Random) -> str:
    w = pred(rnd)
    k = rnd.randrange(8)
    if k == 0:
        return f"SELECT id, a, b, s, d FROM {{T}} WHERE {w} ORDER BY id"
    if k == 1:
        d1, d2 = rnd.choice(["ASC", "DESC"]), rnd.choice(["ASC", "DESC"])
        n1 = rnd.choice(["", " NULLS FIRST", " NULLS LAST"])
        return (f"SELECT id, a, b FROM {{T}} WHERE {w} ORDER BY a {d1}{n1}, b {d2}, id "
                f"LIMIT {rnd.choice([0, 1, 3, 10, 1000])} OFFSET {rnd.choice([0, 0, 1, 5])}")
    if k == 2:
        return f"SELECT count(*), count(a), sum(b), min(a), max(a), min(s), max(s), min(d), max(d) FROM {{T}} WHERE {w}"
    if k == 3:
        return f"SELECT b, count(*), min(a), max(a) FROM {{T}} WHERE {w} GROUP BY b ORDER BY b NULLS FIRST"
    if k == 4:
        return f"SELECT id, s FROM {{T}} WHERE {w} ORDER BY s {rnd.choice(['ASC', 'DESC'])} NULLS LAST, id LIMIT {rnd.choice([1, 5, 50])}"
    if k == 5:
        return f"SELECT DISTINCT a, b FROM {{T}} WHERE {w} ORDER BY a NULLS FIRST, b NULLS FIRST"
    if k == 6:
        return f"SELECT min(a), max(a), count(*), min(u), max(u) FROM {{T}}"
    return (f"SELECT x.id, y.id FROM {{T}} x JOIN {{T}} y ON x.a = y.b WHERE x.id < {rnd.randint(0, 60)} "
            f"AND y.c {rnd.choice(['=', '<>'])} {rnd.randint(0, 4)} ORDER BY 1, 2 LIMIT 200")


def norm(rows):
    return [tuple(str(v) if v is not None else None for v in r) for r in rows]


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--seed", type=int, default=1)
    ap.add_argument("--rounds", type=int, default=30)
    a = ap.parse_args()
    rnd = random.Random(a.seed)
    rz, pg = Rizz("--allow-maintenance"), Postgres()
    cols = "(id int PRIMARY KEY, a int, b int, s text, d numeric(8,2), u int, c int NOT NULL, n int NOT NULL)"
    r, p = rz.connect(), pg.connect()
    p.execute(f"CREATE TABLE t {cols}")
    p.execute("CREATE UNIQUE INDEX ON t (u)")
    p.execute("ALTER TABLE t ALTER COLUMN s TYPE text COLLATE \"C\"")
    tables = {"tr": "row", "tc": "column"}
    for t, st in tables.items():
        r.execute(f"CREATE TABLE {t} {cols} WITH (storage = '{st}')")
        r.execute(f"CREATE UNIQUE INDEX {t}_u ON {t} USING ORDERED (u ASC)")
        r.execute(f"CREATE INDEX {t}_ab ON {t} USING ORDERED (a ASC, b DESC, id ASC)")
        r.execute(f"CREATE INDEX {t}_s ON {t} USING ORDERED (s DESC)")
        r.execute(f"CREATE INDEX {t}_d ON {t} USING ORDERED (d ASC)")
        r.execute(f"CREATE INDEX {t}_bm ON {t} USING BITMAP (c, n BANDS (0, 10, 20))")
    import time

    time.sleep(1.0)  # let the (empty) index builds finish; see finding 1
    next_id, diffs, nq = 0, 0, 0
    for rd in range(a.rounds):
        for _ in range(rnd.randint(5, 40)):
            k = rnd.random()
            if k < 0.5:
                rows = []
                for _ in range(rnd.randint(1, 8)):
                    next_id += 1
                    rows.append(f"({next_id}, {lit(rnd.choice(VALS_A))}, {lit(rnd.choice(VALS_B))}, "
                                f"{lit(rnd.choice(VALS_S))}, {rnd.choice(VALS_D) or 'NULL'}, {lit(rnd.choice([None, next_id]))}, {rnd.randint(0, 4)}, {rnd.choice(VALS_A[1:-2])})")
                stmt = "INSERT INTO {T} VALUES " + ", ".join(rows)
            elif k < 0.8:
                sets = rnd.sample([f"a = {lit(rnd.choice(VALS_A))}", f"b = {lit(rnd.choice(VALS_B))}",
                                   f"s = {lit(rnd.choice(VALS_S))}", f"d = {rnd.choice(VALS_D) or 'NULL'}",
                                   "a = a + 1", "u = NULL", f"c = {rnd.randint(0, 4)}", f"n = {rnd.choice(VALS_A[1:-2])}"], rnd.randint(1, 3))
                if len({x.split()[0] for x in sets}) != len(sets):
                    continue
                stmt = f"UPDATE {{T}} SET {', '.join(sets)} WHERE {pred(rnd)}"
            else:
                stmt = f"DELETE FROM {{T}} WHERE {pred(rnd)} AND id % {rnd.randint(2, 5)} = 0"
            outs = []
            for conn, t in ((p, "t"), (r, "tr"), (r, "tc")):
                try:
                    outs.append(("ok", conn.execute(stmt.replace("{T}", t)).rowcount))
                except psycopg.Error as e:
                    outs.append(("err", e.sqlstate))
            if len({o[0] for o in outs}) != 1 or (outs[0][0] == "ok" and len({o[1] for o in outs}) != 1):
                diffs += 1
                print(f"DML DIFF round {rd}: {stmt}\n   pg/row/column = {outs}", flush=True)
        maint = rnd.random()
        try:
            if maint < 0.25:
                r.execute("CHECKPOINT")
            elif maint < 0.45:
                r.execute(f"COMPACT {rnd.choice(list(tables))}")
            elif maint < 0.6:
                rz.restart()
                r = rz.connect()
        except psycopg.Error as e:
            print("maintenance error:", e)
        for _ in range(60):
            q = query(rnd)
            nq += 1
            try:
                want = ("ok", norm(p.execute(q.replace("{T}", "t")).fetchall()))
            except psycopg.Error as e:
                want = ("err", e.sqlstate)
            for t in tables:
                try:
                    got = ("ok", norm(r.execute(q.replace("{T}", t)).fetchall()))
                except psycopg.Error as e:
                    got = ("err", e.sqlstate, str(e).splitlines()[0][:80])
                if got[:2] != want[:2] and not (got[0] == want[0] == "err"):
                    diffs += 1
                    if diffs <= 25:
                        print(f"QUERY DIFF round {rd} [{t}]: {q.replace('{T}', t)}\n   pg:   {str(want)[:300]}\n   rizz: {str(got)[:300]}", flush=True)
    n = p.execute("SELECT count(*) FROM t").fetchone()[0]
    print(f"seed={a.seed} rounds={a.rounds} rows={n} queries={nq} diffs={diffs}")
    return 1 if diffs else 0


if __name__ == "__main__":
    sys.exit(main())
