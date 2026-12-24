"""Shared harness: start rizzdb-server under prlimit, run SQL, track peak RSS/time."""
import os, subprocess, time, threading, shutil, sys
import psycopg

SERVER = __import__("os").environ.get("RIZZDB_SERVER", "target/debug/rizzdb-server")
PORT = 55431

def start(data="/tmp/audit-d1/db", timeout=5, mem=64, fresh=True, extra=(), as_limit=6000000000):
    if fresh and os.path.exists(data):
        shutil.rmtree(data)
    os.makedirs(data, exist_ok=True)
    log = open(data + ".log", "w")
    args = ["prlimit", f"--as={as_limit}", SERVER, "--data", data, "--listen", f"127.0.0.1:{PORT}",
            "--password", "x", "--statement-timeout-secs", str(timeout),
            "--query-memory-limit-mb", str(mem), *extra]
    p = subprocess.Popen(args, stdout=log, stderr=subprocess.STDOUT)
    for _ in range(100):
        try:
            c = connect(); c.close(); return p
        except Exception:
            time.sleep(0.1)
    raise RuntimeError("server did not start")

def connect():
    return psycopg.connect(host="127.0.0.1", port=PORT, user="rizzdb", password="x", dbname="rizzdb", autocommit=True)

def rss_kb(pid):
    try:
        with open(f"/proc/{pid}/status") as f:
            for line in f:
                if line.startswith("VmRSS"):
                    return int(line.split()[1])
    except FileNotFoundError:
        return -1
    return 0

def server_pid(p):
    # prlimit execs the server, so pid is the same
    return p.pid

def run(p, sql, label=None, conn=None):
    pid = server_pid(p)
    peak = [rss_kb(pid)]
    stop = [False]
    def mon():
        while not stop[0]:
            peak[0] = max(peak[0], rss_kb(pid)); time.sleep(0.02)
    t = threading.Thread(target=mon); t.start()
    own = conn is None
    if own:
        conn = connect()
    t0 = time.time(); res = None
    try:
        cur = conn.execute(sql)
        try:
            rows = cur.fetchall(); res = f"{len(rows)} rows" + (f" first={str(rows[0])[:80]}" if rows else "")
        except Exception:
            res = "ok"
    except Exception as e:
        res = f"ERR {type(e).__name__}: {str(e)[:200]}"
    dt = time.time() - t0
    stop[0] = True; t.join()
    if own:
        try: conn.close()
        except Exception: pass
    alive = p.poll() is None
    print(f"[{label or sql[:60]!r}] {dt:.2f}s peakRSS={peak[0]//1024}MB alive={alive} -> {res}", flush=True)
    return dt, peak[0], res, alive
