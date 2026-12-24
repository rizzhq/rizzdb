"""UNIQUE index created on a populated table does not reject duplicates of pre-existing rows.

Usage: python3 docs/reviews/2026-12-12-claude/unique_index_backfill.py
Exit 1 when a duplicate is accepted in any variant.
"""

import sys

from common import Postgres, Rizz, run_sql


def variant(make_conn, label: str, storage: str, using: str, prefill: int, reconnect: bool, restart=None) -> bool:
    c = make_conn()
    t = f"t_{abs(hash((label, storage, using, prefill, reconnect, restart is not None))) % 10**8}"
    w = f" WITH (storage = '{storage}')" if storage else ""
    c.execute(f"CREATE TABLE {t} (id int PRIMARY KEY, u int){w}")
    for i in range(1, prefill + 1):
        c.execute(f"INSERT INTO {t} VALUES ({i}, {i})")
    c.execute(f"CREATE UNIQUE INDEX {t}_u ON {t} {using} (u)")
    if restart:
        restart()
        c = make_conn()
    elif reconnect:
        c = make_conn()
    first = run_sql(c, f"INSERT INTO {t} VALUES (1001, 1)")
    second = run_sql(c, f"INSERT INTO {t} VALUES (1002, 1)")
    upd = run_sql(c, f"UPDATE {t} SET u = 1 WHERE id = {prefill}") if prefill > 1 else None
    dups = c.execute(f"SELECT u, count(*) FROM {t} GROUP BY u HAVING count(*) > 1").fetchall()
    bad = bool(dups)
    print(
        f"{'FAIL' if bad else 'ok  '} {label:5} storage={storage or 'default':7} using={using or '-':13} prefill={prefill:<4} "
        f"reconnect={reconnect!s:5} restart={restart is not None!s:5} first={first[:2]} second={second[:2]} update={upd and upd[:2]} dups={dups}"
    )
    return bad


def main() -> int:
    rz, pg = Rizz(), Postgres()
    bad = False
    for prefill in (1, 3, 500):
        for storage in ("row", "column"):
            for using in ("USING ORDERED", ""):
                for reconnect in (False, True):
                    bad |= variant(rz.connect, "rizz", storage, using, prefill, reconnect)
        bad |= variant(rz.connect, "rizz", "row", "", prefill, False, restart=rz.restart)
    variant(pg.connect, "pg", "", "", 3, False)
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
