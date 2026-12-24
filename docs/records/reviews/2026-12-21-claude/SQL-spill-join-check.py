#!/usr/bin/env python3
"""SQL: join / aggregate / sort / distinct results under a small query memory limit (spill paths)
checked against values computed independently in Python.

Start: RIZZDB_PASSWORD=pw rizzdb-server --data <dir> --listen 127.0.0.1:55401 --user u \
           --query-memory-limit-mb 24 --statement-timeout-secs 120
Usage: SQL-spill-join-check.py [port] [rows]
"""
import sys
from collections import Counter
import psycopg

port = int(sys.argv[1]) if len(sys.argv) > 1 else 55401
N = int(sys.argv[2]) if len(sys.argv) > 2 else 1_200_000
conn = psycopg.connect(f"host=127.0.0.1 port={port} user=u password=pw dbname=postgres", autocommit=True)
cur = conn.cursor()

def k1(i): return None if i % 10 == 0 else i % 300_000
def k2(i): return None if i % 7 == 0 else (i * 3) % 200_000

cur.execute("DROP TABLE IF EXISTS sj1"); cur.execute("DROP TABLE IF EXISTS sj2")
cur.execute("CREATE TABLE sj1 (id int PRIMARY KEY, k int)")
cur.execute("CREATE TABLE sj2 (id int PRIMARY KEY, k int) WITH (storage = 'column')")
STEP = 200_000
for lo in range(1, N + 1, STEP):
    hi = min(lo + STEP - 1, N)
    cur.execute(f"INSERT INTO sj1 SELECT g, CASE WHEN g % 10 = 0 THEN NULL ELSE g % 300000 END FROM generate_series({lo}, {hi}) g")
    cur.execute(f"INSERT INTO sj2 SELECT g, CASE WHEN g % 7 = 0 THEN NULL ELSE (g * 3) % 200000 END FROM generate_series({lo}, {hi}) g")

c1, c2, s1, s2 = Counter(), Counter(), Counter(), Counter()
for i in range(1, N + 1):
    a, b = k1(i), k2(i)
    c1[a] += 1; s1[a] += i
    c2[b] += 1; s2[b] += i
keys1 = [k for k in c1 if k is not None]; keys2 = [k for k in c2 if k is not None]
inner_cnt = sum(c1[k] * c2[k] for k in keys1 if k in c2)
inner_s1 = sum(s1[k] * c2[k] for k in keys1 if k in c2)
inner_s2 = sum(s2[k] * c1[k] for k in keys1 if k in c2)
left_unmatched = sum(c1[k] for k in c1 if k is None or k not in c2)
right_unmatched = sum(c2[k] for k in c2 if k is None or k not in c1)
semi = sum(c1[k] for k in keys1 if k in c2)
anti = N - semi
exp = {
 "inner": (inner_cnt, inner_s1, inner_s2),
 "left": (inner_cnt + left_unmatched, inner_s1 + sum(s1[k] for k in c1 if k is None or k not in c2), inner_s2),
 "right": (inner_cnt + right_unmatched, inner_s1, inner_s2 + sum(s2[k] for k in c2 if k is None or k not in c1)),
 "full": (inner_cnt + left_unmatched + right_unmatched, inner_s1 + sum(s1[k] for k in c1 if k is None or k not in c2), inner_s2 + sum(s2[k] for k in c2 if k is None or k not in c1)),
 "semi_in": (semi,), "semi_exists": (semi,), "anti_not_exists": (anti,),
 "anti_not_in": (0,),   # sj2.k contains NULLs
 "anti_not_in_nonnull": (sum(c1[k] for k in keys1 if k not in c2),),
 "group_cnt": (len(c1), max(c1[k] for k in keys1), c1[None]),
 "distinct": (len(c2),),
 "sort_limit": tuple(sorted(((k2(i) if k2(i) is not None else 10**9), -i) for i in range(1, N + 1))[5][::1]),
 "group_join": (sum(1 for k in keys1 if k in c2), sum(c1[k] * c2[k] for k in keys1 if k in c2)),
}
Q = {
 "inner": "SELECT count(*), sum(a.id::bigint), sum(b.id::bigint) FROM sj1 a JOIN sj2 b ON a.k = b.k",
 "left": "SELECT count(*), sum(a.id::bigint), sum(b.id::bigint) FROM sj1 a LEFT JOIN sj2 b ON a.k = b.k",
 "right": "SELECT count(*), sum(a.id::bigint), sum(b.id::bigint) FROM sj1 a RIGHT JOIN sj2 b ON a.k = b.k",
 "full": "SELECT count(*), sum(a.id::bigint), sum(b.id::bigint) FROM sj1 a FULL JOIN sj2 b ON a.k = b.k",
 "semi_in": "SELECT count(*) FROM sj1 a WHERE a.k IN (SELECT k FROM sj2)",
 "semi_exists": "SELECT count(*) FROM sj1 a WHERE EXISTS (SELECT 1 FROM sj2 b WHERE b.k = a.k)",
 "anti_not_exists": "SELECT count(*) FROM sj1 a WHERE NOT EXISTS (SELECT 1 FROM sj2 b WHERE b.k = a.k)",
 "anti_not_in": "SELECT count(*) FROM sj1 a WHERE a.k NOT IN (SELECT k FROM sj2)",
 "anti_not_in_nonnull": "SELECT count(*) FROM sj1 a WHERE a.k NOT IN (SELECT k FROM sj2 WHERE k IS NOT NULL)",
 "group_cnt": "SELECT count(*), max(c) FILTER (WHERE k IS NOT NULL), max(c) FILTER (WHERE k IS NULL) FROM (SELECT k, count(*) c FROM sj1 GROUP BY k) s",
 "distinct": "SELECT count(*) FROM (SELECT DISTINCT k FROM sj2) s",
 "sort_limit": "SELECT COALESCE(k, 1000000000), -id FROM sj2 ORDER BY k NULLS LAST, id DESC LIMIT 1 OFFSET 5",
 "group_join": "SELECT count(*), sum(c) FROM (SELECT a.k, count(*) c FROM sj1 a JOIN sj2 b ON a.k = b.k GROUP BY a.k) s",
}
bad = 0
for name, sql in Q.items():
    try:
        cur.execute(sql); got = tuple(cur.fetchone())
        got = tuple(int(x) if x is not None else None for x in got)
    except psycopg.Error as e:
        got = ("ERR", e.sqlstate, str(e).splitlines()[0])
    ok = got == tuple(exp[name])
    bad += not ok
    print(f"{'OK ' if ok else 'BAD'} {name}: got={got} expected={tuple(exp[name])}")
sys.exit(1 if bad else 0)
