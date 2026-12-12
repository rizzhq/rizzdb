"""Shared helpers for the 2026-12-12 independent review probes.

Starts a throwaway `rizzdb-server` (release build) and, optionally, a throwaway
PostgreSQL instance, both on free loopback ports with data under a temp dir.
Everything spawned here is killed and removed on exit.
"""

from __future__ import annotations

import atexit
import os
import pwd
import shutil
import signal
import socket
import subprocess
import tempfile
import time
from pathlib import Path

import psycopg

ROOT = Path(__file__).resolve().parents[3]
SERVER_BIN = Path(os.environ.get("RIZZDB_SERVER_BIN", ROOT / "target/release/rizzdb-server"))
_CLEANUP: list = []


def _run_cleanup() -> None:
    while _CLEANUP:
        fn = _CLEANUP.pop()
        try:
            fn()
        except Exception:  # noqa: BLE001 - best-effort teardown
            pass


atexit.register(_run_cleanup)


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def wait_port(port: int, timeout: float = 30.0, proc: subprocess.Popen | None = None) -> None:
    deadline = time.time() + timeout
    while time.time() < deadline:
        if proc is not None and proc.poll() is not None:
            raise RuntimeError(f"server exited with status {proc.returncode} before listening")
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.2):
                return
        except OSError:
            time.sleep(0.05)
    raise RuntimeError(f"port {port} did not open")


class Rizz:
    """A rizzdb-server process on a private data directory."""

    def __init__(self, *extra: str, data_dir: Path | None = None, storage: str | None = None):
        self.owned = data_dir is None
        self.data_dir = data_dir or Path(tempfile.mkdtemp(prefix="rizz-review-"))
        self.extra = list(extra)
        if storage:
            self.extra += ["--storage", storage]
        self.proc: subprocess.Popen | None = None
        self.port = 0
        _CLEANUP.append(self.destroy)
        self.start()

    def start(self) -> None:
        self.port = free_port()
        self.log = open(self.data_dir.parent / (self.data_dir.name + ".log"), "ab")
        self.proc = subprocess.Popen(
            [str(SERVER_BIN), "--data", str(self.data_dir), "--listen", f"127.0.0.1:{self.port}", *self.extra],
            stdout=self.log,
            stderr=subprocess.STDOUT,
        )
        wait_port(self.port, proc=self.proc)

    def kill9(self) -> None:
        if self.proc and self.proc.poll() is None:
            self.proc.send_signal(signal.SIGKILL)
            self.proc.wait()

    def alive(self) -> bool:
        return self.proc is not None and self.proc.poll() is None

    def rss_mb(self) -> float:
        with open(f"/proc/{self.proc.pid}/status") as f:
            for line in f:
                if line.startswith("VmRSS:"):
                    return int(line.split()[1]) / 1024
        return 0.0

    def restart(self) -> None:
        self.kill9()
        self.start()

    def connect(self, autocommit: bool = True, **kw) -> psycopg.Connection:
        return psycopg.connect(
            host="127.0.0.1", port=self.port, user="postgres", dbname="postgres", autocommit=autocommit, **kw
        )

    def log_tail(self, n: int = 20) -> str:
        self.log.flush()
        path = self.data_dir.parent / (self.data_dir.name + ".log")
        return "\n".join(path.read_text(errors="replace").splitlines()[-n:])

    def destroy(self) -> None:
        self.kill9()
        if self.owned:
            shutil.rmtree(self.data_dir, ignore_errors=True)
            try:
                os.unlink(self.data_dir.parent / (self.data_dir.name + ".log"))
            except OSError:
                pass


class Postgres:
    """A throwaway PostgreSQL reference instance (trust auth, loopback only)."""

    def __init__(self) -> None:
        bins = sorted(Path("/usr/lib/postgresql").glob("*/bin"))
        if not bins:
            raise RuntimeError("no PostgreSQL binaries under /usr/lib/postgresql")
        self.bin = bins[-1]
        self.dir = Path(tempfile.mkdtemp(prefix="pg-review-"))
        self.port = free_port()
        self.as_user: list[str] = []
        if os.getuid() == 0:
            user = "postgres" if _has_user("postgres") else "nobody"
            shutil.chown(self.dir, user)
            self.as_user = ["runuser", "-u", user, "--"]
        _CLEANUP.append(self.destroy)
        subprocess.run(
            [*self.as_user, str(self.bin / "initdb"), "-D", str(self.dir / "d"), "-U", "postgres", "-A", "trust"],
            check=True,
            capture_output=True,
        )
        self.proc = subprocess.Popen(
            [
                *self.as_user,
                str(self.bin / "postgres"),
                "-D",
                str(self.dir / "d"),
                "-p",
                str(self.port),
                "-c",
                "listen_addresses=127.0.0.1",
                "-c",
                f"unix_socket_directories={self.dir}",
                "-c",
                "fsync=off",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        wait_port(self.port)
        time.sleep(0.3)

    def connect(self, autocommit: bool = True, **kw) -> psycopg.Connection:
        return psycopg.connect(
            host="127.0.0.1", port=self.port, user="postgres", dbname="postgres", autocommit=autocommit, **kw
        )

    def destroy(self) -> None:
        if self.proc.poll() is None:
            self.proc.send_signal(signal.SIGINT)
            try:
                self.proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                self.proc.kill()
        shutil.rmtree(self.dir, ignore_errors=True)


def _has_user(name: str) -> bool:
    try:
        pwd.getpwnam(name)
        return True
    except KeyError:
        return False


def run_sql(conn: psycopg.Connection, sql: str):
    """Execute one statement; return ('ok', rows) or ('err', sqlstate, message)."""
    try:
        cur = conn.execute(sql)
        rows = cur.fetchall() if cur.description else cur.rowcount
        return ("ok", rows)
    except psycopg.Error as e:
        if not conn.autocommit:
            conn.rollback()
        return ("err", e.sqlstate, str(e).splitlines()[0])
