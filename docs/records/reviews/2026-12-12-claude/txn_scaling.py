"""Cost of N single-row statements inside one explicit transaction (should be ~linear).

Usage: python3 docs/reviews/2026-12-12-claude/txn_scaling.py
"""

import time

from common import Postgres, Rizz

for name, srv in (("rizzdb", Rizz()), ("postgres", Postgres())):
    c = srv.connect()
    c.execute("CREATE TABLE s (id int PRIMARY KEY, v int)")
    c.execute("INSERT INTO s VALUES (0, 0)")
    for n in (1000, 2000, 4000, 8000):
        c.execute("DELETE FROM s WHERE id > 0")
        c.execute("BEGIN")
        t0 = time.time()
        for i in range(1, n + 1):
            c.execute(f"INSERT INTO s VALUES ({i}, 0)")
        t1 = time.time()
        for i in range(1, n + 1):
            c.execute(f"UPDATE s SET v = v + 1 WHERE id = {i}")
        t2 = time.time()
        c.execute("COMMIT")
        print(f"{name:8} n={n:5} inserts={t1 - t0:6.2f}s updates={t2 - t1:6.2f}s ({(t2 - t1) / n * 1e3:.2f} ms/update)", flush=True)
