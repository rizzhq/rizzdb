# RowDescription/DataRow disagreement: COALESCE('<string literal>', <int>) is described as int8
# (OID 20, typlen 8) but the DataRow carries the raw text. PostgreSQL rejects it
# (invalid input syntax for type integer: "abc"). Also 'no_such'::regclass (described int8,
# returns text when no relation matches).
import sys, psycopg
port=sys.argv[1] if len(sys.argv)>1 else "55430"
c=psycopg.connect(f"host=127.0.0.1 port={port} user=u password=p dbname=postgres", autocommit=True)
pg=c.pgconn
for q in [b"select coalesce('abc', 1)", b"select coalesce('2020-01-01', 1.5)", b"select coalesce('hello world', 1)", b"select 'no_such_tbl'::regclass"]:
    for fmt in (0, 1):
        r=pg.exec_params(q, [], result_format=fmt)
        print(q.decode(), f"fmt={fmt}", "RowDescription oid", r.ftype(0), "typlen", r.fsize(0), "DataRow bytes", r.get_value(0,0))
    for binary in (False, True):
        try:
            cur=c.cursor(binary=binary); cur.execute(q.decode()); print("   psycopg binary=%s ->" % binary, cur.fetchall())
        except Exception as e: print("   psycopg binary=%s -> ERR %s: %s" % (binary, type(e).__name__, str(e)[:100]))
