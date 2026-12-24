"""$1::regclass: Describe/RowDescription says text (25) but execution sends the int8 OID bytes."""
import psycopg
conn = psycopg.connect("host=127.0.0.1 port=55434 user=x dbname=x", autocommit=True)
conn.execute("CREATE TABLE IF NOT EXISTS rc (id INT PRIMARY KEY)")
for binary in (False, True):
    try:
        cur = conn.execute("SELECT %s::regclass", ["rc"], prepare=True, binary=binary)
        print("binary", binary, repr(cur.fetchone()[0]), "type_code", cur.description[0].type_code)
    except Exception as e: print("binary", binary, "EXC", type(e).__name__, e)
