"""Server liveness / resource-bound probes (each on a fresh throwaway server).

Usage: python3 docs/reviews/2026-12-12-claude/server_liveness.py [regex-stack|regex-cpu|copy-mem|copy-partial|accept-emfile|parser-blowup|replace-mem|compact-error|all]
"""

from __future__ import annotations

import resource
import socket
import struct
import subprocess
import sys
import threading
import time

import psycopg

from common import SERVER_BIN, Rizz, free_port, run_sql, wait_port


def regex_stack() -> bool:
    """A deeply nested regex pattern must fail the statement, not the process."""
    rz = Rizz()
    c, other = rz.connect(), rz.connect()
    other.execute("CREATE TABLE keep (id int PRIMARY KEY)")
    r = run_sql(c, "SELECT 'a' ~ repeat('(', 200000)")
    time.sleep(0.5)
    alive = rz.alive()
    print(f"regex-stack: result={r[:2]} server_alive={alive}")
    if not alive:
        print("   log:", rz.log_tail(3).replace("\n", " / "))
    return alive


def regex_cpu() -> bool:
    """A backtracking regex must honour the 30 s default statement timeout and CancelRequest."""
    rz = Rizz("--statement-timeout-secs", "3")
    c = rz.connect()
    done: list = []

    def run() -> None:
        t0 = time.time()
        done.append((run_sql(c, "SELECT repeat('a', 30000) ~ '(a*)*b'")[:2], time.time() - t0))

    th = threading.Thread(target=run, daemon=True)
    th.start()
    time.sleep(6)
    c.cancel()
    th.join(timeout=14)
    stuck = th.is_alive()
    print(f"regex-cpu: statement_timeout=3s, cancel sent at 6s, still running at 20s={stuck} result={done}")
    return not stuck


def _startup(port: int) -> socket.socket:
    s = socket.create_connection(("127.0.0.1", port))
    body = struct.pack("!I", 196608) + b"user\0postgres\0database\0postgres\0\0"
    s.sendall(struct.pack("!I", len(body) + 4) + body)
    return s


def _read_until(s: socket.socket, want: bytes) -> bytes:
    seen = b""
    while True:
        hdr = b""
        while len(hdr) < 5:
            chunk = s.recv(5 - len(hdr))
            if not chunk:
                return seen
            hdr += chunk
        n = struct.unpack("!I", hdr[1:])[0] - 4
        while n:
            n -= len(s.recv(min(n, 65536)))
        seen += hdr[:1]
        if hdr[:1] in want:
            return seen


def _msg(tag: bytes, body: bytes) -> bytes:
    return tag + struct.pack("!I", len(body) + 4) + body


def copy_mem() -> bool:
    """COPY FROM STDIN with a never-terminated row must stay within --query-memory-limit-mb."""
    rz = Rizz("--query-memory-limit-mb", "64")
    rz.connect().execute("CREATE TABLE cm (id int PRIMARY KEY, t text)")
    base = rz.rss_mb()
    s = _startup(rz.port)
    _read_until(s, b"Z")
    s.sendall(_msg(b"Q", b"COPY cm FROM STDIN\0"))
    _read_until(s, b"G")
    chunk = _msg(b"d", b"x" * (8 << 20))
    sent, peak, err = 0, base, None
    try:
        for _ in range(96):  # 768 MiB of one unterminated row
            s.sendall(chunk)
            sent += 8
            peak = max(peak, rz.rss_mb())
    except OSError as e:
        err = repr(e)
    time.sleep(0.5)
    peak = max(peak, rz.rss_mb()) if rz.alive() else peak
    print(f"copy-mem: limit=64 MiB sent={sent} MiB rss {base:.0f} -> {peak:.0f} MiB server_alive={rz.alive()} send_error={err}")
    s.close()
    return peak - base < 200


def copy_partial() -> bool:
    """A failed autocommit COPY must leave no rows behind."""
    rz = Rizz()
    c = rz.connect()
    c.execute("CREATE TABLE other (id int PRIMARY KEY, v int)")
    c.execute("CREATE TABLE b (id int PRIMARY KEY, v int)")
    stop = False

    def writer() -> None:
        w = rz.connect()
        i = 0
        while not stop:
            i += 1
            w.execute("INSERT INTO other VALUES (%s, 1)", (i,))

    th = threading.Thread(target=writer, daemon=True)
    th.start()
    time.sleep(0.3)
    out = []
    for attempt, bad in enumerate(("oops\tnot-an-int\n", None)):
        try:
            with c.cursor() as cur, cur.copy("COPY b FROM STDIN") as cp:
                for i in range(12000):
                    cp.write(f"{attempt * 100000 + i}\t{i}\n")
                if bad:
                    cp.write(bad)
                else:
                    raise RuntimeError("client aborts the COPY (CopyFail)")
            res = "ok"
        except (psycopg.Error, RuntimeError) as e:
            res = f"error: {str(e).splitlines()[0][:60]}"
        n = c.execute("SELECT count(*) FROM b").fetchone()[0]
        out.append((res, n))
    stop = True
    th.join()
    print(f"copy-partial: (COPY outcome, rows left in table) = {out}")
    return all(n == 0 for _, n in out)


def accept_emfile() -> bool:
    """Running out of file descriptors once must not stop the server accepting forever."""
    port = free_port()
    import tempfile

    d = tempfile.mkdtemp(prefix="rizz-review-emfile-")

    def limit() -> None:
        resource.setrlimit(resource.RLIMIT_NOFILE, (48, 48))

    p = subprocess.Popen([str(SERVER_BIN), "--data", d, "--listen", f"127.0.0.1:{port}"], preexec_fn=limit,
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        wait_port(port)
        socks = []
        for _ in range(80):
            try:
                socks.append(socket.create_connection(("127.0.0.1", port), timeout=1))
            except OSError:
                break
        time.sleep(1)
        for s in socks:
            s.close()
        time.sleep(2)
        try:
            c = psycopg.connect(host="127.0.0.1", port=port, user="postgres", dbname="postgres", connect_timeout=5)
            c.execute("SELECT 1")
            ok = True
        except psycopg.Error as e:
            ok = False
            print("   reconnect after fd exhaustion:", str(e).splitlines()[0][:100])
        print(f"accept-emfile: opened={len(socks)} sockets under RLIMIT_NOFILE=48, process_alive={p.poll() is None}, accepts_again={ok}")
        return ok
    finally:
        p.kill()
        p.wait()
        import shutil

        shutil.rmtree(d, ignore_errors=True)


def _peak_rss(rz: Rizz, sql: str):
    c = rz.connect()
    peak, done = [rz.rss_mb()], threading.Event()

    def sample() -> None:
        while not done.wait(0.02):
            if rz.alive():
                peak[0] = max(peak[0], rz.rss_mb())

    th = threading.Thread(target=sample)
    th.start()
    t0 = time.time()
    res = run_sql(c, sql)
    done.set()
    th.join()
    return peak[0], time.time() - t0, res


def parser_blowup() -> bool:
    """A 224-byte statement must not need gigabytes to parse (64 MiB query limit, 5 s timeout)."""
    ok = True
    for depth in (16, 20, 22):
        rz = Rizz("--query-memory-limit-mb", "64", "--statement-timeout-secs", "5")
        e = "true"
        for _ in range(depth):
            e = f"({e} IS TRUE)"
        peak, dt, res = _peak_rss(rz, "SELECT " + e)
        print(f"parser-blowup: depth={depth} sql_bytes={len(e) + 7} peak_rss={peak:.0f} MiB time={dt:.1f}s result={res[:2]}")
        ok &= peak < 300
        rz.destroy()
    return ok


def replace_mem() -> bool:
    """replace() output must be capped / charged to the 64 MiB query limit."""
    rz = Rizz("--query-memory-limit-mb", "64", "--statement-timeout-secs", "5")
    peak, dt, res = _peak_rss(rz, "SELECT length(replace(repeat('a',1000000),'a',repeat('b',4000)))")
    print(f"replace-mem: peak_rss={peak:.0f} MiB time={dt:.1f}s result={res[:2]}")
    return peak < 300


def compact_error() -> bool:
    """COMPACT of a healthy table must not report a corrupted manifest."""
    rz = Rizz("--allow-maintenance")
    c = rz.connect()
    c.execute("CREATE TABLE t (id int PRIMARY KEY, v text)")
    for a in (1, 3, 5):
        c.execute(f"INSERT INTO t VALUES ({a}, 'a'), ({a + 1}, 'a')")
        c.execute("CHECKPOINT")
        time.sleep(1.5)  # let background compaction move each flush run to level 1
    c.execute("UPDATE t SET v = 'b' WHERE id = 3")
    first, second = run_sql(c, "COMPACT t"), run_sql(c, "COMPACT t")
    print(f"compact-error: first COMPACT={first} second COMPACT={second[:2]}")
    return first[0] == "ok"


PROBES = {"regex-stack": regex_stack, "regex-cpu": regex_cpu, "copy-mem": copy_mem, "copy-partial": copy_partial,
          "accept-emfile": accept_emfile, "parser-blowup": parser_blowup, "replace-mem": replace_mem,
          "compact-error": compact_error}

if __name__ == "__main__":
    which = sys.argv[1] if len(sys.argv) > 1 else "all"
    names = list(PROBES) if which == "all" else [which]
    failed = [n for n in names if not PROBES[n]()]
    print("FAILED:", failed or "none")
    sys.exit(1 if failed else 0)
