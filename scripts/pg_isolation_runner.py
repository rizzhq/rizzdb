"""Lightweight `isolationtester`-style multi-session permutation parser and runner.

Parses adapted PostgreSQL isolation specifications (`tests/pg_isolation/*.spec`) supporting:
  - `# @skip[non-goal:<reason>]: <description>`
  - `# @skip[planned:ISS-XXXX]: <description>`
  - `setup { <sql; ...> }`
  - `teardown { <sql; ...> }`
  - `session <name>` with optional `setup { ... }`, `teardown { ... }`, and `step <id> { <sql> }`
  - `permutation <step1> <step2> ...`
  - Directives immediately preceding a `permutation`:
      * `# @pg_compare`                       Compare step outcomes & verify queries vs live PG 16
      * `# @expect <step>=<OK|ERR|ERR:CODE|...>`  Allowed step outcome(s), `|`-separated
      * `# @verify <sql> == <json_rows>`      Independent-connection committed-state assertion
      * `# @verify_nonempty <sql>`            Independent-connection non-empty check
"""

from __future__ import annotations

import json
import re
from collections.abc import Callable
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

import pg_regress_runner

ISO_SKIP_TAG_RE = re.compile(
    r"^#\s*@skip\[(non-goal:[a-z0-9-]+|planned:ISS-[a-z0-9]{4})\]:\s+(\S.*)$"
)
EXPECT_RE = re.compile(r"^#\s*@expect\s+([A-Za-z0-9_]+)\s*=\s*(\S.*)$")
VERIFY_RE = re.compile(r"^#\s*@verify\s+(.+?)\s*==\s*(\[.*\])$")


@dataclass
class SessionSpec:
    name: str
    setup: list[str] = field(default_factory=list)
    teardown: list[str] = field(default_factory=list)
    steps: dict[str, str] = field(default_factory=dict)


@dataclass
class PermutationSpec:
    line: int
    steps: list[str]
    pg_compare: bool = False
    expects: dict[str, list[str]] = field(default_factory=dict)
    verifies: list[tuple[str, Any]] = field(default_factory=list)


@dataclass
class IsolationSpec:
    path: Path
    setup: list[str]
    teardown: list[str]
    sessions: dict[str, SessionSpec]
    step_to_session: dict[str, str]
    permutations: list[PermutationSpec]
    skip_tags: list[pg_regress_runner.SkipTag]


@dataclass
class SpecOutcome:
    file: str
    layouts: list[str]
    passed: int = 0
    skipped: int = 0
    failed: int = 0
    skip_tags: list[dict[str, Any]] = field(default_factory=list)


def _split_sql_block(block: str) -> list[str]:
    return [stmt for _, stmt in pg_regress_runner._split_top_level_statements(block.splitlines())]


def _consume_braced_block(
    lines: list[str], idx: int, first_line_rest: str, filename: str
) -> tuple[str, int]:
    """Read a `{ ... }` block starting on `lines[idx]` (with `first_line_rest` after keyword)."""
    buf: list[str] = []
    depth = 0
    started = False
    cur_idx = idx
    text_source = first_line_rest

    while cur_idx < len(lines):
        src = text_source if cur_idx == idx else lines[cur_idx]
        for ch in src:
            if not started:
                if ch == "{":
                    started = True
                    depth = 1
                elif ch.isspace():
                    continue
                else:
                    raise ValueError(f"{filename}:{cur_idx + 1}: expected '{{', got {ch!r}")
            else:
                if ch == "{":
                    depth += 1
                    buf.append(ch)
                elif ch == "}":
                    depth -= 1
                    if depth == 0:
                        return ("".join(buf).strip(), cur_idx + 1)
                    buf.append(ch)
                else:
                    buf.append(ch)
        if started:
            buf.append("\n")
        cur_idx += 1

    raise ValueError(f"{filename}:{idx + 1}: unclosed '{{' block")


def parse_isolation_spec_text(text: str, filename: str = "<memory>") -> IsolationSpec:
    lines = text.splitlines()
    setup_sql: list[str] = []
    teardown_sql: list[str] = []
    sessions: dict[str, SessionSpec] = {}
    step_to_session: dict[str, str] = {}
    permutations: list[PermutationSpec] = []
    skip_tags: list[pg_regress_runner.SkipTag] = []

    current_session: SessionSpec | None = None
    pending_pg_compare = False
    pending_expects: dict[str, list[str]] = {}
    pending_verifies: list[tuple[str, Any]] = []

    idx = 0
    while idx < len(lines):
        raw = lines[idx]
        stripped = raw.strip()
        lineno = idx + 1

        if not stripped:
            idx += 1
            continue

        if stripped.startswith("#"):
            if re.match(r"^#\s*@skip\b", stripped):
                m = ISO_SKIP_TAG_RE.match(stripped)
                if not m:
                    raise ValueError(
                        f"{filename}:{lineno}: malformed @skip tag (must be "
                        "`# @skip[non-goal:<reason>]: <desc>` or `# @skip[planned:ISS-XXXX]: <desc>`): "
                        f"{stripped}"
                    )
                skip_tags.append(
                    pg_regress_runner.SkipTag(
                        file=filename,
                        line=lineno,
                        category=m.group(1),
                        detail=m.group(2).strip(),
                    )
                )
            elif stripped == "# @pg_compare":
                pending_pg_compare = True
            elif stripped.startswith("# @expect"):
                m = EXPECT_RE.match(stripped)
                if not m:
                    raise ValueError(
                        f"{filename}:{lineno}: malformed @expect directive: {stripped}"
                    )
                step_name = m.group(1)
                allowed = [tok.strip() for tok in m.group(2).split("|") if tok.strip()]
                if not allowed:
                    raise ValueError(f"{filename}:{lineno}: empty @expect target: {stripped}")
                pending_expects[step_name] = allowed
            elif stripped.startswith("# @verify"):
                m = VERIFY_RE.match(stripped)
                if not m:
                    raise ValueError(
                        f"{filename}:{lineno}: malformed @verify directive: {stripped}"
                    )
                sql_q = m.group(1).strip()
                expected_rows = json.loads(m.group(2))
                pending_verifies.append((sql_q, expected_rows))
            idx += 1
            continue

        if stripped.startswith("setup") and (
            len(stripped) == 5 or stripped[5].isspace() or stripped[5] == "{"
        ):
            block, idx = _consume_braced_block(lines, idx, stripped[5:], filename)
            stmts = _split_sql_block(block)
            if current_session is None:
                setup_sql.extend(stmts)
            else:
                current_session.setup.extend(stmts)
            continue

        if stripped.startswith("teardown") and (
            len(stripped) == 8 or stripped[8].isspace() or stripped[8] == "{"
        ):
            block, idx = _consume_braced_block(lines, idx, stripped[8:], filename)
            stmts = _split_sql_block(block)
            if current_session is None:
                teardown_sql.extend(stmts)
            else:
                current_session.teardown.extend(stmts)
            continue

        if stripped.startswith("session "):
            sess_name = stripped[len("session ") :].strip()
            if not sess_name or not re.match(r"^[A-Za-z0-9_]+$", sess_name):
                raise ValueError(f"{filename}:{lineno}: invalid session name {sess_name!r}")
            if sess_name in sessions:
                raise ValueError(f"{filename}:{lineno}: duplicate session {sess_name!r}")
            current_session = SessionSpec(name=sess_name)
            sessions[sess_name] = current_session
            idx += 1
            continue

        if stripped.startswith("step "):
            if current_session is None:
                raise ValueError(f"{filename}:{lineno}: step declared outside session")
            rest = stripped[len("step ") :].lstrip()
            m_step = re.match(r"^([A-Za-z0-9_]+)(.*)$", rest)
            if not m_step:
                raise ValueError(f"{filename}:{lineno}: invalid step declaration: {stripped}")
            step_name, tail = m_step.group(1), m_step.group(2)
            if step_name in step_to_session:
                raise ValueError(f"{filename}:{lineno}: duplicate step name {step_name!r}")
            block, idx = _consume_braced_block(lines, idx, tail, filename)
            stmts = _split_sql_block(block)
            if len(stmts) != 1:
                raise ValueError(
                    f"{filename}:{lineno}: step {step_name!r} must contain exactly 1 SQL statement"
                )
            current_session.steps[step_name] = stmts[0]
            step_to_session[step_name] = current_session.name
            continue

        if stripped.startswith("permutation "):
            current_session = None
            step_list = stripped[len("permutation ") :].split()
            if not step_list:
                raise ValueError(f"{filename}:{lineno}: empty permutation")
            for sn in step_list:
                if sn not in step_to_session:
                    raise ValueError(f"{filename}:{lineno}: unknown step {sn!r} in permutation")
            for sn in pending_expects:
                if sn not in step_list:
                    raise ValueError(
                        f"{filename}:{lineno}: @expect references step {sn!r} not in permutation"
                    )
            permutations.append(
                PermutationSpec(
                    line=lineno,
                    steps=step_list,
                    pg_compare=pending_pg_compare,
                    expects=dict(pending_expects),
                    verifies=list(pending_verifies),
                )
            )
            pending_pg_compare = False
            pending_expects = {}
            pending_verifies = []
            idx += 1
            continue

        raise ValueError(f"{filename}:{lineno}: unexpected isolation spec syntax: {stripped}")

    return IsolationSpec(
        path=Path(filename),
        setup=setup_sql,
        teardown=teardown_sql,
        sessions=sessions,
        step_to_session=step_to_session,
        permutations=permutations,
        skip_tags=skip_tags,
    )


def parse_isolation_spec_file(path: Path) -> IsolationSpec:
    return parse_isolation_spec_text(path.read_text(encoding="utf-8"), filename=path.name)


def match_expect_token(outcome: tuple[str, Any], token: str) -> bool:
    """Match an execution outcome `('OK', rows)` or `('ERR', (sqlstate, msg))` against an @expect token."""
    status, val = outcome
    if token == "OK":
        return status == "OK"
    if token == "ERR":
        return status == "ERR"
    if token.startswith("ERR:"):
        return status == "ERR" and val[0] == token[4:]
    if token.startswith("OK:"):
        if status != "OK":
            return False
        want = json.loads(token[3:])
        got = [list(r) for r in (val or [])]
        return got == want
    raise ValueError(f"unsupported @expect token: {token!r}")


def _exec_sql(conn: Any, psycopg_mod: Any, sql: str) -> tuple[str, Any]:
    try:
        with conn.cursor() as cur:
            cur.execute(sql)
            if cur.description is not None:
                return ("OK", cur.fetchall())
            return ("OK", None)
    except psycopg_mod.Error as exc:
        first = str(exc).strip().splitlines()[0] if str(exc).strip() else ""
        return ("ERR", (exc.sqlstate or "", first))


def _run_permutation_on_dsn(
    spec: IsolationSpec,
    perm: PermutationSpec,
    dsn: str,
    psycopg_mod: Any,
    tuple_row: Any,
    *,
    column_layout: bool,
) -> tuple[list[tuple[str, tuple[str, Any]]], list[tuple[str, tuple[str, Any]]]]:
    """Run one permutation on `dsn` and return `(step_outcomes, independent_verify_outcomes)`."""
    with psycopg_mod.connect(
        dsn, autocommit=True, prepare_threshold=None, row_factory=tuple_row
    ) as admin:
        for stmt in spec.teardown:
            _exec_sql(admin, psycopg_mod, stmt)
        for stmt in spec.setup:
            s = pg_regress_runner.rewrite_create_table_column(stmt) if column_layout else stmt
            out = _exec_sql(admin, psycopg_mod, s)
            if out[0] != "OK":
                raise RuntimeError(f"setup failed on {spec.path.name}: {out} | SQL: {s}")

    conns: dict[str, Any] = {}
    step_outcomes: list[tuple[str, tuple[str, Any]]] = []
    verify_outcomes: list[tuple[str, tuple[str, Any]]] = []
    try:
        for sname, sess in spec.sessions.items():
            conn = psycopg_mod.connect(
                dsn, autocommit=True, prepare_threshold=None, row_factory=tuple_row
            )
            conns[sname] = conn
            for stmt in sess.setup:
                out = _exec_sql(conn, psycopg_mod, stmt)
                if out[0] != "OK":
                    raise RuntimeError(
                        f"session {sname} setup failed on {spec.path.name}: {out} | SQL: {stmt}"
                    )

        # Execute steps in permutation order. Like PostgreSQL `isolationtester`, a step that
        # blocks on a row lock stays pending in a worker thread while steps on other sessions
        # proceed (e.g. to COMMIT/ROLLBACK and unblock it or trigger a deadlock).
        import threading

        pending: dict[str, tuple[str, threading.Thread, list[tuple[str, Any]]]] = {}
        outcomes_by_step: dict[str, tuple[str, Any]] = {}

        def _finish_pending(sess_name: str) -> None:
            entry = pending.pop(sess_name, None)
            if entry is None:
                return
            p_step, th, box = entry
            th.join(timeout=15.0)
            if th.is_alive():
                raise TimeoutError(
                    f"pg_isolation step {p_step!r} (session {sess_name}) timed out waiting for lock"
                )
            outcomes_by_step[p_step] = box[0]

        for step_name in perm.steps:
            sname = spec.step_to_session[step_name]
            # Wait for any previous pending step on this same session before running the next one.
            _finish_pending(sname)
            sql = spec.sessions[sname].steps[step_name]
            box: list[tuple[str, Any]] = []

            def _run_step(
                c: Any = conns[sname], s: str = sql, out_box: list[tuple[str, Any]] = box
            ) -> None:
                out_box.append(_exec_sql(c, psycopg_mod, s))

            th = threading.Thread(target=_run_step, daemon=True)
            th.start()
            th.join(timeout=0.15)
            if th.is_alive():
                pending[sname] = (step_name, th, box)
            else:
                outcomes_by_step[step_name] = box[0]

        for sname in list(pending):
            _finish_pending(sname)

        for step_name in perm.steps:
            step_outcomes.append((step_name, outcomes_by_step[step_name]))

        for sname, sess in spec.sessions.items():
            for stmt in sess.teardown:
                _exec_sql(conns[sname], psycopg_mod, stmt)
            # Ensure no dangling uncommitted txn holds locks or snapshots.
            _exec_sql(conns[sname], psycopg_mod, "ROLLBACK")

        # Independent-connection post-commit verification.
        if perm.verifies:
            with psycopg_mod.connect(
                dsn, autocommit=True, prepare_threshold=None, row_factory=tuple_row
            ) as reader:
                for v_sql, _ in perm.verifies:
                    verify_outcomes.append((v_sql, _exec_sql(reader, psycopg_mod, v_sql)))
    finally:
        for conn in conns.values():
            conn.close()
        with psycopg_mod.connect(
            dsn, autocommit=True, prepare_threshold=None, row_factory=tuple_row
        ) as admin:
            for stmt in spec.teardown:
                _exec_sql(admin, psycopg_mod, stmt)

    return (step_outcomes, verify_outcomes)


def run_pg_isolation_suite(
    iso_dir: Path,
    psycopg_mod: Any,
    tuple_row: Any,
    pg_dsn: str,
    rizz_dsn: str,
    compare_fn: Callable[..., str | None],
    norm_rows_fn: Callable[..., list[tuple[Any, ...]]],
    suite_result: Any,
    repo_root: Path,
) -> list[SpecOutcome]:
    """Run all adapted `tests/pg_isolation/*.spec` files across `row` and `column` layouts."""
    spec_files = sorted(iso_dir.glob("*.spec"))
    parsed_specs = [parse_isolation_spec_file(p) for p in spec_files]
    all_tags = [tag for sp in parsed_specs for tag in sp.skip_tags]
    pg_regress_runner.validate_skip_tags(all_tags, repo_root)

    outcomes: list[SpecOutcome] = []
    for sp in parsed_specs:
        has_tables = any(pg_regress_runner.CREATE_TABLE_RE.match(s) for s in sp.setup)
        layouts = ["row", "column"] if has_tables else ["row"]
        so = SpecOutcome(
            file=sp.path.name,
            layouts=layouts,
            skipped=len(sp.skip_tags),
            skip_tags=[
                {"line": t.line, "category": t.category, "detail": t.detail} for t in sp.skip_tags
            ],
        )
        for layout in layouts:
            for perm in sp.permutations:
                label = f"pg_isolation/{sp.path.name}:{perm.line}/{layout}"
                rz_steps, rz_verifies = _run_permutation_on_dsn(
                    sp,
                    perm,
                    rizz_dsn,
                    psycopg_mod,
                    tuple_row,
                    column_layout=(layout == "column"),
                )
                perm_ok = True

                if perm.pg_compare:
                    pg_steps, pg_verifies = _run_permutation_on_dsn(
                        sp,
                        perm,
                        pg_dsn,
                        psycopg_mod,
                        tuple_row,
                        column_layout=False,
                    )
                    for (sn, pg_out), (_, rz_out) in zip(pg_steps, rz_steps, strict=True):
                        step_sql = sp.sessions[sp.step_to_session[sn]].steps[sn]
                        diff = compare_fn(
                            pg_out, rz_out, ordered=True, check_sqlstate=False, sql=step_sql
                        )
                        if diff is not None:
                            suite_result.fail(
                                f"{label}/{sn}",
                                f"PG16 vs RizzDB step mismatch: {diff}",
                                step_sql,
                            )
                            so.failed += 1
                            perm_ok = False
                        if sn in perm.expects:
                            allowed = perm.expects[sn]
                            if not any(match_expect_token(rz_out, tok) for tok in allowed):
                                suite_result.fail(
                                    f"{label}/{sn}",
                                    f"expected {'|'.join(allowed)}, got {rz_out}",
                                    step_sql,
                                )
                                so.failed += 1
                                perm_ok = False
                    for (vsql, pg_v), (_, rz_v) in zip(pg_verifies, rz_verifies, strict=True):
                        diff = compare_fn(pg_v, rz_v, ordered=True, check_sqlstate=False, sql=vsql)
                        if diff is not None:
                            suite_result.fail(
                                f"{label}/verify",
                                f"PG16 vs RizzDB independent-reader mismatch: {diff}",
                                vsql,
                            )
                            so.failed += 1
                            perm_ok = False
                else:
                    for sn, rz_out in rz_steps:
                        allowed = perm.expects.get(sn, ["OK"])
                        if not any(match_expect_token(rz_out, tok) for tok in allowed):
                            suite_result.fail(
                                f"{label}/{sn}",
                                f"expected {'|'.join(allowed)}, got {rz_out}",
                                sp.sessions[sp.step_to_session[sn]].steps[sn],
                            )
                            so.failed += 1
                            perm_ok = False

                for (vsql, expected_rows), (_, rz_v) in zip(
                    perm.verifies, rz_verifies, strict=True
                ):
                    if rz_v[0] != "OK":
                        suite_result.fail(
                            f"{label}/verify",
                            f"independent-reader query failed: {rz_v}",
                            vsql,
                        )
                        so.failed += 1
                        perm_ok = False
                    else:
                        want_norm = norm_rows_fn([tuple(r) for r in expected_rows], ordered=True)
                        got_norm = norm_rows_fn(rz_v[1] or [], ordered=True)
                        if got_norm != want_norm:
                            suite_result.fail(
                                f"{label}/verify",
                                f"independent-reader mismatch: expected={expected_rows} got={rz_v[1]}",
                                vsql,
                            )
                            so.failed += 1
                            perm_ok = False

                if perm_ok:
                    suite_result.ok()
                    so.passed += 1

        outcomes.append(so)
    return outcomes
