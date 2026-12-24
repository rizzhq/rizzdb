"""Deterministic two-session interleavings checking constraint invariants under SI.

Usage: python3 docs/reviews/2026-12-12-claude/iso_constraints.py [--storage row|column]

Each scenario runs fixed steps on sessions s1/s2 (errors are recorded, a failed
transaction is rolled back), then asserts an invariant that must hold on any
correct engine regardless of which transaction wins.
"""

from __future__ import annotations

import sys

import psycopg

from common import Rizz

STORAGE = sys.argv[2] if len(sys.argv) > 2 else "row"
rz = Rizz()
results: list[tuple[str, bool, str]] = []


class S:
    def __init__(self) -> None:
        self.c = rz.connect()
        self.log: list[str] = []

    def x(self, sql: str):
        try:
            cur = self.c.execute(sql)
            rows = cur.fetchall() if cur.description else cur.rowcount
            self.log.append(f"{sql} -> {rows}")
            return rows
        except psycopg.Error as e:
            self.log.append(f"{sql} -> ERR {e.sqlstate} {str(e).splitlines()[0]}")
            return None


def scenario(name: str, setup: list[str], steps: list[tuple[int, str]], check_sql: str, ok):
    admin = rz.connect()
    for s in setup:
        admin.execute(s.replace("{W}", f"WITH (storage = '{STORAGE}')"))
    ss = {1: S(), 2: S()}
    for who, sql in steps:
        ss[who].x(sql)
    try:
        rows = admin.execute(check_sql).fetchall()
        good = ok(rows)
    except psycopg.Error as e:
        rows, good = f"check failed: {e}", False
    full = "\n      ".join(f"s{w}> {line}" for w in (1, 2) for line in ss[w].log)
    results.append((name, good, f"check={rows}\n      {full}"))
    print(("ok   " if good else "FAIL ") + name + ("" if good else f"\n      check={rows}\n      {full}"), flush=True)
    for s in ss.values():
        s.c.close()
    admin.close()


scenario(
    "unique-secondary concurrent insert",
    ["CREATE TABLE u1 (id int PRIMARY KEY, u int UNIQUE) {W}"],
    [(1, "BEGIN"), (2, "BEGIN"), (1, "INSERT INTO u1 VALUES (1, 5)"), (2, "INSERT INTO u1 VALUES (2, 5)"), (1, "COMMIT"), (2, "COMMIT")],
    "SELECT u, count(*) FROM u1 GROUP BY u HAVING count(*) > 1",
    lambda r: r == [],
)
scenario(
    "unique-secondary update-into vs insert",
    ["CREATE TABLE u2 (id int PRIMARY KEY, u int UNIQUE) {W}", "INSERT INTO u2 VALUES (1, 1)"],
    [(1, "BEGIN"), (2, "BEGIN"), (1, "UPDATE u2 SET u = 5 WHERE id = 1"), (2, "INSERT INTO u2 VALUES (2, 5)"), (2, "COMMIT"), (1, "COMMIT")],
    "SELECT u, count(*) FROM u2 GROUP BY u HAVING count(*) > 1",
    lambda r: r == [],
)
scenario(
    "unique: two updates of different rows into same value",
    ["CREATE TABLE u3 (id int PRIMARY KEY, u int UNIQUE) {W}", "INSERT INTO u3 VALUES (1, 1), (2, 2)"],
    [(1, "BEGIN"), (2, "BEGIN"), (1, "UPDATE u3 SET u = 9 WHERE id = 1"), (2, "UPDATE u3 SET u = 9 WHERE id = 2"), (1, "COMMIT"), (2, "COMMIT")],
    "SELECT u, count(*) FROM u3 GROUP BY u HAVING count(*) > 1",
    lambda r: r == [],
)
scenario(
    "unique composite index concurrent insert",
    ["CREATE TABLE u4 (id int PRIMARY KEY, a int, b text) {W}", "CREATE UNIQUE INDEX u4i ON u4 USING ORDERED (a ASC, b ASC)"],
    [(1, "BEGIN"), (2, "BEGIN"), (1, "INSERT INTO u4 VALUES (1, 1, 'x')"), (2, "INSERT INTO u4 VALUES (2, 1, 'x')"), (2, "COMMIT"), (1, "COMMIT")],
    "SELECT a, b, count(*) FROM u4 GROUP BY a, b HAVING count(*) > 1",
    lambda r: r == [],
)
scenario(
    "unique: delete+reinsert in s1 vs insert in s2",
    ["CREATE TABLE u5 (id int PRIMARY KEY, u int UNIQUE) {W}", "INSERT INTO u5 VALUES (1, 1)"],
    [(1, "BEGIN"), (2, "BEGIN"), (1, "DELETE FROM u5 WHERE id = 1"), (1, "INSERT INTO u5 VALUES (3, 1)"), (1, "COMMIT"), (2, "INSERT INTO u5 VALUES (4, 1)"), (2, "COMMIT")],
    "SELECT u, count(*) FROM u5 GROUP BY u HAVING count(*) > 1",
    lambda r: r == [],
)
scenario(
    "unique: s2 snapshot predates delete, inserts freed value while s1 re-adds it",
    ["CREATE TABLE u6 (id int PRIMARY KEY, u int UNIQUE) {W}", "INSERT INTO u6 VALUES (1, 1)"],
    [(2, "BEGIN"), (2, "SELECT count(*) FROM u6"), (1, "DELETE FROM u6 WHERE id = 1"), (2, "INSERT INTO u6 VALUES (4, 1)"), (1, "INSERT INTO u6 VALUES (5, 1)"), (2, "COMMIT")],
    "SELECT u, count(*) FROM u6 GROUP BY u HAVING count(*) > 1",
    lambda r: r == [],
)
scenario(
    "pk concurrent insert",
    ["CREATE TABLE k1 (id int PRIMARY KEY, v int) {W}"],
    [(1, "BEGIN"), (2, "BEGIN"), (1, "INSERT INTO k1 VALUES (1, 1)"), (2, "INSERT INTO k1 VALUES (1, 2)"), (1, "COMMIT"), (2, "COMMIT")],
    "SELECT count(*) FROM k1",
    lambda r: r == [(1,)],
)
scenario(
    "pk composite concurrent insert",
    ["CREATE TABLE k2 (a int, b text, v int, PRIMARY KEY (a, b)) {W}"],
    [(1, "BEGIN"), (2, "BEGIN"), (1, "INSERT INTO k2 VALUES (1, 'a', 1)"), (2, "INSERT INTO k2 VALUES (1, 'a', 2)"), (2, "COMMIT"), (1, "COMMIT")],
    "SELECT count(*) FROM k2",
    lambda r: r == [(1,)],
)
FK = [
    "CREATE TABLE {p} (id int PRIMARY KEY, v int) {W}",
    "CREATE TABLE {c} (id int PRIMARY KEY, pid int REFERENCES {p}(id) {act}, v int) {W}",
    "INSERT INTO {p} VALUES (1, 1), (2, 2)",
]
ORPHANS = "SELECT c.id, c.pid FROM {c} c LEFT JOIN {p} p ON p.id = c.pid WHERE c.pid IS NOT NULL AND p.id IS NULL"


def fk(name, act, steps, extra_setup=(), n=[0]):
    n[0] += 1
    p, c = f"fp{n[0]}", f"fc{n[0]}"
    f = lambda s: s.replace("{p}", p).replace("{c}", c).replace("{act}", act)  # noqa: E731
    scenario(name, [f(s) for s in FK] + [f(s) for s in extra_setup], [(w, f(s)) for w, s in steps], f(ORPHANS), lambda r: r == [])


fk("fk restrict: child insert vs parent delete (child commits first)", "",
   [(1, "BEGIN"), (2, "BEGIN"), (1, "INSERT INTO {c} VALUES (1, 1, 0)"), (2, "DELETE FROM {p} WHERE id = 1"), (1, "COMMIT"), (2, "COMMIT")])
fk("fk restrict: child insert vs parent delete (parent commits first)", "",
   [(1, "BEGIN"), (2, "BEGIN"), (1, "INSERT INTO {c} VALUES (1, 1, 0)"), (2, "DELETE FROM {p} WHERE id = 1"), (2, "COMMIT"), (1, "COMMIT")])
fk("fk restrict: parent delete first, then child insert in old snapshot", "",
   [(1, "BEGIN"), (1, "SELECT count(*) FROM {p}"), (2, "DELETE FROM {p} WHERE id = 1"), (1, "INSERT INTO {c} VALUES (1, 1, 0)"), (1, "COMMIT")])
fk("fk cascade: child insert vs parent delete (parent first)", "ON DELETE CASCADE",
   [(1, "BEGIN"), (2, "BEGIN"), (1, "INSERT INTO {c} VALUES (1, 1, 0)"), (2, "DELETE FROM {p} WHERE id = 1"), (2, "COMMIT"), (1, "COMMIT")])
fk("fk cascade: child insert vs parent delete (child first)", "ON DELETE CASCADE",
   [(1, "BEGIN"), (2, "BEGIN"), (1, "INSERT INTO {c} VALUES (1, 1, 0)"), (2, "DELETE FROM {p} WHERE id = 1"), (1, "COMMIT"), (2, "COMMIT")])
fk("fk set null: child insert vs parent delete", "ON DELETE SET NULL",
   [(1, "BEGIN"), (2, "BEGIN"), (2, "DELETE FROM {p} WHERE id = 1"), (1, "INSERT INTO {c} VALUES (1, 1, 0)"), (1, "COMMIT"), (2, "COMMIT")])
fk("fk restrict: child update pid vs parent delete", "",
   [(1, "BEGIN"), (2, "BEGIN"), (1, "UPDATE {c} SET pid = 2 WHERE id = 1"), (2, "DELETE FROM {p} WHERE id = 2"), (1, "COMMIT"), (2, "COMMIT")],
   extra_setup=["INSERT INTO {c} VALUES (1, 1, 0)"])
fk("fk cascade: parent delete vs concurrent child update of unrelated column", "ON DELETE CASCADE",
   [(1, "BEGIN"), (2, "BEGIN"), (2, "UPDATE {c} SET v = 9 WHERE id = 1"), (1, "DELETE FROM {p} WHERE id = 1"), (2, "COMMIT"), (1, "COMMIT")],
   extra_setup=["INSERT INTO {c} VALUES (1, 1, 0)"])
fk("fk cascade: parent delete vs child update moving to that parent", "ON DELETE CASCADE",
   [(1, "BEGIN"), (2, "BEGIN"), (2, "UPDATE {c} SET pid = 1 WHERE id = 1"), (1, "DELETE FROM {p} WHERE id = 1"), (1, "COMMIT"), (2, "COMMIT")],
   extra_setup=["INSERT INTO {c} VALUES (1, 2, 0)"])
fk("fk: child COPY-less multi-row insert vs parent delete, autocommit delete", "",
   [(1, "BEGIN"), (1, "INSERT INTO {c} VALUES (1, 1, 0), (2, 2, 0)"), (2, "DELETE FROM {p} WHERE id = 2"), (1, "COMMIT")])
scenario(
    "fk to UNIQUE (non-PK) parent column: child insert vs parent key update",
    ["CREATE TABLE fq (id int PRIMARY KEY, code int UNIQUE) {W}", "CREATE TABLE fr (id int PRIMARY KEY, code int REFERENCES fq(code)) {W}", "INSERT INTO fq VALUES (1, 10)"],
    [(1, "BEGIN"), (2, "BEGIN"), (1, "INSERT INTO fr VALUES (1, 10)"), (2, "UPDATE fq SET code = 11 WHERE id = 1"), (2, "COMMIT"), (1, "COMMIT")],
    "SELECT r.id FROM fr r LEFT JOIN fq q ON q.code = r.code WHERE q.id IS NULL",
    lambda r: r == [],
)
scenario(
    "self-referential fk: child insert vs parent delete",
    ["CREATE TABLE sr (id int PRIMARY KEY, parent int REFERENCES sr(id)) {W}", "INSERT INTO sr VALUES (1, NULL)"],
    [(1, "BEGIN"), (2, "BEGIN"), (1, "INSERT INTO sr VALUES (2, 1)"), (2, "DELETE FROM sr WHERE id = 1"), (2, "COMMIT"), (1, "COMMIT")],
    "SELECT c.id FROM sr c LEFT JOIN sr p ON p.id = c.parent WHERE c.parent IS NOT NULL AND p.id IS NULL",
    lambda r: r == [],
)
scenario(
    "lost update on table without PK",
    ["CREATE TABLE np (a int, v int) {W}", "INSERT INTO np VALUES (1, 0)"],
    [(1, "BEGIN"), (2, "BEGIN"), (1, "UPDATE np SET v = v + 1 WHERE a = 1"), (2, "UPDATE np SET v = v + 1 WHERE a = 1"), (1, "COMMIT"), (2, "COMMIT")],
    "SELECT v, (SELECT count(*) FROM np) FROM np",
    lambda r: r == [(1, 1)],
)
scenario(
    "delete vs update of same row",
    ["CREATE TABLE du (id int PRIMARY KEY, v int) {W}", "INSERT INTO du VALUES (1, 0)"],
    [(1, "BEGIN"), (2, "BEGIN"), (1, "DELETE FROM du WHERE id = 1"), (2, "UPDATE du SET v = 5 WHERE id = 1"), (1, "COMMIT"), (2, "COMMIT")],
    "SELECT count(*), max(v) FROM du",
    lambda r: r in ([(0, None)], [(1, 5)]),
)
scenario(
    "delete + reinsert same pk vs concurrent update (no resurrection of stale value)",
    ["CREATE TABLE dr (id int PRIMARY KEY, v int) {W}", "INSERT INTO dr VALUES (1, 0)"],
    [(1, "BEGIN"), (2, "BEGIN"), (2, "UPDATE dr SET v = v + 100 WHERE id = 1"), (1, "DELETE FROM dr WHERE id = 1"), (1, "INSERT INTO dr VALUES (1, 7)"), (1, "COMMIT"), (2, "COMMIT")],
    "SELECT v FROM dr",
    lambda r: r in ([(7,)], [(100,)]),
)
scenario(
    "upsert counter (ON CONFLICT DO UPDATE) concurrent",
    ["CREATE TABLE uc (id int PRIMARY KEY, n int) {W}", "INSERT INTO uc VALUES (1, 0)"],
    [(1, "BEGIN"), (2, "BEGIN"),
     (1, "INSERT INTO uc VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET n = uc.n + 1"),
     (2, "INSERT INTO uc VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET n = uc.n + 1"), (1, "COMMIT"), (2, "COMMIT")],
    "SELECT n FROM uc",
    lambda r: r == [(1,)],
)
scenario(
    "upsert on fresh key concurrent (DO NOTHING + DO UPDATE)",
    ["CREATE TABLE uf (id int PRIMARY KEY, n int) {W}"],
    [(1, "BEGIN"), (2, "BEGIN"),
     (1, "INSERT INTO uf VALUES (1, 1) ON CONFLICT (id) DO NOTHING"),
     (2, "INSERT INTO uf VALUES (1, 5) ON CONFLICT (id) DO UPDATE SET n = uf.n + 10"), (1, "COMMIT"), (2, "COMMIT")],
    "SELECT count(*), max(n) FROM uf",
    lambda r: r in ([(1, 1)], [(1, 5)]),
)
scenario(
    "savepoint rollback releases unique value, keeps earlier one",
    ["CREATE TABLE sp (id int PRIMARY KEY, u int UNIQUE) {W}"],
    [(1, "BEGIN"), (1, "INSERT INTO sp VALUES (1, 1)"), (1, "SAVEPOINT a"), (1, "INSERT INTO sp VALUES (2, 2)"), (1, "ROLLBACK TO a"),
     (1, "INSERT INTO sp VALUES (3, 2)"), (1, "COMMIT"), (2, "INSERT INTO sp VALUES (4, 2)"), (2, "INSERT INTO sp VALUES (5, 1)"), (2, "INSERT INTO sp VALUES (2, 3)")],
    "SELECT id, u FROM sp ORDER BY id",
    lambda r: r == [(1, 1), (2, 3), (3, 2)],
)
scenario(
    "savepoint: failed multi-row insert leaves no partial rows",
    ["CREATE TABLE sm (id int PRIMARY KEY, k int CHECK (k > 0)) {W}", "INSERT INTO sm VALUES (3, 1)"],
    [(1, "BEGIN"), (1, "INSERT INTO sm VALUES (10, 1)"), (1, "SAVEPOINT a"), (1, "INSERT INTO sm VALUES (1, 1), (2, 1), (3, 1), (4, 1)"),
     (1, "ROLLBACK TO a"), (1, "SAVEPOINT b"), (1, "INSERT INTO sm VALUES (5, 1), (6, 0)"), (1, "ROLLBACK TO b"),
     (1, "SAVEPOINT c"), (1, "UPDATE sm SET k = k - 1 WHERE id >= 3"), (1, "ROLLBACK TO c"), (1, "COMMIT")],
    "SELECT id, k FROM sm ORDER BY id",
    lambda r: r == [(3, 1), (10, 1)],
)
scenario(
    "autocommit failed multi-row statements are atomic",
    ["CREATE TABLE am (id int PRIMARY KEY, k int CHECK (k > 0), u int UNIQUE) {W}", "INSERT INTO am VALUES (1, 5, 1), (2, 1, 2), (3, 5, 3)"],
    [(1, "UPDATE am SET k = k - 1"), (1, "INSERT INTO am VALUES (7, 1, 7), (8, 1, 3)"), (1, "UPDATE am SET u = 9 WHERE id >= 2"),
     (1, "DELETE FROM am WHERE id = 1 OR 1 / (id - 2) > 5")],
    "SELECT id, k, u FROM am ORDER BY id",
    lambda r: r == [(1, 5, 1), (2, 1, 2), (3, 5, 3)],
)
scenario(
    "unique swap in one statement (PG fails immediate check; no duplicate must result)",
    ["CREATE TABLE sw (id int PRIMARY KEY, u int UNIQUE) {W}", "INSERT INTO sw VALUES (1, 1), (2, 2)"],
    [(1, "UPDATE sw SET u = 3 - u"), (1, "UPDATE sw SET u = u + 1")],
    "SELECT u, count(*) FROM sw GROUP BY u HAVING count(*) > 1",
    lambda r: r == [],
)
scenario(
    "DROP COLUMN while another txn has uncommitted insert",
    ["CREATE TABLE dc (id int PRIMARY KEY, a int, b text) {W}", "INSERT INTO dc VALUES (1, 1, 'x')"],
    [(1, "BEGIN"), (1, "INSERT INTO dc VALUES (2, 2, 'y')"), (2, "ALTER TABLE dc DROP COLUMN a"), (1, "COMMIT"), (2, "INSERT INTO dc VALUES (3, 'z')")],
    "SELECT * FROM dc ORDER BY id",
    lambda r: r in ([(1, "x"), (3, "z")], [(1, "x"), (2, "y"), (3, "z")], [(1, 1, "x"), (2, 2, "y")]),
)
scenario(
    "ADD COLUMN NOT NULL DEFAULT while another txn has uncommitted insert",
    ["CREATE TABLE ac (id int PRIMARY KEY, a int) {W}", "INSERT INTO ac VALUES (1, 1)"],
    [(1, "BEGIN"), (1, "INSERT INTO ac VALUES (2, 2)"), (2, "ALTER TABLE ac ADD COLUMN n int NOT NULL DEFAULT 7"), (1, "COMMIT")],
    "SELECT count(*) FROM ac WHERE n IS NULL",
    lambda r: r == [(0,)],
)
scenario(
    "DROP TABLE + recreate while another txn has uncommitted insert",
    ["CREATE TABLE dt (id int PRIMARY KEY, a int) {W}"],
    [(1, "BEGIN"), (1, "INSERT INTO dt VALUES (1, 1)"), (2, "DROP TABLE dt"), (2, "CREATE TABLE dt (id int PRIMARY KEY, a text, b text)"), (1, "COMMIT")],
    "SELECT * FROM dt",
    lambda r: r == [],
)
scenario(
    "CREATE UNIQUE INDEX while another txn holds uncommitted duplicate",
    ["CREATE TABLE ci (id int PRIMARY KEY, u int) {W}", "INSERT INTO ci VALUES (1, 1)"],
    [(1, "BEGIN"), (1, "INSERT INTO ci VALUES (2, 1)"), (2, "CREATE UNIQUE INDEX ciu ON ci USING ORDERED (u ASC)"), (1, "COMMIT"), (2, "INSERT INTO ci VALUES (3, 1)")],
    "SELECT (SELECT count(*) FROM pg_indexes WHERE indexname = 'ciu'), (SELECT count(*) FROM (SELECT u FROM ci GROUP BY u HAVING count(*) > 1) d)",
    lambda r: r in ([(1, 0)], [(0, 1)], [(0, 0)]),
)
scenario(
    "ADD CHECK-violating row concurrent with snapshot: repeatable read stays stable across DDL",
    ["CREATE TABLE rr (id int PRIMARY KEY, a int) {W}", "INSERT INTO rr VALUES (1, 1)"],
    [(1, "BEGIN"), (1, "SELECT count(*) FROM rr"), (2, "INSERT INTO rr VALUES (2, 2)"), (2, "ALTER TABLE rr ADD COLUMN z int DEFAULT 3"),
     (2, "INSERT INTO rr VALUES (3, 3, 3)"), (1, "SELECT count(*) FROM rr"), (1, "COMMIT")],
    "SELECT count(*) FROM rr",
    lambda r: r == [(3,)],
)

bad = [r for r in results if not r[1]]
print(f"\n{len(results)} scenarios, {len(bad)} failed (storage={STORAGE})")
sys.exit(1 if bad else 0)
