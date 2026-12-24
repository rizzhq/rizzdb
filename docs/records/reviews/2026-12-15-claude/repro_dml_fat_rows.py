"""P0 reproducer: DML over rows with large values materializes a 1,024-row read chunk
(txn get_many / multi_get / scan next_chunk) before any QueryMemoryPool charge, so one
statement holds ~1,024 x row-size bytes regardless of --query-memory-limit-mb.

usage: python3 repro_dml_fat_rows.py [--row-mb 3] [--rows 1024] [--mem 64] [--port 55442]
Loads table fat(id PK, v TEXT) with <rows> rows of <row-mb> MB each (one row per INSERT to
stay under the 16 MB transaction limit), restarts the server, then runs each statement on a
fresh server and reports peak RSS (VmHWM) and outcome.
"""
import argparse, shutil, subprocess, threading, time
import psycopg

import os
BIN = os.environ.get("RIZZDB_SERVER", "target/release/rizzdb-server")
BASE = os.environ.get("RIZZDB_REPRO_DIR", "/tmp/rizzdb-fat-rows")

STATEMENTS = [
    "SELECT count(*), sum(length(v)) FROM fat",
    "SELECT id FROM fat WHERE v LIKE '%z%'",
    "DELETE FROM fat RETURNING id",
    "UPDATE fat SET v = v || 'y'",
    "UPDATE fat SET v = v || 'y' WHERE id > 0",
    "UPDATE fat SET id = id + 1000000",
    "UPDATE fat SET v = 'small' RETURNING id",
    "DELETE FROM fat",
    "DELETE FROM fat WHERE id > 0",
    "INSERT INTO fat2 SELECT id, v FROM fat",
    "INSERT INTO fat SELECT id, v FROM fat ON CONFLICT (id) DO UPDATE SET v = 'a'",
]


def status(pid):
    d = {}
    for line in open(f"/proc/{pid}/status"):
        if line.startswith(("VmHWM", "VmRSS")):
            k, v = line.split(":")
            d[k] = int(v.split()[0]) // 1024
    return d


def start(a, data):
    p = subprocess.Popen([BIN, "--data", data, "--listen", f"127.0.0.1:{a.port}", "--user", "u",
                          "--password", "p", "--auth-method", "cleartext",
                          "--query-memory-limit-mb", str(a.mem),
                          "--statement-timeout-secs", str(a.timeout)],
                         stdout=open(f"{BASE}/repro-server.log", "a"), stderr=subprocess.STDOUT)
    for _ in range(600):
        try:
            conn(a).close()
            return p
        except Exception:
            time.sleep(0.1)
    raise SystemExit("server did not start")


def conn(a):
    return psycopg.connect(f"host=127.0.0.1 port={a.port} user=u password=p dbname=postgres "
                           "connect_timeout=2", autocommit=True)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--row-mb", type=int, default=3)
    ap.add_argument("--rows", type=int, default=1024)
    ap.add_argument("--mem", type=int, default=64)
    ap.add_argument("--timeout", type=int, default=30)
    ap.add_argument("--port", type=int, default=55442)
    ap.add_argument("--kill-gb", type=float, default=7.5)
    ap.add_argument("--only", default=None, help="comma-separated statement indexes")
    a = ap.parse_args()
    seed = f"{BASE}/fat-seed-{a.row_mb}-{a.rows}"
    if not shutil.os.path.exists(seed + "/.done"):
        shutil.rmtree(seed, ignore_errors=True)
        p = start(a, seed)
        c = conn(a)
        c.execute("CREATE TABLE fat (id INT PRIMARY KEY, v TEXT)")
        c.execute("CREATE TABLE fat2 (id INT PRIMARY KEY, v TEXT)")
        parts = ",".join(["repeat('x', 1000000)"] * a.row_mb)
        t0 = time.time()
        for i in range(1, a.rows + 1):
            c.execute(f"INSERT INTO fat VALUES ({i}, concat({parts}, '{i}'))")
        print(f"loaded {a.rows} rows x {a.row_mb} MB in {time.time()-t0:.1f}s; "
              f"server RSS {status(p.pid)}", flush=True)
        c.close()
        p.terminate()
        p.wait()
        open(seed + "/.done", "w").write("ok")
    only = None if a.only is None else {int(x) for x in a.only.split(",")}
    for i, sql in enumerate(STATEMENTS):
        if only is not None and i not in only:
            continue
        data = f"{BASE}/fat-run"
        shutil.rmtree(data, ignore_errors=True)
        shutil.copytree(seed, data)
        p = start(a, data)
        base = status(p.pid)["VmRSS"]
        peak, stop = [0], [False]

        def watch():
            while not stop[0] and p.poll() is None:
                try:
                    r = status(p.pid)["VmRSS"]
                except Exception:
                    break
                peak[0] = max(peak[0], r)
                if r > a.kill_gb * 1024:
                    p.kill()
                    break
                time.sleep(0.02)
        th = threading.Thread(target=watch, daemon=True)
        th.start()
        c = conn(a)
        t0 = time.time()
        try:
            cur = c.execute(sql)
            n = sum(1 for _ in cur) if cur.description else cur.rowcount
            out = f"OK rows={n}"
        except Exception as e:
            out = f"ERR {type(e).__name__}: {str(e).splitlines()[0][:120] if str(e) else ''}"
        dt = time.time() - t0
        stop[0] = True
        th.join()
        hwm = status(p.pid)["VmHWM"] if p.poll() is None else peak[0]
        killed = " **KILLED at RSS cap**" if p.poll() is not None else ""
        print(f"[{i}] {dt:6.2f}s base={base}MB peakRSS={max(hwm, peak[0])}MB "
              f"limit={a.mem}MB{killed} {out}\n     {sql}", flush=True)
        p.kill()
        p.wait()
        shutil.rmtree(data, ignore_errors=True)


if __name__ == "__main__":
    main()
