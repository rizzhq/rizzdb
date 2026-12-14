"""Real libpq (via psycopg.pq): PQsendQueryParams('COPY ... FROM STDIN') then PQputCopyData/PQputCopyEnd.
libpq pipelines Parse/Bind/Describe/Execute/Sync; RizzDB errors on the Sync and then waits for another
Sync forever, so libpq never gets ReadyForQuery."""
import time, select
import psycopg
from psycopg import pq
conn = psycopg.connect("host=127.0.0.1 port=55434 user=x dbname=x", autocommit=True)
conn.execute("DROP TABLE IF EXISTS cp4"); conn.execute("CREATE TABLE cp4 (id INT PRIMARY KEY, v TEXT)")
pg = conn.pgconn
pg.send_query_params(b"COPY cp4 FROM STDIN", None)
pg.flush()
res = None
deadline = time.time() + 5
while time.time() < deadline:
    pg.consume_input()
    if not pg.is_busy():
        res = pg.get_result(); break
    select.select([pg.socket], [], [], 0.2)
print("first result status:", res and pq.ExecStatus(res.status).name)
if res is not None and res.status == pq.ExecStatus.COPY_IN:
    pg.put_copy_data(b"1\ta\n"); pg.put_copy_end(None); pg.flush()
    deadline = time.time() + 10
    results = []
    while time.time() < deadline:
        pg.consume_input()
        if not pg.is_busy():
            r = pg.get_result()
            if r is None: print("DONE: got all results", results); break
            results.append((pq.ExecStatus(r.status).name, r.error_message))
        select.select([pg.socket], [], [], 0.2)
    else:
        print("HANG: libpq still busy after 10s; results so far:", results)
print("transaction_status:", pq.TransactionStatus(pg.transaction_status).name)
import threading
def nxt():
    try: print("next query:", conn.execute("SELECT 1").fetchone())
    except Exception as e: print("next query EXC", type(e).__name__, e)
th = threading.Thread(target=nxt, daemon=True); th.start(); th.join(15)
if th.is_alive(): print("HANG: follow-up SELECT 1 on the same connection did not return within 15s")
