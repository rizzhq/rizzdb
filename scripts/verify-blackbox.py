#!/usr/bin/env python3
"""Black-box regression scenarios against a real `rizzdb-server` process.

Each scenario starts its own throwaway server on a free loopback port and a private data
directory, drives it over pgwire with psycopg, and checks an outcome that does not depend on how
fast the host is: the process survives, memory stays under a bound, a statement ends with an
error, recovery after SIGKILL keeps a DDL whole, a corrupted file never yields different data.
Waits are bounded polls, never fixed sleeps that a slow runner could outrun.

The scenarios cover what in-process tests cannot reach: the server's own file descriptor limit,
its resident memory, SIGKILL in the middle of a statement, files corrupted on disk, and a full
file system. Usage:

  scripts/verify-blackbox.py --server-bin target/debug/rizzdb-server [--only NAME[,NAME]]
                             [--seed N] [--list]

`enospc` mounts a small tmpfs: it runs as root or with passwordless `sudo`, and is reported
SKIPPED otherwise. Exits 1 when any scenario fails; `--seed` changes the random choices (kill
points, data), and every failure prints the command that reruns it.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import random
import resource
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SERVER_BIN = ROOT / "target/debug/rizzdb-server"
SEED = 1
_CLEANUP: list = []

try:
    import psycopg
except ImportError:  # --list and the unit tests need no driver
    psycopg = None


class Skip(Exception):
    """The host cannot run the scenario (not a failure)."""


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def wait_until(cond, timeout: float, what: str, step: float = 0.05):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        got = cond()
        if got:
            return got
        time.sleep(step)
    raise AssertionError(f"timed out after {timeout:.0f} s waiting for {what}")


def port_open(port: int) -> bool:
    try:
        with socket.create_connection(("127.0.0.1", port), timeout=0.2):
            return True
    except OSError:
        return False


class Server:
    """A `rizzdb-server` process on a private data directory."""

    def __init__(self, *extra: str, data_dir: Path | None = None, nofile: int | None = None):
        self.owned = data_dir is None
        self.data_dir = data_dir or Path(tempfile.mkdtemp(prefix="rizz-blackbox-"))
        self.log_path = self.data_dir.parent / (self.data_dir.name + ".log")
        self.extra, self.nofile = list(extra), nofile
        self.proc: subprocess.Popen | None = None
        _CLEANUP.append(self.destroy)
        self.start()

    def start(self) -> None:
        self.port = free_port()
        with open(self.log_path, "ab") as log:
            self.proc = subprocess.Popen(
                [
                    str(SERVER_BIN),
                    "--data",
                    str(self.data_dir),
                    "--listen",
                    f"127.0.0.1:{self.port}",
                    *self.extra,
                ],
                stdout=log,
                stderr=subprocess.STDOUT,
            )
        if self.nofile is not None:  # before it listens: only startup files are open yet
            resource.prlimit(self.proc.pid, resource.RLIMIT_NOFILE, (self.nofile, self.nofile))

        def up() -> bool:
            if self.proc.poll() is not None:
                raise RuntimeError(
                    f"server exited with status {self.proc.returncode}: {self.log_tail()}"
                )
            return port_open(self.port)

        wait_until(up, 120, "the server to listen")

    def alive(self) -> bool:
        return self.proc is not None and self.proc.poll() is None

    def kill9(self) -> None:
        if self.alive():
            self.proc.send_signal(signal.SIGKILL)
        if self.proc is not None:
            self.proc.wait()

    def rss_mb(self) -> float:
        try:
            with open(f"/proc/{self.proc.pid}/status") as f:
                for line in f:
                    if line.startswith("VmRSS:"):
                        return int(line.split()[1]) / 1024
        except OSError:
            pass
        return 0.0

    def connect(self, **kw):
        return psycopg.connect(
            host="127.0.0.1",
            port=self.port,
            user="postgres",
            dbname="postgres",
            autocommit=True,
            connect_timeout=30,
            **kw,
        )

    def log_tail(self, n: int = 5) -> str:
        try:
            return " / ".join(self.log_path.read_text(errors="replace").splitlines()[-n:])
        except OSError:
            return ""

    def destroy(self) -> None:
        self.kill9()
        if self.owned:
            shutil.rmtree(self.data_dir, ignore_errors=True)
        self.log_path.unlink(missing_ok=True)


def run_sql(conn, sql: str, params=None):
    """('ok', rows or rowcount) or ('err', sqlstate, first message line)."""
    try:
        cur = conn.execute(sql, params)
        return ("ok", cur.fetchall() if cur.description else cur.rowcount)
    except psycopg.Error as e:
        return ("err", e.sqlstate, str(e).splitlines()[0][:100] if str(e) else "")


class PeakRss:
    """Samples a server's RSS in the background while a block runs."""

    def __init__(self, server: Server):
        self.server, self.peak, self._done = server, server.rss_mb(), threading.Event()

    def __enter__(self):
        self._th = threading.Thread(target=self._sample, daemon=True)
        self._th.start()
        return self

    def _sample(self) -> None:
        while not self._done.wait(0.02):
            self.peak = max(self.peak, self.server.rss_mb())

    def __exit__(self, *exc):
        self._done.set()
        self._th.join()
        self.peak = max(self.peak, self.server.rss_mb())


# --- liveness and resource bounds -------------------------------------------------------------


def accept_emfile():
    """Running out of file descriptors must not stop the server accepting once they free up."""
    srv = Server(nofile=48)
    socks = []
    for _ in range(80):
        try:
            socks.append(socket.create_connection(("127.0.0.1", srv.port), timeout=2))
        except OSError:
            break
    time.sleep(0.5)  # let the accept loop hit EMFILE; the check below does not depend on it
    for s in socks:
        s.close()

    def serves():
        try:
            with srv.connect() as c:
                return c.execute("SELECT 1").fetchone() == (1,)
        except psycopg.Error:
            return False

    wait_until(serves, 60, "a connection after the descriptors were freed", step=0.5)
    assert srv.alive(), "server exited"
    return f"{len(socks)} sockets under RLIMIT_NOFILE=48, then served a query"


def _wire(tag: bytes, body: bytes) -> bytes:
    return tag + struct.pack("!I", len(body) + 4) + body


def _read_until(s: socket.socket, want: bytes) -> None:
    while True:
        hdr = b""
        while len(hdr) < 5:
            chunk = s.recv(5 - len(hdr))
            if not chunk:
                raise AssertionError("server closed the connection")
            hdr += chunk
        n = struct.unpack("!I", hdr[1:])[0] - 4
        while n:
            n -= len(s.recv(min(n, 65536)))
        if hdr[:1] in want:
            return


def copy_unterminated_row():
    """COPY FROM STDIN with one never-terminated row stays within --query-memory-limit-mb."""
    srv = Server("--query-memory-limit-mb", "64")
    with srv.connect() as c:
        c.execute("CREATE TABLE cm (id int PRIMARY KEY, t text)")
    s = socket.create_connection(("127.0.0.1", srv.port))
    body = struct.pack("!I", 196608) + b"user\0postgres\0database\0postgres\0\0"
    s.sendall(struct.pack("!I", len(body) + 4) + body)
    _read_until(s, b"Z")
    s.sendall(_wire(b"Q", b"COPY cm FROM STDIN\0"))
    _read_until(s, b"G")
    base, sent = srv.rss_mb(), 0
    with PeakRss(srv) as rss:
        try:
            for _ in range(96):  # 768 MiB of one row
                s.sendall(_wire(b"d", b"x" * (8 << 20)))
                sent += 8
        except OSError:
            pass  # the server may end the COPY and close the connection: allowed
    s.close()
    assert srv.alive(), f"server exited: {srv.log_tail()}"
    grew = rss.peak - base
    assert grew < 200, f"RSS grew {grew:.0f} MiB for a 64 MiB limit"
    return f"sent {sent} MiB, RSS grew {grew:.0f} MiB"


def copy_failure_leaves_no_rows():
    """A failed autocommit COPY (bad value or CopyFail) leaves no rows, beside a busy writer."""
    srv = Server()
    c = srv.connect()
    c.execute("CREATE TABLE other (id int PRIMARY KEY, v int)")
    c.execute("CREATE TABLE b (id int PRIMARY KEY, v int)")
    stop = threading.Event()

    def writer() -> None:
        with srv.connect() as w:
            i = 0
            while not stop.is_set():
                i += 1
                w.execute("INSERT INTO other VALUES (%s, 1)", (i,))

    th = threading.Thread(target=writer, daemon=True)
    th.start()
    left = []
    try:
        for attempt, bad in enumerate(("oops\tnot-an-int\n", None)):
            try:
                with c.cursor() as cur, cur.copy("COPY b FROM STDIN") as cp:
                    for i in range(12000):
                        cp.write(f"{attempt * 100000 + i}\t{i}\n")
                    if bad:
                        cp.write(bad)
                    else:
                        raise RuntimeError("client aborts the COPY")
                raise AssertionError("the COPY succeeded")
            except (psycopg.Error, RuntimeError):
                pass
            left.append(c.execute("SELECT count(*) FROM b").fetchone()[0])
    finally:
        stop.set()
        th.join()
    assert left == [0, 0], f"rows left after the failed COPYs: {left}"
    return "both failed COPYs left 0 rows"


def bounded_statements():
    """Statements built to exceed the memory limit or run forever end cleanly, RSS bounded."""
    srv = Server("--query-memory-limit-mb", "64", "--statement-timeout-secs", "5")
    c = srv.connect()
    c.execute("CREATE TABLE h (id int PRIMARY KEY, v int, t text)")
    c.execute("CREATE TABLE h2 (id bigint PRIMARY KEY, t text)")
    c.execute(
        "INSERT INTO h SELECT g, g % 10, 'row text value number ' || g FROM generate_series(0, 19999) g"
    )
    base, bad, kinds = srv.rss_mb(), [], {}
    deep = "true"
    for _ in range(22):
        deep = f"({deep} IS TRUE)"
    for q in [
        "SELECT 'a' ~ repeat('(', 200000)",
        "SELECT " + deep,
        "SELECT length(replace(repeat('a', 1000000), 'a', repeat('b', 4000)))",
        "SELECT length(repeat(t, 1000000)) FROM h LIMIT 1",
        "SELECT length(lpad('x', 2000000000, 'y'))",
        "SELECT max(length(json_build_object('k', repeat(t, 100000))::text)) FROM h",
        "WITH a AS (SELECT a.t x FROM h a, h b) SELECT count(*) FROM a p JOIN a q ON p.x = q.x",
        "SELECT count(*) FROM h a, h b",
        "INSERT INTO h2 SELECT a.id * 100000 + b.id, a.t || b.t FROM h a, h b",
        "UPDATE h SET t = repeat(t, 200000)",
        "SELECT id FROM h WHERE t IN (SELECT a.t || b.t FROM h a, h b)",
        "SELECT count(*) FROM h WHERE t LIKE '%a%b%c%d%e%f%g%h%i%j%k%l%m%n%'",
        "SELECT count(*) FROM h a, h b WHERE a.t LIKE '%' || b.t || '%'",
    ]:
        done: list = []
        with PeakRss(srv) as rss:
            th = threading.Thread(
                target=lambda d=done, conn=c, sql=q: d.append(run_sql(conn, sql)), daemon=True
            )
            th.start()
            th.join(120)  # 24x the statement timeout: only a hang gets here
        res = done[0] if done else ("hung",)
        kinds[res[0] if res[0] != "err" else res[1]] = (
            kinds.get(res[0] if res[0] != "err" else res[1], 0) + 1
        )
        if not done or not srv.alive() or rss.peak - base > 400:
            bad.append(f"{q[:60]}: {res[:2]} alive={srv.alive()} rss +{rss.peak - base:.0f} MiB")
            if not srv.alive():
                srv.start()
            c = srv.connect()
    assert not bad, "; ".join(bad)
    return "outcomes " + ", ".join(f"{k}={n}" for k, n in sorted(kinds.items()))


# --- crash atomicity ---------------------------------------------------------------------------


def _ddl_crash(op: str, attempts: int = 12, indexes: int = 12):
    rnd = random.Random(SEED)
    srv = Server()
    cols = ", ".join(f"c{i} int" for i in range(indexes))
    outcomes: dict[str, int] = {}
    for n in range(attempts):
        t = f"t{n}"
        c = srv.connect()
        c.execute(f"CREATE TABLE {t} (id int PRIMARY KEY, {cols})")
        c.execute(f"INSERT INTO {t} VALUES (1, {', '.join(['1'] * indexes)})")
        for i in range(indexes):
            c.execute(f"CREATE UNIQUE INDEX {t}_u{i} ON {t} USING ORDERED (c{i} ASC)")

        def index_count(conn=c, table=t):
            return conn.execute(
                "SELECT count(*) FROM pg_indexes WHERE tablename = %s", (table,)
            ).fetchone()[0]

        wait_until(lambda: index_count() == indexes + 1, 60, f"{t}'s indexes")
        acked: list = []

        def ddl(conn=c, table=t, acked=acked) -> None:
            try:
                conn.execute(f"DROP TABLE {table}" if op == "drop" else f"TRUNCATE {table}")
                acked.append(True)
            except psycopg.Error:
                pass

        th = threading.Thread(target=ddl, daemon=True)
        th.start()
        time.sleep(rnd.uniform(0.0, 0.004))
        srv.kill9()
        th.join()
        srv.start()
        v = srv.connect()
        try:
            rows = v.execute(f"SELECT count(*) FROM {t}").fetchone()[0]
            # An index build may still be finishing after restart: wait for it, bounded.
            try:
                wait_until(
                    lambda conn=v: index_count(conn) == indexes + 1, 30, "indexes after restart"
                )
            except AssertionError:
                pass
            k = index_count(v) - 1
            state = f"exists rows={rows} indexes={k}/{indexes}"
            whole = k == indexes and (rows == 1 or (op == "truncate" and rows == 0))
            if op == "drop" and acked:
                whole = False
            if whole and k:  # every rebuilt unique index still enforces
                dup = run_sql(v, f"INSERT INTO {t} VALUES (2, {', '.join(['1'] * indexes)})")
                whole = rows == 0 or dup[0] == "err"
        except psycopg.Error:
            state, whole = "gone", op == "drop"
        key = ("acked " if acked else "unacked ") + state
        outcomes[key] = outcomes.get(key, 0) + 1
        assert whole, f"attempt {n}: torn {op.upper()}: {key}"
        v.close()
    return "; ".join(f"{cnt}x {k}" for k, cnt in sorted(outcomes.items()))


def ddl_crash_drop():
    """SIGKILL during DROP TABLE of a table with many unique indexes leaves it whole or gone."""
    return _ddl_crash("drop")


def ddl_crash_truncate():
    """SIGKILL during TRUNCATE leaves the table whole or empty, with every unique index."""
    return _ddl_crash("truncate")


def unique_index_backfill():
    """A UNIQUE index built over existing rows rejects their duplicates (also after restart)."""
    srv = Server()
    bad, n = [], 0
    for prefill in (1, 3, 500):
        for storage in ("row", "column"):
            for using in ("USING ORDERED ", ""):
                for restart in (False, True):
                    n += 1
                    c = srv.connect()
                    t = f"u{n}"
                    c.execute(
                        f"CREATE TABLE {t} (id int PRIMARY KEY, u int) WITH (storage = '{storage}')"
                    )
                    c.execute(f"INSERT INTO {t} SELECT g, g FROM generate_series(1, {prefill}) g")
                    c.execute(f"CREATE UNIQUE INDEX {t}_u ON {t} {using}(u)")
                    if restart:
                        srv.kill9()
                        srv.start()
                        c = srv.connect()
                    run_sql(c, f"INSERT INTO {t} VALUES (1001, 1)")
                    run_sql(c, f"INSERT INTO {t} VALUES (1002, 1)")
                    if prefill > 1:
                        run_sql(c, f"UPDATE {t} SET u = 1 WHERE id = {prefill}")
                    dups = c.execute(
                        f"SELECT u, count(*) FROM {t} GROUP BY u HAVING count(*) > 1"
                    ).fetchall()
                    if dups:
                        bad.append(
                            f"{storage} {using or 'default'} prefill={prefill} restart={restart}: {dups}"
                        )
    assert not bad, "; ".join(bad)
    return f"{n} variants, no duplicate accepted"


def truncate_beside_insert():
    """An insert acknowledged while another transaction archives and purges the table survives."""
    srv = Server()
    out = []
    for purge in ("TRUNCATE tl", "DELETE FROM tl"):
        a = srv.connect()
        for s in (
            "DROP TABLE IF EXISTS tl",
            "DROP TABLE IF EXISTS tl_archive",
            "CREATE TABLE tl (id int PRIMARY KEY, v text)",
            "CREATE TABLE tl_archive (id int PRIMARY KEY, v text)",
            "INSERT INTO tl VALUES (1, 'old')",
        ):
            a.execute(s)
        t = srv.connect()
        t.execute("BEGIN")
        t.execute("INSERT INTO tl_archive SELECT * FROM tl")
        t.execute(purge)
        res: dict = {}

        def insert(res=res) -> None:
            with srv.connect() as b:
                res["insert"] = run_sql(b, "INSERT INTO tl VALUES (2, 'new')")[0]

        th = threading.Thread(target=insert, daemon=True)
        th.start()
        th.join(1)  # PostgreSQL blocks the insert until the purge commits; rizzdb may not
        committed = run_sql(t, "COMMIT")[0] == "ok"
        th.join(60)
        assert "insert" in res, f"{purge}: the other insert never finished"
        live = {r[0] for r in a.execute("SELECT id FROM tl").fetchall()}
        archived = {r[0] for r in a.execute("SELECT id FROM tl_archive").fetchall()}
        if res["insert"] == "ok":
            assert 2 in live | archived, (
                f"{purge}: acknowledged row 2 lost (tl={live}, archive={archived})"
            )
        if committed:
            assert 1 in archived and 1 not in live, (
                f"{purge}: committed archive wrong: tl={live} archive={archived}"
            )
        else:
            assert 1 in live and not archived, (
                f"{purge}: rolled back archive wrong: tl={live} archive={archived}"
            )
        out.append(
            f"{purge}: insert {res['insert']}, archive {'committed' if committed else 'aborted'}"
        )
    return "; ".join(out)


# --- storage faults ----------------------------------------------------------------------------

DIGEST_QUERIES = [
    "SELECT count(*), sum(v), min(id), max(id) FROM k",
    "SELECT id, v, s, d FROM k ORDER BY id",
    "SELECT id FROM k WHERE v BETWEEN 100 AND 200 ORDER BY v, id",
    "SELECT count(*) FROM k WHERE fts_match('word7')",
    "SELECT c, count(*) FROM k GROUP BY c ORDER BY c",
    "SELECT id FROM k WHERE c = 3 ORDER BY id",
]


def _digest(srv: Server) -> str:
    h = hashlib.sha256()
    with srv.connect() as c:
        for q in DIGEST_QUERIES:
            h.update(repr(c.execute(q).fetchall()).encode())
    return h.hexdigest()


def _bitflip(storage: str):
    rnd = random.Random(SEED)
    base = Path(tempfile.mkdtemp(prefix="rizz-blackbox-flip-"))
    _CLEANUP.append(lambda: shutil.rmtree(base, ignore_errors=True))
    src = base / "src"
    src.mkdir()
    srv = Server("--allow-maintenance", data_dir=src)
    c = srv.connect()
    c.execute(
        f"CREATE TABLE k (id int PRIMARY KEY, v int, s text, d numeric(10,2), c int NOT NULL) "
        f"WITH (storage = '{storage}')"
    )
    c.execute("CREATE INDEX k_v ON k USING ORDERED (v ASC)")
    c.execute("CREATE INDEX k_c ON k USING BITMAP (c)")
    c.execute("CREATE INDEX k_fts ON k USING FULLTEXT (s)")
    for lo in range(0, 6000, 500):
        c.execute(
            "INSERT INTO k VALUES "
            + ", ".join(
                f"({i}, {rnd.randint(0, 999)}, 'text word{i % 13} item{i}', {i}.25, {i % 5})"
                for i in range(lo, lo + 500)
            )
        )
    c.execute("CHECKPOINT")
    for i in range(6000, 6200):  # leave a WAL tail after the checkpoint
        c.execute(f"INSERT INTO k VALUES ({i}, {i % 999}, 'tail word{i % 13}', 1.00, {i % 5})")
    want = _digest(srv)
    c.close()
    srv.kill9()
    files = sorted(p for p in src.rglob("*") if p.is_file() and p.stat().st_size > 0)
    tally: dict[str, int] = {}
    per_kind: dict[str, int] = {}
    silent = []
    for f in files:
        kind = f.suffix or f.name.split("-")[0]
        per_kind[kind] = per_kind.get(kind, 0) + 1
        if per_kind[kind] > 3:
            continue
        for frac in (0.02, 0.5, 0.97):
            work = base / "work"
            shutil.rmtree(work, ignore_errors=True)
            shutil.copytree(src, work)
            target = work / f.relative_to(src)
            b = bytearray(target.read_bytes())
            pos = min(len(b) - 1, int(len(b) * frac))
            b[pos] ^= 0x40
            target.write_bytes(b)
            try:
                r2 = Server("--allow-maintenance", data_dir=work)
            except (RuntimeError, AssertionError):
                outcome = "refused to start"
            else:
                try:
                    outcome = "same results" if _digest(r2) == want else "DIFFERENT RESULTS"
                except psycopg.Error:
                    outcome = "query error" if r2.alive() else "PROCESS DIED"
                r2.kill9()
            tally[outcome] = tally.get(outcome, 0) + 1
            if outcome in ("DIFFERENT RESULTS", "PROCESS DIED"):
                silent.append(f"{f.relative_to(src)}@{pos}: {outcome}")
    assert not silent, "; ".join(silent[:8])
    return f"{len(files)} files: " + ", ".join(f"{k} {n}" for k, n in sorted(tally.items()))


def bitflip_row():
    """One flipped byte in any file of a row-store directory: refuse or error, never other data."""
    return _bitflip("row")


def bitflip_column():
    """The same for a column-store directory."""
    return _bitflip("column")


def _privileged() -> list[str]:
    if os.geteuid() == 0:
        return []
    if (
        shutil.which("sudo")
        and subprocess.run(["sudo", "-n", "true"], capture_output=True, check=False).returncode == 0
    ):
        return ["sudo", "-n"]
    raise Skip("needs root or passwordless sudo to mount a tmpfs")


def enospc():
    """With the disk full, no acknowledged row is lost and the server recovers once space frees."""
    priv = _privileged()
    mnt = Path(tempfile.mkdtemp(prefix="rizz-blackbox-enospc-"))
    opts = f"size=48m,uid={os.getuid()},gid={os.getgid()}"
    subprocess.run([*priv, "mount", "-t", "tmpfs", "-o", opts, "tmpfs", str(mnt)], check=True)
    try:
        (mnt / "filler").write_bytes(b"\0" * (16 << 20))
        data = mnt / "data"
        data.mkdir()
        srv = Server("--allow-maintenance", data_dir=data)
        c = srv.connect()
        c.execute("CREATE TABLE big (id int PRIMARY KEY, pad text NOT NULL)")
        c.execute("CREATE INDEX big_fts ON big USING FULLTEXT (pad)")
        rnd, acked, first_err, first_err_at = random.Random(SEED), [], None, None
        for i in range(40000):
            pad = "".join(rnd.choice("abcdefghij ") for _ in range(3000)) + f" marker{i}"
            try:
                c.execute("INSERT INTO big VALUES (%s, %s)", (i, pad))
                acked.append(i)
            except psycopg.Error:
                if first_err is None:
                    first_err = i
                    first_err_at = time.monotonic()
                if (
                    c.closed
                    or not srv.alive()
                    or i > first_err + 30
                    or time.monotonic() - first_err_at >= 5.0
                ):
                    break
        assert first_err is not None, "the file system never filled"
        srv.kill9()
        (mnt / "filler").unlink()
        srv.start()
        c = srv.connect()
        ids = {r[0] for r in c.execute("SELECT id FROM big").fetchall()}
        lost = [i for i in acked if i not in ids]
        assert not lost, f"{len(lost)} acknowledged rows lost, first {lost[:5]}"
        fts = c.execute("SELECT count(*) FROM big WHERE fts_match('marker5')").fetchone()[0]
        assert fts == (1 if 5 in ids else 0), f"full-text index disagrees: marker5 matches {fts}"
        c.execute("INSERT INTO big VALUES (-1, 'after restart')")
        srv.kill9()
        return f"{len(acked)} rows acknowledged before the disk filled, all present after restart"
    finally:
        subprocess.run([*priv, "umount", "-l", str(mnt)], check=False)
        shutil.rmtree(mnt, ignore_errors=True)


def _snapshot_tree(root: Path) -> dict[str, tuple[str, int]]:
    out: dict[str, tuple[str, int]] = {}
    for p in sorted(root.iterdir()):
        if p.is_file():
            digest = hashlib.sha256(p.read_bytes()).hexdigest()
            out[p.name] = (digest, p.stat().st_mtime_ns)
    return out


def _populate_verify_db(srv: Server) -> None:
    c = srv.connect()
    c.execute(
        "CREATE TABLE v_docs (id INT PRIMARY KEY, cat TEXT NOT NULL, body TEXT NOT NULL, meta JSONB NOT NULL)"
    )
    c.execute("CREATE INDEX v_docs_cat_ord ON v_docs (cat)")
    c.execute("CREATE INDEX v_docs_cat_bm ON v_docs USING BITMAP (cat)")
    c.execute("CREATE INDEX v_docs_meta_jb ON v_docs USING BITMAP (meta)")
    c.execute("CREATE INDEX v_docs_ft ON v_docs USING FULLTEXT (body, meta)")
    blob_pad = "x" * 4500
    c.execute(
        "INSERT INTO v_docs VALUES "
        '(1, \'alpha\', %s, \'{"n": 2, "panel": "oled"}\'), '
        '(2, \'beta\', \'Wi-Fi 7 plain laptop\', \'{"n": "2", "port": "USB-C"}\')',
        (f"oled Wi-Fi {blob_pad}",),
    )
    c.execute("CHECKPOINT")
    # Leave an uncheckpointed WAL commit (including an out-of-row `.blb` payload).
    c.execute(
        'INSERT INTO v_docs VALUES (3, \'gamma\', %s, \'{"n": 3, "note": "oled"}\')',
        (f"USB-C tail {blob_pad}",),
    )
    c.close()


def verify_readonly() -> str:
    """`rizzdb-server verify` succeeds on a `chmod -R a-w` snapshot without mutating any file."""
    srv = Server("--allow-maintenance")
    _populate_verify_db(srv)
    srv.kill9()

    before = _snapshot_tree(srv.data_dir)
    files = [p for p in srv.data_dir.iterdir() if p.is_file()]
    try:
        for p in files:
            os.chmod(p, 0o444)
        os.chmod(srv.data_dir, 0o555)

        proc = subprocess.run(
            [str(SERVER_BIN), "verify", "--data", str(srv.data_dir), "--json"],
            capture_output=True,
            text=True,
            timeout=60,
            check=False,
        )
        assert proc.returncode == 0, f"verify exited {proc.returncode}: {proc.stdout} {proc.stderr}"
        report = json.loads(proc.stdout)
        assert report.get("ok") is True, f"verify not ok: {report}"
        assert report.get("findings") == [], f"unexpected findings: {report}"
        rec = report.get("recovery") or {}
        assert rec.get("replayed", 0) >= 1, f"expected uncheckpointed WAL replay preview: {report}"
        assert rec.get("torn_tail") is False, f"unexpected torn_tail: {report}"
        assert rec.get("discarded_tail_bytes") == 0, f"unexpected discarded_tail_bytes: {report}"

        after = _snapshot_tree(srv.data_dir)
        assert before == after, "offline verify mutated files or mtimes on chmod a-w directory"
        return (
            f"verified {len(files)} read-only files (replayed={rec.get('replayed')}) byte-identical"
        )
    finally:
        os.chmod(srv.data_dir, 0o755)
        for p in srv.data_dir.iterdir():
            if p.is_file():
                os.chmod(p, 0o644)


def verify_corruption_matrix() -> str:
    """`rizzdb-server verify` detects manifest, WAL, `.run`, `.seg`, and `.blb` corruption read-only."""
    srv = Server("--allow-maintenance")
    _populate_verify_db(srv)
    srv.kill9()

    cases: list[tuple[str, str]] = []
    manifest = next(
        (p.name for p in sorted(srv.data_dir.iterdir()) if p.name.startswith("MANIFEST-")), None
    )
    wal = sorted(
        p.name
        for p in srv.data_dir.iterdir()
        if p.name.startswith("wal-") and p.name.endswith(".log")
    )
    run_f = next((p.name for p in sorted(srv.data_dir.iterdir()) if p.name.endswith(".run")), None)
    seg_f = next((p.name for p in sorted(srv.data_dir.iterdir()) if p.name.endswith(".seg")), None)
    blb_f = next((p.name for p in sorted(srv.data_dir.iterdir()) if p.name.endswith(".blb")), None)

    assert manifest and wal and run_f and seg_f and blb_f, (
        f"missing expected files for corruption matrix: "
        f"manifest={manifest} wal={wal} run={run_f} seg={seg_f} blb={blb_f}"
    )

    targets = [
        ("manifest_flip", manifest, "flip_mid"),
        ("wal_flip_last", wal[-1], "flip_tail"),
        ("wal_truncate_mid", wal[-1], "truncate_tail"),
        ("run_flip", run_f, "flip_mid"),
        ("seg_flip", seg_f, "flip_mid"),
        ("blb_flip", blb_f, "flip_mid"),
    ]

    for label, fname, mode in targets:
        clone = Path(tempfile.mkdtemp(prefix=f"rizz-vcorrupt-{label}-"))
        try:
            shutil.copytree(srv.data_dir, clone, dirs_exist_ok=True)
            target = clone / fname
            data = bytearray(target.read_bytes())
            assert len(data) > 16, f"{label}: file {fname} unexpectedly short ({len(data)}B)"
            if mode == "flip_mid":
                data[len(data) // 2] ^= 0x01
            elif mode == "flip_tail":
                last_nz = max((i for i, b in enumerate(data) if b != 0), default=len(data) - 1)
                data[max(0, last_nz - 4)] ^= 0x01
            elif mode == "truncate_tail":
                last_nz = max((i for i, b in enumerate(data) if b != 0), default=len(data) - 1)
                data = data[: max(16, last_nz - 8)]
            target.write_bytes(data)

            before = _snapshot_tree(clone)
            proc = subprocess.run(
                [str(SERVER_BIN), "verify", "--data", str(clone), "--json"],
                capture_output=True,
                text=True,
                timeout=60,
                check=False,
            )
            assert proc.returncode != 0, f"{label}: verify falsely returned 0: {proc.stdout}"
            report = json.loads(proc.stdout)
            assert report.get("ok") is False, f"{label}: report.ok was not false: {report}"
            assert report.get("findings"), f"{label}: report.findings was empty: {report}"
            after = _snapshot_tree(clone)
            assert before == after, f"{label}: offline verify mutated disk on damaged snapshot"
            cases.append((label, str(len(report["findings"]))))
        finally:
            shutil.rmtree(clone, ignore_errors=True)

    return "caught " + ", ".join(f"{lbl}({n})" for lbl, n in cases)


SCENARIOS = {
    "accept-emfile": accept_emfile,
    "copy-unterminated-row": copy_unterminated_row,
    "copy-failure-leaves-no-rows": copy_failure_leaves_no_rows,
    "bounded-statements": bounded_statements,
    "ddl-crash-drop": ddl_crash_drop,
    "ddl-crash-truncate": ddl_crash_truncate,
    "unique-index-backfill": unique_index_backfill,
    "truncate-beside-insert": truncate_beside_insert,
    "bitflip-row": bitflip_row,
    "bitflip-column": bitflip_column,
    "enospc": enospc,
    "verify-readonly": verify_readonly,
    "verify-corruption-matrix": verify_corruption_matrix,
}


def cleanup() -> None:
    while _CLEANUP:
        try:
            _CLEANUP.pop()()
        except Exception as e:  # noqa: BLE001 - best-effort teardown
            print(f"cleanup: {e}", file=sys.stderr)


def select(only: str | None) -> list[str]:
    if not only:
        return list(SCENARIOS)
    names = [n.strip() for n in only.split(",") if n.strip()]
    unknown = [n for n in names if n not in SCENARIOS]
    if unknown:
        raise SystemExit(f"unknown scenario(s): {', '.join(unknown)} (see --list)")
    return names


def main(argv: list[str]) -> int:
    global SERVER_BIN, SEED
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--server-bin", type=Path, default=SERVER_BIN)
    ap.add_argument("--only", help="comma-separated scenario names")
    ap.add_argument("--seed", type=int, default=1)
    ap.add_argument("--list", action="store_true", help="list the scenarios and exit")
    a = ap.parse_args(argv)
    if a.list:
        for name, fn in SCENARIOS.items():
            print(f"{name:28} {fn.__doc__.strip()}")
        return 0
    if psycopg is None:
        raise SystemExit("needs psycopg 3: python3 -m pip install 'psycopg[binary]>=3.2'")
    SERVER_BIN, SEED = a.server_bin.resolve(), a.seed
    if not SERVER_BIN.is_file():
        raise SystemExit(f"no server binary at {SERVER_BIN} (cargo build -p rizzdb-server)")
    failed = []
    for name in select(a.only):
        t0 = time.monotonic()
        try:
            detail, verdict = SCENARIOS[name](), "PASS"
        except Skip as e:
            detail, verdict = str(e), "SKIPPED"
        except Exception as e:  # noqa: BLE001 - report every scenario
            detail, verdict = f"{type(e).__name__}: {e}", "FAIL"
            failed.append(name)
        finally:
            cleanup()
        print(f"{verdict:7} {name:28} {time.monotonic() - t0:6.1f}s  {detail}", flush=True)
    for name in failed:
        print(
            f"rerun: scripts/verify-blackbox.py --server-bin {a.server_bin} --only {name} --seed {a.seed}"
        )
    print(f"{len(failed)} failed" if failed else "all passed")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
