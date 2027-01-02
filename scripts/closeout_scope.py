"""Diff-scoped pre-push planner for `scripts/check-closeout.py --pre-push --changed`.

Computes the affected workspace crates from `git` changes since a base ref (defaulting to
`origin/main` merge-base plus working-tree and untracked changes) and `cargo metadata --no-deps`,
then trims the `--pre-push` step plan to only affected checks, builds, and tests while preserving
Cargo's unified `--workspace` feature graph for `clippy` and `nextest`.
"""

from __future__ import annotations

import contextlib
import json
import os
import platform
import shutil
import subprocess
import sys
import xml.etree.ElementTree as ET
from collections.abc import Callable, Iterable, Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path

Step = tuple[str, list[str], dict[str, str]]
LINUX_X86_RUSTFLAGS_VAR = "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS"

# Root configuration files that affect compilation, linting, or test filtering workspace-wide.
FULL_FALLBACK_FILES: frozenset[str] = frozenset(
    {
        "Cargo.toml",
        "Cargo.lock",
        ".config/nextest.toml",
        "clippy.toml",
        "rust-toolchain.toml",
        "rustfmt.toml",
        ".rustfmt.toml",
    }
)
FULL_FALLBACK_PREFIXES: tuple[str, ...] = (".cargo/",)

# Cross-directory test inputs outside a crate's package directory (`include_str!`, fixtures, #[path]).
TEST_ONLY_FILE_CRATES: Mapping[str, tuple[str, ...]] = {
    "docs/user/reference/postgresql-compatibility.md": ("rizzdb-server",),
    "tests/pg_regress/tpch_tiny.sql": ("rizzdb-query",),
}
TEST_ONLY_PREFIX_CRATES: tuple[tuple[str, tuple[str, ...]], ...] = (
    ("tests/fixtures/", ("rizzdb-log", "rizzdb-txn")),
    ("crates/rizzdb-txn/tests/common/", ("rizzdb-query",)),
)

COMPAT_SMOKE_FILES: frozenset[str] = frozenset(
    {
        "scripts/compat-smoke.py",
        "scripts/verify-pg-compat.py",
        "scripts/verify-orm-compat.py",
        "scripts/pg_regress_runner.py",
        "scripts/pg_isolation_runner.py",
        "scripts/pg_rulings.py",
    }
)
COMPAT_SMOKE_PREFIXES: tuple[str, ...] = (
    "tests/pg_regress/",
    "tests/pg_isolation/",
    "tests/held_out/",
)
BENCH_SMOKE_FILES: frozenset[str] = frozenset({"scripts/bench-smoke.py"})
CLOSEOUT_META_FILES: frozenset[str] = frozenset(
    {
        "scripts/check-closeout.py",
        "scripts/check-kani.py",
        "scripts/closeout_scope.py",
        "scripts/tests/check_closeout_test.py",
        "scripts/tests/check_kani_test.py",
    }
)
CLOSEOUT_META_PREFIXES: tuple[str, ...] = (".github/workflows/",)
XTASK_INPUT_FILES: frozenset[str] = frozenset(
    {"README.md", "CONTRIBUTING.md", "SECURITY.md", "CHANGELOG.md"}
)
XTASK_INPUT_PREFIXES: tuple[str, ...] = ("docs/", "tools/xtask/")

# Binaries with explicit relaxed slow-timeout overrides in `.config/nextest.toml`.
RELAXED_CI_BINARIES: tuple[str, ...] = (
    "rizzdb::suite",
    "rizzdb-demo-shop::suite",
    "rizzdb-demo-shop::pgwire_decoupled",
    "rizzdb-txn::chunked_memory_bound",
    "rizzdb-bench::",
    "rizzdb-server::suite",
    "rizzdb-server::alloc_telemetry",
    "rizzdb-server::oom_drift_oracle",
    "rizzdb-server::adversarial_oom_oracle",
)


def detect_fast_linker_env(
    base_env: Mapping[str, str],
    extra_env: Mapping[str, str],
    *,
    sys_platform: str | None = None,
    machine: str | None = None,
    which: Callable[[str], str | None] = shutil.which,
) -> tuple[dict[str, str], str | None]:
    """Return `(env_additions, linker_name)` to enable `mold` or `lld` on Linux `x86_64`."""
    plat = sys.platform if sys_platform is None else sys_platform
    arch = platform.machine() if machine is None else machine
    if plat != "linux" or arch != "x86_64":
        return {}, None
    blocked = (LINUX_X86_RUSTFLAGS_VAR, "RUSTFLAGS")
    if any(k in base_env or k in extra_env for k in blocked):
        return {}, None
    for linker in ("mold", "lld"):
        if which(linker) is not None:
            return {LINUX_X86_RUSTFLAGS_VAR: f"-C link-arg=-fuse-ld={linker}"}, linker
    return {}, None


SHM_MIN_FREE_BYTES = 512 * 1024 * 1024


def detect_shm_tmpdir(
    base_env: Mapping[str, str],
    *,
    sys_platform: str | None = None,
    shm_root: Path = Path("/dev/shm"),
    free_bytes: Callable[[Path], int] | None = None,
) -> Path | None:
    """Return `shm_root` when Linux `/dev/shm` can back `TMPDIR` without virtualized `fsync` stalls."""
    plat = sys.platform if sys_platform is None else sys_platform
    if (
        plat != "linux"
        or "TMPDIR" in base_env
        or base_env.get("CHECK_CLOSEOUT_NO_SHM_TMPDIR") in ("1", "true", "yes")
    ):
        return None
    if not shm_root.is_dir() or not os.access(shm_root, os.W_OK | os.X_OK):
        return None
    try:
        st = None if free_bytes is not None else os.statvfs(shm_root)
        avail = free_bytes(shm_root) if free_bytes is not None else st.f_bavail * st.f_frsize  # type: ignore[union-attr]
    except OSError:
        return None
    return shm_root if avail >= SHM_MIN_FREE_BYTES else None


def find_slow_fast_tier_tests(
    junit_path: Path, *, threshold_s: float = 1.0
) -> list[tuple[float, str, str]]:
    """Return `[(seconds, classname, name), ...]` for fast-tier tests exceeding `threshold_s`."""
    if not junit_path.is_file():
        return []
    try:
        root = ET.parse(junit_path).getroot()
    except (ET.ParseError, OSError):
        return []
    slow: list[tuple[float, str, str]] = []
    for tc in root.iter("testcase"):
        raw_time = tc.attrib.get("time")
        if raw_time is None:
            continue
        try:
            secs = float(raw_time)
        except ValueError:
            continue
        if secs <= threshold_s:
            continue
        cls = tc.attrib.get("classname", "")
        name = tc.attrib.get("name", "")
        if any(cls.startswith(prefix) for prefix in RELAXED_CI_BINARIES):
            continue
        if cls == "rizzdb-txn::fast" and name.startswith("real_fs_durability::"):
            continue
        slow.append((secs, cls, name))
    slow.sort(key=lambda item: (-item[0], item[1], item[2]))
    return slow


def warn_slow_fast_tier_tests(
    junit_path: Path, *, threshold_s: float = 1.0, limit: int = 10
) -> list[tuple[float, str, str]]:
    """Print a local warning if any fast-tier test exceeded `threshold_s` solo."""
    slow = find_slow_fast_tier_tests(junit_path, threshold_s=threshold_s)
    if not slow:
        return []
    print(
        f"WARNING: {len(slow)} fast-tier test(s) exceeded {threshold_s:.1f}s solo "
        "(risk of hitting 5s CI cap under parallel load):",
        file=sys.stderr,
        flush=True,
    )
    for secs, cls, name in slow[:limit]:
        print(f"  {secs:6.2f}s  {cls} {name}", file=sys.stderr, flush=True)
    if len(slow) > limit:
        print(f"  ... and {len(slow) - limit} more", file=sys.stderr, flush=True)
    return slow


@dataclass(frozen=True)
class WorkspaceGraph:
    """Minimal workspace package directory and dependency graph from `cargo metadata --no-deps`."""

    packages: frozenset[str]
    package_dirs: Mapping[str, str]  # pkg_name -> relative POSIX dir (e.g. "crates/rizzdb-core")
    normal_rdeps: Mapping[str, frozenset[str]]  # dep -> packages with normal/build dep on `dep`
    dev_rdeps: Mapping[str, frozenset[str]]  # dep -> packages with dev-dep on `dep`

    @classmethod
    def from_cargo_metadata(cls, meta: Mapping[str, object], root: Path) -> WorkspaceGraph:
        raw_pkgs = meta.get("packages", [])
        assert isinstance(raw_pkgs, list)
        root_resolved = root.resolve()
        ws_ids = set(meta.get("workspace_members", [])) if "workspace_members" in meta else None
        pkgs = [p for p in raw_pkgs if ws_ids is None or p["id"] in ws_ids]
        names = frozenset(p["name"] for p in pkgs)
        pkg_dirs: dict[str, str] = {}
        normal_rdeps: dict[str, set[str]] = {n: set() for n in names}
        dev_rdeps: dict[str, set[str]] = {n: set() for n in names}

        for p in pkgs:
            name = p["name"]
            manifest_dir = Path(p["manifest_path"]).parent.resolve()
            try:
                rel = manifest_dir.relative_to(root_resolved).as_posix()
            except ValueError:
                rel = Path(p["manifest_path"]).parent.relative_to(root).as_posix()
            pkg_dirs[name] = "" if rel == "." else rel
            for dep in p.get("dependencies", []):
                dname = dep["name"]
                if dname not in names or dname == name:
                    continue
                kind = dep.get("kind")
                if kind == "dev":
                    dev_rdeps[dname].add(name)
                else:
                    normal_rdeps[dname].add(name)

        return cls(
            packages=names,
            package_dirs=pkg_dirs,
            normal_rdeps={k: frozenset(v) for k, v in normal_rdeps.items()},
            dev_rdeps={k: frozenset(v) for k, v in dev_rdeps.items()},
        )

    def owner_of(self, rel_path: str) -> tuple[str, str] | None:
        """Return `(pkg_name, sub_path)` for the workspace package owning `rel_path`, if any."""
        best: tuple[int, str, str] | None = None
        for name, pdir in self.package_dirs.items():
            if not pdir:
                continue
            prefix = pdir + "/"
            if rel_path.startswith(prefix):
                sub = rel_path[len(prefix) :]
                if best is None or len(pdir) > best[0]:
                    best = (len(pdir), name, sub)
        return None if best is None else (best[1], best[2])

    def expand_lib_rdeps(self, seeds: Iterable[str]) -> frozenset[str]:
        """Transitive reverse-dependency closure over normal and build dependencies."""
        seen: set[str] = set()
        stack = [s for s in seeds if s in self.packages]
        while stack:
            cur = stack.pop()
            if cur in seen:
                continue
            seen.add(cur)
            for nxt in self.normal_rdeps.get(cur, ()):
                if nxt not in seen:
                    stack.append(nxt)
        return frozenset(seen)

    def expand_dev_consumers(self, lib_affected: Iterable[str]) -> frozenset[str]:
        """Direct packages that dev-depend on any crate in `lib_affected`."""
        consumers: set[str] = set()
        for pkg in lib_affected:
            consumers.update(self.dev_rdeps.get(pkg, ()))
        return frozenset(consumers)


@dataclass(frozen=True)
class ChangeScope:
    """Classified impact of a set of changed repository paths."""

    base_ref: str | None
    changed_files: tuple[str, ...]
    fallback_reason: str | None
    lib_affected: frozenset[str]
    lib_or_dev_affected: frozenset[str]
    test_affected: frozenset[str]
    compat_smoke_changed: bool
    bench_smoke_changed: bool
    closeout_meta_changed: bool
    xtask_inputs_changed: bool
    any_rs_changed: bool

    @property
    def needs_bench_smoke(self) -> bool:
        return self.bench_smoke_changed or ("rizzdb-bench" in self.lib_affected)

    @property
    def needs_compat_smoke(self) -> bool:
        return self.compat_smoke_changed or ("rizzdb-server" in self.lib_affected)

    @property
    def needs_xtask(self) -> bool:
        return self.xtask_inputs_changed or bool(self.test_affected) or self.any_rs_changed

    @property
    def needs_fmt(self) -> bool:
        return self.any_rs_changed or bool(self.test_affected)

    def summary(self, kept: int, total: int) -> str:
        if self.fallback_reason:
            return f"changed-scope: falling back to full --pre-push ({self.fallback_reason})"
        ref = self.base_ref or "HEAD"
        if not self.changed_files:
            return f"changed-scope (since {ref}, 0 files): no changes ({kept}/{total} steps)"
        lib_s = ",".join(sorted(self.lib_affected)) or "none"
        test_s = ",".join(sorted(self.test_affected)) or "none"
        return (
            f"changed-scope (since {ref}, {len(self.changed_files)} file(s)): "
            f"lib=[{lib_s}] test=[{test_s}] ({kept}/{total} steps)"
        )


def load_workspace_graph(root: Path) -> WorkspaceGraph:
    raw = subprocess.check_output(
        ["cargo", "metadata", "--no-deps", "--format-version", "1"],
        cwd=root,
        text=True,
    )
    return WorkspaceGraph.from_cargo_metadata(json.loads(raw), root)


def _git_ok(root: Path, *args: str) -> str | None:
    res = subprocess.run(["git", *args], cwd=root, capture_output=True, text=True, check=False)
    return res.stdout.strip() if res.returncode == 0 else None


def detect_changed_files(
    root: Path, since: str | None = None
) -> tuple[str | None, list[str] | None, str | None]:
    """Return `(resolved_ref, changed_paths, error_reason)`.

    Compares the merge-base of `since` (default: `origin/main`, falling back to `HEAD~1`, then
    `HEAD`) with the current working tree (staged + unstaged) plus untracked non-ignored files.
    """
    if since is not None:
        if _git_ok(root, "rev-parse", "--verify", f"{since}^{{commit}}") is None:
            return None, None, f"unknown git ref {since!r}"
        base_label = since
        diff_base = _git_ok(root, "merge-base", since, "HEAD") or since
    else:
        base_label = None
        diff_base = None
        for candidate in ("origin/main", "HEAD~1", "HEAD"):
            if _git_ok(root, "rev-parse", "--verify", f"{candidate}^{{commit}}") is not None:
                base_label = candidate
                diff_base = _git_ok(root, "merge-base", candidate, "HEAD") or candidate
                break
        if diff_base is None:
            return None, None, "could not resolve a git base ref"

    diff_res = subprocess.run(
        ["git", "diff", "--name-only", "-z", diff_base],
        cwd=root,
        capture_output=True,
        check=False,
    )
    if diff_res.returncode != 0:
        return base_label, None, f"git diff failed against {base_label}"
    untracked_res = subprocess.run(
        ["git", "ls-files", "--others", "--exclude-standard", "-z"],
        cwd=root,
        capture_output=True,
        check=False,
    )
    if untracked_res.returncode != 0:
        return base_label, None, "git ls-files failed"

    files: set[str] = set()
    for raw_bytes in (diff_res.stdout, untracked_res.stdout):
        for chunk in raw_bytes.split(b"\0"):
            if chunk:
                files.add(chunk.decode("utf-8", errors="surrogateescape").replace("\\", "/"))
    return base_label, sorted(files), None


def analyze_changes(
    changed_files: Sequence[str] | None,
    graph: WorkspaceGraph,
    *,
    base_ref: str | None = None,
    error_reason: str | None = None,
) -> ChangeScope:
    """Classify `changed_files` against `graph` into affected packages and smoke flags."""
    if error_reason is not None or changed_files is None:
        return ChangeScope(
            base_ref=base_ref,
            changed_files=(),
            fallback_reason=error_reason or "unavailable diff",
            lib_affected=graph.packages,
            lib_or_dev_affected=graph.packages,
            test_affected=graph.packages,
            compat_smoke_changed=True,
            bench_smoke_changed=True,
            closeout_meta_changed=True,
            xtask_inputs_changed=True,
            any_rs_changed=True,
        )

    def _norm(path: str) -> str:
        p = path.replace("\\", "/")
        while p.startswith("./"):
            p = p[2:]
        return p

    normalized = tuple(sorted({_norm(p) for p in changed_files if p}))
    for path in normalized:
        if path in FULL_FALLBACK_FILES or any(path.startswith(p) for p in FULL_FALLBACK_PREFIXES):
            return ChangeScope(
                base_ref=base_ref,
                changed_files=normalized,
                fallback_reason=f"root config {path} changed",
                lib_affected=graph.packages,
                lib_or_dev_affected=graph.packages,
                test_affected=graph.packages,
                compat_smoke_changed=True,
                bench_smoke_changed=True,
                closeout_meta_changed=True,
                xtask_inputs_changed=True,
                any_rs_changed=True,
            )

    direct_lib: set[str] = set()
    direct_test_only: set[str] = set()
    compat_smoke_changed = False
    bench_smoke_changed = False
    closeout_meta_changed = False
    xtask_inputs_changed = False
    any_rs_changed = False

    for path in normalized:
        if path.endswith(".rs"):
            any_rs_changed = True
        if path in COMPAT_SMOKE_FILES or any(path.startswith(p) for p in COMPAT_SMOKE_PREFIXES):
            compat_smoke_changed = True
        if path in BENCH_SMOKE_FILES:
            bench_smoke_changed = True
        if path in CLOSEOUT_META_FILES or any(path.startswith(p) for p in CLOSEOUT_META_PREFIXES):
            closeout_meta_changed = True
        if path in XTASK_INPUT_FILES or any(path.startswith(p) for p in XTASK_INPUT_PREFIXES):
            xtask_inputs_changed = True

        for extra_pkg in TEST_ONLY_FILE_CRATES.get(path, ()):
            if extra_pkg in graph.packages:
                direct_test_only.add(extra_pkg)
        for prefix, extra_pkgs in TEST_ONLY_PREFIX_CRATES:
            if path.startswith(prefix):
                for extra_pkg in extra_pkgs:
                    if extra_pkg in graph.packages:
                        direct_test_only.add(extra_pkg)

        owner = graph.owner_of(path)
        if owner is not None:
            pkg, sub = owner
            if sub.startswith("tests/"):
                direct_test_only.add(pkg)
            else:
                direct_lib.add(pkg)

    lib_affected = graph.expand_lib_rdeps(direct_lib)
    dev_consumers = graph.expand_dev_consumers(lib_affected)
    lib_or_dev_affected = lib_affected | dev_consumers
    test_affected = lib_or_dev_affected | frozenset(direct_test_only)

    return ChangeScope(
        base_ref=base_ref,
        changed_files=normalized,
        fallback_reason=None,
        lib_affected=lib_affected,
        lib_or_dev_affected=lib_or_dev_affected,
        test_affected=test_affected,
        compat_smoke_changed=compat_smoke_changed,
        bench_smoke_changed=bench_smoke_changed,
        closeout_meta_changed=closeout_meta_changed,
        xtask_inputs_changed=xtask_inputs_changed,
        any_rs_changed=any_rs_changed,
    )


def _rewrite_package_flags(cmd: list[str], keep_pkgs: Sequence[str]) -> list[str]:
    """Replace existing `-p <pkg>` flags (or `--workspace`) with `-p` for each package in `keep_pkgs`."""
    out: list[str] = []
    inserted = False
    i = 0
    while i < len(cmd):
        tok = cmd[i]
        if tok == "--workspace":
            for pkg in keep_pkgs:
                out.extend(["-p", pkg])
            inserted = True
            i += 1
        elif tok == "-p" and i + 1 < len(cmd):
            if not inserted:
                for pkg in keep_pkgs:
                    out.extend(["-p", pkg])
                inserted = True
            i += 2
        else:
            out.append(tok)
            i += 1
    return out


def scope_pre_push_steps(
    plan: list[Step],
    scope: ChangeScope,
    graph: WorkspaceGraph,
    *,
    loom_crates: Sequence[str],
    no_std_crates: Sequence[str],
    kani_crates: Sequence[str] = (),
) -> list[Step]:
    """Filter and scope a `--pre-push` step list according to `scope`."""
    if scope.fallback_reason is not None:
        return plan

    all_non_bench = graph.packages - {"rizzdb-bench"}
    ci_pkgs = sorted(scope.test_affected - {"rizzdb-bench"})
    loom_pkgs = [p for p in loom_crates if p in scope.lib_or_dev_affected]
    no_std_pkgs = [p for p in no_std_crates if p in scope.lib_affected]
    kani_pkgs = [p for p in kani_crates if p in scope.lib_affected]
    kani_script_changed = "scripts/check-kani.py" in scope.changed_files
    doc_pkgs = sorted(scope.lib_affected)

    scoped: list[Step] = []
    for label, cmd, env in plan:
        if label == "fmt":
            if scope.needs_fmt:
                scoped.append((label, cmd, env))
        elif label == "check-closeout tests":
            if scope.closeout_meta_changed or scope.test_affected:
                scoped.append((label, cmd, env))
        elif label in (
            "build xtask",
            "xtask check-disallowed",
            "xtask count-lines",
            "xtask health --check",
        ):
            if scope.needs_xtask:
                scoped.append((label, cmd, env))
        elif label == "clippy (all targets)":
            if scope.test_affected:
                scoped.append((label, cmd, env))
        elif label == "clippy (lib/bins)":
            if scope.lib_affected:
                scoped.append((label, cmd, env))
        elif label == "rustdoc (all features)":
            if doc_pkgs:
                new_cmd = (
                    cmd
                    if len(doc_pkgs) == len(graph.packages)
                    else _rewrite_package_flags(cmd, doc_pkgs)
                )
                scoped.append((label, new_cmd, env))
            if any(f.startswith("demo/shop/") for f in scope.changed_files):
                scoped.append(
                    (
                        "cargo check (release demo-shop)",
                        [
                            "cargo",
                            "check",
                            "--release",
                            "-p",
                            "rizzdb-demo-shop",
                            "--bin",
                            "rizzdb-demo-shop",
                        ],
                        {},
                    )
                )
        elif label == "cargo check (no_std)":
            if no_std_pkgs:
                scoped.append((label, _rewrite_package_flags(cmd, no_std_pkgs), env))
        elif label == "cargo check (loom)":
            if loom_pkgs:
                scoped.append((label, _rewrite_package_flags(cmd, loom_pkgs), env))
        elif label == "cargo check (kani)":
            if kani_script_changed:
                scoped.append((label, cmd, env))
            elif kani_pkgs:
                if len(kani_pkgs) == len(kani_crates):
                    scoped.append((label, cmd, env))
                else:
                    scoped.append((label, [*cmd, "--crates", ",".join(kani_pkgs)], env))
        elif label in ("cargo test (shuttle --no-run)", "cargo test (shuttle)"):
            if "rizzdb-txn" in scope.lib_or_dev_affected:
                scoped.append((label, cmd, env))
        elif label == "nextest (ci --no-run)":
            if scope.test_affected:
                scoped.append((label, cmd, env))
        elif label == "nextest (ci)":
            if ci_pkgs:
                if set(ci_pkgs) == all_non_bench:
                    scoped.append((label, cmd, env))
                else:
                    filt = " | ".join(f"package({p})" for p in ci_pkgs)
                    scoped.append((label, [*cmd, "-E", filt], env))
        elif label == "nextest (sql::spill column)":
            if "rizzdb-query" in scope.test_affected:
                scoped.append((label, cmd, env))
        elif label in (
            "nextest (rizzdb-bench fast)",
            "nextest (rizzdb-bench sim column smoke)",
            "nextest (rizzdb-bench WideRows smoke)",
            "nextest (rizzdb-bench drift smoke)",
        ):
            if "rizzdb-bench" in scope.test_affected:
                scoped.append((label, cmd, env))
        elif label == "build runtime bins":
            if scope.needs_bench_smoke or scope.needs_compat_smoke:
                scoped.append((label, cmd, env))
        elif label == "bench-smoke (quick)":
            if scope.needs_bench_smoke:
                scoped.append((label, cmd, env))
        elif label == "compat smoke":
            if scope.needs_compat_smoke:
                scoped.append((label, cmd, env))
        else:
            # Unknown future step: keep conservatively rather than silently dropping it.
            scoped.append((label, cmd, env))
    return scoped


def scope_pre_push_plan(
    plan: list[Step],
    *,
    root: Path,
    loom_crates: Sequence[str],
    no_std_crates: Sequence[str],
    kani_crates: Sequence[str] = (),
    since: str | None = None,
    changed_files: list[str] | None = None,
    graph: WorkspaceGraph | None = None,
) -> tuple[list[Step], ChangeScope, str | None]:
    """Return `(scoped_plan, scope, explicit_ref_error)` for `--pre-push --changed`."""
    ws_graph = graph if graph is not None else load_workspace_graph(root)
    if changed_files is not None:
        base_ref, files, err = since or "HEAD", changed_files, None
    else:
        base_ref, files, err = detect_changed_files(root, since=since)
        if since is not None and err is not None:
            return plan, analyze_changes(None, ws_graph, error_reason=err), err
    scope = analyze_changes(files, ws_graph, base_ref=base_ref, error_reason=err)
    scoped = scope_pre_push_steps(
        plan,
        scope,
        ws_graph,
        loom_crates=loom_crates,
        no_std_crates=no_std_crates,
        kani_crates=kani_crates,
    )
    return scoped, scope, None


def write_status(text: str, path: Path) -> None:
    """Persist run state so a later run can report an abrupt kill."""
    with contextlib.suppress(OSError):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text + "\n", encoding="utf-8")


def previous_run_note(path: Path) -> str | None:
    """Report a previous run that stopped mid-step (state=running and pid gone)."""
    with contextlib.suppress(OSError, ValueError):
        f = dict(x.split("=", 1) for x in path.read_text(encoding="utf-8").split() if "=" in x)
        if f.get("state") != "running":
            return None
        proc = Path(f"/proc/{f['pid']}")
        if Path("/proc/self").exists():
            with contextlib.suppress(OSError, IndexError):
                state = (proc / "stat").read_text(encoding="utf-8").rsplit(")", 1)[1].split()[0]
                if state != "Z" and b"check-closeout" in (proc / "cmdline").read_bytes():
                    return None
        else:
            with contextlib.suppress(ProcessLookupError):
                os.kill(int(f["pid"]), 0)
                return None
        return (
            f"note: the previous run (pid {f['pid']}) stopped during step {f.get('step')} "
            f"{f.get('label')} without finishing (killed?)"
        )
    return None
