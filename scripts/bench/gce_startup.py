#!/usr/bin/env python3
"""Startup program of a one-shot RizzDB measurement VM (docs/project/bench-gcp.md, Phase 18 spec
"Suites"). It reads its job from instance metadata, prepares the disks, installs the tools,
builds, runs one named suite of benchmark commands, uploads the run directory to Cloud Storage
after every command and deletes the VM.

The deployed gateway's bootstrap runs `scripts/bench/gce-startup.sh`, a shim that only starts
this file. Standard library only: the VM is a fresh Debian 12 image.

Dry run (no VM, no setup): `RIZZDB_SUITE_DRY=1 python3 gce_startup.py <suite>` prints the
suite's commands; `list` prints the suite names. Without it the program refuses to start
anywhere but a Compute Engine VM: its setup formats disks and its end deletes the instance.

Phase 30b item 12: a failure of the DuckDB side (download, SHA-256 check, load, a query, the
result export), of `fio`, of the upload or of the result cross-check fails the run at once
(`die`: failures.txt, status `failed`, uploaded, the VM deleted); a measured command that
exits non-zero is recorded and the suite goes on (status `partial`). A failing setup step
(`SetupError`) or an unexpected error also ends in status `failed` and the VM's deletion.

Layout, for the self-test `scripts/tests/gce_startup_test.py`:

- every external command starts in `run` (the test replaces it), except the `tee` behind
  run.log (`redirect_output`);
- every path and the job are fields of `Vm` (no function names /mnt or /usr/bin/time);
- the suites are data: `SUITES` maps a name to a tuple of steps, executed by `run_suite`.

The cloud resources keep the project's old name (`nexdb-*` metadata keys, /opt/nexdb, the
secret `github-nexdb-read`, the disk `nexdb-pd`): they are live.
"""

from __future__ import annotations

import base64
import contextlib
import glob
import gzip
import json
import os
import re
import resource
import shutil
import subprocess
import sys
import tempfile
import time
import traceback
from dataclasses import dataclass, field
from datetime import datetime

# P2's pinned DuckDB and the SHA-256 of its release zip (duckdb_cli-linux-amd64.zip; the hash
# P2's runs recorded in duckdb-install.txt). A new version needs its zip's hash here.
DUCKDB_VERSION = "v1.1.3"
DUCKDB_SHA256 = "efd0fccdb1a28d9ec7a6ebfcde59900068b8ba43a846c9b553c0fd2bbe4acf43"
# Current DuckDB release beside P2's pinned v1.1.3, verified by SHA-256. From v2.0.0 onward,
# DuckDB publishes Linux CLI archives as `duckdb-cli-linux-amd64.tar.gz` instead of `.zip`.
DUCKDB_CURRENT_VERSION = "v2.0.1"
DUCKDB_CURRENT_SHA256 = "b676268be4d39e4e41a904442c9796c9914e645cc085c7505f048f2c992b5eca"


def duckdb_asset_name(version: str) -> str:
    """Return the GitHub release Linux amd64 CLI archive name for `version`."""
    m = re.match(r"^v(\d+)\.", version)
    if m and int(m.group(1)) >= 2:
        return "duckdb-cli-linux-amd64.tar.gz"
    return "duckdb_cli-linux-amd64.zip"


MD = "http://metadata.google.internal/computeMetadata/v1"
# The machine's product name: "Google Compute Engine" on a Compute Engine VM.
DMI_PRODUCT = "/sys/class/dmi/id/product_name"
SECRET = "github-nexdb-read"
CLONE_URL = "https://github.com/rizzhq/rizzdb.git"
PACKAGES = ("build-essential", "git", "fio", "jq", "pkg-config", "python3", "time", "unzip")
NVME_DEVICE = "/dev/disk/by-id/google-local-nvme-ssd-0"
PD_DEVICE = "/dev/disk/by-id/google-nexdb-pd"
PREBUILT_DEST = {
    "rizzdb-experiment.gz": ("bin", "rizzdb-experiment"),
    "rizzdb-memory.gz": ("bin", "rizzdb-memory"),
    "rizzdb-sqlbench.gz": ("bin", "rizzdb-sqlbench"),
    "rizzdb-server.gz": ("bin", "rizzdb-server"),
    "rizzdb-demo-shop.gz": ("bin", "rizzdb-demo-shop"),
    "verify-rizzdb-experiment.gz": ("vbin", "rizzdb-experiment"),
}
SHA256_HEX_RE = re.compile(r"^[0-9a-f]{64}$")


@dataclass
class Vm:
    """The paths, the job (from instance metadata) and the state of one run. The defaults are
    the VM's; the self-test points every path into a scratch directory."""

    repo: str = "/opt/nexdb"
    mnt: str = "/mnt"
    out: str = "/var/rizzdb-run"
    duckdb_dir: str = "/opt"
    drop_caches: str = "/proc/sys/vm/drop_caches"
    timer: str = "/usr/bin/time"
    # Derived from the fields above unless given: the measurement build, the `verify` build
    # (shadow validator, test hooks: `correctness` and `recovery`'s ratio, Phase
    # 29a criterion 5), the profiling build, the disks' mount points, the result comparison.
    bin: str = ""
    vbin: str = ""
    prof: str = ""
    nvme: str = ""
    pd: str = ""
    compare: str = ""
    commit: str = ""
    suite: str = ""
    run: str = ""
    bucket: str = ""
    project: str = ""
    zone: str = ""
    name: str = ""
    prebuilt: bool = False
    dry: bool = False
    env: dict = field(default_factory=lambda: dict(os.environ))
    sleep: object = time.sleep
    last_rc: int = 0
    finished: bool = False

    def __post_init__(self):
        self.bin = self.bin or f"{self.repo}/target/release"
        self.vbin = self.vbin or f"{self.repo}/target/verify/release"
        self.prof = self.prof or f"{self.repo}/target/prof/release/rizzdb-experiment"
        self.nvme = self.nvme or f"{self.mnt}/nvme"
        self.pd = self.pd or f"{self.mnt}/pd"
        self.compare = self.compare or f"{self.repo}/scripts/bench/compare-results.py"

    def expand(self, text):
        """`text` with the placeholders of the suite data ({bin}, {nvme}, ...) filled in."""
        return _PLACEHOLDER.sub(lambda m: getattr(self, m.group(1)), text)


_PLACEHOLDER = re.compile(r"\{(bin|vbin|prof|mnt|nvme|pd|out)\}")


# ---- suites (data) ------------------------------------------------------------------------
#
# A suite is a tuple of steps. In a string, {bin}, {vbin}, {prof}, {mnt}, {nvme}, {pd} and
# {out} stand for the `Vm` fields of that name.


@dataclass(frozen=True)
class Env:
    """An argument read from the environment at run time, `default` if unset or empty."""

    name: str
    default: str


@dataclass(frozen=True)
class FioP50:
    """An argument: the fdatasync p50 in µs of the fio run `tag` (Phase 10 gate)."""

    tag: str


@dataclass(frozen=True)
class Cmd:
    """One measured command: its output to NAME.txt, wall time and peak RSS to NAME.time."""

    name: str
    argv: tuple


@dataclass(frozen=True)
class Fio:
    """4 KiB writes + fdatasync for 30 s on a disk; with `overwrite`, into a file written in
    full first and without fallocate, like a preallocated WAL segment."""

    disk: str
    overwrite: bool = False


@dataclass(frozen=True)
class EshopHalf:
    """The e-shop in `dir`, paced at half the closed-loop ops/s of the run `src` (Phase 18's
    protocol), with `extra` arguments (Phase 30b item 10: the seed and the seconds). With
    `ratefile`, the rate used is written to RATEFILE.txt."""

    name: str
    dir: str
    src: str
    ratefile: str = ""
    extra: tuple = ()


@dataclass(frozen=True)
class Analytics:
    """The analytics comparison at `lines` lines: eshop-analytics, the database's bytes, the
    DuckDB side and the cross-check; every file carries `suffix`."""

    lines: object
    suffix: str = ""


@dataclass(frozen=True)
class Remove:
    """Frees disk space between two commands: removes what `patterns` match. `dry` is the
    line a dry run prints."""

    dry: str
    patterns: tuple


@dataclass(frozen=True)
class PerfInstall:
    """Installs linux-perf, opens kernel symbols to it, makes the profiles' directory."""


@dataclass(frozen=True)
class ProfGate:
    """Ends the suite here (recorded in failures.txt) if the profiling build is missing."""


@dataclass(frozen=True)
class PerfText:
    """`perf ARGV` to NAME.txt: a text output of a recorded profile."""

    name: str
    argv: tuple


@dataclass(frozen=True)
class Q3Summary:
    """q3-profile-summary.txt: the Q1-Q3 warm medians of the standard and profiling builds."""


EXP = "{bin}/rizzdb-experiment"
VEXP = "{vbin}/rizzdb-experiment"
MEM = "{bin}/rizzdb-memory"
LINES = Env("RIZZDB_LINES", "10000000")
RATE = Env("RIZZDB_RATE", "180")
PACED_SECONDS = Env("RIZZDB_PACED_SECONDS", "120")


def _commit_disk(disk, suffix=""):
    """commit-disk on one disk, without and with WAL preallocation. The preallocated run is
    gated against fio's overwrite job: a preallocated WAL segment is overwritten in place, so
    fio's default job (unwritten extents converted on every write) is not comparable."""
    base = (EXP, "commit-disk", "--dir", f"{{mnt}}/{disk}/commit-disk")
    return (
        Cmd(f"commit-disk-{disk}{suffix}", (*base, "--fio-p50-us", FioP50(disk))),
        Cmd(
            f"commit-disk-prealloc-{disk}{suffix}",
            (*base, "--preallocate", "--fio-p50-us", FioP50(f"{disk}-overwrite")),
        ),
    )


FIO_GATES = (Fio("nvme"), Fio("pd"), Fio("nvme", overwrite=True), Fio("pd", overwrite=True))
# Phase 20 item 4: group commit on both disks, with and without WAL preallocation.
COMMIT_DISKS = (*FIO_GATES, *_commit_disk("nvme"), *_commit_disk("pd"))
ESHOP_NVME = Cmd("eshop-nvme", (EXP, "eshop", "--dir", "{nvme}/eshop"))
ESHOP_PACED = Cmd(
    "eshop-paced-nvme",
    (EXP, "eshop", "--dir", "{nvme}/eshop-paced", "--rate", RATE, "--seconds", PACED_SECONDS),
)
ESHOP_PACED_ANALYTICS = Cmd(ESHOP_PACED.name, (*ESHOP_PACED.argv, "--analytics-rate", "5"))
LSM_READS = Cmd("lsm-reads", (EXP, "lsm-reads", "--rows", "1000000", "--ops", "20000"))
LATENCY_REFERENCE = Cmd("latency-reference", (EXP, "latency", "--seconds", "60"))
LATENCY_LSM = Cmd("latency-lsm", (EXP, "latency", "--seconds", "60", "--storage", "lsm"))
LATENCY_LSM_INDEX = Cmd(LATENCY_LSM.name, (*LATENCY_LSM.argv, "--representations", "index"))
FACET_SEL = Cmd("facet-sel", (EXP, "facet-sel", "--rows", "1000000", "--iterations", "5"))
RECOVERY_LSM = Cmd("recovery-lsm", (VEXP, "recovery", "--storage", "lsm", "--rows", "1000000"))
RECOVERY_COLUMN = Cmd(
    "recovery-column", (VEXP, "recovery", "--storage", "column", "--rows", "1000000")
)
WA_LSM_100 = Cmd(
    "wa-lsm-100", (EXP, "latency", "--seconds", "600", "--storage", "lsm", "--commit-rate", "100")
)
EQUAL_WORK = (
    EXP,
    "latency",
    "--storage",
    "lsm",
    "--commits",
    "600000",
    "--checkpoint-commits",
    "6000",
    "--gc-commits",
    "100",
)
# Criterion 6's equal-work runs and P1's 600-s run at 100 commits/s (the runs behind
# p26-post-1..3; suite p2-wa, and the first three commands of ops-pre).
WA_RUNS = (
    Cmd("wa-eq-100", (*EQUAL_WORK, "--commit-rate", "100")),
    Cmd("wa-eq", EQUAL_WORK),
    WA_LSM_100,
)
ANALYTICS_10M = Analytics("10000000")

# Phase 21 (exits 5 and 7): the LSM read path and the CPU baseline on SimVfs (decision log
# row 4), the e-shop and the analytics comparison on NVMe.
READS = (
    LSM_READS,
    LATENCY_LSM,
    ESHOP_NVME,
    Cmd(
        "eshop-analytics",
        (
            EXP,
            "eshop-analytics",
            "--dir",
            "{nvme}/analytics",
            "--lines",
            LINES,
            "--csv",
            "{nvme}/lines.csv",
        ),
    ),
)

# Phase 24 (exits 3, 4, 5, 7): the LSM reads, the LSM commit latency, the e-shop closed loop
# and paced at 180 ops/s, and the selectivity sweep facet-sel on SimVfs. No eshop-analytics
# (spec decision 11). The same in the pre and the post runs.
FACETS = (LSM_READS, LATENCY_LSM, ESHOP_NVME, ESHOP_PACED, FACET_SEL)

# Phase 26 (exit 4, decision log row 38: equal work): the pre run p26-pre-1, and the
# criterion-6 part of the post runs. P1's 600-s run at 100 and 30 commits/s is reported beside
# the equal-work pair; lsm-reads --unsettled reads an unsettled level 0 (finding M4). All on
# SimVfs (row 4: a byte ratio).
OPS_PRE = (
    *WA_RUNS,
    Cmd(
        "wa-lsm-30", (EXP, "latency", "--seconds", "600", "--storage", "lsm", "--commit-rate", "30")
    ),
    Cmd("lsm-reads-unsettled", (*LSM_READS.argv, "--unsettled")),
    # Exit 9's recovery gate needs a pre figure; the p25b-post runs (suite columns) have none.
    Cmd("recovery-lsm-pre", RECOVERY_LSM.argv),
)

# Phase 27 item 27a/1 (exit 1): Q3's eshop-analytics run of the profiling build.
Q3 = (
    "{prof}",
    "eshop-analytics",
    "--dir",
    "{nvme}/analytics",
    "--lines",
    "10000000",
    "--reuse",
    "--only-query",
    "3",
)


def _q3_perf(k):
    data = f"{{nvme}}/perf/q3-{k}.data"
    return (
        Cmd(f"q3-perf-{k}", ("perf", "record", "-e", "cpu-clock", "-g", "-o", data, "--", *Q3)),
        PerfText(
            f"q3-perf-{k}-report",
            ("report", "-i", data, "--no-children", "--stdio", "--percent-limit", "0.5"),
        ),
        PerfText(
            f"q3-perf-{k}-report-flat",
            (
                "report",
                "-i",
                data,
                "--no-children",
                "--stdio",
                "-g",
                "none",
                "--sort",
                "dso,symbol",
            ),
        ),
        PerfText(
            f"q3-perf-{k}-annotate", ("annotate", "-i", data, "--stdio", "--percent-limit", "2")
        ),
    )


def _close_seed(seed):
    """One of the close launch's three runs (Phase 30b item 10): P2's criteria 1-3 and
    criterion 6's run at 100 commits/s, every file with the suffix -s<seed>. The e-shop's
    measured seconds are 240 (row 130: one checkpoint at full load)."""
    tail = ("--seed", str(seed), "--seconds", "240")
    return (
        *_commit_disk("nvme", f"-s{seed}"),
        *_commit_disk("pd", f"-s{seed}"),
        Cmd(f"eshop-nvme-s{seed}", (*ESHOP_NVME.argv, *tail)),
        EshopHalf(
            f"eshop-half-nvme-s{seed}",
            "{nvme}/eshop-half",
            f"eshop-nvme-s{seed}",
            f"eshop-half-rate-s{seed}",
            tail,
        ),
        Cmd(f"wa-lsm-100-s{seed}", (*WA_LSM_100.argv, "--seed", str(seed))),
    )


# The engine comparison's writing classes on the VM's disks: the session's disk
# answers a sync in 0.01 or 4 ms by the file's state, the Cloud Run job's file system is
# memory. DuckDB and ClickHouse (chDB) come from PyPI; the data (1M rows) is generated once,
# each disk gets its own databases (a writing class runs on a copy beside them).
COMPARE = "scripts/bench/compare/compare.py"
COMPARE_ENV = ("env", "RIZZDB_SQLBENCH={bin}/rizzdb-sqlbench", "python3", COMPARE)


def _compare(disk, classes):
    """The comparison's databases built on `disk`, `classes` run there, the report."""
    db, lines = f"{{{disk}}}/compare/db", f"{{out}}/compare-{disk}.jsonl"
    return (
        Cmd(
            f"compare-build-{disk}",
            (*COMPARE_ENV, "build", "--data", "{nvme}/compare/data", "--db", db),
        ),
        Cmd(
            f"compare-run-{disk}",
            (
                *COMPARE_ENV,
                "run",
                "--data",
                "{nvme}/compare/data",
                "--db",
                db,
                "--out",
                lines,
                "--classes",
                classes,
            ),
        ),
        Cmd(f"compare-report-{disk}", ("python3", COMPARE, "report", lines)),
    )


COMPARE_WRITE = (
    Fio("nvme"),
    Fio("pd"),
    Cmd("compare-pip", ("apt-get", "install", "-y", "-qq", "python3-pip")),
    Cmd(
        "compare-engines",
        ("python3", "-m", "pip", "install", "-q", "--break-system-packages", "duckdb", "chdb"),
    ),
    Cmd("compare-gen", ("python3", COMPARE, "gen", "--out", "{nvme}/compare/data")),
    *_compare("nvme", "scan,serving,write,mixed"),
    *_compare("pd", "write,mixed"),
)

# The pull-versus-push pipeline prototype (ADR-0078, experimental/rizzdb-pipeline-proto) on the
# comparison's 1M-row tables, row-primary and column-primary: per query the current engine and
# the prototype's variants, alternated within each round.
PIPELINE_PROTO = "experimental/target/release/rizzdb-pipeline-proto"
MS36_PIPELINE = (
    Cmd("compare-gen", ("python3", COMPARE, "gen", "--out", "{nvme}/compare/data")),
    Cmd(
        "compare-build-rizzdb",
        (
            *COMPARE_ENV,
            "build",
            "--data",
            "{nvme}/compare/data",
            "--db",
            "{nvme}/compare/db",
            "--engines",
            "rizzdb-row,rizzdb-column",
        ),
    ),
    Cmd(
        "pipeline-proto-build",
        (
            "cargo",
            "build",
            "--release",
            "-q",
            "--manifest-path",
            "experimental/Cargo.toml",
            "-p",
            "rizzdb-pipeline-proto",
        ),
    ),
    Cmd(
        "pipeline-proto-column",
        (PIPELINE_PROTO, "--dir", "{nvme}/compare/db/rizzdb-column", "--rounds", "15"),
    ),
    Cmd(
        "pipeline-proto-row",
        (PIPELINE_PROTO, "--dir", "{nvme}/compare/db/rizzdb-row", "--rounds", "7"),
    ),
)

# The engine switch (ADR-0079): scripts/bench-smoke.py's four suites at full scale, the build of
# ENGINE_BASE (the last commit that ran statements on the old engine) against this commit, five
# interleaved rounds each. This commit against itself comes first: what the host's order and
# directories alone make of each metric; the A/B run judges each metric past that A/A delta.
ENGINE_BASE = "507af1184415cd1de6a7744cb354e9afe15e2e8e"
ENGINE_BASE_DIR = "{nvme}/engine-base"
ENGINE_AB = (
    Cmd(
        "engine-base-worktree",
        ("git", "worktree", "add", "-f", "--detach", ENGINE_BASE_DIR, ENGINE_BASE),
    ),
    Cmd(
        "engine-base-build",
        (
            "cargo",
            "build",
            "--release",
            "-q",
            "--manifest-path",
            f"{ENGINE_BASE_DIR}/Cargo.toml",
            "-p",
            "rizzdb-bench",
            "--bin",
            "rizzdb-experiment",
            "--bin",
            "rizzdb-sqlbench",
        ),
    ),
    Cmd(
        "engine-aa",
        (
            "python3",
            "scripts/bench-smoke.py",
            "--bin-dir",
            "{bin}",
            "--baseline-bin-dir",
            "{bin}",
            "--rounds",
            "5",
            "--work",
            "{nvme}/bench-smoke-aa",
            "--save-comparison",
            "{out}/engine-aa-deltas.json",
            "--calibrate-noise",
        ),
    ),
    Cmd(
        "engine-ab",
        (
            "python3",
            "scripts/bench-smoke.py",
            "--bin-dir",
            "{bin}",
            "--baseline-bin-dir",
            f"{ENGINE_BASE_DIR}/target/release",
            "--rounds",
            "5",
            "--work",
            "{nvme}/bench-smoke",
            "--noise",
            "{out}/engine-aa-deltas.json",
        ),
    ),
)

# A profile of the engine-ab workloads at the gate's own scale: the profiling build runs
# scripts/bench-smoke.py once (every suite, its full scale) under perf record, which follows
# the script's child processes; the reports sort by command, so each binary reads apart.
PROF_BUILD = Cmd(
    "prof-build",
    (
        "env",
        "CARGO_TARGET_DIR=target/prof",
        "RUSTFLAGS=-Cforce-frame-pointers=yes",
        "CARGO_PROFILE_RELEASE_DEBUG=line-tables-only",
        "cargo",
        "build",
        "--release",
        "-q",
        "-p",
        "rizzdb-bench",
    ),
)
SMOKE_PERF = "{nvme}/perf/bench-smoke.data"
ENGINE_PROFILE = (
    PerfInstall(),
    PROF_BUILD,
    ProfGate(),
    Cmd(
        "bench-smoke-perf",
        (
            "perf",
            "record",
            "-e",
            "cpu-clock",
            "-g",
            "-o",
            SMOKE_PERF,
            "--",
            "python3",
            "scripts/bench-smoke.py",
            "--bin-dir",
            "target/prof/release",
            "--rounds",
            "1",
            "--work",
            "{nvme}/bench-smoke-prof",
        ),
    ),
    PerfText(
        "bench-smoke-perf-report",
        (
            "report",
            "-i",
            SMOKE_PERF,
            "--no-children",
            "--stdio",
            "--percent-limit",
            "0.5",
            "--sort",
            "comm,dso,symbol",
        ),
    ),
    PerfText(
        "bench-smoke-perf-report-flat",
        (
            "report",
            "-i",
            SMOKE_PERF,
            "--no-children",
            "--stdio",
            "-g",
            "none",
            "--sort",
            "comm,dso,symbol",
        ),
    ),
)

# The bitmap-index prototype (ADR-0083, experimental/rizzdb-bitmap-proto): the e-shop's facet
# queries and fts-probe's facet query on the resident index and on 1 to 64 immutable pieces,
# with a quarter, a twentieth and a hundredth of the rows rewritten by the newer pieces.
BITMAP_PROTO = "experimental/target/release/rizzdb-bitmap-proto"
MS36_BITMAP = (
    Cmd(
        "bitmap-proto-build",
        (
            "cargo",
            "build",
            "--release",
            "-q",
            "--manifest-path",
            "experimental/Cargo.toml",
            "-p",
            "rizzdb-bitmap-proto",
        ),
    ),
    Cmd(
        "bitmap-proto-25",
        (BITMAP_PROTO, "--dir", "{nvme}/bitmap-proto-25", "--rounds", "15", "--rewritten", "25"),
    ),
    Cmd(
        "bitmap-proto-5",
        (BITMAP_PROTO, "--dir", "{nvme}/bitmap-proto-5", "--rounds", "15", "--rewritten", "5"),
    ),
    Cmd(
        "bitmap-proto-1",
        (BITMAP_PROTO, "--dir", "{nvme}/bitmap-proto-1", "--rounds", "15", "--rewritten", "1"),
    ),
)

# Standing comparison table (docs/records/experiments/comparison-table.md): 4-thread OLTP vs PostgreSQL,
# 1-thread embedded vs SQLite (bundled rusqlite), and 10M order_lines analytics vs DuckDB
# (v1.5.6 default/1-thread and v1.1.3 1-thread), 3 seeds/runs each, plus per-command wall times.
STANDING = "scripts/bench/standing_table.py"
STANDING_DRIVER = "target/standing/release/rizzdb-standing-driver"
STANDING_TABLE = (
    Cmd("standing-setup", ("python3", STANDING, "setup", "--repo", ".", "--out", "{out}")),
    *(
        Cmd(
            f"standing-oltp-pg-s{s}",
            (
                "python3",
                STANDING,
                "oltp-pg",
                "--driver",
                STANDING_DRIVER,
                "--nvme",
                "{nvme}",
                "--out",
                "{out}",
                "--seed",
                str(s),
            ),
        )
        for s in (1, 2, 3)
    ),
    *(
        Cmd(
            f"standing-oltp-sqlite-s{s}",
            (
                "python3",
                STANDING,
                "oltp-sqlite",
                "--driver",
                STANDING_DRIVER,
                "--nvme",
                "{nvme}",
                "--out",
                "{out}",
                "--seed",
                str(s),
            ),
        )
        for s in (1, 2, 3)
    ),
    *(
        Cmd(
            f"standing-analytics-r{r}",
            (
                "python3",
                STANDING,
                "analytics",
                "--driver",
                STANDING_DRIVER,
                "--compare",
                "scripts/bench/compare-results.py",
                "--nvme",
                "{nvme}",
                "--out",
                "{out}",
                "--run-idx",
                str(r),
            ),
        )
        for r in (1, 2, 3)
    ),
    Cmd("standing-summary", ("python3", STANDING, "summarize", "--out", "{out}")),
)

# MS-0039 closeout measurements: exit criterion 3 (fts-write 100 B vs 100 KiB under 16 writers),
# exit criterion 2 (10M-row INSERT ... SELECT and UPDATE within the 256 MiB memory budget), and
# exit criterion 5 (four MS-0032 suites A/A + A/B against the pre-MS-0039 baseline commit).
MS39_BASE = "f7bbaa5d61ed5899c74cc53d8b7afacc4e32ed1a"
MS39_BASE_DIR = "{nvme}/ms39-base"
MS39_CLOSE = (
    Cmd(
        "fts-write",
        (EXP, "fts-write", "--dir", "{nvme}/fts-write", "--writers", "16", "--seconds", "10"),
    ),
    Cmd(
        "chunked-dml-10m",
        (
            EXP,
            "chunked-dml",
            "--dir",
            "{nvme}/chunked-dml",
            "--rows",
            "10000000",
            "--memory-budget-mib",
            "256",
        ),
    ),
    Cmd(
        "ms39-base-worktree", ("git", "worktree", "add", "-f", "--detach", MS39_BASE_DIR, MS39_BASE)
    ),
    Cmd(
        "ms39-base-build",
        (
            "cargo",
            "build",
            "--release",
            "-q",
            "--manifest-path",
            f"{MS39_BASE_DIR}/Cargo.toml",
            "-p",
            "rizzdb-bench",
            "--bin",
            "rizzdb-experiment",
            "--bin",
            "rizzdb-sqlbench",
        ),
    ),
    Cmd(
        "ms39-aa",
        (
            "python3",
            "scripts/bench-smoke.py",
            "--bin-dir",
            "{bin}",
            "--baseline-bin-dir",
            "{bin}",
            "--rounds",
            "5",
            "--work",
            "{nvme}/bench-smoke-aa",
            "--save-comparison",
            "{out}/ms39-aa-deltas.json",
            "--calibrate-noise",
        ),
    ),
    Cmd(
        "ms39-ab",
        (
            "python3",
            "scripts/bench-smoke.py",
            "--bin-dir",
            "{bin}",
            "--baseline-bin-dir",
            f"{MS39_BASE_DIR}/target/release",
            "--rounds",
            "5",
            "--work",
            "{nvme}/bench-smoke",
            "--noise",
            "{out}/ms39-aa-deltas.json",
        ),
    ),
)

# MS-0040 closeout measurements: exit criterion 3 (1M vs 10M indexed rows unclean-shutdown recovery
# with bitmap + JSON + FTS segments after 1,000 uncheckpointed commits) and exit criterion 5 (four
# MS-0032 suites A/A + A/B against activation baseline 6ee6e78).
MS40_BASE = "6ee6e7813f31df7edaa8a0c22b2d35460a7d4cc3"
MS40_BASE_DIR = "{nvme}/ms40-base"
MS40_CLOSE = (
    Cmd(
        "index-recovery-1m",
        (
            EXP,
            "index-recovery",
            "--dir",
            "{nvme}/idx-rec-1m",
            "--rows",
            "1000000",
            "--commits",
            "1000",
        ),
    ),
    Cmd(
        "index-recovery-10m",
        (
            EXP,
            "index-recovery",
            "--dir",
            "{nvme}/idx-rec-10m",
            "--rows",
            "10000000",
            "--commits",
            "1000",
        ),
    ),
    Cmd(
        "ms40-base-worktree", ("git", "worktree", "add", "-f", "--detach", MS40_BASE_DIR, MS40_BASE)
    ),
    Cmd(
        "ms40-base-build",
        (
            "cargo",
            "build",
            "--release",
            "-q",
            "--manifest-path",
            f"{MS40_BASE_DIR}/Cargo.toml",
            "-p",
            "rizzdb-bench",
            "--bin",
            "rizzdb-experiment",
            "--bin",
            "rizzdb-sqlbench",
        ),
    ),
    Cmd(
        "ms40-aa",
        (
            "python3",
            "scripts/bench-smoke.py",
            "--bin-dir",
            "{bin}",
            "--baseline-bin-dir",
            "{bin}",
            "--rounds",
            "5",
            "--work",
            "{nvme}/bench-smoke-aa",
            "--save-comparison",
            "{out}/ms40-aa-deltas.json",
            "--calibrate-noise",
        ),
    ),
    Cmd(
        "ms40-ab",
        (
            "python3",
            "scripts/bench-smoke.py",
            "--bin-dir",
            "{bin}",
            "--baseline-bin-dir",
            f"{MS40_BASE_DIR}/target/release",
            "--rounds",
            "5",
            "--work",
            "{nvme}/bench-smoke",
            "--noise",
            "{out}/ms40-aa-deltas.json",
        ),
    ),
)

# MS-0046 baseline and closeout suites: 1M catalog suite across RizzDB (column + pgwire 256 MiB),
# PostgreSQL 19, and DuckDB v1.5.6 + 1M demo-shop seed & pgwire real-workload profile, plus
# interleaved A/A + A/B bench-smoke against pre-MS-0046 baseline 16ccf46 at closeout.
MS46_BASE = "16ccf463350762fe6701dd80cdccec377e516cfd"
MS46_BASE_DIR = "{nvme}/ms46-base"
MS46_BASELINE = (
    Cmd(
        "ms46-build",
        (
            "cargo",
            "build",
            "--release",
            "-q",
            "-p",
            "rizzdb-server",
            "--bin",
            "rizzdb-server",
            "-p",
            "rizzdb-demo-shop",
            "--bin",
            "rizzdb-demo-shop",
        ),
    ),
    Cmd("ms46-setup", ("python3", "scripts/bench/catalog_bench.py", "setup-vm", "--out", "{out}")),
    Cmd(
        "ms46-catalog-1m",
        (
            "python3",
            "scripts/bench/catalog_bench.py",
            "run",
            "--rows",
            "1000000",
            "--data-dir",
            "{nvme}/catalog-1m-data",
            "--work-dir",
            "{nvme}/catalog-1m-work",
            "--engines",
            "rizzdb-column,rizzdb-pgwire,postgres,duckdb",
            "--sqlbench-bin",
            "{bin}/rizzdb-sqlbench",
            "--server-bin",
            "{bin}/rizzdb-server",
            "--duckdb-bin",
            "/opt/duckdb-current/duckdb",
            "--memory-mb",
            "256",
            "--warmups",
            "3",
            "--repeats",
            "15",
            "--out-json",
            "{out}/ms46-catalog-1m.json",
            "--out-md",
            "{out}/ms46-catalog-1m.md",
        ),
    ),
    Cmd(
        "ms46-demo-seed-1m",
        ("{bin}/rizzdb-demo-shop", "--dir", "{nvme}/demo-1m", "--scale", "xl", "--seed-only"),
    ),
    Cmd(
        "ms46-demo-profile-1m",
        (
            "python3",
            "scripts/bench/catalog_bench.py",
            "demo-profile",
            "--db-dir",
            "{nvme}/demo-1m",
            "--server-bin",
            "{bin}/rizzdb-server",
            "--memory-mb",
            "256",
            "--warmups",
            "2",
            "--repeats",
            "7",
            "--out-json",
            "{out}/ms46-demo-profile-1m.json",
            "--out-md",
            "{out}/ms46-demo-profile-1m.md",
        ),
    ),
)
MS46_CLOSE = (
    *MS46_BASELINE,
    Cmd(
        "ms46-base-worktree", ("git", "worktree", "add", "-f", "--detach", MS46_BASE_DIR, MS46_BASE)
    ),
    Cmd(
        "ms46-base-build",
        (
            "cargo",
            "build",
            "--release",
            "-q",
            "--manifest-path",
            f"{MS46_BASE_DIR}/Cargo.toml",
            "-p",
            "rizzdb-bench",
            "--bin",
            "rizzdb-experiment",
            "--bin",
            "rizzdb-sqlbench",
        ),
    ),
    Cmd(
        "ms46-aa",
        (
            "python3",
            "scripts/bench-smoke.py",
            "--bin-dir",
            "{bin}",
            "--baseline-bin-dir",
            "{bin}",
            "--rounds",
            "5",
            "--work",
            "{nvme}/bench-smoke-aa",
            "--save-comparison",
            "{out}/ms46-aa-deltas.json",
            "--calibrate-noise",
        ),
    ),
    Cmd(
        "ms46-ab",
        (
            "python3",
            "scripts/bench-smoke.py",
            "--bin-dir",
            "{bin}",
            "--baseline-bin-dir",
            f"{MS46_BASE_DIR}/target/release",
            "--rounds",
            "5",
            "--work",
            "{nvme}/bench-smoke",
            "--noise",
            "{out}/ms46-aa-deltas.json",
        ),
    ),
    Cmd(
        "ms46-demo-seed-10m",
        (
            "python3",
            "scripts/bench/catalog_bench.py",
            "demo-seed",
            "--db-dir",
            "{nvme}/demo-10m",
            "--demo-bin",
            "{bin}/rizzdb-demo-shop",
            "--scale",
            "10m",
            "--cleanup",
            "--out-json",
            "{out}/ms46-demo-seed-10m.json",
        ),
    ),
)

SUITES = {
    "compare-write": COMPARE_WRITE,
    "ms36-bitmap": MS36_BITMAP,
    "ms36-pipeline": MS36_PIPELINE,
    "ms39-close": MS39_CLOSE,
    "ms40-close": MS40_CLOSE,
    "ms46-baseline": MS46_BASELINE,
    "ms46-close": MS46_CLOSE,
    "engine-ab": ENGINE_AB,
    "engine-profile": ENGINE_PROFILE,
    "standing-table": STANDING_TABLE,
    "smoke": (
        Fio("nvme"),
        Fio("pd"),
        Cmd("commit-disk-nvme", (EXP, "commit-disk", "--dir", "{mnt}/nvme/commit-disk")),
        Cmd("commit-disk-pd", (EXP, "commit-disk", "--dir", "{mnt}/pd/commit-disk")),
    ),
    "baseline": (
        Fio("nvme"),
        Fio("pd"),
        _commit_disk("nvme")[0],
        _commit_disk("pd")[0],
        ESHOP_NVME,
        Cmd("eshop-pd", (EXP, "eshop", "--dir", "{pd}/eshop")),
        EshopHalf("eshop-paced-nvme", "{nvme}/eshop-paced", "eshop-nvme"),
        LATENCY_REFERENCE,
        LATENCY_LSM,
        Cmd("wa-lsm", (EXP, "latency", "--seconds", "600", "--storage", "lsm")),
        Cmd("wa-column", (EXP, "latency", "--seconds", "600", "--storage", "column")),
        Cmd("lsm-reads", (EXP, "lsm-reads", "--rows", "1000000")),
        RECOVERY_LSM,
        RECOVERY_COLUMN,
    ),
    # Phase 20 item 4 (exits 2, 5, 6): COMMIT_DISKS, then the e-shop closed loop and paced at
    # half its rate (as baseline).
    "commit": (
        *COMMIT_DISKS,
        ESHOP_NVME,
        EshopHalf("eshop-paced-nvme", "{nvme}/eshop-paced", "eshop-nvme"),
    ),
    "reads": READS,
    # Phase 23 (exits 8, 10, 11): reads plus the e-shop paced at a fixed rate (180 ops/s,
    # RIZZDB_RATE to override), the same in the pre and the post runs, so latencies compare at
    # equal load (Phase 21 retro). The history gate reads the paced run's service-time p99 and
    # needs >= 2000 history samples; RIZZDB_PACED_SECONDS lengthens the run if one falls short.
    "indexes": (*READS, ESHOP_PACED),
    # Phase 24b (exit 6): the pre runs use this suite unchanged. With RIZZDB_FACET_SEL_MULTI
    # set it is facets-multi (`suite_steps`).
    "facets": FACETS,
    # Phase 24b post runs (p24b-post-1..3): facets, then facet-sel --multi (one three-position
    # index per table; the pre code refuses --multi). The gateway passes no environment to
    # the VM, so this is a suite of its own.
    "facets-multi": (*FACETS, Cmd("facet-sel-multi", (*FACET_SEL.argv, "--multi"))),
    # Phase 25a (exits 3-6, 8, 9, 13): the same in the pre and the post runs. latency is
    # index-only (decision 8); the e-shop closed loop, then paced at 180 ops/s with the
    # analytics thread paced at 5 queries/s (decision 16); facet-sel; write amplification at
    # 100 commits/s; the analytics comparison with DuckDB.
    "columns": (
        LSM_READS,
        LATENCY_LSM_INDEX,
        ESHOP_NVME,
        ESHOP_PACED_ANALYTICS,
        FACET_SEL,
        WA_LSM_100,
        Analytics(LINES),
    ),
    # The analytics comparison alone, at RIZZDB_LINES lines (default 10 M).
    "analytics": (Analytics(LINES),),
    # Phase 25a (exit 9, decision log row 5): the analytics comparison at 50 M lines. The
    # gateway passes no environment to the VM, so the suite names the lines itself (row 26).
    "analytics-50m": (Analytics("50000000"),),
    "ops-pre": OPS_PRE,
    # Phase 26 post runs (p26-post-1..3; exits 4, 8, 9): ops-pre plus the no-regression runs
    # compared with p25b-post-1..3 (the same arguments as columns), and exit 8's backup-nvme
    # (item 26b/4): 20 backups of a 1 M-row LSM database under 100 commits/s on the NVMe disk,
    # a window of equal length without, a restore check. backup-pd is cut (the spec's cut-list
    # item 2: every export copies, so a second file system measures nothing new).
    "ops": (
        *OPS_PRE,
        ESHOP_NVME,
        ESHOP_PACED_ANALYTICS,
        LATENCY_LSM_INDEX,
        LSM_READS,
        # Spec note 71 (reported, not gated): six flushed rounds of updates left in level 0.
        Cmd("lsm-reads-unsettled-updates", (*LSM_READS.argv, "--unsettled-updates", "6")),
        RECOVERY_LSM,
        Cmd(
            "backup-nvme",
            (
                EXP,
                "backup",
                "--dir",
                "{nvme}/backup",
                "--dest",
                "{nvme}/backup-dest",
                "--rows",
                "1000000",
                "--commit-rate",
                "100",
                "--backups",
                "20",
            ),
        ),
    ),
    # Phase 26 lsm-reads rerun (p26-reads-1..3): after the bench's settle fix (1422cae), only
    # exit 9's lsm-reads, with ops' arguments, compared with p25b-post-1..3.
    "ops-reads": (LSM_READS,),
    # Phase 27 item 27a/1 (exit 1; spec "Item 27a/1", decision 18, review rows 2, 18): Q3's
    # profile at the Phase 26 close, p27-profile-1. In this order:
    # 1. the standard release build: eshop-analytics 10 M with the DuckDB side: the profile's
    #    reference, the prediction's base (decision 5) and the no-regression base (decision 13);
    # 2. the profiling build in target/prof (frame pointers, line tables), linux-perf, and two
    #    eshop-analytics --reuse --only-query 3 runs of it on step 1's directory under
    #    perf record -e cpu-clock -g (the VM has no PMU), their perf report --no-children and
    #    perf annotate of the top symbols as text, and a perf stat run; the profiling build's
    #    Q3 is reported beside step 1's (q3-profile-summary.txt).
    "q3-profile": (
        ANALYTICS_10M,
        PerfInstall(),
        PROF_BUILD,
        ProfGate(),
        *_q3_perf(1),
        *_q3_perf(2),
        Cmd(
            "q3-perf-stat",
            (
                "perf",
                "stat",
                "-e",
                "cpu-clock,task-clock,context-switches,cpu-migrations,page-faults",
                "--",
                *Q3,
            ),
        ),
        Q3Summary(),
    ),
    # Phase 27 item 27b/0 (spec "Suites"): P2's criteria 1-4 and 7 (P1 2, 4, 6, 8) on one host
    # and commit, in the order of the spec's table. The half-load run follows Phase 18's
    # protocol unchanged (decisions 7, 19): half of this run's closed-loop ops/s, no executor,
    # no preallocation, analytics unpaced. The 50 M analytics line writes its files with the
    # suffix -50m, in a fresh directory and DuckDB file.
    "p2": (
        *COMMIT_DISKS,
        ESHOP_NVME,
        EshopHalf("eshop-half-nvme", "{nvme}/eshop-half", "eshop-nvme", "eshop-half-rate"),
        ANALYTICS_10M,
        Remove(
            "analytics-50m-cleanup: rm -rf {nvme}/analytics; "
            "rm -f {nvme}/duck.db* {nvme}/lines.csv",
            ("{nvme}/analytics", "{nvme}/duck.db*", "{nvme}/lines.csv"),
        ),
        Analytics("50000000", "-50m"),
        LATENCY_REFERENCE,
        LATENCY_LSM_INDEX,
        RECOVERY_LSM,
        RECOVERY_COLUMN,
        Cmd("correctness", (VEXP, "correctness", "--seconds", "600")),
        # Decision 16: the big table with its bitmap and ordered indexes on the NVMe disk.
        Cmd(
            "ltm-lsm",
            (
                MEM,
                "larger-than-memory",
                "--dir",
                "{nvme}/ltm",
                "--budget-mib",
                "64",
                "--seconds",
                "300",
                "--representations",
                "--ordered",
            ),
        ),
        Cmd(
            "ltm-column",
            (
                MEM,
                "larger-than-memory",
                "--dir",
                "{nvme}/ltm",
                "--budget-mib",
                "64",
                "--seconds",
                "300",
                "--storage",
                "column",
                "--ordered",
            ),
        ),
    ),
    # Phase 27 item 27b/0: criterion 6's runs (decision 17), as in p26-post-1..3.
    "p2-wa": WA_RUNS,
    # Phase 30b item 10 (spec "Close measurement protocol", step 1, as amended by decision row
    # 114): the close launch's three runs take seeds 1, 2 and 3 (P2's three launches all ran
    # the CLI's default seed 1). The fio gates run once, before the runs; the analytics
    # comparison once, after them (step 3), against P2's pinned DuckDB (the current release is
    # cut, row 128); then P2's criterion-6 equal-work pair once, with seed 1: three of them do
    # not fit the four-hour limit. The longest command (wa-eq-100, about 6 100 s at P2's 97.8
    # commits/s) runs last, so a run that reaches the limit loses only it.
    "p3-close": (
        *FIO_GATES,
        *_close_seed(1),
        *_close_seed(2),
        *_close_seed(3),
        ANALYTICS_10M,
        Cmd("wa-eq-s1", (*EQUAL_WORK, "--seed", "1")),
        Cmd("wa-eq-100-s1", (*EQUAL_WORK, "--commit-rate", "100", "--seed", "1")),
    ),
}


def suite_names():
    return sorted(SUITES)


def suite_steps(name, env):
    """The steps of suite `name`. RIZZDB_FACET_SEL_MULTI turns facets into facets-multi."""
    if name == "facets" and env.get("RIZZDB_FACET_SEL_MULTI"):
        name = "facets-multi"
    return SUITES[name]


# ---- the runner and small helpers ---------------------------------------------------------


def run(argv, *, stdin=None, input=None, stdout=None, stderr=None, env=None):
    """Starts one external command and waits for it: the only place a command starts (the
    self-test replaces this function). Returns a CompletedProcess whose returncode is the
    shell's: 128 + N for a death by signal N, 127 or 126 if the command cannot start."""
    argv = [str(a) for a in argv]
    try:
        p = subprocess.run(
            argv, stdin=stdin, input=input, stdout=stdout, stderr=stderr, env=env, check=False
        )
    except OSError as e:
        message = f"{argv[0]}: {e.strerror}\n"
        target = stdout if stderr == subprocess.STDOUT else stderr
        if hasattr(target, "write"):
            with contextlib.suppress(OSError, TypeError):
                target.write(message.encode())
        else:
            sys.stderr.write(message)
            sys.stderr.flush()
        rc = 126 if isinstance(e, PermissionError) else 127
        return subprocess.CompletedProcess(argv, rc, b"", b"")
    if p.returncode < 0:
        p.returncode = 128 - p.returncode
    return p


class SetupError(Exception):
    """A setup step failed: the run ends with status `failed`."""


def must(p, what=None):
    """`p` (a CompletedProcess) exited 0, or the setup fails."""
    if p.returncode != 0:
        raise SetupError(f"{what or ' '.join(p.args[:3])}: exit {p.returncode}")
    return p


def say(text):
    print(text, flush=True)


def now_iso():
    return datetime.now().astimezone().isoformat(timespec="seconds")


def append(path, text):
    with open(path, "a", encoding="utf-8") as f:
        f.write(text)


def record_failure(vm, line):
    append(f"{vm.out}/failures.txt", line + "\n")


def read_bytes(path):
    """The file's bytes; empty (and a message) if it cannot be read."""
    try:
        with open(path, "rb") as f:
            return f.read()
    except OSError as e:
        say(f"{path}: {e.strerror}")
        return b""


def remove(*patterns):
    """`rm -rf` of what the glob patterns match."""
    for pattern in patterns:
        for path in glob.glob(pattern):
            if os.path.isdir(path) and not os.path.islink(path):
                shutil.rmtree(path, ignore_errors=True)
            else:
                with contextlib.suppress(OSError):
                    os.unlink(path)


def leading_number(text):
    """The number `text` starts with, 0.0 without one (awk's conversion)."""
    m = re.match(r"[0-9]+\.?[0-9]*|\.[0-9]+", text)
    return float(m.group()) if m else 0.0


# ---- upload, finish, die ------------------------------------------------------------------


def _upload_argv(vm):
    files = sorted(glob.glob(f"{vm.out}/*")) or [f"{vm.out}/*"]
    return ["gcloud", "storage", "cp", "-r", *files, f"gs://{vm.bucket}/runs/{vm.run}/"]


def upload(vm):
    """Copies the run directory to the bucket; five attempts, 5, 10, 20 and 40 s apart (75 s
    in all), then the run fails (Phase 30b item 12; review of items 9-12, row 9: two immediate
    attempts lost a launch's data to a short outage)."""
    if vm.dry:
        return
    err = ""
    for k in range(1, 6):
        p = run(_upload_argv(vm), stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        if p.returncode == 0:
            return
        err = (p.stderr or b"").decode("utf-8", "replace").rstrip("\n")
        say(f"upload attempt {k} failed: {err}")
        if k != 5:
            vm.sleep(5 << (k - 1))
    die(vm, f"upload: gcloud storage cp failed 5 times: {err.splitlines()[-1] if err else ''}")


def finish(vm, status):
    """Writes the status, uploads (best effort: an upload failure has already been recorded,
    and finishing must not recurse into die) and deletes the VM. Nothing before the delete
    can stop it. Returns the delete's exit code."""
    vm.finished = True
    try:
        say(f"finished: {now_iso()} status={status}")
        with open(f"{vm.out}/status", "w", encoding="utf-8") as f:
            f.write(status + "\n")
    except Exception as e:  # noqa: BLE001
        say(f"status not written: {e}")
    try:
        p = run(_upload_argv(vm), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        if p.returncode != 0:
            say(f"final upload failed: status {status} is not in the bucket")
    except Exception as e:  # noqa: BLE001
        say(f"final upload failed: {e}")
    return run(
        [
            "gcloud",
            "compute",
            "instances",
            "delete",
            vm.name,
            f"--zone={vm.zone}",
            f"--project={vm.project}",
            "--quiet",
        ]
    ).returncode


def die(vm, message):
    """Fails the run now: `message` to failures.txt, status `failed`, upload, delete."""
    say(f"fatal: {message}")
    try:
        record_failure(vm, message)
    except OSError as e:
        say(f"failures.txt not written: {e}")
    finish(vm, "failed")
    raise SystemExit(1)


# ---- steps ---------------------------------------------------------------------------------


def resolve(vm, arg):
    """One argument of the suite data as the command gets it."""
    if isinstance(arg, Env):
        return vm.env.get(arg.name) or arg.default
    if isinstance(arg, FioP50):
        return fio_p50_us(vm, arg.tag)
    return vm.expand(arg)


def run_cmd(vm, name, argv):
    """Runs one measured command; records its output, wall time, peak RSS and a failure line,
    then uploads the run directory. The exit code is in vm.last_rc; the suite goes on."""
    argv = [str(a) for a in argv]
    vm.last_rc = 0
    if vm.dry:
        say(f"{name}: {' '.join(argv)}")
        return
    say(f"== {name}: {' '.join(argv)} ({now_iso()})")
    for d in (
        f"{vm.nvme}/commit-disk",
        f"{vm.nvme}/eshop",
        f"{vm.nvme}/eshop-paced",
        f"{vm.nvme}/analytics",
        f"{vm.pd}/commit-disk",
        f"{vm.pd}/eshop",
    ):
        try:
            os.makedirs(d, exist_ok=True)
        except OSError as e:
            say(f"mkdir {d}: {e.strerror}")
    t0 = int(time.time())
    with open(f"{vm.out}/{name}.txt", "wb", buffering=0) as f:
        rc = run(
            [vm.timer, "-v", "-o", f"{vm.out}/{name}.time", *argv],
            stdout=f,
            stderr=subprocess.STDOUT,
        ).returncode
    vm.last_rc = rc
    append(f"{vm.out}/{name}.time", f"wall_seconds: {int(time.time()) - t0}\n")
    if rc != 0:
        record_failure(vm, f"{name} exit {rc}")
    # Free the disk for the next command (each command uses its own directory).
    remove(
        f"{vm.nvme}/commit-disk",
        f"{vm.pd}/commit-disk",
        f"{vm.nvme}/eshop*",
        f"{vm.pd}/eshop*",
        f"{vm.nvme}/backup*",
        f"{vm.nvme}/ltm*",
    )
    upload(vm)


def step_cmd(vm, step):
    run_cmd(vm, step.name, [resolve(vm, a) for a in step.argv])


def fio_p50(path):
    """fio's fdatasync p50 in ns as text, "" if the JSON has none."""
    try:
        with open(path, "rb") as f:
            value = json.load(f)["jobs"][0]["sync"]["lat_ns"]["percentile"]["50.000000"]
    except (OSError, ValueError, LookupError, TypeError):
        return ""
    if value is None or value is False:
        return ""
    return value if isinstance(value, str) else json.dumps(value)


def fio_p50_us(vm, tag):
    """The fdatasync p50 in µs of the fio run `tag`; step_fio made sure it is there."""
    if vm.dry:
        return f"<fio p50 of {tag}>"
    try:
        return str(int(fio_p50(f"{vm.out}/fio-{tag}.json")) // 1000)
    except ValueError:
        return ""


def step_fio(vm, step):
    """Output fio-DISK[-overwrite].json. Phase 30b item 12: a failing fio, or an output
    without the p50, fails the run (before, the gate was dropped and the run went on)."""
    tag = f"{step.disk}-overwrite" if step.overwrite else step.disk
    extra = ["--fallocate=none", "--overwrite=1"] if step.overwrite else []
    directory = f"{vm.mnt}/{step.disk}"
    if vm.dry:
        say(f"fio-{tag}: fio 4 KiB write + fdatasync 30 s on {directory} {' '.join(extra)}")
        return
    with open(f"{vm.out}/fio-{tag}.json", "wb", buffering=0) as f:
        rc = run(
            [
                "fio",
                f"--name=fsync-{tag}",
                f"--directory={directory}",
                "--rw=write",
                "--bs=4k",
                "--size=256m",
                "--fdatasync=1",
                "--ioengine=sync",
                "--runtime=30",
                "--time_based",
                *extra,
                "--output-format=json",
            ],
            stdout=f,
        ).returncode
    remove(f"{glob.escape(directory)}/fsync-{tag}*")
    if rc != 0:
        die(vm, f"fio-{tag} exit {rc} (fio-{tag}.json)")
    p50 = fio_p50(f"{vm.out}/fio-{tag}.json")
    if not p50:
        die(vm, f"fio-{tag}: no fdatasync p50 in fio-{tag}.json")
    append(f"{vm.out}/fio-gate.txt", f"{tag} fio fdatasync p50 ns: {p50}\n")
    upload(vm)


def half_rate(vm, src):
    """50 % of the closed-loop ops/s of the e-shop run `src` (Phase 18 spec). Phase 27: no
    fallback rate; None without an ops/s figure of at least 2."""
    if vm.dry:
        return f"<50 % of {src} ops/s>"
    try:
        with open(f"{vm.out}/{src}.txt", "rb") as f:
            m = re.search(rb"[0-9.]+(?= ops/s)", f.read())
    except OSError:
        return None
    if not m:
        return None
    rate = int(leading_number(m.group().decode()) / 2)
    return str(rate) if rate >= 1 else None


def step_eshop_half(vm, step):
    """Without a figure the run is skipped and written to failures.txt."""
    rate = half_rate(vm, step.src)
    if rate is None:
        record_failure(vm, f"{step.name} skipped: no ops/s figure of at least 2 in {step.src}.txt")
        upload(vm)
        return
    if step.ratefile:
        if vm.dry:
            say(f"{step.ratefile}: the rate used ({rate})")
        else:
            with open(f"{vm.out}/{step.ratefile}.txt", "w", encoding="utf-8") as f:
                f.write(f"rate: {rate} ops/s (half of {step.src})\n")
    run_cmd(
        vm,
        step.name,
        [vm.expand(EXP), "eshop", "--dir", vm.expand(step.dir), "--rate", rate, *step.extra],
    )


def step_analytics(vm, step):
    """With RIZZDB_DUCKDB_CURRENT set, the DuckDB side runs a second time with the current
    release (files -current, Phase 30b close protocol step 3); both cross-checks must pass."""
    sfx = step.suffix
    name = f"eshop-analytics{sfx}"
    # Phase 30b item 9: each query's full result to analytics-results$sfx/ (the cross-check's
    # input); each cold query after a page-cache drop on its own open, which must have worked.
    run_cmd(
        vm,
        name,
        [
            vm.expand(EXP),
            "eshop-analytics",
            "--dir",
            f"{vm.nvme}/analytics",
            "--lines",
            resolve(vm, step.lines),
            "--csv",
            f"{vm.nvme}/lines.csv",
            "--results",
            f"{vm.out}/analytics-results{sfx}",
        ],
    )
    if vm.dry:
        say(f"analytics-du{sfx}: du -sb {vm.nvme}/analytics")
    else:
        # Review of items 9-12, row 5: a crash is reported as one, not as a missed drop.
        if vm.last_rc != 0:
            die(vm, f"{name} exit {vm.last_rc} ({name}.txt)")
        if b"caches_dropped: true" not in read_bytes(f"{vm.out}/{name}.txt"):
            die(vm, f"{name}: the page cache was not dropped before the cold queries")
        # Phase 25a (exit 3, bytes per row on disk): the database directory's bytes.
        with open(f"{vm.out}/analytics-du{sfx}.txt", "wb", buffering=0) as f:
            run(["du", "-sb", f"{vm.nvme}/analytics"], stdout=f, stderr=subprocess.STDOUT)
        upload(vm)
    duckdb_side(vm, sfx)
    if vm.env.get("RIZZDB_DUCKDB_CURRENT"):
        duckdb_side(vm, sfx, DUCKDB_CURRENT_VERSION, DUCKDB_CURRENT_SHA256, "-current")


def step_remove(vm, step):
    if vm.dry:
        say(vm.expand(step.dry))
    else:
        remove(*(vm.expand(p) for p in step.patterns))


def step_perf_install(vm, step):
    if vm.dry:
        say("perf-install: apt-get install -y linux-perf")
        return
    with open(f"{vm.out}/perf-install.txt", "wb", buffering=0) as f:
        to_file = {"stdout": f, "stderr": subprocess.STDOUT}
        rc = run(["apt-get", "install", "-y", "-qq", "linux-perf"], **to_file).returncode
        if rc != 0:
            record_failure(vm, f"perf-install exit {rc}")
        # Kernel symbols in the reports (root reads them anyway; recorded in the file).
        run(["sysctl", "-w", "kernel.kptr_restrict=0", "kernel.perf_event_paranoid=-1"], **to_file)
        run(["perf", "--version"], **to_file)
    os.makedirs(f"{vm.nvme}/perf", exist_ok=True)


STOP = object()


def step_prof_gate(vm, step):
    if not vm.dry and not os.access(vm.prof, os.X_OK):
        record_failure(vm, "q3-perf skipped: no profiling build")
        upload(vm)
        return STOP
    return None


def step_perf_text(vm, step):
    """A failure is written to failures.txt."""
    argv = ["perf", *(vm.expand(a) for a in step.argv)]
    if vm.dry:
        say(f"{step.name}: {' '.join(argv)}")
        return
    with (
        open(f"{vm.out}/{step.name}.txt", "wb", buffering=0) as out,
        open(f"{vm.out}/{step.name}.err", "wb", buffering=0) as err,
    ):
        rc = run(argv, stdout=out, stderr=err).returncode
    if rc != 0:
        record_failure(vm, f"{step.name} exit {rc}")
    upload(vm)


def step_q3_summary(vm, step):
    names = ("eshop-analytics", "q3-perf-1", "q3-perf-2", "q3-perf-stat")
    if vm.dry:
        say(f"q3-profile-summary: Q1-Q3 warm median of {', '.join(names)}")
        return
    with open(f"{vm.out}/q3-profile-summary.txt", "w", encoding="utf-8") as f:
        for name in names:
            path = f"{vm.out}/{name}.txt"
            try:
                with open(path, encoding="utf-8", errors="replace") as src:
                    found = [line.rstrip("\n") for line in src if "Q1-Q3 warm median" in line]
            except OSError as e:
                f.write(f"grep: {path}: {e.strerror}\n")
                found = []
            build = "standard" if name == "eshop-analytics" else "profiling"
            f.write(f"{name} ({build} build): " + "\n".join(found).rstrip("\n") + "\n")
    remove(f"{vm.nvme}/perf")
    upload(vm)


STEPS = {
    Cmd: step_cmd,
    Fio: step_fio,
    EshopHalf: step_eshop_half,
    Analytics: step_analytics,
    Remove: step_remove,
    PerfInstall: step_perf_install,
    ProfGate: step_prof_gate,
    PerfText: step_perf_text,
    Q3Summary: step_q3_summary,
}


def run_suite(vm, name):
    """Runs the steps of suite `name` in order (`list`: prints the suite names)."""
    if name == "list":
        say("\n".join(suite_names()))
        return
    for step in suite_steps(name, vm.env):
        if STEPS[type(step)](vm, step) is STOP:
            break


# ---- the DuckDB side ----------------------------------------------------------------------


def duckdb_install(vm, version, sha, sfx="", tag=""):
    """Downloads DuckDB `version`'s CLI and checks the archive's SHA-256 before unpacking it
    (Phase 30b item 12); any failure fails the run. Without `tag` (P2's pinned version) to
    DUCKDB_DIR/duckdb.<ext> and DUCKDB_DIR/duckdb; with it to DUCKDB_DIR/duckdb$tag.<ext> and
    DUCKDB_DIR/duckdb$tag.d/duckdb. The log is duckdb-install$sfx$tag.txt. Returns the CLI's path."""
    asset = duckdb_asset_name(version)
    is_targz = asset.endswith(".tar.gz")
    ext = "tar.gz" if is_targz else "zip"
    archive = f"{vm.duckdb_dir}/duckdb{tag}.{ext}"
    directory = f"{vm.duckdb_dir}/duckdb{tag}.d" if tag else vm.duckdb_dir
    url = f"https://github.com/duckdb/duckdb/releases/download/{version}/{asset}"
    unpack_argv = (
        ["tar", "-xzf", archive, "-C", directory]
        if is_targz
        else ["unzip", "-o", "-q", archive, "-d", directory]
    )
    name = f"duckdb-install{sfx}{tag}"
    with open(f"{vm.out}/{name}.txt", "wb", buffering=0) as f:
        to_file = {"stdout": f, "stderr": subprocess.STDOUT}

        def mkdir():
            try:
                os.makedirs(directory, exist_ok=True)
            except OSError as e:
                f.write(f"mkdir: {directory}: {e.strerror}\n".encode())
                return False
            return True

        ok = (
            mkdir()
            and run(["curl", "-sSfL", "-o", archive, url], **to_file).returncode == 0
            and run(
                ["sha256sum", "-c", "-"], input=f"{sha}  {archive}\n".encode(), **to_file
            ).returncode
            == 0
            and run(unpack_argv, **to_file).returncode == 0
            and run(["sha256sum", archive, f"{directory}/duckdb"], **to_file).returncode == 0
        )
    if not ok:
        die(
            vm,
            f"{name}: download, SHA-256 check (expected {sha}) or unpack of {version} "
            f"failed ({name}.txt)",
        )
    return f"{directory}/duckdb"


def drop_page_cache(vm):
    """sync and drop the page cache before a cold query; a failure fails the run."""
    ok = run(["sync"]).returncode == 0
    if ok:
        try:
            with open(vm.drop_caches, "w", encoding="utf-8") as f:
                f.write("3\n")
        except OSError as e:
            say(f"{vm.drop_caches}: {e.strerror}")
            ok = False
    if not ok:
        die(vm, f"cannot drop the page cache ({vm.drop_caches})")


@dataclass
class Duck:
    """One DuckDB side: the log's name (duckdb$sfx$tag), the CLI and its database."""

    name: str
    cli: str
    db: str


def duck_step(vm, duck, label, want, sql, timed=False):
    """One DuckDB CLI process (-bail: it stops at the first error) on the SQL `sql` (bytes),
    its output appended to the log and left in OUT/duckdb-step.tmp. Review of items 9-12, row
    4: the exit status alone is not trusted; the step fails the run on a non-zero exit, on an
    error line (`... Error: ...`), or unless the output holds exactly `want` `Run Time` lines
    (one per timed query; 0 for the load and the export). With `timed`, the process runs
    under `time -v` (the load's resource figures). Returns the output."""
    tmp, step = f"{vm.out}/duckdb-step.tmp", f"{vm.out}/duckdb-sql.tmp"
    with open(step, "wb") as f:
        f.write(sql)
    argv = [duck.cli, "-bail", duck.db]
    if timed:
        argv = [vm.timer, "-v", *argv]
    with open(step, "rb") as stdin, open(tmp, "wb", buffering=0) as out:
        rc = run(argv, stdin=stdin, stdout=out, stderr=subprocess.STDOUT).returncode
    output = read_bytes(tmp)
    with open(f"{vm.out}/{duck.name}.txt", "ab") as log:
        log.write(output)
    if rc != 0:
        die(vm, f"{duck.name}: {label} exit {rc} ({duck.name}.txt)")
    if re.search(rb"^([A-Za-z]+ )*Error: ", output, re.MULTILINE):
        die(vm, f"{duck.name}: {label} printed an error ({duck.name}.txt)")
    got = len(re.findall(rb"^Run Time \(s\): real ", output, re.MULTILINE))
    if got != want:
        die(vm, f"{duck.name}: {label}: {got} Run Time lines, expected {want} ({duck.name}.txt)")
    return output


def duckdb_side(vm, sfx="", version=None, sha=None, tag=""):
    """DuckDB's load and queries over lines.csv, its full results as CSV, and the cross-check
    against eshop-analytics' (scripts/bench/compare-results.py --min-rows 1, every row of
    every query); every file carries `sfx` and `tag`. Without `version`, P2's pinned DuckDB;
    with it (Phase 30b close protocol step 3, the current release, tag -current) its own
    install, database (duck$tag.db), log (duckdb$sfx$tag.txt), result files
    (qN.duckdb$tag.csv) and cross-check (crosscheck$sfx$tag.txt). Phase 30b items 9 and 12:
    each cold query runs in a fresh CLI process after a page-cache drop; a failure of any step
    (duck_step), or a difference, fails the run."""
    version = version or DUCKDB_VERSION
    sha = sha or DUCKDB_SHA256
    name = f"duckdb{sfx}{tag}"
    if vm.dry:
        say(
            f"{name}: {version} (duckdb-install{sfx}{tag}, SHA-256 checked), load lines.csv, "
            "Q1-Q3 each cold (own process after a page-cache drop) and warm at threads 4 and "
            f"1, 5 extra warm rounds at threads 1, results to analytics-results{sfx}/"
            f"q1-q3.duckdb{tag}.csv; every step -bail, its Run Time lines counted"
        )
        say(
            f"crosscheck{sfx}{tag}: compare-results.py --min-rows 1 analytics-results{sfx}/"
            f"qN.rizzdb.csv against qN.duckdb{tag}.csv, N = 1..3 (a difference fails the run)"
        )
        return
    duck = Duck(name, duckdb_install(vm, version, sha, sfx, tag), f"{vm.nvme}/duck{tag}.db")
    analytics = f"{vm.nvme}/analytics"
    log = f"{vm.out}/{name}.txt"
    queries = read_bytes(f"{analytics}/duckdb-queries.sql")
    lines = queries.splitlines(keepends=True)
    with open(log, "w", encoding="utf-8") as f:
        f.write(f"== duckdb {version} (duckdb-install{sfx}{tag}.txt)\n== load\n")
    duck_step(vm, duck, "load", 0, read_bytes(f"{analytics}/duckdb-load.sql"), timed=True)
    for threads in (4, 1):
        head = f"SET threads = {threads};\n.timer on\n".encode()
        for i in (1, 2, 3):
            drop_page_cache(vm)
            append(log, f"== cold threads={threads} q{i}\n")
            query = lines[i - 1] if len(lines) >= i else b""
            duck_step(vm, duck, f"cold q{i} threads={threads}", 1, head + query)
        append(log, f"== warm threads={threads} (3 rounds)\n")
        duck_step(vm, duck, f"warm threads={threads}", 9, head + queries * 3)
    # Decision 6 (reported only, not the gated reading above): five more warm rounds at
    # threads=1 and each query's mean real time over them.
    append(log, "== extra warm threads=1 (5 rounds, reported only)\n")
    output = duck_step(vm, duck, "extra warm", 15, b"SET threads = 1;\n.timer on\n" + queries * 5)
    times = [
        leading_number(t.decode()) for t in re.findall(rb"Run Time \(s\): real ([0-9.]+)", output)
    ]
    means = "== extra warm threads=1 mean of 5 rounds (real s)\n"
    for i in range(3):
        mine = times[i::3]
        if mine:
            means += f"q{i + 1}: {sum(mine) / len(mine):.4f} ({len(mine)} rounds)\n"
    append(log, means)
    # The full results, once, outside the timed passes (eshop-analytics wrote the SQL with the
    # results directory in it; a tag renames the files).
    append(log, "== results\n")
    export = read_bytes(f"{analytics}/duckdb-results.sql")
    duck_step(
        vm,
        duck,
        "results export",
        0,
        export.replace(b".duckdb.csv'", f".duckdb{tag}.csv'".encode()),
    )
    remove(f"{vm.out}/duckdb-step.tmp", f"{vm.out}/duckdb-sql.tmp")
    results = f"{vm.out}/analytics-results{sfx}"
    check = f"crosscheck{sfx}{tag}"
    with open(f"{vm.out}/{check}.txt", "w", encoding="utf-8") as f:
        f.write(f"duckdb {version}: compare-results.py --min-rows 1\n")
    for i in (1, 2, 3):
        p = run(
            [
                "python3",
                vm.compare,
                "--min-rows",
                "1",
                f"{results}/q{i}.rizzdb.csv",
                f"{results}/q{i}.duckdb{tag}.csv",
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
        )
        with open(f"{vm.out}/{check}.txt", "ab") as f:
            f.writelines(
                f"q{i}: ".encode() + line for line in (p.stdout or b"").splitlines(keepends=True)
            )
        if p.returncode != 0:
            die(
                vm,
                f"{check}: q{i} differs from DuckDB's or is missing "
                f"(exit {p.returncode}, {check}.txt)",
            )
    upload(vm)


# ---- VM setup ------------------------------------------------------------------------------


def md(path):
    """One value of the metadata server, None if the request fails."""
    p = run(
        ["curl", "-sf", "-H", "Metadata-Flavor: Google", f"{MD}/{path}"], stdout=subprocess.PIPE
    )
    if p.returncode != 0:
        return None
    return (p.stdout or b"").decode("utf-8", "replace").rstrip("\n")


def clone_repo(vm):
    """The fallback clone of the commit to the repository's path, with a read-only token from
    Secret Manager (the gateway's bootstrap has normally cloned it already). Phase 30b item 12
    (as the gateway's bootstrap, item 11): neither token is a command-line argument; curl
    reads the header from its standard input, git from its environment."""
    try:
        p = must(
            run(
                [
                    "curl",
                    "-sf",
                    "-H",
                    "Metadata-Flavor: Google",
                    f"{MD}/instance/service-accounts/default/token",
                ],
                stdout=subprocess.PIPE,
            ),
            "clone: the service account's token",
        )
        token = json.loads(p.stdout)["access_token"]
        url = (
            f"https://secretmanager.googleapis.com/v1/projects/{vm.project}/secrets/"
            f"{SECRET}/versions/latest:access"
        )
        p = must(
            run(
                ["curl", "-sf", "-H", "@-", url],
                input=f"Authorization: Bearer {token}\n".encode(),
                stdout=subprocess.PIPE,
            ),
            "clone: the GitHub token of Secret Manager",
        )
        github = base64.b64decode(json.loads(p.stdout)["payload"]["data"]).rstrip(b"\n")
    except (ValueError, LookupError, TypeError):
        # No detail: the answer may hold a token.
        raise SetupError("clone: an unexpected answer to a token request") from None
    basic = base64.b64encode(b"x-access-token:" + github).decode()
    env = dict(
        os.environ,
        GIT_CONFIG_COUNT="1",
        GIT_CONFIG_KEY_0="http.https://github.com/.extraheader",
        GIT_CONFIG_VALUE_0=f"Authorization: Basic {basic}",
    )
    must(run(["git", "clone", "-q", CLONE_URL, vm.repo], env=env), "git clone")
    must(run(["git", "-C", vm.repo, "checkout", "-q", vm.commit]), "git checkout")


def raise_open_files():
    """Open files: the LSM keeps one descriptor per run file (about 24 per million lines at
    the analytics load); the inherited soft limit of 1024 failed the 50 M line run
    (p25-analytics-50m-1). Raise it to 1 Mi, or to the hard limit if that is lower; recorded
    in host.txt."""
    hard = resource.getrlimit(resource.RLIMIT_NOFILE)[1]
    for limit in (1048576, hard):
        try:
            resource.setrlimit(resource.RLIMIT_NOFILE, (limit, limit))
        except (ValueError, OSError):
            continue
        return


def open_files_limit():
    soft = resource.getrlimit(resource.RLIMIT_NOFILE)[0]
    return "unlimited" if soft == resource.RLIM_INFINITY else str(soft)


def host_info(vm):
    """host.txt's machine, boot image, kernel, CPU, memory and disks. Review of items 9-12,
    row 10: the image family is not pinned (debian-12, for its security updates), so the image
    the VM booted is recorded."""

    def output(argv):
        return must(run(argv, stdout=subprocess.PIPE)).stdout.decode("utf-8", "replace")

    machine = (md("instance/machine-type") or "").rsplit("/", 1)[-1]
    image = md("instance/image")
    cpu = [
        line
        for line in output(["lscpu"]).splitlines()
        if "Model name" in line or line.startswith("CPU(s)")
    ]
    if not cpu:
        raise SetupError("lscpu: no Model name or CPU(s) line")
    memory = output(["free", "-g"]).splitlines()[:2]
    disks = output(["lsblk", "-o", "NAME,MODEL,SIZE,ROTA,MOUNTPOINT"]).splitlines()
    mounts = run(["mount"], stdout=subprocess.PIPE).stdout.decode("utf-8", "replace")
    lines = [
        f"commit: {vm.commit}",
        f"suite: {vm.suite}",
        f"machine: {machine}",
        f"image: {'unknown' if image is None else image}",
        f"zone: {vm.zone}",
        f"kernel: {os.uname().release}",
        f"ulimit_n: {open_files_limit()}",
        *cpu,
        *memory,
        *disks,
        *(line for line in mounts.splitlines() if f"{vm.mnt}/" in line),
    ]
    with open(f"{vm.out}/host.txt", "w", encoding="utf-8") as f:
        f.write("\n".join(lines) + "\n")


def mount_disk(device, directory):
    must(run(["mkfs.ext4", "-q", "-F", device]))
    os.makedirs(directory, exist_ok=True)
    must(run(["mount", "-o", "noatime", device, directory]))


def toolchain(path):
    """The channel of rust-toolchain.toml."""
    with open(path, encoding="utf-8") as f:
        found = [
            m.group(1) + line[m.end() :].rstrip("\n")
            for line in f
            if (m := re.match(r'channel = "(.*)"', line))
        ]
    return "\n".join(found)


def suite_needs_verify(suite):
    """Whether `suite` executes any step using `{vbin}`."""
    for step in SUITES.get(suite, ()):
        if isinstance(step, Cmd) and any(isinstance(a, str) and "{vbin}" in a for a in step.argv):
            return True
    return False


def suite_needs_cargo(suite):
    """Whether `suite` executes any step that invokes `cargo` (e.g. A/B base, prof, or standing-driver builds)."""
    for step in SUITES.get(suite, ()):
        if isinstance(step, Cmd) and (
            any(a == "cargo" for a in step.argv)
            or (any(a.endswith("standing_table.py") for a in step.argv) and "setup" in step.argv)
        ):
            return True
    return False


def install_rust_toolchain():
    """Installs rustup and the pinned toolchain from `rust-toolchain.toml`."""
    script = must(run(["curl", "-sSf", "https://sh.rustup.rs"], stdout=subprocess.PIPE)).stdout
    must(
        run(
            ["sh", "-s", "--", "-y", "--profile", "minimal", "--default-toolchain", "none"],
            input=script,
            stdout=subprocess.DEVNULL,
        ),
        "rustup's installer",
    )
    # As `. $HOME/.cargo/env` (rustup writes it on the VM at run time): cargo on PATH.
    home = os.environ["HOME"]
    if not os.path.exists(f"{home}/.cargo/env"):
        raise SetupError(f"{home}/.cargo/env: rustup did not write it")
    path = os.environ.get("PATH", "")
    if f"{home}/.cargo/bin" not in path.split(":"):
        os.environ["PATH"] = f"{home}/.cargo/bin:{path}"
    must(
        run(
            [
                "rustup",
                "toolchain",
                "install",
                toolchain("rust-toolchain.toml"),
                "--profile",
                "minimal",
            ],
            stdout=subprocess.DEVNULL,
        )
    )


def install_prebuilt_bins(vm):
    """Downloads CI-built benchmark binaries for `vm.commit` from GCS, verifies every `.gz`
    file against `manifest.sha256`, and unpacks them into `{bin}` / `{vbin}`."""
    prefix = f"gs://{vm.bucket}/bins/{vm.commit}"
    with tempfile.TemporaryDirectory(prefix="rizzdb-prebuilt-") as stage:
        manifest_path = os.path.join(stage, "manifest.sha256")
        must(
            run(
                ["gcloud", "storage", "cp", f"{prefix}/manifest.sha256", manifest_path],
                stdout=subprocess.DEVNULL,
            ),
            "prebuilt manifest download",
        )
        entries = []
        with open(manifest_path, encoding="utf-8") as f:
            for raw in f:
                line = raw.strip()
                if not line:
                    continue
                parts = line.split("  ", 1)
                if len(parts) != 2 or not SHA256_HEX_RE.match(parts[0]):
                    raise SetupError(f"bad prebuilt manifest line: {raw!r}")
                digest, name = parts
                if name not in PREBUILT_DEST:
                    raise SetupError(f"unexpected prebuilt binary in manifest: {name}")
                entries.append((digest, name))
        if not entries:
            raise SetupError("prebuilt manifest.sha256 is empty")
        present = {name for _, name in entries}
        if suite_needs_verify(vm.suite) and "verify-rizzdb-experiment.gz" not in present:
            raise SetupError(
                f"prebuilt manifest missing verify-rizzdb-experiment.gz for suite {vm.suite}"
            )
        check_lines = []
        for digest, name in entries:
            local_gz = os.path.join(stage, name)
            must(
                run(
                    ["gcloud", "storage", "cp", f"{prefix}/{name}", local_gz],
                    stdout=subprocess.DEVNULL,
                ),
                f"prebuilt binary download {name}",
            )
            check_lines.append(f"{digest}  {local_gz}\n")
        must(
            run(
                ["sha256sum", "-c", "-"],
                input="".join(check_lines).encode("utf-8"),
                stdout=subprocess.DEVNULL,
            ),
            "prebuilt binary checksum",
        )
        for _, name in entries:
            attr, dest_name = PREBUILT_DEST[name]
            dest_dir = getattr(vm, attr)
            os.makedirs(dest_dir, exist_ok=True)
            dest_path = os.path.join(dest_dir, dest_name)
            with gzip.open(os.path.join(stage, name), "rb") as fin, open(dest_path, "wb") as fout:
                shutil.copyfileobj(fin, fout)
            os.chmod(dest_path, 0o755)
    append(f"{vm.out}/host.txt", "build_source: ci-prebuilt\nbuild_seconds: 0\n")


def setup(vm):
    """The VM's setup: tools, disks, host.txt, the source, and binaries (either CI-prebuilt
    from GCS or built on the VM). A failing step raises SetupError."""
    say(f"run={vm.run} commit={vm.commit} suite={vm.suite} start={now_iso()}")
    if vm.suite != "list" and vm.suite not in SUITES:
        raise SetupError(f"unknown suite {vm.suite}")
    raise_open_files()
    # Disks: the local NVMe SSD and the pd-balanced comparison disk.
    must(run(["apt-get", "update", "-qq"]))
    must(run(["apt-get", "install", "-y", "-qq", *PACKAGES], stdout=subprocess.DEVNULL))
    mount_disk(NVME_DEVICE, vm.nvme)
    mount_disk(PD_DEVICE, vm.pd)
    host_info(vm)
    # Source: the gateway's bootstrap has already cloned the commit to /opt/nexdb; a VM
    # started with this program directly clones it here.
    if not os.path.isdir(f"{vm.repo}/.git"):
        clone_repo(vm)
    os.chdir(vm.repo)
    if vm.prebuilt:
        install_prebuilt_bins(vm)
        if suite_needs_cargo(vm.suite):
            install_rust_toolchain()
    else:
        install_rust_toolchain()
        t0 = int(time.time())
        must(run(["cargo", "build", "--release", "-q", "-p", "rizzdb-bench"]))
        append(f"{vm.out}/host.txt", f"build_seconds: {int(time.time()) - t0}\n")
        must(
            run(
                ["cargo", "build", "--release", "-q", "-p", "rizzdb-bench", "--features", "verify"],
                env=dict(os.environ, CARGO_TARGET_DIR="target/verify"),
            )
        )
    upload(vm)


def redirect_output(log):
    """From here on, this process's and its commands' output goes to the serial console and
    to `log` (a `tee -a`, the one command not started by `run`)."""
    sys.stdout.flush()
    sys.stderr.flush()
    tee = subprocess.Popen(["tee", "-a", log], stdin=subprocess.PIPE)
    os.dup2(tee.stdin.fileno(), 1)
    os.dup2(tee.stdin.fileno(), 2)
    return tee


def job_from_metadata(vm):
    """The job (a missing value is empty; the suite defaults to smoke)."""
    vm.commit = md("instance/attributes/nexdb-commit") or ""
    suite = md("instance/attributes/nexdb-suite")
    vm.suite = "smoke" if suite is None else suite
    vm.run = md("instance/attributes/nexdb-run") or ""
    vm.bucket = md("instance/attributes/nexdb-bucket") or ""
    vm.project = md("project/project-id") or ""
    vm.zone = (md("instance/zone") or "").rsplit("/", 1)[-1]
    vm.name = md("instance/name") or ""
    vm.prebuilt = (md("instance/attributes/nexdb-prebuilt") or "").strip() == "1"


def vm_main(vm):
    """The run on the VM. Every way out of it deletes the VM (`finish`). Returns the exit
    code."""
    job_from_metadata(vm)
    try:
        os.makedirs(vm.out, exist_ok=True)
        vm.tee = redirect_output(f"{vm.out}/run.log")
        try:
            setup(vm)
        except (SetupError, OSError) as e:
            say(f"setup failed: {e}")
            finish(vm, "failed")
            return 1
        run_suite(vm, vm.suite)
        failures = f"{vm.out}/failures.txt"
        partial = os.path.exists(failures) and os.path.getsize(failures) > 0
        return finish(vm, "partial" if partial else "ok")
    except SystemExit:
        if not vm.finished:
            finish(vm, "failed")
        raise
    except BaseException:  # noqa: BLE001 (the VM must not outlive an error of this program)
        with contextlib.suppress(Exception):
            traceback.print_exc()
            sys.stderr.flush()
        if not vm.finished:
            with contextlib.suppress(Exception):
                record_failure(vm, "internal error: " + traceback.format_exc().splitlines()[-1])
            finish(vm, "failed")
        return 1


def on_compute_engine(path=None):
    try:
        with open(path or DMI_PRODUCT, encoding="utf-8") as f:
            return f.read().strip() == "Google Compute Engine"
    except OSError:
        return False


def main(argv):
    with contextlib.suppress(AttributeError, ValueError):
        sys.stdout.reconfigure(line_buffering=True)
    if os.environ.get("RIZZDB_SUITE_DRY"):
        name = (argv[0] if argv else "") or "smoke"
        if name != "list" and name not in SUITES:
            print(f"unknown suite {name}", file=sys.stderr)
            return 127
        run_suite(Vm(dry=True, out="/tmp/dry"), name)
        return 0
    if not on_compute_engine():
        print(
            "gce_startup: not a Compute Engine VM; refusing to format disks and delete the "
            "instance (a dry run: RIZZDB_SUITE_DRY=1)",
            file=sys.stderr,
        )
        return 2
    os.environ["HOME"] = "/root"
    return vm_main(Vm())


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
