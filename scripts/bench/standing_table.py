#!/usr/bin/env python3
"""Standing comparison table runner for GCE (docs/records/experiments/comparison-table.md).

Standard library only (runs on a fresh Debian 12 GCE VM). Orchestrates:
  - `setup`: installs PostgreSQL 19 (via PGDG), builds `tools/standing-driver` in release mode
    (without `testing`/`verify`), and downloads + SHA-256 checks DuckDB v2.0.1 and v1.1.3.
  - `oltp-pg`: Section 1 (4-thread OLTP, RizzDB then PostgreSQL using RizzDB's window length).
  - `oltp-sqlite`: Section 2 (1-thread embedded OLTP, RizzDB then bundled SQLite).
  - `analytics`: Section 3 (10M order_lines, RizzDB settled without full compaction, then
    DuckDB v2.0.1 default/1-thread and v1.1.3 1-thread, with `compare-results.py` cross-check).
  - `summarize`: aggregates seeds 1..3 (median + min..max + RizzDB/competitor ratio) and
    emits a per-command wall-time table from `*.time`.
"""

from __future__ import annotations

import argparse
import glob
import hashlib
import json
import os
import pwd
import re
import shutil
import statistics
import subprocess
import sys
import time
from pathlib import Path

# Pinned DuckDB CLI archives, resolved without the GitHub API:
# v2.0.x publishes `duckdb-cli-linux-amd64.tar.gz`; v1.x publishes `duckdb_cli-linux-amd64.zip`.
DUCKDB_CURRENT_VERSION = "v2.0.1"
DUCKDB_CURRENT_SHA256 = "b676268be4d39e4e41a904442c9796c9914e645cc085c7505f048f2c992b5eca"
DUCKDB_PINNED_VERSION = "v1.1.3"
DUCKDB_PINNED_SHA256 = "efd0fccdb1a28d9ec7a6ebfcde59900068b8ba43a846c9b553c0fd2bbe4acf43"

PG_MAJOR = 19
PG_SOCKET_DIR = "/var/run/postgresql"
# Matches eshop::analytics_from_day(): BASE_MS = 1_700_000_000_000, DAY_MS = 86_400_000 -> 19669.
ANALYTICS_FROM_DAY = 1_700_000_000_000 // 86_400_000 - 6


def duckdb_asset_name(version: str) -> str:
    m = re.match(r"^v(\d+)\.", version)
    if m and int(m.group(1)) >= 2:
        return "duckdb-cli-linux-amd64.tar.gz"
    return "duckdb_cli-linux-amd64.zip"


def run(argv: list[str], *, check: bool = True, **kwargs) -> subprocess.CompletedProcess:
    print(f"+ {' '.join(argv)}", flush=True)
    return subprocess.run(argv, check=check, **kwargs)


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def drop_page_cache(drop_caches_path: str = "/proc/sys/vm/drop_caches") -> None:
    run(["sync"])
    with open(drop_caches_path, "w", encoding="utf-8") as f:
        f.write("3\n")


def du_sb(path: Path) -> int:
    if not path.exists():
        return 0
    p = subprocess.run(["du", "-sb", str(path)], check=True, capture_output=True, text=True)
    return int(p.stdout.split()[0])


def du_rizzdb(path: Path) -> tuple[int, int]:
    total = du_sb(path)
    wal = sum(du_sb(Path(p)) for p in glob.glob(str(path / "wal.*")))
    wal += sum(du_sb(Path(p)) for p in glob.glob(str(path / "*.wal")))
    return total, max(0, total - wal)


def du_postgres(pgdata: Path) -> tuple[int, int]:
    total = du_sb(pgdata)
    wal = du_sb(pgdata / "pg_wal")
    return total, max(0, total - wal)


def du_sqlite(sqdir: Path) -> tuple[int, int]:
    total = du_sb(sqdir)
    wal = sum(du_sb(Path(p)) for p in glob.glob(str(sqdir / "*-wal")))
    wal += sum(du_sb(Path(p)) for p in glob.glob(str(sqdir / "*-shm")))
    return total, max(0, total - wal)


def find_pg_bin() -> Path:
    candidates = sorted(
        Path("/usr/lib/postgresql").glob("*/bin"),
        key=lambda p: (int(p.parent.name) if p.parent.name.isdigit() else -1, p.parent.name),
    )
    if not candidates:
        raise RuntimeError("PostgreSQL binaries not found under /usr/lib/postgresql/*/bin")
    return candidates[-1]


def install_duckdb(version: str, expected_sha: str, dest_dir: Path) -> Path:
    dest_dir.mkdir(parents=True, exist_ok=True)
    asset = duckdb_asset_name(version)
    is_targz = asset.endswith(".tar.gz")
    ext = "tar.gz" if is_targz else "zip"
    archive = dest_dir / f"duckdb-{version}.{ext}"
    cli = dest_dir / "duckdb"
    if cli.is_file() and archive.is_file() and sha256_file(archive) == expected_sha:
        return cli
    url = f"https://github.com/duckdb/duckdb/releases/download/{version}/{asset}"
    run(["curl", "-sSfL", "-o", str(archive), url])
    got = sha256_file(archive)
    if got != expected_sha:
        raise RuntimeError(f"DuckDB {version} SHA-256 mismatch: expected {expected_sha}, got {got}")
    if is_targz:
        run(["tar", "-xzf", str(archive), "-C", str(dest_dir)])
    else:
        run(["unzip", "-o", "-q", str(archive), "-d", str(dest_dir)])
    cli.chmod(0o755)
    return cli


def cmd_setup(args: argparse.Namespace) -> int:
    repo = Path(args.repo)
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    opt = Path(args.duckdb_dir)

    # 1. Install PostgreSQL 19 (via PGDG) and stop the default cluster.
    pg_target = Path(f"/usr/lib/postgresql/{PG_MAJOR}/bin/postgres")
    if not pg_target.is_file():
        env = dict(os.environ, DEBIAN_FRONTEND="noninteractive")
        run(["apt-get", "update", "-qq"], env=env)
        run(
            ["apt-get", "install", "-y", "-qq", "postgresql-common", "ca-certificates", "curl"],
            env=env,
        )
        run(["/usr/share/postgresql-common/pgdg/apt.postgresql.org.sh", "-y"], env=env)
        run(["apt-get", "install", "-y", "-qq", f"postgresql-{PG_MAJOR}"], env=env)
    subprocess.run(["systemctl", "stop", "postgresql"], check=False)
    pg_bin = find_pg_bin()
    dpkg = subprocess.run(
        ["dpkg-query", "-W", "-f=${Package}\t${Version}\n", "postgresql*"],
        check=False,
        capture_output=True,
        text=True,
    ).stdout.strip()
    pg_version = subprocess.run(
        [str(pg_bin / "postgres"), "--version"], check=True, capture_output=True, text=True
    ).stdout.strip()

    # 2. Build the single multi-engine driver binary in release mode (without testing/verify).
    target_dir = repo / "target" / "standing"
    run(
        [
            "cargo",
            "build",
            "--release",
            "-q",
            "--manifest-path",
            str(repo / "tools" / "standing-driver" / "Cargo.toml"),
            "--target-dir",
            str(target_dir),
        ]
    )
    driver = target_dir / "release" / "rizzdb-standing-driver"
    ver_out = subprocess.run(
        [str(driver), "version"], check=True, capture_output=True, text=True
    ).stdout
    if "rizzdb_testing=false" not in ver_out:
        raise RuntimeError(f"standing-driver was built with testing enabled:\n{ver_out}")

    # 3. Install pinned DuckDB binaries with SHA-256 verification.
    duck_cur = install_duckdb(DUCKDB_CURRENT_VERSION, DUCKDB_CURRENT_SHA256, opt / "duckdb-current")
    duck_113 = install_duckdb(DUCKDB_PINNED_VERSION, DUCKDB_PINNED_SHA256, opt / "duckdb-113")

    info = {
        "driver": str(driver),
        "driver_sha256": sha256_file(driver),
        "driver_version": ver_out.strip().splitlines(),
        "postgres_bin": str(pg_bin),
        "postgres_version": pg_version,
        "postgres_sha256": sha256_file(pg_bin / "postgres"),
        "postgres_packages": dpkg.splitlines(),
        "duckdb_current": {
            "version": DUCKDB_CURRENT_VERSION,
            "archive_sha256": DUCKDB_CURRENT_SHA256,
            "cli": str(duck_cur),
            "cli_sha256": sha256_file(duck_cur),
        },
        "duckdb_pinned": {
            "version": DUCKDB_PINNED_VERSION,
            "archive_sha256": DUCKDB_PINNED_SHA256,
            "cli": str(duck_113),
            "cli_sha256": sha256_file(duck_113),
        },
    }
    (out / "standing-versions.json").write_text(json.dumps(info, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(info, indent=2), flush=True)
    return 0


def run_as_postgres(argv: list[str], *, check: bool = True) -> subprocess.CompletedProcess:
    return run(["su", "-", "postgres", "-c", subprocess.list2cmdline(argv)], check=check)


def cmd_oltp_pg(args: argparse.Namespace) -> int:
    nvme = Path(args.nvme) / "standing"
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    seed = args.seed

    # 1. RizzDB first (determines window length for this seed).
    rz_dir = nvme / f"rizzdb-pg-s{seed}"
    shutil.rmtree(rz_dir, ignore_errors=True)
    drop_page_cache()
    rz_json = out / f"standing-oltp-pg-rizzdb-s{seed}.json"
    run(
        [
            args.driver,
            "oltp",
            "--system",
            "rizzdb",
            "--dir",
            str(rz_dir),
            "--threads",
            "4",
            "--seed",
            str(seed),
            "--rows",
            str(args.rows),
            "--warmup",
            str(args.warmup),
            "--window",
            str(args.window),
            "--step",
            str(args.step),
            "--max-window",
            str(args.max_window),
            "--out-json",
            str(rz_json),
        ]
    )
    rz_total, rz_non_wal = du_rizzdb(rz_dir)
    rz_data = json.loads(rz_json.read_text(encoding="utf-8"))
    rz_data["du_total_bytes"] = rz_total
    rz_data["du_non_wal_bytes"] = rz_non_wal
    rz_json.write_text(json.dumps(rz_data, indent=2) + "\n", encoding="utf-8")
    shutil.rmtree(rz_dir, ignore_errors=True)

    pg_window = int(rz_data["window_target_secs"])

    # 2. PostgreSQL on a fresh NVMe cluster with RizzDB's exact window length.
    pg_bin = find_pg_bin()
    nvme.mkdir(parents=True, exist_ok=True)
    os.chmod(nvme, 0o755)
    pg_dir = nvme / f"pg-s{seed}"
    shutil.rmtree(pg_dir, ignore_errors=True)
    pg_dir.mkdir(parents=True, exist_ok=True)
    pg_pw = pwd.getpwnam("postgres")
    os.chown(pg_dir, pg_pw.pw_uid, pg_pw.pw_gid)
    os.chmod(pg_dir, 0o700)
    Path(PG_SOCKET_DIR).mkdir(parents=True, exist_ok=True)
    os.chown(PG_SOCKET_DIR, pg_pw.pw_uid, pg_pw.pw_gid)

    pg_log = pg_dir / "postmaster.log"
    run_as_postgres(
        [
            str(pg_bin / "initdb"),
            "-D",
            str(pg_dir),
            "--encoding=UTF8",
            "--no-locale",
            "--auth=trust",
        ]
    )
    with open(pg_dir / "postgresql.conf", "a", encoding="utf-8") as conf:
        conf.write(
            "\n# Standing comparison table protocol settings\n"
            "listen_addresses = ''\n"
            f"unix_socket_directories = '{PG_SOCKET_DIR}'\n"
            "shared_buffers = 4GB\n"
            "fsync = on\n"
            "synchronous_commit = on\n"
            "full_page_writes = on\n"
        )
    run_as_postgres([str(pg_bin / "pg_ctl"), "-D", str(pg_dir), "-l", str(pg_log), "-w", "start"])
    try:
        run_as_postgres([str(pg_bin / "createdb"), "-h", PG_SOCKET_DIR, "-U", "postgres", "bench"])
        drop_page_cache()
        pg_json = out / f"standing-oltp-pg-postgres-s{seed}.json"
        run(
            [
                args.driver,
                "oltp",
                "--system",
                "postgres",
                "--dir",
                str(pg_dir),
                "--pg-socket",
                PG_SOCKET_DIR,
                "--pg-user",
                "postgres",
                "--pg-dbname",
                "bench",
                "--threads",
                "4",
                "--seed",
                str(seed),
                "--rows",
                str(args.rows),
                "--warmup",
                str(args.warmup),
                "--window",
                str(pg_window),
                "--out-json",
                str(pg_json),
            ]
        )
        pg_total, pg_non_wal = du_postgres(pg_dir)
        pg_data = json.loads(pg_json.read_text(encoding="utf-8"))
        pg_data["du_total_bytes"] = pg_total
        pg_data["du_non_wal_bytes"] = pg_non_wal
        pg_json.write_text(json.dumps(pg_data, indent=2) + "\n", encoding="utf-8")
    finally:
        run_as_postgres(
            [str(pg_bin / "pg_ctl"), "-D", str(pg_dir), "-m", "immediate", "stop"], check=False
        )
        if pg_log.is_file():
            shutil.copy2(pg_log, out / f"standing-pg-server-s{seed}.log")
        shutil.rmtree(pg_dir, ignore_errors=True)
    return 0


def cmd_oltp_sqlite(args: argparse.Namespace) -> int:
    nvme = Path(args.nvme) / "standing"
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    seed = args.seed

    # 1. RizzDB 1-thread first.
    rz_dir = nvme / f"rizzdb-sq-s{seed}"
    shutil.rmtree(rz_dir, ignore_errors=True)
    drop_page_cache()
    rz_json = out / f"standing-oltp-sqlite-rizzdb-s{seed}.json"
    run(
        [
            args.driver,
            "oltp",
            "--system",
            "rizzdb",
            "--dir",
            str(rz_dir),
            "--threads",
            "1",
            "--seed",
            str(seed),
            "--rows",
            str(args.rows),
            "--warmup",
            str(args.warmup),
            "--window",
            str(args.window),
            "--step",
            str(args.step),
            "--max-window",
            str(args.max_window),
            "--out-json",
            str(rz_json),
        ]
    )
    rz_total, rz_non_wal = du_rizzdb(rz_dir)
    rz_data = json.loads(rz_json.read_text(encoding="utf-8"))
    rz_data["du_total_bytes"] = rz_total
    rz_data["du_non_wal_bytes"] = rz_non_wal
    rz_json.write_text(json.dumps(rz_data, indent=2) + "\n", encoding="utf-8")
    shutil.rmtree(rz_dir, ignore_errors=True)

    sq_window = int(rz_data["window_target_secs"])

    # 2. SQLite 1-thread with RizzDB's exact window length.
    sq_dir = nvme / f"sqlite-s{seed}"
    shutil.rmtree(sq_dir, ignore_errors=True)
    drop_page_cache()
    sq_json = out / f"standing-oltp-sqlite-sqlite-s{seed}.json"
    run(
        [
            args.driver,
            "oltp",
            "--system",
            "sqlite",
            "--dir",
            str(sq_dir),
            "--threads",
            "1",
            "--seed",
            str(seed),
            "--rows",
            str(args.rows),
            "--warmup",
            str(args.warmup),
            "--window",
            str(sq_window),
            "--out-json",
            str(sq_json),
        ]
    )
    sq_total, sq_non_wal = du_sqlite(sq_dir)
    sq_data = json.loads(sq_json.read_text(encoding="utf-8"))
    sq_data["du_total_bytes"] = sq_total
    sq_data["du_non_wal_bytes"] = sq_non_wal
    sq_json.write_text(json.dumps(sq_data, indent=2) + "\n", encoding="utf-8")
    shutil.rmtree(sq_dir, ignore_errors=True)
    return 0


def parse_duckdb_six_rounds(output: str) -> tuple[dict[str, list[float]], dict[str, float]]:
    """Parses 18 `Run Time (s): real X` lines (6 rounds of Q1, Q2, Q3); discards round 1, median of 5."""
    times_ms = [
        float(m) * 1000.0
        for m in re.findall(r"^Run Time \(s\): real ([0-9.]+)", output, re.MULTILINE)
    ]
    if len(times_ms) != 18:
        raise RuntimeError(
            f"expected 18 DuckDB Run Time lines (6 rounds x 3 queries), got {len(times_ms)}"
        )
    rounds = {
        "q1": times_ms[0::3],
        "q2": times_ms[1::3],
        "q3": times_ms[2::3],
    }
    medians = {q: statistics.median(vals[1:]) for q, vals in rounds.items()}
    return rounds, medians


def run_duckdb_sql(cli: Path, db_path: Path, sql: str, label: str) -> tuple[str, float]:
    t0 = time.monotonic()
    p = subprocess.run(
        [str(cli), "-bail", str(db_path)],
        input=sql,
        capture_output=True,
        text=True,
        check=False,
    )
    elapsed = time.monotonic() - t0
    combined = (p.stdout or "") + (p.stderr or "")
    if p.returncode != 0 or re.search(r"^([A-Za-z]+ )*Error: ", combined, re.MULTILINE):
        raise RuntimeError(f"DuckDB {label} failed (rc={p.returncode}):\n{combined}")
    return combined, elapsed


def duckdb_queries_sql(from_day: int) -> str:
    return (
        "SELECT SUM(amount) AS q1 FROM order_lines;\n"
        "SELECT SUM((category + 2) * s) AS q2 FROM "
        "(SELECT category, SUM(amount) AS s FROM order_lines GROUP BY category);\n"
        "SELECT SUM((category + 2) * s) AS q3 FROM "
        f"(SELECT category, SUM(amount) AS s FROM order_lines WHERE day >= {from_day} GROUP BY category);\n"
    )


def duckdb_export_sql(res_dir: Path, tag: str, from_day: int) -> str:
    q = [
        "SELECT SUM(amount) AS sum FROM order_lines",
        "SELECT category, SUM(amount) AS sum FROM order_lines GROUP BY category",
        f"SELECT category, SUM(amount) AS sum FROM order_lines WHERE day >= {from_day} GROUP BY category",
    ]
    return "".join(
        f"COPY ({sql}) TO '{res_dir}/q{i + 1}.duckdb-{tag}.csv' (HEADER, DELIMITER ',');\n"
        for i, sql in enumerate(q)
    )


def run_duckdb_config(
    *,
    cli: Path,
    version: str,
    tag: str,
    db_dir: Path,
    csv_path: Path,
    res_dir: Path,
    compare_script: Path,
    from_day: int,
    run_default_threads: bool,
) -> dict:
    shutil.rmtree(db_dir, ignore_errors=True)
    db_dir.mkdir(parents=True, exist_ok=True)
    db_path = db_dir / "duck.db"
    drop_page_cache()

    load_sql = (
        f"CREATE TABLE order_lines AS SELECT * FROM read_csv('{csv_path}', header = true, columns = "
        "{'id': 'BIGINT', 'order_id': 'BIGINT', 'product': 'BIGINT', 'category': 'BIGINT', "
        "'qty': 'BIGINT', 'price_cents': 'BIGINT', 'amount': 'BIGINT', 'day': 'BIGINT'});\n"
        "CHECKPOINT;\n"
    )
    _, load_secs = run_duckdb_sql(cli, db_path, load_sql, f"{tag} load")
    queries = duckdb_queries_sql(from_day)

    result: dict = {
        "system": f"duckdb-{tag}",
        "version": version,
        "load_secs": load_secs,
    }
    if run_default_threads:
        out_def, _ = run_duckdb_sql(
            cli, db_path, ".timer on\n" + queries * 6, f"{tag} default threads"
        )
        r_def, m_def = parse_duckdb_six_rounds(out_def)
        result["default_threads"] = {"rounds_ms": r_def, "median_ms": m_def}

    out_1t, _ = run_duckdb_sql(
        cli, db_path, "SET threads = 1;\n.timer on\n" + queries * 6, f"{tag} 1 thread"
    )
    r_1t, m_1t = parse_duckdb_six_rounds(out_1t)
    result["one_thread"] = {"rounds_ms": r_1t, "median_ms": m_1t}

    total_bytes = du_sb(db_dir)
    wal_bytes = sum(du_sb(Path(p)) for p in glob.glob(str(db_dir / "*.wal")))
    result["du_total_bytes"] = total_bytes
    result["du_non_wal_bytes"] = max(0, total_bytes - wal_bytes)

    # Separate untimed pass for result equality check (fails closed).
    run_duckdb_sql(cli, db_path, duckdb_export_sql(res_dir, tag, from_day), f"{tag} export")
    for q in (1, 2, 3):
        p = subprocess.run(
            [
                sys.executable,
                str(compare_script),
                "--min-rows",
                "1",
                str(res_dir / f"q{q}.rizzdb.csv"),
                str(res_dir / f"q{q}.duckdb-{tag}.csv"),
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        if p.returncode != 0:
            raise RuntimeError(f"result mismatch on {tag} Q{q}:\n{p.stdout}\n{p.stderr}")
    result["results_agree"] = True
    shutil.rmtree(db_dir, ignore_errors=True)
    return result


def cmd_analytics(args: argparse.Namespace) -> int:
    nvme = Path(args.nvme) / "standing"
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    opt = Path(args.duckdb_dir)
    run_idx = args.run_idx

    rz_dir = nvme / f"rizzdb-an-r{run_idx}"
    csv_path = nvme / f"lines-r{run_idx}.csv"
    res_dir = out / f"standing-an-r{run_idx}-results"
    shutil.rmtree(rz_dir, ignore_errors=True)
    shutil.rmtree(res_dir, ignore_errors=True)
    if csv_path.exists():
        csv_path.unlink()

    # 1. RizzDB fresh load, settle (no forced full compaction), 6 rounds Q1-Q3.
    drop_page_cache()
    rz_json = out / f"standing-analytics-rizzdb-r{run_idx}.json"
    run(
        [
            args.driver,
            "analytics",
            "--dir",
            str(rz_dir),
            "--lines",
            str(args.lines),
            "--seed",
            str(args.seed),
            "--csv",
            str(csv_path),
            "--results",
            str(res_dir),
            "--out-json",
            str(rz_json),
        ]
    )
    rz_total, rz_non_wal = du_rizzdb(rz_dir)
    rz_data = json.loads(rz_json.read_text(encoding="utf-8"))
    rz_data["du_total_bytes"] = rz_total
    rz_data["du_non_wal_bytes"] = rz_non_wal
    rz_json.write_text(json.dumps(rz_data, indent=2) + "\n", encoding="utf-8")
    shutil.rmtree(rz_dir, ignore_errors=True)

    from_day = int(rz_data.get("from_day", ANALYTICS_FROM_DAY))
    compare_script = Path(args.compare)

    try:
        # 2. DuckDB current (v1.5.6) at default threads and threads=1.
        duck_cur = opt / "duckdb-current" / "duckdb"
        cur_res = run_duckdb_config(
            cli=duck_cur,
            version=DUCKDB_CURRENT_VERSION,
            tag="current",
            db_dir=nvme / f"duck-cur-r{run_idx}",
            csv_path=csv_path,
            res_dir=res_dir,
            compare_script=compare_script,
            from_day=from_day,
            run_default_threads=True,
        )
        (out / f"standing-analytics-duckdb-current-r{run_idx}.json").write_text(
            json.dumps(cur_res, indent=2) + "\n", encoding="utf-8"
        )

        # 3. DuckDB pinned (v1.1.3) at threads=1.
        duck_113 = opt / "duckdb-113" / "duckdb"
        p_res = run_duckdb_config(
            cli=duck_113,
            version=DUCKDB_PINNED_VERSION,
            tag="113",
            db_dir=nvme / f"duck-113-r{run_idx}",
            csv_path=csv_path,
            res_dir=res_dir,
            compare_script=compare_script,
            from_day=from_day,
            run_default_threads=False,
        )
        (out / f"standing-analytics-duckdb-113-r{run_idx}.json").write_text(
            json.dumps(p_res, indent=2) + "\n", encoding="utf-8"
        )
    finally:
        if csv_path.exists():
            csv_path.unlink()
    return 0


def med_minmax(vals: list[float]) -> tuple[float, float, float]:
    s = sorted(vals)
    return statistics.median(s), s[0], s[-1]


def fmt_med(vals: list[float], prec: int = 1) -> str:
    m, lo, hi = med_minmax(vals)
    return f"{m:.{prec}f} ({lo:.{prec}f}–{hi:.{prec}f})"


def fmt_mib(byte_vals: list[float]) -> str:
    mibs = [b / (1024.0 * 1024.0) for b in byte_vals]
    return fmt_med(mibs, 1)


def parse_wall_times(out_dir: Path) -> list[tuple[str, int, str, str]]:
    rows = []
    for p in sorted(out_dir.glob("*.time")):
        text = p.read_text(encoding="utf-8", errors="replace")
        wall_m = re.search(r"wall_seconds:\s*(\d+)", text)
        user_m = re.search(r"User time \(seconds\):\s*([0-9.]+)", text)
        sys_m = re.search(r"System time \(seconds\):\s*([0-9.]+)", text)
        rss_m = re.search(r"Maximum resident set size \(kbytes\):\s*(\d+)", text)
        wall = int(wall_m.group(1)) if wall_m else 0
        cpu = f"{user_m.group(1)}s / {sys_m.group(1)}s" if user_m and sys_m else "-"
        rss = f"{int(rss_m.group(1)) // 1024} MiB" if rss_m else "-"
        rows.append((p.stem, wall, cpu, rss))
    return rows


def summarize_dir(out_dir: Path) -> str:
    def load_three(pattern: str) -> list[dict]:
        return [
            json.loads((out_dir / pattern.format(i)).read_text(encoding="utf-8")) for i in (1, 2, 3)
        ]

    lines = ["# Standing comparison table summary", ""]

    # Section 1: OLTP 4 threads vs PostgreSQL
    if all((out_dir / f"standing-oltp-pg-rizzdb-s{i}.json").is_file() for i in (1, 2, 3)):
        rz = load_three("standing-oltp-pg-rizzdb-s{}.json")
        pg = load_three("standing-oltp-pg-postgres-s{}.json")
        rz_tps = [d["tx_per_sec"] for d in rz]
        pg_tps = [d["tx_per_sec"] for d in pg]
        ratio_tps = statistics.median(rz_tps) / statistics.median(pg_tps)
        lines.extend(
            [
                "## 1. OLTP (4 threads) vs PostgreSQL",
                f"- tx/s: RizzDB {fmt_med(rz_tps, 1)}; PostgreSQL {fmt_med(pg_tps, 1)}; ratio {ratio_tps:.2f}x",
                (
                    f"- RizzDB p50/p99/p99.9 (µs): {fmt_med([d['pooled']['p50_us'] for d in rz])} / "
                    f"{fmt_med([d['pooled']['p99_us'] for d in rz])} / {fmt_med([d['pooled']['p999_us'] for d in rz])}"
                ),
                (
                    f"- PG p50/p99/p99.9 (µs): {fmt_med([d['pooled']['p50_us'] for d in pg])} / "
                    f"{fmt_med([d['pooled']['p99_us'] for d in pg])} / {fmt_med([d['pooled']['p999_us'] for d in pg])}"
                ),
                (
                    f"- Size total / non-WAL (MiB): RizzDB {fmt_mib([d['du_total_bytes'] for d in rz])} / "
                    f"{fmt_mib([d['du_non_wal_bytes'] for d in rz])}; "
                    f"PG {fmt_mib([d['du_total_bytes'] for d in pg])} / {fmt_mib([d['du_non_wal_bytes'] for d in pg])}"
                ),
                "",
            ]
        )

    # Section 2: Embedded 1 thread vs SQLite
    if all((out_dir / f"standing-oltp-sqlite-rizzdb-s{i}.json").is_file() for i in (1, 2, 3)):
        rz = load_three("standing-oltp-sqlite-rizzdb-s{}.json")
        sq = load_three("standing-oltp-sqlite-sqlite-s{}.json")
        rz_tps = [d["tx_per_sec"] for d in rz]
        sq_tps = [d["tx_per_sec"] for d in sq]
        ratio_tps = statistics.median(rz_tps) / statistics.median(sq_tps)
        lines.extend(
            [
                "## 2. Embedded (1 thread) vs SQLite",
                f"- tx/s: RizzDB {fmt_med(rz_tps, 1)}; SQLite {fmt_med(sq_tps, 1)}; ratio {ratio_tps:.2f}x",
                (
                    f"- RizzDB p50/p99/p99.9 (µs): {fmt_med([d['pooled']['p50_us'] for d in rz])} / "
                    f"{fmt_med([d['pooled']['p99_us'] for d in rz])} / {fmt_med([d['pooled']['p999_us'] for d in rz])}"
                ),
                (
                    f"- SQLite p50/p99/p99.9 (µs): {fmt_med([d['pooled']['p50_us'] for d in sq])} / "
                    f"{fmt_med([d['pooled']['p99_us'] for d in sq])} / {fmt_med([d['pooled']['p999_us'] for d in sq])}"
                ),
                (
                    f"- Size total / non-WAL (MiB): RizzDB {fmt_mib([d['du_total_bytes'] for d in rz])} / "
                    f"{fmt_mib([d['du_non_wal_bytes'] for d in rz])}; "
                    f"SQLite {fmt_mib([d['du_total_bytes'] for d in sq])} / {fmt_mib([d['du_non_wal_bytes'] for d in sq])}"
                ),
                "",
            ]
        )

    # Section 3: Analytics 10M vs DuckDB
    if all((out_dir / f"standing-analytics-rizzdb-r{i}.json").is_file() for i in (1, 2, 3)):
        rz = load_three("standing-analytics-rizzdb-r{}.json")
        dc = load_three("standing-analytics-duckdb-current-r{}.json")
        d1 = load_three("standing-analytics-duckdb-113-r{}.json")
        lines.append("## 3. Analytics (10M order_lines) vs DuckDB")
        for q in ("q1", "q2", "q3"):
            rz_q = [d["median_ms"][q] for d in rz]
            dc_def = [d["default_threads"]["median_ms"][q] for d in dc]
            dc_1t = [d["one_thread"]["median_ms"][q] for d in dc]
            d1_1t = [d["one_thread"]["median_ms"][q] for d in d1]
            r_def = statistics.median(rz_q) / statistics.median(dc_def)
            r_1t = statistics.median(rz_q) / statistics.median(dc_1t)
            r_113 = statistics.median(rz_q) / statistics.median(d1_1t)
            lines.append(
                f"- {q.upper()}: RizzDB {fmt_med(rz_q, 2)} ms; "
                f"DuckDB {DUCKDB_CURRENT_VERSION} def {fmt_med(dc_def, 2)} ms ({r_def:.2f}x); "
                f"1t {fmt_med(dc_1t, 2)} ms ({r_1t:.2f}x); "
                f"{DUCKDB_PINNED_VERSION} 1t {fmt_med(d1_1t, 2)} ms ({r_113:.2f}x)"
            )
        lines.append(
            f"- Size total / non-WAL (MiB): RizzDB {fmt_mib([d['du_total_bytes'] for d in rz])} / "
            f"{fmt_mib([d['du_non_wal_bytes'] for d in rz])}; "
            f"DuckDB {DUCKDB_CURRENT_VERSION} {fmt_mib([d['du_total_bytes'] for d in dc])}"
        )
        lines.append("")

    # Per-command wall-time table (from *.time).
    wall_rows = parse_wall_times(out_dir)
    if wall_rows:
        lines.extend(
            [
                "## Per-command wall times",
                "",
                "| Command | Wall (s) | User / Sys CPU | Peak RSS |",
                "| --- | ---: | --- | ---: |",
            ]
        )
        total_wall = 0
        for name, wall, cpu, rss in wall_rows:
            total_wall += wall
            lines.append(f"| `{name}` | {wall} | {cpu} | {rss} |")
        lines.append(f"| **Total** | **{total_wall}** | | |")
        lines.append("")

    return "\n".join(lines)


def cmd_summarize(args: argparse.Namespace) -> int:
    out = Path(args.out)
    md = summarize_dir(out)
    (out / "standing-summary.md").write_text(md, encoding="utf-8")
    print(md, flush=True)
    return 0


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(description=__doc__)
    sub = p.add_subparsers(dest="cmd", required=True)

    s = sub.add_parser("setup")
    s.add_argument("--repo", required=True)
    s.add_argument("--out", required=True)
    s.add_argument("--duckdb-dir", default="/opt")
    s.set_defaults(func=cmd_setup)

    for name, fn in (("oltp-pg", cmd_oltp_pg), ("oltp-sqlite", cmd_oltp_sqlite)):
        o = sub.add_parser(name)
        o.add_argument("--driver", required=True)
        o.add_argument("--nvme", required=True)
        o.add_argument("--out", required=True)
        o.add_argument("--seed", type=int, required=True)
        o.add_argument("--rows", type=int, default=1_000_000)
        o.add_argument("--warmup", type=int, default=30)
        o.add_argument("--window", type=int, default=120)
        o.add_argument("--step", type=int, default=120)
        o.add_argument("--max-window", type=int, default=600)
        o.set_defaults(func=fn)

    a = sub.add_parser("analytics")
    a.add_argument("--driver", required=True)
    a.add_argument("--compare", required=True)
    a.add_argument("--nvme", required=True)
    a.add_argument("--out", required=True)
    a.add_argument("--duckdb-dir", default="/opt")
    a.add_argument("--run-idx", type=int, required=True)
    a.add_argument("--lines", type=int, default=10_000_000)
    a.add_argument("--seed", type=int, default=1)
    a.set_defaults(func=cmd_analytics)

    m = sub.add_parser("summarize")
    m.add_argument("--out", required=True)
    m.set_defaults(func=cmd_summarize)
    return p


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    return int(args.func(args))


if __name__ == "__main__":
    raise SystemExit(main())
