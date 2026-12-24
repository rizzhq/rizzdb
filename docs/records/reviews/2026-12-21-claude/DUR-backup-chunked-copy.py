#!/usr/bin/env python3
"""DUR-backup-chunked-copy.py -- is an online backup taken next to a chunked commit restorable?

Claim under test: `BACKUP TO` exports the WAL segments starting at the one that holds
`held_manifest.min_replay_from + 1` (crates/rizzdb-txn/src/backup.rs, step 4). A chunked
transaction (ADR-0081; over pgwire: an autocommit COPY above the 4 MiB spill threshold into a
non-empty table) writes its KIND_TXN_CHUNK frames *before* its commit frame; if other commits,
segment rollovers and a checkpoint land in between, the chunks sit in a segment *older* than the
one holding min_replay_from + 1 while the commit frame is above min_replay_from. The source
keeps that segment (WAL hold), the backup does not copy it, and the backup then fails to open:
"chunked commit ... expected N chunks, found M".

Workload: small commits + CHECKPOINT loop + ~30 MiB COPY loop (10 chunks, spanning a WAL segment
rollover) + BACKUP loop. Every finished backup's WAL is walked: a backup that holds a
KIND_TXN_COMMIT frame without all of its chunk frames (and every 5th backup anyway) is checked
with `rizzdb-server verify --data <backup>` (which opens it = restores it).

Usage: python3 DUR-backup-chunked-copy.py --server target/release/rizzdb-server \
          --dir /tmp/x/bkc --port 55120 [--seconds 60]
Exit 1 = a backup that reported success does not open; 0 = all backups opened.
"""
import argparse
import glob
import json
import os
import shutil
import signal
import socket
import struct
import subprocess
import sys
import threading
import time

import psycopg


def chunk_census(path):
    """[(commit_ts, txn_id, chunk_count, chunk frames of that txn id present)] of a directory's WAL."""
    chunks, commits = {}, []
    for sp in sorted(glob.glob(os.path.join(path, "wal-0*.log"))):
        data = open(sp, "rb").read()
        pos = 28
        while pos + 16 <= len(data):
            (ln,) = struct.unpack_from("<I", data, pos)
            if ln == 0 or pos + 16 + ln > len(data):
                break
            p = data[pos + 16: pos + 16 + ln]
            if p[1] == 4:
                txn, no = struct.unpack_from("<QI", p, 3)
                chunks.setdefault(txn, set()).add(no)
            elif p[1] == 5:
                ts, txn, _cv, cnt = struct.unpack_from("<QQQI", p, 3)
                commits.append((ts, txn, cnt, len(chunks.get(txn, ()))))
            pos += 16 + ln
    return commits


def connect(port):
    return psycopg.connect(f"host=127.0.0.1 port={port} user=rizzdb dbname=rizzdb connect_timeout=5",
                           autocommit=True)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--server", required=True)
    ap.add_argument("--dir", required=True)
    ap.add_argument("--port", type=int, default=55120)
    ap.add_argument("--seconds", type=float, default=60)
    ap.add_argument("--storage", default="row")
    ap.add_argument("--copy-rows", type=int, default=10000, help="rows of 3000 B per COPY")
    ap.add_argument("--no-checkpoints", action="store_true", help="no explicit CHECKPOINT loop (background maintenance only)")
    ap.add_argument("--no-small", action="store_true", help="no concurrent small commits")
    ap.add_argument("--out")
    a = ap.parse_args()
    shutil.rmtree(a.dir, ignore_errors=True)
    data, bk = os.path.join(a.dir, "data"), os.path.join(a.dir, "bk")
    os.makedirs(bk)
    log = open(os.path.join(a.dir, "server.log"), "w")
    proc = subprocess.Popen([a.server, "--data", data, "--listen", f"127.0.0.1:{a.port}", "--storage", a.storage,
                             "--backup-root", bk, "--allow-maintenance"], stdout=log, stderr=subprocess.STDOUT)
    for _ in range(600):
        try:
            socket.create_connection(("127.0.0.1", a.port), timeout=0.2).close()
            break
        except OSError:
            time.sleep(0.05)
    c = connect(a.port)
    c.execute("CREATE TABLE t (id BIGINT PRIMARY KEY, batch INT NOT NULL, v TEXT NOT NULL)")
    c.execute("CREATE TABLE small (id BIGINT PRIMARY KEY, n INT NOT NULL)")
    c.execute("INSERT INTO t VALUES (-1, -1, 'seed')")  # non-empty: COPY takes the chunked-commit path
    c.close()
    stop = threading.Event()
    stats = {"copies": 0, "small": 0, "checkpoints": 0, "backups": 0, "backups_with_chunked_commit": 0,
             "backups_with_incomplete_chunk_set": 0, "errors": []}
    bad = []

    def guarded(fn):
        def run():
            try:
                fn()
            except Exception as e:  # noqa: BLE001
                if not stop.is_set():
                    stats["errors"].append(f"{fn.__name__}: {type(e).__name__}: {str(e)[:200]}")
        return run

    def small(wid):
        cn = connect(a.port)
        i = 0
        while not stop.is_set():
            cn.execute("INSERT INTO small VALUES (%s, %s)", (wid * 10**9 + i, i))
            i += 1
            stats["small"] += 1

    def checkpoints():
        cn = connect(a.port)
        while not stop.is_set():
            cn.execute("CHECKPOINT")
            stats["checkpoints"] += 1
            time.sleep(0.005)

    def copies():
        cn = connect(a.port)
        b = 0
        while not stop.is_set():
            rows = "".join("%d\t%d\t%s\n" % (b * 10**6 + i, b, os.urandom(1500).hex()) for i in range(a.copy_rows))
            with cn.cursor() as cur, cur.copy("COPY t (id, batch, v) FROM STDIN") as cp:
                cp.write(rows)
            if b > 0:
                cn.execute("DELETE FROM t WHERE batch = %s", (b - 1,))  # keep the database small
            b += 1
            stats["copies"] += 1

    def backups():
        cn = connect(a.port)
        n = 0
        while not stop.is_set():
            name = f"b{n}"
            n += 1
            cn.execute(f"BACKUP TO '{name}'")
            stats["backups"] += 1
            path = os.path.join(bk, name)
            commits = chunk_census(path)
            incomplete = [c for c in commits if c[2] != c[3]]
            stats["backups_with_chunked_commit"] += bool(commits)
            stats["backups_with_incomplete_chunk_set"] += bool(incomplete)
            if not incomplete and n % 5 != 1:
                shutil.rmtree(path, ignore_errors=True)
                continue
            segs = sorted(os.path.basename(x) for x in glob.glob(os.path.join(path, "wal-0*.log")))
            v = subprocess.run([a.server, "verify", "--data", path, "--storage", a.storage],
                               capture_output=True, text=True, timeout=600)
            if v.returncode != 0:
                bad.append({"backup": name, "verify_rc": v.returncode,
                            "verify_tail": (v.stdout + v.stderr).strip().splitlines()[-3:],
                            "wal_segments_in_backup": segs,
                            "txn_commit_frames(ts, txn, chunk_count, chunks_present)": commits,
                            "files": sorted(os.listdir(path))[:40]})
                stop.set()
                return
            shutil.rmtree(path, ignore_errors=True)

    threads = [] if a.no_small else [
        threading.Thread(target=guarded(lambda w=w: small(w)), daemon=True) for w in range(2)]
    fns = (copies, backups) if a.no_checkpoints else (checkpoints, copies, backups)
    threads += [threading.Thread(target=guarded(f), daemon=True) for f in fns]
    for t in threads:
        t.start()
    t0 = time.time()
    while time.time() - t0 < a.seconds and not stop.is_set():
        time.sleep(0.2)
    stop.set()
    for t in threads:
        t.join(timeout=120)
    os.kill(proc.pid, signal.SIGKILL)
    proc.wait()
    out = {"stats": stats, "unrestorable_backups": bad, "result": "FAIL" if bad else "PASS"}
    txt = json.dumps(out, indent=1)
    print(txt)
    if a.out:
        with open(a.out, "w") as f:
            f.write(txt + "\n")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
