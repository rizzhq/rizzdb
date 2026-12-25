#!/usr/bin/env python3
"""MS-0046 benchmark runner: schema-independent catalog suite (RizzDB / PG 19 / DuckDB) and
real-workload `demo-shop` pgwire profiler.

Standard library only so it runs identically on local devboxes and fresh Debian 12 GCE VMs.

Subcommands:
  gen          Generate deterministic TSV datasets (`entries.tsv`, `line_records.tsv`).
  run          Load and benchmark across RizzDB (`column`, `pgwire`), PostgreSQL 19, and DuckDB,
               verifying SHA-256 row-digest parity across engines.
  demo-profile Profile every user-facing SQL flow of a seeded `demo-shop` database over `pgwire`
               (wall latency p50/p95, `EXPLAIN ANALYZE`, errors, and server peak RSS).
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import pwd
import random
import re
import shutil
import signal
import socket
import statistics
import struct
import subprocess
import sys
import time
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[2]
DEFAULT_SUITE = ROOT / "crates" / "rizzdb-bench" / "suites" / "catalog"

MAKERS = tuple(f"maker_{i}" for i in range(10))
FINISHES = ("matte", "gloss", "satin", "brushed", "anodized", "ceramic", "woven", "carbon")
TIERS = (12, 24, 36, 60)
WORDS = (
    "alpha",
    "beta",
    "gamma",
    "delta",
    "pulse",
    "prime",
    "core",
    "ultra",
    "nano",
    "studio",
    "apex",
    "lite",
)
GROUP_TAGS = (
    "workstation portable compute",
    "acoustic wireless audio",
    "display panel visual",
    "tactile mechanical input",
    "nvme flash storage",
    "mesh ethernet routing",
    "optical sensor imaging",
    "sensor automation hub",
)


def percentile(sorted_vals: list[float], pct: float) -> float:
    if not sorted_vals:
        return 0.0
    rank = max(1, math.ceil((pct / 100.0) * len(sorted_vals)))
    return sorted_vals[min(rank - 1, len(sorted_vals) - 1)]


def dir_bytes(path: Path) -> int:
    if not path.exists():
        return 0
    if path.is_file():
        return path.stat().st_size
    total = 0
    for root, _, files in os.walk(path):
        for name in files:
            p = Path(root) / name
            try:
                total += p.stat().st_size
            except OSError:
                pass
    return total


def proc_vmhwm_kb(pid: int) -> int | None:
    try:
        text = Path(f"/proc/{pid}/status").read_text(encoding="utf-8", errors="replace")
    except OSError:
        return None
    for line in text.splitlines():
        if line.startswith("VmHWM:"):
            parts = line.split()
            if len(parts) >= 2 and parts[1].isdigit():
                return int(parts[1])
    return None


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def normalize_cell(v: Any) -> Any:
    if v is None:
        return None
    if isinstance(v, bool):
        return v
    if isinstance(v, int):
        return v
    if isinstance(v, float):
        if v.is_integer():
            return int(v)
        return round(v, 6)
    s = str(v)
    if s in ("t", "true", "TRUE"):
        return True
    if s in ("f", "false", "FALSE"):
        return False
    if re.fullmatch(r"-?[0-9]+", s):
        return int(s)
    if re.fullmatch(r"-?[0-9]+\.[0-9]+", s):
        f = float(s)
        return int(f) if f.is_integer() else round(f, 6)
    return s


def rows_digest(rows: list[list[Any]]) -> str:
    norm = [[normalize_cell(c) for c in row] for row in rows]
    payload = json.dumps(norm, separators=(",", ":"), ensure_ascii=True).encode("utf-8")
    return hashlib.sha256(payload).hexdigest()[:16]


class PurePgWireClient:
    """Zero-dependency PostgreSQL v3 Simple Query client."""

    def __init__(
        self,
        host: str,
        port: int,
        user: str = "postgres",
        database: str = "postgres",
        timeout: float = 120.0,
    ):
        self.sock = socket.create_connection((host, port), timeout=timeout)
        self.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        self.buf = bytearray()
        payload = (
            b"user\x00" + user.encode() + b"\x00database\x00" + database.encode() + b"\x00\x00"
        )
        header = struct.pack("!II", 8 + len(payload), 196608)
        self.sock.sendall(header + payload)
        self._drain_until_ready()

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
        while len(self.buf) < n:
            chunk = self.sock.recv(65536)
            if not chunk:
                raise ConnectionError("pgwire connection closed unexpectedly")
            self.buf.extend(chunk)
        out = bytes(self.buf[:n])
        del self.buf[:n]
        return out

    def _read_msg(self) -> tuple[bytes, bytes]:
        mtype = self._recv_exact(1)
        (mlen,) = struct.unpack("!I", self._recv_exact(4))
        body = self._recv_exact(mlen - 4)
        return mtype, body

    def _drain_until_ready(self) -> None:
        err: str | None = None
        while True:
            mtype, body = self._read_msg()
            if mtype == b"E":
                err = self._parse_err(body)
            elif mtype == b"Z":
                if err is not None:
                    raise RuntimeError(err)
                return

    @staticmethod
    def _parse_err(body: bytes) -> str:
        parts = []
        i = 0
        while i < len(body) and body[i] != 0:
            code = chr(body[i])
            end = body.find(b"\x00", i + 1)
            if end < 0:
                break
            val = body[i + 1 : end].decode("utf-8", errors="replace")
            if code in ("C", "M", "D"):
                parts.append(f"{code}:{val}")
            i = end + 1
        return " ".join(parts) or "pgwire error"

    def query(self, sql: str) -> list[list[Any]]:
        data = sql.encode("utf-8") + b"\x00"
        self.sock.sendall(b"Q" + struct.pack("!I", 4 + len(data)) + data)
        rows: list[list[Any]] = []
        err: str | None = None
        while True:
            mtype, body = self._read_msg()
            if mtype == b"D":
                (ncols,) = struct.unpack("!H", body[:2])
                pos = 2
                row: list[Any] = []
                for _ in range(ncols):
                    (fl,) = struct.unpack("!i", body[pos : pos + 4])
                    pos += 4
                    if fl < 0:
                        row.append(None)
                    else:
                        raw = body[pos : pos + fl].decode("utf-8", errors="replace")
                        pos += fl
                        row.append(raw)
                rows.append(row)
            elif mtype == b"E":
                err = self._parse_err(body)
            elif mtype == b"Z":
                if err is not None:
                    raise RuntimeError(err)
                return rows


def generate_dataset(out_dir: Path, rows: int, seed: int = 46) -> dict[str, Any]:
    out_dir.mkdir(parents=True, exist_ok=True)
    t0 = time.perf_counter()
    rng = random.Random(seed)
    lines_count = max(100, rows // 8)
    entries_path = out_dir / "entries.tsv"
    lines_path = out_dir / "line_records.tsv"

    # Precompute weighted lookup tables so 1M generation runs in a few seconds.
    group_weights = (
        [1] * 19 + [2] * 17 + [3] * 13 + [4] * 11 + [5] * 12 + [6] * 9 + [7] * 10 + [8] * 9
    )
    maker_weights = (
        [0] * 17
        + [1] * 15
        + [2] * 13
        + [3] * 11
        + [4] * 10
        + [5] * 9
        + [6] * 8
        + [7] * 7
        + [8] * 5
        + [9] * 5
    )

    with entries_path.open("w", encoding="utf-8", buffering=1 << 20) as f:
        buf: list[str] = []
        for i in range(1, rows + 1):
            gid = group_weights[rng.randrange(100)]
            maker = MAKERS[maker_weights[rng.randrange(100)]]
            finish = FINISHES[rng.randrange(len(FINISHES))]
            tier = TIERS[rng.randrange(len(TIERS))]
            amount = 5_000 + rng.randrange(400) * 1_000
            stock = 0 if rng.randrange(10) == 0 else rng.randrange(1, 121)
            active = "true" if stock > 0 else "false"
            score = 30 + rng.randrange(21)
            w1 = WORDS[rng.randrange(len(WORDS))]
            w2 = WORDS[rng.randrange(len(WORDS))]
            k0 = f"g{gid}_k0_{rng.randrange(6)}"
            k1 = f"g{gid}_k1_{rng.randrange(6)}"
            k2 = f"g{gid}_k2_{rng.randrange(5)}"
            k3 = f"g{gid}_k3_{rng.randrange(5)}"
            k4 = f"g{gid}_k4_{rng.randrange(4)}"
            k5 = f"g{gid}_k5_{rng.randrange(4)}"
            n0 = 8 * (1 + rng.randrange(8))
            n1 = 100 * (1 + rng.randrange(10))
            b0 = "true" if rng.randrange(100) < 60 else "false"
            b1 = "true" if rng.randrange(100) < 40 else "false"
            b2 = "true" if rng.randrange(100) < 25 else "false"
            attrs = (
                f'{{"k0":"{k0}","k1":"{k1}","k2":"{k2}","k3":"{k3}","k4":"{k4}","k5":"{k5}",'
                f'"n0":{n0},"n1":{n1},"b0":{b0},"b1":{b1},"b2":{b2}}}'
            )
            label = f"{maker} {w1} {w2} {k0} {i % 9 + 1}00"
            code = f"CAT-{gid:02d}-{i:07d}"
            keywords = GROUP_TAGS[gid - 1]
            buf.append(
                f"{i}\t{gid}\t{maker}\t{finish}\t{tier}\t{amount}\t{stock}\t{active}\t{score}\t"
                f"{attrs}\t{label}\t{code}\t{keywords}\n"
            )
            if len(buf) >= 10_000:
                f.writelines(buf)
                buf.clear()
        if buf:
            f.writelines(buf)

    # Skewed Zipf-like entry_id selection for line_records so top-revenue entries stand out.
    hot_pool = max(20, min(5_000, rows // 20))
    with lines_path.open("w", encoding="utf-8", buffering=1 << 20) as f:
        buf = []
        for i in range(1, lines_count + 1):
            parent_id = 1 + (i - 1) // 3
            if rng.randrange(100) < 35:
                entry_id = 1 + rng.randrange(hot_pool)
            else:
                entry_id = 1 + rng.randrange(rows)
            gid = 1 + (entry_id % 8)
            qty = 1 + rng.randrange(5)
            unit_amount = 5_000 + (entry_id % 400) * 1_000
            line_amount = qty * unit_amount
            buf.append(
                f"{i}\t{parent_id}\t{entry_id}\t{gid}\t{qty}\t{unit_amount}\t{line_amount}\n"
            )
            if len(buf) >= 10_000:
                f.writelines(buf)
                buf.clear()
        if buf:
            f.writelines(buf)

    return {
        "rows": rows,
        "line_records": lines_count,
        "gen_s": round(time.perf_counter() - t0, 3),
        "entries_bytes": entries_path.stat().st_size,
        "lines_bytes": lines_path.stat().st_size,
    }


def start_rizzdb_server(
    server_bin: Path, db_dir: Path, port: int, memory_mb: int, storage: str = "column"
) -> subprocess.Popen[bytes]:
    cmd = [
        str(server_bin),
        "--data",
        str(db_dir),
        "--listen",
        f"127.0.0.1:{port}",
        "--storage",
        storage,
        "--query-memory-limit-mb",
        str(memory_mb),
    ]
    proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    deadline = time.monotonic() + 60.0
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            out, err = proc.communicate()
            raise RuntimeError(
                f"rizzdb-server exited early ({proc.returncode}): {err.decode('utf-8', 'replace')} {out.decode('utf-8', 'replace')}"
            )
        try:
            cli = PurePgWireClient("127.0.0.1", port, timeout=5.0)
            cli.query("SELECT 1")
            cli.close()
            return proc
        except OSError:
            time.sleep(0.1)
    proc.terminate()
    raise RuntimeError("timed out waiting for rizzdb-server to accept pgwire connections")


def stop_proc(proc: subprocess.Popen[bytes]) -> int | None:
    rss = proc_vmhwm_kb(proc.pid)
    try:
        proc.send_signal(signal.SIGTERM)
        proc.wait(timeout=15)
    except (OSError, subprocess.SubprocessError):
        proc.kill()
        proc.wait(timeout=5)
    return rss


def run_timed_pgwire(
    cli: PurePgWireClient,
    sql_list: list[str],
    warmups: int,
    repeats: int,
    budget_ms: float,
    capture_explain: bool = True,
) -> dict[str, Any]:
    times: list[float] = []
    first_rows: list[list[Any]] | None = None
    explain_lines: list[str] | None = None
    try:
        t_start = time.monotonic()
        for k in range(warmups):
            sql = sql_list[k % len(sql_list)]
            rows = cli.query(sql)
            if first_rows is None:
                first_rows = rows
            if (time.monotonic() - t_start) * 1000.0 > budget_ms and k >= 0:
                break
        t_meas = time.monotonic()
        for k in range(repeats):
            sql = sql_list[k % len(sql_list)]
            t0 = time.perf_counter()
            rows = cli.query(sql)
            dt_ms = (time.perf_counter() - t0) * 1000.0
            times.append(round(dt_ms, 3))
            if first_rows is None:
                first_rows = rows
            if (time.monotonic() - t_meas) * 1000.0 > budget_ms and len(times) >= 3:
                break
        if capture_explain and not sql_list[0].lstrip().upper().startswith("EXPLAIN"):
            try:
                erows = cli.query(f"EXPLAIN ANALYZE {sql_list[0]}")
                explain_lines = [str(r[0]) for r in erows if r]
            except (RuntimeError, OSError) as exc:
                explain_lines = [f"EXPLAIN ANALYZE error: {exc}"]
    except (RuntimeError, OSError) as exc:
        return {"error": str(exc)}

    times_sorted = sorted(times)
    out: dict[str, Any] = {
        "n": len(times),
        "p50_ms": round(statistics.median(times_sorted), 3) if times_sorted else 0.0,
        "p95_ms": round(percentile(times_sorted, 95.0), 3) if times_sorted else 0.0,
        "ms": times,
        "row_count": len(first_rows or []),
        "digest": rows_digest(first_rows or []),
    }
    if explain_lines is not None:
        out["explain_analyze"] = explain_lines
    return out


def run_rizzdb_column(
    sqlbench_bin: Path,
    suite_dir: Path,
    data_dir: Path,
    db_dir: Path,
    memory_mb: int,
    warmups: int,
    repeats: int,
) -> dict[str, Any]:
    if db_dir.exists():
        shutil.rmtree(db_dir)
    load_cmd = [
        str(sqlbench_bin),
        "load",
        "--dir",
        str(db_dir),
        "--storage",
        "column",
        "--schema",
        str(suite_dir / "schema.sql"),
        "--after",
        str(suite_dir / "after.sql"),
        "--table",
        f"entries:iittiiibijttt:{data_dir / 'entries.tsv'}",
        "--table",
        f"line_records:iiiiiii:{data_dir / 'line_records.tsv'}",
    ]
    load_res = subprocess.run(load_cmd, check=True, capture_output=True, text=True)
    load_json = json.loads(load_res.stdout.strip().splitlines()[-1])
    if "after_statements_s" in load_json and "per_index_s" not in load_json:
        load_json["per_index_s"] = [
            [str(label)[:48], round(float(secs), 3)]
            for label, secs in load_json["after_statements_s"]
        ]

    plan = json.loads((suite_dir / "read.json").read_text(encoding="utf-8"))
    plan["warmups"] = warmups
    plan["repeats"] = repeats
    plan_path = db_dir.parent / "catalog-plan.json"
    plan_path.write_text(json.dumps(plan), encoding="utf-8")

    run_cmd = [
        str(sqlbench_bin),
        "run",
        "--dir",
        str(db_dir),
        "--storage",
        "column",
        "--plan",
        str(plan_path),
        "--memory-mb",
        str(memory_mb),
    ]
    run_res = subprocess.run(run_cmd, check=True, capture_output=True, text=True)
    open_ms = 0.0
    run_peak_rss_kb = 0
    queries: dict[str, Any] = {}
    for line in run_res.stdout.splitlines():
        line = line.strip()
        if not line:
            continue
        obj = json.loads(line)
        if "open_ms" in obj:
            open_ms = obj["open_ms"]
        elif "peak_rss_kb" in obj:
            run_peak_rss_kb = obj["peak_rss_kb"]
        elif "name" in obj:
            name = obj["name"]
            if "error" in obj:
                queries[name] = {"error": obj["error"]}
            else:
                ms = sorted(obj["ms"])
                rows = obj.get("rows", [])
                queries[name] = {
                    "n": len(ms),
                    "p50_ms": round(statistics.median(ms), 3) if ms else 0.0,
                    "p95_ms": round(percentile(ms, 95.0), 3) if ms else 0.0,
                    "ms": obj["ms"],
                    "row_count": len(rows),
                    "digest": rows_digest(rows),
                }
                if name.startswith("explain_"):
                    queries[name]["plan"] = [str(r[0]) for r in rows if r]
    return {
        "engine": "rizzdb-column",
        "load": load_json,
        "disk_bytes": dir_bytes(db_dir),
        "open_ms": open_ms,
        "run_peak_rss_kb": run_peak_rss_kb,
        "queries": queries,
    }


def run_rizzdb_pgwire(
    server_bin: Path,
    suite_dir: Path,
    db_dir: Path,
    memory_mb: int,
    warmups: int,
    repeats: int,
) -> dict[str, Any]:
    port = free_port()
    t0 = time.perf_counter()
    proc = start_rizzdb_server(server_bin, db_dir, port, memory_mb, storage="column")
    open_ms = round((time.perf_counter() - t0) * 1000.0, 2)
    queries: dict[str, Any] = {}
    try:
        cli = PurePgWireClient("127.0.0.1", port, timeout=180.0)
        plan = json.loads((suite_dir / "read.json").read_text(encoding="utf-8"))
        budget_ms = float(plan.get("budget_ms", 15000))
        for q in plan["queries"]:
            name = q["name"]
            if name.startswith("explain_"):
                continue
            q_warm = int(q.get("warmups", warmups))
            q_rep = int(q.get("repeats", repeats))
            queries[name] = run_timed_pgwire(cli, q["sql"], q_warm, q_rep, budget_ms, True)
        cli.close()
    finally:
        rss_kb = stop_proc(proc)
    return {
        "engine": "rizzdb-pgwire",
        "memory_mb": memory_mb,
        "open_ms": open_ms,
        "run_peak_rss_kb": rss_kb or 0,
        "queries": queries,
    }


def find_pg_bin_dir() -> Path | None:
    for cand in (
        Path("/usr/lib/postgresql/19/bin"),
        Path("/usr/lib/postgresql/18/bin"),
        Path("/usr/lib/postgresql/17/bin"),
        Path("/usr/lib/postgresql/16/bin"),
        Path("/usr/lib/postgresql/15/bin"),
    ):
        if (cand / "initdb").exists() and (cand / "pg_ctl").exists():
            return cand
    p = shutil.which("initdb")
    return Path(p).parent if p else None


def pg_run_as_owner(
    argv: list[str], env: dict[str, str] | None = None
) -> subprocess.CompletedProcess[str]:
    if os.geteuid() == 0:
        return subprocess.run(
            [
                "su",
                "-s",
                "/bin/sh",
                "postgres",
                "-c",
                " ".join(subprocess.list2cmdline([a]) for a in argv),
            ],
            check=True,
            capture_output=True,
            text=True,
            env=env,
        )
    return subprocess.run(argv, check=True, capture_output=True, text=True, env=env)


def translate_sql_pg(sql: str) -> str:
    return re.sub(
        r"fts_match\(\s*'([^']*)'\s*\)",
        r"fts_vec @@ plainto_tsquery('simple', '\1')",
        sql,
    )


def run_postgres(
    suite_dir: Path,
    data_dir: Path,
    pg_dir: Path,
    warmups: int,
    repeats: int,
) -> dict[str, Any]:
    pg_bin = find_pg_bin_dir()
    if pg_bin is None:
        return {"engine": "postgres", "skipped": "initdb/pg_ctl not installed"}

    if pg_dir.exists():
        shutil.rmtree(pg_dir)
    pg_dir.mkdir(parents=True, exist_ok=True)
    if os.geteuid() == 0:
        pw = pwd.getpwnam("postgres")
        os.chmod(pg_dir.parent, 0o755)
        os.chown(pg_dir, pw.pw_uid, pw.pw_gid)
        os.chmod(data_dir, 0o755)
        for f in data_dir.iterdir():
            os.chmod(f, 0o644)

    port = free_port()
    pg_run_as_owner(
        [
            str(pg_bin / "initdb"),
            "-D",
            str(pg_dir),
            "-A",
            "trust",
            "-U",
            "postgres",
            "--no-locale",
            "-E",
            "UTF8",
        ]
    )
    conf = (
        f"\nlisten_addresses = '127.0.0.1'\n"
        f"port = {port}\n"
        f"unix_socket_directories = '{pg_dir}'\n"
        f"shared_buffers = '2GB'\n"
        f"work_mem = '64MB'\n"
        f"maintenance_work_mem = '512MB'\n"
        f"effective_cache_size = '8GB'\n"
        f"max_parallel_workers_per_gather = 0\n"
        f"max_parallel_maintenance_workers = 2\n"
        f"jit = off\n"
    )
    with (pg_dir / "postgresql.conf").open("a", encoding="utf-8") as f:
        f.write(conf)

    log_file = pg_dir / "pg.log"
    pg_run_as_owner([str(pg_bin / "pg_ctl"), "-D", str(pg_dir), "-l", str(log_file), "start"])
    try:
        version_out = subprocess.run(
            [
                str(pg_bin / "psql"),
                "-h",
                "127.0.0.1",
                "-p",
                str(port),
                "-U",
                "postgres",
                "-d",
                "postgres",
                "-tAc",
                "SELECT version()",
            ],
            check=True,
            capture_output=True,
            text=True,
        ).stdout.strip()

        ddl = """
        CREATE TABLE entries (
            id BIGINT PRIMARY KEY,
            group_id BIGINT NOT NULL,
            maker TEXT NOT NULL,
            finish TEXT NOT NULL,
            tier BIGINT NOT NULL,
            amount BIGINT NOT NULL,
            stock BIGINT NOT NULL,
            active BOOLEAN NOT NULL,
            score BIGINT NOT NULL,
            attrs JSONB NOT NULL,
            label TEXT NOT NULL,
            code TEXT NOT NULL,
            keywords TEXT NOT NULL
        );
        CREATE TABLE line_records (
            id BIGINT PRIMARY KEY,
            parent_id BIGINT NOT NULL,
            entry_id BIGINT NOT NULL,
            group_id BIGINT NOT NULL,
            qty BIGINT NOT NULL,
            unit_amount BIGINT NOT NULL,
            line_amount BIGINT NOT NULL
        );
        """
        cli = PurePgWireClient(
            "127.0.0.1", port, user="postgres", database="postgres", timeout=600.0
        )
        for stmt in [s.strip() for s in ddl.split(";") if s.strip()]:
            cli.query(stmt)

        t_load0 = time.perf_counter()
        subprocess.run(
            [
                str(pg_bin / "psql"),
                "-h",
                "127.0.0.1",
                "-p",
                str(port),
                "-U",
                "postgres",
                "-d",
                "postgres",
                "-v",
                "ON_ERROR_STOP=1",
                "-c",
                f"\\copy entries FROM '{data_dir / 'entries.tsv'}' WITH (FORMAT text, DELIMITER E'\\t')",
                "-c",
                f"\\copy line_records FROM '{data_dir / 'line_records.tsv'}' WITH (FORMAT text, DELIMITER E'\\t')",
            ],
            check=True,
            capture_output=True,
            text=True,
        )
        load_s = round(time.perf_counter() - t_load0, 3)

        t_idx0 = time.perf_counter()
        pg_indexes = [
            "CREATE INDEX idx_entries_group ON entries (group_id)",
            "CREATE INDEX idx_entries_maker ON entries (maker)",
            "CREATE INDEX idx_entries_finish ON entries (finish)",
            "CREATE INDEX idx_entries_active ON entries (active)",
            "CREATE INDEX idx_entries_amount ON entries (amount, id)",
            "CREATE INDEX idx_entries_group_amount ON entries (group_id, amount, id)",
            "CREATE INDEX idx_entries_score ON entries (score, id)",
            "CREATE INDEX idx_entries_group_score ON entries (group_id, score, id)",
            "CREATE INDEX idx_entries_stock ON entries (stock, id)",
            "CREATE INDEX idx_entries_attrs_gin ON entries USING GIN (attrs)",
            "ALTER TABLE entries ADD COLUMN fts_vec tsvector GENERATED ALWAYS AS (to_tsvector('simple', code || ' ' || label || ' ' || maker || ' ' || finish || ' ' || keywords || ' ' || attrs::text)) STORED",
            "CREATE INDEX idx_entries_fts_gin ON entries USING GIN (fts_vec)",
            "CREATE INDEX idx_lines_entry ON line_records (entry_id, id)",
            "CREATE INDEX idx_lines_group ON line_records (group_id)",
            "ANALYZE entries",
            "ANALYZE line_records",
        ]
        per_index_s: list[list[Any]] = []
        for stmt in pg_indexes:
            ti = time.perf_counter()
            cli.query(stmt)
            per_index_s.append(
                [stmt.split("(")[0].strip()[:48], round(time.perf_counter() - ti, 3)]
            )
        index_s = round(time.perf_counter() - t_idx0, 3)

        plan = json.loads((suite_dir / "read.json").read_text(encoding="utf-8"))
        budget_ms = float(plan.get("budget_ms", 15000))
        queries: dict[str, Any] = {}
        for q in plan["queries"]:
            name = q["name"]
            if name.startswith("explain_"):
                continue
            pg_sqls = [translate_sql_pg(s) for s in q["sql"]]
            q_warm = int(q.get("warmups", warmups))
            q_rep = int(q.get("repeats", repeats))
            queries[name] = run_timed_pgwire(cli, pg_sqls, q_warm, q_rep, budget_ms, True)
        cli.close()
        disk = dir_bytes(pg_dir)
    finally:
        try:
            pg_run_as_owner([str(pg_bin / "pg_ctl"), "-D", str(pg_dir), "-m", "immediate", "stop"])
        except (OSError, subprocess.SubprocessError) as exc:
            print(f"warning: pg_ctl stop failed: {exc}", file=sys.stderr)

    return {
        "engine": "postgres",
        "version": version_out,
        "load": {
            "load_s": load_s,
            "index_s": index_s,
            "total_s": round(load_s + index_s, 3),
            "per_index_s": per_index_s,
        },
        "disk_bytes": disk,
        "queries": queries,
    }


def translate_sql_duckdb(sql: str) -> str | None:
    if "fts_match(" in sql:
        return None
    return re.sub(r"([a-zA-Z_][a-zA-Z0-9_]*)->>'([^']*)'", r"json_extract_string(\1, '$.\2')", sql)


def find_duckdb_bin(explicit: str | None) -> Path | None:
    if explicit:
        p = Path(explicit)
        return p if p.exists() else None
    for cand in (
        Path("/opt/duckdb-current/duckdb"),
        Path("/opt/duckdb/duckdb"),
    ):
        if cand.exists():
            return cand
    found = shutil.which("duckdb")
    return Path(found) if found else None


def run_duckdb(
    duckdb_bin: Path | None,
    suite_dir: Path,
    data_dir: Path,
    duck_path: Path,
    warmups: int,
    repeats: int,
) -> dict[str, Any]:
    if duckdb_bin is None:
        return {"engine": "duckdb", "skipped": "duckdb CLI not installed"}

    if duck_path.exists():
        duck_path.unlink()
    wal = Path(f"{duck_path}.wal")
    if wal.exists():
        wal.unlink()

    ver = subprocess.run(
        [str(duckdb_bin), "--version"], check=True, capture_output=True, text=True
    ).stdout.strip()
    load_sql = f"""
    CREATE TABLE entries (
        id BIGINT PRIMARY KEY,
        group_id BIGINT NOT NULL,
        maker VARCHAR NOT NULL,
        finish VARCHAR NOT NULL,
        tier BIGINT NOT NULL,
        amount BIGINT NOT NULL,
        stock BIGINT NOT NULL,
        active BOOLEAN NOT NULL,
        score BIGINT NOT NULL,
        attrs JSON NOT NULL,
        label VARCHAR NOT NULL,
        code VARCHAR NOT NULL,
        keywords VARCHAR NOT NULL
    );
    CREATE TABLE line_records (
        id BIGINT PRIMARY KEY,
        parent_id BIGINT NOT NULL,
        entry_id BIGINT NOT NULL,
        group_id BIGINT NOT NULL,
        qty BIGINT NOT NULL,
        unit_amount BIGINT NOT NULL,
        line_amount BIGINT NOT NULL
    );
    COPY entries FROM '{data_dir / "entries.tsv"}' (DELIMITER '\\t', HEADER false, QUOTE '');
    COPY line_records FROM '{data_dir / "line_records.tsv"}' (DELIMITER '\\t', HEADER false, QUOTE '');
    CHECKPOINT;
    """
    t_load0 = time.perf_counter()
    subprocess.run(
        [str(duckdb_bin), "-bail", str(duck_path)],
        input=load_sql,
        check=True,
        capture_output=True,
        text=True,
    )
    load_s = round(time.perf_counter() - t_load0, 3)

    plan = json.loads((suite_dir / "read.json").read_text(encoding="utf-8"))
    queries: dict[str, Any] = {}
    # Run all queries inside one persistent DuckDB CLI session with threads=1 (fair single-query
    # comparison against single-threaded RizzDB execution) and parse JSON + Run Time lines.
    for q in plan["queries"]:
        name = q["name"]
        if name.startswith("explain_"):
            continue
        dsql = translate_sql_duckdb(q["sql"][0])
        if dsql is None:
            queries[name] = {"skipped": "no native FTS syntax"}
            continue
        q_warm = int(q.get("warmups", warmups))
        q_rep = int(q.get("repeats", repeats))
        # First get rows as JSON once for digest check.
        rows_res = subprocess.run(
            [str(duckdb_bin), "-bail", "-json", str(duck_path), f"SET threads=1; {dsql};"],
            check=True,
            capture_output=True,
            text=True,
        )
        raw_out = rows_res.stdout.strip()
        row_objs = json.loads(raw_out) if raw_out else []
        rows = [list(obj.values()) for obj in row_objs]

        # Then time warmups + repeats in one warm process.
        script_lines = ["SET threads=1;", ".mode trash"]
        for _ in range(q_warm):
            script_lines.append(f"{dsql};")
        script_lines.append(".timer on")
        for _ in range(q_rep):
            script_lines.append(f"{dsql};")
        t_res = subprocess.run(
            [str(duckdb_bin), "-bail", str(duck_path)],
            input="\n".join(script_lines) + "\n",
            check=True,
            capture_output=True,
            text=True,
        )
        times = [
            round(float(m.group(1)) * 1000.0, 3)
            for m in re.finditer(r"Run Time \(s\): real ([0-9.]+)", t_res.stdout)
        ]
        times_sorted = sorted(times)
        queries[name] = {
            "n": len(times),
            "p50_ms": round(statistics.median(times_sorted), 3) if times_sorted else 0.0,
            "p95_ms": round(percentile(times_sorted, 95.0), 3) if times_sorted else 0.0,
            "ms": times,
            "row_count": len(rows),
            "digest": rows_digest(rows),
        }

    return {
        "engine": "duckdb",
        "version": ver,
        "load": {"load_s": load_s, "total_s": load_s},
        "disk_bytes": dir_bytes(duck_path),
        "queries": queries,
    }


def format_markdown_report(report: dict[str, Any]) -> str:
    lines: list[str] = ["# MS-0046 Catalog Benchmark Report", ""]
    gen = report.get("dataset", {})
    if gen:
        lines.append(
            f"- Dataset: `{gen.get('rows')}` entries, `{gen.get('line_records')}` line_records"
        )
    lines.append("")
    lines.append("## Load & Footprint")
    lines.append("")
    lines.append("| Engine | Load (s) | Indexes (s) | Total (s) | Disk (MiB) | Peak RSS (MiB) |")
    lines.append("| --- | ---: | ---: | ---: | ---: | ---: |")
    engines = report.get("engines", {})
    for eng, data in engines.items():
        if "skipped" in data:
            lines.append(f"| {eng} | skipped ({data['skipped']}) | - | - | - | - |")
            continue
        ld = data.get("load", {})
        load_s = ld.get("load_s", "-")
        idx_s = ld.get("index_s", "-")
        if idx_s == "-" and "phases_s" in ld:
            after = sum(v for k, v in ld["phases_s"] if k in ("after", "indexes"))
            idx_s = round(after, 3)
        tot_s = ld.get("total_s", "-")
        disk_mb = (
            round(data.get("disk_bytes", 0) / (1024 * 1024), 1) if "disk_bytes" in data else "-"
        )
        rss_kb = ld.get("peak_rss_kb") or data.get("run_peak_rss_kb") or 0
        rss_mb = round(rss_kb / 1024.0, 1) if rss_kb else "-"
        lines.append(f"| {eng} | {load_s} | {idx_s} | {tot_s} | {disk_mb} | {rss_mb} |")

    lines.append("")
    lines.append("## Query Latencies (warm median p50 ms)")
    lines.append("")
    eng_names = [e for e, d in engines.items() if "skipped" not in d]
    header = "| Query | " + " | ".join(eng_names) + " | Parity |"
    sep = "| --- | " + " | ".join(["---:"] * len(eng_names)) + " | --- |"
    lines.extend([header, sep])

    all_qnames: list[str] = []
    for e in eng_names:
        for q in engines[e].get("queries", {}):
            if not q.startswith("explain_") and q not in all_qnames:
                all_qnames.append(q)

    for q in all_qnames:
        cells = []
        digests: dict[str, str] = {}
        for e in eng_names:
            qr = engines[e].get("queries", {}).get(q)
            if not qr:
                cells.append("-")
            elif "skipped" in qr:
                cells.append("skip")
            elif "error" in qr:
                err_short = qr["error"][:36]
                cells.append(f"ERR: `{err_short}`")
            else:
                cells.append(f"{qr['p50_ms']:.2f}")
                # FTS parity is only checked across engines with matching tokenizer semantics;
                # PG 'simple' vs RizzDB stemmed FTS may differ on stemmed words, while exact words
                # like 'alpha' match.
                if "digest" in qr:
                    digests[e] = qr["digest"]
        uniq = set(digests.values())
        if not digests:
            parity = "ERR"
        elif len(uniq) == 1:
            parity = f"OK ({next(iter(uniq))[:8]})"
        else:
            parity = "MISMATCH: " + ", ".join(f"{k}={v[:6]}" for k, v in digests.items())
        lines.append(f"| `{q}` | " + " | ".join(cells) + f" | {parity} |")

    breakdown_rows = [
        (eng, stmt, secs)
        for eng, data in engines.items()
        if "skipped" not in data
        for stmt, secs in data.get("load", {}).get("per_index_s", [])
    ]
    if breakdown_rows:
        lines.append("")
        lines.append("## Index Build Breakdown (s)")
        lines.append("")
        lines.append("| Engine | Statement | Time (s) |")
        lines.append("| --- | --- | ---: |")
        for eng, stmt, secs in breakdown_rows:
            lines.append(f"| {eng} | `{stmt}` | {float(secs):.3f} |")

    lines.append("")
    return "\n".join(lines)


DEMO_FLOW_QUERIES: list[tuple[str, str]] = [
    ("health_count_products", "SELECT COUNT(*) AS c FROM products"),
    (
        "categories_group",
        "SELECT category_id, COUNT(*) AS cnt FROM products GROUP BY category_id ORDER BY category_id ASC",
    ),
    (
        "storefront_list_rating_rev",
        "SELECT id, sku, name, brand, category_id, price_cents, stock, rating_tenths, color, warranty_months FROM products ORDER BY rating_tenths DESC, id DESC LIMIT 24 OFFSET 0",
    ),
    (
        "storefront_list_price_mixed",
        "SELECT id, sku, name, brand, category_id, price_cents, stock, rating_tenths, color, warranty_months FROM products ORDER BY price_cents DESC, id ASC LIMIT 24 OFFSET 0",
    ),
    (
        "storefront_facet_brand",
        "SELECT brand, COUNT(*) AS cnt FROM products GROUP BY brand ORDER BY cnt DESC LIMIT 12",
    ),
    (
        "storefront_facet_color",
        "SELECT color, COUNT(*) AS cnt FROM products GROUP BY color ORDER BY cnt DESC LIMIT 12",
    ),
    (
        "storefront_facet_warranty",
        "SELECT warranty_months, COUNT(*) AS cnt FROM products GROUP BY warranty_months ORDER BY warranty_months ASC",
    ),
    (
        "storefront_facet_instock",
        "SELECT in_stock, COUNT(*) AS cnt FROM products GROUP BY in_stock",
    ),
    (
        "storefront_facet_ratings",
        "SELECT SUM(CASE WHEN rating_tenths >= 45 THEN 1 ELSE 0 END) AS r45, SUM(CASE WHEN rating_tenths >= 40 THEN 1 ELSE 0 END) AS r40, SUM(CASE WHEN rating_tenths >= 35 THEN 1 ELSE 0 END) AS r35 FROM products",
    ),
    (
        "storefront_facet_minmax_price",
        "SELECT MIN(price_cents) AS mn, MAX(price_cents) AS mx FROM products",
    ),
    (
        "cat1_list_price_desc",
        "SELECT id, sku, name, brand, category_id, price_cents, stock, rating_tenths, color, warranty_months FROM products WHERE category_id = 1 ORDER BY price_cents DESC, id DESC LIMIT 24 OFFSET 0",
    ),
    (
        "cat1_count",
        "SELECT COUNT(*) AS c FROM products WHERE category_id = 1",
    ),
    (
        "cat1_facet_brand",
        "SELECT brand, COUNT(*) AS cnt FROM products WHERE category_id = 1 GROUP BY brand ORDER BY cnt DESC LIMIT 12",
    ),
    (
        "cat1_facet_json_processor",
        "SELECT specs->>'processor' AS v, COUNT(*) AS cnt FROM products WHERE category_id = 1 GROUP BY specs->>'processor' ORDER BY cnt DESC LIMIT 12",
    ),
    (
        "cat1_facet_json_ram",
        "SELECT specs->>'ram' AS v, COUNT(*) AS cnt FROM products WHERE category_id = 1 GROUP BY specs->>'ram' ORDER BY cnt DESC LIMIT 12",
    ),
    (
        "cat1_facet_json_bool",
        "SELECT specs->>'touchscreen' AS v, COUNT(*) AS cnt FROM products WHERE category_id = 1 GROUP BY specs->>'touchscreen'",
    ),
    (
        "suggest_fts_cat1",
        "SELECT id, sku, name, brand, category_id, price_cents, stock, rating_tenths, color, warranty_months FROM products WHERE fts_match('nordtech') AND category_id = 1 ORDER BY rating_tenths DESC, id DESC LIMIT 6",
    ),
    (
        "fts_search_count",
        "SELECT COUNT(*) AS c FROM products WHERE fts_match('nordtech') AND category_id = 1",
    ),
    (
        "fts_search_facet_brand",
        "SELECT brand, COUNT(*) AS cnt FROM products WHERE fts_match('nordtech') AND category_id = 1 GROUP BY brand ORDER BY cnt DESC LIMIT 12",
    ),
    (
        "fts_search_facet_json_processor",
        "SELECT specs->>'processor' AS v, COUNT(*) AS cnt FROM products WHERE fts_match('nordtech') AND category_id = 1 GROUP BY specs->>'processor' ORDER BY cnt DESC LIMIT 12",
    ),
    (
        "dashboard_orders_status",
        "SELECT status, COUNT(*) AS orders, SUM(total_cents) AS revenue_cents FROM orders GROUP BY status ORDER BY revenue_cents DESC",
    ),
    (
        "dashboard_low_stock_count",
        "SELECT COUNT(*) AS c FROM products WHERE stock <= 5",
    ),
    (
        "dashboard_top_categories",
        "SELECT category_id, COUNT(*) AS lines, SUM(qty) AS units, SUM(line_total_cents) AS revenue_cents FROM order_items GROUP BY category_id ORDER BY revenue_cents DESC",
    ),
    (
        "dashboard_top_products_join",
        "SELECT p.id, p.sku, p.name, p.category_id, p.brand, p.price_cents, p.stock, SUM(oi.qty) AS units, SUM(oi.line_total_cents) AS revenue_cents FROM order_items oi JOIN products p ON p.id = oi.product_id GROUP BY p.id, p.sku, p.name, p.category_id, p.brand, p.price_cents, p.stock ORDER BY revenue_cents DESC LIMIT 10",
    ),
    (
        "orders_list_join",
        "SELECT o.id, o.user_id, o.status, o.total_cents, o.week, o.created_at_ms, u.name AS user_name, u.city AS user_city FROM orders o JOIN users u ON u.id = o.user_id ORDER BY o.id DESC LIMIT 25 OFFSET 0",
    ),
    (
        "customers_list_left_join",
        "SELECT u.id, u.name, u.email, u.city, u.signup_week, p.role, p.status, p.loyalty_tier, p.country FROM users u LEFT JOIN user_profiles p ON p.user_id = u.id ORDER BY u.id ASC LIMIT 25 OFFSET 0",
    ),
]


def run_demo_profile(
    db_dir: Path,
    server_bin: Path,
    memory_mb: int,
    warmups: int,
    repeats: int,
    budget_ms: float,
) -> dict[str, Any]:
    port = free_port()
    t0 = time.perf_counter()
    proc = start_rizzdb_server(server_bin, db_dir, port, memory_mb, storage="column")
    open_ms = round((time.perf_counter() - t0) * 1000.0, 2)
    results: dict[str, Any] = {}
    try:
        cli = PurePgWireClient("127.0.0.1", port, timeout=180.0)
        for name, sql in DEMO_FLOW_QUERIES:
            results[name] = run_timed_pgwire(cli, [sql], warmups, repeats, budget_ms, True)
        cli.close()
    finally:
        rss_kb = stop_proc(proc)
    return {
        "db_dir": str(db_dir),
        "disk_bytes": dir_bytes(db_dir),
        "memory_mb": memory_mb,
        "open_ms": open_ms,
        "server_peak_rss_kb": rss_kb or 0,
        "queries": results,
    }


def format_demo_profile_md(prof: dict[str, Any]) -> str:
    lines = [
        "# MS-0046 Demo-Shop 1M Real-Workload Profile (`pgwire`)",
        "",
        (
            f"- Disk: `{prof['disk_bytes'] / (1024 * 1024):.1f} MiB` | Open: `{prof['open_ms']} ms` | "
            f"Server Peak RSS: `{prof['server_peak_rss_kb'] / 1024.0:.1f} MiB` "
            f"(`--query-memory-limit-mb {prof['memory_mb']}`)"
        ),
        "",
        "| Flow Query | p50 (ms) | p95 (ms) | Rows | Plan / Status |",
        "| --- | ---: | ---: | ---: | --- |",
    ]
    for name, r in prof["queries"].items():
        if "error" in r:
            lines.append(f"| `{name}` | - | - | - | ERROR: `{r['error'][:80]}` |")
        else:
            plan_head = ""
            if r.get("explain_analyze"):
                plan_head = " / ".join(line.strip() for line in r["explain_analyze"][:2])[:90]
            lines.append(
                f"| `{name}` | {r['p50_ms']:.2f} | {r['p95_ms']:.2f} | {r['row_count']} | `{plan_head}` |"
            )
    lines.append("")
    return "\n".join(lines)


DUCKDB_VERSION = "v2.0.1"
DUCKDB_SHA256 = "b676268be4d39e4e41a904442c9796c9914e645cc085c7505f048f2c992b5eca"


def setup_vm(out_dir: Path | None) -> dict[str, str]:
    """Install PostgreSQL 19 (via PGDG) and pinned DuckDB v2.0.1 on a GCE Debian 12 VM."""
    info: dict[str, str] = {}
    if not Path("/usr/lib/postgresql/19/bin/postgres").exists():
        env = dict(os.environ, DEBIAN_FRONTEND="noninteractive")
        subprocess.run(["apt-get", "update", "-qq"], check=True, env=env)
        subprocess.run(
            ["apt-get", "install", "-y", "-qq", "postgresql-common", "ca-certificates", "curl"],
            check=True,
            env=env,
        )
        subprocess.run(
            ["/usr/share/postgresql-common/pgdg/apt.postgresql.org.sh", "-y"],
            check=True,
            env=env,
        )
        subprocess.run(["apt-get", "install", "-y", "-qq", "postgresql-19"], check=True, env=env)
    pg_ver = subprocess.run(
        ["/usr/lib/postgresql/19/bin/postgres", "--version"],
        check=True,
        capture_output=True,
        text=True,
    ).stdout.strip()
    info["postgres"] = pg_ver

    duck_dir = Path("/opt/duckdb-current")
    duck_bin = duck_dir / "duckdb"
    if not duck_bin.exists():
        duck_dir.mkdir(parents=True, exist_ok=True)
        archive_path = duck_dir / "duckdb.tar.gz"
        url = (
            f"https://github.com/duckdb/duckdb/releases/download/"
            f"{DUCKDB_VERSION}/duckdb-cli-linux-amd64.tar.gz"
        )
        subprocess.run(["curl", "-fsSL", "-o", str(archive_path), url], check=True)
        got = hashlib.sha256(archive_path.read_bytes()).hexdigest()
        if got != DUCKDB_SHA256:
            archive_path.unlink(missing_ok=True)
            raise RuntimeError(
                f"DuckDB {DUCKDB_VERSION} SHA-256 mismatch: got {got}, expected {DUCKDB_SHA256}"
            )
        subprocess.run(["tar", "-xzf", str(archive_path), "-C", str(duck_dir)], check=True)
        os.chmod(duck_bin, 0o755)
        archive_path.unlink(missing_ok=True)
    duck_ver = subprocess.run(
        [str(duck_bin), "--version"], check=True, capture_output=True, text=True
    ).stdout.strip()
    info["duckdb"] = duck_ver
    if out_dir is not None:
        out_dir.mkdir(parents=True, exist_ok=True)
        (out_dir / "ms46-tools.json").write_text(
            json.dumps(info, indent=2) + "\n", encoding="utf-8"
        )
    return info


def run_demo_seed(
    demo_bin: Path,
    db_dir: Path,
    scale: str,
    cleanup: bool,
) -> dict[str, Any]:
    if db_dir.exists():
        shutil.rmtree(db_dir)
    t0 = time.perf_counter()
    proc = subprocess.Popen(
        [str(demo_bin), "--dir", str(db_dir), "--scale", scale, "--seed-only"],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )
    out_chunks: list[str] = []
    assert proc.stdout is not None
    for line in proc.stdout:
        sys.stdout.write(line)
        out_chunks.append(line)
    proc.stdout.close()
    _, status, ru = os.wait4(proc.pid, 0)
    elapsed_s = round(time.perf_counter() - t0, 3)
    exit_code = os.waitstatus_to_exitcode(status)
    proc.returncode = exit_code
    if exit_code != 0:
        raise RuntimeError(f"rizzdb-demo-shop --scale {scale} exited with {exit_code}")
    disk = dir_bytes(db_dir)
    if cleanup and db_dir.exists():
        shutil.rmtree(db_dir, ignore_errors=True)
    return {
        "scale": scale,
        "seed_s": elapsed_s,
        "peak_rss_kb": int(ru.ru_maxrss),
        "disk_bytes": disk,
        "output_tail": "".join(out_chunks[-20:]).strip(),
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="MS-0046 catalog benchmark & demo-shop profiler")
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_setup = sub.add_parser("setup-vm", help="Install PG 19 and DuckDB v1.5.6 on GCE VM")
    p_setup.add_argument("--out", type=Path, default=None)

    p_gen = sub.add_parser("gen", help="Generate deterministic TSV dataset")
    p_gen.add_argument("--out", type=Path, required=True)
    p_gen.add_argument("--rows", type=int, default=1_000_000)
    p_gen.add_argument("--seed", type=int, default=46)

    p_run = sub.add_parser("run", help="Run catalog suite across engines")
    p_run.add_argument("--suite-dir", type=Path, default=DEFAULT_SUITE)
    p_run.add_argument("--data-dir", type=Path, required=True)
    p_run.add_argument("--work-dir", type=Path, required=True)
    p_run.add_argument(
        "--engines",
        default="rizzdb-column,rizzdb-pgwire,postgres,duckdb",
        help="Comma-separated engines to run",
    )
    p_run.add_argument("--sqlbench-bin", type=Path, default=ROOT / "target/release/rizzdb-sqlbench")
    p_run.add_argument("--server-bin", type=Path, default=ROOT / "target/release/rizzdb-server")
    p_run.add_argument("--duckdb-bin", default=None)
    p_run.add_argument("--memory-mb", type=int, default=256)
    p_run.add_argument("--warmups", type=int, default=3)
    p_run.add_argument("--repeats", type=int, default=15)
    p_run.add_argument("--rows", type=int, default=0, help="If >0 and data-dir missing, generate")
    p_run.add_argument("--out-json", type=Path, default=None)
    p_run.add_argument("--out-md", type=Path, default=None)

    p_demo = sub.add_parser("demo-profile", help="Profile seeded demo-shop over pgwire")
    p_demo.add_argument("--db-dir", type=Path, required=True)
    p_demo.add_argument("--server-bin", type=Path, default=ROOT / "target/release/rizzdb-server")
    p_demo.add_argument("--memory-mb", type=int, default=256)
    p_demo.add_argument("--warmups", type=int, default=2)
    p_demo.add_argument("--repeats", type=int, default=7)
    p_demo.add_argument("--budget-ms", type=float, default=15000.0)
    p_demo.add_argument("--out-json", type=Path, default=None)
    p_demo.add_argument("--out-md", type=Path, default=None)

    p_seed = sub.add_parser("demo-seed", help="Measure demo-shop seed time, peak RSS, and disk")
    p_seed.add_argument("--db-dir", type=Path, required=True)
    p_seed.add_argument("--demo-bin", type=Path, default=ROOT / "target/release/rizzdb-demo-shop")
    p_seed.add_argument("--scale", default="10m")
    p_seed.add_argument("--cleanup", action="store_true", help="Remove db-dir after measurement")
    p_seed.add_argument("--out-json", type=Path, default=None)

    args = parser.parse_args(argv)

    if args.cmd == "setup-vm":
        print(json.dumps(setup_vm(args.out)))
        return 0

    if args.cmd == "gen":
        info = generate_dataset(args.out, args.rows, args.seed)
        print(json.dumps(info))
        return 0

    if args.cmd == "run":
        args.work_dir.mkdir(parents=True, exist_ok=True)
        dataset_info: dict[str, Any] = {}
        if not (args.data_dir / "entries.tsv").exists():
            if args.rows <= 0:
                raise SystemExit(
                    f"missing {args.data_dir / 'entries.tsv'} (pass --rows N to generate)"
                )
            dataset_info = generate_dataset(args.data_dir, args.rows)
        want = [e.strip() for e in args.engines.split(",") if e.strip()]
        engines_out: dict[str, Any] = {}
        rizz_db_dir = args.work_dir / "rizzdb-column"
        if "rizzdb-column" in want:
            engines_out["rizzdb-column"] = run_rizzdb_column(
                args.sqlbench_bin,
                args.suite_dir,
                args.data_dir,
                rizz_db_dir,
                args.memory_mb,
                args.warmups,
                args.repeats,
            )
        if "rizzdb-pgwire" in want:
            if not rizz_db_dir.exists():
                raise SystemExit("rizzdb-pgwire requires rizzdb-column to load the database first")
            engines_out["rizzdb-pgwire"] = run_rizzdb_pgwire(
                args.server_bin,
                args.suite_dir,
                rizz_db_dir,
                args.memory_mb,
                args.warmups,
                args.repeats,
            )
        if "postgres" in want:
            engines_out["postgres"] = run_postgres(
                args.suite_dir,
                args.data_dir,
                args.work_dir / "pg19",
                args.warmups,
                args.repeats,
            )
        if "duckdb" in want:
            engines_out["duckdb"] = run_duckdb(
                find_duckdb_bin(args.duckdb_bin),
                args.suite_dir,
                args.data_dir,
                args.work_dir / "duck.db",
                args.warmups,
                args.repeats,
            )

        report = {"dataset": dataset_info, "engines": engines_out}
        md = format_markdown_report(report)
        if args.out_json:
            args.out_json.parent.mkdir(parents=True, exist_ok=True)
            args.out_json.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
        if args.out_md:
            args.out_md.parent.mkdir(parents=True, exist_ok=True)
            args.out_md.write_text(md, encoding="utf-8")
        print(md)
        return 0

    if args.cmd == "demo-profile":
        prof = run_demo_profile(
            args.db_dir,
            args.server_bin,
            args.memory_mb,
            args.warmups,
            args.repeats,
            args.budget_ms,
        )
        md = format_demo_profile_md(prof)
        if args.out_json:
            args.out_json.parent.mkdir(parents=True, exist_ok=True)
            args.out_json.write_text(json.dumps(prof, indent=2) + "\n", encoding="utf-8")
        if args.out_md:
            args.out_md.parent.mkdir(parents=True, exist_ok=True)
            args.out_md.write_text(md, encoding="utf-8")
        print(md)
        return 0

    if args.cmd == "demo-seed":
        res = run_demo_seed(args.demo_bin, args.db_dir, args.scale, args.cleanup)
        if args.out_json:
            args.out_json.parent.mkdir(parents=True, exist_ok=True)
            args.out_json.write_text(json.dumps(res, indent=2) + "\n", encoding="utf-8")
        print(json.dumps(res, indent=2))
        return 0

    return 1


if __name__ == "__main__":
    sys.exit(main())
