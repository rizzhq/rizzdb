"""Reproduce the Astra assessment from the repository root, using only disposable databases.

The report compares client observations. Exit 1 indicates a difference from PostgreSQL
or a failed recovery/visibility expectation. No existing data directory is opened.
"""
import argparse
from contextlib import closing, contextmanager
from decimal import Decimal
import json
from pathlib import Path
import runpy
import subprocess
from tempfile import TemporaryDirectory

import psycopg

HELPERS = runpy.run_path("scripts/verify-pg-compat.py")
LAYOUTS = ("row", "column")
N = 5000


@contextmanager
def rizz(server, root, data):
    port = HELPERS["free_port"]()
    with subprocess.Popen(
        [str(server), "--listen", f"127.0.0.1:{port}", "--data", str(data),
         "--backup-root", str(root / "backups"), "--allow-maintenance"],
        stdout=subprocess.DEVNULL,
    ) as process:
        try:
            HELPERS["wait_port"]("127.0.0.1", port, "RizzDB")
            yield f"host=127.0.0.1 port={port} user=postgres dbname=postgres", process
        finally:
            if process.poll() is None:
                process.terminate()
                process.wait(timeout=10)


def connect(dsn):
    return psycopg.connect(dsn, autocommit=True, prepare_threshold=None)


def error_code(action):
    try:
        action()
    except psycopg.Error as error:
        return error.sqlstate
    return "OK"


def ids(c, t):
    return [r[0] for r in c.execute(f"SELECT id FROM {t} ORDER BY id")]


def tx_cases(c, observer, storage, options):
    q = c.execute
    cases = {}
    batches = ("simple", "pipeline", "explicit", "pipeline_tx", "pipeline_sync")
    for case in (*batches, "savepoint", "unquoted", "ddl", "ddl_error", "copy"):
        t = f"ledger_{case}_{storage}"
        q(f"CREATE TABLE {t} (id INT PRIMARY KEY, qty INT CHECK(qty>0)){options}")
        code = "OK"
        if case in batches:
            insert = f"INSERT INTO {t} VALUES (1,1)"
            if case in ("explicit", "pipeline_tx"):
                q("BEGIN")
            if case.startswith("pipeline"):
                def pair():
                    with c.pipeline() as pipeline:
                        q(insert)
                        if case == "pipeline_sync":
                            pipeline.sync()
                        q(insert)
                code = error_code(pair)
            else:
                code = error_code(lambda: q(f"{insert}; {insert}"))
            if case in ("explicit", "pipeline_tx"):
                q("ROLLBACK")
        else:
            q("BEGIN")
            q(f"INSERT INTO {t} VALUES (1,1)")
            if case in ("savepoint", "unquoted"):
                first, second = ('"A"', '"a"') if case == "savepoint" else ("A", "a")
                q(f"SAVEPOINT {first}")
                q(f"INSERT INTO {t} VALUES (2,1)")
                q(f"SAVEPOINT {second}")
                q(f"INSERT INTO {t} VALUES (3,1)")
                q(f"ROLLBACK TO {first}")
                q("COMMIT")
            elif case == "copy":
                q("SAVEPOINT s")

                def invalid_copy():
                    with c.cursor().copy(f"COPY {t} FROM STDIN") as cp:
                        cp.write("2\t20\n3\t-10\n")

                code = error_code(invalid_copy)
                q("ROLLBACK TO s")
                q("COMMIT")
            else:
                dest = f"log_{storage}" if case == "ddl" else t
                code = error_code(lambda: q(f"CREATE TABLE {dest} (id INT PRIMARY KEY)"))
                q("ROLLBACK")
        cases[case] = [code, ids(observer, t)]
    return cases


def amounts(c, storage, options):
    t = f"sales_{storage}"
    q = c.execute
    q(f"CREATE TABLE {t} (id INT PRIMARY KEY, unit NUMERIC(18,2), total NUMERIC(18,2)){options}")
    # Cents 1..300, ordered to expose repeating quotients as well as exact thirds.
    with c.cursor().copy(f"COPY {t} FROM STDIN") as cp:
        for i in range(1, 301):
            cp.write(f"{i}\t{i // 100}.{i % 100:02d}\t0.00\n")
    q(f"UPDATE {t} SET total=(unit/3)*30000")
    results = q(f"SELECT id,total FROM {t} ORDER BY id").fetchall()
    assert [i for i, _ in results] == list(range(1, 301))
    cents = [int(value * 100) - i * 10000 for i, value in results]
    out = {
        "error_cents_histogram": {str(e): cents.count(e) for e in sorted(set(cents))},
        "sum": str(q(f"SELECT SUM(total) FROM {t}").fetchone()[0]),
        "units_1_and_2": [str(results[i - 1][1]) for i in (100, 200)],
        "extra_scale": error_code(lambda: q(f"INSERT INTO {t} VALUES (301,1.005,0.00)")),
        "extra_scale_value": [str(r[0]) for r in q(f"SELECT unit FROM {t} WHERE id=301")],
    }
    wide = f"wide_{storage}"
    q(f"CREATE TABLE {wide} (id INT PRIMARY KEY, amount NUMERIC(38,2)){options}")
    q(f"INSERT INTO {wide} VALUES (1,9007199254740993.01)")
    total, avg = q(f"SELECT SUM(amount), AVG(amount) FROM {wide}").fetchone()
    out.update(sum_wide=str(total), avg=str(avg), avg_type=type(avg).__name__)
    q(f"INSERT INTO {wide} VALUES (2,9007199254740993.02),(3,1.00),(4,1.01)")
    values = ("9007199254740993.01", "9007199254740993.02", "1.004", "1.005", "1.006", "1.00")
    for mode in ("%b", "%t"):
        out[mode] = [[r[0] for r in q(f"SELECT id FROM {wide} WHERE amount={mode} ORDER BY id",
                                     (Decimal(value),))] for value in values]
    return out


def evaluate(dsn, engine):
    result = {}
    with connect(dsn) as c, connect(dsn) as observer:
        for storage in LAYOUTS:
            opts = f" WITH (storage = '{storage}')" if engine == "rizzdb" else ""
            result[storage] = {
                "transactions": tx_cases(c, observer, storage, opts),
                "amounts": amounts(c, storage, opts),
            }
    return result


def product(i, updated):
    return (i, "tablet", "beta", i + 10) if updated and i % 5 == 0 else (i, "camera", "alpha", i)


def catalog(c, storage, updated, empty=False):
    t = f"products_{storage}"
    q = c.execute
    expected = [] if empty else [product(i, updated) for i in range(1, N + 1)]
    checks = {
        "rows": (q(f"SELECT * FROM {t} ORDER BY id").fetchall(), expected),
        "price": (q(f"SELECT SUM(price) FROM {t}").fetchone()[0],
                  sum(row[3] for row in expected) if expected else None),
        "top": (q(f"SELECT id FROM {t} ORDER BY price DESC,id ASC LIMIT 20").fetchall(),
                [(r[0],) for r in sorted(expected, key=lambda a: (-a[3], a[0]))[:20]]),
    }
    for key, col, predicate in (("camera", 1, "fts_match('camera')"),
                                ("tablet", 1, "fts_match('tablet')"), ("beta", 2, "brand='beta'")):
        checks[key] = (q(f"SELECT id FROM {t} WHERE {predicate} ORDER BY id").fetchall(),
                       [(r[0],) for r in expected if r[col] == key])
    return [k for k, (got, want) in checks.items() if got != want]


def exercise(dsn, process):
    checks = {}
    with closing(connect(dsn)) as w, closing(connect(dsn)) as old, closing(connect(dsn)) as fresh:
        for layout in LAYOUTS:
            t = f"products_{layout}"
            w.execute(f"CREATE TABLE {t} (id INT PRIMARY KEY, title TEXT NOT NULL, "
                      f"brand TEXT NOT NULL, price INT NOT NULL) WITH (storage = '{layout}')")
            w.execute(f"CREATE FULLTEXT INDEX ft_{t} ON {t} (title)")
            w.execute(f"CREATE INDEX bmp_{t} ON {t} USING BITMAP (brand)")
            w.execute(f"CREATE INDEX ord_{t} ON {t} USING ORDERED (price DESC,id ASC)")
            with w.cursor().copy(f"COPY {t} FROM STDIN") as cp:
                for i in range(1, N + 1):
                    cp.write(f"{i}\tcamera\talpha\t{i}\n")
        w.execute("CHECKPOINT")
        old.execute("BEGIN")
        w.execute("BEGIN")
        for layout in LAYOUTS:
            checks[layout] = {"baseline": catalog(old, layout, False)}
            w.execute(f"UPDATE products_{layout} SET title='tablet',brand='beta',price=price+10 "
                      "WHERE id % 5=0")
            checks[layout]["writer"] = catalog(w, layout, True)
            checks[layout]["uncommitted_other"] = catalog(fresh, layout, False)
        fresh.execute("BACKUP TO 'baseline'")
        w.execute("COMMIT")
        for layout in LAYOUTS:
            checks[layout]["old_snapshot"] = catalog(old, layout, False)
            checks[layout]["after_commit"] = catalog(fresh, layout, True)
        old.execute("COMMIT")
        w.execute("BEGIN")
        for layout in LAYOUTS:
            w.execute(f"DELETE FROM products_{layout}")
            checks[layout]["deleted"] = catalog(w, layout, False, empty=True)
        w.execute("ROLLBACK")
        for layout in LAYOUTS:
            checks[layout]["rolled_back"] = catalog(fresh, layout, True)
        w.execute("BEGIN")
        for layout in LAYOUTS:
            w.execute(f"DELETE FROM products_{layout} WHERE id=5")
        process.kill()
        process.wait(timeout=10)
    return checks


def foreign_keys(dsn):
    """Interleave a parent key change and a child COPY in separate snapshots."""
    results = {}
    with connect(dsn) as a, connect(dsn) as b, connect(dsn) as observer:
        for layout in LAYOUTS:
            opts = f" WITH (storage = '{layout}')"
            for action in ("RESTRICT", "CASCADE", "SET NULL"):
                tag = f"{layout}_{action.replace(' ', '_').lower()}"
                p, c = "parent_" + tag, "child_" + tag
                observer.execute(f"CREATE TABLE {p} (id INT PRIMARY KEY, code INT UNIQUE){opts}")
                observer.execute(f"CREATE TABLE {c} (id INT PRIMARY KEY, ref INT "
                                 f"REFERENCES {p}(code) ON UPDATE {action}){opts}")
                for i, variant in enumerate(("parent_first", "child_first", "reverted", "unrelated"), 1):
                    k = i * 10
                    observer.execute(f"INSERT INTO {p} VALUES ({i},{k}),({i+100},{k+1})")
                    a.execute("BEGIN")
                    b.execute("BEGIN")
                    for conn in (a, b):
                        conn.execute(f"SELECT code FROM {p} WHERE id={i}").fetchall()
                    a.execute(f"UPDATE {p} SET code={k+2} WHERE id={i}")
                    b.execute("SAVEPOINT s")
                    with b.cursor().copy(f"COPY {c} FROM STDIN") as cp:
                        cp.write(f"{i}\t{k + int(variant == 'unrelated')}\n")
                    if variant == "reverted":
                        b.execute("ROLLBACK TO s")
                        b.execute(f"INSERT INTO {c} VALUES ({i},{k+1})")
                    first, second = (b, a) if variant == "child_first" else (a, b)
                    first.execute("COMMIT")
                    status = error_code(lambda: second.execute("COMMIT"))
                    if status != "OK":
                        second.execute("ROLLBACK")
                    parent = observer.execute(f"SELECT code FROM {p} WHERE id={i}").fetchone()[0]
                    refs = [row[0] for row in observer.execute(f"SELECT ref FROM {c} WHERE id={i}")]
                    results[tag + "_" + variant] = [status, parent, refs]
    return results


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pg-bin", required=True, type=Path)
    parser.add_argument("--server-bin", type=Path, default=Path("target/debug/rizzdb-server"))
    args = parser.parse_args()
    result = {"psycopg": psycopg.__version__}
    with HELPERS["LivePostgres"](args.pg_bin) as pg:
        with connect(pg.dsn()) as c:
            result["postgres_version"] = c.info.server_version
            if c.info.server_version // 10000 != 16:
                raise ValueError("PostgreSQL 16 is required")
        reference = result["pg"] = evaluate(pg.dsn(), "pg")

    with TemporaryDirectory(prefix="astra-") as tmp:
        root = Path(tmp)
        (root / "backups").mkdir()
        with rizz(args.server_bin, root, root / "data") as (dsn, process):
            actual = result["rizzdb"] = evaluate(dsn, "rizzdb")
            result["fk"] = foreign_keys(dsn)
            checks = result["catalog_mismatches"] = exercise(dsn, process)
        for label, path, updated in (("restart", root / "data", True),
                                     ("backup", root / "backups" / "baseline", False)):
            with rizz(args.server_bin, root, path) as (dsn, _), connect(dsn) as c:
                for layout in LAYOUTS:
                    checks[layout][label] = catalog(c, layout, updated)
                    for case, (_, before) in actual[layout]["transactions"].items():
                        if ids(c, f"ledger_{case}_{layout}") != before:
                            checks[layout][label].append("ledger_" + case)
    expected = {
        "parent_first": ["40001", 12, []],
        "child_first": ["40001", 20, [20]],
        "reverted": ["OK", 32, [31]],
        "unrelated": ["OK", 42, [41]],
    }
    result["fk_mismatches"] = [
        key for key, value in result["fk"].items()
        if not any(key.endswith("_" + suffix) and value == want for suffix, want in expected.items())
    ]
    result["client_differences"] = {
        layout: [key for group in reference[layout] for key, want in reference[layout][group].items()
                 if want != actual[layout][group][key]]
        for layout in LAYOUTS
    }
    print(json.dumps(result, indent=2, sort_keys=True))
    return int(reference != actual or bool(result["fk_mismatches"])
               or any(v for group in checks.values() for v in group.values()))


if __name__ == "__main__":
    raise SystemExit(main())
