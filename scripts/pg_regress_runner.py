"""Live-differential PostgreSQL `pg_regress` SQL file parser, skip-tag validator, and runner.

Parses adapted upstream PostgreSQL regression files (`tests/pg_regress/*.sql`) and executes them
statement-by-statement against both a live PostgreSQL 19 instance and `rizzdb-server` across `row`
and `column` storage layouts, enforcing zero failures and machine-checked `@skip[...]` accounting.

Supported comment directives inside `.sql` files:
  - `-- @skip[non-goal:<reason>]: <description>`
  - `-- @skip[planned:<feature>]: <description>`
  - `-- @unordered`      (next SELECT compares rows as an unordered multiset)
  - `-- @tie-keys=c1,c2` (next SELECT compares contiguous equal-key groups as multisets)
  - `-- @sqlstate`       (next statement enforces exact SQLSTATE match on error)
  - `-- @expect-error`   (next statement is expected to error on both PG and RizzDB)
  - `-- @row_only`       (file-level: pure scalar tests without CREATE TABLE; run once)
  - `-- @tx` / `-- @end_tx` (execute statements inside block on one session connection)
  - `-- @copy_stdin` / `-- |<line>` / `-- @end_copy` (inline COPY FROM STDIN payload)
"""

from __future__ import annotations

import re
import sys
from collections.abc import Callable
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

SKIP_TAG_RE = re.compile(r"^--\s*@skip\[(non-goal:[a-z0-9-]+|planned:[a-z0-9-]+)\]:\s+(\S.*)$")
TIE_KEYS_RE = re.compile(r"^--\s*@tie-keys\s*=\s*(.+)$")
TIE_KEY_IDENT_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*$")
CREATE_TABLE_RE = re.compile(r"^\s*CREATE\s+TABLE\b", re.IGNORECASE)
DDL_STMT_RE = re.compile(r"^\s*(?:CREATE|ALTER|DROP)\b", re.IGNORECASE)
HAS_WITH_STORAGE_RE = re.compile(r"\bWITH\s*\([^)]*\bstorage\s*=", re.IGNORECASE)


@dataclass(frozen=True)
class SkipTag:
    file: str
    line: int
    category: str  # e.g. "non-goal:plpgsql" or "planned:partitioning"
    detail: str


@dataclass
class RegressStep:
    sql: str
    line: int
    unordered: bool = False
    check_sqlstate: bool = False
    expect_error: bool = False
    in_tx: bool = False
    copy_lines: list[str] | None = None
    tie_keys: tuple[int | str, ...] | None = None


@dataclass
class RegressFile:
    path: Path
    steps: list[RegressStep]
    skip_tags: list[SkipTag]
    row_only: bool
    has_create_table: bool


@dataclass
class FileOutcome:
    file: str
    layouts: list[str]
    passed: int = 0
    skipped: int = 0
    failed: int = 0
    unexpected_dual_errors: int = 0
    skip_tags: list[dict[str, Any]] = field(default_factory=list)


def validate_skip_tags(tags: list[SkipTag], _repo_root: Path) -> None:
    """Validate that every `@skip` tag uses a well-formed `non-goal:<slug>` or `planned:<slug>` category."""
    cat_re = re.compile(r"^(non-goal|planned):[a-z][a-z0-9-]*$")
    for tag in tags:
        if not cat_re.match(tag.category):
            raise ValueError(
                f"{tag.file}:{tag.line}: invalid @skip category {tag.category!r} "
                "(expected non-goal:<slug> or planned:<slug>)"
            )


def _find_top_level_as_offset(sql: str) -> int | None:
    """Return the character offset of the first top-level `AS` keyword in `sql`, or `None`."""
    depth = 0
    in_single = False
    in_double = False
    in_line_comment = False
    in_block_comment = False
    i = 0
    n = len(sql)
    while i < n:
        ch = sql[i]
        nxt = sql[i + 1] if i + 1 < n else ""
        if in_line_comment:
            if ch == "\n":
                in_line_comment = False
            i += 1
            continue
        if in_block_comment:
            if ch == "*" and nxt == "/":
                in_block_comment = False
                i += 2
            else:
                i += 1
            continue
        if in_single:
            if ch == "'" and nxt == "'":
                i += 2
            elif ch == "'":
                in_single = False
                i += 1
            else:
                i += 1
            continue
        if in_double:
            if ch == '"' and nxt == '"':
                i += 2
            elif ch == '"':
                in_double = False
                i += 1
            else:
                i += 1
            continue
        if ch == "-" and nxt == "-":
            in_line_comment = True
            i += 2
            continue
        if ch == "/" and nxt == "*":
            in_block_comment = True
            i += 2
            continue
        if ch == "'":
            in_single = True
            i += 1
            continue
        if ch == '"':
            in_double = True
            i += 1
            continue
        if ch == "(":
            depth += 1
            i += 1
            continue
        if ch == ")":
            depth = max(0, depth - 1)
            i += 1
            continue
        if depth == 0 and (ch.isalpha() or ch == "_"):
            start = i
            while i < n and (sql[i].isalnum() or sql[i] == "_"):
                i += 1
            if sql[start:i].upper() == "AS":
                return start
            continue
        i += 1
    return None


def rewrite_create_table_column(sql: str) -> str:
    """Inject `WITH (storage = 'column')` into a `CREATE TABLE` statement if not already set."""
    if not CREATE_TABLE_RE.match(sql) or HAS_WITH_STORAGE_RE.search(sql):
        return sql
    stripped = sql.rstrip()
    semi = ";" if stripped.endswith(";") else ""
    body = stripped[:-1].rstrip() if semi else stripped
    as_pos = _find_top_level_as_offset(body)
    if as_pos is not None:
        return f"{body[:as_pos].rstrip()} WITH (storage = 'column') {body[as_pos:]}{semi}"
    return f"{body} WITH (storage = 'column'){semi}"


def _split_top_level_statements(lines: list[str]) -> list[tuple[int, str]]:
    """Split raw SQL text (already stripped of directive lines) into `(start_line, sql)` tuples."""
    out: list[tuple[int, str]] = []
    buf: list[str] = []
    start_line = 1
    in_single = False
    in_double = False
    in_block = False
    in_dollar = False

    for lineno, raw_line in enumerate(lines, start=1):
        i = 0
        n = len(raw_line)
        while i < n:
            ch = raw_line[i]
            nxt = raw_line[i + 1] if i + 1 < n else ""
            if in_block:
                buf.append(ch)
                if ch == "*" and nxt == "/":
                    buf.append(nxt)
                    i += 2
                    in_block = False
                    continue
                i += 1
                continue
            if in_single:
                buf.append(ch)
                if ch == "'":
                    if nxt == "'":
                        buf.append(nxt)
                        i += 2
                        continue
                    in_single = False
                i += 1
                continue
            if in_double:
                buf.append(ch)
                if ch == '"':
                    if nxt == '"':
                        buf.append(nxt)
                        i += 2
                        continue
                    in_double = False
                i += 1
                continue
            if in_dollar:
                if ch == "$" and nxt == "$":
                    buf.append("$$")
                    i += 2
                    in_dollar = False
                    continue
                buf.append(ch)
                i += 1
                continue

            if ch == "-" and nxt == "-":
                break
            if ch == "/" and nxt == "*":
                buf.append("/*")
                i += 2
                in_block = True
                continue
            if ch == "'":
                if not buf:
                    start_line = lineno
                buf.append(ch)
                in_single = True
                i += 1
                continue
            if ch == '"':
                if not buf:
                    start_line = lineno
                buf.append(ch)
                in_double = True
                i += 1
                continue
            if ch == "$" and nxt == "$":
                if not buf:
                    start_line = lineno
                buf.append("$$")
                in_dollar = True
                i += 2
                continue
            if ch == ";":
                stmt = "".join(buf).strip()
                if stmt:
                    out.append((start_line, stmt))
                buf = []
                i += 1
                continue
            if not buf and not ch.isspace():
                start_line = lineno
            if buf or not ch.isspace():
                buf.append(ch)
            i += 1
        if buf:
            buf.append("\n")

    trailing = "".join(buf).strip()
    if trailing:
        out.append((start_line, trailing))
    return out


def _parse_tie_keys(raw: str, filename: str, lineno: int) -> tuple[int | str, ...]:
    """Parse a comma-separated `-- @tie-keys=c1,c2` specification into 1-based ints or lowercased names."""
    parts = [p.strip() for p in raw.split(",")]
    if not parts or any(not p for p in parts):
        raise ValueError(f"{filename}:{lineno}: empty entry in @tie-keys={raw!r}")
    keys: list[int | str] = []
    seen: set[int | str] = set()
    for part in parts:
        if part.isdigit():
            ordinal = int(part)
            if ordinal <= 0:
                raise ValueError(
                    f"{filename}:{lineno}: @tie-keys column ordinals are 1-based, got {ordinal}"
                )
            key: int | str = ordinal
        elif TIE_KEY_IDENT_RE.match(part):
            key = part.lower()
        else:
            raise ValueError(
                f"{filename}:{lineno}: invalid @tie-keys item {part!r} "
                "(expected 1-based column ordinal or identifier)"
            )
        if key in seen:
            raise ValueError(f"{filename}:{lineno}: duplicate @tie-keys entry {part!r}")
        seen.add(key)
        keys.append(key)
    return tuple(keys)


def parse_pg_regress_text(
    text: str,
    filename: str = "<memory>",
    *,
    base_dir: Path | None = None,
) -> RegressFile:
    """Parse an adapted `pg_regress` `.sql` file with machine-checked directives."""
    steps: list[RegressStep] = []
    skip_tags: list[SkipTag] = []
    row_only = False

    pending_unordered = False
    pending_tie_keys: tuple[int | str, ...] | None = None
    pending_sqlstate = False
    pending_expect_error = False
    in_tx = False
    in_copy = False
    copy_lines: list[str] = []
    sql_chunk_lines: list[tuple[int, str]] = []

    def flush_chunk() -> None:
        nonlocal \
            pending_unordered, \
            pending_tie_keys, \
            pending_sqlstate, \
            pending_expect_error, \
            sql_chunk_lines
        if not sql_chunk_lines:
            return
        min_line = sql_chunk_lines[0][0]
        raw_lines = [line for _, line in sql_chunk_lines]
        parsed = _split_top_level_statements(raw_lines)
        for idx, (rel_line, stmt) in enumerate(parsed):
            abs_line = min_line + rel_line - 1
            use_unordered = pending_unordered if idx == 0 else False
            use_tie_keys = pending_tie_keys if idx == 0 else None
            use_sqlstate = pending_sqlstate if idx == 0 else False
            use_expect_error = pending_expect_error if idx == 0 else False
            steps.append(
                RegressStep(
                    sql=stmt,
                    line=abs_line,
                    unordered=use_unordered,
                    check_sqlstate=use_sqlstate,
                    expect_error=use_expect_error,
                    in_tx=in_tx,
                    tie_keys=use_tie_keys,
                )
            )
            if idx == 0:
                pending_unordered = False
                pending_tie_keys = None
                pending_sqlstate = False
                pending_expect_error = False
        sql_chunk_lines = []

    for lineno, line in enumerate(text.splitlines(), start=1):
        stripped = line.strip()
        if in_copy:
            if stripped == "-- @end_copy":
                if not steps:
                    raise ValueError(f"{filename}:{lineno}: @copy_stdin without preceding COPY")
                steps[-1].copy_lines = list(copy_lines)
                copy_lines = []
                in_copy = False
                continue
            if stripped.startswith("-- |"):
                copy_lines.append(stripped[4:])
                continue
            raise ValueError(
                f"{filename}:{lineno}: expected `-- |<data>` or `-- @end_copy` inside @copy_stdin"
            )

        if stripped.startswith("-- @include "):
            flush_chunk()
            if pending_tie_keys is not None:
                raise ValueError(
                    f"{filename}:{lineno}: dangling @tie-keys directive before @include"
                )
            inc_name = stripped[len("-- @include ") :].strip()
            if base_dir is None:
                raise ValueError(f"{filename}:{lineno}: @include {inc_name!r} requires base_dir")
            inc_path = base_dir / inc_name
            if not inc_path.is_file():
                raise ValueError(f"{filename}:{lineno}: included file not found: {inc_path}")
            inc_rf = parse_pg_regress_file(inc_path)
            steps.extend(inc_rf.steps)
            skip_tags.extend(inc_rf.skip_tags)
            continue

        if re.match(r"^--\s*@skip\b", stripped):
            m = SKIP_TAG_RE.match(stripped)
            if not m:
                raise ValueError(
                    f"{filename}:{lineno}: malformed @skip tag (must be "
                    "`-- @skip[non-goal:<reason>]: <desc>` or `-- @skip[planned:<feature>]: <desc>`): "
                    f"{stripped}"
                )
            skip_tags.append(
                SkipTag(
                    file=filename,
                    line=lineno,
                    category=m.group(1),
                    detail=m.group(2).strip(),
                )
            )
            continue

        if re.match(r"^--\s*@tie-keys\b", stripped):
            flush_chunk()
            m = TIE_KEYS_RE.match(stripped)
            if not m:
                raise ValueError(
                    f"{filename}:{lineno}: malformed @tie-keys directive "
                    f"(expected `-- @tie-keys=c1,c2`): {stripped}"
                )
            if pending_unordered:
                raise ValueError(
                    f"{filename}:{lineno}: cannot combine @unordered and @tie-keys on one statement"
                )
            if pending_tie_keys is not None:
                raise ValueError(
                    f"{filename}:{lineno}: duplicate @tie-keys directive on one statement"
                )
            pending_tie_keys = _parse_tie_keys(m.group(1), filename, lineno)
            continue

        if stripped == "-- @row_only":
            row_only = True
            continue
        if stripped == "-- @unordered":
            flush_chunk()
            if pending_tie_keys is not None:
                raise ValueError(
                    f"{filename}:{lineno}: cannot combine @unordered and @tie-keys on one statement"
                )
            pending_unordered = True
            continue
        if stripped == "-- @sqlstate":
            flush_chunk()
            pending_sqlstate = True
            continue
        if stripped == "-- @expect-error":
            flush_chunk()
            pending_expect_error = True
            continue
        if stripped == "-- @tx":
            flush_chunk()
            if pending_tie_keys is not None:
                raise ValueError(f"{filename}:{lineno}: dangling @tie-keys directive before @tx")
            if in_tx:
                raise ValueError(f"{filename}:{lineno}: nested @tx block")
            in_tx = True
            continue
        if stripped == "-- @end_tx":
            flush_chunk()
            if pending_tie_keys is not None:
                raise ValueError(
                    f"{filename}:{lineno}: dangling @tie-keys directive before @end_tx"
                )
            if not in_tx:
                raise ValueError(f"{filename}:{lineno}: @end_tx without matching @tx")
            in_tx = False
            continue
        if stripped == "-- @copy_stdin":
            flush_chunk()
            if pending_tie_keys is not None:
                raise ValueError(
                    f"{filename}:{lineno}: dangling @tie-keys directive before @copy_stdin"
                )
            if not steps or not steps[-1].sql.lstrip().upper().startswith("COPY "):
                raise ValueError(f"{filename}:{lineno}: @copy_stdin must follow a COPY statement")
            in_copy = True
            copy_lines = []
            continue

        sql_chunk_lines.append((lineno, line))

    if in_copy:
        raise ValueError(f"{filename}: unclosed @copy_stdin block")
    if in_tx:
        raise ValueError(f"{filename}: unclosed @tx block")
    flush_chunk()
    if pending_tie_keys is not None:
        raise ValueError(f"{filename}: dangling @tie-keys directive with no following statement")
    if pending_expect_error:
        raise ValueError(
            f"{filename}: dangling @expect-error directive with no following statement"
        )

    has_create_table = any(CREATE_TABLE_RE.match(s.sql) for s in steps)
    return RegressFile(
        path=Path(filename),
        steps=steps,
        skip_tags=skip_tags,
        row_only=row_only,
        has_create_table=has_create_table,
    )


def parse_pg_regress_file(path: Path) -> RegressFile:
    return parse_pg_regress_text(
        path.read_text(encoding="utf-8"),
        filename=path.name,
        base_dir=path.parent,
    )


def _load_pg_domain_map(conn: Any, psycopg_mod: Any) -> dict[int, int]:
    """Map PostgreSQL domain OIDs (e.g. `information_schema.*`) to their base type OID."""
    try:
        with conn.cursor() as cur:
            cur.execute(
                "SELECT oid, typbasetype FROM pg_type WHERE typtype = 'd' AND typbasetype <> 0"
            )
            raw = {int(oid): int(base) for oid, base in cur.fetchall()}
        # Follow nested domain chains defensively.
        resolved: dict[int, int] = {}
        for oid in raw:
            cur_oid = oid
            seen: set[int] = set()
            while cur_oid in raw and cur_oid not in seen:
                seen.add(cur_oid)
                cur_oid = raw[cur_oid]
            resolved[oid] = cur_oid
        return resolved
    except psycopg_mod.Error:
        return {}


def _exec_step_on_conn(
    conn: Any,
    psycopg_mod: Any,
    sql: str,
    copy_lines: list[str] | None,
    domain_map: dict[int, int] | None = None,
) -> tuple[tuple[Any, ...], tuple[str, ...] | None]:
    try:
        if copy_lines is not None:
            with conn.cursor().copy(sql) as cp:
                for line in copy_lines:
                    cp.write(line + "\n")
            return (("OK", None), None)
        with conn.cursor() as cur:
            cur.execute(sql)
            if cur.description is not None:
                if domain_map:
                    oids = tuple(
                        domain_map.get(col.type_code, col.type_code) for col in cur.description
                    )
                else:
                    oids = tuple(col.type_code for col in cur.description)
                col_names = tuple(col.name for col in cur.description)
                return (("OK", cur.fetchall(), oids), col_names)
            return (("OK", None), None)
    except psycopg_mod.Error as exc:
        return (("ERR", (exc.sqlstate or "", str(exc).splitlines()[0])), None)


def check_step_error_expectation(
    step: RegressStep,
    pg_out: tuple[Any, ...],
    rz_out: tuple[Any, ...],
) -> tuple[str | None, str | None]:
    """Validate `-- @expect-error` and detect unexpected dual-error DDL steps.

    Returns `(hard_error_message, warning_message)`.
    """
    both_ok = pg_out[0] == "OK" and rz_out[0] == "OK"
    both_err = pg_out[0] == "ERR" and rz_out[0] == "ERR"
    if step.expect_error and both_ok:
        return ("expected error per -- @expect-error, but both PG and RizzDB succeeded", None)
    if (
        both_err
        and not step.expect_error
        and not step.check_sqlstate
        and DDL_STMT_RE.match(step.sql)
    ):
        pg_code = pg_out[1][0] if len(pg_out) > 1 and pg_out[1] else ""
        rz_code = rz_out[1][0] if len(rz_out) > 1 and rz_out[1] else ""
        preview = " ".join(step.sql.split())[:100]
        return (
            None,
            (
                f"DDL errored on both PG ({pg_code}) and RizzDB ({rz_code}) without "
                f"-- @expect-error / -- @sqlstate: {preview}"
            ),
        )
    return (None, None)


def run_pg_regress_suite(
    regress_dir: Path,
    psycopg_mod: Any,
    tuple_row: Any,
    pg_dsn: str,
    rizz_dsn: str,
    compare_fn: Callable[..., str | None],
    suite_result: Any,
    repo_root: Path,
    file_filter: list[str] | None = None,
) -> list[FileOutcome]:
    """Run all adapted `tests/pg_regress/*.sql` files against PG 19 and RizzDB (`row` + `column`)."""
    sql_files = sorted(p for p in regress_dir.glob("*.sql") if not p.name.startswith("_"))
    if file_filter:
        wanted = set(file_filter)
        sql_files = [p for p in sql_files if p.name in wanted or p.stem in wanted]
    parsed_files = [parse_pg_regress_file(p) for p in sql_files]
    all_tags = [tag for rf in parsed_files for tag in rf.skip_tags]
    validate_skip_tags(all_tags, repo_root)

    with psycopg_mod.connect(
        pg_dsn, autocommit=True, prepare_threshold=None, row_factory=tuple_row
    ) as pg_meta_conn:
        pg_domain_map = _load_pg_domain_map(pg_meta_conn, psycopg_mod)

    outcomes: list[FileOutcome] = []
    for rf in parsed_files:
        layouts = ["row", "column"] if (rf.has_create_table and not rf.row_only) else ["row"]
        fo = FileOutcome(
            file=rf.path.name,
            layouts=layouts,
            skipped=len(rf.skip_tags),
            skip_tags=[
                {"line": t.line, "category": t.category, "detail": t.detail} for t in rf.skip_tags
            ],
        )
        for layout in layouts:
            with (
                psycopg_mod.connect(
                    pg_dsn, autocommit=True, prepare_threshold=None, row_factory=tuple_row
                ) as pg_conn,
                psycopg_mod.connect(
                    rizz_dsn, autocommit=True, prepare_threshold=None, row_factory=tuple_row
                ) as rz_conn,
            ):
                for step in rf.steps:
                    pg_sql = step.sql
                    rz_sql = (
                        rewrite_create_table_column(step.sql) if layout == "column" else step.sql
                    )
                    pg_out, pg_cols = _exec_step_on_conn(
                        pg_conn, psycopg_mod, pg_sql, step.copy_lines, pg_domain_map
                    )
                    rz_out, _ = _exec_step_on_conn(rz_conn, psycopg_mod, rz_sql, step.copy_lines)
                    kwargs: dict[str, Any] = {
                        "ordered": not step.unordered,
                        "check_sqlstate": step.check_sqlstate,
                        "sql": step.sql,
                    }
                    if step.tie_keys is not None:
                        kwargs["tie_keys"] = step.tie_keys
                        kwargs["col_names"] = pg_cols
                    diff = compare_fn(pg_out, rz_out, **kwargs)
                    hard_err, warn_msg = check_step_error_expectation(step, pg_out, rz_out)
                    if diff is None and hard_err is not None:
                        diff = hard_err
                    if warn_msg is not None:
                        fo.unexpected_dual_errors += 1
                        print(
                            f"pg_regress WARNING: {rf.path.name}:{step.line}/{layout}: {warn_msg}",
                            file=sys.stderr,
                            flush=True,
                        )
                    if diff is None:
                        suite_result.ok()
                        fo.passed += 1
                    else:
                        label = f"pg_regress/{rf.path.name}:{step.line}/{layout}"
                        suite_result.fail(label, diff, step.sql)
                        fo.failed += 1
        outcomes.append(fo)
    return outcomes
