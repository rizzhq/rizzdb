#!/usr/bin/env python3
"""Run RizzDB's embedded OLTP benchmark alongside native libsqlite3 (Phase 41, B1).

Builds `rizzdb-experiment` in release mode (no `verify`/`testing` feature), compiles a
matching single-threaded C `libsqlite3` driver in a temporary directory, runs both with
identical row/op counts, and prints a side-by-side Markdown comparison table.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[2]

SQLITE_BENCH_C = r"""
#include <sqlite3.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <time.h>

static uint64_t now_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

static uint64_t xorshift64(uint64_t *s) {
    uint64_t x = *s;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *s = x;
    return x;
}

static int cmp_u64(const void *a, const void *b) {
    uint64_t x = *(const uint64_t *)a;
    uint64_t y = *(const uint64_t *)b;
    return (x > y) - (x < y);
}

static void die(sqlite3 *db, const char *msg) {
    fprintf(stderr, "sqlite error (%s): %s\n", msg, db ? sqlite3_errmsg(db) : "none");
    exit(1);
}

static void exec_sql(sqlite3 *db, const char *sql) {
    char *err = NULL;
    if (sqlite3_exec(db, sql, NULL, NULL, &err) != SQLITE_OK) {
        fprintf(stderr, "exec error (%s): %s\n", sql, err ? err : "");
        sqlite3_free(err);
        exit(1);
    }
}

static uint64_t file_size(const char *path) {
    struct stat st;
    if (stat(path, &st) != 0) return 0;
    return (uint64_t)st.st_size;
}

typedef struct {
    const char *name;
    size_t ops;
    double elapsed_ms;
    double ops_per_sec;
    double p50_us;
    double p99_us;
} OpResult;

static OpResult summarize(const char *name, uint64_t *lats, size_t n, uint64_t elapsed_ns) {
    qsort(lats, n, sizeof(uint64_t), cmp_u64);
    double secs = (double)elapsed_ns / 1e9;
    if (secs < 1e-9) secs = 1e-9;
    OpResult r;
    r.name = name;
    r.ops = n;
    r.elapsed_ms = secs * 1000.0;
    r.ops_per_sec = (double)n / secs;
    r.p50_us = n ? (double)lats[n / 2] / 1000.0 : 0.0;
    r.p99_us = n ? (double)lats[(n * 99) / 100] / 1000.0 : 0.0;
    return r;
}

int main(int argc, char **argv) {
    if (argc < 7) {
        fprintf(stderr, "usage: sqlite_bench <db_path> <rows> <reads> <scans> <sync_ops> <async_ops>\n");
        return 2;
    }
    const char *path = argv[1];
    size_t n_rows = (size_t)strtoull(argv[2], NULL, 10);
    size_t n_reads = (size_t)strtoull(argv[3], NULL, 10);
    size_t n_scans = (size_t)strtoull(argv[4], NULL, 10);
    size_t n_sync = (size_t)strtoull(argv[5], NULL, 10);
    size_t n_async = (size_t)strtoull(argv[6], NULL, 10);

    sqlite3 *db = NULL;
    if (sqlite3_open(path, &db) != SQLITE_OK) die(db, "open");
    exec_sql(db, "PRAGMA journal_mode = WAL;");
    exec_sql(db, "PRAGMA synchronous = FULL;");
    exec_sql(db, "PRAGMA cache_size = -65536;");
    exec_sql(db, "CREATE TABLE accounts (id INTEGER PRIMARY KEY, balance INTEGER NOT NULL, payload TEXT NOT NULL);");

    sqlite3_stmt *ins = NULL;
    if (sqlite3_prepare_v2(db, "INSERT INTO accounts VALUES (?1, ?2, ?3);", -1, &ins, NULL) != SQLITE_OK)
        die(db, "prep ins");

    uint64_t t_load0 = now_ns();
    char payload[64];
    for (size_t i = 0; i < n_rows; i += 1000) {
        exec_sql(db, "BEGIN;");
        size_t end = i + 1000;
        if (end > n_rows) end = n_rows;
        for (size_t id = i; id < end; ++id) {
            snprintf(payload, sizeof(payload), "user_%010zu", id);
            sqlite3_bind_int64(ins, 1, (sqlite3_int64)id);
            sqlite3_bind_int64(ins, 2, (sqlite3_int64)(id * 10));
            sqlite3_bind_text(ins, 3, payload, -1, SQLITE_TRANSIENT);
            if (sqlite3_step(ins) != SQLITE_DONE) die(db, "step ins");
            sqlite3_reset(ins);
        }
        exec_sql(db, "COMMIT;");
    }
    uint64_t load_ns = now_ns() - t_load0;
    double load_secs = (double)load_ns / 1e9;
    if (load_secs < 1e-9) load_secs = 1e-9;

    char wal_path[512], shm_path[512];
    snprintf(wal_path, sizeof(wal_path), "%s-wal", path);
    snprintf(shm_path, sizeof(shm_path), "%s-shm", path);
    uint64_t non_wal_bytes = file_size(path);
    uint64_t dir_bytes = non_wal_bytes + file_size(wal_path) + file_size(shm_path);

    sqlite3_stmt *sel_pt = NULL, *sel_rng = NULL, *upd = NULL;
    if (sqlite3_prepare_v2(db, "SELECT balance FROM accounts WHERE id = ?1;", -1, &sel_pt, NULL) != SQLITE_OK)
        die(db, "prep sel_pt");
    if (sqlite3_prepare_v2(db, "SELECT id, balance, payload FROM accounts WHERE id >= ?1 AND id < ?2;", -1, &sel_rng, NULL) != SQLITE_OK)
        die(db, "prep sel_rng");
    if (sqlite3_prepare_v2(db, "UPDATE accounts SET balance = balance + 1 WHERE id = ?1;", -1, &upd, NULL) != SQLITE_OK)
        die(db, "prep upd");

    uint64_t rng = 0x9e3779b97f4a7c15ULL;
    int64_t sink = 0;
    OpResult results[5];
    size_t max_n = n_reads;
    if (n_scans > max_n) max_n = n_scans;
    if (n_sync > max_n) max_n = n_sync;
    if (n_async > max_n) max_n = n_async;
    uint64_t *lats = (uint64_t *)malloc(max_n * sizeof(uint64_t));
    if (!lats) return 1;

    // 1. Point read (1 txn/op, prepared SQL)
    uint64_t t0 = now_ns();
    for (size_t i = 0; i < n_reads; ++i) {
        sqlite3_int64 id = (sqlite3_int64)(xorshift64(&rng) % n_rows);
        uint64_t s0 = now_ns();
        sqlite3_bind_int64(sel_pt, 1, id);
        if (sqlite3_step(sel_pt) != SQLITE_ROW) die(db, "step pt");
        sink += sqlite3_column_int64(sel_pt, 0);
        sqlite3_reset(sel_pt);
        lats[i] = now_ns() - s0;
    }
    results[0] = summarize("point_read_prep_1txn_op", lats, n_reads, now_ns() - t0);

    // 2. Point read (1 txn, prepared SQL)
    exec_sql(db, "BEGIN;");
    t0 = now_ns();
    for (size_t i = 0; i < n_reads; ++i) {
        sqlite3_int64 id = (sqlite3_int64)(xorshift64(&rng) % n_rows);
        uint64_t s0 = now_ns();
        sqlite3_bind_int64(sel_pt, 1, id);
        if (sqlite3_step(sel_pt) != SQLITE_ROW) die(db, "step pt 1txn");
        sink += sqlite3_column_int64(sel_pt, 0);
        sqlite3_reset(sel_pt);
        lats[i] = now_ns() - s0;
    }
    results[1] = summarize("point_read_prep_1txn", lats, n_reads, now_ns() - t0);
    exec_sql(db, "COMMIT;");

    // 3. Range scan 100 rows (prepared SQL)
    t0 = now_ns();
    for (size_t i = 0; i < n_scans; ++i) {
        sqlite3_int64 id = (sqlite3_int64)(xorshift64(&rng) % (n_rows - 100));
        uint64_t s0 = now_ns();
        sqlite3_bind_int64(sel_rng, 1, id);
        sqlite3_bind_int64(sel_rng, 2, id + 100);
        int cnt = 0;
        while (sqlite3_step(sel_rng) == SQLITE_ROW) {
            sink += sqlite3_column_int64(sel_rng, 1);
            cnt++;
        }
        sqlite3_reset(sel_rng);
        if (cnt != 100) die(db, "range cnt");
        lats[i] = now_ns() - s0;
    }
    results[2] = summarize("range_scan_100_prep", lats, n_scans, now_ns() - t0);

    // 4a. Mixed OLTP 50/40/10 (synchronous = FULL)
    sqlite3_int64 next_id = (sqlite3_int64)n_rows;
    t0 = now_ns();
    for (size_t i = 0; i < n_sync; ++i) {
        uint64_t op = xorshift64(&rng) % 100;
        uint64_t s0 = now_ns();
        if (op < 50) {
            sqlite3_int64 id = (sqlite3_int64)(xorshift64(&rng) % n_rows);
            sqlite3_bind_int64(sel_pt, 1, id);
            if (sqlite3_step(sel_pt) != SQLITE_ROW) die(db, "mix r");
            sink += sqlite3_column_int64(sel_pt, 0);
            sqlite3_reset(sel_pt);
        } else if (op < 90) {
            sqlite3_int64 id = (sqlite3_int64)(xorshift64(&rng) % n_rows);
            sqlite3_bind_int64(upd, 1, id);
            if (sqlite3_step(upd) != SQLITE_DONE) die(db, "mix u");
            sqlite3_reset(upd);
        } else {
            sqlite3_int64 id = next_id++;
            snprintf(payload, sizeof(payload), "user_%010lld", (long long)id);
            sqlite3_bind_int64(ins, 1, id);
            sqlite3_bind_int64(ins, 2, 0);
            sqlite3_bind_text(ins, 3, payload, -1, SQLITE_TRANSIENT);
            if (sqlite3_step(ins) != SQLITE_DONE) die(db, "mix i");
            sqlite3_reset(ins);
        }
        lats[i] = now_ns() - s0;
    }
    results[3] = summarize("mixed_oltp_sync", lats, n_sync, now_ns() - t0);

    // 4b. Mixed OLTP 50/40/10 (synchronous = NORMAL)
    exec_sql(db, "PRAGMA synchronous = NORMAL;");
    t0 = now_ns();
    for (size_t i = 0; i < n_async; ++i) {
        uint64_t op = xorshift64(&rng) % 100;
        uint64_t s0 = now_ns();
        if (op < 50) {
            sqlite3_int64 id = (sqlite3_int64)(xorshift64(&rng) % n_rows);
            sqlite3_bind_int64(sel_pt, 1, id);
            if (sqlite3_step(sel_pt) != SQLITE_ROW) die(db, "mix r n");
            sink += sqlite3_column_int64(sel_pt, 0);
            sqlite3_reset(sel_pt);
        } else if (op < 90) {
            sqlite3_int64 id = (sqlite3_int64)(xorshift64(&rng) % n_rows);
            sqlite3_bind_int64(upd, 1, id);
            if (sqlite3_step(upd) != SQLITE_DONE) die(db, "mix u n");
            sqlite3_reset(upd);
        } else {
            sqlite3_int64 id = next_id++;
            snprintf(payload, sizeof(payload), "user_%010lld", (long long)id);
            sqlite3_bind_int64(ins, 1, id);
            sqlite3_bind_int64(ins, 2, 0);
            sqlite3_bind_text(ins, 3, payload, -1, SQLITE_TRANSIENT);
            if (sqlite3_step(ins) != SQLITE_DONE) die(db, "mix i n");
            sqlite3_reset(ins);
        }
        lats[i] = now_ns() - s0;
    }
    results[4] = summarize("mixed_oltp_normal", lats, n_async, now_ns() - t0);

    printf("{\"version\":\"%s\",\"rows\":%zu,\"load_ms\":%.3f,\"load_rows_per_sec\":%.1f,"
           "\"dir_bytes\":%llu,\"non_wal_bytes\":%llu,\"sink\":%lld,\"ops\":[",
           sqlite3_libversion(), n_rows, load_secs * 1000.0, (double)n_rows / load_secs,
           (unsigned long long)dir_bytes, (unsigned long long)non_wal_bytes, (long long)sink);
    for (int i = 0; i < 5; ++i) {
        if (i > 0) printf(",");
        printf("{\"name\":\"%s\",\"ops\":%zu,\"elapsed_ms\":%.3f,\"ops_per_sec\":%.1f,\"p50_us\":%.2f,\"p99_us\":%.2f}",
               results[i].name, results[i].ops, results[i].elapsed_ms, results[i].ops_per_sec,
               results[i].p50_us, results[i].p99_us);
    }
    printf("]}\n");

    free(lats);
    sqlite3_finalize(ins);
    sqlite3_finalize(sel_pt);
    sqlite3_finalize(sel_rng);
    sqlite3_finalize(upd);
    sqlite3_close(db);
    return 0;
}
"""


def build_rizzdb_bin() -> Path:
    target = ROOT / "target" / "bench-release"
    env = {**os.environ, "CARGO_TARGET_DIR": str(target)}
    subprocess.run(
        ["cargo", "build", "--release", "-p", "rizzdb-bench", "--bin", "rizzdb-experiment"],
        cwd=ROOT,
        env=env,
        check=True,
    )
    return target / "release" / "rizzdb-experiment"


def run_rizzdb(
    binary: Path, storage: str, work_dir: Path, args: argparse.Namespace
) -> dict[str, Any]:
    cmd = [
        str(binary),
        "oltp-embedded",
        "--dir",
        str(work_dir),
        "--rows",
        str(args.rows),
        "--reads",
        str(args.reads),
        "--scans",
        str(args.scans),
        "--sync-ops",
        str(args.sync_ops),
        "--async-ops",
        str(args.async_ops),
        "--storage",
        storage,
        "--seed",
        str(args.seed),
        "--json",
    ]
    out = subprocess.check_output(cmd, text=True)
    for line in reversed(out.splitlines()):
        line = line.strip()
        if line.startswith("{"):
            return json.loads(line)
    raise RuntimeError(f"rizzdb-experiment produced no JSON output:\n{out}")


def run_sqlite(scratch: Path, args: argparse.Namespace) -> dict[str, Any] | None:
    if shutil.which("gcc") is None:
        return None
    src = scratch / "sqlite_bench.c"
    exe = scratch / "sqlite_bench"
    src.write_text(SQLITE_BENCH_C, encoding="utf-8")
    res = subprocess.run(
        ["gcc", "-O3", str(src), "-o", str(exe), "-lsqlite3"],
        capture_output=True,
        text=True,
        check=False,
    )
    if res.returncode != 0:
        print(f"warning: could not compile sqlite3 harness: {res.stderr.strip()}", file=sys.stderr)
        return None
    db_file = scratch / "sqlite.db"
    out = subprocess.check_output(
        [
            str(exe),
            str(db_file),
            str(args.rows),
            str(args.reads),
            str(args.scans),
            str(args.sync_ops),
            str(args.async_ops),
        ],
        text=True,
    )
    return json.loads(out.strip())


def op_by_name(data: dict[str, Any], name: str) -> dict[str, Any]:
    for op in data["ops"]:
        if op["name"] == name:
            return op
    raise KeyError(name)


def fmt_cell(op: dict[str, Any]) -> str:
    return f"{op['ops_per_sec']:,.0f} ops/s (p50 {op['p50_us']:.1f} µs)"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, help="Prebuilt rizzdb-experiment binary")
    parser.add_argument("--rows", type=int, default=100_000)
    parser.add_argument("--reads", type=int, default=100_000)
    parser.add_argument("--scans", type=int, default=10_000)
    parser.add_argument("--sync-ops", type=int, default=3_000)
    parser.add_argument("--async-ops", type=int, default=30_000)
    parser.add_argument("--seed", type=int, default=1)
    args = parser.parse_args()

    binary = args.bin if args.bin else build_rizzdb_bin()
    scratch = Path(tempfile.mkdtemp(prefix="rizzdb-oltp-compare."))
    try:
        lsm = run_rizzdb(binary, "lsm", scratch / "rizz_lsm", args)
        col = run_rizzdb(binary, "column", scratch / "rizz_col", args)
        sq = run_sqlite(scratch, args)
    finally:
        shutil.rmtree(scratch, ignore_errors=True)

    sq_ver = f"SQLite {sq['version']}" if sq else "SQLite (unavailable)"
    print(
        f"| Workload ({args.rows:,} rows, 1 thread) | RizzDB Row-LSM | RizzDB Column | {sq_ver} | Ratio (LSM/SQLite) |"
    )
    print("| --- | ---: | ---: | ---: | ---: |")

    def ratio(a: float, b: float | None) -> str:
        if b is None or b <= 0:
            return "—"
        return f"**{a / b:.2f}×**"

    sq_load = f"{sq['load_rows_per_sec']:,.0f} rows/s ({sq['load_ms']:.0f} ms)" if sq else "—"
    sq_size = f"{sq['dir_bytes'] / (1024 * 1024):.2f} MiB" if sq else "—"
    print(
        f"| Bulk load (1k/txn, Sync) | {lsm['load_rows_per_sec']:,.0f} rows/s ({lsm['load_ms']:.0f} ms) "
        f"| {col['load_rows_per_sec']:,.0f} rows/s ({col['load_ms']:.0f} ms) "
        f"| {sq_load} "
        f"| {ratio(lsm['load_rows_per_sec'], sq['load_rows_per_sec'] if sq else None)} |"
    )
    print(
        f"| On-disk size after load | {lsm['dir_bytes'] / (1024 * 1024):.2f} MiB "
        f"| {col['dir_bytes'] / (1024 * 1024):.2f} MiB "
        f"| {sq_size} | — |"
    )

    rows_map = [
        (
            "Point read (prepared SQL, 1 txn/op)",
            "2d. Point read (prepared SQL)",
            "point_read_prep_1txn_op",
        ),
        (
            "Point read (1 txn, projected / prep)",
            "2c. Point read (1 txn, proj API)",
            "point_read_prep_1txn",
        ),
        ("Range scan 100 rows (RO API)", "3a. Range scan 100 rows (RO API)", "range_scan_100_prep"),
        (
            "Range scan 100 rows (prepared SQL)",
            "3b. Range scan 100 rows (prep SQL)",
            "range_scan_100_prep",
        ),
        ("Mixed OLTP 50/40/10 (Sync / FULL)", "4a. Mixed OLTP 50/40/10 (Sync)", "mixed_oltp_sync"),
        (
            "Mixed OLTP 50/40/10 (Async / NORMAL)",
            "4b. Mixed OLTP 50/40/10 (Async)",
            "mixed_oltp_normal",
        ),
    ]
    for label, r_key, s_key in rows_map:
        lo = op_by_name(lsm, r_key)
        co = op_by_name(col, r_key)
        so = op_by_name(sq, s_key) if sq else None
        print(
            f"| {label} | {fmt_cell(lo)} | {fmt_cell(co)} "
            f"| {fmt_cell(so) if so else '—'} | {ratio(lo['ops_per_sec'], so['ops_per_sec'] if so else None)} |"
        )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
