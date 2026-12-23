#!/usr/bin/env python3
"""Deterministic subsystem health and structural readiness telemetry for RizzDB.

Partitions every tracked production Rust source file across the 12 core crates into
13 disjoint architectural subsystems, strips inline `#[cfg(test|loom|shuttle)]`
modules (matching `tools/xtask/src/count.rs`), and computes reproducible metrics:

- Modularity: production LOC, files > 1,500 LOC, max file LOC, function p95 LOC,
  functions > 100 LOC, max brace nesting depth.
- DRY-ness: normalized 60-token shingle clone detection (intra-subsystem % and
  cross-subsystem %, ignoring `use ...;` import blocks), plus top clone file pairs.
- Hygiene: production `.unwrap`/`.expect`/`panic!`/`todo!`/`unimplemented!`,
  `unsafe` keywords, `#[allow(clippy::disallowed_*)]`, and direct `VfsReadFile`/
  `.open_read(` handles outside `rizzdb-log` and `rizzdb-lsm/src/files.rs`.
- Verification surface: inline + integration test LOC and a file-verified 7-column
  oracle matrix (`SimVfs`, `ENOSPC`, `Loom/Shuttle`, `Prop/Meta`, `Diff`, `Fuzz`,
  `Spill/LTM`).
- `Det-Struct` (0.0-10.0): a transparent deterministic structural index computed
  solely from the metrics above. Pair it with the human-audited BARS rubric in
  `docs/readiness-rubric.md` (which enforces the weakest-link `min` gate rule).
"""

from __future__ import annotations

import argparse
import dataclasses
import json
import math
import pathlib
import subprocess
import sys
from collections import Counter, defaultdict
from typing import Any

ROOT = pathlib.Path(__file__).resolve().parent.parent

CORE_CRATES: tuple[str, ...] = (
    "rizzdb-sync",
    "rizzdb-log",
    "rizzdb-lsm",
    "rizzdb-store",
    "rizzdb-index",
    "rizzdb-core",
    "rizzdb-txn",
    "rizzdb-sql",
    "rizzdb-exec",
    "rizzdb-query",
    "rizzdb-server",
    "rizzdb",
)

# Mirrors `SUPPORT_FILES` in `tools/xtask/src/count.rs`.
SUPPORT_FILES: frozenset[str] = frozenset(
    {
        "crates/rizzdb-log/src/state.rs",
        "crates/rizzdb-log/src/testing.rs",
        "crates/rizzdb-log/src/testing/full_state.rs",
        "crates/rizzdb-lsm/src/colscan/merge_all.rs",
        "crates/rizzdb-store/src/reference.rs",
        "crates/rizzdb-txn/src/ordered/probe.rs",
        "crates/rizzdb/src/testing.rs",
        "crates/rizzdb-txn/src/testing.rs",
        "crates/rizzdb-txn/src/testing/fuzz.rs",
        "crates/rizzdb-txn/src/testing/index_oracle.rs",
    }
)

SEG_ORCH_FILES: frozenset[str] = frozenset(
    {
        "crates/rizzdb-txn/src/bitmap_segments.rs",
        "crates/rizzdb-txn/src/json_bitmap.rs",
        "crates/rizzdb-txn/src/fts.rs",
        "crates/rizzdb-txn/src/index.rs",
        "crates/rizzdb-txn/src/index/read.rs",
        "crates/rizzdb-txn/src/facets.rs",
        "crates/rizzdb-txn/src/recovery.rs",
        "crates/rizzdb-txn/src/verify.rs",
    }
)

EXEC_SUBQ_FILES: frozenset[str] = frozenset(
    {
        "crates/rizzdb-exec/src/subquery.rs",
        "crates/rizzdb-exec/src/window.rs",
        "crates/rizzdb-exec/src/decorrelate.rs",
    }
)

WIRE_COPY_FILES: frozenset[str] = frozenset(
    {
        "crates/rizzdb-server/src/wire.rs",
        "crates/rizzdb-server/src/scram.rs",
        "crates/rizzdb-server/src/copy.rs",
    }
)

ORACLE_COLUMNS: tuple[str, ...] = (
    "sim_crash",
    "enospc",
    "loom_shuttle",
    "prop_meta",
    "diff",
    "fuzz",
    "spill_ltm",
)

ORACLE_HEADERS: dict[str, str] = {
    "sim_crash": "Sim",
    "enospc": "ENOSPC",
    "loom_shuttle": "Loom/Sh",
    "prop_meta": "Prop",
    "diff": "Diff",
    "fuzz": "Fuzz",
    "spill_ltm": "Spill",
}

RUST_KEYWORDS: frozenset[str] = frozenset(
    {
        "as",
        "async",
        "await",
        "break",
        "const",
        "continue",
        "crate",
        "dyn",
        "else",
        "enum",
        "extern",
        "false",
        "fn",
        "for",
        "if",
        "impl",
        "in",
        "let",
        "loop",
        "match",
        "mod",
        "move",
        "mut",
        "pub",
        "ref",
        "return",
        "self",
        "Self",
        "static",
        "struct",
        "super",
        "trait",
        "true",
        "type",
        "unsafe",
        "use",
        "where",
        "while",
    }
)

SHINGLE_LEN = 60
BIG_FILE_THRESHOLD = 1500
LONG_FN_THRESHOLD = 100


@dataclasses.dataclass(frozen=True)
class SubsystemDef:
    slug: str
    title: str
    # Oracle evidence paths (relative to repo root):
    # - list of paths => "Y" if all exist (verified at runtime!)
    # - None => "-" (not applicable to this subsystem)
    # - empty list => "." (applicable, currently missing / blind spot)
    oracles: dict[str, tuple[str, ...] | None]
    # Integration test crates/dirs whose LOC counts toward this subsystem's test surface.
    test_roots: tuple[str, ...]


SUBSYSTEMS: tuple[SubsystemDef, ...] = (
    SubsystemDef(
        slug="sync",
        title="Sync & Concurrency",
        oracles={
            "sim_crash": None,
            "enospc": None,
            "loom_shuttle": ("crates/rizzdb-txn/src/pipeline_loom.rs",),
            "prop_meta": None,
            "diff": None,
            "fuzz": None,
            "spill_ltm": None,
        },
        test_roots=("crates/rizzdb-sync/src",),
    ),
    SubsystemDef(
        slug="log",
        title="Log, WAL, Manifest & VFS",
        oracles={
            "sim_crash": ("crates/rizzdb-log/tests/sim_pages.rs",),
            "enospc": ("crates/rizzdb-txn/tests/fast/hostile_env.rs",),
            "loom_shuttle": None,
            "prop_meta": ("crates/rizzdb-log/tests/suite",),
            "diff": None,
            "fuzz": (
                "fuzz/fuzz_targets/wal_decoder.rs",
                "fuzz/fuzz_targets/manifest_decoder.rs",
                "fuzz/fuzz_targets/blob_decoder.rs",
            ),
            "spill_ltm": None,
        },
        test_roots=("crates/rizzdb-log/tests",),
    ),
    SubsystemDef(
        slug="storage",
        title="LSM & Columnar Storage",
        oracles={
            "sim_crash": ("crates/rizzdb-txn/tests/slow/persisted_crash.rs",),
            "enospc": ("crates/rizzdb-txn/tests/fast/hostile_env.rs",),
            "loom_shuttle": ("crates/rizzdb-txn/src/lsm_publish_loom.rs",),
            "prop_meta": ("crates/rizzdb-lsm/tests/fast",),
            "diff": ("crates/rizzdb-lsm/tests/diff",),
            "fuzz": ("fuzz/fuzz_targets/lsm_run.rs",),
            "spill_ltm": ("crates/rizzdb-bench/tests/resource",),
        },
        test_roots=("crates/rizzdb-lsm/tests", "crates/rizzdb-store/src"),
    ),
    SubsystemDef(
        slug="index-fmt",
        title="Index Formats & Evaluators",
        oracles={
            "sim_crash": None,
            "enospc": None,
            "loom_shuttle": None,
            "prop_meta": ("crates/rizzdb-txn/tests/fast/index_oracle.rs",),
            "diff": ("crates/rizzdb-txn/tests/diff",),
            "fuzz": (
                "fuzz/fuzz_targets/idx_decoder.rs",
                "fuzz/fuzz_targets/jbm_decoder.rs",
                "fuzz/fuzz_targets/fts_decoder.rs",
            ),
            "spill_ltm": None,
        },
        test_roots=("crates/rizzdb-index/src",),
    ),
    SubsystemDef(
        slug="core",
        title="Core Types, Values & Memory",
        oracles={
            "sim_crash": None,
            "enospc": None,
            "loom_shuttle": (),  # Blind spot: MemorySlot::set concurrent accounting
            "prop_meta": ("crates/rizzdb-core/src/types.rs",),
            "diff": ("scripts/verify-pg-compat.py",),
            "fuzz": ("fuzz/fuzz_targets/pgwire_protocol.rs",),
            "spill_ltm": ("crates/rizzdb-txn/tests/chunked_memory_bound.rs",),
        },
        test_roots=("crates/rizzdb-core/src",),
    ),
    SubsystemDef(
        slug="txn-core",
        title="Txn, MVCC, Locks & Pipeline",
        oracles={
            "sim_crash": ("crates/rizzdb-txn/src/sim_history_tests.rs",),
            "enospc": ("crates/rizzdb-txn/tests/fast/hostile_env.rs",),
            "loom_shuttle": (
                "crates/rizzdb-txn/src/pipeline_loom.rs",
                "crates/rizzdb-txn/src/lock_table_loom.rs",
                "crates/rizzdb-txn/src/shuttle_tests.rs",
            ),
            "prop_meta": ("crates/rizzdb-txn/tests/metamorphic_harness",),
            "diff": ("crates/rizzdb-txn/tests/diff",),
            "fuzz": ("fuzz/fuzz_targets/spill_decoder.rs",),
            "spill_ltm": ("crates/rizzdb-txn/tests/chunked_memory_bound.rs",),
        },
        test_roots=(
            "crates/rizzdb-txn/tests/fast/chunked_txn.rs",
            "crates/rizzdb-txn/tests/fast/row_locks.rs",
            "crates/rizzdb-txn/tests/fast/transactional_ddl.rs",
            "crates/rizzdb-txn/tests/fast/stateful_sequence.rs",
            "crates/rizzdb-txn/tests/fast/index_build.rs",
            "crates/rizzdb-txn/tests/chunked_memory_bound.rs",
            "crates/rizzdb-txn/tests/metamorphic_harness",
            "crates/rizzdb-txn/tests/diff",
        ),
    ),
    SubsystemDef(
        slug="seg-orch",
        title="Derived .seg Orch & Recovery",
        oracles={
            "sim_crash": ("crates/rizzdb-txn/tests/fast/persisted_recovery.rs",),
            "enospc": (),  # Blind spot: ENOSPC only tested for FTS, not Bitmap/JsonBitmap
            "loom_shuttle": (),  # Blind spot: no Shuttle/fault test for post-commit .seg build/close
            "prop_meta": ("crates/rizzdb-txn/tests/fast/verify_scrub.rs",),
            "diff": ("crates/rizzdb-txn/tests/fast/index_oracle.rs",),
            "fuzz": (
                "fuzz/fuzz_targets/jbm_decoder.rs",
                "fuzz/fuzz_targets/fts_decoder.rs",
            ),
            "spill_ltm": (),  # Blind spot: .seg FD caps not tested in open_run_files.rs
        },
        test_roots=(
            "crates/rizzdb-txn/tests/fast/bitmap_segments.rs",
            "crates/rizzdb-txn/tests/fast/json_bitmap_segments.rs",
            "crates/rizzdb-txn/tests/fast/fts_segments.rs",
            "crates/rizzdb-txn/tests/fast/verify_scrub.rs",
            "crates/rizzdb-txn/tests/fast/persisted_recovery.rs",
            "crates/rizzdb-txn/tests/fast/recovery_v2.rs",
        ),
    ),
    SubsystemDef(
        slug="sql",
        title="SQL Frontend, Parser & Binder",
        oracles={
            "sim_crash": None,
            "enospc": None,
            "loom_shuttle": None,
            "prop_meta": ("scripts/sqlancer_oracles.py",),
            "diff": ("scripts/verify-pg-compat.py",),
            "fuzz": (
                "fuzz/fuzz_targets/sql_frontend.rs",
                "fuzz/fuzz_targets/sql_structured.rs",
            ),
            "spill_ltm": None,
        },
        test_roots=("crates/rizzdb-sql/src",),
    ),
    SubsystemDef(
        slug="exec-core",
        title="Exec Core (Scan/Join/Agg/Vec)",
        oracles={
            "sim_crash": None,
            "enospc": None,
            "loom_shuttle": None,
            "prop_meta": ("scripts/sqlancer_oracles.py",),
            "diff": ("crates/rizzdb-query/tests/sql_oracle_harness",),
            "fuzz": ("fuzz/fuzz_targets/sql_structured.rs",),
            "spill_ltm": ("crates/rizzdb-query/tests/spill_oracle_harness",),
        },
        test_roots=(
            "crates/rizzdb-exec/src/tests.rs",
            "crates/rizzdb-query/tests/spill_oracle_harness",
            "crates/rizzdb-query/tests/sql_oracle_harness",
        ),
    ),
    SubsystemDef(
        slug="exec-subq",
        title="Exec Subqueries, CTE & Window",
        oracles={
            "sim_crash": None,
            "enospc": None,
            "loom_shuttle": None,
            "prop_meta": (),  # Blind spot: SQLancer/SQLsmith omit windows, recursive CTEs, CTE DAGs
            "diff": ("scripts/verify-pg-compat.py",),
            "fuzz": (),  # Blind spot: structured fuzzer does not stress CTE DAGs/windows
            "spill_ltm": (),  # Blind spot: spill_oracle_harness omits Window/WithRecursive/Correlated
        },
        test_roots=(
            "crates/rizzdb-query/tests/fast/sql/subqueries.rs",
            "crates/rizzdb-query/tests/fast/sql/windows.rs",
        ),
    ),
    SubsystemDef(
        slug="query",
        title="Query, Session, DDL & Catalog",
        oracles={
            "sim_crash": None,
            "enospc": None,
            "loom_shuttle": None,
            "prop_meta": ("crates/rizzdb-query/tests/fast",),
            "diff": ("scripts/verify-pg-compat.py",),
            "fuzz": ("fuzz/fuzz_targets/sql_structured.rs",),
            "spill_ltm": ("crates/rizzdb-query/tests/spill_oracle_harness",),
        },
        test_roots=("crates/rizzdb-query/tests/fast", "crates/rizzdb-query/tests/diff"),
    ),
    SubsystemDef(
        slug="wire-copy",
        title="pgwire Framing, SCRAM & COPY",
        oracles={
            "sim_crash": None,
            "enospc": None,
            "loom_shuttle": None,
            "prop_meta": ("crates/rizzdb-server/tests/suite",),
            "diff": ("scripts/verify-pg-compat.py",),
            "fuzz": ("fuzz/fuzz_targets/pgwire_protocol.rs",),
            "spill_ltm": None,
        },
        test_roots=("crates/rizzdb-server/tests/suite",),
    ),
    SubsystemDef(
        slug="server-ops",
        title="Server Runtime, Proto & Facade",
        oracles={
            "sim_crash": None,
            "enospc": None,
            "loom_shuttle": None,
            "prop_meta": ("crates/rizzdb-server/tests/suite",),
            "diff": ("scripts/verify-pg-compat.py",),
            "fuzz": ("fuzz/fuzz_targets/pgwire_protocol.rs",),
            "spill_ltm": (),  # Blind spot: portal max_rows > 0 streaming / embedded memory bounds
        },
        test_roots=("crates/rizzdb/tests/suite",),
    ),
)

SUBSYSTEM_BY_SLUG: dict[str, SubsystemDef] = {s.slug: s for s in SUBSYSTEMS}


def is_test_named(rel: str) -> bool:
    """Match `tools/xtask/src/count.rs::is_test_named`."""
    parts = rel.split("/")
    if len(parts) < 4 or parts[2] != "src":
        return False
    dirs, base = parts[3:-1], parts[-1]
    return base.endswith(("tests.rs", "_loom.rs")) or any(
        d.startswith("loom_") or d == "tests" for d in dirs
    )


def classify_subsystem(rel: str) -> str | None:
    """Map a tracked production `.rs` path under a core crate to its subsystem slug."""
    parts = rel.split("/")
    if len(parts) < 4 or parts[0] != "crates" or parts[2] != "src":
        return None
    crate = parts[1]
    if crate not in CORE_CRATES:
        return None
    if crate == "rizzdb-sync":
        return "sync"
    if crate == "rizzdb-log":
        return "log"
    if crate in ("rizzdb-lsm", "rizzdb-store"):
        return "storage"
    if crate == "rizzdb-index":
        return "index-fmt"
    if crate == "rizzdb-core":
        return "core"
    if crate == "rizzdb-txn":
        return "seg-orch" if rel in SEG_ORCH_FILES else "txn-core"
    if crate == "rizzdb-sql":
        return "sql"
    if crate == "rizzdb-exec":
        return "exec-subq" if rel in EXEC_SUBQ_FILES else "exec-core"
    if crate == "rizzdb-query":
        return "query"
    if crate == "rizzdb-server":
        return "wire-copy" if rel in WIRE_COPY_FILES else "server-ops"
    if crate == "rizzdb":
        return "server-ops"
    return None


def git_tracked_rs(root: pathlib.Path) -> list[str]:
    proc = subprocess.run(
        ["git", "ls-files", "--", "crates/**/*.rs", "crates/*.rs"],
        cwd=root,
        check=True,
        capture_output=True,
        text=True,
    )
    return [line for line in proc.stdout.splitlines() if line and (root / line).is_file()]


def collect_test_named_files(tracked: list[str]) -> set[str]:
    """Match `tools/xtask/src/count.rs::test_files` (including nested module dirs)."""
    found = {f for f in tracked if is_test_named(f)}
    while True:
        dirs = []
        for f in found:
            if f.endswith("/mod.rs"):
                stem = f[: -len("/mod.rs")]
            elif f.endswith(".rs"):
                stem = f[: -len(".rs")]
            else:
                stem = f
            dirs.append(f"{stem}/")
        more = {f for f in tracked if f not in found and any(f.startswith(d) for d in dirs)}
        if not more:
            return found
        found |= more


@dataclasses.dataclass(frozen=True)
class Token:
    kind: str  # "ident", "lit", "punct"
    text: str
    line: int


def tokenize_rust(source: str) -> list[Token]:
    """Lightweight deterministic Rust lexer that strips comments & string bodies."""
    tokens: list[Token] = []
    n = len(source)
    i = 0
    line = 1
    while i < n:
        ch = source[i]
        if ch in " \t\r":
            i += 1
            continue
        if ch == "\n":
            line += 1
            i += 1
            continue
        # Line comment
        if ch == "/" and i + 1 < n and source[i + 1] == "/":
            nl = source.find("\n", i + 2)
            if nl == -1:
                break
            i = nl + 1
            line += 1
            continue
        # Nested block comment
        if ch == "/" and i + 1 < n and source[i + 1] == "*":
            depth = 1
            i += 2
            while i < n and depth > 0:
                c = source[i]
                if c == "\n":
                    line += 1
                    i += 1
                elif c == "/" and i + 1 < n and source[i + 1] == "*":
                    depth += 1
                    i += 2
                elif c == "*" and i + 1 < n and source[i + 1] == "/":
                    depth -= 1
                    i += 2
                else:
                    i += 1
            continue
        # Raw strings: r"...", r#"..."#, br"...", cr"..."
        if ch in ("r", "b", "c"):
            j = i
            if ch in ("b", "c") and j + 1 < n and source[j + 1] == "r":
                j += 1
            if source[j] == "r":
                k = j + 1
                while k < n and source[k] == "#":
                    k += 1
                if k < n and source[k] == '"':
                    hashes = k - (j + 1)
                    start_line = line
                    end_delim = '"' + ("#" * hashes)
                    pos = source.find(end_delim, k + 1)
                    if pos == -1:
                        line += source.count("\n", k + 1)
                        i = n
                    else:
                        line += source.count("\n", k + 1, pos + len(end_delim))
                        i = pos + len(end_delim)
                    tokens.append(Token("lit", "LIT", start_line))
                    continue
        # Byte/C normal string literals: b"...", c"..."
        if ch in ("b", "c") and i + 1 < n and source[i + 1] == '"':
            start_line = line
            i += 2
            while i < n:
                c = source[i]
                if c == "\\":
                    if i + 1 < n and source[i + 1] == "\n":
                        line += 1
                    i += 2
                    continue
                if c == "\n":
                    line += 1
                if c == '"':
                    i += 1
                    break
                i += 1
            tokens.append(Token("lit", "LIT", start_line))
            continue
        # Byte char literal: b'x'
        if ch == "b" and i + 1 < n and source[i + 1] == "'":
            start_line = line
            i += 2
            while i < n:
                c = source[i]
                if c == "\\":
                    i += 2
                    continue
                if c == "\n":
                    line += 1
                if c == "'":
                    i += 1
                    break
                i += 1
            tokens.append(Token("lit", "LIT", start_line))
            continue
        # Normal string literal
        if ch == '"':
            start_line = line
            i += 1
            while i < n:
                c = source[i]
                if c == "\\":
                    if i + 1 < n and source[i + 1] == "\n":
                        line += 1
                    i += 2
                    continue
                if c == "\n":
                    line += 1
                if c == '"':
                    i += 1
                    break
                i += 1
            tokens.append(Token("lit", "LIT", start_line))
            continue
        # Char literal vs lifetime: 'a' / '\n' / '\x7f' / '\u{...}' vs 'a
        if ch == "'":
            start_line = line
            if i + 1 < n and source[i + 1] == "\\":
                i += 2
                while i < n and source[i] != "'" and source[i] != "\n":
                    i += 1
                if i < n and source[i] == "'":
                    i += 1
                tokens.append(Token("lit", "LIT", start_line))
                continue
            if i + 2 < n and source[i + 2] == "'":
                if source[i + 1] == "\n":
                    line += 1
                i += 3
                tokens.append(Token("lit", "LIT", start_line))
                continue
            # Lifetime
            j = i + 1
            while j < n and (source[j].isalnum() or source[j] == "_"):
                j += 1
            tokens.append(Token("punct", "'", start_line))
            if j > i + 1:
                tokens.append(Token("ident", source[i + 1 : j], start_line))
            i = j
            continue
        # Raw identifier r#ident
        if (
            ch == "r"
            and i + 2 < n
            and source[i + 1] == "#"
            and (source[i + 2].isalpha() or source[i + 2] == "_")
        ):
            j = i + 2
            while j < n and (source[j].isalnum() or source[j] == "_"):
                j += 1
            tokens.append(Token("ident", source[i + 2 : j], line))
            i = j
            continue
        # Identifier
        if ch.isalpha() or ch == "_":
            j = i + 1
            while j < n and (source[j].isalnum() or source[j] == "_"):
                j += 1
            tokens.append(Token("ident", source[i:j], line))
            i = j
            continue
        # Number literal
        if ch.isdigit():
            j = i + 1
            while j < n and (source[j].isalnum() or source[j] == "_"):
                j += 1
            if j + 1 < n and source[j] == "." and source[j + 1].isdigit():
                j += 2
                while j < n and (source[j].isalnum() or source[j] == "_"):
                    j += 1
            tokens.append(Token("lit", "LIT", line))
            i = j
            continue
        # Multi-char punctuation
        if i + 1 < n and source[i : i + 2] in (
            "::",
            "->",
            "=>",
            "..",
            "==",
            "!=",
            "<=",
            ">=",
            "&&",
            "||",
            "<<",
            ">>",
            "+=",
            "-=",
            "*=",
            "/=",
        ):
            tokens.append(Token("punct", source[i : i + 2], line))
            i += 2
            continue
        tokens.append(Token("punct", ch, line))
        i += 1
    return tokens


def _match_close(tokens: list[Token], open_idx: int, open_ch: str, close_ch: str) -> int:
    depth = 0
    for idx in range(open_idx, len(tokens)):
        t = tokens[idx]
        if t.kind == "punct":
            if t.text == open_ch:
                depth += 1
            elif t.text == close_ch:
                depth -= 1
                if depth == 0:
                    return idx
    return len(tokens) - 1


def _cfg_names_test_outside_not(tokens: list[Token], start: int, end: int) -> bool:
    """Return True if a `cfg(...)` token slice names `test`, `loom`, or `shuttle` outside `not(...)`."""
    idx = start
    while idx < end:
        t = tokens[idx]
        if t.kind == "ident" and t.text == "not" and idx + 1 < end and tokens[idx + 1].text == "(":
            idx = _match_close(tokens, idx + 1, "(", ")") + 1
            continue
        if (
            t.kind == "ident"
            and t.text in ("test", "loom", "shuttle")
            and (idx == start or tokens[idx - 1].text != "=")
        ):
            return True
        idx += 1
    return False


def find_inline_test_token_ranges(tokens: list[Token]) -> list[tuple[int, int]]:
    """Return inclusive `(tok_start, tok_end)` ranges for `#[cfg(test|loom|shuttle)] mod ... { ... }`."""
    ranges: list[tuple[int, int]] = []
    n = len(tokens)
    i = 0
    while i < n:
        # Look for outer attribute `#[`
        if (
            tokens[i].kind == "punct"
            and tokens[i].text == "#"
            and i + 1 < n
            and tokens[i + 1].text == "["
        ):
            attr_start = i
            has_test_cfg = False
            j = i
            while j + 1 < n and tokens[j].text == "#" and tokens[j + 1].text == "[":
                close_sq = _match_close(tokens, j + 1, "[", "]")
                if (
                    j + 3 < close_sq
                    and tokens[j + 2].kind == "ident"
                    and tokens[j + 2].text == "cfg"
                    and tokens[j + 3].text == "("
                ):
                    cfg_close = _match_close(tokens, j + 3, "(", ")")
                    if _cfg_names_test_outside_not(tokens, j + 4, cfg_close):
                        has_test_cfg = True
                j = close_sq + 1
            if has_test_cfg:
                # Skip optional `pub(...)`
                k = j
                if k < n and tokens[k].kind == "ident" and tokens[k].text == "pub":
                    k += 1
                    if k < n and tokens[k].text == "(":
                        k = _match_close(tokens, k, "(", ")") + 1
                if (
                    k + 2 < n
                    and tokens[k].kind == "ident"
                    and tokens[k].text == "mod"
                    and tokens[k + 1].kind == "ident"
                    and tokens[k + 2].text == "{"
                ):
                    close_br = _match_close(tokens, k + 2, "{", "}")
                    ranges.append((attr_start, close_br))
                    i = close_br + 1
                    continue
            i = j
            continue
        i += 1
    return ranges


@dataclasses.dataclass
class FileMetrics:
    rel: str
    subsystem: str
    prod_loc: int
    inline_test_loc: int
    fn_locs: list[tuple[str, int, int]]  # (fn_name, start_line, code_lines)
    max_nesting: int
    panics: int
    unsafe_cnt: int
    disallowed_allows: int
    direct_vfs_handles: int
    norm_tokens: list[str]


def _extract_prod_tokens(tokens: list[Token]) -> tuple[list[Token], int]:
    test_ranges = find_inline_test_token_ranges(tokens)
    if not test_ranges:
        return tokens, 0
    test_lines: set[int] = set()
    prod_tokens: list[Token] = []
    r_idx = 0
    for idx, tok in enumerate(tokens):
        while r_idx < len(test_ranges) and idx > test_ranges[r_idx][1]:
            r_idx += 1
        if r_idx < len(test_ranges) and test_ranges[r_idx][0] <= idx <= test_ranges[r_idx][1]:
            test_lines.add(tok.line)
        else:
            prod_tokens.append(tok)
    return prod_tokens, len(test_lines)


def _strip_use_statements(tokens: list[Token]) -> list[Token]:
    """Drop top-level/block `use ...;` statements before DRY shingle extraction."""
    out: list[Token] = []
    n = len(tokens)
    i = 0
    while i < n:
        if tokens[i].kind == "ident" and tokens[i].text == "use":
            prev_ok = i == 0 or tokens[i - 1].text in (";", "{", "}", "]", "pub", ")")
            if prev_ok:
                j = i + 1
                brace = 0
                while j < n:
                    if tokens[j].text == "{":
                        brace += 1
                    elif tokens[j].text == "}":
                        brace = max(0, brace - 1)
                    elif tokens[j].text == ";" and brace == 0:
                        j += 1
                        break
                    j += 1
                i = j
                continue
        out.append(tokens[i])
        i += 1
    return out


def analyze_file(root: pathlib.Path, rel: str, subsystem: str) -> FileMetrics:
    source = (root / rel).read_text(encoding="utf-8", errors="replace")
    all_tokens = tokenize_rust(source)
    prod_tokens, inline_test_loc = _extract_prod_tokens(all_tokens)
    prod_lines = {t.line for t in prod_tokens}

    # Walk production tokens for functions, nesting, panics, unsafe, allows, direct VFS handles.
    fn_locs: list[tuple[str, int, int]] = []
    max_nesting = 0
    cur_depth = 0
    panics = 0
    unsafe_cnt = 0
    disallowed_allows = 0
    direct_vfs_handles = 0
    count_vfs = subsystem != "log" and rel != "crates/rizzdb-lsm/src/files.rs"

    n = len(prod_tokens)
    i = 0
    while i < n:
        t = prod_tokens[i]
        if t.kind == "punct":
            if t.text == "{":
                cur_depth += 1
                max_nesting = max(max_nesting, cur_depth)
            elif t.text == "}":
                cur_depth = max(0, cur_depth - 1)
            elif t.text == "#" and i + 1 < n and prod_tokens[i + 1].text == "[":
                close_sq = _match_close(prod_tokens, i + 1, "[", "]")
                if (
                    i + 2 < close_sq
                    and prod_tokens[i + 2].kind == "ident"
                    and prod_tokens[i + 2].text == "allow"
                ):
                    attr_txt = "".join(tok.text for tok in prod_tokens[i + 2 : close_sq])
                    if "disallowed_" in attr_txt:
                        disallowed_allows += 1
        elif t.kind == "ident":
            if t.text == "unsafe":
                unsafe_cnt += 1
            elif t.text in ("unwrap", "expect"):
                if (
                    i > 0
                    and prod_tokens[i - 1].text == "."
                    and i + 1 < n
                    and prod_tokens[i + 1].text == "("
                ):
                    panics += 1
            elif t.text in ("panic", "todo", "unimplemented"):
                if i + 1 < n and prod_tokens[i + 1].text == "!":
                    panics += 1
            elif count_vfs and t.text == "VfsReadFile":
                direct_vfs_handles += 1
            elif count_vfs and t.text == "open_read":
                if (
                    i > 0
                    and prod_tokens[i - 1].text == "."
                    and i + 1 < n
                    and prod_tokens[i + 1].text == "("
                ):
                    direct_vfs_handles += 1
            elif t.text == "fn" and i + 1 < n and prod_tokens[i + 1].kind == "ident":
                # Skip `fn(...)` function pointer types.
                fn_name = prod_tokens[i + 1].text
                fn_line = t.line
                j = i + 2
                # Find the opening `{` of the function body (or `;` for trait declarations).
                angle = 0
                paren = 0
                body_open: int | None = None
                while j < n:
                    tj = prod_tokens[j]
                    if tj.kind == "punct":
                        if tj.text == "<":
                            angle += 1
                        elif tj.text == ">":
                            angle = max(0, angle - 1)
                        elif tj.text == "(":
                            paren += 1
                        elif tj.text == ")":
                            paren = max(0, paren - 1)
                        elif tj.text == "{" and paren == 0 and angle == 0:
                            body_open = j
                            break
                        elif tj.text == ";" and paren == 0:
                            break
                    j += 1
                if body_open is not None:
                    body_close = _match_close(prod_tokens, body_open, "{", "}")
                    fn_lines = {tok.line for tok in prod_tokens[i : body_close + 1]}
                    fn_locs.append((fn_name, fn_line, len(fn_lines)))
        i += 1

    # Normalized token stream (excluding `use ...;`) for DRY clone detection.
    body_tokens = _strip_use_statements(prod_tokens)
    norm_tokens = [
        (tok.text if (tok.kind != "ident" or tok.text in RUST_KEYWORDS) else "ID")
        for tok in body_tokens
    ]

    return FileMetrics(
        rel=rel,
        subsystem=subsystem,
        prod_loc=len(prod_lines),
        inline_test_loc=inline_test_loc,
        fn_locs=fn_locs,
        max_nesting=max_nesting,
        panics=panics,
        unsafe_cnt=unsafe_cnt,
        disallowed_allows=disallowed_allows,
        direct_vfs_handles=direct_vfs_handles,
        norm_tokens=norm_tokens,
    )


def compute_clones(
    file_metrics: list[FileMetrics], shingle_len: int = SHINGLE_LEN
) -> tuple[dict[str, tuple[float, float]], list[tuple[str, str, int]]]:
    """Compute per-subsystem `(intra_dup_pct, cross_dup_pct)` and top cloned file pairs."""
    # Map normalized token string -> compact integer ID for O(N) 64-bit rolling hash.
    tok_ids: dict[str, int] = {}
    mask64 = (1 << 64) - 1
    base = 1_000_003
    pow_base = pow(base, shingle_len - 1, 1 << 64)

    # Map rolling shingle hash -> list of `(file_idx, tok_pos)`
    index: dict[int, list[tuple[int, int]]] = defaultdict(list)
    for f_idx, fm in enumerate(file_metrics):
        toks = fm.norm_tokens
        n = len(toks)
        if n < shingle_len:
            continue
        ids = [tok_ids.setdefault(t, len(tok_ids) + 1) for t in toks]
        h = 0
        for k in range(shingle_len):
            h = (h * base + ids[k]) & mask64
        index[h].append((f_idx, 0))
        for pos in range(1, n - shingle_len + 1):
            out_id = ids[pos - 1]
            in_id = ids[pos + shingle_len - 1]
            h = ((h - out_id * pow_base) * base + in_id) & mask64
            index[h].append((f_idx, pos))

    intra_marks: list[bytearray] = [bytearray(len(fm.norm_tokens)) for fm in file_metrics]
    cross_marks: list[bytearray] = [bytearray(len(fm.norm_tokens)) for fm in file_metrics]
    pair_counts: Counter[tuple[int, int]] = Counter()

    for occs in index.values():
        if len(occs) < 2:
            continue
        # Group occurrences by file and check non-overlapping spans for same-file duplicates.
        by_file: dict[int, list[int]] = defaultdict(list)
        for f_idx, pos in occs:
            by_file[f_idx].append(pos)

        subsystems_hit = {file_metrics[f_idx].subsystem for f_idx in by_file}
        is_cross = len(subsystems_hit) > 1

        # Same-file non-overlapping clone check
        valid_occs: list[tuple[int, int]] = []
        if len(by_file) > 1:
            valid_occs = occs
        else:
            only_file, positions = next(iter(by_file.items()))
            if positions[-1] - positions[0] >= shingle_len:
                valid_occs = [(only_file, p) for p in positions]
        if not valid_occs:
            continue

        # Count shared shingles between distinct file pairs (capped per shingle to avoid O(k^2)
        # blowup on tiny boilerplate occurring in >20 files).
        distinct_files = sorted(by_file.keys())
        if 2 <= len(distinct_files) <= 12:
            for a_i in range(len(distinct_files)):
                for b_i in range(a_i + 1, len(distinct_files)):
                    pair_counts[(distinct_files[a_i], distinct_files[b_i])] += 1

        # Determine intra vs cross per occurrence
        files_per_sub: dict[str, set[int]] = defaultdict(set)
        for f_idx in by_file:
            files_per_sub[file_metrics[f_idx].subsystem].add(f_idx)

        for f_idx, pos in valid_occs:
            sub = file_metrics[f_idx].subsystem
            has_intra = len(files_per_sub[sub]) > 1 or (
                len(by_file[f_idx]) > 1 and by_file[f_idx][-1] - by_file[f_idx][0] >= shingle_len
            )
            if has_intra:
                mark = intra_marks[f_idx]
                mark[pos : pos + shingle_len] = b"\x01" * shingle_len
            if is_cross:
                mark = cross_marks[f_idx]
                mark[pos : pos + shingle_len] = b"\x01" * shingle_len

    sub_totals: dict[str, int] = defaultdict(int)
    sub_intra: dict[str, int] = defaultdict(int)
    sub_cross: dict[str, int] = defaultdict(int)
    for f_idx, fm in enumerate(file_metrics):
        sub_totals[fm.subsystem] += len(fm.norm_tokens)
        sub_intra[fm.subsystem] += sum(intra_marks[f_idx])
        sub_cross[fm.subsystem] += sum(cross_marks[f_idx])

    dup_pcts: dict[str, tuple[float, float]] = {}
    for s in SUBSYSTEMS:
        tot = sub_totals.get(s.slug, 0)
        if tot == 0:
            dup_pcts[s.slug] = (0.0, 0.0)
        else:
            dup_pcts[s.slug] = (
                100.0 * sub_intra[s.slug] / tot,
                100.0 * sub_cross[s.slug] / tot,
            )

    top_pairs = [
        (file_metrics[a].rel, file_metrics[b].rel, cnt)
        for (a, b), cnt in pair_counts.most_common(12)
    ]
    return dup_pcts, top_pairs


def count_code_lines_in_path(path: pathlib.Path) -> int:
    """Count non-blank, non-`//`-comment lines in a Rust file or directory."""
    if path.is_file():
        files = [path]
    elif path.is_dir():
        files = sorted(path.rglob("*.rs"))
    else:
        return 0
    total = 0
    for f in files:
        for line in f.read_text(encoding="utf-8", errors="replace").splitlines():
            s = line.strip()
            if s and not s.startswith("//"):
                total += 1
    return total


def evaluate_oracles(root: pathlib.Path, sub: SubsystemDef) -> dict[str, str]:
    """Return per-oracle status: 'Y' (verified present), '.' (applicable gap), '-' (N/A)."""
    out: dict[str, str] = {}
    for col in ORACLE_COLUMNS:
        spec = sub.oracles[col]
        if spec is None:
            out[col] = "-"
        elif len(spec) == 0:
            out[col] = "."
        else:
            missing = [p for p in spec if not (root / p).exists()]
            if missing:
                raise RuntimeError(
                    f"health-report: stale oracle path(s) for subsystem '{sub.slug}' ({col}): {missing}"
                )
            out[col] = "Y"
    return out


def percentile(values: list[int], pct: float) -> int:
    if not values:
        return 0
    ordered = sorted(values)
    idx = min(len(ordered) - 1, max(0, math.ceil((pct / 100.0) * len(ordered)) - 1))
    return ordered[idx]


def compute_det_struct_score(
    *,
    prod_loc: int,
    big_file_loc_share: float,
    max_file_loc: int,
    fn_count: int,
    p95_fn_loc: int,
    fns_gt_100: int,
    dup_intra_pct: float,
    dup_cross_pct: float,
    panics: int,
    oracle_gaps: int,
) -> float:
    """Transparent, scale-invariant deterministic structural health index (0.0-10.0).

    Explicitly measures code modularity, DRY-ness, static panic hygiene, and oracle
    completeness — NOT semantic correctness bugs (handled by the BARS Readiness gate).
    """
    score = 10.0
    # 1. File modularity (scale-invariant share of LOC inside >1.5k LOC files + >3k penalty)
    score -= min(2.0, 2.0 * big_file_loc_share)
    if max_file_loc > 3000:
        score -= 0.5
    # 2. Function size distribution
    score -= min(1.5, 0.02 * max(0, p95_fn_loc - 60))
    if fn_count > 0 and (fns_gt_100 / fn_count) > 0.08:
        score -= 0.5
    # 3. DRY-ness (60-token normalized clones; 3% baseline tolerance for idiomatic Rust)
    dup_effective = dup_intra_pct + 0.5 * dup_cross_pct
    score -= min(3.0, 0.08 * max(0.0, dup_effective - 3.0))
    # 4. Production panic/unwrap surface density (per 10k prod LOC)
    density = (10_000.0 * panics / prod_loc) if prod_loc > 0 else 0.0
    score -= min(1.0, 0.18 * math.log2(1.0 + density))
    # 5. Applicable oracle blind spots
    score -= min(1.5, 0.50 * oracle_gaps)
    return round(max(0.0, min(10.0, score)), 1)


def build_report(root: pathlib.Path = ROOT) -> dict[str, Any]:
    tracked = git_tracked_rs(root)
    test_named = collect_test_named_files(tracked)

    unassigned: list[str] = []
    file_metrics: list[FileMetrics] = []
    test_named_loc_by_sub: dict[str, int] = defaultdict(int)

    for rel in tracked:
        parts = rel.split("/")
        if len(parts) < 4 or parts[0] != "crates" or parts[1] not in CORE_CRATES:
            continue
        if parts[2] != "src":
            continue
        if rel in SUPPORT_FILES:
            continue
        sub = classify_subsystem(rel)
        if sub is None:
            unassigned.append(rel)
            continue
        if rel in test_named:
            test_named_loc_by_sub[sub] += count_code_lines_in_path(root / rel)
            continue
        file_metrics.append(analyze_file(root, rel, sub))

    if unassigned:
        raise RuntimeError(f"health-report: unassigned core source files: {unassigned}")

    dup_pcts, top_pairs = compute_clones(file_metrics)

    by_sub: dict[str, list[FileMetrics]] = defaultdict(list)
    for fm in file_metrics:
        by_sub[fm.subsystem].append(fm)

    rows: list[dict[str, Any]] = []
    for sub in SUBSYSTEMS:
        fms = by_sub.get(sub.slug, [])
        prod_loc = sum(f.prod_loc for f in fms)
        inline_test_loc = sum(f.inline_test_loc for f in fms)
        ext_test_loc = sum(
            count_code_lines_in_path(root / tr)
            for tr in sub.test_roots
            if not tr.endswith("/src") and (root / tr).exists()
        )
        test_loc = inline_test_loc + test_named_loc_by_sub.get(sub.slug, 0) + ext_test_loc
        big_files = sum(1 for f in fms if f.prod_loc > BIG_FILE_THRESHOLD)
        big_file_loc = sum(f.prod_loc for f in fms if f.prod_loc > BIG_FILE_THRESHOLD)
        big_file_loc_share = (big_file_loc / prod_loc) if prod_loc else 0.0
        max_fm = max(fms, key=lambda f: f.prod_loc) if fms else None
        all_fns = [(f.rel, fn_name, ln, cnt) for f in fms for (fn_name, ln, cnt) in f.fn_locs]
        fn_lengths = [cnt for (_, _, _, cnt) in all_fns]
        p95_fn = percentile(fn_lengths, 95.0)
        fns_gt_100 = sum(1 for c in fn_lengths if c > LONG_FN_THRESHOLD)
        max_nesting = max((f.max_nesting for f in fms), default=0)
        panics = sum(f.panics for f in fms)
        unsafe_cnt = sum(f.unsafe_cnt for f in fms)
        disallowed_allows = sum(f.disallowed_allows for f in fms)
        direct_vfs_handles = sum(f.direct_vfs_handles for f in fms)
        dup_intra, dup_cross = dup_pcts[sub.slug]
        oracles = evaluate_oracles(root, sub)
        oracle_gaps = sum(1 for v in oracles.values() if v == ".")

        det_struct = compute_det_struct_score(
            prod_loc=prod_loc,
            big_file_loc_share=big_file_loc_share,
            max_file_loc=max_fm.prod_loc if max_fm else 0,
            fn_count=len(all_fns),
            p95_fn_loc=p95_fn,
            fns_gt_100=fns_gt_100,
            dup_intra_pct=dup_intra,
            dup_cross_pct=dup_cross,
            panics=panics,
            oracle_gaps=oracle_gaps,
        )

        rows.append(
            {
                "slug": sub.slug,
                "title": sub.title,
                "files": len(fms),
                "prod_loc": prod_loc,
                "test_loc": test_loc,
                "test_ratio": round(test_loc / prod_loc, 2) if prod_loc else 0.0,
                "big_files": big_files,
                "max_file_loc": max_fm.prod_loc if max_fm else 0,
                "max_file_rel": max_fm.rel if max_fm else "",
                "fns": len(all_fns),
                "p95_fn_loc": p95_fn,
                "fns_gt_100": fns_gt_100,
                "max_nesting": max_nesting,
                "dup_intra_pct": round(dup_intra, 1),
                "dup_cross_pct": round(dup_cross, 1),
                "panics": panics,
                "unsafe": unsafe_cnt,
                "disallowed_allows": disallowed_allows,
                "direct_vfs_handles": direct_vfs_handles,
                "oracles": oracles,
                "oracle_gaps": oracle_gaps,
                "det_struct": det_struct,
                "top_files": [
                    {"rel": f.rel, "prod_loc": f.prod_loc, "panics": f.panics}
                    for f in sorted(fms, key=lambda x: x.prod_loc, reverse=True)[:5]
                ],
                "top_fns": [
                    {"rel": r, "name": nm, "line": ln, "loc": c}
                    for (r, nm, ln, c) in sorted(all_fns, key=lambda x: x[3], reverse=True)[:5]
                ],
            }
        )

    totals = {
        "files": sum(r["files"] for r in rows),
        "prod_loc": sum(r["prod_loc"] for r in rows),
        "big_files": sum(r["big_files"] for r in rows),
        "fns": sum(r["fns"] for r in rows),
        "fns_gt_100": sum(r["fns_gt_100"] for r in rows),
        "panics": sum(r["panics"] for r in rows),
        "unsafe": sum(r["unsafe"] for r in rows),
        "disallowed_allows": sum(r["disallowed_allows"] for r in rows),
        "direct_vfs_handles": sum(r["direct_vfs_handles"] for r in rows),
        "oracle_gaps": sum(r["oracle_gaps"] for r in rows),
    }

    return {
        "subsystems": rows,
        "top_clone_pairs": [
            {"file_a": a, "file_b": b, "shared_shingles": c} for (a, b, c) in top_pairs
        ],
        "totals": totals,
    }


def format_markdown(report: dict[str, Any], *, subsystem_filter: str | None = None) -> str:
    lines: list[str] = []
    rows = report["subsystems"]
    if subsystem_filter is not None:
        rows = [r for r in rows if r["slug"] == subsystem_filter]
        if not rows:
            valid = ", ".join(s.slug for s in SUBSYSTEMS)
            raise RuntimeError(f"unknown subsystem '{subsystem_filter}' (valid: {valid})")

    lines.append("### Subsystem Deterministic Health Report")
    lines.append("")
    lines.append(
        "| Subsystem | Prod LOC | Files (>1.5k) | Max file | fn p95 (>100) | Dup intra/cross % | Panics | VFS Hdl | Oracle gaps | Det-Struct |"
    )
    lines.append("| --- | ---: | :---: | --- | :---: | :---: | ---: | ---: | :---: | :---: |")
    for r in rows:
        max_name = pathlib.Path(r["max_file_rel"]).name if r["max_file_rel"] else "-"
        lines.append(
            f"| `{r['slug']}` {r['title']} | {r['prod_loc']:,} | {r['files']} ({r['big_files']}) "
            f"| {r['max_file_loc']:,} `{max_name}` | {r['p95_fn_loc']} ({r['fns_gt_100']}) "
            f"| {r['dup_intra_pct']:.1f}% / {r['dup_cross_pct']:.1f}% "
            f"| {r['panics']} | {r['direct_vfs_handles']} | {r['oracle_gaps']} | **{r['det_struct']:.1f}** |"
        )

    if subsystem_filter is None:
        t = report["totals"]
        lines.append(
            f"| **TOTAL (12 core crates)** | **{t['prod_loc']:,}** | **{t['files']} ({t['big_files']})** "
            f"| — | **— ({t['fns_gt_100']})** | — | **{t['panics']}** | **{t['direct_vfs_handles']}** | **{t['oracle_gaps']}** | — |"
        )
        lines.append("")
        lines.append("### Oracle Coverage Matrix (`Y` verified, `.` applicable gap, `-` N/A)")
        lines.append("")
        hdr = " | ".join(ORACLE_HEADERS[c] for c in ORACLE_COLUMNS)
        sep = " | ".join(":---:" for _ in ORACLE_COLUMNS)
        lines.append(f"| Subsystem | {hdr} |")
        lines.append(f"| --- | {sep} |")
        for r in rows:
            vals = " | ".join(r["oracles"][c] for c in ORACLE_COLUMNS)
            lines.append(f"| `{r['slug']}` | {vals} |")

        if report["top_clone_pairs"]:
            lines.append("")
            lines.append("### Top Duplicated Production File Pairs (60-token normalized shingles)")
            lines.append("")
            lines.append("| File A | File B | Shared shingles |")
            lines.append("| --- | --- | ---: |")
            for p in report["top_clone_pairs"]:
                lines.append(f"| `{p['file_a']}` | `{p['file_b']}` | {p['shared_shingles']:,} |")
    else:
        r = rows[0]
        lines.append("")
        lines.append(f"#### Largest production files in `{r['slug']}`")
        for f in r["top_files"]:
            lines.append(
                f"- `{f['rel']}` — {f['prod_loc']:,} LOC ({f['panics']} panic/unwrap sites)"
            )
        lines.append("")
        lines.append(f"#### Longest production functions in `{r['slug']}`")
        for fn in r["top_fns"]:
            lines.append(f"- `{fn['rel']}:{fn['line']}` `{fn['name']}` — {fn['loc']} LOC")

    return "\n".join(lines)


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        description="Compute deterministic subsystem health & DRY/oracle telemetry across RizzDB."
    )
    p.add_argument("--json", action="store_true", help="Emit machine-readable JSON.")
    p.add_argument(
        "--subsystem",
        default=None,
        help="Show detailed breakdown for one subsystem slug (e.g. seg-orch, exec-subq).",
    )
    p.add_argument(
        "--check-coverage",
        action="store_true",
        help="Verify 100% core production file assignment and valid oracle paths, then exit 0.",
    )
    return p


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    try:
        report = build_report(ROOT)
        if args.check_coverage:
            t = report["totals"]
            print(
                f"health-report: ok ({len(SUBSYSTEMS)} subsystems, {t['files']} prod files, "
                f"{t['prod_loc']:,} prod LOC, 0 unassigned, all oracle paths verified)"
            )
            return 0
        if args.json:
            print(json.dumps(report, indent=2, sort_keys=True))
            return 0
        print(format_markdown(report, subsystem_filter=args.subsystem))
        return 0
    except RuntimeError as exc:
        print(str(exc), file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
