#!/usr/bin/env python3
"""DUR-sql-txn-16mib-limit.py -- large transactions over SQL never use the chunked WAL path.

ADR-0081 ("Transaction size is bounded by disk and max_transaction_bytes, not by memory") added
write-set spill and chunked WAL commits (KIND_TXN_CHUNK / KIND_TXN_COMMIT frames). Every SQL DML
statement runs under a statement savepoint, which disables the spill and enforces the 16 MiB
single-record cap, so over pgwire a transaction above 16 MiB fails with SQLSTATE 54000 and no
chunked frame is ever written. The script runs several shapes of a > 16 MiB transaction and then
counts WAL frame kinds in the data directory.

Usage: python3 DUR-sql-txn-16mib-limit.py --server target/release/rizzdb-server --dir /tmp/x/big --port 55111
"""
import argparse
import collections
import glob
import io
import json
import os
import shutil
import signal
import socket
import struct
import subprocess
import time

import psycopg

K = {1: "COMMIT", 2: "CATALOG", 3: "CATALOG+COMMIT", 4: "TXN_CHUNK", 5: "TXN_COMMIT", 6: "TXN_ABORT"}


def wal_census(d):
    c = collections.Counter()
    biggest = 0
    for path in glob.glob(os.path.join(d, "wal-0*.log")):
        data = open(path, "rb").read()
        pos = 28
        while pos + 16 <= len(data):
            (ln,) = struct.unpack_from("<I", data, pos)
            if ln == 0 or pos + 16 + ln > len(data):
                break
            c[K.get(data[pos + 17], str(data[pos + 17]))] += 1
            biggest = max(biggest, ln)
            pos += 16 + ln
    return dict(c), biggest


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--server", required=True)
    ap.add_argument("--dir", required=True)
    ap.add_argument("--port", type=int, default=55111)
    a = ap.parse_args()
    shutil.rmtree(a.dir, ignore_errors=True)
    log = open(a.dir.rstrip("/") + ".server.log", "w")
    proc = subprocess.Popen([a.server, "--data", a.dir, "--listen", f"127.0.0.1:{a.port}"],
                            stdout=log, stderr=subprocess.STDOUT)
    try:
        for _ in range(300):
            try:
                socket.create_connection(("127.0.0.1", a.port), timeout=0.2).close()
                break
            except OSError:
                time.sleep(0.05)
        c = psycopg.connect(f"host=127.0.0.1 port={a.port} user=rizzdb dbname=rizzdb", autocommit=True)
        # 3000-byte values stay inline (blob threshold is 4 KiB); md5 keeps them incompressible.
        val = "(SELECT string_agg(md5((g*1000+k)::text), '') FROM generate_series(1, 90) k)"
        c.execute("CREATE TABLE src (id INT PRIMARY KEY, v TEXT NOT NULL)")
        c.execute("CREATE TABLE dst (id INT PRIMARY KEY, v TEXT NOT NULL)")
        out = {}

        def attempt(name, fn):
            try:
                fn()
                out[name] = "OK"
            except psycopg.Error as e:
                out[name] = f"{e.sqlstate} {str(e).splitlines()[0][:160]}"
                try:
                    c.execute("ROLLBACK")
                except psycopg.Error:
                    pass

        payload = "".join(f"{i:08x}" for i in range(375))  # 3000 B

        def load_src():  # 12 autocommit statements of ~3 MiB each = 36 MiB committed
            for s in range(12):
                rows = ",".join(f"({s * 1000 + i}, '{payload}')" for i in range(1000))
                c.execute(f"INSERT INTO src VALUES {rows}")

        def insert_select():  # one autocommit statement, ~36 MiB write set
            c.execute("INSERT INTO dst SELECT id, v FROM src")

        def explicit_txn():  # explicit transaction of 3 MiB statements
            c.execute("BEGIN")
            for s in range(12):
                rows = ",".join(f"({s * 1000 + i}, '{payload}')" for i in range(1000))
                c.execute(f"INSERT INTO dst VALUES {rows}")
            c.execute("COMMIT")

        def copy_in():  # one COPY of ~36 MiB
            buf = io.StringIO()
            for i in range(12000):
                buf.write(f"{i}\t{payload}\n")
            with c.cursor() as cur, cur.copy("COPY dst FROM STDIN") as cp:
                cp.write(buf.getvalue())

        def update_all():  # one UPDATE rewriting ~36 MiB
            c.execute("UPDATE src SET v = v || 'x'")

        attempt("load src: 12 autocommit INSERTs of ~3 MiB", load_src)
        out["src rows"] = c.execute("SELECT count(*) FROM src").fetchone()[0]
        attempt("INSERT INTO dst SELECT * FROM src (~36 MiB, autocommit)", insert_select)
        attempt("BEGIN; 12 x 3 MiB INSERT; COMMIT", explicit_txn)
        attempt("COPY dst FROM STDIN (~36 MiB)", copy_in)
        attempt("UPDATE src SET v = v || 'x' (~36 MiB)", update_all)
        out["dst rows"] = c.execute("SELECT count(*) FROM dst").fetchone()[0]
        c.close()
    finally:
        os.kill(proc.pid, signal.SIGKILL)
        proc.wait()
    census, biggest = wal_census(a.dir)
    out["wal frame kinds"] = census
    out["largest wal frame bytes"] = biggest
    print(json.dumps(out, indent=1))


if __name__ == "__main__":
    main()
