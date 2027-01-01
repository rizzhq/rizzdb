#!/usr/bin/env python3
"""Repeatable 12-category PostgreSQL Compatibility Index (PCI) scorecard & skip-manifest auditor.

Evaluates RizzDB against the 12-category PostgreSQL Compatibility Index methodology, audits every
machine-checked `@skip[non-goal:* | planned:<feature>]` tag across `tests/pg_regress/*.sql` and
`tests/pg_isolation/*.spec`, and outputs a reproducible summary table (text, `--markdown`, or
`--json`).
"""

from __future__ import annotations

import argparse
import json
import sys
from collections import Counter
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[1]
if str(Path(__file__).resolve().parent) not in sys.path:
    sys.path.insert(0, str(Path(__file__).resolve().parent))
import pg_isolation_runner
import pg_regress_runner

SCORE_MAP = {"full": 1.0, "partial": 0.5, "unsupported": 0.0}


@dataclass(frozen=True)
class PciItem:
    name: str
    status: str  # "full" | "partial" | "unsupported"
    evidence: str


@dataclass(frozen=True)
class PciCategory:
    code: str
    title: str
    items: tuple[PciItem, ...]

    def score_pct(self) -> float:
        if not self.items:
            return 0.0
        total = sum(SCORE_MAP[it.status] for it in self.items)
        return round(100.0 * total / len(self.items), 1)

    def counts(self) -> dict[str, int]:
        c = Counter(it.status for it in self.items)
        return {
            "full": c.get("full", 0),
            "partial": c.get("partial", 0),
            "unsupported": c.get("unsupported", 0),
        }


PCI_RUBRIC: tuple[PciCategory, ...] = (
    PciCategory(
        "C1",
        "Data Types & Domains",
        (
            PciItem(
                "Integers (INT2/INT4/INT8/BIGINT), FLOAT8, BOOL (PG input literals)",
                "full",
                "tests/pg_regress/int8.sql, float8.sql, boolean.sql",
            ),
            PciItem(
                "Exact NUMERIC/DECIMAL(p, s) up to 38 digits + select_div_scale + AVG(numeric)",
                "full",
                "tests/pg_regress/numeric.sql, IS-4zqk",
            ),
            PciItem(
                "TEXT / VARCHAR / CHAR / BYTEA", "full", "tests/pg_regress/text.sql, strings.sql"
            ),
            PciItem(
                "DATE & TIMESTAMP (microseconds, EXTRACT, DATE_TRUNC, 22007/22008)",
                "full",
                "tests/pg_regress/date.sql, timestamp.sql",
            ),
            PciItem(
                "JSON / JSONB operators (->, ->>, negative array indexing, shredding)",
                "full",
                "tests/pg_regress/json.sql",
            ),
            PciItem(
                "Arrays, UUID, TIMESTAMPTZ, INTERVAL, ENUM, Domains",
                "partial",
                "Native ARRAY/UUID/TIMESTAMPTZ full (tests/pg_regress/arrays.sql, uuid_timestamptz.sql, docs/internals/sql-and-types.md); INTERVAL/ENUM/Domains planned:sql-surface",
            ),
        ),
    ),
    PciCategory(
        "C2",
        "Expressions, Operators & Functions",
        (
            PciItem(
                "3VL boolean logic, IS [NOT] TRUE/FALSE/UNKNOWN, IS [NOT] DISTINCT FROM",
                "full",
                "tests/pg_regress/boolean.sql, expressions.sql",
            ),
            PciItem(
                "CASE, COALESCE, NULLIF, GREATEST, LEAST, BETWEEN, IN / NOT IN",
                "full",
                "tests/pg_regress/case.sql, expressions.sql",
            ),
            PciItem(
                "String functions (TRIM/LTRIM/RTRIM/BTRIM, SUBSTRING FROM/FOR, LEFT/RIGHT/REVERSE/REPLACE/REPEAT/CONCAT_WS/STRPOS)",
                "full",
                "tests/pg_regress/strings.sql, text.sql",
            ),
            PciItem(
                "LIKE / ILIKE (default backslash escape & ESCAPE) + POSIX regex (~, ~*, !~, !~*, 2201B)",
                "full",
                "tests/pg_regress/strings.sql, regex.sql",
            ),
            PciItem(
                "Math functions & casts (::, CAST, ROUND/FLOOR/CEIL/ABS/MOD/SQRT/POWER/EXP/LN)",
                "full",
                "tests/pg_regress/float8.sql, int8.sql",
            ),
            PciItem(
                "PG formatting/crypto/array SRFs (format, to_char, unnest, generate_series)",
                "partial",
                "unnest/generate_subscripts/generate_series/gen_random_uuid full (tests/pg_regress/arrays.sql, uuid_timestamptz.sql); format/to_char remain backlog",
            ),
        ),
    ),
    PciCategory(
        "C3",
        "DDL & Schema Management",
        (
            PciItem(
                "CREATE / DROP TABLE [IF [NOT] EXISTS] (with PK and PK-less tables)",
                "full",
                "docs/internals/indexes-and-segments.md, tests/pg_regress/constraints.sql",
            ),
            PciItem(
                "ALTER TABLE ADD / DROP / RENAME COLUMN preserving constraints",
                "full",
                "verify-pg-compat.py",
            ),
            PciItem(
                "CREATE / DROP [UNIQUE] INDEX (ORDERED, BITMAP, FULLTEXT)",
                "full",
                "ADR-0035, docs/internals/indexes-and-segments.md",
            ),
            PciItem(
                "CREATE VIEW / MATERIALIZED VIEW & CREATE SCHEMA",
                "partial",
                "CREATE/DROP VIEW, CREATE/DROP SCHEMA + search_path, CREATE/ALTER/DROP SEQUENCE full (tests/pg_regress/views.sql, schemas.sql, sequences.sql, docs/internals/sql-and-types.md); MATERIALIZED VIEW remains backlog",
            ),
            PciItem(
                "Transactional DDL inside mixed DML BEGIN blocks",
                "full",
                "ADR-0060 (staged catalog overlay: interleaved DDL+DML, ROLLBACK, SAVEPOINT, FCW 40001)",
            ),
        ),
    ),
    PciCategory(
        "C4",
        "Constraints & Integrity",
        (
            PciItem(
                "PRIMARY KEY (single & composite, auto NOT NULL), NOT NULL, DEFAULT, SERIAL/IDENTITY",
                "full",
                "tests/pg_regress/constraints.sql, sequences.sql",
            ),
            PciItem(
                "UNIQUE constraints (single & composite, distinct NULL semantics, 23505)",
                "full",
                "tests/pg_regress/constraints.sql",
            ),
            PciItem(
                "CHECK constraints (column & table, 3VL NULL passing, 23514)",
                "full",
                "tests/pg_regress/constraints.sql",
            ),
            PciItem(
                "FOREIGN KEY (RESTRICT, NO ACTION, CASCADE, SET NULL on DELETE/UPDATE, composite MATCH SIMPLE, 23001/23503)",
                "full",
                "tests/pg_regress/foreign_key.sql, tests/pg_isolation/fk-*.spec",
            ),
            PciItem(
                "DEFERRABLE / EXCLUDE / INHERITS / PARTITION BY constraints",
                "unsupported",
                "non-goal:deferrable-constraint, non-goal:exclude-constraint, planned:partitioning",
            ),
        ),
    ),
    PciCategory(
        "C5",
        "DML, Upsert & Bulk Load",
        (
            PciItem(
                "INSERT VALUES (multi-row, expressions, DEFAULT), INSERT ... SELECT",
                "full",
                "tests/pg_regress/insert.sql, sequences.sql",
            ),
            PciItem(
                "UPDATE & DELETE (expressions, DEFAULT, statement atomicity, DQE-verified)",
                "full",
                "tests/pg_regress/update.sql, delete.sql, sqlancer_oracles.py",
            ),
            PciItem(
                "INSERT ... ON CONFLICT DO NOTHING / DO UPDATE (EXCLUDED.*, WHERE, 21000)",
                "full",
                "tests/pg_regress/insert_conflict.sql",
            ),
            PciItem(
                "RETURNING on INSERT / UPDATE / DELETE", "full", "tests/pg_regress/returning.sql"
            ),
            PciItem(
                "TRUNCATE TABLE (RESTART/CONTINUE IDENTITY, preserving schema, constraints, and indexes)",
                "full",
                "tests/pg_regress/truncate.sql, sequences.sql",
            ),
            PciItem(
                "COPY FROM STDIN (text & CSV, DELIMITER, HEADER, NULL, atomic rollback)",
                "full",
                "tests/pg_regress/copy2.sql, sequences.sql",
            ),
            PciItem(
                "COPY TO STDOUT, COPY BINARY, UPDATE ... FROM, DELETE ... USING",
                "partial",
                "COPY TO STDOUT (text & CSV, table & query) full (docs/internals/sql-and-types.md); non-goal:update-from, non-goal:copy-binary",
            ),
        ),
    ),
    PciCategory(
        "C6",
        "Queries, Joins, CTEs & Subqueries",
        (
            PciItem(
                "SELECT, WHERE, ORDER BY (ASC/DESC, NULLS FIRST/LAST, expressions, ordinals), LIMIT/OFFSET",
                "full",
                "tests/pg_regress/select.sql, limit.sql",
            ),
            PciItem(
                "INNER / LEFT / CROSS joins, multi-way & self-joins, complex INNER ON expressions",
                "full",
                "tests/pg_regress/join.sql, tpch_tiny.sql",
            ),
            PciItem(
                "Non-recursive WITH CTEs (chained, reused, column aliases)",
                "full",
                "tests/pg_regress/with.sql",
            ),
            PciItem(
                "Scalar subqueries (21000), IN/NOT IN (3VL), uncorrelated EXISTS, derived tables",
                "full",
                "tests/pg_regress/subselect.sql",
            ),
            PciItem(
                "RIGHT / FULL OUTER JOIN, LATERAL, general correlated subqueries, WITH RECURSIVE",
                "partial",
                "RIGHT/FULL OUTER JOIN, correlated scalar/EXISTS, WITH RECURSIVE, and LATERAL SRFs full (tests/pg_regress/join.sql, subselect.sql, with.sql, arrays.sql); arbitrary LATERAL subqueries remain backlog",
            ),
        ),
    ),
    PciCategory(
        "C7",
        "Aggregation, Grouping & Set Operations",
        (
            PciItem(
                "COUNT(*)/COUNT(col)/DISTINCT, SUM, AVG (exact NUMERIC), MIN, MAX, FILTER, array_agg/string_agg ORDER BY",
                "full",
                "tests/pg_regress/aggregates.sql, arrays.sql, tpch_tiny.sql",
            ),
            PciItem(
                "GROUP BY (multi-column, expressions, NULL group) + HAVING (grouped & ungrouped)",
                "full",
                "tests/pg_regress/select_having.sql",
            ),
            PciItem(
                "SELECT DISTINCT (single, multi-column, NULL collapse, LIMIT/OFFSET)",
                "full",
                "tests/pg_regress/select_distinct.sql",
            ),
            PciItem(
                "UNION & UNION ALL (NULL deduplication, ORDER BY, LIMIT)",
                "full",
                "tests/pg_regress/union.sql",
            ),
            PciItem(
                "INTERSECT / EXCEPT, GROUPING SETS/ROLLUP/CUBE, Window functions (OVER)",
                "partial",
                "INTERSECT/EXCEPT and Window functions (OVER/PARTITION/ORDER/ROWS/RANGE/WINDOW) full (tests/pg_regress/union.sql, window.sql, docs/internals/sql-and-types.md); non-goal:grouping-sets",
            ),
        ),
    ),
    PciCategory(
        "C8",
        "Transactions, MVCC & Savepoints",
        (
            PciItem(
                "Explicit BEGIN/COMMIT/ROLLBACK + 25P02 aborted-txn rejection",
                "full",
                "tests/pg_regress/transactions.sql",
            ),
            PciItem(
                "Implicit transaction atomicity for Simple Query batches & Extended Query pipelines",
                "full",
                "IS-f3ny, verify-pg-compat.py",
            ),
            PciItem(
                "SAVEPOINT, RELEASE, ROLLBACK TO SAVEPOINT (nested, shadowed, case-sensitive quoted names)",
                "full",
                "IS-rqyp, tests/pg_regress/transactions.sql",
            ),
            PciItem(
                "Snapshot Isolation (G0, G1a, G1b, G1c, OTV, PMP, P4 40001, G-single, G-SIa, G-SIb + Elle + SIGKILL)",
                "full",
                "scripts/hermitage_elle.py, tests/pg_isolation/*.spec",
            ),
            PciItem(
                "SERIALIZABLE (SSI), READ COMMITTED row locks (FOR UPDATE), 2PC (PREPARE TRANSACTION)",
                "partial",
                "FOR UPDATE/SHARE row locks (NOWAIT, SKIP LOCKED, deadlock detection) full via ADR-0082; SSI planned:sql-surface, 2PC non-goal",
            ),
        ),
    ),
    PciCategory(
        "C9",
        "Wire Protocol (pgwire), Poolers & Auth",
        (
            PciItem(
                "PostgreSQL v3.0 Simple & Extended Query (Parse/Bind/Describe/Execute/Sync), streaming DataRow",
                "full",
                "crates/rizzdb-server/src/protocol.rs",
            ),
            PciItem(
                "Binary & text result/parameter encoding across all types incl. 38-digit NUMERIC, ARRAY, UUID, TIMESTAMPTZ + Parse OID hints",
                "full",
                "IS-xeye, docs/internals/sql-and-types.md, verify-pg-compat.py",
            ),
            PciItem(
                "SCRAM-SHA-256 auth (default) + TLS (rustls) + CancelRequest",
                "full",
                "docs/internals/server-and-security.md",
            ),
            PciItem(
                "Pooler commands (SET, SHOW, RESET ALL, DISCARD ALL/SEQUENCES, DEALLOCATE) + exact Class 22/23/25/40/42 SQLSTATEs",
                "full",
                "wire.rs, verify-orm-compat.py",
            ),
            PciItem(
                "LISTEN / NOTIFY / UNLISTEN & PostgreSQL logical replication protocol",
                "unsupported",
                "non-goal:pg-pubsub-replication",
            ),
        ),
    ),
    PciCategory(
        "C10",
        "System Catalogs & Introspection",
        (
            PciItem(
                "Virtual pg_catalog (pg_class, pg_attribute, pg_constraint, pg_index, pg_namespace, pg_type, pg_attrdef, pg_views, pg_sequences, pg_sequence)",
                "full",
                "docs/internals/sql-and-types.md",
            ),
            PciItem(
                "information_schema (tables, views, columns, table_constraints, key_column_usage)",
                "full",
                "docs/internals/sql-and-types.md, sqlancer_oracles.py",
            ),
            PciItem(
                "regclass casts, to_regtype/to_regclass, pg_get_serial_sequence, pg_table_is_visible, current_schemas, psql \\dt / \\d / \\di / \\dn reflection",
                "full",
                "verify-orm-compat.py",
            ),
            PciItem(
                "SQLAlchemy inspect() & Drizzle introspection compatibility",
                "full",
                "verify-orm-compat.py (sqlalchemy-orm 12/12 unskipped, 50 upstream SQLAlchemy classes)",
            ),
            PciItem(
                "Full pg_proc / pg_rewrite / pg_statistic / pg_locks parity",
                "partial",
                "docs/internals/sql-and-types.md (curated subset)",
            ),
        ),
    ),
    PciCategory(
        "C11",
        "Indexes & Storage Capabilities",
        (
            PciItem(
                "Primary key B-tree/LSM & PK-less RowId MVCC storage (row and column layouts)",
                "full",
                "ADR-0035, docs/internals/indexes-and-segments.md",
            ),
            PciItem(
                "Secondary UNIQUE & ORDERED indexes with range/Top-N pushdown",
                "full",
                "verify-pg-compat.py",
            ),
            PciItem(
                "BITMAP / JSON BITMAP & FULLTEXT (Block-Max WAND BM25) indexes",
                "full",
                "docs/internals/indexes-and-segments.md",
            ),
            PciItem(
                "Expression indexes, partial indexes (WHERE), GIN/GiST/BRIN",
                "unsupported",
                "planned:advanced-indexing, non-goal:partial-unique-index",
            ),
        ),
    ),
    PciCategory(
        "C12",
        "Ecosystem ORMs, Drivers & Procedural",
        (
            PciItem(
                "psycopg 3 (+ psycopg_pool, binary, pipelining, COPY) & psql 19",
                "full",
                "verify-orm-compat.py",
            ),
            PciItem(
                "SQLAlchemy 2.x ORM + upstream sqlalchemy.testing.suite (50 classes, 416 passed)",
                "full",
                "verify-orm-compat.py",
            ),
            PciItem(
                "Drizzle ORM 0.45 (Node.js/pg) & Rust sqlx::PgPool", "full", "verify-orm-compat.py"
            ),
            PciItem(
                "PL/pgSQL, SQL triggers, rules, stored procedures, C extensions (.so)",
                "unsupported",
                "non-goal:plpgsql, non-goal:trigger, non-goal:rules",
            ),
        ),
    ),
)


def collect_skip_manifest(repo_root: Path = ROOT) -> dict[str, Any]:
    """Parse and validate all `@skip[...]` tags across `tests/pg_regress/` and `tests/pg_isolation/`."""
    regress_dir = repo_root / "tests" / "pg_regress"
    iso_dir = repo_root / "tests" / "pg_isolation"

    all_tags: list[pg_regress_runner.SkipTag] = []
    regress_files = 0
    iso_specs = 0

    if regress_dir.is_dir():
        for p in sorted(f for f in regress_dir.glob("*.sql") if not f.name.startswith("_")):
            rf = pg_regress_runner.parse_pg_regress_file(p)
            regress_files += 1
            all_tags.extend(rf.skip_tags)

    if iso_dir.is_dir():
        for p in sorted(iso_dir.glob("*.spec")):
            sp = pg_isolation_runner.parse_isolation_spec_file(p)
            iso_specs += 1
            all_tags.extend(sp.skip_tags)

    pg_regress_runner.validate_skip_tags(all_tags, repo_root)

    by_category = Counter(t.category for t in all_tags)
    non_goal = sum(v for k, v in by_category.items() if k.startswith("non-goal:"))
    planned = sum(v for k, v in by_category.items() if k.startswith("planned:"))
    return {
        "pg_regress_files": regress_files,
        "pg_isolation_specs": iso_specs,
        "total_skip_tags": len(all_tags),
        "non_goal_tags": non_goal,
        "planned_tags": planned,
        "by_category": dict(sorted(by_category.items())),
    }


def evaluate_pci(repo_root: Path = ROOT) -> dict[str, Any]:
    """Compute the full 12-category PCI scorecard and audited skip manifest."""
    manifest = collect_skip_manifest(repo_root)
    categories_out: list[dict[str, Any]] = []
    total_items = 0
    total_points = 0.0
    totals = Counter()

    for cat in PCI_RUBRIC:
        cnt = cat.counts()
        score = cat.score_pct()
        total_items += len(cat.items)
        total_points += sum(SCORE_MAP[it.status] for it in cat.items)
        totals.update(cnt)
        categories_out.append(
            {
                "code": cat.code,
                "title": cat.title,
                "score_pct": score,
                "counts": cnt,
                "items": [asdict(it) for it in cat.items],
            }
        )

    overall_pct = round(100.0 * total_points / total_items, 1) if total_items else 0.0
    return {
        "overall_pci_pct": overall_pct,
        "total_items": total_items,
        "counts": {
            "full": totals.get("full", 0),
            "partial": totals.get("partial", 0),
            "unsupported": totals.get("unsupported", 0),
        },
        "categories": categories_out,
        "skip_manifest": manifest,
    }


def format_markdown(report: dict[str, Any]) -> str:
    lines = [
        f"### PostgreSQL Compatibility Index (PCI) Scorecard — **{report['overall_pci_pct']:.1f}%**",
        "",
        (
            f"Items evaluated: **{report['total_items']}** "
            f"(Full: **{report['counts']['full']}**, "
            f"Partial: **{report['counts']['partial']}**, "
            f"Unsupported / Non-goal / Planned: **{report['counts']['unsupported']}**)"
        ),
        "",
        "| Cat | Category | Score | Full | Partial | Unsupported |",
        "| --- | --- | ---: | ---: | ---: | ---: |",
    ]
    for cat in report["categories"]:
        c = cat["counts"]
        lines.append(
            f"| {cat['code']} | {cat['title']} | {cat['score_pct']:.1f}% | "
            f"{c['full']} | {c['partial']} | {c['unsupported']} |"
        )
    m = report["skip_manifest"]
    lines.extend(
        [
            "",
            (
                f"Machine-checked skip manifest: **{m['pg_regress_files']}** `tests/pg_regress/*.sql` files + "
                f"**{m['pg_isolation_specs']}** `tests/pg_isolation/*.spec` files, "
                f"**{m['total_skip_tags']}** structured `@skip[...]` annotations "
                f"(`non-goal:*`: {m['non_goal_tags']}, `planned:<feature>`: {m['planned_tags']})."
            ),
        ]
    )
    return "\n".join(lines) + "\n"


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(
        description="Evaluate RizzDB 12-category PCI scorecard & skip manifest."
    )
    ap.add_argument("--markdown", action="store_true", help="Print Markdown scorecard table")
    ap.add_argument("--json", type=Path, default=None, help="Optional path to write JSON report")
    args = ap.parse_args(argv)

    report = evaluate_pci(ROOT)
    if args.json is not None:
        args.json.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")

    if args.markdown:
        print(format_markdown(report), end="")
    else:
        print(
            f"RizzDB PCI Scorecard: {report['overall_pci_pct']:.1f}% "
            f"(full={report['counts']['full']} partial={report['counts']['partial']} "
            f"unsupported={report['counts']['unsupported']} / {report['total_items']} items)"
        )
        for cat in report["categories"]:
            c = cat["counts"]
            print(
                f"  {cat['code']:3s}  {cat['title']:40s}  {cat['score_pct']:5.1f}%  "
                f"(F={c['full']} P={c['partial']} U={c['unsupported']})"
            )
        m = report["skip_manifest"]
        print(
            f"Skip manifest: {m['pg_regress_files']} pg_regress files, "
            f"{m['pg_isolation_specs']} pg_isolation specs, "
            f"{m['total_skip_tags']} tags (non-goal={m['non_goal_tags']}, planned={m['planned_tags']})"
        )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
