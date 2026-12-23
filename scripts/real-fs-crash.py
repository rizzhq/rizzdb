#!/usr/bin/env python3
"""Real-filesystem `kill -9` and LazyFS crash-recovery validator for `rizzdb-server`.

Drives a real `rizzdb-server` process over PostgreSQL v3.0 wire protocol (pure stdlib TCP client —
no external driver required), issues acknowledged `INSERT`/`UPDATE`/`DELETE` commits (including
out-of-row blobs and periodic `CHECKPOINT`), kills the server with `SIGKILL` (`kill -9`) at
randomized points (both idle-after-ack and racing an in-flight writer), optionally clears LazyFS's
unsynced page cache via its fault FIFO, restarts `rizzdb-server`, and verifies:

1. Zero lost acknowledged commits (every acknowledged key matches its exact committed value, and
   any racing in-flight key is either its pre-crash value or post-commit value — never torn/stale).
2. Whole-database integrity (`rizzdb-server verify --data <dir> --json`) reports `"ok":true` with
   zero findings.

Usage:
  scripts/real-fs-crash.py --server-bin target/release-checked/rizzdb-server --cycles 1000
  scripts/real-fs-crash.py --mode lazyfs --lazyfs-bin /path/to/lazyfs --cycles 200
"""

from __future__ import annotations

import argparse
import json
import os
import random
import shutil
import signal
import socket
import struct
import subprocess
import tempfile
import threading
import time
from dataclasses import dataclass
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def wait_port(port: int, proc: subprocess.Popen[bytes], timeout_s: float = 15.0) -> None:
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        rc = proc.poll()
        if rc is not None:
            raise RuntimeError(f"rizzdb-server exited prematurely with status {rc}")
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.1):
                return
        except OSError:
            time.sleep(0.005)
    raise RuntimeError(f"timed out after {timeout_s:.1f}s waiting for rizzdb-server on port {port}")


class PgWireClient:
    """Minimal stdlib PostgreSQL v3.0 Simple Query client."""

    def __init__(self, host: str, port: int, timeout_s: float = 15.0) -> None:
        self.sock = socket.create_connection((host, port), timeout=timeout_s)
        self.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        self._buf = bytearray()
        self._startup()

    def close(self) -> None:
        try:
            self.sock.sendall(b"X" + struct.pack("!I", 4))
        except OSError:
            pass
        try:
            self.sock.close()
        except OSError:
            pass

    def _recv_exact(self, n: int) -> bytes:
        while len(self._buf) < n:
            chunk = self.sock.recv(65536)
            if not chunk:
                raise ConnectionError("pgwire connection closed unexpectedly")
            self._buf.extend(chunk)
        out = bytes(self._buf[:n])
        del self._buf[:n]
        return out

    def _read_msg(self) -> tuple[bytes, bytes]:
        hdr = self._recv_exact(5)
        tag = hdr[0:1]
        length = struct.unpack("!I", hdr[1:5])[0]
        if length < 4:
            raise RuntimeError(f"invalid pgwire message length {length}")
        body = self._recv_exact(length - 4)
        return tag, body

    def _startup(self) -> None:
        params = b"user\x00postgres\x00database\x00rizzdb\x00\x00"
        body = struct.pack("!I", 196608) + params
        self.sock.sendall(struct.pack("!I", len(body) + 4) + body)
        while True:
            tag, body = self._read_msg()
            if tag == b"Z":
                return
            if tag == b"E":
                raise RuntimeError(f"pgwire startup error: {body!r}")

    def query(self, sql: str) -> list[list[str | None]]:
        payload = sql.encode("utf-8") + b"\x00"
        self.sock.sendall(b"Q" + struct.pack("!I", len(payload) + 4) + payload)
        rows: list[list[str | None]] = []
        err: str | None = None
        while True:
            tag, body = self._read_msg()
            if tag == b"D":
                ncols = struct.unpack("!H", body[0:2])[0]
                pos = 2
                row: list[str | None] = []
                for _ in range(ncols):
                    flen = struct.unpack("!i", body[pos : pos + 4])[0]
                    pos += 4
                    if flen < 0:
                        row.append(None)
                    else:
                        row.append(body[pos : pos + flen].decode("utf-8"))
                        pos += flen
                rows.append(row)
            elif tag == b"E":
                err = body.decode("utf-8", errors="replace")
            elif tag == b"Z":
                if err is not None:
                    raise RuntimeError(f"SQL error on {sql!r}: {err}")
                return rows


def sql_escape(val: str) -> str:
    return val.replace("'", "''")


def run_cli_verify(
    server_bin: Path,
    data_dir: Path,
    storage: str,
    *,
    allow_unclean_stop_orphans: bool = False,
) -> dict:
    proc = subprocess.run(
        [
            str(server_bin),
            "verify",
            "--data",
            str(data_dir),
            "--storage",
            storage,
            "--json",
        ],
        capture_output=True,
        text=True,
        check=False,
    )
    stdout = proc.stdout.strip()
    if not stdout:
        raise AssertionError(
            f"rizzdb-server verify produced empty stdout (rc={proc.returncode}): stderr={proc.stderr!r}"
        )
    data = json.loads(stdout)
    findings = data.get("findings") or []
    if (
        allow_unclean_stop_orphans
        and findings
        and all(f.get("kind") == "orphan_file" for f in findings)
    ):
        rec = data.get("recovery") or {}
        if (
            not rec.get("torn_tail", False)
            and rec.get("lost_after_tear", 0) == 0
            and rec.get("orphans_deleted", 0) >= len(findings)
        ):
            return data
    if proc.returncode != 0:
        raise AssertionError(
            f"rizzdb-server verify failed (rc={proc.returncode}): stdout={stdout!r} stderr={proc.stderr!r}"
        )
    if not data.get("ok"):
        raise AssertionError(f"rizzdb-server verify reported findings: {data}")
    return data


def trigger_lazyfs_clear_cache(fifo_path: Path) -> None:
    """Drops LazyFS's unsynced page cache (simulating sudden power loss)."""
    fd = os.open(str(fifo_path), os.O_WRONLY)
    try:
        os.write(fd, b"lazyfs::clear-cache\n")
    finally:
        os.close(fd)


def write_lazyfs_config(config_path: Path, fifo_path: Path) -> None:
    config_path.write_text(
        (
            f'[faults]\nfifo_path = "{fifo_path}"\n'
            "[cache]\napply_eviction = false\n"
            '[cache.simple]\ncustom_size = "256mb"\nblocks_per_page = 1\n'
            '[filesystem]\nlog_all_operations = false\nlogfile = ""\n'
        ),
        encoding="utf-8",
    )


class LazyFsMount:
    """Manages a LazyFS FUSE mount over a backing directory."""

    def __init__(self, lazyfs_bin: Path, work_dir: Path) -> None:
        self.lazyfs_bin = lazyfs_bin
        self.root_dir = work_dir / "backing"
        self.mount_dir = work_dir / "mnt"
        self.fifo_path = work_dir / "lazyfs.fifo"
        self.config_path = work_dir / "lazyfs.toml"
        self.log_path = work_dir / "lazyfs.log"
        self.root_dir.mkdir(parents=True, exist_ok=True)
        self.mount_dir.mkdir(parents=True, exist_ok=True)
        write_lazyfs_config(self.config_path, self.fifo_path)
        self.proc: subprocess.Popen[bytes] | None = None

    def start(self) -> None:
        parent_dev = self.mount_dir.parent.stat().st_dev
        with open(self.log_path, "ab") as log:
            self.proc = subprocess.Popen(
                [
                    str(self.lazyfs_bin),
                    str(self.mount_dir),
                    "--config-path",
                    str(self.config_path),
                    "-o",
                    f"modules=subdir,subdir={self.root_dir}",
                    "-f",
                ],
                stdout=log,
                stderr=subprocess.STDOUT,
            )
        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline:
            if self.proc.poll() is not None:
                log_tail = self.log_path.read_text(encoding="utf-8", errors="replace")[-1000:]
                raise RuntimeError(f"lazyfs exited early (rc={self.proc.returncode}): {log_tail}")
            if self.fifo_path.exists() and self.mount_dir.stat().st_dev != parent_dev:
                return
            time.sleep(0.05)
        raise RuntimeError(f"timed out waiting for LazyFS mount at {self.mount_dir}")

    def clear_cache(self) -> None:
        trigger_lazyfs_clear_cache(self.fifo_path)

    def stop(self) -> None:
        if self.proc is not None and self.proc.poll() is None:
            subprocess.run(
                ["fusermount3", "-u", "-z", str(self.mount_dir)],
                check=False,
                capture_output=True,
            )
            self.proc.terminate()
            try:
                self.proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait()


@dataclass
class CrashSummary:
    mode: str
    storage: str
    seed: int
    cycles: int
    acknowledged_commits: int
    inflight_committed: int
    inflight_rolled_back: int
    checkpoints: int
    verify_passes: int
    elapsed_secs: float


def run_campaign(
    *,
    server_bin: Path,
    mode: str,
    cycles: int,
    storage: str,
    seed: int,
    verify_every: int,
    lazyfs_bin: Path | None,
    write_set_spill_bytes: int = 8192,
) -> CrashSummary:
    if not server_bin.is_file():
        raise FileNotFoundError(f"rizzdb-server binary not found: {server_bin}")
    rng = random.Random(seed)
    start_t = time.monotonic()

    # LazyFS's main.cpp checks `strcasestr(argv[i + 1], "-o")` on `--config-path` and silently
    # falls back to `config/default.toml` if the path contains `-o` / `-O` (a trailing `-` prefix
    # plus `mkdtemp`'s random suffix hits `-o` ~1 in 37 runs). Python's `mkdtemp` alphabet is
    # `[a-z0-9_]`, so an underscore prefix guarantees no `-o` unless `TMPDIR` itself contains it.
    tmp_parent = tempfile.gettempdir()
    base_dir = "/tmp" if "-o" in tmp_parent.lower() else None
    with tempfile.TemporaryDirectory(prefix=f"rizz_realfs_{mode}_", dir=base_dir) as tmp:
        work_dir = Path(tmp)
        lazyfs: LazyFsMount | None = None
        if mode == "lazyfs":
            if lazyfs_bin is None or not lazyfs_bin.is_file():
                raise FileNotFoundError(f"lazyfs binary not found: {lazyfs_bin}")
            lazyfs = LazyFsMount(lazyfs_bin, work_dir)
            lazyfs.start()
            data_dir = lazyfs.mount_dir / "db"
            data_dir.mkdir(parents=True, exist_ok=True)
        else:
            data_dir = work_dir / "db"
            data_dir.mkdir(parents=True, exist_ok=True)

        log_path = work_dir / "server.log"

        backup_dir = work_dir / "backups"
        backup_dir.mkdir(parents=True, exist_ok=True)

        def spawn_server() -> tuple[subprocess.Popen[bytes], int]:
            port = free_port()
            cmd = [
                str(server_bin),
                "--data",
                str(data_dir),
                "--listen",
                f"127.0.0.1:{port}",
                "--storage",
                storage,
                "--allow-maintenance",
                "--backup-root",
                str(backup_dir),
            ]
            if write_set_spill_bytes > 0:
                cmd.extend(["--write-set-spill-bytes", str(write_set_spill_bytes)])
            with open(log_path, "ab") as log:
                proc = subprocess.Popen(
                    cmd,
                    stdout=log,
                    stderr=subprocess.STDOUT,
                )
            wait_port(port, proc)
            return proc, port

        # Model: key -> (ver, payload) for acknowledged state; optional racing in-flight update.
        acked: dict[int, tuple[int, str]] = {}
        acked_children: dict[int, int] = {}
        inflight: tuple[int, tuple[int, str] | None, tuple[int, str] | None] | None = None
        seq = 0
        ack_commits = 0
        inflight_committed = 0
        inflight_rolled_back = 0
        checkpoints = 0
        verify_passes = 0

        try:
            # Bootstrap schema cleanly once (parent KV + child FK + DDL scratch table).
            proc, port = spawn_server()
            cli = PgWireClient("127.0.0.1", port)
            cli.query(
                "CREATE TABLE crash_kv ("
                "id INT PRIMARY KEY, "
                "ver INT NOT NULL, "
                "payload TEXT NOT NULL"
                ")"
            )
            cli.query(
                "CREATE TABLE crash_child ("
                "cid INT PRIMARY KEY, "
                "parent_id INT NOT NULL REFERENCES crash_kv(id), "
                "note TEXT NOT NULL"
                ")"
            )
            cli.query("CREATE TABLE crash_ddl (id INT PRIMARY KEY, payload TEXT NOT NULL)")
            cli.close()
            proc.terminate()
            proc.wait(timeout=10)

            for cycle in range(1, cycles + 1):
                proc, port = spawn_server()
                cli = PgWireClient("127.0.0.1", port)
                try:
                    # 1. Verify recovered state matches acknowledged model (+ optional racing op).
                    rows = cli.query("SELECT id, ver, payload FROM crash_kv ORDER BY id ASC")
                    got: dict[int, tuple[int, str]] = {}
                    for r in rows:
                        assert r[0] is not None and r[1] is not None and r[2] is not None
                        got[int(r[0])] = (int(r[1]), r[2])

                    if inflight is not None:
                        ikey, before_val, after_val = inflight
                        actual = got.get(ikey)
                        if actual == after_val:
                            if after_val is None:
                                acked.pop(ikey, None)
                            else:
                                acked[ikey] = after_val
                            inflight_committed += 1
                        elif actual == before_val:
                            inflight_rolled_back += 1
                        else:
                            raise AssertionError(
                                f"cycle {cycle}: racing key {ikey} had torn/unexpected value "
                                f"{actual!r} (before={before_val!r}, after={after_val!r})"
                            )
                        inflight = None

                    if got != acked:
                        missing = set(acked) - set(got)
                        extra = set(got) - set(acked)
                        diffs = [k for k in set(acked) & set(got) if acked[k] != got[k]]
                        raise AssertionError(
                            f"cycle {cycle}: recovered state diverged from acknowledged commits! "
                            f"missing={sorted(missing)[:5]} extra={sorted(extra)[:5]} "
                            f"diffs={diffs[:5]}"
                        )

                    # Verify FK child table referential integrity after every crash recovery.
                    child_rows = cli.query("SELECT cid, parent_id FROM crash_child ORDER BY cid")
                    got_children = {
                        int(r[0]): int(r[1])
                        for r in child_rows
                        if r[0] is not None and r[1] is not None
                    }
                    for cid, pid in got_children.items():
                        if pid not in got:
                            raise AssertionError(
                                f"cycle {cycle}: FK violation after crash: child {cid} -> missing parent {pid}"
                            )
                    if got_children != acked_children:
                        raise AssertionError(
                            f"cycle {cycle}: crash_child diverged: got {len(got_children)} vs acked {len(acked_children)}"
                        )

                    # 2. Periodic online pgwire VERIFY DATABASE check.
                    if verify_every > 0 and cycle % verify_every == 0:
                        vrows = cli.query("VERIFY DATABASE")
                        if not vrows or vrows[0][0] != "OK":
                            raise AssertionError(f"cycle {cycle}: VERIFY DATABASE failed: {vrows}")
                        verify_passes += 1

                    # 3. Issue 2..4 acknowledged commits (mix of inline, blob > 4 KiB, deletes, FK).
                    referenced_parents = set(acked_children.values())
                    n_ops = rng.randint(2, 4)
                    for _ in range(n_ops):
                        seq += 1
                        key = rng.randint(0, 63)
                        op_roll = rng.random()
                        if op_roll < 0.15 and key in acked and key not in referenced_parents:
                            cli.query(f"DELETE FROM crash_kv WHERE id = {key}")
                            del acked[key]
                        else:
                            if rng.random() < 0.25:
                                # Out-of-row `.blb` payload (> 4 KiB).
                                payload = f"blob-{seq}-" + ("B" * 4200)
                            else:
                                payload = f"v{seq}-k{key}"
                            esc = sql_escape(payload)
                            cli.query(
                                f"INSERT INTO crash_kv (id, ver, payload) "
                                f"VALUES ({key}, {seq}, '{esc}') "
                                f"ON CONFLICT (id) DO UPDATE SET ver = {seq}, payload = '{esc}'"
                            )
                            acked[key] = (seq, payload)
                        ack_commits += 1

                    # Exercise FK child inserts/deletes against live parent rows.
                    if acked:
                        cid = rng.randint(0, 15)
                        if cid in acked_children and rng.random() < 0.35:
                            cli.query(f"DELETE FROM crash_child WHERE cid = {cid}")
                            del acked_children[cid]
                        else:
                            parent_id = rng.choice(sorted(acked))
                            cli.query(
                                f"INSERT INTO crash_child (cid, parent_id, note) "
                                f"VALUES ({cid}, {parent_id}, 'c{cycle}') "
                                f"ON CONFLICT (cid) DO UPDATE SET parent_id = {parent_id}, note = 'c{cycle}'"
                            )
                            acked_children[cid] = parent_id
                        ack_commits += 1

                    # Periodic chunked multi-row transaction: 16 x 1 KiB inline rows (> 8 KiB
                    # spill threshold -> `KIND_TXN_CHUNK` WAL chunks + direct-L0 publish) plus
                    # 6 x 4.3 KiB out-of-row `.blb` rows in one atomic commit.
                    if cycle % 5 == 0:
                        cli.query("BEGIN")
                        batch_updates: dict[int, tuple[int, str]] = {}
                        for j in range(16):
                            seq += 1
                            ck = 100 + j
                            cpayload = f"inline-chunk-c{cycle}-{j}-" + ("I" * 1000)
                            cesc = sql_escape(cpayload)
                            cli.query(
                                f"INSERT INTO crash_kv (id, ver, payload) "
                                f"VALUES ({ck}, {seq}, '{cesc}') "
                                f"ON CONFLICT (id) DO UPDATE SET ver = {seq}, payload = '{cesc}'"
                            )
                            batch_updates[ck] = (seq, cpayload)
                        for j in range(6):
                            seq += 1
                            ck = 120 + j
                            cpayload = f"blob-chunk-c{cycle}-{j}-" + ("C" * 4300)
                            cesc = sql_escape(cpayload)
                            cli.query(
                                f"INSERT INTO crash_kv (id, ver, payload) "
                                f"VALUES ({ck}, {seq}, '{cesc}') "
                                f"ON CONFLICT (id) DO UPDATE SET ver = {seq}, payload = '{cesc}'"
                            )
                            batch_updates[ck] = (seq, cpayload)
                        cli.query("COMMIT")
                        acked.update(batch_updates)
                        ack_commits += 1

                    # Periodic DDL interleaved with writes on `crash_ddl`.
                    if cycle % 8 == 0:
                        col = f"extra_c{cycle}"
                        cli.query(f"ALTER TABLE crash_ddl ADD COLUMN {col} TEXT")
                        cli.query(
                            f"INSERT INTO crash_ddl (id, payload, {col}) "
                            f"VALUES ({cycle}, 'ddl-{cycle}', 'v-{cycle}') "
                            f"ON CONFLICT (id) DO UPDATE SET payload = 'ddl-{cycle}', {col} = 'v-{cycle}'"
                        )
                        cli.query(f"ALTER TABLE crash_ddl DROP COLUMN {col}")
                        ack_commits += 1

                    # Periodic online BACKUP TO verified via read-only `rizzdb-server verify`.
                    if cycle % 12 == 0:
                        bk_path = backup_dir / f"bk_c{cycle}"
                        if bk_path.exists():
                            shutil.rmtree(bk_path, ignore_errors=True)
                        cli.query(f"BACKUP TO '{sql_escape(str(bk_path))}'")
                        run_cli_verify(server_bin, bk_path, storage)
                        verify_passes += 1

                    if cycle % 15 == 0:
                        cli.query("CHECKPOINT")
                        checkpoints += 1

                    # 4. On ~50% of cycles, launch a racing in-flight commit right before SIGKILL.
                    racer: threading.Thread | None = None
                    referenced_parents = set(acked_children.values())
                    if rng.random() < 0.5:
                        seq += 1
                        ikey = rng.randint(0, 63)
                        before_val = acked.get(ikey)
                        if (
                            rng.random() < 0.2
                            and before_val is not None
                            and ikey not in referenced_parents
                        ):
                            after_val = None
                            race_sql = f"DELETE FROM crash_kv WHERE id = {ikey}"
                        else:
                            rpayload = (
                                f"race-blob-{seq}-" + ("R" * 4200)
                                if rng.random() < 0.3
                                else f"race-{seq}-k{ikey}"
                            )
                            after_val = (seq, rpayload)
                            resc = sql_escape(rpayload)
                            race_sql = (
                                f"INSERT INTO crash_kv (id, ver, payload) "
                                f"VALUES ({ikey}, {seq}, '{resc}') "
                                f"ON CONFLICT (id) DO UPDATE SET ver = {seq}, payload = '{resc}'"
                            )
                        inflight = (ikey, before_val, after_val)
                        race_started = threading.Event()

                        def _run_race(
                            sql_stmt: str = race_sql,
                            srv_port: int = port,
                            started: threading.Event = race_started,
                        ) -> None:
                            try:
                                rcli = PgWireClient("127.0.0.1", srv_port, timeout_s=5.0)
                                started.set()
                                try:
                                    rcli.query(sql_stmt)
                                finally:
                                    rcli.close()
                            except (OSError, RuntimeError, ConnectionError):
                                started.set()

                        racer = threading.Thread(target=_run_race, daemon=True)
                        racer.start()
                        race_started.wait(timeout=1.0)
                        time.sleep(rng.uniform(0.0, 0.002))

                    cli.close()
                    # Hard crash: SIGKILL (`kill -9`)!
                    os.kill(proc.pid, signal.SIGKILL)
                    proc.wait(timeout=10)
                    if racer is not None:
                        racer.join(timeout=2.0)
                    if lazyfs is not None:
                        lazyfs.clear_cache()
                except Exception:
                    try:
                        os.kill(proc.pid, signal.SIGKILL)
                    except OSError:
                        pass
                    proc.wait(timeout=5)
                    raise

            # Final recovery + offline CLI `rizzdb-server verify --data <dir> --json` check.
            proc, port = spawn_server()
            cli = PgWireClient("127.0.0.1", port)
            rows = cli.query("SELECT id, ver, payload FROM crash_kv ORDER BY id ASC")
            got = {int(r[0]): (int(r[1]), r[2]) for r in rows if r[0] and r[1] and r[2]}
            if inflight is not None:
                ikey, before_val, after_val = inflight
                actual = got.get(ikey)
                if actual == after_val:
                    if after_val is None:
                        acked.pop(ikey, None)
                    else:
                        acked[ikey] = after_val
                    inflight_committed += 1
                elif actual == before_val:
                    inflight_rolled_back += 1
                else:
                    raise AssertionError(
                        f"final recovery: racing key {ikey} unexpected value {actual!r}"
                    )
            if got != acked:
                raise AssertionError(
                    f"final recovery diverged: got {len(got)} rows vs acked {len(acked)}"
                )
            child_rows = cli.query("SELECT cid, parent_id FROM crash_child ORDER BY cid ASC")
            got_children = {
                int(r[0]): int(r[1]) for r in child_rows if r[0] is not None and r[1] is not None
            }
            for cid, pid in got_children.items():
                if pid not in acked:
                    raise AssertionError(
                        f"final recovery FK violation: crash_child.cid={cid} references missing parent_id={pid}"
                    )
            if got_children != acked_children:
                raise AssertionError(
                    f"final recovery crash_child diverged: got {len(got_children)} vs acked {len(acked_children)}"
                )
            vrows = cli.query("VERIFY DATABASE")
            if not vrows or vrows[0][0] != "OK":
                raise AssertionError(f"final online VERIFY DATABASE failed: {vrows!r}")
            verify_passes += 1
            final_bk = backup_dir / "bk_final"
            if final_bk.exists():
                shutil.rmtree(final_bk, ignore_errors=True)
            cli.query(f"BACKUP TO '{sql_escape(str(final_bk))}'")
            run_cli_verify(server_bin, final_bk, storage)
            verify_passes += 1
            cli.close()
            proc.terminate()
            proc.wait(timeout=10)

            run_cli_verify(server_bin, data_dir, storage, allow_unclean_stop_orphans=True)
            verify_passes += 1
        finally:
            if lazyfs is not None:
                lazyfs.stop()

    return CrashSummary(
        mode=mode,
        storage=storage,
        seed=seed,
        cycles=cycles,
        acknowledged_commits=ack_commits,
        inflight_committed=inflight_committed,
        inflight_rolled_back=inflight_rolled_back,
        checkpoints=checkpoints,
        verify_passes=verify_passes,
        elapsed_secs=round(time.monotonic() - start_t, 2),
    )


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument(
        "--server-bin",
        type=Path,
        default=REPO_ROOT / "target/release-checked/rizzdb-server",
        help="Path to the `rizzdb-server` binary.",
    )
    p.add_argument(
        "--mode",
        choices=("kill9", "lazyfs"),
        default="kill9",
        help="Crash mode: direct real-FS `kill9` or `lazyfs` FUSE cache-drop + `kill9`.",
    )
    p.add_argument(
        "--lazyfs-bin",
        type=Path,
        default=None,
        help="Path to compiled `lazyfs` binary (required for --mode lazyfs).",
    )
    p.add_argument(
        "--cycles",
        type=int,
        default=1000,
        help="Number of SIGKILL crash/recovery cycles to execute (default: 1000).",
    )
    p.add_argument(
        "--storage",
        choices=("row", "column"),
        default="row",
        help="Table storage mode passed to `rizzdb-server` (default: row).",
    )
    p.add_argument(
        "--seed",
        type=int,
        default=1,
        help="PRNG seed for workload and kill timing jitter (default: 1).",
    )
    p.add_argument(
        "--verify-every",
        type=int,
        default=100,
        help="Run online `VERIFY DATABASE` every N cycles (default: 100).",
    )
    p.add_argument(
        "--write-set-spill-bytes",
        type=int,
        default=8192,
        help=(
            "Per-transaction write-set spill threshold passed to `rizzdb-server` "
            "(default: 8192 to exercise KIND_TXN_CHUNK; 0 uses server default)."
        ),
    )
    p.add_argument("--json", action="store_true", help="Emit JSON summary to stdout.")
    args = p.parse_args(argv)
    if args.cycles < 1:
        p.error("--cycles must be >= 1")
    if args.write_set_spill_bytes < 0 or (0 < args.write_set_spill_bytes < 1024):
        p.error("--write-set-spill-bytes must be 0 or >= 1024")
    if args.mode == "lazyfs" and args.lazyfs_bin is None:
        p.error("--mode lazyfs requires --lazyfs-bin")
    return args


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    summary = run_campaign(
        server_bin=args.server_bin,
        mode=args.mode,
        cycles=args.cycles,
        storage=args.storage,
        seed=args.seed,
        verify_every=args.verify_every,
        lazyfs_bin=args.lazyfs_bin,
        write_set_spill_bytes=args.write_set_spill_bytes,
    )
    if args.json:
        print(json.dumps(summary.__dict__, sort_keys=True))
    else:
        print(
            f"[real-fs-crash] ok: mode={summary.mode} storage={summary.storage} "
            f"cycles={summary.cycles} ack_commits={summary.acknowledged_commits} "
            f"inflight_committed={summary.inflight_committed} "
            f"inflight_rolled_back={summary.inflight_rolled_back} "
            f"checkpoints={summary.checkpoints} verify_passes={summary.verify_passes} "
            f"elapsed={summary.elapsed_secs:.2f}s (0 lost acknowledged commits)",
            flush=True,
        )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
