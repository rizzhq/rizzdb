import sys, psycopg
conn = psycopg.connect("host=127.0.0.1 port=55433 user=postgres password=x dbname=postgres", autocommit=True)
src = open(sys.argv[1]).read()
for stmt in [s.strip() for s in src.split(';\n') if s.strip()]:
    if stmt.startswith('--'):
        lines=[l for l in stmt.splitlines() if not l.startswith('--')]
        stmt='\n'.join(lines).strip()
        if not stmt: continue
    try:
        cur = conn.execute(stmt)
        if cur.description:
            cols = [(d.name, d.type_code) for d in cur.description]
            rows = cur.fetchall()
            print(f"Q: {stmt}\n   cols={cols}\n   rows={rows}")
        else:
            print(f"Q: {stmt}\n   OK {cur.statusmessage}")
    except Exception as e:
        print(f"Q: {stmt}\n   ERR {type(e).__name__}: {e}")
