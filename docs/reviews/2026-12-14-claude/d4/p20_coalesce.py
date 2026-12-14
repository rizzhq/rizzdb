"""coalesce($1, <typed column>): ParamDescription says text, RowDescription says the column type,
but the DataRow carries the raw text parameter bytes."""
from pgw import *
c = Conn()
for sql in ["SELECT coalesce($1, a) FROM sw", "SELECT coalesce($1, d) FROM sw", "SELECT coalesce($1, c) FROM sw"]:
    for fmt in (0, 1):
        c.send(P("", sql) + D(b"S", "") + B("", "", ["12345678"], rfmts=[fmt]) + E("") + S)
        print(sql, "fmt", fmt, [m for m in pretty(c.until_ready()) if m[0] in ("ParamDesc", "RowDesc", "DataRow", "Error")])
import psycopg
conn = psycopg.connect("host=127.0.0.1 port=55434 user=x dbname=x", autocommit=True)
for binary in (False, True):
    for sql, v in [("SELECT coalesce(%s, a) FROM sw", "12345678"), ("SELECT coalesce(%s, a) FROM sw", "42"), ("SELECT coalesce(%s, d) FROM sw", "2024-01-02")]:
        try:
            cur = conn.execute(sql, [v], prepare=True, binary=binary)
            print("psycopg binary", binary, sql, repr(v), "->", repr(cur.fetchone()[0]))
        except Exception as e: print("psycopg binary", binary, sql, repr(v), "EXC", type(e).__name__, e)
