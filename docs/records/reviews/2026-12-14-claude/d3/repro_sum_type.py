import psycopg
conn = psycopg.connect("host=127.0.0.1 port=55433 user=postgres password=x dbname=postgres", autocommit=True)
conn.execute("drop table if exists sw")
conn.execute("create table sw (id int primary key, x bigint)")
conn.execute("insert into sw values (1, 9223372036854775807), (2, 1)")
for sql in ["select sum(x) from sw where id = 1", "select sum(x) from sw"]:
    for mode in ["simple", "extended", "extended-binary"]:
        try:
            if mode == "simple":
                cur = conn.cursor(); cur.execute(sql, prepare=False)
            elif mode == "extended":
                cur = conn.cursor(); cur.execute(sql + " and %s = %s" if "where" in sql else sql + " where %s = %s", (1, 1))
            else:
                cur = conn.cursor(binary=True); cur.execute(sql + " and %s = %s" if "where" in sql else sql + " where %s = %s", (1, 1))
            print(mode, sql, [(d.name, d.type_code) for d in cur.description], cur.fetchall())
        except Exception as e:
            print(mode, sql, "ERR", type(e).__name__, e)
# describe-only of a prepared statement
from psycopg import pq
pgc = conn.pgconn
pgc.prepare(b"s1", b"select sum(x) from sw")
r = pgc.describe_prepared(b"s1")
print("describe_prepared oid:", r.ftype(0))
