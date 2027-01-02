"""Shared server, PostgreSQL, socket, and binary-discovery helpers for verification scripts."""

from __future__ import annotations

import os
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
from collections.abc import Mapping
from pathlib import Path
from typing import Any, Self

ROOT = Path(__file__).resolve().parents[2]


def free_port() -> int:
    """Bind an ephemeral loopback port and return its port number."""
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def port_open(port: int, host: str = "127.0.0.1", timeout_s: float = 0.2) -> bool:
    """Return True if a TCP listener accepts a connection on `(host, port)`."""
    try:
        with socket.create_connection((host, port), timeout=timeout_s):
            return True
    except OSError:
        return False


def wait_port(
    host: str,
    port: int,
    timeout_s: float = 15.0,
    *,
    label: str = "server",
    proc: subprocess.Popen[Any] | None = None,
    poll_s: float = 0.05,
) -> None:
    """Poll `(host, port)` until it accepts TCP connections, raising on timeout or early exit."""
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        if proc is not None:
            rc = proc.poll()
            if rc is not None:
                raise RuntimeError(f"{label} exited prematurely with status {rc}")
        if port_open(port, host=host, timeout_s=min(0.2, max(0.05, poll_s * 4))):
            return
        time.sleep(poll_s)
    raise RuntimeError(f"{label} did not listen on {host}:{port} within {timeout_s}s")


def find_pg_bin(explicit: Path | None = None) -> Path:
    """Locate a directory containing both `initdb` and `postgres`."""
    if explicit is not None:
        if (explicit / "postgres").is_file() and (explicit / "initdb").is_file():
            return explicit
        raise RuntimeError(f"--pg-bin {explicit} does not contain initdb and postgres")
    pg_root = Path("/usr/lib/postgresql")
    if pg_root.is_dir():

        def _major_key(p: Path) -> tuple[int, str]:
            name = p.parent.name
            return (int(name) if name.isdigit() else -1, name)

        for candidate in sorted(pg_root.glob("*/bin"), key=_major_key, reverse=True):
            if (candidate / "postgres").is_file() and (candidate / "initdb").is_file():
                return candidate
    for bin_name in ("postgres", "initdb"):
        if shutil.which(bin_name) is None:
            raise RuntimeError(
                "Could not find PostgreSQL binaries (`initdb`, `postgres`) under "
                "/usr/lib/postgresql/*/bin or PATH"
            )
    pg_path = Path(shutil.which("postgres") or "").resolve().parent
    if (pg_path / "initdb").is_file():
        return pg_path
    raise RuntimeError("`initdb` and `postgres` were not found in the same directory")


def default_server_bin(root: Path = ROOT) -> Path:
    """Return an existing debug or release `rizzdb-server` path (defaulting to debug)."""
    for rel in ("target/debug/rizzdb-server", "target/release/rizzdb-server"):
        p = root / rel
        if p.is_file():
            return p
    return root / "target/debug/rizzdb-server"


def build_debug_server(root: Path = ROOT, *, caller: str = "harness") -> Path | None:
    """Build debug `rizzdb-server` so local runs never test a stale binary."""
    cmd = ["cargo", "build", "-p", "rizzdb-server", "--bin", "rizzdb-server"]
    print(f"{caller}: building rizzdb-server: {' '.join(cmd)}", file=sys.stderr)
    res = subprocess.run(cmd, cwd=root, check=False)
    if res.returncode != 0:
        print(f"{caller}: rizzdb-server build failed", file=sys.stderr)
        return None
    return root / "target" / "debug" / "rizzdb-server"


class LivePostgres:
    """Isolated temporary PostgreSQL instance shut down rapidly with SIGINT."""

    def __init__(self, pg_bin: Path, *, prefix: str = "rizzdb-pg-") -> None:
        self.pg_bin = pg_bin
        self.prefix = prefix
        self._tmp: tempfile.TemporaryDirectory[str] | None = None
        self._proc: subprocess.Popen[str] | None = None
        self._stderr_f: Any = None
        self.port: int = 0

    def __enter__(self) -> Self:
        self._tmp = tempfile.TemporaryDirectory(prefix=self.prefix)
        root = Path(self._tmp.name)
        data_dir = root / "data"
        sock_dir = root / "sock"
        sock_dir.mkdir()
        self.port = free_port()
        subprocess.run(
            [
                str(self.pg_bin / "initdb"),
                "-D",
                str(data_dir),
                "-U",
                "postgres",
                "-A",
                "trust",
                "--encoding=UTF8",
                "--locale=C",
                "--no-sync",
            ],
            check=True,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            text=True,
        )
        self._stderr_f = (root / "stderr.log").open("w", encoding="utf-8")
        self._proc = subprocess.Popen(
            [
                str(self.pg_bin / "postgres"),
                "-D",
                str(data_dir),
                "-h",
                "127.0.0.1",
                "-p",
                str(self.port),
                "-k",
                str(sock_dir),
                "-F",
                "-c",
                "synchronous_commit=off",
                "-c",
                "full_page_writes=off",
                "-c",
                "log_min_messages=ERROR",
            ],
            stdout=subprocess.DEVNULL,
            stderr=self._stderr_f,
            text=True,
        )
        wait_port("127.0.0.1", self.port, label="PostgreSQL", proc=self._proc)
        return self

    def dsn(self) -> str:
        return f"host=127.0.0.1 port={self.port} user=postgres dbname=postgres"

    def __exit__(self, *_exc: object) -> None:
        if self._proc is not None:
            self._proc.send_signal(signal.SIGINT)
            try:
                self._proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                self._proc.kill()
                self._proc.wait(timeout=5)
        if self._stderr_f is not None:
            self._stderr_f.close()
        if self._tmp is not None:
            self._tmp.cleanup()


class LiveServer:
    """Isolated temporary `rizzdb-server` instance on a free loopback port."""

    def __init__(
        self,
        server_bin: Path,
        *,
        extra_args: tuple[str, ...] = (),
        env: Mapping[str, str] | None = None,
        prefix: str = "rizzdb-srv-",
        timeout_s: float = 15.0,
    ) -> None:
        self.server_bin = server_bin
        self.extra_args = extra_args
        self.env = dict(env) if env is not None else None
        self.prefix = prefix
        self.timeout_s = timeout_s
        self._tmp: tempfile.TemporaryDirectory[str] | None = None
        self._proc: subprocess.Popen[str] | None = None
        self._stderr_f: Any = None
        self.port: int = 0
        self.root: Path = Path()

    def __enter__(self) -> Self:
        self._tmp = tempfile.TemporaryDirectory(prefix=self.prefix)
        self.root = Path(self._tmp.name)
        self.port = free_port()
        self._stderr_f = (self.root / "stderr.log").open("w", encoding="utf-8")
        proc_env = {**os.environ, **self.env} if self.env is not None else None
        self._proc = subprocess.Popen(
            [
                str(self.server_bin),
                "--data",
                str(self.root / "db"),
                "--listen",
                f"127.0.0.1:{self.port}",
                *self.extra_args,
            ],
            stdout=subprocess.DEVNULL,
            stderr=self._stderr_f,
            text=True,
            env=proc_env,
        )
        wait_port(
            "127.0.0.1",
            self.port,
            timeout_s=self.timeout_s,
            label="rizzdb-server",
            proc=self._proc,
        )
        return self

    def dsn(self, *, user: str = "rizzdb", dbname: str = "rizzdb") -> str:
        return f"host=127.0.0.1 port={self.port} user={user} dbname={dbname}"

    def is_alive(self) -> bool:
        return self._proc is not None and self._proc.poll() is None

    def stderr_text(self) -> str:
        if self._stderr_f is not None:
            self._stderr_f.flush()
        log = self.root / "stderr.log"
        return log.read_text(encoding="utf-8", errors="replace") if log.is_file() else ""

    def __exit__(self, *_exc: object) -> None:
        if self._proc is not None:
            self._proc.terminate()
            try:
                self._proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self._proc.kill()
                self._proc.wait(timeout=5)
        if self._stderr_f is not None:
            self._stderr_f.close()
        if self._tmp is not None:
            self._tmp.cleanup()
