#!/usr/bin/env python3
"""TXN: SQL DML over pgwire can never use the ADR-0081 write-set spill / chunked commit.

Every SQL INSERT/UPDATE/DELETE on a session transaction runs under a statement
savepoint (crates/rizzdb-query/src/sql/ddl.rs:412 with_stmt_savepoint) and
Txn::maybe_spill_before never spills while a savepoint is active
(crates/rizzdb-txn/src/txn/mod.rs ~815), so the write set stays in memory and
check_write_budget (crates/rizzdb-txn/src/txn/write.rs:74-101) rejects the
transaction at MAX_RECORD = 16 MiB with SQLSTATE 54000 -- both for one large
statement and for an explicit transaction of many small statements.

Usage: python3 TXN-sql-dml-16mib-cap.py <port>     (needs: pip install "psycopg[binary]")
"""
import sys
import psycopg

PORT = int(sys.argv[1])
a = psycopg.connect(f"host=127.0.0.1 port={PORT} user=postgres dbname=postgres", autocommit=True)
a.execute("DROP TABLE IF EXISTS cap16")
a.execute("CREATE TABLE cap16 (id INT PRIMARY KEY, pad TEXT)")


def run(label, stmts):
    try:
        for s in stmts:
            a.execute(s)
        print(f"{label}: ok rows={a.execute('SELECT count(*) FROM cap16').fetchone()[0]}")
    except psycopg.Error as e:
        print(f"{label}: ERR {e.sqlstate} {str(e).splitlines()[0]}")
        try:
            a.execute("ROLLBACK")
        except psycopg.Error:
            pass
    a.execute("DELETE FROM cap16 WHERE id <= 10000")
    a.execute("DELETE FROM cap16")


ins = "INSERT INTO cap16 SELECT g, repeat('x', 1000) FROM generate_series({}, {}) AS g"
run("autocommit INSERT..SELECT 10000 x 1KiB (~10 MiB)", [ins.format(1, 10000)])
run("autocommit INSERT..SELECT 30000 x 1KiB (~30 MiB)", [ins.format(1, 30000)])
run(
    "BEGIN; 30 x INSERT..SELECT 1000 x 1KiB; COMMIT",
    ["BEGIN"] + [ins.format(i * 1000 + 1, i * 1000 + 1000) for i in range(30)] + ["COMMIT"],
)

# A plain single-column UPDATE of one million small rows hits the same cap.
a.execute("DROP TABLE IF EXISTS upd16")
a.execute("CREATE TABLE upd16 (id INT PRIMARY KEY, v INT NOT NULL, pad TEXT)")
for i in range(10):
    a.execute(
        "INSERT INTO upd16 SELECT g, 0, 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa' "
        f"FROM generate_series({i * 100000 + 1}, {(i + 1) * 100000}) AS g"
    )
for sql in ("UPDATE upd16 SET v = v + 1 WHERE id <= 100000", "UPDATE upd16 SET v = v + 1"):
    try:
        print(f"1M-row table: {sql}: ok rows={a.execute(sql).rowcount}")
    except psycopg.Error as e:
        print(f"1M-row table: {sql}: ERR {e.sqlstate} {str(e).splitlines()[0]}")
a.execute("DROP TABLE upd16")
a.execute("DROP TABLE cap16")
