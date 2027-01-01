#!/usr/bin/env python3
"""Repeatable live PostgreSQL 19 differential, TLP/4-way, isolation, and pgwire compatibility suite.

Launches an isolated temporary PostgreSQL 19 instance (`initdb` + `postgres` on a free loopback
port) alongside a `rizzdb-server` binary and verifies four suites with zero allowed failures:
  - `pg-regress`: curated PostgreSQL differential across scalars (`NUMERIC` up to 38 digits,
    `BIGINT`, `FLOAT8`, 3VL, `IS [NOT] DISTINCT FROM`, strings, POSIX regex + `2201B`, `LTRIM`/
    `RTRIM`/`BTRIM`, `POSITION`, `DATE`/`TIMESTAMP`, `JSON` objects + signed array indexing),
    `row` and `column` tables (`CHECK`, `UNIQUE`, `DEFAULT`, `FOREIGN KEY`, `TRUNCATE` and
    `RENAME COLUMN` constraint preservation, `CREATE TABLE ... UNIQUE` atomicity, joins,
    aggregates, subqueries, `UNION`, CTEs, `LIMIT`/`OFFSET`, `ORDER BY` defaults & `NULLS FIRST`/
    `LAST`, `ON CONFLICT` including `21000` batch duplicates, `RETURNING`), and `COPY FROM STDIN`.
  - `tlp-4way`: `--seed`-reproducible SQLancer-style TLP partition invariance (`T + F + NULL = all`)
    plus 4-way differential agreement (`PostgreSQL 19`, RizzDB `row` plain, `row` indexed, and
    `column` indexed).
  - `isolation`: Hermitage Snapshot Isolation (`G1a`, `G1b`, `P4` with `40001`, `G-single`),
    concurrent parent `DELETE` vs. child `INSERT` (`RESTRICT`, `CASCADE`, `SET NULL` across `row`
    and `column`), concurrent `UNIQUE` secondary-index inserts, concurrent `ON CONFLICT`, and
    `SAVEPOINT` rollback after error.
  - `pgwire`: `25P02` aborted-transaction rollback semantics, multi-column `binary=True` round-trip
    across all supported SQL types (including narrow and 38-digit `NUMERIC` and `NULL`), `psycopg`
    v3 pipelining, and exact `SQLSTATE` parity against PostgreSQL 19.
"""

from __future__ import annotations

import argparse
import datetime
import decimal
import itertools
import json
import math
import os
import random
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import uuid
from dataclasses import asdict, dataclass, field
from pathlib import Path
from typing import Any, Self

ROOT = Path(__file__).resolve().parents[1]
ALL_SUITES = ("pg-regress", "tlp-4way", "isolation", "pgwire", "sqlsmith", "negative-diff")

if str(Path(__file__).resolve().parent) not in sys.path:
    sys.path.insert(0, str(Path(__file__).resolve().parent))
import closeout_scope
import hermitage_elle
import pg_isolation_runner
import pg_regress_runner
import pg_rulings
import sqlancer_oracles


@dataclass
class SuiteResult:
    name: str
    passed: int = 0
    failed: int = 0
    duration_s: float = 0.0
    failures: list[str] = field(default_factory=list)
    details: dict[str, Any] = field(default_factory=dict)

    def ok(self) -> None:
        self.passed += 1

    def fail(self, label: str, detail: str, sql: str = "") -> None:
        self.failed += 1
        msg = f"[{label}] {detail}"
        if sql:
            msg += f" | SQL: {sql}"
        self.failures.append(msg)


def find_pg_bin(explicit: Path | None = None) -> Path:
    """Locate a directory containing `initdb` and `postgres`."""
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
        found = shutil.which(bin_name)
        if found is None:
            raise RuntimeError(
                "Could not find PostgreSQL binaries (`initdb`, `postgres`) under "
                "/usr/lib/postgresql/*/bin or PATH"
            )
    pg_path = Path(shutil.which("postgres") or "").resolve().parent
    if (pg_path / "initdb").is_file():
        return pg_path
    raise RuntimeError("`initdb` and `postgres` were not found in the same directory")


def default_server_bin(root: Path = ROOT) -> Path:
    for rel in ("target/debug/rizzdb-server", "target/release/rizzdb-server"):
        p = root / rel
        if p.is_file():
            return p
    return root / "target/debug/rizzdb-server"


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def wait_port(host: str, port: int, label: str, timeout_s: float = 15.0) -> None:
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        try:
            with socket.create_connection((host, port), timeout=0.2):
                return
        except OSError:
            time.sleep(0.05)
    raise RuntimeError(f"{label} did not listen on {host}:{port} within {timeout_s}s")


class LivePostgres:
    """Isolated temporary PostgreSQL instance shut down rapidly with SIGINT."""

    def __init__(self, pg_bin: Path) -> None:
        self.pg_bin = pg_bin
        self._tmp: tempfile.TemporaryDirectory[str] | None = None
        self._proc: subprocess.Popen[str] | None = None
        self._stderr_f: Any = None
        self.port: int = 0

    def __enter__(self) -> Self:
        self._tmp = tempfile.TemporaryDirectory(prefix="rizzdb-pg-compat-pg-")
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
        wait_port("127.0.0.1", self.port, "PostgreSQL")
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


class LiveRizzDB:
    """Isolated temporary `rizzdb-server` instance on a free loopback port."""

    def __init__(self, server_bin: Path, *, extra_args: tuple[str, ...] = ()) -> None:
        self.server_bin = server_bin
        self.extra_args = extra_args
        self._tmp: tempfile.TemporaryDirectory[str] | None = None
        self._proc: subprocess.Popen[str] | None = None
        self._stderr_f: Any = None
        self.port: int = 0

    def __enter__(self) -> Self:
        self._tmp = tempfile.TemporaryDirectory(prefix="rizzdb-pg-compat-srv-")
        root = Path(self._tmp.name)
        self.port = free_port()
        self._stderr_f = (root / "stderr.log").open("w", encoding="utf-8")
        self._proc = subprocess.Popen(
            [
                str(self.server_bin),
                "--data",
                str(root / "db"),
                "--listen",
                f"127.0.0.1:{self.port}",
                *self.extra_args,
            ],
            stdout=subprocess.DEVNULL,
            stderr=self._stderr_f,
            text=True,
        )
        wait_port("127.0.0.1", self.port, "rizzdb-server")
        return self

    def dsn(self) -> str:
        return f"host=127.0.0.1 port={self.port} user=postgres dbname=postgres"

    def is_alive(self) -> bool:
        return self._proc is not None and self._proc.poll() is None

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


_DEC_CTX = decimal.Context(prec=50)


def norm_val(v: Any) -> Any:
    """Normalize a Python DB-API value preserving distinct INT / DEC / FLT / UUID / TEXT tags."""
    if v is None:
        return ("NULL",)
    if isinstance(v, bool):
        return ("BOOL", v)
    if isinstance(v, int):
        return ("INT", v)
    if isinstance(v, decimal.Decimal):
        if v.is_nan():
            return ("DEC_NAN",)
        return ("DEC", _DEC_CTX.normalize(v))
    if isinstance(v, float):
        if math.isnan(v):
            return ("FLT_NAN",)
        if math.isinf(v):
            return ("FLT_INF", v > 0)
        fv = 0.0 if v == 0.0 else round(v, 9)
        return ("FLT", _DEC_CTX.normalize(decimal.Decimal(f"{fv:.9f}")))
    if isinstance(v, (bytes, bytearray, memoryview)):
        return ("BYTES", bytes(v))
    if isinstance(v, uuid.UUID):
        return ("UUID", str(v))
    if isinstance(v, datetime.datetime):
        if v.tzinfo is not None:
            utc_dt = v.astimezone(datetime.UTC)
            return ("TSTZ", utc_dt.isoformat(sep=" ", timespec="microseconds"))
        return ("TS", v.isoformat(sep=" ", timespec="microseconds"))
    if isinstance(v, datetime.date):
        return ("DATE", v.isoformat())
    if isinstance(v, datetime.time):
        return ("TIME", v.isoformat(timespec="microseconds"))
    if isinstance(v, datetime.timedelta):
        return ("INTERVAL", v.days, v.seconds, v.microseconds)
    if isinstance(v, list):
        return ("LIST", tuple(norm_val(x) for x in v))
    if isinstance(v, dict):
        return ("JSON", json.dumps(v, sort_keys=True))
    return ("STR", str(v))


def _norm_val_sort_key(v: tuple[Any, ...]) -> tuple[Any, ...]:
    """Type-safe, numeric-aware sort key so INT/DEC/FLT values align identically across engines."""
    tag = v[0]
    if tag == "NULL":
        return (0,)
    if tag == "BOOL":
        return (1, int(v[1]))
    if tag == "INT":
        return (2, decimal.Decimal(v[1]))
    if tag in ("DEC", "FLT"):
        return (2, v[1])
    if tag in ("DEC_NAN", "FLT_NAN"):
        return (3,)
    if tag == "FLT_INF":
        return (4, int(v[1]))
    if tag == "LIST":
        return (5, tuple(_norm_val_sort_key(x) for x in v[1]))
    return (6, tag, repr(v[1:]))


def _norm_row_sort_key(row: tuple[Any, ...]) -> tuple[tuple[Any, ...], ...]:
    return tuple(_norm_val_sort_key(c) for c in row)


def norm_rows(rows: list[tuple[Any, ...]], *, ordered: bool = True) -> list[tuple[Any, ...]]:
    out = [tuple(norm_val(c) for c in r) for r in rows]
    if not ordered:
        out.sort(key=_norm_row_sort_key)
    return out


def resolve_tie_key_indices(
    tie_keys: tuple[int | str, ...],
    col_names: tuple[str, ...] | None,
    width: int,
) -> tuple[int, ...]:
    """Resolve 1-based ordinals or column names in `-- @tie-keys=...` to 0-based indices."""
    indices: list[int] = []
    seen: set[int] = set()
    for key in tie_keys:
        if isinstance(key, int):
            idx = key - 1
            if idx < 0 or idx >= width:
                raise ValueError(
                    f"@tie-keys column ordinal {key} out of range for {width}-column result"
                )
        else:
            if col_names is None:
                raise ValueError(
                    f"@tie-keys column name {key!r} requires result column names (use 1-based ordinal)"
                )
            matches = [i for i, c in enumerate(col_names) if c.lower() == key]
            if not matches:
                raise ValueError(
                    f"@tie-keys column name {key!r} not found in result columns {list(col_names)}"
                )
            if len(matches) > 1:
                raise ValueError(
                    f"@tie-keys column name {key!r} is ambiguous across columns {list(col_names)}"
                )
            idx = matches[0]
        if idx in seen:
            raise ValueError(
                f"@tie-keys contains duplicate column reference {key!r} (resolves to column {idx + 1})"
            )
        seen.add(idx)
        indices.append(idx)
    return tuple(indices)


def norm_rows_tie_keys(
    rows: list[tuple[Any, ...]],
    key_indices: tuple[int, ...],
) -> list[tuple[Any, ...]]:
    """Preserve contiguous equal-key group order while comparing each tie group as a multiset."""
    normed = [tuple(norm_val(c) for c in r) for r in rows]
    out: list[tuple[Any, ...]] = []
    for _, grp in itertools.groupby(
        normed, key=lambda r: tuple(_norm_val_sort_key(r[i]) for i in key_indices)
    ):
        bucket = list(grp)
        bucket.sort(key=_norm_row_sort_key)
        out.extend(bucket)
    return out


_DEFAULT_RULINGS: pg_rulings.RulingLedger = pg_rulings.load_rulings(pg_rulings.DEFAULT_RULINGS_PATH)
_ACTIVE_RULINGS: pg_rulings.RulingLedger | None = None


def _get_active_rulings(rulings: pg_rulings.RulingLedger | None = None) -> pg_rulings.RulingLedger:
    if rulings is not None:
        return rulings
    if _ACTIVE_RULINGS is not None:
        return _ACTIVE_RULINGS
    return _DEFAULT_RULINGS


def _wire_oids_match(
    pg_oids: tuple[int, ...],
    rz_oids: tuple[int, ...],
    sql: str | None,
    *,
    rulings: pg_rulings.RulingLedger | None = None,
) -> str | None:
    if len(pg_oids) != len(rz_oids):
        return f"column count mismatch: PG={len(pg_oids)} vs RizzDB={len(rz_oids)}"
    ledger = _get_active_rulings(rulings)
    for idx, (p_oid, r_oid) in enumerate(zip(pg_oids, rz_oids, strict=True)):
        if p_oid == r_oid:
            continue
        if ledger.match_wire_oid(p_oid, r_oid, sql) is not None:
            continue
        return f"wire OID mismatch at col {idx}: PG={p_oid} vs RizzDB={r_oid}"
    return None


def _rows_equivalent(
    p_norm: list[tuple[Any, ...]],
    r_norm: list[tuple[Any, ...]],
    *,
    sql: str | None = None,
    rulings: pg_rulings.RulingLedger | None = None,
) -> bool:
    if p_norm == r_norm:
        return True
    if len(p_norm) != len(r_norm):
        return False
    ledger = _get_active_rulings(rulings)
    for p_row, r_row in zip(p_norm, r_norm, strict=True):
        if len(p_row) != len(r_row):
            return False
        for pc, rc in zip(p_row, r_row, strict=True):
            if pc == rc:
                continue
            if ledger.match_cell_diff(pc, rc, sql, _DEC_CTX) is not None:
                continue
            return False
    return True


def compare_query_outcome(
    pg_outcome: tuple[Any, ...],
    rz_outcome: tuple[Any, ...],
    *,
    ordered: bool = True,
    check_sqlstate: bool = False,
    sql: str | None = None,
    tie_keys: tuple[int | str, ...] | None = None,
    col_names: tuple[str, ...] | None = None,
    rulings: pg_rulings.RulingLedger | None = None,
) -> str | None:
    """Compare ('OK', rows[, oids]) or ('ERR', (sqlstate, msg)) from PG19 and RizzDB.

    Returns `None` when outcomes agree, or a human-readable diagnostic string on mismatch.
    Class XX internal errors (`XX000`, `XX001`, `XX002`, ...) are unconditionally rejected
    and can never be masked by `check_sqlstate=False` or `rulings.toml`.
    """
    pg_st, pg_val = pg_outcome[0], pg_outcome[1]
    rz_st, rz_val = rz_outcome[0], rz_outcome[1]
    if rz_st == "ERR" and pg_rulings.is_forbidden_internal_sqlstate(rz_val[0]):
        return f"forbidden RizzDB internal error {rz_val[0]!r}: {rz_val[1]}"
    if pg_st == "ERR" and pg_rulings.is_forbidden_internal_sqlstate(pg_val[0]):
        return f"unexpected PostgreSQL internal error {pg_val[0]!r}: {pg_val[1]}"
    if pg_st != rz_st:
        return f"status mismatch: PG={pg_st}({pg_val}) vs RizzDB={rz_st}({rz_val})"
    if pg_st == "ERR":
        if check_sqlstate and pg_val[0] != rz_val[0]:
            return f"SQLSTATE mismatch: PG={pg_val[0]!r} vs RizzDB={rz_val[0]!r} ({rz_val[1]})"
        return None
    if (
        len(pg_outcome) >= 3
        and len(rz_outcome) >= 3
        and pg_outcome[2] is not None
        and rz_outcome[2] is not None
    ):
        oid_diff = _wire_oids_match(pg_outcome[2], rz_outcome[2], sql, rulings=rulings)
        if oid_diff is not None:
            return oid_diff
    if tie_keys is not None and pg_val is None:
        return "@tie-keys directive used on a non-row-returning statement"
    if pg_val is not None:
        if tie_keys is not None:
            width = (
                len(pg_val[0])
                if pg_val
                else (len(rz_val[0]) if rz_val else (len(col_names) if col_names else 0))
            )
            if width > 0:
                try:
                    key_indices = resolve_tie_key_indices(tie_keys, col_names, width)
                except ValueError as exc:
                    return str(exc)
                if rz_val and len(rz_val[0]) != width:
                    return f"column count mismatch: PG={width} vs RizzDB={len(rz_val[0])}"
                p_norm = norm_rows_tie_keys(pg_val, key_indices)
                r_norm = norm_rows_tie_keys(rz_val, key_indices)
            else:
                p_norm = []
                r_norm = []
        else:
            p_norm = norm_rows(pg_val, ordered=ordered)
            r_norm = norm_rows(rz_val, ordered=ordered)
        if not _rows_equivalent(p_norm, r_norm, sql=sql, rulings=rulings):
            return f"row mismatch: PG={pg_val[:5]} (norm={p_norm[:2]}) vs RizzDB={rz_val[:5]} (norm={r_norm[:2]})"
    return None


def exec_one(psycopg_mod: Any, tuple_row: Any, dsn: str, sql: str) -> tuple[str, Any]:
    try:
        with (
            psycopg_mod.connect(dsn, autocommit=True, row_factory=tuple_row) as conn,
            conn.cursor() as cur,
        ):
            cur.execute(sql)
            if cur.description is not None:
                return ("OK", cur.fetchall())
            return ("OK", None)
    except psycopg_mod.Error as exc:
        first = str(exc).strip().splitlines()[0] if str(exc).strip() else ""
        return ("ERR", (exc.sqlstate, first))


def exec_one_typed(
    psycopg_mod: Any,
    tuple_row: Any,
    dsn: str,
    sql: str,
    params: tuple[Any, ...] | None = None,
) -> tuple[Any, ...]:
    try:
        with (
            psycopg_mod.connect(
                dsn, autocommit=True, prepare_threshold=None, row_factory=tuple_row
            ) as conn,
            conn.cursor() as cur,
        ):
            if params is None:
                cur.execute(sql)
            else:
                cur.execute(sql, params)
            if cur.description is not None:
                oids = tuple(col.type_code for col in cur.description)
                return ("OK", cur.fetchall(), oids)
            return ("OK", None, None)
    except psycopg_mod.Error as exc:
        first = str(exc).strip().splitlines()[0] if str(exc).strip() else ""
        return ("ERR", (exc.sqlstate, first))


def run_pg_regress(
    psycopg_mod: Any,
    tuple_row: Any,
    pg_dsn: str,
    rizz_dsn: str,
    *,
    regress_dir: Path | None = None,
    file_filter: list[str] | None = None,
) -> SuiteResult:
    res = SuiteResult(name="pg-regress")
    t0 = time.monotonic()

    def check(
        label: str,
        sql: str,
        *,
        ordered: bool = True,
        check_sqlstate: bool = False,
    ) -> None:
        pg_out = exec_one(psycopg_mod, tuple_row, pg_dsn, sql)
        rz_out = exec_one(psycopg_mod, tuple_row, rizz_dsn, sql)
        diff = compare_query_outcome(
            pg_out, rz_out, ordered=ordered, check_sqlstate=check_sqlstate, sql=sql
        )
        if diff is None:
            res.ok()
        else:
            res.fail(label, diff, sql)

    # 1. Numeric / Int8 / Float8 / Decimal (up to 38 digits)
    scalar_numeric = [
        ("int8_overflow_add", "SELECT 9223372036854775807 + 1", True),
        ("int8_overflow_sub", "SELECT -9223372036854775807 - 2", True),
        ("int8_overflow_mul", "SELECT 9223372036854775807 * 2", True),
        ("int8_div_zero", "SELECT 1 / 0", True),
        ("int8_mod_zero", "SELECT 1 % 0", True),
        ("int8_neg_mod", "SELECT -7 % 3, 7 % -3, -7 % -3", False),
        ("int8_neg_div", "SELECT -7 / 3, 7 / -3, -7 / -3", False),
        ("int8_min_div_neg1", "SELECT (-9223372036854775807 - 1) / -1", True),
        ("int8_min_negate", "SELECT -(-9223372036854775807 - 1)", True),
        ("float8_div_zero", "SELECT 1.0::float8 / 0.0::float8", True),
        ("float8_neg_zero_eq", "SELECT (-0.0::float8) = (0.0::float8)", False),
        ("dec_basic_arith", "SELECT 0.1 + 0.2 = 0.3", False),
        ("dec_mul_scale", "SELECT 1.25 * 2.40", False),
        ("dec_div_exact", "SELECT 1.00 / 4.00", False),
        ("dec_div_zero", "SELECT 1.50 / 0.00", True),
        ("dec_neg_mod", "SELECT -5.5 % 2.0, 5.5 % -2.0", False),
        (
            "dec_round_half_away",
            "SELECT ROUND(2.5), ROUND(-2.5), ROUND(2.55, 1), ROUND(-2.55, 1)",
            False,
        ),
        ("dec_compare_int", "SELECT 1.00 = 1, 1.50 > 1, 1.50 < 2", False),
        ("dec_compare_float", "SELECT 1.5::numeric = 1.5::float8", False),
        ("dec_cast_text", "SELECT '123.45'::numeric(10,2), '-0.05'::numeric(10,2)", False),
        ("dec_exact_53bit_lit", "SELECT 90071992547409.92 = 90071992547409.93", False),
        (
            "dec_precision_25",
            "SELECT 12345678901234567890.12345::numeric(25,5) + 0.87655::numeric(25,5)",
            False,
        ),
        (
            "dec_precision_38",
            "SELECT 99999999999999999999999999999999999998::numeric(38,0) + 1",
            False,
        ),
        ("dec_unary_minus", "SELECT -(1.25::numeric(10,2))", False),
    ]
    for label, sql, check_ss in scalar_numeric:
        check(f"numeric/{label}", sql, check_sqlstate=check_ss)

    # 2. 3VL / Boolean / IS [NOT] DISTINCT FROM
    bool_cases = [
        (
            "3vl_and_or",
            "SELECT NULL AND FALSE, NULL AND TRUE, NULL OR TRUE, NULL OR FALSE, NOT NULL",
        ),
        ("in_with_null", "SELECT 1 IN (1, NULL), 2 IN (1, NULL), NULL IN (1, 2)"),
        ("not_in_with_null", "SELECT 1 NOT IN (1, NULL), 2 NOT IN (1, NULL), NULL NOT IN (1, 2)"),
        (
            "between_with_null",
            "SELECT 5 BETWEEN NULL AND 10, 5 BETWEEN 6 AND NULL, 5 BETWEEN 1 AND NULL, 5 NOT BETWEEN 6 AND NULL",
        ),
        ("case_null_when_null", "SELECT CASE NULL WHEN NULL THEN 1 ELSE 2 END"),
        (
            "coalesce_nullif",
            "SELECT COALESCE(NULL, NULL, 42), NULLIF(1, 1), NULLIF(1, 2), NULLIF(NULL, 1)",
        ),
        (
            "is_distinct_from",
            (
                "SELECT NULL IS DISTINCT FROM NULL, NULL IS NOT DISTINCT FROM NULL, "
                "1 IS DISTINCT FROM NULL, 1 IS DISTINCT FROM 1, 1 IS DISTINCT FROM 1.0, 1 IS NOT DISTINCT FROM 2"
            ),
        ),
        ("null_eq_ne", "SELECT NULL = NULL, NULL <> NULL, NULL < 1"),
        (
            "is_true_false",
            "SELECT NULL IS TRUE, NULL IS NOT TRUE, NULL IS FALSE, NULL IS NOT FALSE, TRUE IS TRUE",
        ),
    ]
    for label, sql in bool_cases:
        check(f"3vl/{label}", sql)

    # 3. Strings / POSIX regex / Date / Timestamp / JSON
    scalar_cases = [
        ("str_concat_null", "SELECT 'a' || NULL, NULL || 'b', 'a' || ''", False),
        ("str_utf8_len", "SELECT LENGTH('žluťoučký'), SUBSTRING('žluťoučký', 2, 3)", False),
        (
            "str_like_escape",
            r"SELECT 'a%b' LIKE 'a\%b' ESCAPE '\', 'axb' LIKE 'a\%b' ESCAPE '\'",
            False,
        ),
        ("str_ilike_null", "SELECT 'ABC' ILIKE 'abc', 'ABC' ILIKE NULL, NULL ILIKE 'abc'", False),
        (
            "str_regex_ops",
            "SELECT 'hello123' ~ '^[a-z]+[0-9]+$', 'Hello' ~* '^hello$', 'abc' !~ '[0-9]'",
            False,
        ),
        ("str_regex_invalid_brackets", "SELECT 'abc' ~ '[unclosed'", True),
        ("str_regex_invalid_parens", "SELECT 'abc' ~ '(unclosed'", True),
        ("str_regex_invalid_quantifier", "SELECT 'abc' ~ '*a'", True),
        ("str_regex_invalid_range", "SELECT 'abc' ~ '[z-a]'", True),
        ("str_regex_leading_rbracket", "SELECT 'a' ~ '[]a]', 'b' ~ '[^]a]'", False),
        (
            "str_trim_ltrim_rtrim",
            "SELECT TRIM('  hi  '), LTRIM('  hi  '), RTRIM('  hi  '), LTRIM('xxhi', 'x'), RTRIM('hixx', 'x')",
            False,
        ),
        (
            "str_position",
            "SELECT POSITION('bc' IN 'abcd'), POSITION('' IN 'abc'), POSITION('é' IN 'aéb'), POSITION('z' IN 'abc')",
            False,
        ),
        ("date_valid_leap", "SELECT DATE '2000-02-29', DATE '2024-02-29'", False),
        ("date_invalid_nonleap", "SELECT DATE '1900-02-29'", False),
        ("date_invalid_day", "SELECT DATE '2024-02-30'", False),
        (
            "date_extract",
            "SELECT EXTRACT(YEAR FROM DATE '2024-03-15'), EXTRACT(MONTH FROM DATE '2024-03-15'), EXTRACT(DAY FROM DATE '2024-03-15')",
            False,
        ),
        (
            "ts_extract_trunc",
            "SELECT DATE_TRUNC('day', TIMESTAMP '2024-03-15 14:35:22'), EXTRACT(HOUR FROM TIMESTAMP '2024-03-15 14:35:22')",
            False,
        ),
        (
            "json_ops",
            """SELECT '{"a":1,"b":null,"c":{"d":"hi"},"e":[10,20]}'::json -> 'a', '{"a":1,"b":null,"c":{"d":"hi"}}'::json ->> 'b', '{"a":1,"b":null}'::json ->> 'missing', '{"c":{"d":"hi"}}'::json -> 'c' ->> 'd'""",
            False,
        ),
        (
            "json_null_vs_sql_null",
            """SELECT ('{"b":null}'::json -> 'b') IS NULL, ('{"b":null}'::json ->> 'b') IS NULL""",
            False,
        ),
        (
            "json_array_idx",
            """SELECT '[10,20,30]'::json ->> 1, '[10,20,30]'::json ->> -1, '[10,20,30]'::json -> 5, '[null]'::json ->> 0, ('[null]'::json -> 0) IS NULL, '{"a":1}'::json ->> 0""",
            False,
        ),
    ]
    for label, sql, check_ss in scalar_cases:
        check(f"scalars/{label}", sql, check_sqlstate=check_ss)

    # 4. Tables across both `row` and `column` storage (constraints, DDL preservation, joins, aggs, ORDER BY NULLS, ON CONFLICT)
    for storage in ("row", "column"):
        suf = f"_{storage}"
        with_clause = f" WITH (storage = '{storage}')"
        pg_setup = [
            f"DROP TABLE IF EXISTS child{suf}, parent{suf}, items{suf}, ddl_t{suf} CASCADE",
            f"CREATE TABLE parent{suf} (id BIGINT PRIMARY KEY, code TEXT UNIQUE, val BIGINT CHECK (val > 0), d NUMERIC(10,2) DEFAULT 1.50)",
            f"CREATE TABLE child{suf} (cid BIGINT PRIMARY KEY, pid BIGINT REFERENCES parent{suf}(id) ON DELETE CASCADE, note TEXT)",
            f"CREATE TABLE items{suf} (id BIGINT PRIMARY KEY, grp TEXT, x BIGINT, y NUMERIC(10,2))",
            f"CREATE TABLE ddl_t{suf} (id BIGINT PRIMARY KEY, code TEXT UNIQUE, qty BIGINT NOT NULL DEFAULT 7 CHECK (qty > 0))",
            f"INSERT INTO parent{suf} (id, code, val) VALUES (1, 'a', 10), (2, NULL, 20), (3, NULL, NULL)",
            f"INSERT INTO child{suf} VALUES (10, 1, 'c1'), (11, 1, 'c2'), (12, NULL, 'orphan_null')",
            f"INSERT INTO items{suf} VALUES (1, 'g1', 10, 1.50), (2, 'g1', NULL, 2.50), (3, 'g2', 30, NULL), (4, NULL, 40, 4.00), (5, NULL, NULL, NULL)",
            f"INSERT INTO ddl_t{suf} (id, code) VALUES (1, 'u1')",
        ]
        rz_setup = [
            f"DROP TABLE IF EXISTS child{suf}",
            f"DROP TABLE IF EXISTS parent{suf}",
            f"DROP TABLE IF EXISTS items{suf}",
            f"DROP TABLE IF EXISTS ddl_t{suf}",
            f"CREATE TABLE parent{suf} (id BIGINT PRIMARY KEY, code TEXT UNIQUE, val BIGINT CHECK (val > 0), d NUMERIC(10,2) DEFAULT 1.50){with_clause}",
            f"CREATE TABLE child{suf} (cid BIGINT PRIMARY KEY, pid BIGINT REFERENCES parent{suf}(id) ON DELETE CASCADE, note TEXT){with_clause}",
            f"CREATE TABLE items{suf} (id BIGINT PRIMARY KEY, grp TEXT, x BIGINT, y NUMERIC(10,2)){with_clause}",
            f"CREATE TABLE ddl_t{suf} (id BIGINT PRIMARY KEY, code TEXT UNIQUE, qty BIGINT NOT NULL DEFAULT 7 CHECK (qty > 0)){with_clause}",
            f"INSERT INTO parent{suf} (id, code, val) VALUES (1, 'a', 10), (2, NULL, 20), (3, NULL, NULL)",
            f"INSERT INTO child{suf} VALUES (10, 1, 'c1'), (11, 1, 'c2'), (12, NULL, 'orphan_null')",
            f"INSERT INTO items{suf} VALUES (1, 'g1', 10, 1.50), (2, 'g1', NULL, 2.50), (3, 'g2', 30, NULL), (4, NULL, 40, 4.00), (5, NULL, NULL, NULL)",
            f"INSERT INTO ddl_t{suf} (id, code) VALUES (1, 'u1')",
        ]
        setup_ok = True
        for st_sql in pg_setup:
            st, val = exec_one(psycopg_mod, tuple_row, pg_dsn, st_sql)
            if st != "OK":
                res.fail(f"tbl-{storage}/pg-setup", str(val), st_sql)
                setup_ok = False
                break
        if setup_ok:
            for st_sql in rz_setup:
                st, val = exec_one(psycopg_mod, tuple_row, rizz_dsn, st_sql)
                if st != "OK":
                    res.fail(f"tbl-{storage}/rizz-setup", str(val), st_sql)
                    setup_ok = False
                    break
        if not setup_ok:
            continue

        tbl_cases: list[tuple[str, str, bool, bool]] = [
            (
                "check_allows_null_and_default",
                f"SELECT id, code, val, d FROM parent{suf} ORDER BY id",
                True,
                False,
            ),
            (
                "unique_allows_multi_null",
                f"SELECT COUNT(*) FROM parent{suf} WHERE code IS NULL",
                True,
                False,
            ),
            (
                "check_rejects_zero",
                f"INSERT INTO parent{suf} (id, code, val) VALUES (99, 'z', 0)",
                True,
                True,
            ),
            (
                "unique_rejects_dup",
                f"INSERT INTO parent{suf} (id, code, val) VALUES (98, 'a', 5)",
                True,
                True,
            ),
            ("fk_rejects_missing", f"INSERT INTO child{suf} VALUES (99, 999, 'bad')", True, True),
            # DDL constraint preservation across TRUNCATE & RENAME COLUMN:
            ("truncate_ddl_t", f"TRUNCATE TABLE ddl_t{suf}", True, False),
            (
                "post_truncate_default",
                f"INSERT INTO ddl_t{suf} (id, code) VALUES (10, 'k1') RETURNING id, qty",
                True,
                False,
            ),
            (
                "post_truncate_check_reject",
                f"INSERT INTO ddl_t{suf} (id, code, qty) VALUES (11, 'k2', -1)",
                True,
                True,
            ),
            (
                "post_truncate_unique_reject",
                f"INSERT INTO ddl_t{suf} (id, code, qty) VALUES (12, 'k1', 5)",
                True,
                True,
            ),
            (
                "rename_col_check",
                f"ALTER TABLE ddl_t{suf} RENAME COLUMN qty TO amount",
                True,
                False,
            ),
            (
                "post_rename_check_reject",
                f"INSERT INTO ddl_t{suf} (id, code, amount) VALUES (13, 'k3', 0)",
                True,
                True,
            ),
            (
                "post_rename_valid_insert",
                f"INSERT INTO ddl_t{suf} (id, code, amount) VALUES (14, 'k4', 9) RETURNING id, amount",
                True,
                False,
            ),
            # Aggregates, joins, subqueries, UNION, ORDER BY NULLS:
            (
                "agg_empty_set",
                f"SELECT COUNT(*), COUNT(x), SUM(x), MIN(x), MAX(x), AVG(x) FROM items{suf} WHERE id < 0",
                True,
                False,
            ),
            (
                "agg_all_null",
                f"SELECT COUNT(*), COUNT(x), SUM(x), MIN(x), MAX(x) FROM items{suf} WHERE id IN (2, 5)",
                True,
                False,
            ),
            (
                "agg_group_by_null",
                f"SELECT grp, COUNT(*), COUNT(x), SUM(x), SUM(y) FROM items{suf} GROUP BY grp ORDER BY grp",
                True,
                False,
            ),
            (
                "agg_count_distinct_null",
                f"SELECT COUNT(DISTINCT grp), COUNT(DISTINCT x) FROM items{suf}",
                True,
                False,
            ),
            (
                "agg_having_unselected",
                f"SELECT grp FROM items{suf} GROUP BY grp HAVING COUNT(*) >= 2 ORDER BY grp NULLS LAST",
                True,
                False,
            ),
            (
                "distinct_nulls_first",
                f"SELECT DISTINCT grp FROM items{suf} ORDER BY grp NULLS FIRST",
                True,
                False,
            ),
            (
                "order_default_asc",
                f"SELECT id, x FROM items{suf} ORDER BY x ASC, id ASC",
                True,
                False,
            ),
            (
                "order_default_desc",
                f"SELECT id, x FROM items{suf} ORDER BY x DESC, id ASC",
                True,
                False,
            ),
            (
                "order_desc_nulls_last",
                f"SELECT id, x FROM items{suf} ORDER BY x DESC NULLS LAST, id ASC",
                True,
                False,
            ),
            (
                "order_asc_nulls_first",
                f"SELECT id, x FROM items{suf} ORDER BY x ASC NULLS FIRST, id ASC",
                True,
                False,
            ),
            (
                "left_join_on_vs_where",
                f"SELECT p.id, c.cid FROM parent{suf} p LEFT JOIN child{suf} c ON p.id = c.pid AND c.cid = 10 ORDER BY p.id, c.cid",
                True,
                False,
            ),
            (
                "left_join_null_key",
                f"SELECT c.cid, p.id FROM child{suf} c LEFT JOIN parent{suf} p ON c.pid = p.id ORDER BY c.cid",
                True,
                False,
            ),
            (
                "subq_scalar_zero_rows",
                f"SELECT id, (SELECT MAX(cid) FROM child{suf} c WHERE c.pid = p.id) FROM parent{suf} p ORDER BY id",
                True,
                False,
            ),
            (
                "subq_scalar_multi_row_21000",
                f"SELECT (SELECT cid FROM child{suf} WHERE pid = 1)",
                True,
                True,
            ),
            (
                "subq_not_in_with_null",
                f"SELECT id FROM parent{suf} WHERE id NOT IN (SELECT pid FROM child{suf}) ORDER BY id",
                True,
                False,
            ),
            (
                "subq_not_exists_with_null",
                f"SELECT id FROM parent{suf} p WHERE NOT EXISTS (SELECT 1 FROM child{suf} c WHERE c.pid = p.id) ORDER BY id",
                True,
                False,
            ),
            (
                "union_dedup_nulls",
                f"SELECT grp FROM items{suf} UNION SELECT code FROM parent{suf}",
                False,
                False,
            ),
            (
                "union_all_type_coerce",
                f"SELECT x FROM items{suf} WHERE id = 1 UNION ALL SELECT y FROM items{suf} WHERE id = 1",
                False,
                False,
            ),
            ("limit_zero", f"SELECT id FROM items{suf} ORDER BY id LIMIT 0", True, False),
            ("limit_neg_err", f"SELECT id FROM items{suf} ORDER BY id LIMIT -1", True, False),
            ("offset_neg_err", f"SELECT id FROM items{suf} ORDER BY id OFFSET -1", True, False),
            (
                "offset_past_end",
                f"SELECT id FROM items{suf} ORDER BY id LIMIT 10 OFFSET 100",
                True,
                False,
            ),
            (
                "cte_chained",
                f"WITH a AS (SELECT id, x FROM items{suf} WHERE x IS NOT NULL), b AS (SELECT SUM(x) AS s FROM a) SELECT s FROM b",
                True,
                False,
            ),
            # ON CONFLICT + RETURNING + 21000 same-batch duplicate update:
            (
                "on_conflict_do_nothing_returning",
                f"INSERT INTO parent{suf} (id, code, val) VALUES (1, 'x', 5), (4, 'd', 40) ON CONFLICT (id) DO NOTHING RETURNING id, code",
                True,
                False,
            ),
            (
                "on_conflict_do_update_where_returning",
                f"INSERT INTO parent{suf} (id, code, val) VALUES (1, 'a', 99), (4, 'd', 5) ON CONFLICT (id) DO UPDATE SET val = EXCLUDED.val WHERE parent{suf}.val < EXCLUDED.val RETURNING id, val",
                True,
                False,
            ),
            (
                "on_conflict_same_batch_do_nothing",
                f"INSERT INTO parent{suf} (id, code, val) VALUES (5, 'e1', 50), (5, 'e2', 60) ON CONFLICT (id) DO NOTHING RETURNING id, code",
                True,
                False,
            ),
            (
                "on_conflict_same_batch_do_update_21000",
                f"INSERT INTO parent{suf} (id, code, val) VALUES (6, 'f1', 50), (6, 'f2', 60) ON CONFLICT (id) DO UPDATE SET val = EXCLUDED.val",
                True,
                True,
            ),
            (
                "on_conflict_by_unique_col",
                f"INSERT INTO parent{suf} (id, code, val) VALUES (7, 'a', 77) ON CONFLICT (code) DO UPDATE SET val = EXCLUDED.val RETURNING id, code, val",
                True,
                False,
            ),
            (
                "update_returning_expr",
                f"UPDATE items{suf} SET x = COALESCE(x, 0) + 1 WHERE id IN (1, 2) RETURNING id, x",
                False,
                False,
            ),
            (
                "delete_cascade_returning",
                f"DELETE FROM parent{suf} WHERE id = 1 RETURNING id",
                True,
                False,
            ),
            (
                "verify_cascade_deleted_children",
                f"SELECT cid FROM child{suf} ORDER BY cid",
                True,
                False,
            ),
        ]
        for label, sql, ordered, check_ss in tbl_cases:
            check(f"tbl-{storage}/{label}", sql, ordered=ordered, check_sqlstate=check_ss)

    # 5. COPY FROM STDIN edge cases & error atomicity
    copy_cases = [
        (
            "copy_csv_quotes_and_newlines",
            "csv",
            '1,"hello, ""world""",10\n2,"line1\nline2",20\n3,,\n',
        ),
        ("copy_csv_crlf", "csv", "1,alpha,10\r\n2,beta,20\r\n"),
        (
            "copy_text_escapes_null",
            "text",
            "1\thello\\tworld\t10\n2\t\\N\t\\N\n3\tline1\\nline2\t30\n",
        ),
        ("copy_midstream_bad_int_atomic", "csv", "1,ok,10\n2,bad,notanint\n3,never,30\n"),
        ("copy_midstream_check_fail_atomic", "csv", "1,ok,10\n2,bad,-5\n"),
    ]
    for label, fmt, payload in copy_cases:
        for dsn in (pg_dsn, rizz_dsn):
            exec_one(psycopg_mod, tuple_row, dsn, "DROP TABLE IF EXISTS copy_t")
            exec_one(
                psycopg_mod,
                tuple_row,
                dsn,
                "CREATE TABLE copy_t (id BIGINT PRIMARY KEY, s TEXT, v BIGINT CHECK (v > 0))",
            )
        copy_sql = f"COPY copy_t FROM STDIN WITH (FORMAT {fmt})"

        def do_copy(dsn: str, stmt: str = copy_sql, data: str = payload) -> tuple[str, Any]:
            try:
                with psycopg_mod.connect(dsn, autocommit=True, row_factory=tuple_row) as conn:
                    with conn.cursor() as cur, cur.copy(stmt) as cp:
                        cp.write(data)
                    rows = conn.execute("SELECT id, s, v FROM copy_t ORDER BY id").fetchall()
                return ("OK", rows)
            except psycopg_mod.Error as exc:
                with psycopg_mod.connect(dsn, autocommit=True, row_factory=tuple_row) as conn:
                    rows = conn.execute("SELECT id, s, v FROM copy_t ORDER BY id").fetchall()
                return ("ERR", (exc.sqlstate, rows))

        pg_out = do_copy(pg_dsn)
        rz_out = do_copy(rizz_dsn)
        if pg_out[0] != rz_out[0]:
            res.fail(f"copy/{label}", f"status mismatch: PG={pg_out} vs RizzDB={rz_out}", copy_sql)
        elif pg_out[0] == "OK":
            if norm_rows(pg_out[1]) != norm_rows(rz_out[1]):
                res.fail(
                    f"copy/{label}",
                    f"data mismatch: PG={pg_out[1]} vs RizzDB={rz_out[1]}",
                    copy_sql,
                )
            else:
                res.ok()
        elif pg_out[1][1] != rz_out[1][1]:
            res.fail(
                f"copy/{label}",
                f"error atomicity mismatch: PG rows={pg_out[1][1]} vs RizzDB rows={rz_out[1][1]}",
                copy_sql,
            )
        else:
            res.ok()

    regress_root = regress_dir if regress_dir is not None else (ROOT / "tests" / "pg_regress")
    if regress_root.is_dir():
        file_outcomes = pg_regress_runner.run_pg_regress_suite(
            regress_root,
            psycopg_mod,
            tuple_row,
            pg_dsn,
            rizz_dsn,
            compare_query_outcome,
            res,
            ROOT,
            file_filter=file_filter,
        )
        res.details["pg_regress_files"] = [asdict(fo) for fo in file_outcomes]
        res.details["pg_regress_skipped_tags"] = sum(fo.skipped for fo in file_outcomes)

    res.duration_s = time.monotonic() - t0
    return res


def run_tlp_4way(
    psycopg_mod: Any,
    tuple_row: Any,
    pg_dsn: str,
    rizz_dsn: str,
    *,
    seed: int,
    num_queries: int,
) -> SuiteResult:
    res = SuiteResult(name="tlp-4way")
    t0 = time.monotonic()
    rng = random.Random(seed)

    with psycopg_mod.connect(pg_dsn, autocommit=True) as conn:
        conn.execute("DROP TABLE IF EXISTS t_base")
        conn.execute(
            "CREATE TABLE t_base ("
            "id BIGINT PRIMARY KEY, a BIGINT, b TEXT, c NUMERIC(10,2), "
            "d BOOLEAN, k BIGINT NOT NULL, tag TEXT NOT NULL)"
        )
    with psycopg_mod.connect(rizz_dsn, autocommit=True) as conn:
        for tbl, storage in (("t_row_plain", "row"), ("t_row_idx", "row"), ("t_col_idx", "column")):
            conn.execute(f"DROP TABLE IF EXISTS {tbl}")
            conn.execute(
                f"CREATE TABLE {tbl} ("
                "id BIGINT PRIMARY KEY, a BIGINT, b TEXT, c NUMERIC(10,2), "
                f"d BOOLEAN, k BIGINT NOT NULL, tag TEXT NOT NULL) WITH (storage = '{storage}')"
            )
        conn.execute("CREATE INDEX idx_row_a_c ON t_row_idx USING ORDERED (a ASC, c DESC, id ASC)")
        conn.execute("CREATE INDEX idx_row_bm ON t_row_idx USING BITMAP (tag, k BANDS (0, 10, 50))")
        conn.execute("CREATE INDEX idx_col_a_c ON t_col_idx USING ORDERED (a ASC, c DESC, id ASC)")
        conn.execute("CREATE INDEX idx_col_bm ON t_col_idx USING BITMAP (tag, k BANDS (0, 10, 50))")

    a_pool = [None, -100, -1, 0, 1, 5, 10, 25, 50, 100]
    b_pool = [None, "", "a", "A", "ab", "b%", "foo_bar", "žluť"]
    c_pool = [None, "-10.50", "-0.01", "0.00", "0.01", "1.50", "10.00", "99.99"]
    d_pool = [None, True, False]
    k_pool = [-10, 0, 5, 10, 25, 50, 100]
    tag_pool = ["red", "blue", "green", ""]
    rows_data = [
        (
            i,
            rng.choice(a_pool),
            rng.choice(b_pool),
            rng.choice(c_pool),
            rng.choice(d_pool),
            rng.choice(k_pool),
            rng.choice(tag_pool),
        )
        for i in range(1, 81)
    ]

    for dsn, tables in (
        (pg_dsn, ["t_base"]),
        (rizz_dsn, ["t_row_plain", "t_row_idx", "t_col_idx"]),
    ):
        with psycopg_mod.connect(dsn, autocommit=True) as conn:
            for tbl in tables:
                with conn.cursor() as cur:
                    for row in rows_data:
                        cur.execute(f"INSERT INTO {tbl} VALUES (%s, %s, %s, %s, %s, %s, %s)", row)

    atoms = [
        "a > 0",
        "a >= 10",
        "a < 50",
        "a = 0",
        "a <> 10",
        "a IS NULL",
        "a IS NOT NULL",
        "a IS DISTINCT FROM 10",
        "a IN (0, 10, 50)",
        "a IN (0, NULL)",
        "a NOT IN (0, NULL)",
        "a BETWEEN 0 AND 25",
        "b = 'a'",
        "b LIKE 'a%'",
        "b ILIKE 'a%'",
        "b IS NULL",
        "c > 0.00",
        "c = 0.00",
        "c >= 1.50",
        "c IS NULL",
        "d = TRUE",
        "d = FALSE",
        "d IS NULL",
        "tag = 'red'",
        "tag IN ('red', 'blue')",
        "k >= 10",
        "k < 50",
        "COALESCE(a, 0) > 5",
        "(a + 1) > 10",
        "CASE WHEN d THEN a > 0 ELSE c > 0.00 END",
    ]

    def rand_pred(depth: int = 0) -> str:
        if depth >= 2 or rng.random() < 0.35:
            p = rng.choice(atoms)
            return f"(NOT ({p}))" if rng.random() < 0.25 else f"({p})"
        op = rng.choice(("AND", "OR"))
        return f"({rand_pred(depth + 1)} {op} {rand_pred(depth + 1)})"

    with (
        psycopg_mod.connect(pg_dsn, autocommit=True, row_factory=tuple_row) as pg_c,
        psycopg_mod.connect(rizz_dsn, autocommit=True, row_factory=tuple_row) as rz_c,
    ):
        for i in range(num_queries):
            pred = rand_pred()
            for tbl in ("t_row_idx", "t_col_idx"):
                try:
                    c_all = rz_c.execute(f"SELECT COUNT(*) FROM {tbl}").fetchone()[0]
                    c_t = rz_c.execute(f"SELECT COUNT(*) FROM {tbl} WHERE {pred}").fetchone()[0]
                    c_f = rz_c.execute(f"SELECT COUNT(*) FROM {tbl} WHERE NOT ({pred})").fetchone()[
                        0
                    ]
                    c_n = rz_c.execute(
                        f"SELECT COUNT(*) FROM {tbl} WHERE ({pred}) IS NULL"
                    ).fetchone()[0]
                    if c_t + c_f + c_n != c_all:
                        res.fail(
                            f"tlp/{tbl}/{i}",
                            f"seed={seed} total={c_all} != T({c_t})+F({c_f})+NULL({c_n})",
                            f"WHERE {pred}",
                        )
                    else:
                        res.ok()
                except psycopg_mod.Error as exc:
                    res.fail(f"tlp-err/{tbl}/{i}", f"seed={seed} {exc}", f"WHERE {pred}")

            q_templates = (
                f"SELECT id, a, b, c, d FROM {{tbl}} WHERE {pred} ORDER BY id",
                f"SELECT b, COUNT(*), SUM(a), SUM(c) FROM {{tbl}} WHERE {pred} GROUP BY b ORDER BY b",
                f"SELECT id, a, c FROM {{tbl}} WHERE {pred} ORDER BY a DESC, c ASC, id ASC LIMIT 12",
                f"SELECT id, a, c FROM {{tbl}} WHERE {pred} ORDER BY a ASC NULLS FIRST, c DESC NULLS LAST, id ASC LIMIT 10",
            )
            q_tpl = q_templates[i % len(q_templates)]
            try:
                pg_res = norm_rows(pg_c.execute(q_tpl.format(tbl="t_base")).fetchall())
                r_plain = norm_rows(rz_c.execute(q_tpl.format(tbl="t_row_plain")).fetchall())
                r_idx = norm_rows(rz_c.execute(q_tpl.format(tbl="t_row_idx")).fetchall())
                c_idx = norm_rows(rz_c.execute(q_tpl.format(tbl="t_col_idx")).fetchall())
                if r_plain == r_idx == c_idx and _rows_equivalent(pg_res, r_plain, sql=q_tpl):
                    res.ok()
                else:
                    res.fail(
                        f"4way/{i}",
                        f"seed={seed} PG={pg_res[:3]} row={r_plain[:3]} row_idx={r_idx[:3]} col_idx={c_idx[:3]}",
                        q_tpl.format(tbl="t"),
                    )
            except psycopg_mod.Error as exc:
                res.fail(f"4way-err/{i}", f"seed={seed} {exc}", q_tpl.format(tbl="t"))

    sqlancer_oracles.run_norec_oracle(
        psycopg_mod,
        tuple_row,
        pg_dsn,
        rizz_dsn,
        res,
        seed=seed,
        num_queries=max(20, num_queries // 2),
    )
    sqlancer_oracles.run_dqe_oracle(
        psycopg_mod,
        tuple_row,
        pg_dsn,
        rizz_dsn,
        norm_rows,
        res,
        seed=seed,
        num_cases=max(10, num_queries // 3),
    )
    sqlancer_oracles.run_join_having_distinct_tlp(
        psycopg_mod,
        tuple_row,
        pg_dsn,
        rizz_dsn,
        norm_rows,
        res,
        seed=seed,
        num_queries=max(16, num_queries // 3),
        rows_eq_fn=lambda p, r: _rows_equivalent(p, r, sql="SELECT SUM(x), AVG(x)"),
    )

    res.duration_s = time.monotonic() - t0
    return res


def run_isolation(
    psycopg_mod: Any,
    rizz_dsn: str,
    *,
    tuple_row: Any = None,
    pg_dsn: str | None = None,
    iso_dir: Path | None = None,
    server_bin: Path | None = None,
    seed: int = 20261211,
) -> SuiteResult:
    res = SuiteResult(name="isolation")
    t0 = time.monotonic()

    # Hermitage SI anomaly checks (G0, G1a, G1b, G1c, PMP, OTV, P4, G-single, G2-item, G2,
    # FOR UPDATE, FOR SHARE) run below via `hermitage_elle.run_hermitage_suite` on both `row`
    # and `column` storages.

    # Concurrent parent DELETE vs. child INSERT across RESTRICT, CASCADE, SET NULL & row/column
    for storage in ("row", "column"):
        for action in ("RESTRICT", "CASCADE", "SET NULL"):
            for parent_first in (True, False):
                with psycopg_mod.connect(rizz_dsn, autocommit=True) as c:
                    c.execute("DROP TABLE IF EXISTS iso_child")
                    c.execute("DROP TABLE IF EXISTS iso_parent")
                    c.execute(
                        f"CREATE TABLE iso_parent (id BIGINT PRIMARY KEY, name TEXT) WITH (storage = '{storage}')"
                    )
                    c.execute(
                        f"CREATE TABLE iso_child (cid BIGINT PRIMARY KEY, "
                        f"pid BIGINT REFERENCES iso_parent(id) ON DELETE {action}) WITH (storage = '{storage}')"
                    )
                    c.execute("INSERT INTO iso_parent VALUES (1, 'p1')")

                with (
                    psycopg_mod.connect(rizz_dsn, autocommit=False) as c1,
                    psycopg_mod.connect(rizz_dsn, autocommit=False) as c2,
                ):
                    _ = c1.execute("SELECT id FROM iso_parent WHERE id = 1").fetchall()
                    _ = c2.execute("SELECT id FROM iso_parent WHERE id = 1").fetchall()
                    c1.execute("DELETE FROM iso_parent WHERE id = 1")
                    c2.execute("INSERT INTO iso_child VALUES (100, 1)")
                    first, second = (c1, c2) if parent_first else (c2, c1)
                    first.commit()
                    try:
                        second.commit()
                    except psycopg_mod.Error:
                        second.rollback()

                with psycopg_mod.connect(rizz_dsn, autocommit=True) as c:
                    parents = {r[0] for r in c.execute("SELECT id FROM iso_parent").fetchall()}
                    children = c.execute("SELECT cid, pid FROM iso_child").fetchall()
                dangling = [ch for ch in children if ch[1] is not None and ch[1] not in parents]
                if not dangling:
                    res.ok()
                else:
                    res.fail(
                        f"concurrent-fk/{storage}/{action}/parent_first={parent_first}",
                        f"dangling FK rows={dangling}, parents={parents}",
                    )

    # Concurrent UNIQUE secondary index inserts across row & column
    for storage in ("row", "column"):
        with psycopg_mod.connect(rizz_dsn, autocommit=True) as c:
            c.execute("DROP TABLE IF EXISTS iso_uniq")
            c.execute(
                f"CREATE TABLE iso_uniq (id BIGINT PRIMARY KEY, email TEXT UNIQUE) WITH (storage = '{storage}')"
            )
        with (
            psycopg_mod.connect(rizz_dsn, autocommit=False) as c1,
            psycopg_mod.connect(rizz_dsn, autocommit=False) as c2,
        ):
            _ = c1.execute("SELECT COUNT(*) FROM iso_uniq").fetchone()
            _ = c2.execute("SELECT COUNT(*) FROM iso_uniq").fetchone()
            c1.execute("INSERT INTO iso_uniq VALUES (1, 'dup@example.com')")
            c2.execute("INSERT INTO iso_uniq VALUES (2, 'dup@example.com')")
            c1.commit()
            try:
                c2.commit()
            except psycopg_mod.Error:
                c2.rollback()
        with psycopg_mod.connect(rizz_dsn, autocommit=True) as c:
            rows = c.execute("SELECT id, email FROM iso_uniq ORDER BY id").fetchall()
        if len(rows) == 1:
            res.ok()
        else:
            res.fail(f"concurrent-unique/{storage}", f"expected 1 row, got {rows}")

    # Concurrent ON CONFLICT on same PK
    with psycopg_mod.connect(rizz_dsn, autocommit=True) as c:
        c.execute("DROP TABLE IF EXISTS iso_upsert")
        c.execute("CREATE TABLE iso_upsert (id BIGINT PRIMARY KEY, n BIGINT)")
    with (
        psycopg_mod.connect(rizz_dsn, autocommit=False) as c1,
        psycopg_mod.connect(rizz_dsn, autocommit=False) as c2,
    ):
        _ = c1.execute("SELECT COUNT(*) FROM iso_upsert").fetchone()
        _ = c2.execute("SELECT COUNT(*) FROM iso_upsert").fetchone()
        c1.execute(
            "INSERT INTO iso_upsert VALUES (1, 10) ON CONFLICT (id) DO UPDATE SET n = iso_upsert.n + 1"
        )
        c2.execute(
            "INSERT INTO iso_upsert VALUES (1, 20) ON CONFLICT (id) DO UPDATE SET n = iso_upsert.n + 1"
        )
        c1.commit()
        c2_ok = True
        try:
            c2.commit()
        except psycopg_mod.Error:
            c2_ok = False
            c2.rollback()
    if not c2_ok:
        res.ok()
    else:
        res.fail("concurrent-on-conflict", "both concurrent upserts on same new PK committed")

    # SAVEPOINT rollback after error inside explicit BEGIN transaction
    with psycopg_mod.connect(rizz_dsn, autocommit=True) as c:
        c.execute("DROP TABLE IF EXISTS iso_sp")
        c.execute("CREATE TABLE iso_sp (id BIGINT PRIMARY KEY, v BIGINT CHECK (v > 0))")
        c.execute("INSERT INTO iso_sp VALUES (1, 10)")
    with psycopg_mod.connect(rizz_dsn, autocommit=False) as c:
        c.execute("INSERT INTO iso_sp VALUES (2, 20)")
        c.execute("SAVEPOINT sp1")
        c.execute("INSERT INTO iso_sp VALUES (3, 30)")
        try:
            c.execute("INSERT INTO iso_sp VALUES (4, -1)")
        except psycopg_mod.Error:
            pass
        c.execute("ROLLBACK TO SAVEPOINT sp1")
        c.execute("INSERT INTO iso_sp VALUES (5, 50)")
        c.commit()
    with psycopg_mod.connect(rizz_dsn, autocommit=True) as c:
        rows = c.execute("SELECT id, v FROM iso_sp ORDER BY id").fetchall()
    if rows == [(1, 10), (2, 20), (5, 50)]:
        res.ok()
    else:
        res.fail("savepoint-rollback", f"unexpected rows: {rows}")

    # Concurrent parent UNIQUE-key UPDATE vs child COPY referencing old value across
    # RESTRICT, CASCADE, SET NULL on both row and column tables, plus savepoint-rollback
    # and unrelated-key non-abort controls.
    for storage in ("row", "column"):
        opts = " WITH (storage = 'column')" if storage == "column" else ""
        for action in ("RESTRICT", "CASCADE", "SET NULL"):
            tag = action.lower().replace(" ", "_")
            for case in ("child_first", "parent_first", "reverted", "unrelated"):
                p_tbl = f"iso_ufk_p_{storage}_{tag}_{case}"
                c_tbl = f"iso_ufk_c_{storage}_{tag}_{case}"
                with psycopg_mod.connect(rizz_dsn, autocommit=True) as c:
                    c.execute(f"DROP TABLE IF EXISTS {c_tbl}")
                    c.execute(f"DROP TABLE IF EXISTS {p_tbl}")
                    c.execute(
                        f"CREATE TABLE {p_tbl} (id BIGINT PRIMARY KEY, code BIGINT UNIQUE){opts}"
                    )
                    c.execute(
                        f"CREATE TABLE {c_tbl} (id BIGINT PRIMARY KEY, "
                        f"pcode BIGINT REFERENCES {p_tbl}(code) ON UPDATE {action}){opts}"
                    )
                    c.execute(f"INSERT INTO {p_tbl} VALUES (1, 10), (2, 20)")

                with (
                    psycopg_mod.connect(rizz_dsn, autocommit=False) as c_parent,
                    psycopg_mod.connect(rizz_dsn, autocommit=False) as c_child,
                ):
                    _ = c_parent.execute(f"SELECT id, code FROM {p_tbl} ORDER BY id").fetchall()
                    _ = c_child.execute(f"SELECT id, code FROM {p_tbl} ORDER BY id").fetchall()
                    if case == "reverted":
                        c_parent.execute("SAVEPOINT sp_rev")
                        c_parent.execute(f"UPDATE {p_tbl} SET code = 11 WHERE id = 1")
                        c_parent.execute("ROLLBACK TO SAVEPOINT sp_rev")
                        c_parent.execute(f"UPDATE {p_tbl} SET code = 22 WHERE id = 2")
                    elif case == "unrelated":
                        c_parent.execute(f"UPDATE {p_tbl} SET code = 22 WHERE id = 2")
                    else:
                        c_parent.execute(f"UPDATE {p_tbl} SET code = 11 WHERE id = 1")

                    with c_child.cursor().copy(f"COPY {c_tbl} FROM STDIN") as cp:
                        cp.write("100\t10\n")

                    first, second = (
                        (c_parent, c_child) if case == "parent_first" else (c_child, c_parent)
                    )
                    first.commit()
                    second_state = "OK"
                    try:
                        second.commit()
                    except psycopg_mod.Error as exc:
                        second_state = exc.sqlstate or "ERR"
                        second.rollback()

                with psycopg_mod.connect(rizz_dsn, autocommit=True) as obs:
                    parents = {r[0] for r in obs.execute(f"SELECT code FROM {p_tbl}").fetchall()}
                    children = obs.execute(f"SELECT id, pcode FROM {c_tbl}").fetchall()
                dangling = [ch for ch in children if ch[1] is not None and ch[1] not in parents]
                expected_state = "OK" if case in ("reverted", "unrelated") else "40001"
                if not dangling and second_state == expected_state:
                    res.ok()
                else:
                    res.fail(
                        f"concurrent-unique-fk-copy/{storage}/{tag}/{case}",
                        f"state={second_state!r} (expected {expected_state!r}), "
                        f"dangling={dangling}, parents={parents}, children={children}",
                    )

    hermitage_elle.run_hermitage_suite(psycopg_mod, rizz_dsn, res)
    hermitage_elle.run_elle_pgwire_workload(
        psycopg_mod,
        rizz_dsn,
        server_bin,
        free_port,
        wait_port,
        res,
        seed=seed,
    )

    iso_root = iso_dir if iso_dir is not None else (ROOT / "tests" / "pg_isolation")
    if iso_root.is_dir() and pg_dsn is not None and tuple_row is not None:
        spec_outcomes = pg_isolation_runner.run_pg_isolation_suite(
            iso_root,
            psycopg_mod,
            tuple_row,
            pg_dsn,
            rizz_dsn,
            compare_query_outcome,
            norm_rows,
            res,
            ROOT,
        )
        res.details["pg_isolation_specs"] = [asdict(so) for so in spec_outcomes]
        res.details["pg_isolation_skipped_tags"] = sum(so.skipped for so in spec_outcomes)

    res.duration_s = time.monotonic() - t0
    return res


def run_pgwire(psycopg_mod: Any, tuple_row: Any, pg_dsn: str, rizz_dsn: str) -> SuiteResult:
    res = SuiteResult(name="pgwire")
    t0 = time.monotonic()

    # 1. Aborted transaction state (25P02) & rollback on COMMIT
    with psycopg_mod.connect(rizz_dsn, autocommit=True) as c:
        c.execute("DROP TABLE IF EXISTS wire_abort")
        c.execute("CREATE TABLE wire_abort (id BIGINT PRIMARY KEY)")
    with psycopg_mod.connect(rizz_dsn, autocommit=False) as c:
        c.execute("INSERT INTO wire_abort VALUES (1)")
        try:
            c.execute("INSERT INTO wire_abort VALUES (1)")
        except psycopg_mod.Error:
            pass
        next_state = None
        try:
            c.execute("INSERT INTO wire_abort VALUES (2)")
        except psycopg_mod.Error as exc:
            next_state = exc.sqlstate
        c.commit()
    with psycopg_mod.connect(rizz_dsn, autocommit=True) as c:
        rows = c.execute("SELECT id FROM wire_abort").fetchall()
    if next_state == "25P02" and rows == []:
        res.ok()
    else:
        res.fail(
            "25P02",
            f"expected next_state='25P02' and rows=[], got state={next_state!r}, rows={rows}",
        )

    # 2. Exact SQLSTATE parity vs PostgreSQL 19
    for dsn in (pg_dsn, rizz_dsn):
        exec_one(psycopg_mod, tuple_row, dsn, "DROP TABLE IF EXISTS st_child")
        exec_one(psycopg_mod, tuple_row, dsn, "DROP TABLE IF EXISTS st_parent")
        exec_one(
            psycopg_mod,
            tuple_row,
            dsn,
            "CREATE TABLE st_parent (id BIGINT PRIMARY KEY, u TEXT UNIQUE, nn BIGINT NOT NULL, chk BIGINT CHECK (chk > 0))",
        )
        exec_one(
            psycopg_mod,
            tuple_row,
            dsn,
            "CREATE TABLE st_child (cid BIGINT PRIMARY KEY, pid BIGINT REFERENCES st_parent(id))",
        )
        exec_one(
            psycopg_mod,
            tuple_row,
            dsn,
            "INSERT INTO st_parent VALUES (1, 'a', 10, 5), (2, 'b', 20, 6)",
        )

    sqlstate_cases = [
        ("pk_dup", "INSERT INTO st_parent VALUES (1, 'c', 10, 5)"),
        ("unique_dup", "INSERT INTO st_parent VALUES (3, 'a', 10, 5)"),
        ("not_null", "INSERT INTO st_parent VALUES (3, 'c', NULL, 5)"),
        ("check", "INSERT INTO st_parent VALUES (3, 'c', 10, -1)"),
        ("fk", "INSERT INTO st_child VALUES (1, 999)"),
        ("div_zero", "SELECT 1 / 0"),
        ("numeric_overflow", "SELECT 9223372036854775807 + 1"),
        ("invalid_regex", "SELECT 'abc' ~ '[unclosed'"),
        ("cardinality_subquery", "SELECT (SELECT id FROM st_parent)"),
        ("invalid_text_rep", "SELECT 'not-an-int'::bigint"),
        ("syntax", "SELEC 1"),
        ("undef_table", "SELECT * FROM no_such_table_xyz"),
        ("undef_col", "SELECT no_such_col FROM st_parent"),
        ("dup_table", "CREATE TABLE st_parent (id BIGINT PRIMARY KEY)"),
    ]
    for label, sql in sqlstate_cases:
        pg_out = exec_one(psycopg_mod, tuple_row, pg_dsn, sql)
        rz_out = exec_one(psycopg_mod, tuple_row, rizz_dsn, sql)
        diff = compare_query_outcome(pg_out, rz_out, check_sqlstate=True)
        if diff is None and pg_out[0] == "ERR":
            res.ok()
        else:
            res.fail(f"sqlstate/{label}", diff or f"expected error, got {pg_out}", sql)

    # 3. Multi-column binary=True round-trip across all supported SQL types (incl. narrow & 38-digit NUMERIC)
    try:
        for dsn in (pg_dsn, rizz_dsn):
            with psycopg_mod.connect(dsn, autocommit=True) as c:
                c.execute("DROP TABLE IF EXISTS wire_bin")
                c.execute(
                    "CREATE TABLE wire_bin ("
                    "id BIGINT PRIMARY KEY, i BIGINT, f DOUBLE PRECISION, "
                    "d NUMERIC(10,2), w NUMERIC(38,10), b BOOLEAN, t TEXT, "
                    "raw BYTEA, dt DATE, ts TIMESTAMP, j JSON, n NUMERIC(10,2))"
                )
        sample = (
            1,
            -9876543210,
            3.14159265,
            decimal.Decimal("12345.67"),
            decimal.Decimal("-9876543210987654321098765432.1234567890"),
            True,
            "žluťoučký kůň",
            b"\x00\x01\xffhello",
            datetime.date(2024, 2, 29),
            datetime.datetime.fromisoformat("2024-03-15 14:35:22.123456"),
            json.dumps({"k": [1, True, None]}),
            None,
        )
        out: dict[str, list[tuple[Any, ...]]] = {}
        for label, dsn in (("PG", pg_dsn), ("RizzDB", rizz_dsn)):
            with (
                psycopg_mod.connect(dsn, autocommit=True, row_factory=tuple_row) as c,
                c.cursor(binary=True) as cur,
            ):
                cur.execute(
                    "INSERT INTO wire_bin VALUES (%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s)",
                    sample,
                    binary=True,
                )
                cur.execute(
                    "SELECT id, i, f, d, w, b, t, raw, dt, ts, j, n FROM wire_bin WHERE d = %s",
                    (decimal.Decimal("12345.67"),),
                    binary=True,
                )
                out[label] = cur.fetchall()
        if norm_rows(out["PG"]) == norm_rows(out["RizzDB"]):
            res.ok()
        else:
            res.fail("binary-roundtrip", f"PG={out['PG']} vs RizzDB={out['RizzDB']}")
    except Exception as exc:  # noqa: BLE001
        res.fail("binary-roundtrip", f"{type(exc).__name__}: {exc}")

    # 4. psycopg v3 pipelining
    try:
        with psycopg_mod.connect(rizz_dsn, autocommit=True, row_factory=tuple_row) as c:
            c.execute("DROP TABLE IF EXISTS wire_pipe")
            c.execute("CREATE TABLE wire_pipe (id BIGINT PRIMARY KEY, v BIGINT)")
            with c.pipeline():
                c.execute("INSERT INTO wire_pipe VALUES (%s, %s)", (1, 10))
                c.execute("INSERT INTO wire_pipe VALUES (%s, %s)", (2, 20))
                cur = c.execute("SELECT SUM(v) FROM wire_pipe")
            val = cur.fetchone()
        if val == (30,):
            res.ok()
        else:
            res.fail("pipeline", f"expected (30,), got {val!r}")
    except Exception as exc:  # noqa: BLE001
        res.fail("pipeline", f"{type(exc).__name__}: {exc}")

    # 5. Independent-reader committed-state differential checks across row & column tables:
    #    Simple Query batch atomicity, Extended Query pipeline atomicity vs Sync boundary,
    #    quoted vs unquoted SAVEPOINT case sensitivity, mixed/failed DDL in explicit BEGIN,
    #    and line-item DECIMAL division precision, scale rounding, and AVG(numeric).
    def err_code(action: Any) -> str:
        try:
            action()
        except psycopg_mod.Error as exc:
            return exc.sqlstate or "ERR"
        return "OK"

    def obs_ids(obs_conn: Any, tbl: str) -> list[int]:
        return [r[0] for r in obs_conn.execute(f"SELECT id FROM {tbl} ORDER BY id").fetchall()]

    for storage in ("row", "column"):
        rizz_opts = " WITH (storage = 'column')" if storage == "column" else ""

        def run_tx_suite(
            dsn: str, table_opts: str, storage_tag: str = storage
        ) -> dict[str, tuple[str, list[int]]]:
            out_cases: dict[str, tuple[str, list[int]]] = {}
            with (
                psycopg_mod.connect(
                    dsn, autocommit=True, prepare_threshold=None, row_factory=tuple_row
                ) as c,
                psycopg_mod.connect(
                    dsn, autocommit=True, prepare_threshold=None, row_factory=tuple_row
                ) as obs,
            ):
                for case in (
                    "simple_batch",
                    "pipeline",
                    "pipeline_sync",
                    "pipeline_tx",
                    "savepoint_quoted",
                    "savepoint_unquoted",
                ):
                    tbl = f"obs_{case}_{storage_tag}"
                    c.execute(f"DROP TABLE IF EXISTS {tbl}")
                    c.execute(f"CREATE TABLE {tbl} (id BIGINT PRIMARY KEY, qty BIGINT){table_opts}")
                    ins = f"INSERT INTO {tbl} VALUES (1, 1)"
                    if case == "simple_batch":
                        code = err_code(lambda sql=f"{ins}; {ins}": c.execute(sql))
                    elif case in ("pipeline", "pipeline_sync", "pipeline_tx"):
                        if case == "pipeline_tx":
                            c.execute("BEGIN")

                        def run_pipe(
                            stmt: str = ins, do_sync: bool = case == "pipeline_sync"
                        ) -> None:
                            with c.pipeline() as pipe:
                                c.execute(stmt)
                                if do_sync:
                                    pipe.sync()
                                c.execute(stmt)

                        code = err_code(run_pipe)
                        if case == "pipeline_tx":
                            c.execute("ROLLBACK")
                    else:
                        first_sp, second_sp = (
                            ('"A"', '"a"') if case == "savepoint_quoted" else ("A", "a")
                        )
                        c.execute("BEGIN")
                        c.execute(f"INSERT INTO {tbl} VALUES (1, 1)")
                        c.execute(f"SAVEPOINT {first_sp}")
                        c.execute(f"INSERT INTO {tbl} VALUES (2, 1)")
                        c.execute(f"SAVEPOINT {second_sp}")
                        c.execute(f"INSERT INTO {tbl} VALUES (3, 1)")
                        c.execute(f"ROLLBACK TO SAVEPOINT {first_sp}")
                        c.execute("COMMIT")
                        code = "OK"
                    out_cases[case] = (code, obs_ids(obs, tbl))
            return out_cases

        pg_tx = run_tx_suite(pg_dsn, "")
        rz_tx = run_tx_suite(rizz_dsn, rizz_opts)
        for case in pg_tx:
            if pg_tx[case] == rz_tx[case]:
                res.ok()
            else:
                res.fail(
                    f"independent-reader/{storage}/{case}",
                    f"PG={pg_tx[case]} vs RizzDB={rz_tx[case]}",
                )

        # Transactional DDL inside explicit BEGIN must roll back atomically alongside prior DML
        # (ADR-0060): a fresh CREATE TABLE succeeds inside BEGIN and disappears on ROLLBACK,
        # while a duplicate CREATE TABLE fails with 42P07 and still rolls back prior DML.
        with (
            psycopg_mod.connect(
                rizz_dsn, autocommit=True, prepare_threshold=None, row_factory=tuple_row
            ) as c,
            psycopg_mod.connect(
                rizz_dsn, autocommit=True, prepare_threshold=None, row_factory=tuple_row
            ) as obs,
        ):
            for kind in ("fresh", "duplicate"):
                tbl = f"obs_ddl_{kind}_{storage}"
                fresh_tbl = f"obs_ddl_never_{storage}"
                c.execute(f"DROP TABLE IF EXISTS {tbl}")
                c.execute(f"DROP TABLE IF EXISTS {fresh_tbl}")
                c.execute(f"CREATE TABLE {tbl} (id BIGINT PRIMARY KEY){rizz_opts}")
                c.execute("BEGIN")
                c.execute(f"INSERT INTO {tbl} VALUES (1)")
                dest = fresh_tbl if kind == "fresh" else tbl
                code = err_code(
                    lambda d=dest: c.execute(f"CREATE TABLE {d} (id BIGINT PRIMARY KEY)")
                )
                c.execute("ROLLBACK")
                committed = obs_ids(obs, tbl)
                fresh_err = (
                    err_code(lambda f=fresh_tbl: obs.execute(f"SELECT * FROM {f}"))
                    if kind == "fresh"
                    else "42P01"
                )
                expected_code = "OK" if kind == "fresh" else "42P07"
                if code == expected_code and committed == [] and fresh_err == "42P01":
                    res.ok()
                else:
                    res.fail(
                        f"independent-reader/{storage}/mixed-ddl-{kind}",
                        f"code={code!r}, committed={committed}, fresh_err={fresh_err!r}",
                    )

        # Line-item DECIMAL division precision, scale rounding, and exact AVG(numeric) vs PG.
        def run_decimal_suite(
            dsn: str, table_opts: str, storage_tag: str = storage
        ) -> dict[str, Any]:
            with psycopg_mod.connect(
                dsn, autocommit=True, prepare_threshold=None, row_factory=tuple_row
            ) as c:
                tbl = f"obs_dec_{storage_tag}"
                c.execute(f"DROP TABLE IF EXISTS {tbl}")
                c.execute(
                    f"CREATE TABLE {tbl} (id BIGINT PRIMARY KEY, unit NUMERIC(18,2), total NUMERIC(18,2)){table_opts}"
                )
                with c.cursor().copy(f"COPY {tbl} FROM STDIN") as cp:
                    for i in range(1, 31):
                        cp.write(f"{i}\t{i // 100}.{i % 100:02d}\t0.00\n")
                    cp.write("100\t1.00\t0.00\n200\t2.00\t0.00\n")
                c.execute(f"UPDATE {tbl} SET total = (unit / 3) * 30000")
                line_items = c.execute(f"SELECT id, total FROM {tbl} ORDER BY id").fetchall()
                c.execute(f"INSERT INTO {tbl} VALUES (999, 1.005, 0.00)")
                rounded = c.execute(f"SELECT unit FROM {tbl} WHERE id = 999").fetchone()[0]
                exact_pred = c.execute(f"SELECT id FROM {tbl} WHERE unit = 1.005").fetchall()
                wide_tbl = f"obs_dec_wide_{storage_tag}"
                c.execute(f"DROP TABLE IF EXISTS {wide_tbl}")
                c.execute(
                    f"CREATE TABLE {wide_tbl} (id BIGINT PRIMARY KEY, amt NUMERIC(38,2)){table_opts}"
                )
                c.execute(f"INSERT INTO {wide_tbl} VALUES (1, 9007199254740993.01)")
                avg_val = c.execute(f"SELECT AVG(amt) FROM {wide_tbl}").fetchone()[0]
                return {
                    "line_items": [(r[0], str(r[1])) for r in line_items],
                    "rounded": str(rounded),
                    "exact_pred": exact_pred,
                    # By value: AVG(numeric) has one scale per type, not PostgreSQL's
                    # per-value scale (docs/internals/sql-and-types.md).
                    "avg": (type(avg_val).__name__, avg_val),
                }

        pg_dec = run_decimal_suite(pg_dsn, "")
        rz_dec = run_decimal_suite(rizz_dsn, rizz_opts)
        if pg_dec == rz_dec:
            res.ok()
        else:
            res.fail(
                f"independent-reader/{storage}/decimal-line-item-avg",
                f"PG={pg_dec} vs RizzDB={rz_dec}",
            )

    res.duration_s = time.monotonic() - t0
    return res


def parse_pg_major(server_version_num: int) -> int:
    """Extract the PostgreSQL major version (e.g. 160016 -> 16) from `server_version_num`."""
    if server_version_num < 100000:
        return server_version_num // 10000
    return server_version_num // 10000


def check_expected_pg_major(server_version_num: int, expect_major: int | None) -> int:
    """Return actual PostgreSQL major version or raise ValueError if it mismatches `expect_major`."""
    actual = parse_pg_major(server_version_num)
    if expect_major is not None and actual != expect_major:
        raise ValueError(
            f"PostgreSQL major version mismatch: expected {expect_major}, "
            f"got {actual} (server_version_num={server_version_num})"
        )
    return actual


TYPE_ORACLE_TARGET = ROOT / "target" / "type-oracle"


def type_oracle_build_cmd() -> list[str]:
    """The build of a server with the type oracle on, in its own target directory."""
    return [
        "cargo",
        "build",
        "--release",
        "-p",
        "rizzdb-server",
        "--bin",
        "rizzdb-server",
        "--features",
        "type-oracle",
        "--target-dir",
        str(TYPE_ORACLE_TARGET),
    ]


def _build_env_with_fast_linker() -> dict[str, str]:
    linker_env, _ = closeout_scope.detect_fast_linker_env(os.environ, {})
    return {**os.environ, **linker_env}


def build_type_oracle_server() -> Path | None:
    cmd = type_oracle_build_cmd()
    print("verify-pg-compat: " + " ".join(cmd), file=sys.stderr, flush=True)
    if (
        subprocess.run(cmd, cwd=ROOT, env=_build_env_with_fast_linker(), check=False).returncode
        != 0
    ):
        print("verify-pg-compat: the type-oracle server build failed", file=sys.stderr)
        return None
    return TYPE_ORACLE_TARGET / "release" / "rizzdb-server"


def build_debug_server() -> Path | None:
    """Build the debug `rizzdb-server` binary so local runs never use a stale build."""
    cmd = ["cargo", "build", "-p", "rizzdb-server", "--bin", "rizzdb-server"]
    print(f"verify-pg-compat: building rizzdb-server: {' '.join(cmd)}", file=sys.stderr)
    res = subprocess.run(cmd, cwd=ROOT, env=_build_env_with_fast_linker(), check=False)
    if res.returncode != 0:
        print("verify-pg-compat: rizzdb-server build failed", file=sys.stderr)
        return None
    return ROOT / "target" / "debug" / "rizzdb-server"


def run_negative_diff(
    psycopg_mod: Any,
    tuple_row: Any,
    pg_dsn: str,
    rizz_dsn: str,
    *,
    seed: int = 20261211,
) -> SuiteResult:
    """Negative / Error-Parity PG19 Differential Generator (`docs/internals/sql-and-types.md`, `docs/internals/mvcc-and-transactions.md`).

    Exercises four classes of error and type-parity invariants against live PostgreSQL 19:
    1. Non-literal expressions and `$1` parameters into `UUID`, `INT[]`, `TEXT[]`, `DECIMAL(5, 2)`.
    2. `UNION`/`INTERSECT`/`EXCEPT`, `VALUES`, `INSERT ... SELECT`, and subquery arity mismatches.
    3. Randomized DDL dependency graphs (`TABLE`/`COLUMN`/`VIEW`/`SEQUENCE`, `RESTRICT`/`CASCADE`).
    4. Parser alias / keyword boundary traps (`FOR UPDATE`, `FETCH`, `OFFSET`, `FILTER`, `WINDOW`).
    """
    res = SuiteResult(name="negative-diff")
    t0 = time.monotonic()
    rng = random.Random(seed ^ 0x4E45_4744)

    def diff_step(
        label: str,
        sql: str,
        *,
        params: tuple[Any, ...] | None = None,
        ordered: bool = True,
        check_sqlstate: bool = False,
    ) -> None:
        pg_out = exec_one_typed(psycopg_mod, tuple_row, pg_dsn, sql, params)
        rz_out = exec_one_typed(psycopg_mod, tuple_row, rizz_dsn, sql, params)
        err = compare_query_outcome(
            pg_out,
            rz_out,
            ordered=ordered,
            check_sqlstate=check_sqlstate,
            sql=sql,
        )
        if err is None:
            res.ok()
        else:
            res.fail(label, err, f"{sql} params={params!r}" if params else sql)

    # 1. Non-literal expressions & `$1` parameters into UUID / ARRAY / DECIMAL(5, 2).
    for dsn in (pg_dsn, rizz_dsn):
        exec_one(psycopg_mod, tuple_row, dsn, "DROP TABLE IF EXISTS neg_types")
        exec_one(
            psycopg_mod,
            tuple_row,
            dsn,
            "CREATE TABLE neg_types ("
            "id INT PRIMARY KEY, "
            "u UUID, "
            "ia INT[], "
            "ta TEXT[], "
            "d DECIMAL(5, 2)"
            ")",
        )

    valid_u1 = str(uuid.UUID(int=rng.getrandbits(128)))
    valid_u2 = str(uuid.UUID(int=rng.getrandbits(128)))
    u1_head, u1_tail = valid_u1[:18], valid_u1[18:]
    type_cases: list[tuple[str, str, tuple[Any, ...] | None, bool]] = [
        (
            "neg/uuid-concat-ok",
            f"INSERT INTO neg_types (id, u) VALUES (1, ('{u1_head}' || '{u1_tail}')::uuid)",
            None,
            False,
        ),
        (
            "neg/uuid-concat-bad",
            "INSERT INTO neg_types (id, u) VALUES (2, ('not-a-' || 'uuid')::uuid)",
            None,
            True,
        ),
        (
            "neg/uuid-case-bad",
            f"INSERT INTO neg_types (id, u) VALUES (3, (CASE WHEN 1 = 1 THEN 'bad-uuid' ELSE '{valid_u1}' END)::uuid)",
            None,
            True,
        ),
        (
            "neg/uuid-param-ok",
            "INSERT INTO neg_types (id, u) VALUES (4, %s::uuid)",
            (valid_u2,),
            False,
        ),
        (
            "neg/uuid-param-bad",
            "INSERT INTO neg_types (id, u) VALUES (5, %s::uuid)",
            ("zzzz-not-a-uuid",),
            True,
        ),
        (
            "neg/dec-expr-ok",
            "INSERT INTO neg_types (id, d) VALUES (6, (100 + 23.45)::numeric(5, 2))",
            None,
            False,
        ),
        (
            "neg/dec-expr-overflow",
            "INSERT INTO neg_types (id, d) VALUES (7, (9000 + 999.99)::numeric(5, 2))",
            None,
            True,
        ),
        (
            "neg/dec-param-ok",
            "INSERT INTO neg_types (id, d) VALUES (8, %s)",
            (decimal.Decimal("42.50"),),
            False,
        ),
        (
            "neg/dec-param-overflow",
            "INSERT INTO neg_types (id, d) VALUES (9, %s)",
            (decimal.Decimal("12345.67"),),
            True,
        ),
        (
            "neg/array-int-expr-ok",
            "INSERT INTO neg_types (id, ia) VALUES (10, ARRAY[1, 2 + 3, 4])",
            None,
            False,
        ),
        (
            "neg/array-int-cast-bad",
            "INSERT INTO neg_types (id, ia) VALUES (11, ('{1,' || 'oops}')::int[])",
            None,
            True,
        ),
        (
            "neg/array-text-param-ok",
            "INSERT INTO neg_types (id, ta) VALUES (12, %s::text[])",
            ("{alpha,beta}",),
            False,
        ),
        (
            "neg/select-types-oid-parity",
            "SELECT id, u, ia, ta, d FROM neg_types ORDER BY id",
            None,
            False,
        ),
    ]
    for i in range(6):
        val_dec = decimal.Decimal(f"{rng.randint(-999, 999)}.{rng.randint(0, 99):02d}")
        type_cases.append(
            (
                f"neg/rand-dec-ok-{i}",
                f"INSERT INTO neg_types (id, d) VALUES ({20 + i}, %s)",
                (val_dec,),
                False,
            )
        )
        bad_dec = decimal.Decimal(f"{rng.randint(1000, 99999)}.{rng.randint(0, 99):02d}")
        type_cases.append(
            (
                f"neg/rand-dec-ovf-{i}",
                f"INSERT INTO neg_types (id, d) VALUES ({40 + i}, %s)",
                (bad_dec,),
                True,
            )
        )
    for label, sql, params, strict_ss in type_cases:
        diff_step(label, sql, params=params, check_sqlstate=strict_ss)

    # 2. Set-op, VALUES, INSERT SELECT, and subquery arity mismatches.
    arity_cases: list[tuple[str, str]] = [
        ("neg/union-arity", "SELECT 1, 2 UNION SELECT 1"),
        ("neg/intersect-arity", "SELECT 1 INTERSECT SELECT 1, 2"),
        ("neg/except-arity", "SELECT 1 EXCEPT SELECT 1, 2, 3"),
        ("neg/values-arity", "VALUES (1, 2), (3)"),
        ("neg/insert-select-fewer", "INSERT INTO neg_types (id, u) SELECT 99"),
        ("neg/insert-select-more", "INSERT INTO neg_types (id, u) SELECT 99, NULL, 3"),
        ("neg/scalar-subquery-arity", "SELECT (SELECT 1, 2)"),
        ("neg/in-subquery-arity", "SELECT 1 IN (SELECT 1, 2)"),
    ]
    for i in range(6):
        n1 = rng.randint(1, 3)
        n2 = n1 + rng.randint(1, 2)
        op = rng.choice(("UNION", "UNION ALL", "INTERSECT", "EXCEPT"))
        c1 = ", ".join(str(x + 1) for x in range(n1))
        c2 = ", ".join(str(x + 1) for x in range(n2))
        arity_cases.append((f"neg/rand-setop-arity-{i}", f"SELECT {c1} {op} SELECT {c2}"))
    for label, sql in arity_cases:
        diff_step(label, sql, check_sqlstate=False)

    # 3. Randomized DDL dependency sequences (TABLE / COLUMN / VIEW / SEQUENCE, RESTRICT / CASCADE).
    for rnd_i in range(3):
        sfx = f"{seed % 1000}_{rnd_i}"
        seq_name = f"neg_seq_{sfx}"
        tbl_name = f"neg_base_{sfx}"
        v1_name = f"neg_v1_{sfx}"
        v2_name = f"neg_v2_{sfx}"
        for dsn in (pg_dsn, rizz_dsn):
            exec_one(psycopg_mod, tuple_row, dsn, f"DROP TABLE IF EXISTS {tbl_name} CASCADE")
            exec_one(psycopg_mod, tuple_row, dsn, f"DROP SEQUENCE IF EXISTS {seq_name} CASCADE")

        ddl_steps: list[tuple[str, str, bool]] = [
            (f"neg/ddl-{rnd_i}/create-seq", f"CREATE SEQUENCE {seq_name}", False),
            (
                f"neg/ddl-{rnd_i}/create-tbl",
                (
                    f"CREATE TABLE {tbl_name} ("
                    f"id INT PRIMARY KEY DEFAULT nextval('{seq_name}'), "
                    f"a INT NOT NULL, "
                    f"b TEXT NOT NULL)"
                ),
                False,
            ),
            (
                f"neg/ddl-{rnd_i}/insert",
                f"INSERT INTO {tbl_name} (a, b) VALUES (10, 'x'), (20, 'y')",
                False,
            ),
            (
                f"neg/ddl-{rnd_i}/create-v1",
                f"CREATE VIEW {v1_name} AS SELECT * FROM {tbl_name}",
                False,
            ),
            (
                f"neg/ddl-{rnd_i}/create-v2",
                f"CREATE VIEW {v2_name} AS SELECT id, a FROM {v1_name}",
                False,
            ),
            (f"neg/ddl-{rnd_i}/drop-seq-restrict", f"DROP SEQUENCE {seq_name} RESTRICT", True),
            (f"neg/ddl-{rnd_i}/drop-tbl-restrict", f"DROP TABLE {tbl_name} RESTRICT", True),
            (
                f"neg/ddl-{rnd_i}/drop-col-restrict",
                f"ALTER TABLE {tbl_name} DROP COLUMN a RESTRICT",
                True,
            ),
            (
                f"neg/ddl-{rnd_i}/add-col",
                f"ALTER TABLE {tbl_name} ADD COLUMN extra_{rnd_i} INT DEFAULT 7",
                False,
            ),
            (
                f"neg/ddl-{rnd_i}/view-wildcard-stable",
                f"SELECT * FROM {v1_name} ORDER BY id",
                False,
            ),
            (
                f"neg/ddl-{rnd_i}/rename-unreferenced-col",
                f"ALTER TABLE {tbl_name} RENAME COLUMN extra_{rnd_i} TO extra_ren_{rnd_i}",
                False,
            ),
            (f"neg/ddl-{rnd_i}/view-after-rename", f"SELECT * FROM {v1_name} ORDER BY id", False),
            (f"neg/ddl-{rnd_i}/drop-tbl-cascade", f"DROP TABLE {tbl_name} CASCADE", False),
            (f"neg/ddl-{rnd_i}/v1-gone", f"SELECT * FROM {v1_name}", True),
            (f"neg/ddl-{rnd_i}/v2-gone", f"SELECT * FROM {v2_name}", True),
            (f"neg/ddl-{rnd_i}/drop-seq-after", f"DROP SEQUENCE {seq_name}", False),
        ]
        # docs/internals/mvcc-and-transactions.md: RizzDB rejects renaming a column referenced by a persisted SQL view with 2BP01.
        for label, sql, strict_ss in ddl_steps:
            if label.endswith("/rename-unreferenced-col"):
                rz_ren = exec_one_typed(
                    psycopg_mod,
                    tuple_row,
                    rizz_dsn,
                    f"ALTER TABLE {tbl_name} RENAME COLUMN b TO b_ren_{rnd_i}",
                )
                if rz_ren[0] == "ERR" and rz_ren[1][0] == "2BP01":
                    res.ok()
                else:
                    res.fail(
                        f"neg/ddl-{rnd_i}/rename-view-col-2bp01",
                        f"expected RizzDB ERR 2BP01 on view-referenced column rename, got {rz_ren}",
                        f"ALTER TABLE {tbl_name} RENAME COLUMN b TO b_ren_{rnd_i}",
                    )
            diff_step(label, sql, check_sqlstate=strict_ss)

    # 4. Parser alias & keyword boundary traps.
    for dsn in (pg_dsn, rizz_dsn):
        exec_one(psycopg_mod, tuple_row, dsn, "DROP TABLE IF EXISTS neg_kw")
        exec_one(
            psycopg_mod,
            tuple_row,
            dsn,
            "CREATE TABLE neg_kw (id INT PRIMARY KEY, val INT)",
        )
        exec_one(
            psycopg_mod,
            tuple_row,
            dsn,
            "INSERT INTO neg_kw VALUES (1, 10), (2, NULL), (3, 30)",
        )

    kw_cases: list[tuple[str, str]] = [
        ("neg/kw-for-update", "SELECT id, val FROM neg_kw ORDER BY id FOR UPDATE"),
        ("neg/kw-fetch-bare-alias", "SELECT id FETCH FROM neg_kw"),
        ("neg/kw-fetch-as-alias", "SELECT id AS fetch FROM neg_kw ORDER BY id"),
        ("neg/kw-limit-offset", "SELECT id FROM neg_kw ORDER BY id LIMIT 2 OFFSET 1"),
        (
            "neg/kw-filter",
            "SELECT id, COUNT(*) FILTER (WHERE val IS NOT NULL) FROM neg_kw GROUP BY id ORDER BY id",
        ),
        (
            "neg/kw-window",
            "SELECT id, SUM(val) OVER w FROM neg_kw WINDOW w AS (ORDER BY id) ORDER BY id",
        ),
        ("neg/kw-isnull-notnull", "SELECT id, val ISNULL, val NOTNULL FROM neg_kw ORDER BY id"),
        ("neg/kw-dollar-quote", "SELECT $$hello 'world'$$, $tag$line1;line2$tag$"),
    ]
    for label, sql in kw_cases:
        diff_step(label, sql, check_sqlstate=False)

    res.duration_s = time.monotonic() - t0
    return res


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument(
        "--server-bin",
        type=Path,
        default=None,
        help="Path to an existing rizzdb-server binary (skips cargo build)",
    )
    ap.add_argument(
        "--no-build",
        action="store_true",
        help="Reuse default_server_bin() without running cargo build when --server-bin is omitted",
    )
    ap.add_argument(
        "--pg-bin",
        type=Path,
        default=None,
        help="Directory containing PostgreSQL initdb & postgres binaries (auto-discovered if omitted)",
    )
    ap.add_argument(
        "--expect-pg-major",
        type=int,
        default=None,
        help="Require live PostgreSQL server_version_num to match this major version (e.g. 16)",
    )
    ap.add_argument(
        "--suite",
        action="append",
        choices=ALL_SUITES,
        default=None,
        help="Suite(s) to run (repeatable; default: all suites)",
    )
    ap.add_argument(
        "--seed",
        type=int,
        default=20261211,
        help="PRNG seed for tlp-4way randomized queries (default: 20261211)",
    )
    ap.add_argument(
        "--tlp-queries",
        type=int,
        default=60,
        help="Number of randomized predicates for tlp-4way (default: 60)",
    )
    ap.add_argument(
        "--sqlsmith-queries",
        type=int,
        default=80,
        help="Number of generated AST queries for sqlsmith fuzzer (default: 80)",
    )
    ap.add_argument(
        "--pg-regress-file",
        action="append",
        default=None,
        help="Optional filter for tests/pg_regress/*.sql filenames or stems (repeatable)",
    )
    ap.add_argument(
        "--type-oracle",
        action="store_true",
        help=(
            "Build rizzdb-server with the type-oracle feature (every result's column types "
            "checked against its values) and run the suites against it"
        ),
    )
    ap.add_argument(
        "--rulings",
        type=Path,
        default=pg_rulings.DEFAULT_RULINGS_PATH,
        help=f"Path to conformance rulings TOML (default: {pg_rulings.DEFAULT_RULINGS_PATH})",
    )
    ap.add_argument(
        "--audit-rulings",
        action=argparse.BooleanOptionalAction,
        default=None,
        help=(
            "Fail on any 0-hit stale ruling in rulings.toml "
            "(default: auto-enabled whenever full pg-regress runs without --pg-regress-file)"
        ),
    )
    ap.add_argument(
        "--json",
        type=Path,
        default=None,
        help="Optional path to write JSON summary report",
    )
    return ap.parse_args(argv)


def summarize(results: list[SuiteResult]) -> tuple[int, int]:
    total_passed = sum(r.passed for r in results)
    total_failed = sum(r.failed for r in results)
    return total_passed, total_failed


def main(argv: list[str] | None = None) -> int:
    global _ACTIVE_RULINGS
    args = parse_args(argv)
    suites = tuple(args.suite) if args.suite else ALL_SUITES
    try:
        ledger = pg_rulings.load_rulings(args.rulings)
    except pg_rulings.RulingConfigError as exc:
        print(f"verify-pg-compat: invalid rulings config: {exc}", file=sys.stderr)
        return 2

    if args.type_oracle:
        built = build_type_oracle_server()
        if built is None:
            return 2
        args.server_bin = built
    elif args.server_bin is None:
        if args.no_build:
            args.server_bin = default_server_bin()
        else:
            built = build_debug_server()
            if built is None:
                return 2
            args.server_bin = built

    if not args.server_bin.is_file():
        print(
            f"verify-pg-compat: rizzdb-server binary not found: {args.server_bin}\n"
            "Build it first: cargo build -p rizzdb-server --bin rizzdb-server",
            file=sys.stderr,
        )
        return 2

    try:
        import psycopg
        from psycopg.rows import tuple_row
    except ImportError as exc:
        print(
            f"verify-pg-compat: psycopg v3 is required ({exc}); "
            'install with: pip install "psycopg[binary]>=3.2"',
            file=sys.stderr,
        )
        return 2

    pg_bin = find_pg_bin(args.pg_bin)
    t0 = time.monotonic()
    results: list[SuiteResult] = []
    pg_ver = ""
    pg_version_num = 0
    pg_major = 0
    prev_rulings = _ACTIVE_RULINGS
    _ACTIVE_RULINGS = ledger
    try:
        with LivePostgres(pg_bin) as pg, LiveRizzDB(args.server_bin) as rizz:
            with psycopg.connect(pg.dsn(), autocommit=True) as pg_info:
                pg_ver = str(pg_info.execute("SELECT version()").fetchone()[0])
                pg_version_num = int(pg_info.execute("SHOW server_version_num").fetchone()[0])
            try:
                pg_major = check_expected_pg_major(pg_version_num, args.expect_pg_major)
            except ValueError as exc:
                print(f"verify-pg-compat: {exc}", file=sys.stderr)
                return 2
            print(
                f"verify-pg-compat: PostgreSQL = {pg_ver} "
                f"(major={pg_major}, server_version_num={pg_version_num})"
            )
            print(f"verify-pg-compat: rizzdb-server = {args.server_bin} (port {rizz.port})")

            for name in suites:
                if name == "pg-regress":
                    r = run_pg_regress(
                        psycopg,
                        tuple_row,
                        pg.dsn(),
                        rizz.dsn(),
                        file_filter=args.pg_regress_file,
                    )
                elif name == "tlp-4way":
                    r = run_tlp_4way(
                        psycopg,
                        tuple_row,
                        pg.dsn(),
                        rizz.dsn(),
                        seed=args.seed,
                        num_queries=args.tlp_queries,
                    )
                elif name == "isolation":
                    r = run_isolation(
                        psycopg,
                        rizz.dsn(),
                        tuple_row=tuple_row,
                        pg_dsn=pg.dsn(),
                        server_bin=args.server_bin,
                        seed=args.seed,
                    )
                elif name == "pgwire":
                    r = run_pgwire(psycopg, tuple_row, pg.dsn(), rizz.dsn())
                elif name == "sqlsmith":
                    with LiveRizzDB(
                        args.server_bin,
                        extra_args=(
                            "--memory-budget-mb",
                            "16",
                            "--query-memory-limit-mb",
                            "1",
                            "--write-set-spill-bytes",
                            "4096",
                        ),
                    ) as rizz_spill:
                        passed, failed, failures, dur = sqlancer_oracles.run_sqlsmith_fuzzer(
                            psycopg,
                            tuple_row,
                            pg.dsn(),
                            rizz.dsn(),
                            compare_query_outcome,
                            lambda: rizz.is_alive() and rizz_spill.is_alive(),
                            seed=args.seed,
                            num_queries=args.sqlsmith_queries,
                            rizz_spill_dsn=rizz_spill.dsn(),
                        )
                    r = SuiteResult(
                        name="sqlsmith",
                        passed=passed,
                        failed=failed,
                        duration_s=dur,
                        failures=failures,
                    )
                elif name == "negative-diff":
                    r = run_negative_diff(
                        psycopg,
                        tuple_row,
                        pg.dsn(),
                        rizz.dsn(),
                        seed=args.seed,
                    )
                else:
                    raise ValueError(f"unknown suite: {name}")
                results.append(r)
                status = "PASS" if r.failed == 0 else "FAIL"
                print(
                    f"  {r.name:12s}  {status}  passed={r.passed} failed={r.failed} ({r.duration_s:.1f}s)"
                )
                for fo in r.details.get("pg_regress_files", []):
                    layouts_s = ",".join(fo["layouts"])
                    print(
                        f"    pg_regress/{fo['file']:20s}  "
                        f"passed={fo['passed']:3d}  skipped={fo['skipped']:2d}  "
                        f"failed={fo['failed']:2d}  layouts={layouts_s}"
                    )
                for so in r.details.get("pg_isolation_specs", []):
                    layouts_s = ",".join(so["layouts"])
                    print(
                        f"    pg_isolation/{so['file']:28s}  "
                        f"passed={so['passed']:3d}  skipped={so['skipped']:2d}  "
                        f"failed={so['failed']:2d}  layouts={layouts_s}"
                    )
                for msg in r.failures[:10]:
                    print(f"    FAIL: {msg}")
                if len(r.failures) > 10:
                    print(f"    ... and {len(r.failures) - 10} more failure(s)")

            if not rizz.is_alive():
                print(
                    "verify-pg-compat: rizzdb-server exited unexpectedly during tests!",
                    file=sys.stderr,
                )
                return 1
    finally:
        _ACTIVE_RULINGS = prev_rulings

    total_passed, total_failed = summarize(results)
    elapsed = time.monotonic() - t0
    print(f"verify-pg-compat: TOTAL passed={total_passed} failed={total_failed} in {elapsed:.1f}s")

    should_audit = (
        args.audit_rulings
        if args.audit_rulings is not None
        else ("pg-regress" in suites and not args.pg_regress_file)
    )
    stale = ledger.stale_rulings(suites) if should_audit else []
    hits = ledger.hit_summary()
    total_hits = sum(hits.values())
    rulings_failed = False
    if should_audit:
        if stale:
            rulings_failed = True
            print(
                f"verify-pg-compat: rulings audit FAIL ({len(stale)} stale 0-hit ruling(s) in {args.rulings}):",
                file=sys.stderr,
            )
            for r in stale:
                print(f"  STALE RULING: {r.id} (plane={r.plane}, kind={r.kind})", file=sys.stderr)
        else:
            eligible_count = sum(1 for r in ledger.rulings if set(r.suites).issubset(set(suites)))
            print(
                f"verify-pg-compat: rulings audit PASS "
                f"({eligible_count}/{len(ledger.rulings)} active, 0 stale, hits={total_hits})"
            )

    if args.json is not None:
        payload = {
            "seed": args.seed,
            "pg_version": pg_ver,
            "pg_version_num": pg_version_num,
            "pg_major": pg_major,
            "elapsed_s": round(elapsed, 3),
            "total_passed": total_passed,
            "total_failed": total_failed,
            "rulings_audit": {
                "audited": should_audit,
                "stale": [r.id for r in stale],
                "hits": hits,
            },
            "suites": [asdict(r) for r in results],
        }
        args.json.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")

    return 0 if (total_failed == 0 and not rulings_failed) else 1


if __name__ == "__main__":
    raise SystemExit(main())
