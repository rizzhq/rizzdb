#!/usr/bin/env python3
"""Single-client latency of repeated updates on a small table, with environment controls.

One connection updates random rows of a 2000-row table (autocommit, Sync durability) and every
window reports median latency of: UPDATE by PK, SELECT by PK, SELECT sum() full scan, plus two
controls measured in the same window (a fixed pure-CPU loop and a 4 KiB write+fsync in the same
directory) so machine noise can be told apart from engine degradation.

Usage: LEAD-update-decay.py <server-binary> <workdir> [--port 55004] [--seconds 120] [--window 10]
"""
import argparse, json, os, random, shutil, statistics, subprocess, time
import psycopg


def med(xs):
    return round(statistics.median(xs) * 1000, 3) if xs else None


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("binary"); ap.add_argument("workdir")
    ap.add_argument("--port", type=int, default=55004)
    ap.add_argument("--seconds", type=int, default=120)
    ap.add_argument("--window", type=int, default=10)
    ap.add_argument("--rows", type=int, default=2000)
    ap.add_argument("--storage", default="row")
    args = ap.parse_args()
    data = os.path.join(args.workdir, "decay-data")
    shutil.rmtree(data, ignore_errors=True)
    os.makedirs(data)
    log = open(os.path.join(args.workdir, "decay-server.log"), "w")
    proc = subprocess.Popen([args.binary, "--data", data, "--listen", f"127.0.0.1:{args.port}"],
                            stdout=log, stderr=subprocess.STDOUT)
    dsn = f"postgres://127.0.0.1:{args.port}/rizzdb"
    try:
        for _ in range(100):
            try:
                conn = psycopg.connect(dsn, autocommit=True); break
            except psycopg.Error:
                time.sleep(0.1)
        conn.execute(f"CREATE TABLE t (id INT PRIMARY KEY, v BIGINT NOT NULL) WITH (storage = '{args.storage}')")
        with conn.transaction():
            for i in range(args.rows):
                conn.execute("INSERT INTO t VALUES (%s, 0)", (i,))
        rnd = random.Random(7)
        ctl = os.path.join(args.workdir, "decay-fsync-control.bin")
        t_end = time.monotonic() + args.seconds
        total = 0
        rows = []
        while time.monotonic() < t_end:
            w_end = time.monotonic() + args.window
            upd, sel, scan, cpu, fs = [], [], [], [], []
            n = 0
            while time.monotonic() < w_end:
                i = rnd.randrange(args.rows)
                t0 = time.perf_counter(); conn.execute("UPDATE t SET v = v + 1 WHERE id = %s", (i,)); upd.append(time.perf_counter() - t0)
                n += 1
                if n % 20 == 0:
                    t0 = time.perf_counter(); conn.execute("SELECT v FROM t WHERE id = %s", (i,)).fetchone(); sel.append(time.perf_counter() - t0)
                if n % 100 == 0:
                    t0 = time.perf_counter(); s = conn.execute("SELECT sum(v), count(*) FROM t").fetchone(); scan.append(time.perf_counter() - t0)
                    assert s[1] == args.rows and s[0] == total + n, (s, total + n)
                    t0 = time.perf_counter(); sum(range(200000)); cpu.append(time.perf_counter() - t0)
                    t0 = time.perf_counter()
                    with open(ctl, "wb") as fh:
                        fh.write(b"x" * 4096); fh.flush(); os.fsync(fh.fileno())
                    fs.append(time.perf_counter() - t0)
            total += n
            rows.append({"updates_per_s": n // args.window, "update_ms": med(upd), "pk_select_ms": med(sel),
                         "scan_ms": med(scan), "ctl_cpu_ms": med(cpu), "ctl_fsync_ms": med(fs),
                         "total_updates": total, "files": len(os.listdir(data)),
                         "load1": os.getloadavg()[0]})
            print(json.dumps(rows[-1]), flush=True)
    finally:
        proc.kill(); proc.wait()


if __name__ == "__main__":
    main()
