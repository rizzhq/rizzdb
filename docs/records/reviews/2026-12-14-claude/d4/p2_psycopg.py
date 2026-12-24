"""psycopg3 driver-level reproducer: unconstrained $1 described as int8 but sent as text."""
import psycopg
conn = psycopg.connect("host=127.0.0.1 port=55434 user=x dbname=x", autocommit=True)
cur = conn.cursor()
for binary in (False, True):
    for v in ["12345678", "007", "hello"]:
        try:
            cur.execute("SELECT %s AS v", [v], binary=binary, prepare=True)
            print("binary", binary, repr(v), "->", repr(cur.fetchone()[0]), cur.description[0].type_code)
        except Exception as e:
            print("binary", binary, repr(v), "-> EXC", type(e).__name__, e)
