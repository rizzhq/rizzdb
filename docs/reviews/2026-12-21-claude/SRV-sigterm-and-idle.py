#!/usr/bin/env python3
"""SIGTERM under write load + idle-in-transaction timeout, against a throwaway rizzdb-server.

Usage: SRV-sigterm-and-idle.py <server-binary> <workdir> [--port 55550]
Requires: pip install "psycopg[binary]"

1. 6 writer threads commit single-row inserts and record every id whose COMMIT was acknowledged;
   the server gets SIGTERM mid-load. Reports the exit status, how clients saw the stop, then
   restarts and checks that every acknowledged id is present and `verify` passes.
2. A session sits in BEGIN with --idle-in-txn-timeout-secs 2 and is expected to be terminated.
"""
import argparse, os, shutil, signal, subprocess, sys, threading, time
import psycopg

def start(binary, data, port, extra=()):
    p = subprocess.Popen([binary, "--data", data, "--listen", f"127.0.0.1:{port}", *extra], stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    dsn = f"postgres://127.0.0.1:{port}/db"
    for _ in range(100):
        try:
            psycopg.connect(dsn, connect_timeout=2).close(); return p, dsn
        except psycopg.Error:
            time.sleep(0.1)
    sys.exit("server did not start")

ap = argparse.ArgumentParser(); ap.add_argument("binary"); ap.add_argument("workdir"); ap.add_argument("--port", type=int, default=55550)
a = ap.parse_args(); data = os.path.join(a.workdir, "sigterm-data"); shutil.rmtree(data, ignore_errors=True); os.makedirs(a.workdir, exist_ok=True)
p, dsn = start(a.binary, data, a.port)
with psycopg.connect(dsn, autocommit=True) as c:
    c.execute("CREATE TABLE acks (id BIGINT PRIMARY KEY, w INT NOT NULL, pad TEXT)")
acked = [[] for _ in range(6)]; errs = []; stop = threading.Event()
def writer(w):
    conn = psycopg.connect(dsn); i = 0
    try:
        while not stop.is_set():
            k = (w << 32) | i
            conn.execute("INSERT INTO acks VALUES (%s, %s, %s)", (k, w, "x" * 200)); conn.commit()
            acked[w].append(k); i += 1
    except psycopg.Error as e:
        errs.append(f"w{w}: {type(e).__name__}: {str(e).strip().splitlines()[0][:90]}")
ts = [threading.Thread(target=writer, args=(w,)) for w in range(6)]
[t.start() for t in ts]; time.sleep(3)
t0 = time.time(); p.send_signal(signal.SIGTERM); rc = p.wait(); dt = time.time() - t0
stop.set(); [t.join(10) for t in ts]
print(f"SIGTERM -> exit status {rc} after {dt*1000:.0f} ms (negative = killed by the signal, no handler)")
print("server output:", p.stdout.read().decode().strip().replace("\n", " | "))
print("client errors:", sorted(set(e.split(': ', 1)[1] for e in errs)))
n_acked = sum(len(x) for x in acked)
p, dsn = start(a.binary, data, a.port)
with psycopg.connect(dsn, autocommit=True) as c:
    have = {r[0] for r in c.execute("SELECT id FROM acks")}
missing = [k for w in acked for k in w if k not in have]
print(f"acked commits: {n_acked}, rows after restart: {len(have)}, acked-but-missing: {len(missing)}, unacked-but-present: {len(have) - (n_acked - len(missing))}")
p.kill(); p.wait()
v = subprocess.run([a.binary, "verify", "--data", data], capture_output=True, text=True); print("verify:", (v.stdout + v.stderr).strip().splitlines()[-1])

p, dsn = start(a.binary, data, a.port, ["--idle-in-txn-timeout-secs", "2"])
c = psycopg.connect(dsn); c.execute("SELECT count(*) FROM acks").fetchone()  # implicit BEGIN
t0 = time.time(); time.sleep(3.5)
try:
    c.execute("SELECT 1"); print("idle-in-txn: session survived 3.5 s (timeout 2 s) -> NOT enforced")
except psycopg.Error as e:
    print(f"idle-in-txn: terminated as configured: {str(e).strip().splitlines()[0][:100]}")
p.kill(); p.wait()
