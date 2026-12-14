"""'name'::regclass: Describe says int8, execution sends text."""
from pgw import *
c = Conn()
for sql in ["SELECT 't'::regclass", "SELECT 'nope'::regclass", "SELECT 't'::regclass AS r, 1 AS one", "SELECT $1::regclass"]:
    for fmt in (0, 1):
        params = ["t"] if "$1" in sql else []
        c.send(Q(sql) if not params else b"")
        if not params: print("simple", sql, [m for m in pretty(c.until_ready()) if m[0] in ("RowDesc","DataRow","Error")])
        c.send(P("", sql) + D(b"S", "") + B("", "", params, rfmts=[fmt]) + D(b"P", "") + E("") + S)
        print("ext fmt", fmt, sql, [m for m in pretty(c.until_ready()) if m[0] in ("ParamDesc","RowDesc","DataRow","Error")])
import psycopg
conn = psycopg.connect("host=127.0.0.1 port=55434 user=x dbname=x", autocommit=True)
for binary in (False, True):
    try:
        r = conn.execute("SELECT 't'::regclass", prepare=True, binary=binary).fetchone()
        print("psycopg binary", binary, repr(r))
    except Exception as e: print("psycopg binary", binary, "EXC", e)
