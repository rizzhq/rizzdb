#!/usr/bin/env python3
"""DUR-copy-midcommit-spill-brick.py -- a plain COPY panics the engine and bricks the database.

An autocommit COPY above the 4 MiB write-set spill threshold into a non-empty table commits as a
chunked WAL transaction (ADR-0081) and publishes its rows in a stream. If the table's memtable
still holds an older, unflushed commit and reaches its spill size in the middle of that one
commit, the first L0 run spans [older ts, commit ts] and the next run is [commit ts, commit ts].
`check_shape` (crates/rizzdb-lsm/src/version.rs) only tolerates equal timestamps when BOTH runs
hold a single timestamp, so `Levels::new(..).expect("engine bug: a flush breaks L0 order")`
(crates/rizzdb-store/src/lsm/durable.rs:417) panics: the statement fails, the engine is poisoned,
and because the commit record is already in the WAL every later open replays it and panics the
same way -- the server no longer starts and `rizzdb-server verify` panics too.

Scenarios (each on a fresh data directory, one connection, no concurrency):
  A  1 acknowledged seed row, then COPY of 10000 rows x 3000 B (~30 MiB)
  B  1 acknowledged seed row, then two COPYs of 4500 rows x 3000 B (~13.5 MiB each)
  C  control: as A, but with CHECKPOINT before the COPY (memtable empty)

Usage: python3 DUR-copy-midcommit-spill-brick.py --server target/release/rizzdb-server \
          --dir /tmp/x/brick --port 55130
Exit 1 = reproduced (a database that no longer opens), 0 = not reproduced.
"""
import argparse
import json
import os
import shutil
import signal
import socket
import subprocess
import sys
import time

import psycopg


def wait_up(port, proc, secs=30):
    t0 = time.time()
    while time.time() - t0 < secs:
        if proc.poll() is not None:
            return False
        try:
            socket.create_connection(("127.0.0.1", port), timeout=0.2).close()
            return True
        except OSError:
            time.sleep(0.05)
    return False


def connect(port):
    return psycopg.connect(f"host=127.0.0.1 port={port} user=rizzdb dbname=rizzdb connect_timeout=5",
                           autocommit=True)


def scenario(a, name, copies, checkpoint_first):
    d = os.path.join(a.dir, name)
    shutil.rmtree(d, ignore_errors=True)
    os.makedirs(d)
    data, logp = os.path.join(d, "data"), os.path.join(d, "server.log")
    r = {"copies": copies, "checkpoint_before_copy": checkpoint_first, "steps": []}

    def start():
        return subprocess.Popen([a.server, "--data", data, "--listen", f"127.0.0.1:{a.port}",
                                 "--storage", a.storage, "--allow-maintenance"],
                                stdout=open(logp, "a"), stderr=subprocess.STDOUT)

    proc = start()
    assert wait_up(a.port, proc), "fresh server did not start"
    c = connect(a.port)
    c.execute("CREATE TABLE t (id BIGINT PRIMARY KEY, batch INT NOT NULL, v TEXT NOT NULL)")
    c.execute("CREATE TABLE other (id INT PRIMARY KEY, v TEXT)")
    c.execute("INSERT INTO other VALUES (1, 'acknowledged, unrelated table')")
    c.execute("INSERT INTO t VALUES (-1, -1, 'acknowledged seed row')")
    if checkpoint_first:
        c.execute("CHECKPOINT")
    for b, n in enumerate(copies):
        rows = "".join("%d\t%d\t%s\n" % (b * 10**6 + i, b, os.urandom(1500).hex()) for i in range(n))
        try:
            with c.cursor() as cur, cur.copy("COPY t (id, batch, v) FROM STDIN") as cp:
                cp.write(rows)
            r["steps"].append(f"COPY #{b} ({n} rows, {len(rows) >> 20} MiB): OK")
        except psycopg.Error as e:
            r["steps"].append(f"COPY #{b} ({n} rows, {len(rows) >> 20} MiB): ERROR {e.sqlstate} {str(e).splitlines()[0][:160]}")
            break
    for sql in ("SELECT count(*) FROM t", "INSERT INTO other VALUES (2, 'after')"):
        try:
            cur = connect(a.port).execute(sql)
            r["steps"].append(f"{sql}: OK {cur.fetchone() if cur.description else ''}")
        except psycopg.Error as e:
            r["steps"].append(f"{sql}: ERROR {e.sqlstate} {str(e).splitlines()[0][:160]}")
    os.kill(proc.pid, signal.SIGKILL)
    proc.wait()
    r["server_log_panics"] = [l[:330] for l in open(logp).read().splitlines() if "panicked" in l or "engine bug" in l][:4]
    # restart
    open(logp, "a").write("\n--- restart ---\n")
    proc = start()
    up = wait_up(a.port, proc, 60)
    r["restart_server_up"] = up
    if up:
        try:
            r["after_restart"] = str(connect(a.port).execute(
                "SELECT (SELECT count(*) FROM t), (SELECT count(*) FROM other)").fetchone())
        except psycopg.Error as e:
            r["after_restart"] = f"ERROR {str(e)[:200]}"
        os.kill(proc.pid, signal.SIGKILL)
    else:
        r["restart_exit_code"] = proc.poll()
    proc.wait()
    r["restart_log_tail"] = [l[:330] for l in open(logp).read().split("--- restart ---")[-1].strip().splitlines()[-3:]]
    v = subprocess.run([a.server, "verify", "--data", data, "--storage", a.storage],
                       capture_output=True, text=True, timeout=600)
    r["verify_rc"] = v.returncode
    r["verify_tail"] = [l[:330] for l in (v.stdout + v.stderr).strip().splitlines()[-3:]]
    r["bricked"] = (not up) or v.returncode != 0
    return r


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--server", required=True)
    ap.add_argument("--dir", required=True)
    ap.add_argument("--port", type=int, default=55130)
    ap.add_argument("--storage", default="row")
    ap.add_argument("--out")
    a = ap.parse_args()
    out = {
        "A: seed row + COPY 30 MiB": scenario(a, "a", [10000], False),
        "B: seed row + 2 x COPY 13.5 MiB": scenario(a, "b", [4500, 4500], False),
        "C: control, CHECKPOINT before the 30 MiB COPY": scenario(a, "c", [10000], True),
    }
    txt = json.dumps(out, indent=1)
    print(txt)
    if a.out:
        with open(a.out, "w") as f:
            f.write(txt + "\n")
    return 1 if any(s["bricked"] for s in out.values()) else 0


if __name__ == "__main__":
    sys.exit(main())
