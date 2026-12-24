#!/usr/bin/env python3
"""Mixed OLTP + analytics soak with cross-table / cross-index snapshot invariants.

Starts a release rizzdb-server on a temp data dir, runs transfer transactions (row table) that
also append paired events (column table with bitmap + ordered indexes) while readers assert
invariants that must hold in every snapshot, a long-lived snapshot asserts repeatable reads,
and a monitor samples RSS and data-dir size. Ends with SIGKILL, restart, re-check and `verify`.

Usage: LEAD-soak.py <server-binary> <workdir> [--port 55001] [--seconds 180] [--writers 6]
           [--readers 2] [--no-long-snapshot] [--no-events]
Requires: pip install "psycopg[binary]"
"""
import argparse, collections, json, os, random, shutil, signal, subprocess, sys, threading, time
import re
import psycopg

DIGITS = re.compile(r"\d+")
ACCOUNTS = 2000
START = 1000


def dir_size(path):
    total = 0
    for root, _, files in os.walk(path):
        for f in files:
            try:
                total += os.path.getsize(os.path.join(root, f))
            except OSError:
                pass
    return total


def rss_kb(pid):
    try:
        with open(f"/proc/{pid}/status") as fh:
            for line in fh:
                if line.startswith("VmRSS:"):
                    return int(line.split()[1])
    except OSError:
        return -1
    return -1


def start(binary, data, port, log):
    proc = subprocess.Popen(
        [binary, "--data", data, "--listen", f"127.0.0.1:{port}"],
        stdout=log, stderr=subprocess.STDOUT)
    dsn = f"postgres://127.0.0.1:{port}/rizzdb"
    for _ in range(300):
        try:
            psycopg.connect(dsn, connect_timeout=2).close()
            return proc, dsn
        except psycopg.Error:
            if proc.poll() is not None:
                raise SystemExit(f"server exited early rc={proc.returncode}")
            time.sleep(0.1)
    raise SystemExit("server did not come up")


def check_invariants(cur, tag, problems):
    cur.execute("SELECT count(*), sum(balance) FROM accounts")
    n, total = cur.fetchone()
    cur.execute("SELECT count(*), coalesce(sum(amount), 0) FROM events")
    ev_n, ev_sum = cur.fetchone()
    cur.execute("SELECT count(*) FROM events WHERE kind = 'debit'")
    debit = cur.fetchone()[0]
    cur.execute("SELECT count(*) FROM events WHERE kind = 'credit'")
    credit = cur.fetchone()[0]
    cur.execute("SELECT coalesce(sum(n), 0) FROM (SELECT count(*) AS n FROM events GROUP BY account) s")
    grouped = cur.fetchone()[0]
    ok = (n == ACCOUNTS and total == ACCOUNTS * START and ev_sum == 0
          and debit == credit and debit + credit == ev_n and grouped == ev_n)
    if not ok:
        problems.append({"where": tag, "accounts": n, "balance_sum": int(total or 0),
                         "events": ev_n, "event_sum": int(ev_sum), "debit": debit,
                         "credit": credit, "grouped": int(grouped)})
    return (n, int(total or 0), ev_n, int(ev_sum), debit, credit)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("binary"); ap.add_argument("workdir")
    ap.add_argument("--port", type=int, default=55001)
    ap.add_argument("--seconds", type=int, default=180)
    ap.add_argument("--writers", type=int, default=6)
    ap.add_argument("--seed", type=int, default=1)
    ap.add_argument("--readers", type=int, default=2)
    ap.add_argument("--no-long-snapshot", action="store_true")
    ap.add_argument("--no-events", action="store_true", help="writers only update accounts")
    args = ap.parse_args()
    data = os.path.join(args.workdir, "soak-data")
    shutil.rmtree(data, ignore_errors=True)
    os.makedirs(args.workdir, exist_ok=True)
    log = open(os.path.join(args.workdir, "soak-server.log"), "w")
    proc, dsn = start(args.binary, data, args.port, log)
    out = {"problems": [], "errors": collections.Counter(), "samples": []}
    try:
        with psycopg.connect(dsn, autocommit=True) as c:
            c.execute("CREATE TABLE accounts (id INT PRIMARY KEY, balance BIGINT NOT NULL, note TEXT)")
            c.execute("CREATE TABLE events (id BIGINT PRIMARY KEY, account INT NOT NULL, kind TEXT NOT NULL,"
                      " amount BIGINT NOT NULL, payload JSON NOT NULL) WITH (storage = 'column')")
            c.execute("CREATE INDEX events_kind ON events USING BITMAP (kind)")
            c.execute("CREATE INDEX events_account ON events USING ORDERED (account ASC, id ASC)")
            with c.transaction():
                for i in range(ACCOUNTS):
                    c.execute("INSERT INTO accounts VALUES (%s, %s, 'init')", (i, START))
        stop = threading.Event()
        commits = [0] * args.writers
        lat_max = [0.0] * args.writers
        lock = threading.Lock()

        def writer(w):
            rnd = random.Random(args.seed * 1000 + w)
            seq = 0
            conn = psycopg.connect(dsn)
            while not stop.is_set():
                a, b = rnd.sample(range(ACCOUNTS), 2)
                amt = rnd.randint(1, 50)
                t0 = time.monotonic()
                try:
                    cur = conn.cursor()
                    cur.execute("UPDATE accounts SET balance = balance - %s, note = %s WHERE id = %s",
                                (amt, "w%d-%d" % (w, seq), a))
                    cur.execute("UPDATE accounts SET balance = balance + %s WHERE id = %s", (amt, b))
                    base = (w << 40) | (seq << 1)
                    if not args.no_events:
                      cur.execute("INSERT INTO events VALUES (%s, %s, 'debit', %s, %s), (%s, %s, 'credit', %s, %s)",
                                  (base, a, -amt, json.dumps({"w": w, "to": b}),
                                   base + 1, b, amt, json.dumps({"w": w, "from": a})))
                    if rnd.random() < 0.05:
                        conn.rollback()
                    else:
                        conn.commit()
                        commits[w] += 1
                    seq += 1
                except psycopg.Error as e:
                    with lock:
                        out["errors"][f"{e.sqlstate}:{DIGITS.sub('N', str(e).splitlines()[0][:80])}"] += 1
                    try:
                        conn.rollback()
                    except psycopg.Error:
                        conn = psycopg.connect(dsn)
                    seq += 1
                lat_max[w] = max(lat_max[w], time.monotonic() - t0)
            conn.close()

        def reader(r):
            conn = psycopg.connect(dsn)
            n = 0
            while not stop.is_set():
                try:
                    with conn.transaction():
                        check_invariants(conn.cursor(), f"reader{r}#{n}", out["problems"])
                    n += 1
                except psycopg.Error as e:
                    with lock:
                        out["errors"][f"reader {e.sqlstate}:{str(e).splitlines()[0][:80]}"] += 1
                    conn = psycopg.connect(dsn)
                time.sleep(0.2)
            out[f"reader{r}_checks"] = n
            conn.close()

        def long_snapshot():
            while not stop.is_set():
                conn = psycopg.connect(dsn)
                try:
                    with conn.transaction():
                        first = check_invariants(conn.cursor(), "long:first", out["problems"])
                        stop.wait(45)
                        again = check_invariants(conn.cursor(), "long:again", out["problems"])
                        if first != again:
                            out["problems"].append({"where": "long snapshot not repeatable",
                                                    "first": first, "again": again})
                except psycopg.Error as e:
                    with lock:
                        out["errors"][f"long {e.sqlstate}:{str(e).splitlines()[0][:80]}"] += 1
                conn.close()

        def monitor():
            t0 = time.monotonic()
            while not stop.is_set():
                out["samples"].append({"t": round(time.monotonic() - t0), "rss_mb": rss_kb(proc.pid) // 1024,
                                       "disk_mb": dir_size(data) >> 20, "commits": sum(commits)})
                stop.wait(10)

        threads = [threading.Thread(target=writer, args=(w,)) for w in range(args.writers)]
        threads += [threading.Thread(target=reader, args=(r,)) for r in range(args.readers)]
        threads += [threading.Thread(target=monitor)]
        if not args.no_long_snapshot:
            threads += [threading.Thread(target=long_snapshot)]
        for t in threads:
            t.start()
        time.sleep(args.seconds)
        stop.set()
        for t in threads:
            t.join(120)
        out["hung_threads"] = sum(t.is_alive() for t in threads)
        out["commits"] = sum(commits)
        out["max_commit_latency_s"] = round(max(lat_max), 3)
        with psycopg.connect(dsn) as c:
            out["final_live"] = check_invariants(c.cursor(), "final-live", out["problems"])
        proc.send_signal(signal.SIGKILL); proc.wait()
        proc, dsn = start(args.binary, data, args.port, log)
        with psycopg.connect(dsn) as c:
            out["final_after_kill"] = check_invariants(c.cursor(), "after-kill", out["problems"])
        if out["final_live"] != out["final_after_kill"]:
            out["problems"].append({"where": "state changed across SIGKILL restart",
                                    "live": out["final_live"], "restarted": out["final_after_kill"]})
    finally:
        proc.send_signal(signal.SIGKILL); proc.wait()
    v = subprocess.run([args.binary, "verify", "--data", data], capture_output=True, text=True)
    out["verify_rc"] = v.returncode
    out["verify_tail"] = (v.stdout + v.stderr).strip().splitlines()[-3:]
    out["errors"] = dict(out["errors"])
    print(json.dumps(out, indent=1))
    sys.exit(1 if out["problems"] or v.returncode else 0)


if __name__ == "__main__":
    main()
