"""SIGKILL during multi-record DDL (DROP TABLE / TRUNCATE on a table with many indexes).

Usage: python3 docs/reviews/2026-12-12-claude/ddl_crash.py [--attempts N] [--indexes K] [--op drop|truncate]

After restart the table must be either fully there (all K unique indexes, enforcing) or,
for DROP, fully gone / for TRUNCATE, empty with all K indexes. Anything else is a torn DDL.
"""

from __future__ import annotations

import argparse
import random
import sys
import threading
import time

import psycopg

from common import Rizz


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--attempts", type=int, default=60)
    ap.add_argument("--indexes", type=int, default=40)
    ap.add_argument("--op", default="drop")
    ap.add_argument("--seed", type=int, default=1)
    a = ap.parse_args()
    rnd = random.Random(a.seed)
    rz = Rizz()
    cols = ", ".join(f"c{i} int" for i in range(a.indexes))
    torn, outcomes = [], {}
    for n in range(a.attempts):
        t = f"t{n}"
        c = rz.connect()
        c.execute(f"CREATE TABLE {t} (id int PRIMARY KEY, {cols})")
        c.execute(f"INSERT INTO {t} VALUES (1, {', '.join(['1'] * a.indexes)})")
        for i in range(a.indexes):
            c.execute(f"CREATE UNIQUE INDEX {t}_u{i} ON {t} USING ORDERED (c{i} ASC)")
        deadline = time.time() + 20
        while time.time() < deadline:
            k = c.execute("SELECT count(*) FROM pg_indexes WHERE tablename = %s", (t,)).fetchone()[0]
            if k == a.indexes + 1:
                break
            time.sleep(0.05)
        else:
            print(f"indexes never became ready ({k})")
            return 2
        acked = []

        def ddl() -> None:
            try:
                c.execute(f"DROP TABLE {t}" if a.op == "drop" else f"TRUNCATE {t}")
                acked.append(True)
            except psycopg.Error:
                pass

        th = threading.Thread(target=ddl)
        th.start()
        time.sleep(rnd.uniform(0.0, 0.004))
        rz.kill9()
        th.join()
        rz.start()
        v = rz.connect()
        try:
            rows = v.execute(f"SELECT count(*) FROM {t}").fetchone()[0]
            k = v.execute("SELECT count(*) FROM pg_indexes WHERE tablename = %s", (t,)).fetchone()[0] - 1
            if k != a.indexes:  # rule out a build that is merely still running after restart
                time.sleep(3)
                k = v.execute("SELECT count(*) FROM pg_indexes WHERE tablename = %s", (t,)).fetchone()[0] - 1
            state = f"exists rows={rows} unique_indexes={k}/{a.indexes}"
            whole = k == a.indexes and (rows == 1 or (a.op == "truncate" and rows == 0))
        except psycopg.Error:
            state, whole = "gone", a.op == "drop"
        if acked and a.op == "drop" and state != "gone":
            whole = False
        key = ("acked " if acked else "unacked ") + state
        outcomes[key] = outcomes.get(key, 0) + 1
        if not whole:
            torn.append((n, key))
        v.close()
    for k, cnt in sorted(outcomes.items()):
        print(f"{cnt:4d}  {k}")
    print("TORN:", torn[:10] or "none")
    return 1 if torn else 0


if __name__ == "__main__":
    sys.exit(main())
