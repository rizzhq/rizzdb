"""SQLancer-style generative oracles (NoREC, DQE, JOIN/HAVING/DISTINCT TLP) and SQLsmith AST fuzzer.

All generators are strictly `--seed`-reproducible and execute differentially against a live
PostgreSQL 19 instance and `rizzdb-server` across `row` (plain and indexed) and `column` (indexed)
storage layouts.
"""

from __future__ import annotations

import random
import time
from collections.abc import Callable
from dataclasses import dataclass
from typing import Any


@dataclass(frozen=True)
class ColumnInfo:
    name: str
    data_type: str  # normalized: "bigint" | "text" | "numeric" | "boolean" | "double"


@dataclass(frozen=True)
class TableInfo:
    name: str
    columns: tuple[ColumnInfo, ...]


def _exec_query(conn: Any, psycopg_mod: Any, sql: str) -> tuple[str, Any]:
    try:
        with conn.cursor() as cur:
            cur.execute(sql)
            if cur.description is not None:
                return ("OK", cur.fetchall())
            return ("OK", None)
    except psycopg_mod.Error as exc:
        first = str(exc).strip().splitlines()[0] if str(exc).strip() else ""
        return ("ERR", (exc.sqlstate or "", first))


def build_norec_predicates(seed: int, count: int) -> list[str]:
    """Deterministically generate `count` predicates exercising ordered/bitmap/JSON indexes & 3VL."""
    rng = random.Random(seed)
    atoms = [
        "a > 0",
        "a >= 10",
        "a < 50",
        "a = 0",
        "a <> 10",
        "a IS NULL",
        "a IS NOT NULL",
        "a IS DISTINCT FROM 10",
        "a IS NOT DISTINCT FROM NULL",
        "a IN (0, 10, 50)",
        "a IN (0, NULL)",
        "a NOT IN (0, 25)",
        "a NOT IN (0, NULL)",
        "a BETWEEN -1 AND 25",
        "b = 'a'",
        "b LIKE 'a%'",
        "b ILIKE 'A%'",
        "b LIKE 'h\\%w%'",
        "b IS NULL",
        "c > 0.00",
        "c = 0.00",
        "c >= 1.50",
        "c IS NULL",
        "d IS TRUE",
        "d IS NOT FALSE",
        "d IS UNKNOWN",
        "tag = 'red'",
        "tag IN ('red', 'blue')",
        "k >= 10",
        "k < 50",
        "doc ->> 'cat' = 'books'",
        "doc ->> 'cat' = 'games'",
        "doc ->> 'tier' = 'pro'",
        "COALESCE(a, 0) + k > 20",
        "CASE WHEN d THEN a > 0 ELSE c >= 0.00 END",
    ]

    def rand_pred(depth: int = 0) -> str:
        if depth >= 2 or rng.random() < 0.35:
            p = rng.choice(atoms)
            return f"(NOT ({p}))" if rng.random() < 0.25 else f"({p})"
        op = rng.choice(("AND", "OR"))
        return f"({rand_pred(depth + 1)} {op} {rand_pred(depth + 1)})"

    return [rand_pred() for _ in range(count)]


def build_dqe_predicates(seed: int, count: int) -> list[str]:
    """Deterministically generate `count` DML WHERE predicates for DQE UPDATE/DELETE checks."""
    rng = random.Random(seed + 101)
    atoms = [
        "a > 0",
        "a <= 10",
        "a IS NULL",
        "a IS DISTINCT FROM 5",
        "a IN (0, 5, 25)",
        "a NOT IN (5, NULL)",
        "b LIKE 'a%'",
        "b ILIKE '%B%'",
        "b IS NOT NULL",
        "c >= 1.50",
        "c < 0.00",
        "c IS NULL",
        "d IS TRUE",
        "d IS FALSE",
        "d IS UNKNOWN",
        "tag = 'red'",
        "tag IN ('blue', 'green')",
        "k BETWEEN 0 AND 25",
        "COALESCE(a, 0) > 5",
    ]

    def rand_pred(depth: int = 0) -> str:
        if depth >= 1 or rng.random() < 0.45:
            p = rng.choice(atoms)
            return f"(NOT ({p}))" if rng.random() < 0.25 else f"({p})"
        op = rng.choice(("AND", "OR"))
        return f"({rand_pred(depth + 1)} {op} {rand_pred(depth + 1)})"

    return [rand_pred() for _ in range(count)]


def build_join_having_cases(
    seed: int, count: int
) -> tuple[list[tuple[str, str]], list[str], list[tuple[str, str, int, int]]]:
    """Deterministically generate JOIN-TLP, HAVING-TLP, and DISTINCT/ORDER/LIMIT cases."""
    rng = random.Random(seed + 202)
    join_atoms = [
        "p.a > 0",
        "p.a IS NULL",
        "p.tag = 'red'",
        "c.score >= 10",
        "c.score IS NULL",
        "c.amt > 0.00",
        "c.amt IS DISTINCT FROM 10.00",
        "e.flag IS TRUE",
        "e.flag IS UNKNOWN",
        "COALESCE(p.a, 0) + COALESCE(c.score, 0) > 15",
    ]

    def rand_jpred(depth: int = 0) -> str:
        if depth >= 1 or rng.random() < 0.45:
            p = rng.choice(join_atoms)
            return f"(NOT ({p}))" if rng.random() < 0.25 else f"({p})"
        op = rng.choice(("AND", "OR"))
        return f"({rand_jpred(depth + 1)} {op} {rand_jpred(depth + 1)})"

    join_cases = [(rng.choice(("INNER", "LEFT")), rand_jpred()) for _ in range(count)]

    having_atoms = [
        "COUNT(*) >= 2",
        "COUNT(c.score) > 1",
        "SUM(c.score) > 20",
        "SUM(c.score) IS NULL",
        "MIN(c.amt) >= 0.00",
        "MAX(p.a) IS DISTINCT FROM 10",
        "AVG(c.amt) > 5.00",
    ]
    having_cases: list[str] = []
    for _ in range(max(10, count // 2)):
        if rng.random() < 0.5:
            p = rng.choice(having_atoms)
            having_cases.append(f"(NOT ({p}))" if rng.random() < 0.3 else f"({p})")
        else:
            op = rng.choice(("AND", "OR"))
            having_cases.append(f"({rng.choice(having_atoms)} {op} {rng.choice(having_atoms)})")

    order_exprs = [
        "p.tag ASC NULLS LAST, p.a DESC NULLS FIRST",
        "p.a ASC NULLS FIRST, p.tag DESC NULLS LAST",
        "c.score DESC NULLS LAST, p.tag ASC NULLS LAST",
        "c.amt ASC NULLS LAST, c.score DESC NULLS FIRST",
    ]
    distinct_cases = [
        (
            rand_jpred(),
            rng.choice(order_exprs),
            rng.randint(1, 8),
            rng.randint(0, 4),
        )
        for _ in range(max(10, count // 2))
    ]
    return (join_cases, having_cases, distinct_cases)


def run_norec_oracle(
    psycopg_mod: Any,
    tuple_row: Any,
    pg_dsn: str,
    rizz_dsn: str,
    res: Any,
    *,
    seed: int,
    num_queries: int = 40,
) -> None:
    """NoREC oracle across PG 19, RizzDB row plain, row indexed (ORDERED/BITMAP/JSON), column indexed."""
    rng = random.Random(seed + 17)
    cols_ddl = (
        "id BIGINT PRIMARY KEY, a BIGINT, b TEXT, c NUMERIC(10,2), "
        "d BOOLEAN, k BIGINT NOT NULL, tag TEXT NOT NULL, doc JSON"
    )
    with psycopg_mod.connect(pg_dsn, autocommit=True) as conn:
        conn.execute("DROP TABLE IF EXISTS norec_base")
        conn.execute(f"CREATE TABLE norec_base ({cols_ddl})")
    with psycopg_mod.connect(rizz_dsn, autocommit=True) as conn:
        for tbl, storage in (
            ("norec_row_plain", "row"),
            ("norec_row_idx", "row"),
            ("norec_col_idx", "column"),
        ):
            conn.execute(f"DROP TABLE IF EXISTS {tbl}")
            conn.execute(f"CREATE TABLE {tbl} ({cols_ddl}) WITH (storage = '{storage}')")
        conn.execute(
            "CREATE INDEX idx_nr_row_ac ON norec_row_idx USING ORDERED (a ASC, c DESC, id ASC)"
        )
        conn.execute(
            "CREATE INDEX idx_nr_row_bm ON norec_row_idx USING BITMAP (tag, k BANDS (0, 10, 50))"
        )
        conn.execute("CREATE INDEX idx_nr_row_jb ON norec_row_idx USING BITMAP (doc)")
        conn.execute(
            "CREATE INDEX idx_nr_col_ac ON norec_col_idx USING ORDERED (a ASC, c DESC, id ASC)"
        )
        conn.execute(
            "CREATE INDEX idx_nr_col_bm ON norec_col_idx USING BITMAP (tag, k BANDS (0, 10, 50))"
        )
        conn.execute("CREATE INDEX idx_nr_col_jb ON norec_col_idx USING BITMAP (doc)")

    a_pool = [None, -50, -1, 0, 1, 10, 25, 50, 100]
    b_pool = [None, "", "a", "A", "ab", "h%wkeye", "h_wkeye", "foo"]
    c_pool = [None, "-10.50", "0.00", "1.50", "10.00", "99.99"]
    d_pool = [None, True, False]
    k_pool = [-10, 0, 10, 25, 50, 100]
    tag_pool = ["red", "blue", "green"]
    doc_pool = [
        None,
        '{"cat": "books", "tier": "pro"}',
        '{"cat": "games", "tier": "free"}',
        '{"cat": "books", "tier": "free"}',
        '{"cat": "music"}',
    ]
    rows_data = [
        (
            i,
            rng.choice(a_pool),
            rng.choice(b_pool),
            rng.choice(c_pool),
            rng.choice(d_pool),
            rng.choice(k_pool),
            rng.choice(tag_pool),
            rng.choice(doc_pool),
        )
        for i in range(1, 61)
    ]

    for dsn, tables in (
        (pg_dsn, ["norec_base"]),
        (rizz_dsn, ["norec_row_plain", "norec_row_idx", "norec_col_idx"]),
    ):
        with psycopg_mod.connect(dsn, autocommit=True) as conn:
            for tbl in tables:
                with conn.cursor() as cur:
                    for row in rows_data:
                        cur.execute(
                            f"INSERT INTO {tbl} VALUES (%s, %s, %s, %s, %s, %s, %s, %s)",
                            row,
                        )

    preds = build_norec_predicates(seed, num_queries)
    with (
        psycopg_mod.connect(pg_dsn, autocommit=True, row_factory=tuple_row) as pg_c,
        psycopg_mod.connect(rizz_dsn, autocommit=True, row_factory=tuple_row) as rz_c,
    ):
        for i, pred in enumerate(preds):
            pg_opt = pg_c.execute(f"SELECT COUNT(*) FROM norec_base WHERE {pred}").fetchone()[0]
            pg_ref = pg_c.execute(
                f"SELECT COALESCE(SUM(CASE WHEN {pred} THEN 1 ELSE 0 END), 0) FROM norec_base"
            ).fetchone()[0]
            counts = {"pg_opt": pg_opt, "pg_ref": pg_ref}
            ok = pg_opt == pg_ref
            for tbl in ("norec_row_plain", "norec_row_idx", "norec_col_idx"):
                opt_out = _exec_query(rz_c, psycopg_mod, f"SELECT COUNT(*) FROM {tbl} WHERE {pred}")
                ref_out = _exec_query(
                    rz_c,
                    psycopg_mod,
                    f"SELECT COALESCE(SUM(CASE WHEN {pred} THEN 1 ELSE 0 END), 0) FROM {tbl}",
                )
                if opt_out[0] != "OK" or ref_out[0] != "OK":
                    res.fail(
                        f"norec/{tbl}/{i}",
                        f"seed={seed} query error opt={opt_out} ref={ref_out}",
                        f"WHERE {pred}",
                    )
                    ok = False
                    break
                c_opt = opt_out[1][0][0]
                c_ref = ref_out[1][0][0]
                counts[f"{tbl}_opt"] = c_opt
                counts[f"{tbl}_ref"] = c_ref
                if c_opt != pg_opt or c_ref != pg_opt:
                    ok = False
            if ok:
                res.ok()
            elif not any("[norec/" in m and f"/{i}]" in m for m in res.failures[-3:]):
                res.fail(f"norec/{i}", f"seed={seed} count mismatch: {counts}", f"WHERE {pred}")


def run_dqe_oracle(
    psycopg_mod: Any,
    tuple_row: Any,
    pg_dsn: str,
    rizz_dsn: str,
    norm_rows_fn: Callable[..., list[tuple[Any, ...]]],
    res: Any,
    *,
    seed: int,
    num_cases: int = 20,
) -> None:
    """DQE oracle: verify UPDATE and DELETE match SELECT row-sets and PG 19 state on row & column."""
    rng = random.Random(seed + 313)
    cols_ddl = (
        "id BIGINT PRIMARY KEY, a BIGINT, b TEXT, c NUMERIC(10,2), "
        "d BOOLEAN, k BIGINT NOT NULL, tag TEXT NOT NULL, hits BIGINT NOT NULL"
    )
    a_pool = [None, -10, 0, 5, 10, 25]
    b_pool = [None, "alpha", "beta", "AB", "gamma"]
    c_pool = [None, "-2.50", "0.00", "1.50", "10.00"]
    d_pool = [None, True, False]
    k_pool = [-5, 0, 10, 25, 50]
    tag_pool = ["red", "blue", "green"]
    base_rows = [
        (
            i,
            rng.choice(a_pool),
            rng.choice(b_pool),
            rng.choice(c_pool),
            rng.choice(d_pool),
            rng.choice(k_pool),
            rng.choice(tag_pool),
            0,
        )
        for i in range(1, 31)
    ]

    preds = build_dqe_predicates(seed, num_cases * 2)

    def reset_tables() -> None:
        with psycopg_mod.connect(pg_dsn, autocommit=True) as conn:
            conn.execute("DROP TABLE IF EXISTS dqe_pg")
            conn.execute(f"CREATE TABLE dqe_pg ({cols_ddl})")
            with conn.cursor() as cur:
                for row in base_rows:
                    cur.execute("INSERT INTO dqe_pg VALUES (%s,%s,%s,%s,%s,%s,%s,%s)", row)
        with psycopg_mod.connect(rizz_dsn, autocommit=True) as conn:
            for tbl, storage in (("dqe_row", "row"), ("dqe_col", "column")):
                conn.execute(f"DROP TABLE IF EXISTS {tbl}")
                conn.execute(f"CREATE TABLE {tbl} ({cols_ddl}) WITH (storage = '{storage}')")
                conn.execute(f"CREATE INDEX idx_{tbl}_a ON {tbl} USING ORDERED (a ASC, id ASC)")
                conn.execute(
                    f"CREATE INDEX idx_{tbl}_bm ON {tbl} USING BITMAP (tag, k BANDS (0, 10, 25))"
                )
                with conn.cursor() as cur:
                    for row in base_rows:
                        cur.execute(f"INSERT INTO {tbl} VALUES (%s,%s,%s,%s,%s,%s,%s,%s)", row)

    for idx in range(num_cases):
        reset_tables()
        p_upd = preds[idx * 2]
        p_del = preds[idx * 2 + 1]

        with (
            psycopg_mod.connect(pg_dsn, autocommit=True, row_factory=tuple_row) as pg_c,
            psycopg_mod.connect(rizz_dsn, autocommit=True, row_factory=tuple_row) as rz_c,
        ):
            pg_sel_u = [
                r[0]
                for r in pg_c.execute(f"SELECT id FROM dqe_pg WHERE {p_upd} ORDER BY id").fetchall()
            ]
            pg_c.execute(f"UPDATE dqe_pg SET hits = hits + 1 WHERE {p_upd}")
            pg_after_u = pg_c.execute(
                "SELECT id, a, b, c, d, k, tag, hits FROM dqe_pg ORDER BY id"
            ).fetchall()

            for tbl in ("dqe_row", "dqe_col"):
                rz_sel_u = [
                    r[0]
                    for r in rz_c.execute(
                        f"SELECT id FROM {tbl} WHERE {p_upd} ORDER BY id"
                    ).fetchall()
                ]
                rz_c.execute(f"UPDATE {tbl} SET hits = hits + 1 WHERE {p_upd}")
                with psycopg_mod.connect(rizz_dsn, autocommit=True, row_factory=tuple_row) as ind:
                    rz_after_u = ind.execute(
                        f"SELECT id, a, b, c, d, k, tag, hits FROM {tbl} ORDER BY id"
                    ).fetchall()
                hit_ids = [r[0] for r in rz_after_u if r[7] == 1]
                if (
                    rz_sel_u != pg_sel_u
                    or hit_ids != rz_sel_u
                    or norm_rows_fn(rz_after_u) != norm_rows_fn(pg_after_u)
                ):
                    res.fail(
                        f"dqe/update/{tbl}/{idx}",
                        f"seed={seed} sel_pg={pg_sel_u} sel_rz={rz_sel_u} hits={hit_ids}",
                        f"UPDATE {tbl} SET hits = hits + 1 WHERE {p_upd}",
                    )
                else:
                    res.ok()

            pg_sel_d = [
                r[0]
                for r in pg_c.execute(f"SELECT id FROM dqe_pg WHERE {p_del} ORDER BY id").fetchall()
            ]
            pg_c.execute(f"DELETE FROM dqe_pg WHERE {p_del}")
            pg_after_d = pg_c.execute(
                "SELECT id, a, b, c, d, k, tag, hits FROM dqe_pg ORDER BY id"
            ).fetchall()

            for tbl in ("dqe_row", "dqe_col"):
                before_ids = {r[0] for r in rz_c.execute(f"SELECT id FROM {tbl}").fetchall()}
                rz_sel_d = [
                    r[0]
                    for r in rz_c.execute(
                        f"SELECT id FROM {tbl} WHERE {p_del} ORDER BY id"
                    ).fetchall()
                ]
                rz_c.execute(f"DELETE FROM {tbl} WHERE {p_del}")
                with psycopg_mod.connect(rizz_dsn, autocommit=True, row_factory=tuple_row) as ind:
                    rz_after_d = ind.execute(
                        f"SELECT id, a, b, c, d, k, tag, hits FROM {tbl} ORDER BY id"
                    ).fetchall()
                deleted_ids = sorted(before_ids - {r[0] for r in rz_after_d})
                if (
                    rz_sel_d != pg_sel_d
                    or deleted_ids != rz_sel_d
                    or norm_rows_fn(rz_after_d) != norm_rows_fn(pg_after_d)
                ):
                    res.fail(
                        f"dqe/delete/{tbl}/{idx}",
                        f"seed={seed} sel_pg={pg_sel_d} sel_rz={rz_sel_d} deleted={deleted_ids}",
                        f"DELETE FROM {tbl} WHERE {p_del}",
                    )
                else:
                    res.ok()


def run_join_having_distinct_tlp(
    psycopg_mod: Any,
    tuple_row: Any,
    pg_dsn: str,
    rizz_dsn: str,
    norm_rows_fn: Callable[..., list[tuple[Any, ...]]],
    res: Any,
    *,
    seed: int,
    num_queries: int = 24,
    rows_eq_fn: Callable[[Any, Any], bool] | None = None,
) -> None:
    """3-table JOIN TLP, GROUP BY/HAVING TLP, and DISTINCT + ORDER BY NULLS + LIMIT 4-way oracle."""
    rng = random.Random(seed + 419)
    p_rows = [
        (i, rng.choice([None, -5, 0, 5, 10, 20]), rng.choice(["red", "blue", "green", None]))
        for i in range(1, 21)
    ]
    c_rows = [
        (
            i,
            rng.choice([None, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 99]),
            rng.choice([None, 0, 10, 20, 30]),
            rng.choice([None, "-5.00", "0.00", "5.50", "10.00", "25.00"]),
        )
        for i in range(1, 41)
    ]
    e_rows = [
        (i, rng.choice([1, 2, 3, 4, 5, 6, 7, 8, 9, 10, None]), rng.choice([True, False, None]))
        for i in range(1, 21)
    ]

    with psycopg_mod.connect(pg_dsn, autocommit=True) as conn:
        for t in ("jh_extra", "jh_child", "jh_parent"):
            conn.execute(f"DROP TABLE IF EXISTS {t}")
        conn.execute("CREATE TABLE jh_parent (id BIGINT PRIMARY KEY, a BIGINT, tag TEXT)")
        conn.execute(
            "CREATE TABLE jh_child (id BIGINT PRIMARY KEY, pid BIGINT, score BIGINT, amt NUMERIC(10,2))"
        )
        conn.execute("CREATE TABLE jh_extra (id BIGINT PRIMARY KEY, cid BIGINT, flag BOOLEAN)")
        with conn.cursor() as cur:
            for r in p_rows:
                cur.execute("INSERT INTO jh_parent VALUES (%s,%s,%s)", r)
            for r in c_rows:
                cur.execute("INSERT INTO jh_child VALUES (%s,%s,%s,%s)", r)
            for r in e_rows:
                cur.execute("INSERT INTO jh_extra VALUES (%s,%s,%s)", r)

    variants = (("rp", "row", False), ("ri", "row", True), ("ci", "column", True))
    with psycopg_mod.connect(rizz_dsn, autocommit=True) as conn:
        for pfx, storage, indexed in variants:
            for t in (f"jh_extra_{pfx}", f"jh_child_{pfx}", f"jh_parent_{pfx}"):
                conn.execute(f"DROP TABLE IF EXISTS {t}")
            conn.execute(
                f"CREATE TABLE jh_parent_{pfx} (id BIGINT PRIMARY KEY, a BIGINT, tag TEXT) "
                f"WITH (storage = '{storage}')"
            )
            conn.execute(
                f"CREATE TABLE jh_child_{pfx} (id BIGINT PRIMARY KEY, pid BIGINT, score BIGINT, "
                f"amt NUMERIC(10,2)) WITH (storage = '{storage}')"
            )
            conn.execute(
                f"CREATE TABLE jh_extra_{pfx} (id BIGINT PRIMARY KEY, cid BIGINT, flag BOOLEAN) "
                f"WITH (storage = '{storage}')"
            )
            if indexed:
                conn.execute(
                    f"CREATE INDEX idx_jhp_{pfx} ON jh_parent_{pfx} USING ORDERED (a ASC, id ASC)"
                )
                conn.execute(
                    f"CREATE INDEX idx_jhc_{pfx} ON jh_child_{pfx} USING ORDERED (pid ASC, score DESC, id ASC)"
                )
            with conn.cursor() as cur:
                for r in p_rows:
                    cur.execute(f"INSERT INTO jh_parent_{pfx} VALUES (%s,%s,%s)", r)
                for r in c_rows:
                    cur.execute(f"INSERT INTO jh_child_{pfx} VALUES (%s,%s,%s,%s)", r)
                for r in e_rows:
                    cur.execute(f"INSERT INTO jh_extra_{pfx} VALUES (%s,%s,%s)", r)

    join_cases, having_cases, distinct_cases = build_join_having_cases(seed, num_queries)

    def from_clause(join_kind: str, pfx: str = "") -> str:
        suf = f"_{pfx}" if pfx else ""
        return (
            f"jh_parent{suf} p {join_kind} JOIN jh_child{suf} c ON p.id = c.pid "
            f"{join_kind} JOIN jh_extra{suf} e ON c.id = e.cid"
        )

    with (
        psycopg_mod.connect(pg_dsn, autocommit=True, row_factory=tuple_row) as pg_c,
        psycopg_mod.connect(rizz_dsn, autocommit=True, row_factory=tuple_row) as rz_c,
    ):
        # 1. Multi-table JOIN TLP + 4-way differential
        for i, (jk, pred) in enumerate(join_cases):
            pg_sql = (
                f"SELECT p.id, c.id, e.id FROM {from_clause(jk)} WHERE {pred} "
                "ORDER BY p.id, c.id ASC NULLS LAST, e.id ASC NULLS LAST"
            )
            pg_rows = norm_rows_fn(pg_c.execute(pg_sql).fetchall())
            ok = True
            for pfx, _, _ in variants:
                fc = from_clause(jk, pfx)
                c_all = rz_c.execute(f"SELECT COUNT(*) FROM {fc}").fetchone()[0]
                c_t = rz_c.execute(f"SELECT COUNT(*) FROM {fc} WHERE {pred}").fetchone()[0]
                c_f = rz_c.execute(f"SELECT COUNT(*) FROM {fc} WHERE NOT ({pred})").fetchone()[0]
                c_n = rz_c.execute(f"SELECT COUNT(*) FROM {fc} WHERE ({pred}) IS NULL").fetchone()[
                    0
                ]
                rz_rows = norm_rows_fn(
                    rz_c.execute(
                        f"SELECT p.id, c.id, e.id FROM {fc} WHERE {pred} "
                        "ORDER BY p.id, c.id ASC NULLS LAST, e.id ASC NULLS LAST"
                    ).fetchall()
                )
                if c_t + c_f + c_n != c_all or rz_rows != pg_rows:
                    res.fail(
                        f"join-tlp/{jk}/{pfx}/{i}",
                        f"seed={seed} TLP({c_t}+{c_f}+{c_n}!={c_all}) or rows mismatch PG={len(pg_rows)} RZ={len(rz_rows)}",
                        pg_sql,
                    )
                    ok = False
                    break
            if ok:
                res.ok()

        # 2. GROUP BY + HAVING TLP + 4-way differential
        for i, hpred in enumerate(having_cases):
            pg_q = (
                "SELECT p.tag, COUNT(*), SUM(c.score), AVG(c.amt) "
                f"FROM {from_clause('LEFT')} GROUP BY p.tag HAVING {hpred} ORDER BY p.tag ASC NULLS LAST"
            )
            pg_rows = norm_rows_fn(pg_c.execute(pg_q).fetchall())
            ok = True
            for pfx, _, _ in variants:
                fc = from_clause("LEFT", pfx)
                g_all = len(rz_c.execute(f"SELECT p.tag FROM {fc} GROUP BY p.tag").fetchall())
                g_t = len(
                    rz_c.execute(f"SELECT p.tag FROM {fc} GROUP BY p.tag HAVING {hpred}").fetchall()
                )
                g_f = len(
                    rz_c.execute(
                        f"SELECT p.tag FROM {fc} GROUP BY p.tag HAVING NOT ({hpred})"
                    ).fetchall()
                )
                g_n = len(
                    rz_c.execute(
                        f"SELECT p.tag FROM {fc} GROUP BY p.tag HAVING ({hpred}) IS NULL"
                    ).fetchall()
                )
                rz_rows = norm_rows_fn(
                    rz_c.execute(
                        "SELECT p.tag, COUNT(*), SUM(c.score), AVG(c.amt) "
                        f"FROM {fc} GROUP BY p.tag HAVING {hpred} ORDER BY p.tag ASC NULLS LAST"
                    ).fetchall()
                )
                rows_ok = (
                    rows_eq_fn(pg_rows, rz_rows) if rows_eq_fn is not None else (rz_rows == pg_rows)
                )
                if g_t + g_f + g_n != g_all or not rows_ok:
                    res.fail(
                        f"having-tlp/{pfx}/{i}",
                        f"seed={seed} TLP({g_t}+{g_f}+{g_n}!={g_all}) or rows mismatch PG={pg_rows[:3]} RZ={rz_rows[:3]}",
                        pg_q,
                    )
                    ok = False
                    break
            if ok:
                res.ok()

        # 3. SELECT DISTINCT + ORDER BY NULLS FIRST/LAST + LIMIT/OFFSET 4-way differential
        for i, (pred, order_by, lim, off) in enumerate(distinct_cases):
            pg_q = (
                f"SELECT DISTINCT p.tag, p.a, c.score, c.amt FROM {from_clause('LEFT')} "
                f"WHERE {pred} ORDER BY {order_by}, p.tag ASC NULLS LAST, p.a ASC NULLS LAST, "
                f"c.score ASC NULLS LAST, c.amt ASC NULLS LAST LIMIT {lim} OFFSET {off}"
            )
            pg_rows = norm_rows_fn(pg_c.execute(pg_q).fetchall())
            ok = True
            for pfx, _, _ in variants:
                fc = from_clause("LEFT", pfx)
                rz_q = (
                    f"SELECT DISTINCT p.tag, p.a, c.score, c.amt FROM {fc} "
                    f"WHERE {pred} ORDER BY {order_by}, p.tag ASC NULLS LAST, p.a ASC NULLS LAST, "
                    f"c.score ASC NULLS LAST, c.amt ASC NULLS LAST LIMIT {lim} OFFSET {off}"
                )
                rz_rows = norm_rows_fn(rz_c.execute(rz_q).fetchall())
                if rz_rows != pg_rows:
                    res.fail(
                        f"distinct-order/{pfx}/{i}",
                        f"seed={seed} PG={pg_rows[:4]} RZ={rz_rows[:4]}",
                        pg_q,
                    )
                    ok = False
                    break
            if ok:
                res.ok()


def normalize_pg_type(raw_dt: str, udt_name: str = "") -> str:
    """Normalize a PostgreSQL `information_schema.columns` `(data_type, udt_name)` pair.

    Raises `ValueError` on unrecognized types so new `DataType` variants never silently fall back
    to `"text"` in generative oracles.
    """
    dt_l = str(raw_dt).strip().lower()
    udt_l = str(udt_name).strip().lower()
    if dt_l == "array" or dt_l.endswith("[]") or udt_l.startswith("_"):
        return "int_array"
    if dt_l in ("timestamp with time zone", "timestamptz") or udt_l == "timestamptz":
        return "timestamptz"
    if dt_l in ("timestamp without time zone", "timestamp") or udt_l == "timestamp":
        return "timestamp"
    if dt_l in ("time without time zone", "time") or udt_l == "time":
        return "time"
    if dt_l == "interval" or udt_l == "interval":
        return "interval"
    if dt_l == "date" or udt_l == "date":
        return "date"
    if dt_l == "uuid" or udt_l == "uuid":
        return "uuid"
    if dt_l == "user-defined":
        return "enum"
    if dt_l in ("json", "jsonb") or udt_l in ("json", "jsonb"):
        return "json"
    if dt_l == "bytea" or udt_l == "bytea":
        return "bytea"
    if dt_l in ("smallint", "int2") or udt_l == "int2":
        return "smallint"
    if dt_l in ("integer", "int", "int4") or udt_l == "int4":
        return "integer"
    if dt_l in ("bigint", "int8") or udt_l == "int8":
        return "bigint"
    if dt_l in ("real", "float4") or udt_l == "float4":
        return "real"
    if dt_l in ("double precision", "float8") or udt_l == "float8":
        return "double"
    if dt_l in ("numeric", "decimal") or udt_l == "numeric":
        return "numeric"
    if dt_l in ("boolean", "bool") or udt_l == "bool":
        return "boolean"
    if dt_l in ("text", "character varying", "varchar", "character", "char") or udt_l in (
        "text",
        "varchar",
        "bpchar",
    ):
        return "text"
    raise ValueError(f"unrecognized SQL data_type={raw_dt!r} udt_name={udt_name!r}")


def introspect_schema(conn: Any, table_names: list[str]) -> list[TableInfo]:
    """Introspect live table schemas via `information_schema.columns` over pgwire."""
    tables: list[TableInfo] = []
    for tname in table_names:
        rows = conn.execute(
            "SELECT column_name, data_type, udt_name FROM information_schema.columns "
            "WHERE table_name = %s ORDER BY ordinal_position",
            (tname,),
        ).fetchall()
        cols: list[ColumnInfo] = []
        for row in rows:
            col_name = row[0]
            raw_dt = row[1]
            udt_name = row[2] if len(row) > 2 else ""
            norm = normalize_pg_type(str(raw_dt), str(udt_name or ""))
            cols.append(ColumnInfo(name=str(col_name), data_type=norm))
        if cols:
            tables.append(TableInfo(name=tname, columns=tuple(cols)))
    return tables


def rewrite_unoptimized_sql(sql: str, table_map: dict[str, str]) -> str:
    """Rewrites a query to run against unindexed mirror tables with decorrelation/pushdown barriers.

    Used by the 4-way perturbation oracle to compare:
      (1) optimized indexed plan vs
      (2) unoptimized / no-index / no-decorrelate plan
      on the exact same snapshot.
    """
    out = sql
    # Replace longest table names first so prefixes never collide.
    for src, dst in sorted(table_map.items(), key=lambda kv: -len(kv[0])):
        out = out.replace(f" {src} ", f" {dst} ")
        out = out.replace(f" {src}\n", f" {dst}\n")
        out = out.replace(f" {src})", f" {dst})")
        if out.endswith(f" {src}"):
            out = out[: -len(src)] + dst
    # Force CTE materialization when unspecified to exercise the uninlined/materialized path.
    out = out.replace(" AS (SELECT ", " AS MATERIALIZED (SELECT ")
    return out


def generate_sqlsmith_queries(
    tables: list[TableInfo],
    *,
    seed: int,
    count: int,
) -> list[str]:
    """Deterministically generate `count` compositional, boundary-poisoned PostgreSQL AST queries."""
    rng = random.Random(seed + 777)
    if not tables:
        return []

    def col_refs_of(scope: list[tuple[str, TableInfo]], want_type: str) -> list[str]:
        return [
            f"{alias}.{c.name}"
            for alias, tbl in scope
            for c in tbl.columns
            if c.data_type == want_type
        ]

    # Biased boundary constants for SQLancer-style expression generation.
    int_boundaries = [
        -9223372036854775808,
        9223372036854775807,
        -5,
        -1,
        0,
        1,
        2,
        7,
        10,
    ]
    float_boundaries = [
        "'NaN'::double precision",
        "'-0.0'::double precision",
        "'0.0'::double precision",
        "'Infinity'::double precision",
        "'-Infinity'::double precision",
        "-1.5::double precision",
        "2.25::double precision",
    ]

    def gen_int_expr(scope: list[tuple[str, TableInfo]], depth: int = 0) -> str:
        cols = [c for c in col_refs_of(scope, "bigint") if not c.endswith(".pad")]
        if depth >= 3 or rng.random() < 0.40:
            if cols and rng.random() < 0.78:
                return rng.choice(cols)
            return str(rng.choice([-5, -1, 0, 1, 2, 7, 10]))
        kind = rng.choice(
            ("add", "sub", "mul", "div", "coalesce", "nullif", "case", "abs", "greatest", "least")
        )
        # Bound inputs to +/- 1_000_000 before arithmetic so LIMIT short-circuit order cannot
        # legitimately diverge between streaming index scans and hash/sort plans on i64::MIN/MAX
        # rows; deterministic 22003/22012 SQLSTATE parity is checked separately without LIMIT.
        base_col = rng.choice(cols) if cols else "0"
        safe_x = f"(CASE WHEN {base_col} BETWEEN -1000000 AND 1000000 THEN {base_col} ELSE 0 END)"
        if kind == "add":
            return f"({safe_x} + {rng.choice([-5, -1, 0, 1, 7])})"
        if kind == "sub":
            return f"({safe_x} - {rng.choice([-5, -1, 0, 1, 7])})"
        if kind == "mul":
            return f"({safe_x} * {rng.choice([-2, -1, 0, 1, 2, 3])})"
        if kind == "div":
            denom_choices = ["2", "3"]
            if cols:
                denom_choices.append(f"NULLIF({rng.choice(cols)}, 0)")
            return f"({safe_x} / {rng.choice(denom_choices)})"
        if kind == "coalesce":
            return f"COALESCE({gen_int_expr(scope, depth + 1)}, {rng.choice(int_boundaries)})"
        if kind == "nullif":
            return f"NULLIF({gen_int_expr(scope, depth + 1)}, {rng.choice([0, 5, -1])})"
        if kind == "abs":
            return f"ABS({safe_x})"
        if kind == "greatest":
            return f"GREATEST({gen_int_expr(scope, depth + 1)}, {rng.choice(int_boundaries)})"
        if kind == "least":
            return f"LEAST({gen_int_expr(scope, depth + 1)}, {rng.choice(int_boundaries)})"
        return (
            f"CASE WHEN {gen_bool_expr(scope, depth + 1)} "
            f"THEN {gen_int_expr(scope, depth + 1)} "
            f"ELSE {gen_int_expr(scope, depth + 1)} END"
        )

    def gen_text_expr(scope: list[tuple[str, TableInfo]], depth: int = 0) -> str:
        cols = [c for c in col_refs_of(scope, "text") if not c.endswith(".pad")]
        if depth >= 2 or rng.random() < 0.5:
            if cols and rng.random() < 0.75:
                return rng.choice(cols)
            return rng.choice(["'red'", "'blue'", "'alpha'", "''"])
        kind = rng.choice(("upper", "lower", "coalesce", "left", "concat"))
        if kind == "upper":
            return f"UPPER({gen_text_expr(scope, depth + 1)})"
        if kind == "lower":
            return f"LOWER({gen_text_expr(scope, depth + 1)})"
        if kind == "coalesce":
            return f"COALESCE({gen_text_expr(scope, depth + 1)}, 'none')"
        if kind == "left":
            return f"LEFT({gen_text_expr(scope, depth + 1)}, {rng.choice([0, 2, 4])})"
        return f"CONCAT({gen_text_expr(scope, depth + 1)}, '_', {gen_int_expr(scope, depth + 1)})"

    def gen_bool_expr(scope: list[tuple[str, TableInfo]], depth: int = 0) -> str:
        int_cols = col_refs_of(scope, "bigint")
        text_cols = [c for c in col_refs_of(scope, "text") if not c.endswith(".pad")]
        num_cols = col_refs_of(scope, "numeric")
        bool_cols = col_refs_of(scope, "boolean")
        flt_cols = col_refs_of(scope, "double")
        ts_cols = col_refs_of(scope, "timestamptz")
        json_cols = col_refs_of(scope, "json")
        bytea_cols = col_refs_of(scope, "bytea")
        arr_cols = col_refs_of(scope, "int_array")
        if depth >= 2 or rng.random() < 0.52:
            choices: list[str] = []
            if int_cols:
                c = rng.choice(int_cols)
                choices.extend(
                    [
                        f"{c} {rng.choice(['=', '<>', '<', '<=', '>', '>='])} {rng.choice([-5, 0, 5, 10, -9223372036854775808, 9223372036854775807])}",
                        f"{c} IS NULL",
                        f"{c} IS NOT NULL",
                        f"{c} IS DISTINCT FROM {rng.choice([0, 5, 'NULL'])}",
                        f"{c} BETWEEN -5 AND 15",
                        f"{c} IN (0, 5, 10, NULL)",
                    ]
                )
            if text_cols:
                c = rng.choice(text_cols)
                choices.extend(
                    [
                        f"{c} LIKE '{rng.choice(['a%', '%e%', 'r%'])}'",
                        f"{c} ILIKE '{rng.choice(['A%', '%B%'])}'",
                        f"{c} IS NOT NULL",
                    ]
                )
            if num_cols:
                c = rng.choice(num_cols)
                choices.extend([f"{c} >= 0.00", f"{c} IS DISTINCT FROM 10.00", f"{c} IS NULL"])
            if bool_cols:
                c = rng.choice(bool_cols)
                choices.extend([f"{c} IS TRUE", f"{c} IS NOT FALSE", f"{c} IS UNKNOWN"])
            if flt_cols:
                c = rng.choice(flt_cols)
                fb = rng.choice(float_boundaries)
                choices.extend(
                    [
                        f"{c} = {fb}",
                        f"{c} IS DISTINCT FROM {fb}",
                        f"{c} < 'Infinity'::double precision",
                        f"{c} IS NULL",
                    ]
                )
            if ts_cols:
                c = rng.choice(ts_cols)
                choices.extend(
                    [
                        f"{c} >= '2026-01-01T00:00:00Z'::timestamptz",
                        f"{c} IS DISTINCT FROM '2026-01-15T10:30:00Z'::timestamptz",
                    ]
                )
            if json_cols:
                c = rng.choice(json_cols)
                choices.extend(
                    [
                        f"{c} ->> 'cat' = '{rng.choice(['books', 'games', 'music'])}'",
                        f"{c} IS NULL",
                    ]
                )
            if bytea_cols:
                c = rng.choice(bytea_cols)
                choices.extend(
                    [
                        f"{c} = '\\x616263'::bytea",
                        f"{c} IS DISTINCT FROM '\\x0001ff'::bytea",
                    ]
                )
            if arr_cols:
                c = rng.choice(arr_cols)
                choices.extend(
                    [
                        f"{c} = ARRAY[1, 2, 3]",
                        f"{c} IS DISTINCT FROM ARRAY[1, NULL, 3]",
                        f"CARDINALITY({c}) >= 2",
                    ]
                )
            return rng.choice(choices) if choices else "1 = 1"
        op = rng.choice(("AND", "OR", "NOT"))
        if op == "NOT":
            return f"(NOT ({gen_bool_expr(scope, depth + 1)}))"
        return f"({gen_bool_expr(scope, depth + 1)} {op} {gen_bool_expr(scope, depth + 1)})"

    non_empty = [t for t in tables if "empty" not in t.name]
    empty_tables = [t for t in tables if "empty" in t.name]
    primary_pool = non_empty or tables

    queries: list[str] = []
    shapes = (
        "plain",
        "join",
        "right_full_join",
        "group",
        "cte",
        "cte_dag",
        "recursive_cte",
        "window",
        "set_op",
        "subquery",
        "cte_window_corr",
        "cte_setop_window",
        "typed_boundary",
        "empty_table_mix",
        "lateral",
        "distinct_on",
        "row_constructor",
        "fetch_with_ties",
    )
    for i in range(count):
        shape = shapes[i % len(shapes)] if i < len(shapes) else rng.choice(shapes)
        t1 = rng.choice(primary_pool)
        if shape == "plain":
            scope = [("t0", t1)]
            dist = "DISTINCT " if rng.random() < 0.35 else ""
            e1 = gen_int_expr(scope, 0)
            e2 = gen_text_expr(scope, 0)
            pred = gen_bool_expr(scope, 0)
            lim = rng.randint(1, 12)
            off = rng.randint(0, 3)
            q = (
                f"SELECT {dist}t0.id, {e1} AS v1, {e2} AS v2 "
                f"FROM {t1.name} t0 WHERE {pred} "
                f"ORDER BY t0.id ASC, v1 DESC NULLS LAST, v2 ASC NULLS LAST "
                f"LIMIT {lim} OFFSET {off}"
            )
        elif shape in ("join", "right_full_join") and len(tables) >= 2:
            t2 = rng.choice([t for t in tables if t.name != t1.name])
            jk = (
                rng.choice(("RIGHT", "FULL OUTER"))
                if shape == "right_full_join"
                else rng.choice(("INNER", "LEFT"))
            )
            scope = [("t0", t1), ("t1", t2)]
            on_col1 = col_refs_of([("t0", t1)], "bigint")[0]
            on_col2 = col_refs_of([("t1", t2)], "bigint")[0]
            pred = gen_bool_expr(scope, 0)
            e1 = gen_int_expr(scope, 0)
            lim = rng.randint(1, 15)
            q = (
                f"SELECT t0.id AS id0, t1.id AS id1, {e1} AS expr1 "
                f"FROM {t1.name} t0 {jk} JOIN {t2.name} t1 ON {on_col1} = {on_col2} "
                f"WHERE {pred} "
                f"ORDER BY id0 ASC NULLS LAST, id1 ASC NULLS LAST LIMIT {lim}"
            )
        elif shape == "group":
            scope = [("t0", t1)]
            text_cols = [c for c in col_refs_of(scope, "text") if not c.endswith(".pad")]
            gcol = rng.choice(text_cols) if text_cols else "t0.id"
            int_cols = col_refs_of(scope, "bigint")
            icol = rng.choice(int_cols)
            pred = gen_bool_expr(scope, 1)
            h_op = rng.choice((">=", ">", "="))
            h_val = rng.choice((0, 1, 2))
            q = (
                f"SELECT {gcol} AS gk, COUNT(*) AS cnt, COUNT({icol}) AS nn, MIN({icol}) AS lo, MAX({icol}) AS hi "
                f"FROM {t1.name} t0 WHERE {pred} "
                f"GROUP BY {gcol} HAVING COUNT(*) {h_op} {h_val} "
                f"ORDER BY gk ASC NULLS LAST"
            )
        elif shape == "cte":
            scope = [("t0", t1)]
            pred = gen_bool_expr(scope, 1)
            e1 = gen_int_expr(scope, 1)
            q = (
                f"WITH cte_{i} AS (SELECT t0.id, {e1} AS val FROM {t1.name} t0 WHERE {pred}) "
                f"SELECT id, val, COALESCE(val, 0) AS safe_val FROM cte_{i} "
                f"ORDER BY id ASC LIMIT {rng.randint(2, 10)}"
            )
        elif shape == "cte_dag":
            scope = [("t0", t1)]
            pred = gen_bool_expr(scope, 1)
            e1 = gen_int_expr(scope, 1)
            mat = rng.choice(("MATERIALIZED", "NOT MATERIALIZED", ""))
            mat_kw = f"{mat} " if mat else ""
            q = (
                f"WITH c1 AS {mat_kw}(SELECT t0.id, {e1} AS val FROM {t1.name} t0 WHERE {pred}), "
                f"c2 AS (SELECT id, COALESCE(val, 0) AS norm_v FROM c1) "
                f"SELECT a.id, a.val, b.norm_v FROM c1 a INNER JOIN c2 b ON a.id = b.id "
                f"ORDER BY a.id ASC LIMIT {rng.randint(2, 12)}"
            )
        elif shape == "recursive_cte":
            union_kw = rng.choice(("UNION ALL", "UNION"))
            max_n = rng.randint(4, 10)
            q = (
                f"WITH RECURSIVE r(n, s) AS ("
                f"SELECT 1, 1 {union_kw} SELECT n + 1, s + n + 1 FROM r WHERE n < {max_n}"
                f") SELECT n, s FROM r ORDER BY n ASC"
            )
        elif shape == "window":
            scope = [("t0", t1)]
            int_cols = col_refs_of(scope, "bigint")
            text_cols = [c for c in col_refs_of(scope, "text") if not c.endswith(".pad")]
            icol = rng.choice(int_cols)
            pcol = rng.choice(text_cols) if text_cols else "t0.id"
            pred = gen_bool_expr(scope, 1)
            frame = rng.choice(
                (
                    "ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING",
                    "ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW",
                    "",
                )
            )
            frame_sql = f" {frame}" if frame else ""
            part_sql = f"PARTITION BY {pcol} " if rng.random() < 0.7 else ""
            q = (
                f"SELECT t0.id, ROW_NUMBER() OVER ({part_sql}ORDER BY {icol} ASC NULLS LAST, t0.id ASC) AS rn, "
                f"COUNT({icol}) OVER ({part_sql}ORDER BY {icol} ASC NULLS LAST, t0.id ASC{frame_sql}) AS wcnt "
                f"FROM {t1.name} t0 WHERE {pred} "
                f"ORDER BY t0.id ASC LIMIT {rng.randint(3, 15)}"
            )
        elif shape == "set_op":
            t2 = rng.choice(tables)
            c1 = col_refs_of([("t0", t1)], "bigint")[0]
            c2 = next(c.name for c in t2.columns if c.data_type == "bigint")
            op = rng.choice(("INTERSECT", "EXCEPT", "INTERSECT ALL", "EXCEPT ALL", "UNION"))
            q = (
                f"SELECT {c1} AS k FROM {t1.name} t0 "
                f"{op} "
                f"SELECT {c2} AS k FROM {t2.name} "
                f"ORDER BY k ASC NULLS LAST LIMIT 15"
            )
        elif shape == "cte_window_corr":
            # Compositional: CTE x Window x correlated subquery.
            t2 = rng.choice(tables)
            scope = [("t0", t1)]
            text_cols = [c for c in col_refs_of(scope, "text") if not c.endswith(".pad")]
            pcol = rng.choice(text_cols) if text_cols else "t0.id"
            c1 = col_refs_of(scope, "bigint")[0]
            c2 = next(c.name for c in t2.columns if c.data_type == "bigint")
            pred = gen_bool_expr(scope, 1)
            q = (
                f"WITH base AS ("
                f"  SELECT t0.id, {c1} AS k, {pcol} AS grp FROM {t1.name} t0 WHERE {pred}"
                f"), ranked AS ("
                f"  SELECT id, k, grp, "
                f"    ROW_NUMBER() OVER (PARTITION BY grp ORDER BY k ASC NULLS LAST, id ASC) AS rn, "
                f"    (SELECT COUNT(*) FROM {t2.name} s WHERE s.{c2} = base.k) AS corr_cnt "
                f"  FROM base"
                f") SELECT id, k, grp, rn, corr_cnt FROM ranked "
                f"ORDER BY id ASC LIMIT {rng.randint(4, 15)}"
            )
        elif shape == "cte_setop_window":
            # Compositional: CTE x SetOp x Window.
            t2 = rng.choice(tables)
            c1 = col_refs_of([("t0", t1)], "bigint")[0]
            c2 = next(c.name for c in t2.columns if c.data_type == "bigint")
            op = rng.choice(("UNION", "INTERSECT", "EXCEPT"))
            q = (
                f"WITH combined AS ("
                f"  SELECT {c1} AS k FROM {t1.name} t0 WHERE {gen_bool_expr([('t0', t1)], 1)} "
                f"  {op} "
                f"  SELECT {c2} AS k FROM {t2.name}"
                f") SELECT k, ROW_NUMBER() OVER (ORDER BY k ASC NULLS LAST) AS rn, "
                f"COUNT(*) OVER () AS total_rows "
                f"FROM combined ORDER BY k ASC NULLS LAST LIMIT 15"
            )
        elif shape == "typed_boundary":
            # Exercises all SQL DataTypes (ARRAY, DECIMAL, TIMESTAMPTZ, TIMESTAMP, DATE, TIME,
            # INTERVAL, UUID, ENUM, JSON, BYTEA, SMALLINT, INTEGER, REAL, DOUBLE PRECISION, BIGINT).
            scope = [("t0", t1)]
            pred = gen_bool_expr(scope, 1)
            flt_cols = col_refs_of(scope, "double")
            ts_cols = col_refs_of(scope, "timestamptz")
            arr_cols = col_refs_of(scope, "int_array")
            bytea_cols = col_refs_of(scope, "bytea")
            json_cols = col_refs_of(scope, "json")
            time_cols = col_refs_of(scope, "time")
            iv_cols = col_refs_of(scope, "interval")
            enum_cols = col_refs_of(scope, "enum")
            date_cols = col_refs_of(scope, "date")
            uuid_cols = col_refs_of(scope, "uuid")
            proj = ["t0.id"]
            if flt_cols:
                proj.append(f"{flt_cols[0]} AS fval")
            if ts_cols:
                proj.append(f"{ts_cols[0]} AS tsval")
            if arr_cols:
                proj.append(f"{arr_cols[0]} AS aval")
            if bytea_cols:
                proj.append(f"{bytea_cols[0]} AS bval")
            if json_cols:
                proj.append(f"{json_cols[0]} ->> 'cat' AS jcat")
            if time_cols:
                proj.append(f"{time_cols[0]} AS tmval")
            if iv_cols:
                proj.append(f"{iv_cols[0]} AS ivval")
            if enum_cols:
                proj.append(f"{enum_cols[0]} AS eval")
            if date_cols:
                proj.append(f"{date_cols[0]} AS dval")
            if uuid_cols:
                proj.append(f"{uuid_cols[0]} AS uval")
            order_col = rng.choice(
                [
                    c
                    for c in (
                        flt_cols[:1]
                        + ts_cols[:1]
                        + arr_cols[:1]
                        + time_cols[:1]
                        + iv_cols[:1]
                        + enum_cols[:1]
                    )
                    if c
                ]
                or ["t0.id"]
            )
            q = (
                f"SELECT {', '.join(proj)} FROM {t1.name} t0 WHERE {pred} "
                f"ORDER BY {order_col} ASC NULLS LAST, t0.id ASC LIMIT 15"
            )
        elif shape == "lateral" and len(tables) >= 2:
            t2 = rng.choice([t for t in tables if t.name != t1.name])
            c1 = col_refs_of([("t0", t1)], "bigint")[0]
            c2 = next(c.name for c in t2.columns if c.data_type == "bigint")
            q = (
                f"SELECT t0.id, lat.top_id FROM {t1.name} t0 "
                f"LEFT JOIN LATERAL ("
                f"  SELECT s.id AS top_id FROM {t2.name} s WHERE s.{c2} = {c1} "
                f"  ORDER BY s.id DESC LIMIT 1"
                f") lat ON TRUE "
                f"ORDER BY t0.id ASC LIMIT 12"
            )
        elif shape == "distinct_on":
            scope = [("t0", t1)]
            text_cols = [c for c in col_refs_of(scope, "text") if not c.endswith(".pad")]
            gcol = rng.choice(text_cols) if text_cols else "t0.id"
            q = (
                f"SELECT DISTINCT ON ({gcol}) {gcol} AS gk, t0.id "
                f"FROM {t1.name} t0 "
                f"ORDER BY {gcol} ASC NULLS LAST, t0.id DESC LIMIT 12"
            )
        elif shape == "row_constructor":
            c1 = col_refs_of([("t0", t1)], "bigint")[0]
            rhs_a = rng.choice((-5, 0, 5))
            rhs_b = rng.choice((1, 5, 10))
            q = (
                f"SELECT t0.id, {c1} AS k FROM {t1.name} t0 "
                f"WHERE (COALESCE({c1}, 0), t0.id) > ({rhs_a}, {rhs_b}) "
                f"ORDER BY t0.id ASC LIMIT 12"
            )
        elif shape == "fetch_with_ties":
            scope = [("t0", t1)]
            text_cols = [c for c in col_refs_of(scope, "text") if not c.endswith(".pad")]
            gcol = rng.choice(text_cols) if text_cols else "t0.id"
            n_rows = rng.randint(2, 6)
            q = (
                f"SELECT * FROM ("
                f"  SELECT t0.id, {gcol} AS gk FROM {t1.name} t0 "
                f"  ORDER BY {gcol} ASC NULLS LAST FETCH FIRST {n_rows} ROWS WITH TIES"
                f") _ties ORDER BY gk ASC NULLS LAST, id ASC"
            )
        elif shape == "empty_table_mix" and empty_tables:
            te = empty_tables[0]
            sub_variant = rng.choice(("agg", "left_join", "exists", "set_op", "window"))
            if sub_variant == "agg":
                q = f"SELECT COUNT(*) AS c, MIN(id) AS mn, MAX(id) AS mx FROM {te.name}"
            elif sub_variant == "left_join":
                q = (
                    f"SELECT t0.id, e.id AS eid FROM {t1.name} t0 "
                    f"LEFT JOIN {te.name} e ON t0.id = e.id "
                    f"ORDER BY t0.id ASC LIMIT 10"
                )
            elif sub_variant == "exists":
                q = (
                    f"SELECT t0.id FROM {t1.name} t0 "
                    f"WHERE NOT EXISTS (SELECT 1 FROM {te.name} e WHERE e.id = t0.id) "
                    f"ORDER BY t0.id ASC LIMIT 10"
                )
            elif sub_variant == "window":
                q = (
                    f"SELECT id, ROW_NUMBER() OVER (ORDER BY id ASC) AS rn "
                    f"FROM {te.name} ORDER BY id ASC"
                )
            else:
                q = (
                    f"SELECT id FROM {t1.name} "
                    f"EXCEPT SELECT id FROM {te.name} "
                    f"ORDER BY id ASC LIMIT 10"
                )
        else:
            t2 = rng.choice(tables)
            scope = [("t0", t1)]
            int_cols1 = col_refs_of([("t0", t1)], "bigint")
            int_cols2 = [c.name for c in t2.columns if c.data_type == "bigint"]
            c1 = rng.choice(int_cols1)
            c2 = rng.choice(int_cols2)
            sub_kind = rng.choice(("in", "exists", "not_exists", "scalar", "correlated"))
            if sub_kind == "in":
                q = (
                    f"SELECT t0.id, {c1} FROM {t1.name} t0 "
                    f"WHERE {c1} IN (SELECT {c2} FROM {t2.name} WHERE {c2} IS NOT NULL) "
                    f"ORDER BY t0.id ASC LIMIT 12"
                )
            elif sub_kind == "exists":
                q = (
                    f"SELECT t0.id, {c1} FROM {t1.name} t0 "
                    f"WHERE EXISTS (SELECT 1 FROM {t2.name} WHERE {c2} > 0) "
                    f"AND {gen_bool_expr(scope, 1)} ORDER BY t0.id ASC LIMIT 12"
                )
            elif sub_kind == "not_exists":
                q = (
                    f"SELECT t0.id, {c1} FROM {t1.name} t0 "
                    f"WHERE NOT EXISTS (SELECT 1 FROM {t2.name} s WHERE s.{c2} = {c1}) "
                    f"ORDER BY t0.id ASC LIMIT 12"
                )
            elif sub_kind == "correlated":
                q = (
                    f"SELECT t0.id, {c1}, "
                    f"(SELECT COUNT(*) FROM {t2.name} s WHERE s.{c2} = {c1}) AS match_cnt "
                    f"FROM {t1.name} t0 WHERE {gen_bool_expr(scope, 1)} "
                    f"ORDER BY t0.id ASC LIMIT 12"
                )
            else:
                q = (
                    f"SELECT t0.id, {c1}, (SELECT MAX({c2}) FROM {t2.name}) AS mx "
                    f"FROM {t1.name} t0 WHERE {gen_bool_expr(scope, 1)} "
                    f"ORDER BY t0.id ASC LIMIT 12"
                )
        queries.append(q)
    return queries


def _run_dml_savepoint_differential(
    psycopg_mod: Any,
    tuple_row: Any,
    pg_dsn: str,
    rizz_dsn: str,
    compare_fn: Callable[..., str | None],
    *,
    layout: str,
    seed: int,
) -> tuple[int, int, list[str]]:
    """Runs multi-step transactional DML + joined DML + nested SAVEPOINT sequences against PG 19."""
    passed = 0
    failed = 0
    failures: list[str] = []
    opts = " WITH (storage = 'column')" if layout == "column" else ""
    ddl_cols = "id BIGINT PRIMARY KEY, v BIGINT, tag TEXT, arr INT[]"
    ref_cols = "id BIGINT PRIMARY KEY, delta BIGINT NOT NULL, drop_me BOOLEAN NOT NULL"
    with psycopg_mod.connect(pg_dsn, autocommit=True) as c:
        c.execute("DROP TABLE IF EXISTS sm_sp")
        c.execute("DROP TABLE IF EXISTS sm_sp_ref")
        c.execute(f"CREATE TABLE sm_sp ({ddl_cols})")
        c.execute(f"CREATE TABLE sm_sp_ref ({ref_cols})")
        c.execute("INSERT INTO sm_sp_ref VALUES (1, 7, FALSE), (4, 5, TRUE), (10, 3, FALSE)")
    with psycopg_mod.connect(rizz_dsn, autocommit=True) as c:
        c.execute("DROP TABLE IF EXISTS sm_sp")
        c.execute("DROP TABLE IF EXISTS sm_sp_ref")
        c.execute(f"CREATE TABLE sm_sp ({ddl_cols}){opts}")
        c.execute(f"CREATE TABLE sm_sp_ref ({ref_cols}){opts}")
        c.execute("CREATE INDEX idx_sm_sp_v ON sm_sp USING ORDERED (v ASC, id ASC)")
        c.execute("INSERT INTO sm_sp_ref VALUES (1, 7, FALSE), (4, 5, TRUE), (10, 3, FALSE)")

    scripts: list[tuple[str, list[str]]] = [
        (
            "nested_rollback_and_commit",
            [
                "BEGIN",
                "INSERT INTO sm_sp VALUES (1, 10, 'outer', ARRAY[1, 2])",
                "SAVEPOINT sp1",
                "INSERT INTO sm_sp VALUES (2, 20, 'sp1', ARRAY[3, NULL])",
                "UPDATE sm_sp SET v = 99 WHERE id = 1",
                "SAVEPOINT sp2",
                "DELETE FROM sm_sp WHERE id = 1",
                "INSERT INTO sm_sp VALUES (3, 30, 'sp2', ARRAY[4])",
                "ROLLBACK TO SAVEPOINT sp2",
                "RELEASE SAVEPOINT sp2",
                "ROLLBACK TO SAVEPOINT sp1",
                "INSERT INTO sm_sp VALUES (4, 40, 'after_sp1', ARRAY[5, 6])",
                "COMMIT",
            ],
        ),
        (
            "error_recovery_in_savepoint",
            [
                "BEGIN",
                "INSERT INTO sm_sp VALUES (10, -9223372036854775808, 'min', ARRAY[1])",
                "SAVEPOINT sp_err",
                "INSERT INTO sm_sp VALUES (1, 111, 'dup_pk', NULL)",  # PK violation -> 23505
                "ROLLBACK TO SAVEPOINT sp_err",
                "UPDATE sm_sp SET tag = 'recovered' WHERE id = 10",
                "COMMIT",
            ],
        ),
        (
            "full_rollback_after_savepoint",
            [
                "BEGIN",
                "SAVEPOINT sp_all",
                "DELETE FROM sm_sp WHERE id = 4",
                "INSERT INTO sm_sp VALUES (99, 9223372036854775807, 'max', ARRAY[9, 9])",
                "RELEASE SAVEPOINT sp_all",
                "ROLLBACK",
            ],
        ),
        (
            "joined_dml_update_from_and_delete_using",
            [
                "BEGIN",
                "UPDATE sm_sp SET v = sm_sp.v + r.delta FROM sm_sp_ref r WHERE sm_sp.id = r.id AND r.drop_me = FALSE",
                "DELETE FROM sm_sp USING sm_sp_ref r WHERE sm_sp.id = r.id AND r.drop_me = TRUE",
                "COMMIT",
            ],
        ),
    ]

    with (
        psycopg_mod.connect(pg_dsn, autocommit=True, row_factory=tuple_row) as pg_c,
        psycopg_mod.connect(rizz_dsn, autocommit=True, row_factory=tuple_row) as rz_c,
    ):
        for name, stmts in scripts:
            for stmt in stmts:
                pg_r = _exec_query(pg_c, psycopg_mod, stmt)
                rz_r = _exec_query(rz_c, psycopg_mod, stmt)
                if pg_r[0] != rz_r[0]:
                    failed += 1
                    failures.append(
                        f"[sqlsmith/{layout}/dml_savepoint/{name}] seed={seed} status mismatch "
                        f"PG={pg_r} RZ={rz_r} | SQL: {stmt}"
                    )
                    return (passed, failed, failures)
            check_sql = "SELECT id, v, tag, arr FROM sm_sp ORDER BY id ASC"
            pg_state = _exec_query(pg_c, psycopg_mod, check_sql)
            rz_state = _exec_query(rz_c, psycopg_mod, check_sql)
            diff = compare_fn(pg_state, rz_state, ordered=True, check_sqlstate=False, sql=check_sql)
            if diff is None:
                passed += 1
            else:
                failed += 1
                failures.append(
                    f"[sqlsmith/{layout}/dml_savepoint/{name}] seed={seed} post-state {diff}"
                )
    return (passed, failed, failures)


def run_sqlsmith_fuzzer(
    psycopg_mod: Any,
    tuple_row: Any,
    pg_dsn: str,
    rizz_dsn: str,
    compare_fn: Callable[..., str | None],
    is_alive_fn: Callable[[], bool],
    *,
    seed: int,
    num_queries: int = 60,
    max_seconds: float = 45.0,
    rizz_spill_dsn: str | None = None,
) -> tuple[int, int, list[str], float]:
    """Compositional 4-way Perturbation SQLsmith over pgwire against PG 19 and RizzDB (row & column).

    Compares on the same snapshot:
      1. Optimized indexed RizzDB plan (`sm_users`/`sm_items`/`sm_empty` with ORDERED/BITMAP/JSON,
         plus partial and expression indexes),
      2. Unoptimized / no-index / materialized-barrier RizzDB plan (`*_unopt` mirror tables),
      3. Tight-memory forced-spill RizzDB instance (`rizz_spill_dsn`, when supplied), and
      4. Live PostgreSQL 19 over `pgwire` with synchronized non-UTC `SET TIME ZONE` rotation.
    """
    t0 = time.monotonic()
    rng = random.Random(seed + 909)
    passed = 0
    failed = 0
    failures: list[str] = []

    i64_min = -9223372036854775808
    i64_max = 9223372036854775807
    ts_pool = [
        None,
        "2025-12-31T23:59:59Z",
        "2026-01-15T10:30:00Z",
        "2026-01-15T11:30:00+01:00",
    ]
    doc_pool = [
        None,
        '{"cat": "books", "k": 1}',
        '{"cat": "games", "k": 2}',
        '{"cat": "music"}',
    ]
    raw_pool = [None, b"", b"\x00\x01\xff", b"abc"]
    arr_pool = [None, [], [1, 2, 3], [1, None, 3], [2, 1]]
    flt_pool = [None, float("nan"), -0.0, 0.0, float("inf"), float("-inf"), -1.5, 2.25]
    tm_pool = [None, "00:00:00", "08:15:30.25", "23:59:59"]
    iv_pool = [None, "1 mon", "30 days", "2 days 03:04:05"]
    mood_pool = [None, "low", "mid", "high"]
    date_pool = [None, "2026-03-08", "2026-11-01"]
    uuid_pool = [
        None,
        "550e8400-e29b-41d4-a716-446655440001",
        "550e8400-e29b-41d4-a716-446655440002",
    ]
    pad_str = "p" * 2048

    # Bias rows heavily toward NULLs and boundary values (`i64::MIN/MAX`, `NaN`, `-0.0`, `±Inf`).
    p_rows = [
        (
            i,
            [i64_min, i64_max, None, -10, 0, 5, 10, 20][i - 1]
            if i <= 8
            else rng.choice([None, None, i64_min, i64_max, -10, 0, 5, 10, 20]),
            rng.choice([None, None, "red", "blue", "alpha", "beta", ""]),
            rng.choice([None, None, "-3.25", "0.00", "4.50", "10.00", "99999999.99"]),
            rng.choice([None, True, False]),
            flt_pool[(i - 1) % len(flt_pool)] if i <= len(flt_pool) else rng.choice(flt_pool),
            rng.choice(ts_pool),
            rng.choice(doc_pool),
            rng.choice(raw_pool),
            rng.choice(arr_pool),
            f"u{i:03d}-{pad_str}",
            rng.choice(tm_pool),
            rng.choice(iv_pool),
            rng.choice(mood_pool),
            rng.choice(date_pool),
            rng.choice(uuid_pool),
        )
        for i in range(1, 25)
    ]
    c_rows = [
        (
            i,
            rng.choice([None, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10]),
            rng.choice([None, None, i64_min, i64_max, -2, 0, 5, 15]),
            rng.choice([None, "alpha", "gamma", "delta"]),
            rng.choice([None, "1.25", "10.00", "50.00"]),
            rng.choice(flt_pool),
            rng.choice(ts_pool),
            rng.choice(doc_pool),
            rng.choice(raw_pool),
            rng.choice(arr_pool),
            f"i{i:03d}-{pad_str}",
        )
        for i in range(1, 35)
    ]

    users_cols = (
        "id BIGINT PRIMARY KEY, age BIGINT, tag TEXT, bal NUMERIC(10,2), active BOOLEAN, "
        "flt DOUBLE PRECISION, ts TIMESTAMPTZ, doc JSON, raw BYTEA, arr INT[], pad TEXT, "
        "tm TIME, iv INTERVAL, mood sm_mood, dt DATE, u UUID"
    )
    items_cols = (
        "id BIGINT PRIMARY KEY, uid BIGINT, qty BIGINT, kind TEXT, price NUMERIC(10,2), "
        "flt DOUBLE PRECISION, ts TIMESTAMPTZ, doc JSON, raw BYTEA, arr INT[], pad TEXT"
    )
    users_placeholders = (
        "%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s::time,%s::interval,%s::sm_mood,%s::date,%s::uuid"
    )
    items_placeholders = ",".join(["%s"] * 11)
    unopt_map = {
        "sm_users": "sm_users_unopt",
        "sm_items": "sm_items_unopt",
        "sm_empty": "sm_empty_unopt",
    }

    def setup_rizz_snapshot(dsn: str, opts: str, *, with_unopt_mirrors: bool) -> None:
        with psycopg_mod.connect(dsn, autocommit=True) as conn:
            for tbl in (
                "sm_empty",
                "sm_items",
                "sm_users",
                "sm_empty_unopt",
                "sm_items_unopt",
                "sm_users_unopt",
            ):
                conn.execute(f"DROP TABLE IF EXISTS {tbl}")
            conn.execute("DROP TYPE IF EXISTS sm_mood")
            conn.execute("CREATE TYPE sm_mood AS ENUM ('low', 'mid', 'high')")
            conn.execute(f"CREATE TABLE sm_users ({users_cols}){opts}")
            conn.execute(f"CREATE TABLE sm_items ({items_cols}){opts}")
            conn.execute(f"CREATE TABLE sm_empty ({items_cols}){opts}")
            conn.execute("CREATE INDEX idx_sm_u_age ON sm_users USING ORDERED (age ASC, id ASC)")
            conn.execute("CREATE INDEX idx_sm_u_tag ON sm_users USING ORDERED (tag ASC, id ASC)")
            conn.execute("CREATE INDEX idx_sm_u_doc ON sm_users USING BITMAP (doc)")
            conn.execute("CREATE INDEX idx_sm_u_ts ON sm_users USING ORDERED (ts ASC, id ASC)")
            conn.execute("CREATE INDEX idx_sm_u_arr ON sm_users USING ORDERED (arr ASC, id ASC)")
            conn.execute(
                "CREATE INDEX idx_sm_u_partial ON sm_users USING ORDERED (age ASC, id ASC) "
                "WHERE active = TRUE"
            )
            conn.execute("CREATE INDEX idx_sm_u_expr ON sm_users USING ORDERED (LOWER(tag))")
            conn.execute("CREATE INDEX idx_sm_i_uid ON sm_items USING ORDERED (uid ASC, id ASC)")
            if with_unopt_mirrors:
                conn.execute(f"CREATE TABLE sm_users_unopt ({users_cols}){opts}")
                conn.execute(f"CREATE TABLE sm_items_unopt ({items_cols}){opts}")
                conn.execute(f"CREATE TABLE sm_empty_unopt ({items_cols}){opts}")
            with conn.cursor() as cur:
                for r in p_rows:
                    cur.execute(f"INSERT INTO sm_users VALUES ({users_placeholders})", r)
                    if with_unopt_mirrors:
                        cur.execute(f"INSERT INTO sm_users_unopt VALUES ({users_placeholders})", r)
                for r in c_rows:
                    cur.execute(f"INSERT INTO sm_items VALUES ({items_placeholders})", r)
                    if with_unopt_mirrors:
                        cur.execute(f"INSERT INTO sm_items_unopt VALUES ({items_placeholders})", r)

    tz_rotation = ("UTC", "America/New_York", "Asia/Kolkata", "Pacific/Chatham")
    for layout_idx, layout in enumerate(("row", "column")):
        opts = " WITH (storage = 'column')" if layout == "column" else ""
        with psycopg_mod.connect(pg_dsn, autocommit=True) as conn:
            conn.execute("DROP TABLE IF EXISTS sm_empty")
            conn.execute("DROP TABLE IF EXISTS sm_items")
            conn.execute("DROP TABLE IF EXISTS sm_users")
            conn.execute("DROP TYPE IF EXISTS sm_mood")
            conn.execute("CREATE TYPE sm_mood AS ENUM ('low', 'mid', 'high')")
            conn.execute(f"CREATE TABLE sm_users ({users_cols})")
            conn.execute(f"CREATE TABLE sm_items ({items_cols})")
            conn.execute(f"CREATE TABLE sm_empty ({items_cols})")
            with conn.cursor() as cur:
                for r in p_rows:
                    cur.execute(f"INSERT INTO sm_users VALUES ({users_placeholders})", r)
                for r in c_rows:
                    cur.execute(f"INSERT INTO sm_items VALUES ({items_placeholders})", r)

        setup_rizz_snapshot(rizz_dsn, opts, with_unopt_mirrors=True)
        if rizz_spill_dsn is not None:
            setup_rizz_snapshot(rizz_spill_dsn, opts, with_unopt_mirrors=False)

        spill_c = (
            psycopg_mod.connect(rizz_spill_dsn, autocommit=True, row_factory=tuple_row)
            if rizz_spill_dsn is not None
            else None
        )
        try:
            with (
                psycopg_mod.connect(pg_dsn, autocommit=True, row_factory=tuple_row) as pg_c,
                psycopg_mod.connect(rizz_dsn, autocommit=True, row_factory=tuple_row) as rz_c,
            ):
                schema = introspect_schema(rz_c, ["sm_users", "sm_items", "sm_empty"])
                if len(schema) != 3:
                    failed += 1
                    failures.append(
                        f"[sqlsmith/{layout}/introspect] expected 3 introspected tables, got {len(schema)}"
                    )
                    continue

                per_layout = max(1, num_queries // 2)
                queries = generate_sqlsmith_queries(
                    schema,
                    seed=seed + (0 if layout == "row" else 1000),
                    count=per_layout,
                )
                for qi, q in enumerate(queries):
                    if time.monotonic() - t0 > max_seconds:
                        break
                    tz_name = tz_rotation[(layout_idx + qi) % len(tz_rotation)]
                    pg_c.execute(f"SET TIME ZONE '{tz_name}'")
                    rz_c.execute(f"SET TIME ZONE '{tz_name}'")
                    if spill_c is not None:
                        spill_c.execute(f"SET TIME ZONE '{tz_name}'")
                    # Mode (4): Live PostgreSQL 19 over pgwire.
                    pg_out = _exec_query(pg_c, psycopg_mod, q)
                    # Mode (1): Optimized indexed RizzDB plan.
                    rz_opt = _exec_query(rz_c, psycopg_mod, q)
                    # Mode (2): Unoptimized / no-index / materialized-barrier RizzDB plan.
                    q_unopt = rewrite_unoptimized_sql(q, unopt_map)
                    rz_unopt = _exec_query(rz_c, psycopg_mod, q_unopt)
                    # Mode (3): Tight-memory forced-spill RizzDB plan (optional dedicated server).
                    rz_spill = _exec_query(spill_c, psycopg_mod, q) if spill_c is not None else None
                    if not is_alive_fn():
                        failed += 1
                        failures.append(
                            f"[sqlsmith/{layout}/{qi}] rizzdb-server crashed! | SQL: {q}"
                        )
                        return (passed, failed, failures, time.monotonic() - t0)

                    check_state = pg_out[0] == "ERR" and pg_out[1][0] in (
                        "22012",
                        "22003",
                        "21000",
                    )
                    diff_opt = compare_fn(
                        pg_out, rz_opt, ordered=True, check_sqlstate=check_state, sql=q
                    )
                    if diff_opt is not None:
                        failed += 1
                        failures.append(
                            f"[sqlsmith/{layout}/opt/{qi}] seed={seed} {diff_opt} | SQL: {q}"
                        )
                        continue
                    diff_unopt = compare_fn(
                        pg_out, rz_unopt, ordered=True, check_sqlstate=check_state, sql=q_unopt
                    )
                    if diff_unopt is not None:
                        failed += 1
                        failures.append(
                            f"[sqlsmith/{layout}/unopt/{qi}] seed={seed} {diff_unopt} | SQL: {q_unopt}"
                        )
                        continue
                    if rz_spill is not None:
                        # Under tight memory, clean SQLSTATE 53200 (MemoryBudgetExceeded) is an
                        # admissible bounded refusal; any returned rows MUST match PG 19 exactly.
                        is_clean_oom = rz_spill[0] == "ERR" and rz_spill[1][0] == "53200"
                        if not is_clean_oom:
                            diff_spill = compare_fn(
                                pg_out,
                                rz_spill,
                                ordered=True,
                                check_sqlstate=check_state,
                                sql=q,
                            )
                            if diff_spill is not None:
                                failed += 1
                                failures.append(
                                    f"[sqlsmith/{layout}/spill/{qi}] seed={seed} {diff_spill} | SQL: {q}"
                                )
                                continue
                    passed += 1
        finally:
            if spill_c is not None:
                spill_c.close()

        # Compositional DML + joined DML + SAVEPOINT differential check on both layouts.
        sp_p, sp_f, sp_errs = _run_dml_savepoint_differential(
            psycopg_mod,
            tuple_row,
            pg_dsn,
            rizz_dsn,
            compare_fn,
            layout=layout,
            seed=seed,
        )
        passed += sp_p
        failed += sp_f
        failures.extend(sp_errs)

    # Explicit native all-types (SMALLINT, INTEGER, BIGINT, REAL, DOUBLE PRECISION, BOOLEAN, TEXT,
    # JSON, NUMERIC, DATE, TIMESTAMP, BYTEA, UUID, TIMESTAMPTZ, INTERVAL, TIME, ENUM, ARRAY) +
    # SQL PREPARE/EXECUTE differential probe against live PostgreSQL 19.
    typed_setup_pg = [
        "DROP TABLE IF EXISTS sm_typed",
        (
            "CREATE TABLE sm_typed (id BIGINT PRIMARY KEY, s2 SMALLINT, i4 INTEGER, r4 REAL, "
            "arr INT[], decs NUMERIC(10,2)[], dt DATE, ts_plain TIMESTAMP, tm TIME, iv INTERVAL, "
            "u UUID, ts TIMESTAMPTZ, raw BYTEA, f DOUBLE PRECISION, mood sm_mood)"
        ),
        (
            "INSERT INTO sm_typed VALUES "
            "(1, -7, 42, 1.5::real, ARRAY[1, 2, 3], ARRAY[1.50, 2.00], "
            "DATE '2026-03-08', TIMESTAMP '2026-03-08 02:30:00', TIME '08:15:30.25', INTERVAL '1 mon', "
            "'550e8400-e29b-41d4-a716-446655440001'::uuid, '2026-01-15T10:30:00Z'::timestamptz, "
            "'\\x0001ff'::bytea, 'NaN'::double precision, 'low'::sm_mood), "
            "(2, 12, -5, -2.25::real, ARRAY[1, NULL, 3], ARRAY[1.5, 2.00], "
            "DATE '2026-11-01', TIMESTAMP '2026-11-01 01:30:00', TIME '23:59:59', INTERVAL '30 days', "
            "'550e8400-e29b-41d4-a716-446655440002'::uuid, '2026-01-15T11:30:00+01:00'::timestamptz, "
            "'\\x616263'::bytea, '-0.0'::double precision, 'mid'::sm_mood), "
            "(3, NULL, 0, 0.0::real, ARRAY[2, 1], ARRAY[0.00], NULL, NULL, TIME '00:00:00', "
            "INTERVAL '720:00:00', NULL, NULL, ''::bytea, 'Infinity'::double precision, 'high'::sm_mood), "
            "(4, 32767, 100, 3.5::real, NULL, NULL, DATE '2026-06-15', TIMESTAMP '2026-06-15 12:00:00', "
            "NULL, NULL, '550e8400-e29b-41d4-a716-446655440000'::uuid, '2025-12-31T23:59:59Z'::timestamptz, "
            "NULL, '-Infinity'::double precision, NULL)"
        ),
    ]
    typed_queries = [
        "SELECT id, s2, i4, r4, arr, dt, ts_plain, tm, iv, u, ts, raw, f, mood FROM sm_typed ORDER BY arr ASC NULLS LAST, id ASC",
        "SELECT id FROM sm_typed WHERE arr = ARRAY[1, 2, 3] ORDER BY id ASC",
        "SELECT id FROM sm_typed WHERE arr IS DISTINCT FROM ARRAY[1, NULL, 3] ORDER BY id ASC",
        "SELECT id FROM sm_typed WHERE decs = ARRAY[1.50, 2.00] ORDER BY id ASC",
        "SELECT id, ts FROM sm_typed ORDER BY ts ASC NULLS FIRST, id ASC",
        "SELECT id, tm, iv, mood FROM sm_typed ORDER BY iv ASC NULLS LAST, tm ASC NULLS LAST, mood ASC NULLS LAST, id ASC",
        "SELECT id, u FROM sm_typed ORDER BY u ASC NULLS LAST, id ASC",
        "SELECT id, f FROM sm_typed ORDER BY f ASC NULLS LAST, id ASC",
        "SELECT id, raw FROM sm_typed WHERE raw IS DISTINCT FROM '\\x0001ff'::bytea ORDER BY id ASC",
        "SELECT id, (age + 1) FROM sm_users WHERE age = 9223372036854775807",
        "SELECT id, ABS(age) FROM sm_users WHERE age = -9223372036854775808",
        "SELECT id, (id / 0) FROM sm_typed WHERE id = 1",
    ]
    with (
        psycopg_mod.connect(pg_dsn, autocommit=True, row_factory=tuple_row) as pg_c,
        psycopg_mod.connect(rizz_dsn, autocommit=True, row_factory=tuple_row) as rz_c,
    ):
        for stmt in typed_setup_pg:
            pg_c.execute(stmt)
            rz_c.execute(stmt)
        rz_c.execute("CREATE INDEX idx_sm_typed_arr ON sm_typed USING ORDERED (arr ASC, id ASC)")
        rz_c.execute("CREATE INDEX idx_sm_typed_ts ON sm_typed USING ORDERED (ts ASC, id ASC)")
        for qi, q in enumerate(typed_queries):
            pg_out = _exec_query(pg_c, psycopg_mod, q)
            rz_out = _exec_query(rz_c, psycopg_mod, q)
            check_state = pg_out[0] == "ERR" and pg_out[1][0] in ("22012", "22003", "21000")
            diff = compare_fn(pg_out, rz_out, ordered=True, check_sqlstate=check_state, sql=q)
            if diff is None:
                passed += 1
            else:
                failed += 1
                failures.append(f"[sqlsmith/typed/{qi}] seed={seed} {diff} | SQL: {q}")

        # Live SQL PREPARE / EXECUTE / DEALLOCATE parity over pgwire against PG 19.
        prep_sql = (
            "PREPARE p_sm_typed(INTEGER, TEXT) AS "
            "SELECT id, i4, mood FROM sm_typed WHERE i4 >= $1 OR mood::text = $2 ORDER BY id ASC"
        )
        exec_sql = "EXECUTE p_sm_typed(10, 'mid')"
        pg_c.execute(prep_sql)
        rz_c.execute(prep_sql)
        pg_out = _exec_query(pg_c, psycopg_mod, exec_sql)
        rz_out = _exec_query(rz_c, psycopg_mod, exec_sql)
        pg_c.execute("DEALLOCATE p_sm_typed")
        rz_c.execute("DEALLOCATE p_sm_typed")
        diff = compare_fn(pg_out, rz_out, ordered=True, check_sqlstate=False, sql=exec_sql)
        if diff is None:
            passed += 1
        else:
            failed += 1
            failures.append(f"[sqlsmith/prepare_execute] seed={seed} {diff} | SQL: {exec_sql}")

    return (passed, failed, failures, time.monotonic() - t0)
