#!/usr/bin/env python3
"""TXN: bitmap index keeps a deleted row after a first-statement lock-wait retry.

`Txn::rollback_to_fresh_snapshot` (first-statement retry after a row-lock wait, ADR-0082) clears
the write set but NOT `Txn::delete_preimages` (committed pre-images cached by DELETE for bitmap
index maintenance). A pre-image cached at the OLD snapshot is then used at commit for a row that
another transaction changed in between, so the bitmap delta removes the wrong value.

Schedule (table t(id PK, tag, v), bitmap index on tag; rows 1 and 2 have tag 'a'):
  W1: BEGIN; UPDATE t SET v=1 WHERE id=2                     -- holds row 2
  T : BEGIN; DELETE FROM t WHERE tag='a'                     -- deletes row 1 (pre-image tag='a' cached), waits on row 2
  W3: BEGIN; UPDATE t SET tag='b' WHERE id=1                 -- waits on row 1 behind T
  W1: COMMIT   -> T conflicts on row 2, retries on a fresh snapshot (locks released -> W3 gets row 1)
  W3: COMMIT   -> T conflicts on row 1, retries again: row 1 now has tag 'b' (no match), deletes row 2
  T : UPDATE t SET v=5 WHERE id=1; DELETE FROM t WHERE id=1; COMMIT
Expected: row 1 gone from every access path. Bug: bitmap path for tag='b' still returns it.

Usage: python3 TXN-stale-delete-preimage.py <port>
"""
import sys
import threading
import time

import psycopg

PORT = int(sys.argv[1])


def conn():
    return psycopg.connect(f"host=127.0.0.1 port={PORT} user=postgres dbname=postgres", autocommit=True,
                           cursor_factory=psycopg.ClientCursor)


def tryq(c, sql):
    try:
        cur = c.execute(sql)
        return ("ok", cur.fetchall() if cur.description is not None else cur.rowcount)
    except psycopg.Error as e:
        return ("err", e.sqlstate, str(e).strip()[:160])


def bg(c, sql):
    box = {}
    th = threading.Thread(target=lambda: box.setdefault("r", tryq(c, sql)))
    th.start()
    return th, box


s, w1, t, w3 = conn(), conn(), conn(), conn()
for q in ("DROP TABLE IF EXISTS sdp",
          "CREATE TABLE sdp (id INT PRIMARY KEY, tag TEXT NOT NULL, v INT NOT NULL)",
          "CREATE INDEX sdp_bm ON sdp USING BITMAP (tag)",
          # filler rows so the planner picks the bitmap path
          "INSERT INTO sdp SELECT g, 'x' || (g % 50), 0 FROM generate_series(100, 20000) g",
          "INSERT INTO sdp VALUES (1, 'a', 0)", "INSERT INTO sdp VALUES (2, 'a', 0)",
          "INSERT INTO sdp VALUES (3, 'b', 0)"):
    s.execute(q)

w1.execute("BEGIN")
w1.execute("UPDATE sdp SET v = 1 WHERE id = 2")
t.execute("BEGIN")
th_t, box_t = bg(t, "DELETE FROM sdp WHERE tag = 'a'")
time.sleep(0.7)
w3.execute("BEGIN")
th_w3, box_w3 = bg(w3, "UPDATE sdp SET tag = 'b' WHERE id = 1")
time.sleep(0.7)
w1.execute("COMMIT")
th_w3.join(10)
print("W3 UPDATE tag='b' WHERE id=1 ->", box_w3.get("r"))
time.sleep(0.7)
print("W3 COMMIT ->", tryq(w3, "COMMIT"))
th_t.join(10)
print("T  DELETE WHERE tag='a' ->", box_t.get("r"), "(expected: 1 row = id 2 after two retries)")
print("T  UPDATE id=1 ->", tryq(t, "UPDATE sdp SET v = 5 WHERE id = 1"))
print("T  DELETE id=1 ->", tryq(t, "DELETE FROM sdp WHERE id = 1"))
print("T  COMMIT ->", tryq(t, "COMMIT"))

plan = " | ".join(r[0].strip() for r in s.execute("EXPLAIN SELECT id FROM sdp WHERE tag = 'b'").fetchall())
ix = tryq(s, "SELECT id FROM sdp WHERE tag = 'b'")
ixc = tryq(s, "SELECT count(*) FROM sdp WHERE tag = 'b'")
ixg = tryq(s, "SELECT tag, count(*) FROM sdp WHERE tag IN ('a', 'b') GROUP BY tag ORDER BY tag")
scan = tryq(s, "SELECT id FROM sdp WHERE tag || '' = 'b'")
print("plan:", plan)
print("bitmap path  SELECT id WHERE tag='b'      :", ix)
print("bitmap path  SELECT count(*) WHERE tag='b':", ixc)
print("bitmap path  GROUP BY tag IN ('a','b')    :", ixg)
print("full scan    tag || '' = 'b'              :", scan)
ok = ix[0] == "ok" and sorted(ix[1]) == sorted(scan[1]) and ixc == ("ok", [(len(scan[1]),)])
print("PASS" if ok else "FAIL: bitmap index path diverges from the table after commit (see server log for the engine-bug panic)")
