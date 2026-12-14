from pgw import *
c = Conn()
for sql, params, oids, fmts in [
    ("SELECT $1", ["abc"], [], [0]),
    ("SELECT $1", ["3"], [], [1]),
    ("SELECT $1", ["12345678"], [], [1]),
    ("SELECT $1, count(*) FROM t", ["hello"], [], [1]),
    ("WITH x AS (SELECT $1 AS p) SELECT p FROM x", ["hi"], [], [0]),
    ("SELECT CASE WHEN a > 1 THEN $1 ELSE a END FROM t", ["3"], [], [0]),
]:
    for maxrows in (0, 1):
        c.send(P("", sql, oids) + D(b"S", "") + B("", "", params, rfmts=fmts) + D(b"P", "") + E("", maxrows) + S)
        print(sql, params, fmts, "maxrows", maxrows)
        for m in pretty(c.until_ready()): print("   ", m)
c.send(Q("SELECT $1"))
print(pretty(c.until_ready()))
