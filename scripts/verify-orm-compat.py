#!/usr/bin/env python3
"""Real-world ORM and PostgreSQL client compatibility verification harness.

Launches a live `rizzdb-server` binary (default: `target/release/rizzdb-server`) and runs
compatibility suites across mainstream PostgreSQL ORMs and clients:
  - `sqlalchemy-upstream`: compatible subset of unmodified upstream `sqlalchemy.testing.suite`
  - `sqlalchemy-orm`: SQLAlchemy 2.x Declarative ORM, reflection (`inspect()`), upserts,
    `RETURNING`, `FOREIGN KEY` cascades/restrictions, nested `SAVEPOINT`s, and `QueuePool`
  - `alembic`: Alembic migration workflow (autogenerate, `ALTER TABLE`, constraints, enums,
    partial/expression indexes, comments, upgrade + downgrade round-trip)
  - `drizzle`: Drizzle ORM (`drizzle-orm/node-postgres` + `pg.Pool`) CRUD, joins, upserts,
    `RETURNING`, nested transactions (`SAVEPOINT`s), FKs, decimals/dates/JSON, and introspection
  - `sqlx`: Rust `sqlx` (`PgPool`) prepared statements, `LIMIT/OFFSET` params, `ON CONFLICT`,
    `RETURNING`, nested `SAVEPOINT`s, FKs, streaming `fetch()`, and catalog introspection
  - `pgx`: Go `pgx/v5` driver suite (extended binary & simple text codecs for `INTERVAL`, `TIME`,
    `TIMESTAMPTZ` non-UTC, `JSONB`, `ENUM`, arrays, `LoadType`, prepared cache, `BEGIN READ ONLY`,
    `CopyFrom` text/csv + clean `0A000` on binary)
  - `psql`: real `psql` CLI (`\\dt`, `\\dn`, `\\di`, `\\d`, `\\copy` text/csv, `SAVEPOINT`, `UNION`)
  - `psycopg`: `psycopg` v3 + `psycopg_pool` concurrency, `copy()`, `TypeInfo`, and catalog queries

Prints a per-suite pass/skip/fail compatibility table and exits non-zero on any failure.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.request
from dataclasses import asdict, dataclass, field
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
if str(Path(__file__).resolve().parent) not in sys.path:
    sys.path.insert(0, str(Path(__file__).resolve().parent))
from lib.harness import LiveServer, build_debug_server, default_server_bin, free_port, wait_port

ALL_SUITES = (
    "sqlalchemy-upstream",
    "sqlalchemy-orm",
    "alembic",
    "drizzle",
    "sqlx",
    "tokio-postgres",
    "pgx",
    "psql",
    "psycopg",
    "tls-auth-metrics",
)


@dataclass
class SuiteResult:
    name: str
    passed: int = 0
    skipped: int = 0
    failed: int = 0
    duration_s: float = 0.0
    notes: list[str] = field(default_factory=list)


def run_sqlalchemy_upstream(server_bin: Path) -> SuiteResult:
    res = SuiteResult(name="sqlalchemy-upstream")
    t0 = time.monotonic()
    try:
        import pytest as _pytest  # noqa: F401
        import sqlalchemy as _sa  # noqa: F401
    except ImportError as exc:
        res.skipped = 1
        res.notes.append(f"skipped: missing dependency ({exc})")
        res.duration_s = time.monotonic() - t0
        return res

    with LiveServer(server_bin) as srv, tempfile.TemporaryDirectory(prefix="sqla-up-") as tmp:
        import psycopg

        with psycopg.connect(
            f"postgresql://rizzdb@127.0.0.1:{srv.port}/rizzdb", autocommit=True
        ) as setup_conn:
            setup_conn.execute("CREATE SCHEMA test_schema")
            setup_conn.execute("CREATE SCHEMA test_schema_2")

        test_root = Path(tmp)
        (test_root / "rizzdb_reqs.py").write_text(
            "from sqlalchemy.testing import exclusions\n"
            "from sqlalchemy.testing.requirements import SuiteRequirements\n"
            "\n"
            "\n"
            "class Requirements(SuiteRequirements):\n"
            "    @property\n"
            "    def window_functions(self):\n"
            "        return exclusions.open()\n"
            "\n"
            "    @property\n"
            "    def window_range(self):\n"
            "        return exclusions.open()\n"
            "\n"
            "    @property\n"
            "    def window_range_numeric(self):\n"
            "        return exclusions.open()\n"
            "\n"
            "    @property\n"
            "    def window_range_non_numeric(self):\n"
            "        return exclusions.open()\n"
            "\n"
            "    @property\n"
            "    def array_type(self):\n"
            "        return exclusions.open()\n"
            "\n"
            "    @property\n"
            "    def schemas(self):\n"
            "        return exclusions.open()\n"
            "\n"
            "    @property\n"
            "    def sequences(self):\n"
            "        return exclusions.open()\n"
            "\n"
            "    @property\n"
            "    def sequences_optional(self):\n"
            "        return exclusions.open()\n"
            "\n"
            "    @property\n"
            "    def reflects_pk_names(self):\n"
            "        return exclusions.open()\n"
            "\n"
            "    @property\n"
            "    def identity_columns(self):\n"
            "        return exclusions.open()\n"
            "\n"
            "    @property\n"
            "    def identity_columns_standard(self):\n"
            "        return exclusions.open()\n"
            "\n"
            "    @property\n"
            "    def uuid_data_type(self):\n"
            "        return exclusions.open()\n"
            "\n"
            "    @property\n"
            "    def datetime_timezone(self):\n"
            "        return exclusions.open()\n"
            "\n"
            "    @property\n"
            "    def fetch_first(self):\n"
            "        return exclusions.open()\n"
            "\n"
            "    @property\n"
            "    def fetch_ties(self):\n"
            "        return exclusions.open()\n"
            "\n"
            "    @property\n"
            "    def fetch_expression(self):\n"
            "        return exclusions.open()\n"
            "\n"
            "    @property\n"
            "    def fetch_offset_with_options(self):\n"
            "        return exclusions.open()\n"
            "\n"
            "    @property\n"
            "    def fetch_no_order_by(self):\n"
            "        return exclusions.open()\n"
            "\n"
            "    @property\n"
            "    def temporary_tables(self):\n"
            "        return exclusions.closed()\n"
            "\n"
            "    @property\n"
            "    def temp_table_reflection(self):\n"
            "        return exclusions.closed()\n"
            "\n"
            "    @property\n"
            "    def temp_table_names(self):\n"
            "        return exclusions.closed()\n"
            "\n"
            "    @property\n"
            "    def has_temp_table(self):\n"
            "        return exclusions.closed()\n"
            "\n"
            "    @property\n"
            "    def temporary_views(self):\n"
            "        return exclusions.closed()\n"
            "\n"
            "    @property\n"
            "    def comment_reflection(self):\n"
            "        return exclusions.open()\n"
            "\n"
            "    @property\n"
            "    def comment_reflection_full_unicode(self):\n"
            "        return exclusions.open()\n"
            "\n"
            "    @property\n"
            "    def check_constraint_reflection(self):\n"
            "        return exclusions.open()\n"
            "\n"
            "    @property\n"
            "    def inline_check_constraint_reflection(self):\n"
            "        return exclusions.open()\n"
            "\n"
            "    @property\n"
            "    def cross_schema_fk_reflection(self):\n"
            "        return exclusions.open()\n"
            "\n"
            "    @property\n"
            "    def foreign_key_constraint_name_reflection(self):\n"
            "        return exclusions.open()\n"
            "\n"
            "    @property\n"
            "    def foreign_key_constraint_option_reflection_ondelete(self):\n"
            "        return exclusions.open()\n"
            "\n"
            "    @property\n"
            "    def foreign_key_constraint_option_reflection_onupdate(self):\n"
            "        return exclusions.open()\n"
            "\n"
            "    @property\n"
            "    def fk_constraint_option_reflection_ondelete_restrict(self):\n"
            "        return exclusions.open()\n"
            "\n"
            "    @property\n"
            "    def fk_constraint_option_reflection_onupdate_restrict(self):\n"
            "        return exclusions.open()\n"
            "\n"
            "    @property\n"
            "    def fk_constraint_option_reflection_ondelete_noaction(self):\n"
            "        return exclusions.open()\n"
            "\n"
            "    @property\n"
            "    def unique_constraints_reflect_as_index(self):\n"
            "        return exclusions.open()\n"
            "\n"
            "    @property\n"
            "    def unique_index_reflect_as_unique_constraints(self):\n"
            "        return exclusions.open()\n"
            "\n"
            "    @property\n"
            "    def indexes_with_expressions(self):\n"
            "        return exclusions.open()\n"
            "\n"
            "    @property\n"
            "    def reflect_indexes_with_expressions(self):\n"
            "        return exclusions.open()\n"
            "\n"
            "    @property\n"
            "    def views(self):\n"
            "        return exclusions.open()\n"
            "\n"
            "    @property\n"
            "    def view_reflection(self):\n"
            "        return exclusions.open()\n"
            "\n"
            "    @property\n"
            "    def view_column_reflection(self):\n"
            "        return exclusions.open()\n"
            "\n"
            "    @property\n"
            "    def reflect_table_options(self):\n"
            "        return exclusions.open()\n"
            "\n"
            "    @property\n"
            "    def supports_distinct_on(self):\n"
            "        return exclusions.open()\n",
            encoding="utf-8",
        )
        (test_root / "setup.cfg").write_text(
            "[sqla_testing]\n"
            "requirement_cls = rizzdb_reqs:Requirements\n"
            "profile_file = /dev/null\n",
            encoding="utf-8",
        )
        (test_root / "conftest.py").write_text(
            "import sys\n"
            "from pathlib import Path\n"
            "sys.path.insert(0, str(Path(__file__).resolve().parent))\n"
            "from sqlalchemy.dialects.postgresql import provision as pg_prov\n"
            "from sqlalchemy.testing.plugin.pytestplugin import *  # noqa: F401, F403\n"
            'pg_prov.post_configure_engine.for_db("postgresql")(\n'
            "    lambda url, engine, follower_ident: None\n"
            ")\n",
            encoding="utf-8",
        )
        # Unmodified upstream `sqlalchemy.testing.suite` classes verified against RizzDB
        # (including keyless tables per docs/internals/indexes-and-segments.md, exact NUMERIC per docs/internals/sql-and-types.md, native UUID/TIMESTAMPTZ,
        # persistent schemas/search_path, persistent sequences/SERIAL/IDENTITY, and full reflection).
        # Excluded upstream classes have documented causes:
        # - QuotedNameArgumentTest: embedded quote/dot escaping edges in reflection lookups
        # - TimeTZTest: unimplemented PostgreSQL type
        upstream_classes = [
            "ArrayTest",
            "BinaryTest",
            "BitwiseTest",
            "BooleanTest",
            "CTETest",
            "ComponentReflectionTest",
            "CompositeKeyReflectionTest",
            "CompoundSelectTest",
            "DateTest",
            "DateTimeMicrosecondsTest",
            "DateTimeTZTest",
            "DateTimeTest",
            "DifficultParametersTest",
            "DistinctOnTest",
            "EnumTest",
            "EscapingTest",
            "ExceptionTest",
            "ExistsTest",
            "ExpandingBoundInTest",
            "FetchLimitOffsetTest",
            "HasIndexTest",
            "HasSequenceTest",
            "HasTableTest",
            "IdentityAutoincrementTest",
            "IdentityColumnTest",
            "IdentityReflectionTest",
            "InsertBehaviorTest",
            "IntegerTest",
            "IntervalTest",
            "IsOrIsNotDistinctFromTest",
            "JSONTest",
            "JoinTest",
            "LastrowidTest",
            "LikeFunctionsTest",
            "NativeUUIDTest",
            "NormalizedNameTest",
            "NumericTest",
            "OrderByLabelTest",
            "PingTest",
            "PostCompileParamsTest",
            "ReturningTest",
            "RowCountTest",
            "RowFetchTest",
            "SameNamedSchemaTableTest",
            "SequenceCompilerTest",
            "SequenceTest",
            "SimpleUpdateDeleteTest",
            "StringTest",
            "TableDDLTest",
            "TextTest",
            "TimeMicrosecondsTest",
            "TimeTest",
            "TrueDivTest",
            "UnicodeTextTest",
            "UnicodeVarcharTest",
            "UuidTest",
            "ValuesExpressionTest",
            "WindowFunctionTest",
        ]
        imports_body = "".join(f"    {cls},\n" for cls in upstream_classes)
        (test_root / "test_upstream.py").write_text(
            f"from sqlalchemy.testing.suite import (  # noqa: F401\n{imports_body})\n",
            encoding="utf-8",
        )
        # Machine-readable skip manifest for deselected upstream tests (`non-goal:*` / `planned:<feature>`).
        deselect_reasons: dict[str, str] = {
            "numeric_38_digit_divisor-untyped_function": "non-goal:fixed-scale-numeric (bare CAST AS NUMERIC uses default scale 16, docs/internals/sql-and-types.md)",
            "numeric_tiny_divisor-untyped_function": "non-goal:fixed-scale-numeric (bare CAST AS NUMERIC uses default scale 16, docs/internals/sql-and-types.md)",
        }
        deselect_expr = " and ".join(f"not {expr}" for expr in deselect_reasons)
        dburi = f"postgresql+psycopg://rizzdb@127.0.0.1:{srv.port}/rizzdb"
        proc = subprocess.run(
            [
                sys.executable,
                "-m",
                "pytest",
                "--dburi",
                dburi,
                "-v",
                "--tb=short",
                "-k",
                deselect_expr,
                "test_upstream.py",
            ],
            cwd=str(test_root),
            text=True,
            capture_output=True,
            timeout=300,
            check=False,
        )
        out = proc.stdout + "\n" + proc.stderr
        m_pass = re.search(r"(\d+)\s+passed", out)
        m_skip = re.search(r"(\d+)\s+skipped", out)
        m_fail = re.search(r"(\d+)\s+failed", out)
        m_err = re.search(r"(\d+)\s+error", out)
        m_desel = re.search(r"(\d+)\s+deselected", out)
        res.passed = int(m_pass.group(1)) if m_pass else 0
        res.skipped = (int(m_skip.group(1)) if m_skip else 0) + (
            int(m_desel.group(1)) if m_desel else 0
        )
        res.failed = (int(m_fail.group(1)) if m_fail else 0) + (int(m_err.group(1)) if m_err else 0)
        if proc.returncode != 0 and res.failed == 0:
            res.failed = 1
        if res.failed > 0:
            tail = "\n".join(out.splitlines()[-30:])
            res.notes.append(f"pytest failed:\n{tail}")
        else:
            res.notes.append(
                f"unmodified upstream sqlalchemy.testing.suite ({len(upstream_classes)} classes; {len(deselect_reasons)} explicitly categorized deselects)"
            )
    res.duration_s = time.monotonic() - t0
    return res


def run_sqlalchemy_orm(server_bin: Path) -> SuiteResult:
    res = SuiteResult(name="sqlalchemy-orm")
    t0 = time.monotonic()
    try:
        from concurrent.futures import ThreadPoolExecutor
        from decimal import Decimal

        import sqlalchemy as sa
        from sqlalchemy import (
            BigInteger,
            CheckConstraint,
            Date,
            ForeignKey,
            Numeric,
            String,
            Text,
            create_engine,
            inspect,
            select,
        )
        from sqlalchemy.dialects.postgresql import insert as pg_insert
        from sqlalchemy.exc import IntegrityError
        from sqlalchemy.orm import (
            DeclarativeBase,
            Session,
            mapped_column,
            relationship,
        )
    except ImportError as exc:
        res.skipped = 1
        res.notes.append(f"skipped: missing dependency ({exc})")
        res.duration_s = time.monotonic() - t0
        return res

    from datetime import date

    with LiveServer(server_bin) as srv:
        engine = create_engine(
            f"postgresql+psycopg://rizzdb@127.0.0.1:{srv.port}/rizzdb",
            pool_size=4,
            max_overflow=2,
        )
        try:

            class Base(DeclarativeBase):
                pass

            class User(Base):
                __tablename__ = "users"
                __table_args__ = (CheckConstraint("age >= 0", name="ck_users_age"),)
                id = mapped_column(BigInteger, primary_key=True, autoincrement=False)
                email = mapped_column(String(255), unique=True, nullable=False)
                name = mapped_column(Text, nullable=False)
                age = mapped_column(BigInteger, server_default="18", nullable=False)
                balance = mapped_column(Numeric(12, 2), server_default="0.00", nullable=False)
                joined = mapped_column(Date, nullable=False)
                orders = relationship("Order", back_populates="user", cascade="all, delete-orphan")

            class Order(Base):
                __tablename__ = "orders"
                id = mapped_column(BigInteger, primary_key=True, autoincrement=False)
                user_id = mapped_column(
                    BigInteger, ForeignKey("users.id", ondelete="CASCADE"), nullable=False
                )
                total = mapped_column(Numeric(12, 2), nullable=False)
                user = relationship("User", back_populates="orders")

            def check(label: str, fn: object) -> None:
                assert callable(fn)
                try:
                    fn()
                    res.passed += 1
                except Exception as exc:  # noqa: BLE001
                    res.failed += 1
                    res.notes.append(f"{label}: {exc}")

            def t_create_all() -> None:
                Base.metadata.create_all(engine)

            def t_reflect_schemas_and_tables() -> None:
                insp = inspect(engine)
                assert "public" in insp.get_schema_names()
                assert set(insp.get_table_names()) == {"users", "orders"}

            def t_reflect_columns() -> None:
                insp = inspect(engine)
                cols = {c["name"]: c for c in insp.get_columns("users")}
                assert set(cols.keys()) == {"id", "email", "name", "age", "balance", "joined"}
                assert cols["id"]["nullable"] is False
                assert cols["age"]["default"] is not None

            def t_reflect_checks_and_fks() -> None:
                insp = inspect(engine)
                checks = insp.get_check_constraints("users")
                assert any("age >= 0" in (c.get("sqltext") or "") for c in checks)
                fks = insp.get_foreign_keys("orders")
                assert len(fks) == 1
                assert fks[0]["referred_table"] == "users"
                assert fks[0]["constrained_columns"] == ["user_id"]
                assert fks[0]["options"].get("ondelete") == "CASCADE"

            def t_orm_crud_and_relationships() -> None:
                with Session(engine) as sess:
                    u = User(
                        id=1,
                        email="alice@example.com",
                        name="Alice",
                        age=30,
                        balance=Decimal("100.50"),
                        joined=date(2026, 1, 15),
                    )
                    u.orders.append(Order(id=10, total=Decimal("25.25")))
                    u.orders.append(Order(id=11, total=Decimal("49.75")))
                    sess.add(u)
                    sess.commit()

                with Session(engine) as sess:
                    loaded = sess.scalar(select(User).where(User.email == "alice@example.com"))
                    assert loaded is not None
                    assert loaded.balance == Decimal("100.50")
                    assert loaded.joined == date(2026, 1, 15)
                    assert sorted(o.total for o in loaded.orders) == [
                        Decimal("25.25"),
                        Decimal("49.75"),
                    ]

            def t_upsert_returning() -> None:
                with engine.begin() as conn:
                    stmt = pg_insert(User.__table__).values(
                        id=1,
                        email="alice@example.com",
                        name="Alice Updated",
                        age=31,
                        balance=Decimal("150.00"),
                        joined=date(2026, 1, 15),
                    )
                    stmt = stmt.on_conflict_do_update(
                        index_elements=["id"],
                        set_={"name": stmt.excluded.name, "balance": stmt.excluded.balance},
                    ).returning(
                        User.__table__.c.id, User.__table__.c.name, User.__table__.c.balance
                    )
                    row = conn.execute(stmt).one()
                    assert row == (1, "Alice Updated", Decimal("150.00"))

                    noop = pg_insert(User.__table__).values(
                        id=1,
                        email="dup@example.com",
                        name="Ignored",
                        age=20,
                        balance=Decimal("0.00"),
                        joined=date(2026, 1, 15),
                    )
                    noop = noop.on_conflict_do_nothing(index_elements=["id"])
                    conn.execute(noop)

            def t_nested_savepoint() -> None:
                with Session(engine) as sess:
                    sess.add(
                        User(
                            id=2,
                            email="bob@example.com",
                            name="Bob",
                            age=25,
                            balance=Decimal("10.00"),
                            joined=date(2026, 2, 1),
                        )
                    )
                    sess.flush()
                    sp = sess.begin_nested()
                    sess.add(
                        User(
                            id=3,
                            email="carol@example.com",
                            name="Carol",
                            age=22,
                            balance=Decimal("5.00"),
                            joined=date(2026, 2, 2),
                        )
                    )
                    sess.flush()
                    sp.rollback()
                    sess.commit()
                with Session(engine) as sess:
                    assert sess.get(User, 2) is not None
                    assert sess.get(User, 3) is None

            def t_fk_and_check_violations() -> None:
                got_fk_err = False
                try:
                    with engine.begin() as conn:
                        conn.execute(
                            sa.insert(Order.__table__).values(
                                id=99, user_id=9999, total=Decimal("1.00")
                            )
                        )
                except IntegrityError:
                    got_fk_err = True
                assert got_fk_err, "expected IntegrityError on FK violation"

                got_chk_err = False
                try:
                    with engine.begin() as conn:
                        conn.execute(
                            sa.insert(User.__table__).values(
                                id=99,
                                email="neg@example.com",
                                name="Neg",
                                age=-5,
                                balance=Decimal("0.00"),
                                joined=date(2026, 3, 1),
                            )
                        )
                except IntegrityError:
                    got_chk_err = True
                assert got_chk_err, "expected IntegrityError on CHECK violation"

            def t_cascade_delete_and_pool() -> None:
                with engine.begin() as conn:
                    conn.execute(sa.delete(User.__table__).where(User.__table__.c.id == 1))
                    rem = conn.scalar(sa.select(sa.func.count()).select_from(Order.__table__))
                    assert rem == 0

                def worker(idx: int) -> int:
                    with engine.connect() as conn:
                        val = conn.scalar(select(User.id).where(User.id == 2).limit(1).offset(0))
                        assert val == 2
                        return idx

                with ThreadPoolExecutor(max_workers=4) as pool:
                    out = list(pool.map(worker, range(12)))
                assert len(out) == 12

            def t_reflect_pk() -> None:
                insp = inspect(engine)
                pk = insp.get_pk_constraint("users")
                assert pk["constrained_columns"] == ["id"], f"unexpected pk: {pk}"
                assert pk["name"] == "users_pkey", f"unexpected pk name: {pk}"

            def t_reflect_unique_constraints() -> None:
                insp = inspect(engine)
                uniques = insp.get_unique_constraints("users")
                assert any(u["column_names"] == ["email"] for u in uniques), (
                    f"expected unique constraint on email, got: {uniques}"
                )

            def t_reflect_indexes() -> None:
                with engine.begin() as conn:
                    conn.execute(sa.text("CREATE INDEX ix_orders_user_id ON orders (user_id)"))
                insp = inspect(engine)
                idxs = insp.get_indexes("orders")
                assert any(
                    idx["name"] == "ix_orders_user_id"
                    and idx["column_names"] == ["user_id"]
                    and not idx["unique"]
                    for idx in idxs
                ), f"expected ix_orders_user_id in {idxs}"
                # Unique constraint index on users.email is reflected with duplicates_constraint.
                user_idxs = insp.get_indexes("users")
                assert any(
                    idx["column_names"] == ["email"]
                    and idx["unique"]
                    and idx.get("duplicates_constraint")
                    for idx in user_idxs
                ), f"expected unique constraint index on users.email in {user_idxs}"

            check("create_all", t_create_all)
            check("reflect_schemas_and_tables", t_reflect_schemas_and_tables)
            check("reflect_columns", t_reflect_columns)
            check("reflect_checks_and_fks", t_reflect_checks_and_fks)
            check("reflect_pk_constraint", t_reflect_pk)
            check("reflect_unique_constraints", t_reflect_unique_constraints)
            check("reflect_indexes", t_reflect_indexes)
            check("orm_crud_and_relationships", t_orm_crud_and_relationships)
            check("upsert_returning", t_upsert_returning)
            check("nested_savepoint", t_nested_savepoint)
            check("fk_and_check_violations", t_fk_and_check_violations)
            check("cascade_delete_and_pool", t_cascade_delete_and_pool)
        finally:
            engine.dispose()
    res.duration_s = time.monotonic() - t0
    return res


DRIZZLE_SUITE_JS = r"""
import { createRequire } from "node:module";
const require = createRequire(import.meta.url);
const pg = require(process.env.NODE_MODULES_DIR + "/pg");
const { drizzle } = require(process.env.NODE_MODULES_DIR + "/drizzle-orm/node-postgres");
const { pgTable, bigint, text, numeric, date, json } = require(process.env.NODE_MODULES_DIR + "/drizzle-orm/pg-core");
const { eq, and, ilike, inArray, asc, desc, sql, count, sum } = require(process.env.NODE_MODULES_DIR + "/drizzle-orm");

const users = pgTable("users", {
  id: bigint("id", { mode: "number" }).primaryKey(),
  email: text("email").notNull().unique(),
  name: text("name").notNull(),
  balance: numeric("balance", { precision: 12, scale: 2 }).notNull(),
  joined: date("joined").notNull(),
  meta: json("meta"),
});

const orders = pgTable("orders", {
  id: bigint("id", { mode: "number" }).primaryKey(),
  userId: bigint("user_id", { mode: "number" })
    .notNull()
    .references(() => users.id, { onDelete: "cascade" }),
  total: numeric("total", { precision: 12, scale: 2 }).notNull(),
});

const port = Number(process.env.RIZZDB_PORT);
const pool = new pg.Pool({ host: "127.0.0.1", port, user: "rizzdb", database: "rizzdb", max: 4 });
const db = drizzle(pool);

const results = { passed: 0, skipped: 0, failed: 0, notes: [] };

async function runCase(name, fn) {
  try {
    await fn();
    results.passed += 1;
  } catch (err) {
    results.failed += 1;
    results.notes.push(`${name}: ${err && err.message ? err.message : String(err)}`);
  }
}

await runCase("ddl_schema_setup", async () => {
  await pool.query(`
    CREATE TABLE users (
      id BIGINT PRIMARY KEY,
      email TEXT UNIQUE NOT NULL,
      name TEXT NOT NULL,
      balance NUMERIC(12, 2) NOT NULL,
      joined DATE NOT NULL,
      meta JSON
    );
    CREATE TABLE orders (
      id BIGINT PRIMARY KEY,
      user_id BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
      total NUMERIC(12, 2) NOT NULL
    );
  `);
});

await runCase("insert_values_returning", async () => {
  const inserted = await db.insert(users).values([
    { id: 1, email: "alice@ex.com", name: "Alice", balance: "100.50", joined: "2026-01-10", meta: { tier: "gold" } },
    { id: 2, email: "bob@ex.com", name: "Bob", balance: "50.00", joined: "2026-01-11", meta: { tier: "silver" } },
  ]).returning();
  if (inserted.length !== 2 || inserted[0].balance !== "100.50") {
    throw new Error(`unexpected insert returning: ${JSON.stringify(inserted)}`);
  }
});

await runCase("on_conflict_do_update_and_do_nothing", async () => {
  const upserted = await db.insert(users).values({
    id: 1, email: "alice@ex.com", name: "Alice2", balance: "200.25", joined: "2026-01-10", meta: { tier: "platinum" },
  }).onConflictDoUpdate({
    target: users.id,
    set: { name: sql`excluded.name`, balance: sql`excluded.balance` },
  }).returning();
  if (upserted.length !== 1 || upserted[0].name !== "Alice2" || upserted[0].balance !== "200.25") {
    throw new Error(`unexpected upsert: ${JSON.stringify(upserted)}`);
  }
  await db.insert(users).values({
    id: 1, email: "ignored@ex.com", name: "Ignored", balance: "0.00", joined: "2026-01-10", meta: null,
  }).onConflictDoNothing();
});

await runCase("joins_filters_ilike_inarray_limit_offset_aggregates", async () => {
  await db.insert(orders).values([
    { id: 10, userId: 1, total: "25.00" },
    { id: 11, userId: 1, total: "75.50" },
    { id: 12, userId: 2, total: "10.00" },
  ]);
  const joined = await db
    .select({ userName: users.name, orderTotal: orders.total })
    .from(users)
    .innerJoin(orders, eq(users.id, orders.userId))
    .where(and(ilike(users.name, "alice%"), inArray(orders.id, [10, 11])))
    .orderBy(asc(orders.id))
    .limit(1)
    .offset(1);
  if (joined.length !== 1 || joined[0].orderTotal !== "75.50") {
    throw new Error(`unexpected joined slice: ${JSON.stringify(joined)}`);
  }
  const aggs = await db
    .select({ uid: orders.userId, cnt: count(), tot: sum(orders.total) })
    .from(orders)
    .groupBy(orders.userId)
    .orderBy(desc(orders.userId));
  if (aggs.length !== 2 || Number(aggs[1].cnt) !== 2 || String(aggs[1].tot) !== "100.50") {
    throw new Error(`unexpected aggs: ${JSON.stringify(aggs)}`);
  }
});

await runCase("update_and_delete_returning", async () => {
  const upd = await db.update(orders).set({ total: "30.00" }).where(eq(orders.id, 10)).returning();
  if (upd.length !== 1 || upd[0].total !== "30.00") {
    throw new Error(`unexpected update returning: ${JSON.stringify(upd)}`);
  }
  const del = await db.delete(orders).where(eq(orders.id, 12)).returning();
  if (del.length !== 1 || del[0].id !== 12) {
    throw new Error(`unexpected delete returning: ${JSON.stringify(del)}`);
  }
});

await runCase("nested_savepoint_transactions", async () => {
  await db.transaction(async (tx) => {
    await tx.insert(users).values({
      id: 3, email: "carol@ex.com", name: "Carol", balance: "10.00", joined: "2026-02-01", meta: null,
    });
    try {
      await tx.transaction(async (tx2) => {
        await tx2.insert(users).values({
          id: 4, email: "dave@ex.com", name: "Dave", balance: "5.00", joined: "2026-02-02", meta: null,
        });
        throw new Error("intentional nested rollback");
      });
    } catch (_) {}
  });
  const rows = await db.select({ id: users.id }).from(users).orderBy(asc(users.id));
  const ids = rows.map((r) => r.id);
  if (JSON.stringify(ids) !== "[1,2,3]") {
    throw new Error(`unexpected users after savepoint: ${JSON.stringify(ids)}`);
  }
});

await runCase("fk_violation_and_cascade_delete", async () => {
  let fkCode = null;
  try {
    await db.insert(orders).values({ id: 99, userId: 9999, total: "1.00" });
  } catch (e) {
    fkCode = e.code || (e.cause && e.cause.code);
  }
  if (fkCode !== "23503") {
    throw new Error(`expected SQLSTATE 23503, got ${fkCode}`);
  }
  await db.delete(users).where(eq(users.id, 1));
  const rem = await db.select().from(orders);
  if (rem.length !== 0) {
    throw new Error(`expected 0 orders after cascade delete, got ${rem.length}`);
  }
});

await runCase("pg_catalog_and_information_schema_introspection", async () => {
  const tables = await pool.query(
    "SELECT table_name FROM information_schema.tables WHERE table_schema = 'public' ORDER BY table_name"
  );
  const names = tables.rows.map((r) => r.table_name);
  if (JSON.stringify(names) !== '["orders","users"]') {
    throw new Error(`unexpected tables: ${JSON.stringify(names)}`);
  }
  const fks = await pool.query(
    "SELECT conname, pg_get_constraintdef(oid, true) AS def FROM pg_catalog.pg_constraint WHERE contype = 'f'"
  );
  if (fks.rows.length !== 1 || !fks.rows[0].def.includes("ON DELETE CASCADE")) {
    throw new Error(`unexpected pg_constraint FKs: ${JSON.stringify(fks.rows)}`);
  }
});

await runCase("pg_pool_concurrent_queries", async () => {
  const tasks = Array.from({ length: 12 }, (_, i) =>
    db.select({ id: users.id }).from(users).where(eq(users.id, (i % 2) + 2))
  );
  const all = await Promise.all(tasks);
  if (all.some((rows) => rows.length !== 1)) {
    throw new Error("concurrent pool query returned wrong row count");
  }
});

await pool.end();
console.log(JSON.stringify(results));
"""


def run_drizzle(server_bin: Path, node_modules_dir: Path | None) -> SuiteResult:
    res = SuiteResult(name="drizzle")
    t0 = time.monotonic()
    if shutil.which("node") is None or shutil.which("npm") is None:
        res.skipped = 1
        res.notes.append("skipped: node/npm not installed")
        res.duration_s = time.monotonic() - t0
        return res

    tmp_npm: tempfile.TemporaryDirectory[str] | None = None
    try:
        nm_dir = node_modules_dir
        if nm_dir is None or not (nm_dir / "drizzle-orm").exists():
            tmp_npm = tempfile.TemporaryDirectory(prefix="rizzdb-drizzle-nm-")
            install = subprocess.run(
                [
                    "npm",
                    "--prefix",
                    tmp_npm.name,
                    "install",
                    "--no-audit",
                    "--no-fund",
                    "drizzle-orm",
                    "pg",
                ],
                text=True,
                capture_output=True,
                timeout=120,
                check=False,
            )
            if install.returncode != 0:
                res.failed = 1
                res.notes.append(f"npm install drizzle-orm pg failed: {install.stderr[-500:]}")
                res.duration_s = time.monotonic() - t0
                return res
            nm_dir = Path(tmp_npm.name) / "node_modules"

        with LiveServer(server_bin) as srv, tempfile.TemporaryDirectory(prefix="drizzle-run-") as d:
            script_path = Path(d) / "suite.mjs"
            script_path.write_text(DRIZZLE_SUITE_JS, encoding="utf-8")
            env = dict(os.environ)
            env["RIZZDB_PORT"] = str(srv.port)
            env["NODE_MODULES_DIR"] = str(nm_dir)
            proc = subprocess.run(
                ["node", str(script_path)],
                env=env,
                text=True,
                capture_output=True,
                timeout=60,
                check=False,
            )
            if proc.returncode != 0:
                res.failed = 1
                res.notes.append(f"node failed: {proc.stderr[-600:]}")
            else:
                data = json.loads(proc.stdout.strip().splitlines()[-1])
                res.passed = int(data["passed"])
                res.skipped = int(data["skipped"])
                res.failed = int(data["failed"])
                res.notes.extend(data.get("notes", []))
    finally:
        if tmp_npm is not None:
            tmp_npm.cleanup()
    res.duration_s = time.monotonic() - t0
    return res


SQLX_CARGO_TOML = """[package]
name = "rizzdb-sqlx-compat"
version = "0.1.0"
edition = "2021"

[dependencies]
futures-util = "0.3"
sqlx = { version = "0.8", default-features = false, features = ["runtime-tokio", "postgres"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
"""

SQLX_MAIN_RS = r"""
use futures_util::TryStreamExt as _;
use sqlx::postgres::PgPoolOptions;
use sqlx::{Acquire as _, Row as _};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let port: u16 = std::env::args().nth(1).expect("port").parse()?;
    let url = format!("postgres://rizzdb@127.0.0.1:{port}/rizzdb");
    let pool = PgPoolOptions::new().max_connections(4).connect(&url).await?;

    let mut passed = 0usize;

    // 1. DDL inside explicit transaction (BEGIN; CREATE TABLE ...; COMMIT;)
    {
        let mut tx = pool.begin().await?;
        sqlx::query(
            "CREATE TABLE accounts (
                id BIGINT PRIMARY KEY,
                email TEXT UNIQUE NOT NULL,
                balance BIGINT DEFAULT 0 CHECK (balance >= 0)
            )",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "CREATE TABLE ledger (
                id BIGINT PRIMARY KEY,
                account_id BIGINT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
                delta BIGINT NOT NULL
            )",
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        passed += 1;
    }

    // 2. Prepared INSERT ... ON CONFLICT DO UPDATE ... RETURNING
    {
        let r1 = sqlx::query(
            "INSERT INTO accounts (id, email, balance) VALUES ($1, $2, $3) RETURNING id, balance",
        )
        .bind(1_i64)
        .bind("a@ex.com")
        .bind(100_i64)
        .fetch_one(&pool)
        .await?;
        assert_eq!(r1.get::<i64, _>(0), 1);
        assert_eq!(r1.get::<i64, _>(1), 100);

        let r2 = sqlx::query(
            "INSERT INTO accounts (id, email, balance) VALUES ($1, $2, $3)
             ON CONFLICT (id) DO UPDATE SET balance = accounts.balance + EXCLUDED.balance
             RETURNING id, balance",
        )
        .bind(1_i64)
        .bind("a@ex.com")
        .bind(50_i64)
        .fetch_one(&pool)
        .await?;
        assert_eq!(r2.get::<i64, _>(1), 150);
        passed += 1;
    }

    // 3. Nested SAVEPOINT transaction via sqlx::Acquire::begin()
    {
        let mut tx = pool.begin().await?;
        sqlx::query("INSERT INTO accounts (id, email, balance) VALUES ($1, $2, $3)")
            .bind(2_i64)
            .bind("b@ex.com")
            .bind(20_i64)
            .execute(&mut *tx)
            .await?;
        {
            let mut sp = tx.begin().await?;
            sqlx::query("INSERT INTO accounts (id, email, balance) VALUES ($1, $2, $3)")
                .bind(3_i64)
                .bind("c@ex.com")
                .bind(30_i64)
                .execute(&mut *sp)
                .await?;
            sp.rollback().await?;
        }
        tx.commit().await?;
        let cnt: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM accounts")
            .fetch_one(&pool)
            .await?;
        assert_eq!(cnt, 2);
        passed += 1;
    }

    // 4. FOREIGN KEY violation (SQLSTATE 23503) and CASCADE delete
    {
        let err = sqlx::query("INSERT INTO ledger VALUES ($1, $2, $3)")
            .bind(10_i64)
            .bind(999_i64)
            .bind(5_i64)
            .execute(&pool)
            .await
            .unwrap_err();
        let code = err
            .as_database_error()
            .and_then(|d| d.code())
            .map(|c| c.into_owned());
        assert_eq!(code.as_deref(), Some("23503"));

        sqlx::query("INSERT INTO ledger VALUES ($1, $2, $3)")
            .bind(10_i64)
            .bind(1_i64)
            .bind(25_i64)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM accounts WHERE id = $1")
            .bind(1_i64)
            .execute(&pool)
            .await?;
        let rem: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM ledger")
            .fetch_one(&pool)
            .await?;
        assert_eq!(rem, 0);
        passed += 1;
    }

    // 5. Parameterized LIMIT / OFFSET + streaming fetch() over 2,500 rows
    {
        sqlx::query("CREATE TABLE stream_t (id BIGINT PRIMARY KEY, payload TEXT NOT NULL)")
            .execute(&pool)
            .await?;
        sqlx::query(
            "INSERT INTO stream_t SELECT s, 'row-' || CAST(s AS TEXT) FROM pg_catalog.generate_series(1, 2500) AS s",
        )
        .execute(&pool)
        .await?;
        let mut stream = sqlx::query("SELECT id, payload FROM stream_t ORDER BY id LIMIT $1 OFFSET $2")
            .bind(2000_i64)
            .bind(250_i64)
            .fetch(&pool);
        let mut seen = 0usize;
        let mut first_id = 0_i64;
        while let Some(row) = stream.try_next().await? {
            if seen == 0 {
                first_id = row.get::<i64, _>(0);
            }
            seen += 1;
        }
        assert_eq!(seen, 2000);
        assert_eq!(first_id, 251);
        passed += 1;
    }

    // 6. pg_catalog + information_schema introspection + concurrent pool tasks
    {
        let tables: Vec<String> = sqlx::query_scalar(
            "SELECT table_name FROM information_schema.tables WHERE table_schema = 'public' ORDER BY table_name",
        )
        .fetch_all(&pool)
        .await?;
        assert_eq!(tables, vec!["accounts", "ledger", "stream_t"]);

        let mut handles = Vec::new();
        for i in 0..8_i64 {
            let p = pool.clone();
            handles.push(tokio::spawn(async move {
                let id: i64 = sqlx::query_scalar("SELECT id FROM stream_t WHERE id = $1")
                    .bind(i + 1)
                    .fetch_one(&p)
                    .await
                    .unwrap();
                assert_eq!(id, i + 1);
            }));
        }
        for h in handles {
            h.await?;
        }
        passed += 1;
    }

    println!("SQLX_PASSED={passed}");
    Ok(())
}
"""


def run_sqlx(server_bin: Path) -> SuiteResult:
    res = SuiteResult(name="sqlx")
    t0 = time.monotonic()
    if shutil.which("cargo") is None:
        res.skipped = 1
        res.notes.append("skipped: cargo not installed")
        res.duration_s = time.monotonic() - t0
        return res

    # Keep a persistent target dir inside /tmp so repeated runs are incremental and fast.
    build_dir = Path(tempfile.gettempdir()) / "rizzdb-sqlx-compat-harness"
    src_dir = build_dir / "src"
    src_dir.mkdir(parents=True, exist_ok=True)
    (build_dir / "Cargo.toml").write_text(SQLX_CARGO_TOML, encoding="utf-8")
    (src_dir / "main.rs").write_text(SQLX_MAIN_RS, encoding="utf-8")

    env = dict(os.environ)
    if (
        shutil.which("mold") is not None
        and "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS" not in env
    ):
        env["CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS"] = "-C link-arg=-fuse-ld=mold"
    elif shutil.which("mold") is None and "mold" in env.get(
        "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS", ""
    ):
        env.pop("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS", None)

    build = subprocess.run(
        ["cargo", "build", "--quiet"],
        cwd=str(build_dir),
        env=env,
        text=True,
        capture_output=True,
        timeout=300,
        check=False,
    )
    if build.returncode != 0:
        res.failed = 1
        res.notes.append(f"sqlx harness build failed:\n{build.stderr[-800:]}")
        res.duration_s = time.monotonic() - t0
        return res

    with LiveServer(server_bin) as srv:
        run = subprocess.run(
            [str(build_dir / "target" / "debug" / "rizzdb-sqlx-compat"), str(srv.port)],
            text=True,
            capture_output=True,
            timeout=60,
            check=False,
        )
        if run.returncode != 0:
            res.failed = 1
            res.notes.append(f"sqlx harness failed:\n{run.stderr[-800:]}")
        else:
            m = re.search(r"SQLX_PASSED=(\d+)", run.stdout)
            res.passed = int(m.group(1)) if m else 0
            if res.passed == 0:
                res.failed = 1
                res.notes.append(f"unexpected sqlx output: {run.stdout}")
    res.duration_s = time.monotonic() - t0
    return res


def run_psql(server_bin: Path) -> SuiteResult:
    res = SuiteResult(name="psql")
    t0 = time.monotonic()
    if shutil.which("psql") is None:
        res.skipped = 1
        res.notes.append("skipped: psql not installed")
        res.duration_s = time.monotonic() - t0
        return res

    with LiveServer(server_bin) as srv, tempfile.TemporaryDirectory(prefix="psql-copy-") as tmp:
        tsv = Path(tmp) / "rows.tsv"
        csv = Path(tmp) / "rows.csv"
        tsv.write_text("1\talice@ex.com\t30\t100.50\n2\tbob@ex.com\t25\t50.00\n", encoding="utf-8")
        csv.write_text("id,user_id,total\n10,1,25.25\n11,1,74.75\n", encoding="utf-8")

        script = f"""
CREATE TABLE users (
    id BIGINT PRIMARY KEY,
    email TEXT UNIQUE NOT NULL,
    age BIGINT DEFAULT 18 CHECK (age >= 0),
    balance NUMERIC(12, 2) DEFAULT 0.00
);
CREATE INDEX idx_users_age ON users (age);
CREATE TABLE orders (
    id BIGINT PRIMARY KEY,
    user_id BIGINT REFERENCES users(id) ON DELETE CASCADE,
    total NUMERIC(12, 2) NOT NULL
);
\\dt
\\dn
\\di
\\d users
\\d orders
\\copy users FROM '{tsv}'
\\copy orders FROM '{csv}' WITH (FORMAT csv, HEADER true)
BEGIN;
INSERT INTO users (id, email) VALUES (3, 'carol@ex.com');
SAVEPOINT sp1;
INSERT INTO users (id, email) VALUES (4, 'dave@ex.com');
ROLLBACK TO SAVEPOINT sp1;
COMMIT;
SELECT id, age FROM users ORDER BY id;
SELECT id FROM users WHERE id <= 2 UNION VALUES (99) ORDER BY 1;
SELECT COUNT(*) FROM pg_catalog.generate_series(1, 10) AS g;
SELECT table_name FROM information_schema.tables WHERE table_schema = 'public' ORDER BY table_name;
"""
        proc = subprocess.run(
            [
                "psql",
                "-h",
                "127.0.0.1",
                "-p",
                str(srv.port),
                "-U",
                "rizzdb",
                "-d",
                "rizzdb",
                "-v",
                "ON_ERROR_STOP=1",
            ],
            input=script,
            text=True,
            capture_output=True,
            timeout=60,
            check=False,
        )
        checks = [
            ("exit_zero_no_stderr", proc.returncode == 0 and proc.stderr == ""),
            ("dt_tables", "public | users" in proc.stdout and "public | orders" in proc.stdout),
            ("dn_schemas", "public | rizzdb" in proc.stdout),
            ("di_indexes", "idx_users_age" in proc.stdout and "users_email_key" in proc.stdout),
            (
                "d_check_and_refby",
                "CHECK (age >= 0)" in proc.stdout and "Referenced by:" in proc.stdout,
            ),
            (
                "d_fk_constraint",
                "FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE" in proc.stdout,
            ),
            ("copy_tsv_and_csv", "COPY 2" in proc.stdout),
            (
                "savepoint_and_default",
                "3 |  18" in proc.stdout and "dave@ex.com" not in proc.stdout,
            ),
            ("union_values_and_generate_series", "99" in proc.stdout and "10" in proc.stdout),
        ]
        for label, ok in checks:
            if ok:
                res.passed += 1
            else:
                res.failed += 1
                res.notes.append(f"{label} failed (rc={proc.returncode}, stderr={proc.stderr!r})")
    res.duration_s = time.monotonic() - t0
    return res


def run_psycopg(server_bin: Path) -> SuiteResult:
    res = SuiteResult(name="psycopg")
    t0 = time.monotonic()
    try:
        from concurrent.futures import ThreadPoolExecutor
        from datetime import date, datetime
        from decimal import Decimal

        import psycopg
        from psycopg.types import TypeInfo
        from psycopg_pool import ConnectionPool
    except ImportError as exc:
        res.skipped = 1
        res.notes.append(f"skipped: missing dependency ({exc})")
        res.duration_s = time.monotonic() - t0
        return res

    with LiveServer(server_bin) as srv:
        dsn = f"postgresql://rizzdb@127.0.0.1:{srv.port}/rizzdb"
        pool = ConnectionPool(dsn, min_size=2, max_size=6, open=True)
        try:

            def check(label: str, fn: object) -> None:
                assert callable(fn)
                try:
                    fn()
                    res.passed += 1
                except Exception as exc:  # noqa: BLE001
                    res.failed += 1
                    res.notes.append(f"{label}: {exc}")

            def t_typeinfo_and_ddl() -> None:
                with pool.connection() as conn:
                    info = TypeInfo.fetch(conn, "int8")
                    assert info is not None and info.oid == 20
                    assert TypeInfo.fetch(conn, "hstore") is None
                    conn.execute(
                        "CREATE TABLE items ("
                        "id BIGINT PRIMARY KEY, "
                        "name TEXT NOT NULL, "
                        "price NUMERIC(10, 2) NOT NULL, "
                        "day DATE NOT NULL, "
                        "ts TIMESTAMP NOT NULL)"
                    )
                    conn.commit()

            def t_copy_text_and_csv() -> None:
                with pool.connection() as conn:
                    with conn.cursor().copy("COPY items FROM STDIN") as copy:
                        copy.write_row((1, "alpha", "12.34", "2026-01-01", "2026-01-01 10:00:00"))
                        copy.write_row((2, "beta", "56.78", "2026-01-02", "2026-01-02 11:00:00"))
                    with conn.cursor().copy("COPY items FROM STDIN WITH (FORMAT csv)") as copy:
                        copy.write("3,gamma,99.95,2026-01-03,2026-01-03 12:00:00\n")
                    conn.commit()
                    rows = conn.execute(
                        "SELECT id, price, day, ts FROM items ORDER BY id"
                    ).fetchall()
                    assert len(rows) == 3
                    assert rows[0] == (
                        1,
                        Decimal("12.34"),
                        date(2026, 1, 1),
                        datetime(2026, 1, 1, 10, 0, 0),  # noqa: DTZ001
                    )
                    assert rows[2][1] == Decimal("99.95")

            def t_prepared_limit_offset_and_savepoint() -> None:
                with pool.connection() as conn:
                    rows = conn.execute(
                        "SELECT id FROM items ORDER BY id LIMIT %s OFFSET %s",
                        (2, 1),
                        prepare=True,
                    ).fetchall()
                    assert rows == [(2,), (3,)]
                    with conn.transaction():
                        conn.execute(
                            "INSERT INTO items VALUES (%s, %s, %s, %s, %s)",
                            (
                                4,
                                "delta",
                                Decimal("1.00"),
                                date(2026, 1, 4),
                                datetime(2026, 1, 4, 0, 0),  # noqa: DTZ001
                            ),
                        )
                        try:
                            with conn.transaction():
                                conn.execute(
                                    "INSERT INTO items VALUES (%s, %s, %s, %s, %s)",
                                    (
                                        5,
                                        "eps",
                                        Decimal("2.00"),
                                        date(2026, 1, 5),
                                        datetime(2026, 1, 5, 0, 0),  # noqa: DTZ001
                                    ),
                                )
                                raise RuntimeError("rollback inner")
                        except RuntimeError:
                            pass
                    ids = [
                        r[0] for r in conn.execute("SELECT id FROM items ORDER BY id").fetchall()
                    ]
                    assert ids == [1, 2, 3, 4]

            def t_pool_concurrency() -> None:
                def worker(i: int) -> int:
                    with pool.connection() as conn:
                        row = conn.execute(
                            "SELECT id FROM items WHERE id = %s", ((i % 4) + 1,)
                        ).fetchone()
                        assert row is not None and row[0] == (i % 4) + 1
                        return i

                with ThreadPoolExecutor(max_workers=6) as ex:
                    assert len(list(ex.map(worker, range(24)))) == 24

            def t_catalog_introspection() -> None:
                with pool.connection() as conn:
                    cols = conn.execute(
                        "SELECT column_name, data_type FROM information_schema.columns "
                        "WHERE table_name = 'items' ORDER BY ordinal_position"
                    ).fetchall()
                    assert [c[0] for c in cols] == ["id", "name", "price", "day", "ts"]
                    assert psycopg.__version__

            check("typeinfo_and_ddl", t_typeinfo_and_ddl)
            check("copy_text_and_csv", t_copy_text_and_csv)
            check("prepared_limit_offset_and_savepoint", t_prepared_limit_offset_and_savepoint)
            check("pool_concurrency", t_pool_concurrency)
            check("catalog_introspection", t_catalog_introspection)
        finally:
            pool.close()
    res.duration_s = time.monotonic() - t0
    return res


def run_alembic(server_bin: Path) -> SuiteResult:
    """Run the frozen Alembic held-out migration workflow (`tests/held_out/alembic/`)."""
    res = SuiteResult(name="alembic")
    t0 = time.monotonic()
    try:
        import alembic
        import psycopg  # noqa: F401
        import sqlalchemy as sa
        from alembic import command
        from alembic.autogenerate import compare_metadata
        from alembic.config import Config
        from alembic.migration import MigrationContext
    except ImportError as exc:
        res.skipped = 1
        res.notes.append(f"skipped: missing dependency ({exc})")
        res.duration_s = time.monotonic() - t0
        return res

    fixture_dir = ROOT / "tests" / "held_out" / "alembic"
    if not fixture_dir.is_dir():
        res.failed = 1
        res.notes.append(f"missing held-out Alembic fixture directory: {fixture_dir}")
        res.duration_s = time.monotonic() - t0
        return res

    with (
        LiveServer(server_bin) as srv,
        tempfile.TemporaryDirectory(prefix="alembic-heldout-") as td,
    ):
        work_dir = Path(td) / "alembic"
        shutil.copytree(fixture_dir, work_dir)
        db_url = f"postgresql+psycopg://rizzdb@127.0.0.1:{srv.port}/rizzdb"
        old_url = os.environ.get("ALEMBIC_DB_URL")
        os.environ["ALEMBIC_DB_URL"] = db_url
        sys.path.insert(0, str(work_dir))
        engine = sa.create_engine(db_url)
        try:
            cfg = Config(str(work_dir / "alembic.ini"))
            cfg.set_main_option("script_location", str(work_dir))
            cfg.set_main_option("sqlalchemy.url", db_url)

            def check(name: str, fn) -> None:
                try:
                    fn()
                    res.passed += 1
                except (
                    AssertionError,
                    OSError,
                    RuntimeError,
                    ValueError,
                    sa.exc.SQLAlchemyError,
                    alembic.util.CommandError,
                ) as exc:
                    res.failed += 1
                    res.notes.append(f"{name}: {type(exc).__name__}: {exc}")

            # 1. Apply frozen revisions 0001_initial -> 0002_alter_and_indexes.
            def test_upgrade_initial() -> None:
                command.upgrade(cfg, "head")
                insp = sa.inspect(engine)
                tables = set(insp.get_table_names())
                assert {"tenants", "members", "alembic_version"} <= tables, tables
                assert insp.get_table_comment("tenants")["text"] == (
                    "Multi-tenant organization registry"
                )
                idx_names = {i["name"] for i in insp.get_indexes("members")}
                assert "uq_members_active_email" in idx_names, idx_names
                t_idx_names = {i["name"] for i in insp.get_indexes("tenants")}
                assert "ix_tenants_lower_slug" in t_idx_names, t_idx_names
                fks = {fk["name"]: fk for fk in insp.get_foreign_keys("members")}
                assert fks["fk_members_backup"]["options"].get("ondelete") == "SET DEFAULT", fks

            check("upgrade_0001_0002_and_reflect", test_upgrade_initial)

            # 2. Exercise live constraints (ENUM, partial unique index, FK ON DELETE SET DEFAULT).
            def test_live_schema_behavior() -> None:
                with engine.begin() as conn:
                    conn.execute(
                        sa.text(
                            "INSERT INTO tenants (id, slug, status, settings, created_at) VALUES "
                            "(0, 'system', 'active', CAST(:s0 AS jsonb), TIMESTAMPTZ '2026-01-01 00:00:00+00'), "
                            "(1, 'acme', 'active', CAST(:s1 AS jsonb), TIMESTAMPTZ '2026-01-02 00:00:00+00'), "
                            "(2, 'backup-co', 'draft', CAST(:s2 AS jsonb), TIMESTAMPTZ '2026-01-03 00:00:00+00')"
                        ),
                        {
                            "s0": '{"system":true}',
                            "s1": '{"tier":"pro"}',
                            "s2": "{}",
                        },
                    )
                    conn.execute(
                        sa.text(
                            "INSERT INTO members (id, tenant_id, email, role, deleted_at, backup_tenant_id) VALUES "
                            "(10, 1, 'Alice@Acme.io', 'owner', NULL, 2), "
                            "(11, 1, 'alice@acme.io', 'member', TIMESTAMPTZ '2026-02-01 00:00:00+00', 0)"
                        )
                    )
                # Duplicate active email (case-insensitive) must violate partial unique index.
                saw_dup = False
                try:
                    with engine.begin() as conn:
                        conn.execute(
                            sa.text(
                                "INSERT INTO members (id, tenant_id, email, role, backup_tenant_id) "
                                "VALUES (12, 1, 'ALICE@ACME.IO', 'viewer', 0)"
                            )
                        )
                except sa.exc.IntegrityError:
                    saw_dup = True
                assert saw_dup, (
                    "partial unique index uq_members_active_email did not reject duplicate"
                )
                # Deleting tenant 2 must trigger ON DELETE SET DEFAULT -> backup_tenant_id = 0.
                with engine.begin() as conn:
                    conn.execute(sa.text("DELETE FROM tenants WHERE id = 2"))
                    got = conn.execute(
                        sa.text("SELECT backup_tenant_id FROM members WHERE id = 10")
                    ).scalar_one()
                    assert got == 0, f"expected backup_tenant_id=0, got {got}"

            check("live_constraints_partial_index_and_set_default", test_live_schema_behavior)

            # 3. Autogenerate diff against frozen models.py (adds members.bio + audit_logs table).
            def test_autogenerate_and_apply() -> None:
                before = {p.name for p in (work_dir / "versions").glob("*.py")}
                command.revision(cfg, message="add_bio_and_audit_logs", autogenerate=True)
                after = {p.name for p in (work_dir / "versions").glob("*.py")}
                created = sorted(after - before)
                assert len(created) == 1, f"expected 1 autogenerated revision, got {created}"
                rev_text = (work_dir / "versions" / created[0]).read_text(encoding="utf-8")
                assert "add_column('members'" in rev_text and "'bio'" in rev_text, rev_text
                assert "create_table('audit_logs'" in rev_text, rev_text
                command.upgrade(cfg, "head")
                insp = sa.inspect(engine)
                assert "audit_logs" in insp.get_table_names()
                cols = {c["name"] for c in insp.get_columns("members")}
                assert "bio" in cols, cols

            check("autogenerate_revision_and_upgrade_head", test_autogenerate_and_apply)

            # 4. Second autogenerate compare_metadata must report ZERO pending diffs.
            def test_autogenerate_idempotent_zero_diffs() -> None:
                import importlib

                models_mod = importlib.import_module("models")
                with engine.connect() as conn:
                    mc = MigrationContext.configure(
                        conn,
                        opts={"compare_type": False, "compare_server_default": False},
                    )
                    diffs = compare_metadata(mc, models_mod.metadata)
                    assert diffs == [], f"expected zero pending diffs, got: {diffs}"

            check("autogenerate_second_pass_zero_diffs", test_autogenerate_idempotent_zero_diffs)

            # 5. Downgrade -1 preserves existing data, then upgrade -> downgrade base -> upgrade head.
            def test_downgrade_upgrade_roundtrip() -> None:
                with engine.begin() as conn:
                    conn.execute(
                        sa.text(
                            "INSERT INTO audit_logs (id, tenant_id, action, payload, created_at) "
                            "VALUES (1, 1, 'login', CAST(:payload AS jsonb), TIMESTAMPTZ '2026-03-01 00:00:00+00')"
                        ),
                        {"payload": '{"ok":true}'},
                    )
                command.downgrade(cfg, "-1")
                insp = sa.inspect(engine)
                assert "audit_logs" not in insp.get_table_names()
                with engine.connect() as conn:
                    cnt = conn.execute(sa.text("SELECT COUNT(*) FROM members")).scalar_one()
                    assert cnt == 2, f"expected 2 members preserved after downgrade -1, got {cnt}"
                command.upgrade(cfg, "head")
                assert "audit_logs" in sa.inspect(engine).get_table_names()
                command.downgrade(cfg, "base")
                remaining = set(sa.inspect(engine).get_table_names())
                assert "tenants" not in remaining and "members" not in remaining, remaining
                command.upgrade(cfg, "head")
                assert {"tenants", "members", "audit_logs"} <= set(
                    sa.inspect(engine).get_table_names()
                )

            check("downgrade_and_full_lifecycle_roundtrip", test_downgrade_upgrade_roundtrip)
            res.notes.append(f"alembic {alembic.__version__}")
        finally:
            engine.dispose()
            if str(work_dir) in sys.path:
                sys.path.remove(str(work_dir))
            sys.modules.pop("models", None)
            if old_url is None:
                os.environ.pop("ALEMBIC_DB_URL", None)
            else:
                os.environ["ALEMBIC_DB_URL"] = old_url

    res.duration_s = time.monotonic() - t0
    return res


def run_pgx(server_bin: Path) -> SuiteResult:
    """Run the frozen Go `pgx/v5` held-out driver suite (`tests/held_out/pgx/`)."""
    res = SuiteResult(name="pgx")
    t0 = time.monotonic()
    if shutil.which("go") is None:
        res.skipped = 1
        res.notes.append("skipped: go toolchain not installed")
        res.duration_s = time.monotonic() - t0
        return res

    pgx_dir = ROOT / "tests" / "held_out" / "pgx"
    if not (pgx_dir / "go.mod").is_file():
        res.failed = 1
        res.notes.append(f"missing held-out pgx module: {pgx_dir}")
        res.duration_s = time.monotonic() - t0
        return res

    with tempfile.TemporaryDirectory(prefix="pgx-heldout-bin-") as td:
        bin_path = Path(td) / "pgx-compat"
        build = subprocess.run(
            ["go", "build", "-o", str(bin_path), "."],
            cwd=str(pgx_dir),
            text=True,
            capture_output=True,
            timeout=240,
            check=False,
        )
        if build.returncode != 0:
            res.failed = 1
            res.notes.append(f"pgx build failed:\n{build.stderr[-800:]}")
            res.duration_s = time.monotonic() - t0
            return res

        with LiveServer(server_bin) as srv:
            dsn = f"postgres://rizzdb@127.0.0.1:{srv.port}/rizzdb?sslmode=disable"
            run = subprocess.run(
                [str(bin_path), dsn],
                text=True,
                capture_output=True,
                timeout=90,
                check=False,
            )
            if run.returncode != 0:
                res.failed = 1
                res.notes.append(f"pgx suite failed:\n{run.stderr[-800:]}")
            else:
                m = re.search(r"PGX_PASSED=(\d+)", run.stdout)
                res.passed = int(m.group(1)) if m else 0
                if res.passed == 0:
                    res.failed = 1
                    res.notes.append(f"unexpected pgx output: {run.stdout}")

    res.duration_s = time.monotonic() - t0
    return res


def _generate_test_certs(cert_dir: Path) -> tuple[Path, Path, Path]:
    ca_key, ca_cert = cert_dir / "ca.key", cert_dir / "ca.crt"
    srv_key, srv_csr, srv_cert = (
        cert_dir / "server.key",
        cert_dir / "server.csr",
        cert_dir / "server.crt",
    )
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


def run_tls_auth_metrics(server_bin: Path) -> SuiteResult:
    """Verify --require-tls, sslmode=verify-full, password auth, poolers, BACKUP TO, and /metrics."""
    res = SuiteResult(name="tls-auth-metrics")
    t0 = time.monotonic()
    if shutil.which("openssl") is None:
        res.skipped = 1
        res.notes.append("skipped: openssl not found on PATH")
        res.duration_s = time.monotonic() - t0
        return res
    try:
        import psycopg
        from psycopg_pool import ConnectionPool
    except ImportError as exc:
        res.skipped = 1
        res.notes.append(f"skipped: missing dependency ({exc})")
        res.duration_s = time.monotonic() - t0
        return res

    with tempfile.TemporaryDirectory(prefix="rizzdb-tls-e2e-") as td:
        root = Path(td)
        cert_dir, backup_dir = root / "certs", root / "backup"
        cert_dir.mkdir()
        backup_dir.mkdir()
        ca_cert, srv_cert, srv_key = _generate_test_certs(cert_dir)
        metrics_port = free_port()
        extra = (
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
        )
        try:
            with LiveServer(
                server_bin, extra_args=extra, env={"RIZZDB_PASSWORD": "secret-password"}
            ) as srv:
                wait_port("127.0.0.1", metrics_port, label="metrics")
                # 1. Plaintext rejected under --require-tls.
                try:
                    with psycopg.connect(
                        host="127.0.0.1",
                        port=srv.port,
                        user="rizz",
                        password="secret-password",
                        dbname="rizzdb",
                        sslmode="disable",
                    ):
                        raise AssertionError("plaintext connection should have been rejected")
                except psycopg.OperationalError as exc:
                    assert "TLS" in str(exc) or "required" in str(exc), f"unexpected error: {exc}"
                res.passed += 1

                # 2. Wrong password rejected over TLS verify-full.
                try:
                    with psycopg.connect(
                        host="localhost",
                        port=srv.port,
                        user="rizz",
                        password="wrong-password",
                        dbname="rizzdb",
                        sslmode="verify-full",
                        sslrootcert=str(ca_cert),
                    ):
                        raise AssertionError("wrong password should have been rejected")
                except psycopg.OperationalError as exc:
                    assert "password authentication failed" in str(exc), f"unexpected error: {exc}"
                res.passed += 1

                # 3. Valid TLS verify-full: prepared binary/text, IF NOT EXISTS, BACKUP TO, rollback recovery.
                conninfo = (
                    f"host=localhost port={srv.port} user=rizz password=secret-password dbname=rizzdb "
                    f"sslmode=verify-full sslrootcert={ca_cert} application_name=pool-e2e"
                )
                with psycopg.connect(conninfo, autocommit=True) as conn:
                    with conn.cursor() as cur:
                        ddl = (
                            "CREATE TABLE IF NOT EXISTS order_lines ("
                            "id INT PRIMARY KEY, cat TEXT NOT NULL, qty INT NOT NULL, "
                            "unit_price INT NOT NULL, discount FLOAT, paid BOOL NOT NULL)"
                        )
                        cur.execute(ddl)
                        cur.execute(ddl)
                        cur.execute("CREATE INDEX IF NOT EXISTS idx_ol_cat ON order_lines (cat)")
                        cur.execute("CREATE INDEX IF NOT EXISTS idx_ol_cat ON order_lines (cat)")
                        for row in (
                            (1, "books", 2, 500, 0.1, True),
                            (2, "books", 3, 200, None, True),
                            (3, "games", 1, 1200, 0.25, False),
                        ):
                            cur.execute(
                                "INSERT INTO order_lines VALUES (%s,%s,%s,%s,%s,%s)",
                                row,
                                prepare=True,
                            )
                        cur.execute(
                            "SELECT id, cat, discount, paid FROM order_lines WHERE id = %s",
                            (2,),
                            prepare=True,
                            binary=True,
                        )
                        assert cur.fetchone() == (2, "books", None, True)
                        cur.execute(f"BACKUP TO '{backup_dir}'")
                        report = cur.fetchone()
                        assert report is not None and len(report) == 4 and report[3] > 0
                    conn.autocommit = False
                    with conn.cursor() as cur:
                        try:
                            cur.execute("SELECT * FROM does_not_exist")
                            raise AssertionError("expected error on missing table")
                        except psycopg.Error:
                            conn.rollback()
                        cur.execute("SELECT COUNT(*) FROM order_lines")
                        assert cur.fetchone() == (3,)
                    conn.commit()
                res.passed += 1

                # 4. ConnectionPool reset (DISCARD ALL), RESET ALL, DEALLOCATE ALL, LISTEN 0A000, streaming.
                with ConnectionPool(
                    conninfo=conninfo,
                    min_size=2,
                    max_size=4,
                    reset=lambda c: c.execute("DISCARD ALL"),
                    kwargs={"autocommit": True},
                ) as pool:
                    with pool.connection() as conn:
                        assert conn.execute("SHOW application_name").fetchone() == ("pool-e2e",)
                        conn.execute("SET application_name = 'worker-a'")
                        conn.execute("RESET ALL")
                        assert conn.execute("SHOW application_name").fetchone() == ("pool-e2e",)
                        conn.execute("SET application_name = 'dirty'")
                        conn.execute("DEALLOCATE ALL")
                        for sql in ("LISTEN ch", "UNLISTEN *"):
                            try:
                                conn.execute(sql)
                                raise AssertionError(f"{sql} should fail with 0A000")
                            except psycopg.errors.FeatureNotSupported:
                                pass
                        conn.execute(
                            "CREATE TABLE stream_t (id INT PRIMARY KEY, payload TEXT NOT NULL)"
                        )
                        payload = "x" * 256
                        vals = ",".join(f"({i}, '{payload}')" for i in range(1, 1501))
                        conn.execute(f"INSERT INTO stream_t VALUES {vals}")
                    with pool.connection() as conn:
                        assert conn.execute("SHOW application_name").fetchone() == ("pool-e2e",)
                        assert (
                            sum(1 for _ in conn.execute("SELECT id, payload FROM stream_t")) == 1500
                        )
                res.passed += 1

                # 5. Prometheus /metrics reports expected counters including 2 auth failures.
                with urllib.request.urlopen(f"http://127.0.0.1:{metrics_port}/metrics") as resp:
                    assert resp.status == 200
                    body = resp.read().decode("utf-8")
                    for metric in (
                        "rizzdb_wal_appended_bytes_total",
                        "rizzdb_wal_retained_bytes",
                        "rizzdb_gc_passes_total",
                        "rizzdb_server_queries_total",
                        "rizzdb_server_auth_failures_total 2",
                    ):
                        assert metric in body, f"missing metric: {metric}"
                res.passed += 1
        except Exception as exc:  # noqa: BLE001
            res.failed += 1
            res.notes.append(f"tls-auth-metrics failed: {exc}")
    res.duration_s = time.monotonic() - t0
    return res


TOKIO_PG_CARGO_TOML = """\
[package]
name = "rizzdb-tokio-pg-e2e"
version = "0.1.0"
edition = "2021"

[dependencies]
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
tokio-postgres = "0.7"
"""

TOKIO_PG_MAIN_RS = r"""
use tokio_postgres::NoTls;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let port: u16 = std::env::args().nth(1).expect("port arg").parse()?;
    let conn_str = format!("host=127.0.0.1 port={port} user=rizz password=secret-password dbname=rizzdb");
    let (mut client, connection) = tokio_postgres::connect(&conn_str, NoTls).await?;
    tokio::spawn(async move {
        if let Err(e) = connection.await {
            eprintln!("tokio-postgres connection error: {e}");
        }
    });
    client.batch_execute(
        "CREATE TABLE IF NOT EXISTS rust_items (\
            id INT PRIMARY KEY, name TEXT NOT NULL, qty INT NOT NULL, \
            price INT NOT NULL, rating FLOAT, active BOOL NOT NULL)"
    ).await?;
    let ins = client.prepare("INSERT INTO rust_items VALUES ($1, $2, $3, $4, $5, $6)").await?;
    client.execute(&ins, &[&1_i32, &"keyboard", &2_i32, &8000_i32, &Some(4.8_f64), &true]).await?;
    client.execute(&ins, &[&2_i32, &"mouse", &3_i32, &2500_i32, &None::<f64>, &false]).await?;
    let sel = client.prepare("SELECT id, name, rating, active FROM rust_items WHERE id = $1").await?;
    let row = client.query_one(&sel, &[&1_i32]).await?;
    assert_eq!((row.get::<_, i32>(0), row.get::<_, String>(1), row.get::<_, Option<f64>>(2), row.get::<_, bool>(3)),
               (1, "keyboard".to_string(), Some(4.8), true));
    let row2 = client.query_one(&sel, &[&2_i32]).await?;
    assert_eq!((row2.get::<_, Option<f64>>(2), row2.get::<_, bool>(3)), (None, false));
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
    let agg_row = client.query_one("SELECT SUM(qty * price) FROM rust_items", &[]).await?;
    assert_eq!(agg_row.get::<_, i64>(0), 2 * 8000 + 3 * 2500);
    println!("TOKIO_PG_PASSED=5");
    Ok(())
}
"""


def run_tokio_postgres(server_bin: Path) -> SuiteResult:
    """Verify Rust `tokio-postgres` against `--password-file` auth, binary Extended Query, and txns."""
    res = SuiteResult(name="tokio-postgres")
    t0 = time.monotonic()
    if shutil.which("cargo") is None:
        res.skipped = 1
        res.notes.append("skipped: cargo not found on PATH")
        res.duration_s = time.monotonic() - t0
        return res

    with tempfile.TemporaryDirectory(prefix="rizzdb-tokio-pg-") as td:
        root = Path(td)
        pw_file = root / "server.pw"
        pw_file.write_text("secret-password\n", encoding="utf-8")
        proj = root / "harness"
        (proj / "src").mkdir(parents=True)
        (proj / "Cargo.toml").write_text(TOKIO_PG_CARGO_TOML, encoding="utf-8")
        (proj / "src" / "main.rs").write_text(TOKIO_PG_MAIN_RS, encoding="utf-8")
        env = os.environ.copy()
        env.pop("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS", None)
        with LiveServer(
            server_bin, extra_args=("--user", "rizz", "--password-file", str(pw_file))
        ) as srv:
            run = subprocess.run(
                ["cargo", "run", "--quiet", "--", str(srv.port)],
                cwd=proj,
                env=env,
                capture_output=True,
                text=True,
                timeout=240,
                check=False,
            )
            if run.returncode != 0:
                res.failed = 1
                res.notes.append(f"tokio-postgres failed:\n{run.stderr[-800:]}")
            else:
                m = re.search(r"TOKIO_PG_PASSED=(\d+)", run.stdout)
                res.passed = int(m.group(1)) if m else 0
                if res.passed == 0:
                    res.failed = 1
                    res.notes.append(f"unexpected tokio-postgres output: {run.stdout}")
    res.duration_s = time.monotonic() - t0
    return res


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--server-bin",
        type=Path,
        default=None,
        help="Path to an existing rizzdb-server binary (skips cargo build)",
    )
    parser.add_argument(
        "--no-build",
        action="store_true",
        help="Reuse an existing target/{debug,release}/rizzdb-server without running cargo build",
    )
    parser.add_argument(
        "--only",
        type=str,
        default="",
        help=f"Comma-separated subset of suites to run ({','.join(ALL_SUITES)})",
    )
    parser.add_argument(
        "--node-modules",
        type=Path,
        default=None,
        help="Optional pre-installed node_modules directory containing drizzle-orm and pg",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="Emit machine-readable JSON summary to stdout",
    )
    parser.add_argument(
        "--require-all",
        action="store_true",
        help="Fail if any selected suite is skipped due to missing dependencies (passed == 0)",
    )
    args = parser.parse_args()

    if args.server_bin is None:
        if args.no_build:
            args.server_bin = default_server_bin()
        else:
            built = build_debug_server(caller="verify-orm-compat")
            if built is None:
                return 2
            args.server_bin = built

    if not args.server_bin.exists():
        print(
            f"error: server binary not found at {args.server_bin} "
            "(build with: cargo build -p rizzdb-server --bin rizzdb-server)",
            file=sys.stderr,
        )
        return 2

    selected = (
        [s.strip() for s in args.only.split(",") if s.strip()] if args.only else list(ALL_SUITES)
    )
    unknown = [s for s in selected if s not in ALL_SUITES]
    if unknown:
        print(f"error: unknown suites {unknown}; choose from {list(ALL_SUITES)}", file=sys.stderr)
        return 2

    results: list[SuiteResult] = []
    for suite in selected:
        if suite == "sqlalchemy-upstream":
            results.append(run_sqlalchemy_upstream(args.server_bin))
        elif suite == "sqlalchemy-orm":
            results.append(run_sqlalchemy_orm(args.server_bin))
        elif suite == "alembic":
            results.append(run_alembic(args.server_bin))
        elif suite == "drizzle":
            results.append(run_drizzle(args.server_bin, args.node_modules))
        elif suite == "sqlx":
            results.append(run_sqlx(args.server_bin))
        elif suite == "tokio-postgres":
            results.append(run_tokio_postgres(args.server_bin))
        elif suite == "pgx":
            results.append(run_pgx(args.server_bin))
        elif suite == "psql":
            results.append(run_psql(args.server_bin))
        elif suite == "psycopg":
            results.append(run_psycopg(args.server_bin))
        elif suite == "tls-auth-metrics":
            results.append(run_tls_auth_metrics(args.server_bin))

    if args.require_all:
        for r in results:
            if r.passed == 0 and r.skipped > 0 and r.failed == 0:
                r.failed += 1
                r.notes.append("failed: --require-all forbids dependency-skipped suites")

    total_pass = sum(r.passed for r in results)
    total_skip = sum(r.skipped for r in results)
    total_fail = sum(r.failed for r in results)

    if args.json:
        print(
            json.dumps(
                {
                    "server_bin": str(args.server_bin),
                    "suites": [asdict(r) for r in results],
                    "totals": {"passed": total_pass, "skipped": total_skip, "failed": total_fail},
                },
                indent=2,
            )
        )
    else:
        print(f"RizzDB ORM & PostgreSQL Compatibility Report ({args.server_bin})")
        print(f"{'Suite':<22} {'Passed':>7} {'Skipped':>8} {'Failed':>7} {'Time(s)':>8}")
        print("-" * 56)
        for r in results:
            print(f"{r.name:<22} {r.passed:>7} {r.skipped:>8} {r.failed:>7} {r.duration_s:>8.2f}")
            for note in r.notes:
                print(f"  note: {note}")
        print("-" * 56)
        print(f"{'TOTAL':<22} {total_pass:>7} {total_skip:>8} {total_fail:>7}")

    return 0 if total_fail == 0 else 1


if __name__ == "__main__":
    raise SystemExit(main())
