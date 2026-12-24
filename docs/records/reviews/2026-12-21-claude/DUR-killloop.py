#!/usr/bin/env python3
"""DUR-killloop.py -- SIGKILL crash loop against rizzdb-server (durability review probe).

Workers write acknowledged commits over pgwire (psycopg 3) while a killer SIGKILLs the server
at a random moment (also during CHECKPOINT / COMPACT, DDL, a 6 MiB multi-statement transaction
(one WAL commit frame), 4-12 MiB autocommit COPYs (direct bulk load into the empty table, then
chunked WAL transactions: KIND_TXN_CHUNK + KIND_TXN_COMMIT), and sometimes during the previous
crash's recovery). After every restart it checks

  * every acknowledged commit is present (per-worker dense sequence >= last acked),
  * no partial transaction is visible (balance sum invariant; balances == replay of xlog;
    every big batch and every COPY is all-or-nothing; a transactional CREATE TABLE + INSERT is
    all-or-nothing),
  * acknowledged DDL survived (tables / columns / drops),
  * `rizzdb-server verify --data <dir>` exits 0 (run on the crashed directory every other round).

Usage:
  python3 DUR-killloop.py --server target/release/rizzdb-server --dir /tmp/x/kl --port 55101 \
      --iters 40 --seed 1 [--storage row|column]
Exit code 0 = no violation; 1 = violation (details printed and written to --out).
"""
import argparse
import json
import os
import random
import shutil
import signal
import socket
import subprocess
import sys
import threading
import time

import psycopg

ACCTS = 50
START_BAL = 1000
BIG_ROWS_PER_STMT = 1000
BIG_STMTS = 9  # 9 * 1000 rows * ~700 B = ~6 MiB in one explicit transaction (one COMMIT frame)
PAYLOAD = "p" * 700


def wal_kinds(d):
    """Census of WAL frame kinds still on disk (length walk)."""
    import collections, glob, struct
    names = {1: "COMMIT", 2: "CATALOG", 3: "CATALOG+COMMIT", 4: "TXN_CHUNK", 5: "TXN_COMMIT", 6: "TXN_ABORT"}
    c = collections.Counter()
    for path in glob.glob(os.path.join(d, "wal-0*.log")):
        data = open(path, "rb").read()
        pos = 28
        while pos + 16 <= len(data):
            (ln,) = struct.unpack_from("<I", data, pos)
            if ln == 0 or pos + 16 + ln > len(data):
                break
            c[names.get(data[pos + 17], str(data[pos + 17]))] += 1
            pos += 16 + ln
    return dict(c)


def connect(port, timeout=5):
    return psycopg.connect(
        f"host=127.0.0.1 port={port} user=rizzdb dbname=rizzdb connect_timeout={timeout}",
        autocommit=True,
    )


def wait_listening(port, proc, deadline_s=120):
    t0 = time.time()
    while time.time() - t0 < deadline_s:
        if proc.poll() is not None:
            return False
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.2):
                return True
        except OSError:
            time.sleep(0.02)
    return False


class State:
    def __init__(self):
        self.lock = threading.Lock()
        self.xfer_acked = {}  # worker -> last acked seq
        self.big_acked = -1  # last acked big batch
        self.big_attempt = -1
        self.ddl = {}  # table -> dict(state=present|dropped|pending_*, rows=int, extra_col=bool)
        self.ddl_n = 0
        self.txddl = {}  # table -> acked bool
        self.txddl_n = 0
        self.cp_acked = -1  # last acked COPY batch
        self.cp_attempt = -1
        self.cp_size = {}  # batch -> rows
        self.cp_failed = set()
        self.cp_retry = 0
        self.cp_rejected = set()  # batches the server answered with an error
        self.stop = threading.Event()
        self.errors = []


def xfer_worker(st, port, wid, rng):
    try:
        conn = connect(port)
    except Exception:
        return
    cur = conn.cursor()
    seq = st.xfer_acked.get(wid, -1) + 1
    while not st.stop.is_set():
        a, b = rng.sample(range(ACCTS), 2)
        x = rng.randint(1, 20)
        try:
            cur.execute("BEGIN")
            cur.execute("UPDATE acct SET bal = bal - %s WHERE id = %s" % (x, a))
            cur.execute("UPDATE acct SET bal = bal + %s WHERE id = %s" % (x, b))
            cur.execute(
                "INSERT INTO xlog (id, worker, seq, a, b, x) VALUES (%d, %d, %d, %d, %d, %d)"
                % (wid * 100_000_000 + seq, wid, seq, a, b, x)
            )
            cur.execute("COMMIT")
        except psycopg.errors.SerializationFailure:
            try:
                cur.execute("ROLLBACK")
            except Exception:
                return
            continue
        except psycopg.Error as e:
            # 40001-like conflicts are retried; anything else while the server is alive is noted.
            code = getattr(e, "sqlstate", None)
            if code in ("40001", "40P01"):
                try:
                    cur.execute("ROLLBACK")
                    continue
                except Exception:
                    return
            if not st.stop.is_set() and code is not None:
                st.errors.append(f"xfer{wid}: {code} {e}")
                try:
                    cur.execute("ROLLBACK")
                    continue
                except Exception:
                    return
            return
        except Exception:
            return
        with st.lock:
            st.xfer_acked[wid] = seq
        seq += 1


def big_worker(st, port, rng):
    try:
        conn = connect(port)
    except Exception:
        return
    cur = conn.cursor()
    while not st.stop.is_set():
        time.sleep(rng.uniform(0.0, 0.6))
        batch = st.big_attempt + 1
        st.big_attempt = batch
        try:
            cur.execute("BEGIN")
            for s in range(BIG_STMTS):
                vals = ",".join(
                    "(%d,%d,%d,'%s')" % (batch * 1_000_000 + s * BIG_ROWS_PER_STMT + i, batch, s * BIG_ROWS_PER_STMT + i, PAYLOAD)
                    for i in range(BIG_ROWS_PER_STMT)
                )
                cur.execute("INSERT INTO big (id, batch, i, payload) VALUES " + vals)
            cur.execute("COMMIT")
        except psycopg.Error as e:
            code = getattr(e, "sqlstate", None)
            if not st.stop.is_set() and code is not None:
                st.errors.append(f"big: {code} {e}")
            return
        except Exception:
            return
        with st.lock:
            st.big_acked = batch


def copy_worker(st, port, rng):
    """Autocommit COPY of 1500..4000 rows x 3000 incompressible bytes (4.5 - 12 MiB)."""
    try:
        conn = connect(port)
    except Exception:
        return
    cur = conn.cursor()
    while not st.stop.is_set():
        time.sleep(rng.uniform(0.0, 0.8))
        batch = st.cp_attempt + 1
        n = rng.randint(1500, 4000)
        st.cp_size[batch] = n
        st.cp_attempt = batch
        data = "".join("%d\t%d\t%d\t%s\n" % (batch * 1_000_000 + i, batch, i, os.urandom(1500).hex()) for i in range(n))
        try:
            with cur.copy("COPY cp (id, batch, i, v) FROM STDIN") as cp:
                cp.write(data)
        except psycopg.Error as e:
            code = getattr(e, "sqlstate", None)
            if code == "40001":  # concurrent DDL on another table bumps the catalog version
                st.cp_retry += 1
                st.cp_rejected.add(batch)
                continue
            if not st.stop.is_set() and code is not None:
                st.errors.append(f"copy: {code} {e}")
            return
        except Exception:
            return
        with st.lock:
            st.cp_acked = batch


def ddl_worker(st, port, rng):
    try:
        conn = connect(port)
    except Exception:
        return
    cur = conn.cursor()
    while not st.stop.is_set():
        time.sleep(rng.uniform(0.0, 0.15))
        n = st.ddl_n
        st.ddl_n += 1
        name = f"d_{n}"
        try:
            with st.lock:
                st.ddl[name] = dict(state="pending_create", rows=0, extra=False, index=False)
            cur.execute(f"CREATE TABLE {name} (id int primary key, v text)")
            with st.lock:
                st.ddl[name]["state"] = "present"
            cur.execute(f"INSERT INTO {name} (id, v) VALUES (1, 'x'), (2, 'y')")
            with st.lock:
                st.ddl[name]["rows"] = 2
            if n % 3 == 0:
                cur.execute(f"CREATE INDEX {name}_v ON {name} (v)")
                with st.lock:
                    st.ddl[name]["index"] = True
            if n % 4 == 0:
                cur.execute(f"ALTER TABLE {name} ADD COLUMN extra int")
                with st.lock:
                    st.ddl[name]["extra"] = True
                cur.execute(f"UPDATE {name} SET extra = 7 WHERE id = 1")
                with st.lock:
                    st.ddl[name]["extra_set"] = True
            if n % 5 == 4:
                victim = f"d_{n - 3}"
                with st.lock:
                    known = st.ddl.get(victim, {}).get("state") == "present"
                    if known:
                        st.ddl[victim]["state"] = "pending_drop"
                if known:
                    cur.execute(f"DROP TABLE {victim}")
                    with st.lock:
                        st.ddl[victim]["state"] = "dropped"
            # transactional DDL + DML in one commit (mixed catalog+commit WAL frame)
            t = st.txddl_n
            st.txddl_n += 1
            tname = f"tx_{t}"
            with st.lock:
                st.txddl[tname] = False
            cur.execute("BEGIN")
            cur.execute(f"CREATE TABLE {tname} (id int primary key, v text)")
            cur.execute(f"INSERT INTO {tname} (id, v) VALUES (1, 'a'), (2, 'b'), (3, 'c')")
            cur.execute("COMMIT")
            with st.lock:
                st.txddl[tname] = True
        except psycopg.Error as e:
            code = getattr(e, "sqlstate", None)
            if not st.stop.is_set() and code is not None:
                st.errors.append(f"ddl: {code} {e}")
            return
        except Exception:
            return


def maint_worker(st, port, rng):
    try:
        conn = connect(port)
    except Exception:
        return
    cur = conn.cursor()
    while not st.stop.is_set():
        time.sleep(rng.uniform(0.0, 0.5))
        try:
            cur.execute(rng.choice(["CHECKPOINT", "COMPACT xlog", "COMPACT acct", "COMPACT big", "COMPACT cp", "CHECKPOINT"]))
        except psycopg.Error as e:
            code = getattr(e, "sqlstate", None)
            if not st.stop.is_set() and code is not None:
                st.errors.append(f"maint: {code} {e}")
            return
        except Exception:
            return


def verify(st, port, round_no):
    bad = []
    conn = connect(port, timeout=30)
    cur = conn.cursor()

    def q(sql):
        cur.execute(sql)
        return cur.fetchall()

    # 1. balance invariant
    total = q("SELECT sum(bal), count(*) FROM acct")[0]
    if int(total[0]) != ACCTS * START_BAL or int(total[1]) != ACCTS:
        bad.append(f"balance sum {total[0]} rows {total[1]} != {ACCTS * START_BAL}/{ACCTS}")
    # 2. xlog dense per worker, covers acked
    rows = q("SELECT worker, seq, a, b, x FROM xlog")
    per = {}
    for w, s, a, b, x in rows:
        per.setdefault(int(w), []).append((int(s), int(a), int(b), int(x)))
    for w, acked in st.xfer_acked.items():
        seqs = sorted(s for s, *_ in per.get(w, []))
        if seqs != list(range(len(seqs))):
            bad.append(f"xlog worker {w}: sequence not dense (n={len(seqs)}, max={seqs[-1] if seqs else None})")
        top = seqs[-1] if seqs else -1
        if top < acked:
            bad.append(f"ACKED COMMIT LOST: xlog worker {w} acked seq {acked}, found max {top}")
        if top > acked + 1:
            bad.append(f"xlog worker {w}: found seq {top} > acked+1 {acked + 1}")
        st.xfer_acked[w] = top  # resync (in-flight commit may have survived)
    # 3. balances == replay of xlog (atomicity of the 3-statement transaction)
    bal = {i: START_BAL for i in range(ACCTS)}
    for w, lst in per.items():
        for s, a, b, x in lst:
            bal[a] -= x
            bal[b] += x
    got = {int(i): int(v) for i, v in q("SELECT id, bal FROM acct")}
    if got != bal:
        diff = [(i, got.get(i), bal[i]) for i in bal if got.get(i) != bal[i]][:5]
        bad.append(f"PARTIAL TXN: balances differ from xlog replay, e.g. {diff}")
    # 4. big batches all-or-nothing, acked present
    brows = q("SELECT batch, count(*), min(i), max(i) FROM big GROUP BY batch")
    seen = {}
    for bt, c, mn, mx in brows:
        seen[int(bt)] = int(c)
        if int(c) != BIG_STMTS * BIG_ROWS_PER_STMT:
            bad.append(f"PARTIAL BIG TXN: batch {bt} has {c} rows")
    for bt in range(st.big_acked + 1):
        if bt not in seen and bt not in st.big_failed:
            bad.append(f"ACKED BIG TXN LOST: batch {bt}")
    for bt in seen:
        if bt > st.big_acked:
            if bt != st.big_attempt:
                bad.append(f"big batch {bt} present but never attempted/acked (acked={st.big_acked}, attempt={st.big_attempt})")
    # unacked attempts that did not survive are remembered as failed (never to be required)
    for bt in range(st.big_acked + 1, st.big_attempt + 1):
        if bt not in seen:
            st.big_failed.add(bt)
        else:
            st.big_acked = max(st.big_acked, bt)
    # 4b. COPY batches all-or-nothing, acked present
    crow = q("SELECT batch, count(*), min(i), max(i), min(length(v)), max(length(v)) FROM cp GROUP BY batch")
    cseen = {}
    for bt, c, mn, mx, l0, l1 in crow:
        bt = int(bt)
        cseen[bt] = int(c)
        want = st.cp_size.get(bt)
        if want is None or int(c) != want or int(mn) != 0 or int(mx) != want - 1 or (int(l0), int(l1)) != (3000, 3000):
            bad.append(f"PARTIAL COPY: batch {bt} has {c} rows i={mn}..{mx} len={l0}..{l1}, expected {want}")
    for bt in range(st.cp_acked + 1):
        if bt not in cseen and bt not in st.cp_failed and bt not in st.cp_rejected:
            bad.append(f"ACKED COPY LOST: batch {bt}")
    for bt in st.cp_rejected:
        if bt in cseen:
            bad.append(f"REJECTED COPY VISIBLE: batch {bt} was answered with 40001 but has {cseen[bt]} rows")
    for bt in cseen:
        if bt > st.cp_acked and bt != st.cp_attempt:
            bad.append(f"copy batch {bt} present but never attempted/acked (acked={st.cp_acked}, attempt={st.cp_attempt})")
    for bt in range(st.cp_acked + 1, st.cp_attempt + 1):
        if bt not in cseen:
            st.cp_failed.add(bt)
        else:
            st.cp_acked = max(st.cp_acked, bt)
    # 5. DDL
    for name, d in list(st.ddl.items()):
        state = d["state"]
        try:
            cnt = int(q(f"SELECT count(*) FROM {name}")[0][0])
            exists = True
        except psycopg.Error:
            exists = False
            cnt = None
        if state == "present":
            if not exists:
                bad.append(f"ACKED DDL LOST: table {name} missing")
                continue
            if cnt < d["rows"]:
                bad.append(f"ACKED COMMIT LOST: table {name} has {cnt} rows, acked {d['rows']}")
            if cnt not in (0, 2):
                bad.append(f"PARTIAL: table {name} has {cnt} rows")
            d["rows"] = cnt
            if d.get("extra"):
                try:
                    r = q(f"SELECT extra FROM {name} WHERE id = 1")
                    if d.get("extra_set") and (not r or r[0][0] != 7):
                        bad.append(f"ACKED UPDATE LOST after ALTER: {name}.extra = {r}")
                except psycopg.Error as e:
                    bad.append(f"ACKED ALTER LOST: {name}.extra: {e}")
            if d.get("index"):
                r = q(f"SELECT id FROM {name} WHERE v = 'y'")
                if d["rows"] == 2 and [int(x[0]) for x in r] != [2]:
                    bad.append(f"index lookup wrong on {name}: {r}")
        elif state == "dropped":
            if exists:
                bad.append(f"ACKED DROP LOST: table {name} still exists")
            del st.ddl[name]
        elif state == "pending_create":
            if exists:
                d["state"] = "present"
                d["rows"] = cnt
            else:
                del st.ddl[name]
        elif state == "pending_drop":
            if exists:
                d["state"] = "present"
            else:
                del st.ddl[name]
    for tname, acked in list(st.txddl.items()):
        try:
            cnt = int(q(f"SELECT count(*) FROM {tname}")[0][0])
            exists = True
        except psycopg.Error:
            exists = False
            cnt = None
        if acked and not exists:
            bad.append(f"ACKED TX-DDL LOST: {tname} missing")
        if exists and cnt != 3:
            bad.append(f"PARTIAL TX-DDL: {tname} exists with {cnt} rows (expected 3)")
        if exists:
            st.txddl[tname] = True
        else:
            del st.txddl[tname]
    conn.close()
    return bad


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--server", required=True)
    ap.add_argument("--dir", required=True)
    ap.add_argument("--port", type=int, required=True)
    ap.add_argument("--iters", type=int, default=30)
    ap.add_argument("--seed", type=int, default=1)
    ap.add_argument("--storage", default="row")
    ap.add_argument("--out", default=None)
    ap.add_argument("--keep-on-fail", action="store_true")
    ap.add_argument("--no-copy", action="store_true", help="skip the COPY (chunked WAL) worker")
    args = ap.parse_args()
    rng = random.Random(args.seed)
    shutil.rmtree(args.dir, ignore_errors=True)
    os.makedirs(os.path.dirname(args.dir) or ".", exist_ok=True)
    log = open(args.dir + ".server.log", "ab")

    def start():
        return subprocess.Popen(
            [args.server, "--data", args.dir, "--listen", f"127.0.0.1:{args.port}",
             "--storage", args.storage, "--allow-maintenance"],
            stdout=log, stderr=log,
        )

    st = State()
    st.big_failed = set()
    proc = start()
    assert wait_listening(args.port, proc), "server did not start"
    conn = connect(args.port)
    cur = conn.cursor()
    cur.execute("CREATE TABLE acct (id int primary key, bal bigint)")
    cur.execute("CREATE TABLE xlog (id bigint primary key, worker int, seq int, a int, b int, x int)")
    cur.execute("CREATE TABLE big (id bigint primary key, batch int, i int, payload text)")
    cur.execute("CREATE TABLE cp (id bigint primary key, batch int, i int, v text)")
    cur.execute("INSERT INTO acct (id, bal) VALUES " + ",".join(f"({i},{START_BAL})" for i in range(ACCTS)))
    conn.close()
    summary = dict(rounds=0, violations=[], verify_fail=[], recovery_fail=[], kills_in_recovery=0,
                   worker_errors=[], wal_frames_at_kill={})
    failed = False
    for it in range(args.iters):
        st.stop.clear()
        threads = [threading.Thread(target=xfer_worker, args=(st, args.port, w, random.Random(rng.random())), daemon=True) for w in range(3)]
        threads.append(threading.Thread(target=big_worker, args=(st, args.port, random.Random(rng.random())), daemon=True))
        if not args.no_copy:
            threads.append(threading.Thread(target=copy_worker, args=(st, args.port, random.Random(rng.random())), daemon=True))
        threads.append(threading.Thread(target=ddl_worker, args=(st, args.port, random.Random(rng.random())), daemon=True))
        threads.append(threading.Thread(target=maint_worker, args=(st, args.port, random.Random(rng.random())), daemon=True))
        for t in threads:
            t.start()
        time.sleep(rng.choice([rng.uniform(0.05, 0.5), rng.uniform(0.5, 2.5), rng.uniform(2.5, 5.0)]))
        st.stop.set()
        proc.send_signal(signal.SIGKILL)
        proc.wait()
        for t in threads:
            t.join(timeout=20)
        for k, n in wal_kinds(args.dir).items():  # frames in the crashed WAL, before recovery
            summary["wal_frames_at_kill"][k] = summary["wal_frames_at_kill"].get(k, 0) + n
        if st.errors:
            summary["worker_errors"].extend(st.errors[:5])
            st.errors.clear()
        # sometimes: crash during the recovery of the crash
        if rng.random() < 0.3:
            p2 = start()
            time.sleep(rng.uniform(0.005, 0.25))
            p2.send_signal(signal.SIGKILL)
            p2.wait()
            summary["kills_in_recovery"] += 1
        if it % 2 == 0:
            v = subprocess.run([args.server, "verify", "--data", args.dir, "--storage", args.storage],
                               capture_output=True, text=True, timeout=600)
            if v.returncode != 0:
                summary["verify_fail"].append(dict(round=it, out=(v.stdout + v.stderr)[-2000:]))
                failed = True
        proc = start()
        if not wait_listening(args.port, proc):
            summary["recovery_fail"].append(dict(round=it, note="server did not come up; see server log"))
            failed = True
            break
        try:
            bad = verify(st, args.port, it)
        except Exception as e:  # noqa: BLE001
            bad = [f"verification query failed: {type(e).__name__}: {e}"]
        summary["rounds"] = it + 1
        if bad:
            summary["violations"].append(dict(round=it, bad=bad[:20]))
            failed = True
            print(f"round {it}: VIOLATION {bad[:5]}", flush=True)
            break
        print(f"round {it}: ok xfer={dict(st.xfer_acked)} big_acked={st.big_acked} copy_acked={st.cp_acked} ddl={len(st.ddl)} txddl={len(st.txddl)}", flush=True)
    st.stop.set()
    proc.send_signal(signal.SIGKILL)
    proc.wait()
    summary["final"] = dict(xfer=dict(st.xfer_acked), big_acked=st.big_acked, copy_acked=st.cp_acked,
                            copy_unacked_lost=len(st.cp_failed), copy_40001=st.cp_retry, ddl_tables=len(st.ddl), txddl=len(st.txddl))
    summary["result"] = "FAIL" if failed else "PASS"
    out = json.dumps(summary, indent=1)
    print(out)
    if args.out:
        with open(args.out, "w") as f:
            f.write(out + "\n")
    if not failed or not args.keep_on_fail:
        pass
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
