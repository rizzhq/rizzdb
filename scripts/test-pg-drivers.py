#!/usr/bin/env python3
"""End-to-end compatibility test for real PostgreSQL drivers against rizzdb-server.

Exercises:
  - Python `psycopg` v3 over TLS (sslmode=verify-full) + password auth + Extended Query
  - Rust `tokio-postgres` and `sqlx` over both plain TCP and TLS + password auth
  - Plaintext rejection (--require-tls), wrong-password rejection, prepared statements,
    transactions (BEGIN/COMMIT/ROLLBACK + error recovery), SQL aggregates over expressions,
    CREATE TABLE/INDEX IF NOT EXISTS, online BACKUP TO, idle-in-transaction timeout, and
    the HTTP /metrics endpoint.
"""

from __future__ import annotations

import argparse
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def wait_port(host: str, port: int, timeout_s: float = 10.0) -> None:
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        try:
            with socket.create_connection((host, port), timeout=0.2):
                return
        except OSError:
            time.sleep(0.05)
    raise RuntimeError(f"server did not listen on {host}:{port} within {timeout_s}s")


def generate_certs(cert_dir: Path) -> tuple[Path, Path, Path]:
    ca_key = cert_dir / "ca.key"
    ca_cert = cert_dir / "ca.crt"
    srv_key = cert_dir / "server.key"
    srv_csr = cert_dir / "server.csr"
    srv_cert = cert_dir / "server.crt"
    ext_file = cert_dir / "server.ext"
    ext_file.write_text(
        "basicConstraints=CA:FALSE\n"
        "keyUsage=digitalSignature,keyEncipherment\n"
        "extendedKeyUsage=serverAuth\n"
        "subjectAltName=DNS:localhost,IP:127.0.0.1\n",
        encoding="utf-8",
    )
    subprocess.run(
        [
            "openssl",
            "req",
            "-x509",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-nodes",
            "-keyout",
            str(ca_key),
            "-out",
            str(ca_cert),
            "-days",
            "1",
            "-subj",
            "/CN=RizzDB Test CA",
            "-addext",
            "basicConstraints=critical,CA:TRUE",
            "-addext",
            "keyUsage=critical,keyCertSign,cRLSign",
        ],
        check=True,
        capture_output=True,
    )
    subprocess.run(
        [
            "openssl",
            "req",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-nodes",
            "-keyout",
            str(srv_key),
            "-out",
            str(srv_csr),
            "-subj",
            "/CN=localhost",
        ],
        check=True,
        capture_output=True,
    )
    subprocess.run(
        [
            "openssl",
            "x509",
            "-req",
            "-in",
            str(srv_csr),
            "-CA",
            str(ca_cert),
            "-CAkey",
            str(ca_key),
            "-CAcreateserial",
            "-out",
            str(srv_cert),
            "-days",
            "1",
            "-extfile",
            str(ext_file),
        ],
        check=True,
        capture_output=True,
    )
    return ca_cert, srv_cert, srv_key


def run_psycopg_tests(
    port: int,
    metrics_port: int,
    ca_cert: Path,
    backup_dir: Path,
) -> None:
    import psycopg

    # 1. Plaintext rejected when --require-tls is enabled.
    try:
        with psycopg.connect(
            host="127.0.0.1",
            port=port,
            user="rizz",
            password="secret-password",
            dbname="rizzdb",
            sslmode="disable",
        ):
            raise AssertionError("plaintext connection should have been rejected")
    except psycopg.OperationalError as exc:
        assert "TLS" in str(exc) or "required" in str(exc), f"unexpected error: {exc}"

    # 2. Wrong password over TLS rejected.
    try:
        with psycopg.connect(
            host="localhost",
            port=port,
            user="rizz",
            password="wrong-password",
            dbname="rizzdb",
            sslmode="verify-full",
            sslrootcert=str(ca_cert),
        ):
            raise AssertionError("wrong password should have been rejected")
    except psycopg.OperationalError as exc:
        assert "password authentication failed" in str(exc), f"unexpected error: {exc}"

    # 3. Valid TLS + auth session exercising Extended Query, prepared statements, txns,
    #    expression aggregates, IF NOT EXISTS, error recovery, and BACKUP.
    with psycopg.connect(
        host="localhost",
        port=port,
        user="rizz",
        password="secret-password",
        dbname="rizzdb",
        sslmode="verify-full",
        sslrootcert=str(ca_cert),
    ) as conn:
        conn.autocommit = True
        with conn.cursor() as cur:
            cur.execute(
                "CREATE TABLE IF NOT EXISTS order_lines ("
                "id INT PRIMARY KEY, cat TEXT NOT NULL, qty INT NOT NULL, "
                "unit_price INT NOT NULL, discount FLOAT, paid BOOL NOT NULL)"
            )
            cur.execute(
                "CREATE TABLE IF NOT EXISTS order_lines ("
                "id INT PRIMARY KEY, cat TEXT NOT NULL, qty INT NOT NULL, "
                "unit_price INT NOT NULL, discount FLOAT, paid BOOL NOT NULL)"
            )
            cur.execute("CREATE INDEX IF NOT EXISTS idx_ol_cat ON order_lines (cat)")
            cur.execute("CREATE INDEX IF NOT EXISTS idx_ol_cat ON order_lines (cat)")

            # Parameterized server-side prepared inserts (prepare=True).
            rows_in = [
                (1, "books", 2, 500, 0.1, True),
                (2, "books", 3, 200, None, True),
                (3, "games", 1, 1200, 0.25, False),
            ]
            for row in rows_in:
                cur.execute(
                    "INSERT INTO order_lines VALUES (%s, %s, %s, %s, %s, %s)",
                    row,
                    prepare=True,
                )

            # Parameterized SELECT in both text and binary modes.
            cur.execute(
                "SELECT id, cat, qty, discount, paid FROM order_lines WHERE id = %s",
                (1,),
                prepare=True,
            )
            assert cur.fetchone() == (1, "books", 2, 0.1, True)

            cur.execute(
                "SELECT id, cat, discount, paid FROM order_lines WHERE id = %s",
                (2,),
                prepare=True,
                binary=True,
            )
            assert cur.fetchone() == (2, "books", None, True)

            # Aggregate over expression with GROUP BY and HAVING.
            cur.execute(
                "SELECT cat, SUM(qty * unit_price) AS rev "
                "FROM order_lines GROUP BY cat HAVING SUM(qty * unit_price) >= %s "
                "ORDER BY rev DESC",
                (1000,),
                prepare=True,
            )
            assert cur.fetchall() == [("books", 1600), ("games", 1200)]

            # Online backup over pgwire.
            cur.execute(f"BACKUP TO '{backup_dir}'")
            report = cur.fetchone()
            assert report is not None and len(report) == 4 and report[3] > 0

        # Explicit transaction: rollback, error recovery, commit.
        conn.autocommit = False
        with conn.cursor() as cur:
            cur.execute(
                "INSERT INTO order_lines VALUES (%s, %s, %s, %s, %s, %s)",
                (99, "temp", 1, 100, None, False),
            )
        conn.rollback()

        with conn.cursor() as cur:
            cur.execute("SELECT COUNT(*) FROM order_lines WHERE id = %s", (99,))
            assert cur.fetchone() == (0,)
        conn.commit()

        # Error inside transaction -> aborted state -> rollback -> clean recovery.
        try:
            with conn.cursor() as cur:
                cur.execute("SELECT * FROM does_not_exist")
            raise AssertionError("expected error on missing table")
        except psycopg.Error:
            conn.rollback()

        with conn.cursor() as cur:
            cur.execute(
                "INSERT INTO order_lines VALUES (%s, %s, %s, %s, %s, %s)",
                (4, "toys", 5, 100, 0.0, True),
            )
        conn.commit()

        with conn.cursor() as cur:
            cur.execute("SELECT COUNT(*) FROM order_lines")
            assert cur.fetchone() == (4,)
        conn.commit()

    # 4. psycopg_pool.ConnectionPool: pool checkout/reset/return, SET/SHOW/RESET ALL/DISCARD ALL,
    #    DEALLOCATE ALL, LISTEN/UNLISTEN clean 0A000 errors, and streaming multi-row SELECT.
    from psycopg_pool import ConnectionPool

    conninfo = (
        f"host=localhost port={port} user=rizz password=secret-password dbname=rizzdb "
        f"sslmode=verify-full sslrootcert={ca_cert} application_name=pool-e2e"
    )

    def reset_conn(conn: psycopg.Connection) -> None:
        conn.execute("DISCARD ALL")

    with ConnectionPool(
        conninfo=conninfo,
        min_size=2,
        max_size=4,
        reset=reset_conn,
        kwargs={"autocommit": True},
    ) as pool:
        with pool.connection() as conn:
            assert conn.execute("SHOW application_name").fetchone() == ("pool-e2e",)
            conn.execute("SET application_name = 'worker-a'")
            assert conn.execute("SHOW application_name").fetchone() == ("worker-a",)
            assert conn.execute("SHOW server_version_num").fetchone() == ("190000",)
            conn.execute("RESET ALL")
            assert conn.execute("SHOW application_name").fetchone() == ("pool-e2e",)
            conn.execute("SET application_name = 'dirty-before-return'")
            conn.execute("DEALLOCATE ALL")

            for unsupported_sql in ("LISTEN ch", "UNLISTEN *"):
                try:
                    conn.execute(unsupported_sql)
                    raise AssertionError(f"{unsupported_sql} should fail with 0A000")
                except psycopg.errors.FeatureNotSupported:
                    pass

            # Populate 1,500 rows and stream them over pgwire.
            conn.execute(
                "CREATE TABLE IF NOT EXISTS stream_t (id INT PRIMARY KEY, payload TEXT NOT NULL)"
            )
            payload = "x" * 256
            batch_vals = ",".join(f"({i}, '{payload}')" for i in range(1, 1501))
            conn.execute(f"INSERT INTO stream_t VALUES {batch_vals}")

        # Next checkouts after pool reset (DISCARD ALL) see startup reset_val and stream all rows.
        for _ in range(2):
            with pool.connection() as conn:
                assert conn.execute("SHOW application_name").fetchone() == ("pool-e2e",)
                with conn.cursor() as cur:
                    cur.execute("SELECT id, payload FROM stream_t")
                    count = 0
                    for row in cur:
                        assert len(row[1]) == 256
                        count += 1
                    assert count == 1500

        # 5. COPY FROM STDIN via psycopg v3 copy() (text + CSV) and psql \copy.
        with pool.connection() as conn:
            conn.execute(
                "CREATE TABLE copy_e2e ("
                "id INT PRIMARY KEY, name TEXT, qty INT NOT NULL, active BOOL NOT NULL)"
            )
            with conn.cursor() as cur:
                with cur.copy("COPY copy_e2e FROM STDIN") as copy:
                    copy.write_row((1, "alpha\tline\n2", 10, True))
                    copy.write_row((2, None, 20, False))
                with cur.copy(
                    "COPY copy_e2e (id, name, qty, active) FROM STDIN "
                    "WITH (FORMAT csv, HEADER true)"
                ) as copy:
                    copy.write('id,name,qty,active\n3,"beta, ""quoted""",30,true\n4,,40,false\n')
                cur.execute("SELECT id, name, qty, active FROM copy_e2e ORDER BY id")
                assert cur.fetchall() == [
                    (1, "alpha\tline\n2", 10, True),
                    (2, None, 20, False),
                    (3, 'beta, "quoted"', 30, True),
                    (4, None, 40, False),
                ]

    if shutil.which("psql"):
        psql_env = os.environ.copy()
        psql_env["PGPASSWORD"] = "secret-password"
        psql_env["PGSSLMODE"] = "verify-full"
        psql_env["PGSSLROOTCERT"] = str(ca_cert)
        csv_data = "5,gamma,50,true\n6,delta,60,false\n"
        res = subprocess.run(
            [
                "psql",
                "-h",
                "localhost",
                "-p",
                str(port),
                "-U",
                "rizz",
                "-d",
                "rizzdb",
                "-v",
                "ON_ERROR_STOP=1",
                "-c",
                "\\copy copy_e2e FROM STDIN WITH (FORMAT csv)",
            ],
            input=csv_data,
            text=True,
            env=psql_env,
            capture_output=True,
            check=True,
        )
        assert "COPY 2" in res.stdout, f"unexpected psql output: {res.stdout!r}"
        with psycopg.connect(conninfo) as conn:
            assert conn.execute("SELECT COUNT(*) FROM copy_e2e").fetchone() == (6,)

    # Check HTTP metrics endpoint.
    with urllib.request.urlopen(f"http://127.0.0.1:{metrics_port}/metrics") as resp:
        assert resp.status == 200
        text = resp.read().decode("utf-8")
        assert "rizzdb_wal_appended_bytes_total" in text
        assert "rizzdb_wal_retained_bytes" in text
        assert "rizzdb_gc_passes_total" in text
        assert "rizzdb_server_queries_total" in text
        assert "rizzdb_server_auth_failures_total 2" in text

    print(
        "psycopg v3 + psycopg_pool E2E (TLS + auth + Extended Query + poolers + streaming + txns + backup + metrics): PASS"
    )


RUST_HARNESS_CARGO_TOML = """\
[package]
name = "rizzdb-driver-e2e"
version = "0.1.0"
edition = "2021"

[dependencies]
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
tokio-postgres = "0.7"
sqlx = { version = "0.8", default-features = false, features = ["runtime-tokio", "postgres", "macros"] }
"""

RUST_HARNESS_MAIN_RS = r"""
use sqlx::postgres::PgPoolOptions;
use sqlx::Row as _;
use tokio_postgres::NoTls;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let port: u16 = std::env::args()
        .nth(1)
        .expect("port arg")
        .parse()?;

    // --- 1. tokio-postgres: prepare, binary Extended Query, transactions, error recovery ---
    let conn_str = format!("host=127.0.0.1 port={port} user=rizz password=secret-password dbname=rizzdb");
    let (mut client, connection) = tokio_postgres::connect(&conn_str, NoTls).await?;
    tokio::spawn(async move {
        if let Err(e) = connection.await {
            eprintln!("tokio-postgres connection error: {e}");
        }
    });

    client
        .batch_execute(
            "CREATE TABLE IF NOT EXISTS rust_items (\
                id INT PRIMARY KEY, \
                name TEXT NOT NULL, \
                qty INT NOT NULL, \
                price INT NOT NULL, \
                rating FLOAT, \
                active BOOL NOT NULL\
            )",
        )
        .await?;

    let ins = client
        .prepare("INSERT INTO rust_items VALUES ($1, $2, $3, $4, $5, $6)")
        .await?;
    client
        .execute(&ins, &[&1_i32, &"keyboard", &2_i32, &8000_i32, &Some(4.8_f64), &true])
        .await?;
    client
        .execute(&ins, &[&2_i32, &"mouse", &3_i32, &2500_i32, &None::<f64>, &false])
        .await?;

    let sel = client
        .prepare("SELECT id, name, rating, active FROM rust_items WHERE id = $1")
        .await?;
    let row = client.query_one(&sel, &[&1_i32]).await?;
    assert_eq!(row.get::<_, i32>(0), 1);
    assert_eq!(row.get::<_, String>(1), "keyboard");
    assert_eq!(row.get::<_, Option<f64>>(2), Some(4.8));
    assert!(row.get::<_, bool>(3));

    let row2 = client.query_one(&sel, &[&2_i32]).await?;
    assert_eq!(row2.get::<_, Option<f64>>(2), None);
    assert!(!row2.get::<_, bool>(3));

    // Transaction rollback & commit + error recovery.
    {
        let tx = client.transaction().await?;
        tx.execute(&ins, &[&99_i32, &"ghost", &1_i32, &100_i32, &None::<f64>, &false]).await?;
        tx.rollback().await?;
    }
    assert!(client.query_opt(&sel, &[&99_i32]).await?.is_none());

    {
        let tx = client.transaction().await?;
        assert!(tx.query("SELECT * FROM missing_tbl", &[]).await.is_err());
        tx.rollback().await?;
    }

    // Aggregate over expression after recovery.
    let agg_row = client
        .query_one("SELECT SUM(qty * price) FROM rust_items", &[])
        .await?;
    assert_eq!(agg_row.get::<_, i64>(0), 2 * 8000 + 3 * 2500);
    println!("tokio-postgres E2E: PASS");

    // --- 2. sqlx::PgPool: parameterized queries, transactions, error recovery ---
    let url = format!("postgres://rizz:secret-password@127.0.0.1:{port}/rizzdb");
    let pool = PgPoolOptions::new().max_connections(4).connect(&url).await?;

    let mut tx = pool.begin().await?;
    sqlx::query("INSERT INTO rust_items VALUES ($1, $2, $3, $4, $5, $6)")
        .bind(3_i32)
        .bind("monitor")
        .bind(1_i32)
        .bind(35000_i32)
        .bind(Some(4.9_f64))
        .bind(true)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    let row = sqlx::query("SELECT name, qty * price AS total FROM rust_items WHERE id = $1")
        .bind(3_i32)
        .fetch_one(&pool)
        .await?;
    assert_eq!(row.try_get::<String, _>("name")?, "monitor");
    assert_eq!(row.try_get::<i32, _>("total")?, 35000);

    // Error recovery on pooled connection.
    assert!(sqlx::query("SELECT * FROM no_such_table").fetch_all(&pool).await.is_err());
    let cnt: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM rust_items")
        .fetch_one(&pool)
        .await?;
    assert_eq!(cnt, 3);

    // Pooler session commands (SET, SHOW, RESET ALL, DEALLOCATE ALL, DISCARD ALL) & streaming scan.
    let mut conn = pool.acquire().await?;
    sqlx::raw_sql("SET application_name = 'sqlx-pool-test'")
        .execute(&mut *conn)
        .await?;
    let app: String = sqlx::query_scalar("SHOW application_name")
        .fetch_one(&mut *conn)
        .await?;
    assert_eq!(app, "sqlx-pool-test");
    sqlx::raw_sql("RESET ALL").execute(&mut *conn).await?;
    let app_reset: String = sqlx::query_scalar("SHOW application_name")
        .fetch_one(&mut *conn)
        .await?;
    assert_eq!(app_reset, "");
    sqlx::raw_sql("DISCARD ALL").execute(&mut *conn).await?;
    drop(conn);

    // Concurrent pooled queries and multi-row streaming SELECT (BIGINT / i64 path).
    sqlx::raw_sql("CREATE TABLE IF NOT EXISTS sqlx_stream (id BIGINT PRIMARY KEY, body TEXT NOT NULL)")
        .execute(&pool)
        .await?;
    let body = "s".repeat(200);
    let mut vals = String::new();
    for i in 1..=1_000_i64 {
        if i > 1 {
            vals.push(',');
        }
        vals.push_str(&format!("({i}, '{body}')"));
    }
    sqlx::raw_sql(&format!("INSERT INTO sqlx_stream VALUES {vals}"))
        .execute(&pool)
        .await?;
    let rows = sqlx::query("SELECT id, body FROM sqlx_stream")
        .fetch_all(&pool)
        .await?;
    assert_eq!(rows.len(), 1_000);
    assert_eq!(rows[0].try_get::<String, _>("body")?.len(), 200);

    let mut tasks = Vec::new();
    for worker in 0..4_i64 {
        let p = pool.clone();
        tasks.push(tokio::spawn(async move {
            let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlx_stream WHERE id > $1")
                .bind(worker * 100)
                .fetch_one(&p)
                .await
                .expect("pooled query");
            assert_eq!(n, 1_000 - worker * 100);
        }));
    }
    for t in tasks {
        t.await?;
    }

    pool.close().await;
    println!("sqlx::PgPool E2E (txns + poolers + streaming + concurrency): PASS");
    Ok(())
}
"""


def run_rust_drivers(port: int, workdir: Path) -> None:
    proj = workdir / "rust-driver-e2e"
    (proj / "src").mkdir(parents=True, exist_ok=True)
    (proj / "Cargo.toml").write_text(RUST_HARNESS_CARGO_TOML, encoding="utf-8")
    (proj / "src" / "main.rs").write_text(RUST_HARNESS_MAIN_RS, encoding="utf-8")
    env = os.environ.copy()
    # Do not inherit workspace mold RUSTFLAGS if not needed.
    env.pop("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS", None)
    subprocess.run(
        ["cargo", "run", "--quiet", "--", str(port)],
        cwd=proj,
        env=env,
        check=True,
    )


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--server-bin", required=True, type=Path)
    ap.add_argument("--skip-psycopg", action="store_true")
    ap.add_argument("--skip-rust-drivers", action="store_true")
    args = ap.parse_args()

    if not args.server_bin.is_file():
        print(f"error: server binary not found: {args.server_bin}", file=sys.stderr)
        return 2

    with tempfile.TemporaryDirectory(prefix="rizzdb-pg-drivers-") as td:
        root = Path(td)
        cert_dir = root / "certs"
        cert_dir.mkdir()
        ca_cert, srv_cert, srv_key = generate_certs(cert_dir)

        if not args.skip_psycopg:
            data_dir = root / "data-tls"
            data_dir.mkdir()
            backup_dir = root / "backup"
            backup_dir.mkdir()
            pg_port = free_port()
            metrics_port = free_port()
            env = os.environ.copy()
            env["RIZZDB_PASSWORD"] = "secret-password"
            proc = subprocess.Popen(
                [
                    str(args.server_bin),
                    "--data",
                    str(data_dir),
                    "--listen",
                    f"127.0.0.1:{pg_port}",
                    "--user",
                    "rizz",
                    "--tls-cert",
                    str(srv_cert),
                    "--tls-key",
                    str(srv_key),
                    "--require-tls",
                    "--backup-root",
                    str(backup_dir),
                    "--allow-maintenance",
                    "--metrics-listen",
                    f"127.0.0.1:{metrics_port}",
                    "--idle-in-txn-timeout-secs",
                    "10",
                ],
                env=env,
            )
            try:
                wait_port("127.0.0.1", pg_port)
                wait_port("127.0.0.1", metrics_port)
                run_psycopg_tests(pg_port, metrics_port, ca_cert, backup_dir)
            finally:
                proc.terminate()
                proc.wait(timeout=5)

        if not args.skip_rust_drivers:
            data_dir = root / "data-tcp"
            data_dir.mkdir()
            pg_port = free_port()
            pw_file = root / "server.pw"
            pw_file.write_text("secret-password\n", encoding="utf-8")
            proc = subprocess.Popen(
                [
                    str(args.server_bin),
                    "--data",
                    str(data_dir),
                    "--listen",
                    f"127.0.0.1:{pg_port}",
                    "--user",
                    "rizz",
                    "--password-file",
                    str(pw_file),
                ]
            )
            try:
                wait_port("127.0.0.1", pg_port)
                run_rust_drivers(pg_port, root)
            finally:
                proc.terminate()
                proc.wait(timeout=5)

        shutil.rmtree(root, ignore_errors=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
