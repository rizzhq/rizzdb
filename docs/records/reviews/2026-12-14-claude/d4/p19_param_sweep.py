"""Sweep $1 in many projection positions; with binary results, check each DataRow cell matches the
described type OID's binary width (int8=8, float8=8, bool=1, date=4, ts=8) and text cells are valid UTF-8 without NUL."""
import struct
from pgw import *
c = Conn()
c.send(Q("DROP TABLE IF EXISTS sw; CREATE TABLE sw (id INT PRIMARY KEY, a INT, b TEXT, c DOUBLE PRECISION, e BOOLEAN, d DATE, n NUMERIC(8,2)); INSERT INTO sw VALUES (1, 10, 'x', 1.5, true, '2024-01-02', 1.25)")); c.until_ready()
EXPRS = ["$1", "($1)", "coalesce($1, $1)", "coalesce($1, 'z')", "coalesce($1, 1)", "coalesce($1, a)", "coalesce(b, $1)", "nullif($1, 'q')", "CASE WHEN true THEN $1 END",
         "CASE WHEN true THEN $1 ELSE 1 END", "CASE WHEN true THEN $1 ELSE b END", "CASE WHEN true THEN 1 ELSE $1 END", "CASE $1 WHEN 'a' THEN 1 ELSE 2 END",
         "max($1)", "min($1)", "count($1)", "greatest($1, 'a')", "least($1, 1)", "upper($1)", "length($1)", "$1 || 'x'", "'x' || $1", "$1 IS NULL",
         "(SELECT $1)", "(SELECT $1 FROM sw LIMIT 1)", "(SELECT max($1) FROM sw)", "$1 = 'a'", "$1 > 0", "$1 + 0", "$1 * 1.0", "$1 / 1", "$1::text", "$1::int",
         "$1::regclass", "trim($1)", "substr($1, 1, 1)", "replace($1, 'a', 'b')", "concat($1, 1)", "lower($1)", "abs($1)", "round($1)", "json_build_object('k', $1)",
         "$1 = a", "$1 LIKE 'x%'", "NOT $1", "$1 AND true", "coalesce($1, d)", "coalesce($1, n)", "coalesce($1, c)", "coalesce($1, e)"]
WIDTH = {16: 1, 20: 8, 21: 2, 23: 4, 701: 8, 700: 4, 1082: 4, 1114: 8}
for tmpl in ["SELECT {e} FROM sw", "SELECT {e} AS v FROM sw GROUP BY 1", "WITH w AS (SELECT {e} AS v FROM sw) SELECT v FROM w", "SELECT v FROM (SELECT {e} AS v FROM sw) s",
             "INSERT INTO sw (id, b) VALUES (99, 'k') RETURNING {e}"]:
    for e in EXPRS:
        sql = tmpl.format(e=e)
        for val in ["12345678", "t", "2024-01-02"]:
            c.send(P("", sql) + D(b"S", "") + B("", "", [val], rfmts=[1]) + D(b"P", "") + E("") + S)
            r = pretty(c.until_ready())
            if sql.startswith("INSERT"):
                c.send(Q("DELETE FROM sw WHERE id = 99")); c.until_ready()
            if any(k == "Error" for k, _ in r): continue
            pdesc = [v for k, v in r if k == "ParamDesc"][0]
            descs = [v for k, v in r if k == "RowDesc"]
            portal = descs[-1]
            probs = []
            for k, row in r:
                if k != "DataRow": continue
                for (name, oid, fmt), cell in zip(portal, row):
                    if cell is None: continue
                    if fmt == 1 and oid in WIDTH and len(cell) != WIDTH[oid]: probs.append(f"oid {oid} binary cell {cell!r}")
                    if oid == 25:
                        try:
                            s = cell.decode()
                            if "\0" in s: probs.append(f"text cell has NUL {cell!r}")
                        except UnicodeDecodeError: probs.append(f"text cell not utf8 {cell!r}")
            if probs: print("!!", sql, repr(val), "ParamDesc", pdesc, "RowDesc", portal, probs[:1])
