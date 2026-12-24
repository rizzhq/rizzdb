"""Differential probe: run each statement of a .sql file on rizzdb-server and PostgreSQL.

Usage: python3 docs/reviews/2026-12-12-claude/sql_diff.py FILE.sql [--storage row|column]

Statements are separated by a line holding only `;;`-free standard `;` at end of line.
Lines starting with `--` are comments. Prints every statement whose outcome differs
(rows compared as sorted text unless the statement contains ORDER BY; errors compared by
ok/err only, SQLSTATE shown for information).
"""

from __future__ import annotations

import sys
from decimal import Decimal

from common import Postgres, Rizz, run_sql


def split(sql: str) -> list[str]:
    out, cur = [], []
    for line in sql.splitlines():
        if line.strip().startswith("--") or not line.strip():
            continue
        cur.append(line)
        if line.rstrip().endswith(";"):
            out.append("\n".join(cur).rstrip().rstrip(";"))
            cur = []
    return out


def norm_val(v):
    if isinstance(v, float):
        return f"{v:.9g}"
    if isinstance(v, Decimal):
        return str(v)
    if isinstance(v, memoryview):
        return bytes(v).hex()
    return str(v)


def norm(res, ordered: bool):
    if res[0] == "err":
        return ("err",)
    rows = res[1]
    if isinstance(rows, int):
        return ("ok", rows)
    rows = [tuple(norm_val(v) for v in r) for r in rows]
    return ("ok", rows if ordered else sorted(rows))


def main() -> int:
    path = sys.argv[1]
    storage = sys.argv[3] if len(sys.argv) > 3 and sys.argv[2] == "--storage" else None
    rz, pg = Rizz(storage=storage), Postgres()
    a, b = rz.connect(), pg.connect()
    diffs = 0
    stmts = split(open(path).read())
    for s in stmts:
        if not rz.alive():
            print("!! rizzdb-server DIED before:", s)
            print(rz.log_tail())
            return 2
        ra, rb = run_sql(a, s), run_sql(b, s)
        if a.closed:
            print("!! rizzdb connection closed by:", s, ra)
            a = rz.connect() if rz.alive() else a
        ordered = "order by" in s.lower()
        if norm(ra, ordered) != norm(rb, ordered):
            diffs += 1
            print(f"DIFF: {s}\n   rizz: {ra}\n   pg:   {rb}")
    print(f"{len(stmts)} statements, {diffs} differences")
    return 0


if __name__ == "__main__":
    sys.exit(main())
