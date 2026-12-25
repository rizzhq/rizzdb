#!/usr/bin/env python3
"""Shallow-clone open-source databases used as design references into refs/ (gitignored).
Re-running updates existing clones. See docs/project/references.md for what to study in each.
A repository that fails to clone is reported and skipped, so one unreachable upstream does not
fail the cloud environment's setup script.
"""

from __future__ import annotations

import argparse
import shutil
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
WORKERS = 6

REPOS = [
    ("postgres", "https://github.com/postgres/postgres.git"),
    ("sqlite", "https://github.com/sqlite/sqlite.git"),
    ("datafusion", "https://github.com/apache/datafusion.git"),
    ("duckdb", "https://github.com/duckdb/duckdb.git"),
    ("leveldb", "https://github.com/google/leveldb.git"),
    ("toydb", "https://github.com/erikgrinaker/toydb.git"),
    ("redb", "https://github.com/cberner/redb.git"),
    ("tigerbeetle", "https://github.com/tigerbeetle/tigerbeetle.git"),
    ("roaring-rs", "https://github.com/RoaringBitmap/roaring-rs.git"),
    ("tikv", "https://github.com/tikv/tikv.git"),
    ("tiflash", "https://github.com/pingcap/tiflash.git"),
    ("rocksdb", "https://github.com/facebook/rocksdb.git"),
    ("arrow-rs", "https://github.com/apache/arrow-rs.git"),
    ("sqlparser-rs", "https://github.com/apache/datafusion-sqlparser-rs.git"),
    ("sqllogictest-rs", "https://github.com/risinglightdb/sqllogictest-rs.git"),
    ("pgwire", "https://github.com/sunng87/pgwire.git"),
    ("clickhouse", "https://github.com/ClickHouse/ClickHouse.git"),
    ("tantivy", "https://github.com/quickwit-oss/tantivy.git"),
    ("meilisearch", "https://github.com/meilisearch/meilisearch.git"),
    ("mysql", "https://github.com/mysql/mysql-server.git"),
    ("fsst", "https://github.com/cwida/fsst.git"),
    ("lucene", "https://github.com/apache/lucene.git"),
    ("victoriametrics", "https://github.com/VictoriaMetrics/VictoriaMetrics.git"),
    ("pebble", "https://github.com/cockroachdb/pebble.git"),
    ("cockroach", "https://github.com/cockroachdb/cockroach.git"),
    ("sqlancer", "https://github.com/sqlancer/sqlancer.git"),
    ("foundationdb", "https://github.com/apple/foundationdb.git"),
    ("pgbouncer", "https://github.com/pgbouncer/pgbouncer.git"),
    ("cloudnative-pg", "https://github.com/cloudnative-pg/cloudnative-pg.git"),
    ("pgvector", "https://github.com/pgvector/pgvector.git"),
    ("qdrant", "https://github.com/qdrant/qdrant.git"),
    ("lance", "https://github.com/lance-format/lance.git"),
    ("turso", "https://github.com/tursodatabase/turso.git"),
    ("paradedb", "https://github.com/paradedb/paradedb.git"),
    ("pg_duckdb", "https://github.com/duckdb/pg_duckdb.git"),
]

# Giant monorepos where full checkout carries hundreds of MB of docs/tests we never read.
SPARSE_PATHS: dict[str, tuple[str, ...]] = {
    "clickhouse": ("src", "base", "programs"),
    "meilisearch": ("crates/milli", "crates/index-scheduler"),
    "mysql": ("storage/innobase", "sql/range_optimizer", "sql/join_optimizer"),
    "lucene": ("lucene/core/src/java",),
    "victoriametrics": ("lib/storage", "lib/mergeset", "lib/encoding"),
    "cockroach": (
        "pkg/sql/pgwire",
        "pkg/sql/opt",
        "pkg/sql/catalog",
        "pkg/sql/sem",
        "pkg/sql/rowenc",
        "pkg/sql/querycache",
        "pkg/internal/sqlsmith",
        "pkg/util/encoding",
        "pkg/kv/kvserver/concurrency",
    ),
    "foundationdb": ("fdbclient", "flow", "design"),
    "cloudnative-pg": ("pkg/specs", "pkg/management/postgres/webserver", "docs/src/samples"),
    "qdrant": ("lib", "src"),
    "lance": ("rust", "protos"),
    "turso": ("core", "cli", "docs"),
    "paradedb": (
        "pg_search",
        "storage",
        "planner",
        "scan",
        "index_read",
        "index_write",
        "tokenizers",
        "common",
    ),
    "pg_duckdb": ("src", "include", "sql"),
}


def git(*args: str) -> bool:
    try:
        return subprocess.run(["git", *args], check=False).returncode == 0
    except OSError as e:
        print(f"fetch-refs: git: {e}", file=sys.stderr, flush=True)
        return False


def sync_repo(refs: Path, name: str, url: str) -> bool:
    d = refs / name
    sparse = SPARSE_PATHS.get(name)
    if (d / ".git").is_dir():
        print(f"updating {name}", flush=True)
        if sparse and not git("-C", str(d), "sparse-checkout", "set", *sparse):
            return False
        fetch_args = ["-C", str(d), "fetch", "-q", "--depth", "1"]
        if sparse:
            fetch_args.append("--filter=blob:none")
        fetch_args.extend(["origin", "HEAD"])
        return git(*fetch_args) and git("-C", str(d), "reset", "-q", "--hard", "FETCH_HEAD")

    shutil.rmtree(d, ignore_errors=True)
    print(f"cloning {name}", flush=True)
    clone_args = ["clone", "-q", "--depth", "1"]
    if sparse:
        clone_args.extend(["--filter=blob:none", "--sparse"])
    clone_args.extend([url, str(d)])
    ok = git(*clone_args) and (not sparse or git("-C", str(d), "sparse-checkout", "set", *sparse))
    if not ok:
        shutil.rmtree(d, ignore_errors=True)
    return ok


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "names",
        nargs="*",
        help="Optional subset of repository names to clone or update (default: all).",
    )
    args = parser.parse_args(argv)
    by_name = dict(REPOS)
    if args.names:
        unknown = [n for n in args.names if n not in by_name]
        if unknown:
            print(
                f"fetch-refs: unknown repository name(s): {' '.join(unknown)}",
                file=sys.stderr,
                flush=True,
            )
            return 2
        selected = [(n, by_name[n]) for n in dict.fromkeys(args.names)]
    else:
        selected = list(REPOS)

    refs = ROOT / "refs"
    refs.mkdir(exist_ok=True)
    with ThreadPoolExecutor(max_workers=WORKERS) as pool:
        futures = [(name, pool.submit(sync_repo, refs, name, url)) for name, url in selected]
        failed = [name for name, fut in futures if not fut.result()]
    if failed:
        print(f"not fetched: {' '.join(failed)}", file=sys.stderr, flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
