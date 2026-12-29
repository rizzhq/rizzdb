#!/usr/bin/env python3
"""Pack and restore CI-warmed Cargo build caches for fresh devbox environments.

GitHub Actions (`.github/workflows/devbox-cache.yml`) runs `pack` on `ubuntu-24.04` under the
exact devbox workspace and toolchain paths (`/home/antigravity/rizzhq/rizzdb`, `/opt/cargo`,
`/opt/rustup`) and uploads `manifest.json`, `target.tar.zst`, and `registry.tar.zst` as an
Actions artifact.

Fresh devbox VMs run `restore` to download the latest compatible artifact via `gh`, unpack
`target/` and `$CARGO_HOME/registry/` with PAX nanosecond timestamps intact, and restore
git-blob-verified `mtime`s on unchanged tracked files so Cargo skips recompiling untouched
third-party and workspace crates (even on shallow clones).

Usage:
  scripts/devbox-cache.py restore [--force] [--best-effort] [--run-id ID | --from-dir DIR]
  scripts/devbox-cache.py pack --out-dir DIR [--zstd-level 6] [--dry-run]
  scripts/devbox-cache.py status [--repo OWNER/REPO]
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
from collections.abc import Callable, Mapping, Sequence
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[1]
SCHEMA_VERSION = 1
DEFAULT_REPO = "rizzhq/rizzdb"
WORKFLOW_FILE = "devbox-cache.yml"
ARTIFACT_NAME = "devbox-cache-x86_64-linux"
MANIFEST_NAME = "manifest.json"
TARGET_ARCHIVE_NAME = "target.tar.zst"
REGISTRY_ARCHIVE_NAME = "registry.tar.zst"
LINUX_X86_RUSTFLAGS_VAR = "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS"

TARGET_EXCLUDES: tuple[str, ...] = (
    "target/*/incremental",
    "target/*/*/incremental",
    "target/doc",
    "target/bench-smoke-ci",
    "target/tmp",
    "target/*.tar.zst",
    "target/devbox-cache*",
    "experimental/target/*/incremental",
    "experimental/target/*/*/incremental",
)
REGISTRY_EXCLUDES: tuple[str, ...] = (
    "registry/.package-cache",
    "registry/.package-cache-mutate",
)


def resolve_cargo_home(env: Mapping[str, str] | None = None) -> Path:
    """Return resolved `CARGO_HOME` (defaulting to `~/.cargo`)."""
    source = os.environ if env is None else env
    raw = source.get("CARGO_HOME")
    if raw:
        return Path(raw).expanduser().resolve()
    return (Path.home() / ".cargo").resolve()


def resolve_rustup_home(env: Mapping[str, str] | None = None) -> Path:
    """Return resolved `RUSTUP_HOME` (defaulting to `~/.rustup`)."""
    source = os.environ if env is None else env
    raw = source.get("RUSTUP_HOME")
    if raw:
        return Path(raw).expanduser().resolve()
    return (Path.home() / ".rustup").resolve()


def sha256_file(path: Path) -> str:
    """Return the hex SHA-256 digest of `path`."""
    h = hashlib.sha256()
    with path.open("rb") as f:
        while chunk := f.read(1024 * 1024):
            h.update(chunk)
    return h.hexdigest()


def run_capture(argv: Sequence[str], *, cwd: Path = ROOT) -> str:
    """Run `argv` and return stripped stdout, raising RuntimeError on failure."""
    res = subprocess.run(argv, cwd=cwd, capture_output=True, text=True, check=False)
    if res.returncode != 0:
        detail = (res.stderr or res.stdout).strip()
        raise RuntimeError(f"command failed ({res.returncode}): {' '.join(argv)}\n{detail}")
    return res.stdout.strip()


def detect_rustc_version() -> str:
    """Return exact `rustc -vV` output."""
    return run_capture(["rustc", "-vV"])


def detect_git_commit(root: Path = ROOT) -> str:
    """Return full 40-hex HEAD commit SHA."""
    return run_capture(["git", "-C", str(root), "rev-parse", "HEAD"])


def parse_git_ls_files_s(raw: bytes) -> dict[str, str]:
    """Parse `git ls-files -s -z` output into `{rel_path: blob_sha}`."""
    result: dict[str, str] = {}
    for entry in raw.split(b"\0"):
        if not entry:
            continue
        meta, sep, path_bytes = entry.partition(b"\t")
        if not sep:
            continue
        parts = meta.decode("utf-8", errors="replace").split()
        if len(parts) < 2:
            continue
        mode, blob_sha = parts[0], parts[1]
        # Skip symlinks (120000) and submodules (160000); regular files are 100644/100755.
        if not mode.startswith("100"):
            continue
        result[path_bytes.decode("utf-8")] = blob_sha
    return result


def parse_git_status_porcelain_z(raw: bytes) -> set[str]:
    """Parse `git status --porcelain -z` output into the set of dirty/untracked relative paths."""
    dirty: set[str] = set()
    tokens = raw.split(b"\0")
    i = 0
    while i < len(tokens):
        tok = tokens[i]
        i += 1
        if not tok:
            continue
        if len(tok) < 4:
            continue
        status = tok[:2].decode("utf-8", errors="replace")
        path = tok[3:].decode("utf-8")
        dirty.add(path)
        # Renames/copies (`R`/`C` in index or worktree) carry an extra NUL-terminated source path.
        if ("R" in status or "C" in status) and i < len(tokens):
            orig = tokens[i].decode("utf-8")
            if orig:
                dirty.add(orig)
            i += 1
    return dirty


def git_tracked_blobs(root: Path = ROOT) -> dict[str, str]:
    """Return `{rel_path: blob_sha}` for all regular tracked files in `root`."""
    res = subprocess.run(
        ["git", "-C", str(root), "ls-files", "-s", "-z"],
        capture_output=True,
        check=False,
    )
    if res.returncode != 0:
        raise RuntimeError(f"git ls-files failed: {res.stderr.decode('utf-8', errors='replace')}")
    return parse_git_ls_files_s(res.stdout)


def git_dirty_paths(root: Path = ROOT) -> set[str]:
    """Return relative paths with local modifications, staged changes, or untracked entries."""
    res = subprocess.run(
        ["git", "-C", str(root), "status", "--porcelain", "-z"],
        capture_output=True,
        check=False,
    )
    if res.returncode != 0:
        raise RuntimeError(f"git status failed: {res.stderr.decode('utf-8', errors='replace')}")
    return parse_git_status_porcelain_z(res.stdout)


def collect_tracked_file_mtimes(root: Path = ROOT) -> dict[str, list[Any]]:
    """Collect `{rel_path: [blob_sha, mtime_ns]}` for all clean regular tracked files."""
    blobs = git_tracked_blobs(root)
    dirty = git_dirty_paths(root)
    out: dict[str, list[Any]] = {}
    for rel_path, blob_sha in sorted(blobs.items()):
        if rel_path in dirty:
            continue
        full = root / rel_path
        try:
            st = full.lstat()
        except FileNotFoundError:
            continue
        if full.is_symlink() or not full.is_file():
            continue
        out[rel_path] = [blob_sha, st.st_mtime_ns]
    return out


def restore_tracked_file_mtimes(
    tracked_manifest: Mapping[str, Sequence[Any]],
    *,
    root: Path = ROOT,
    blobs: Mapping[str, str] | None = None,
    dirty: set[str] | None = None,
    utime: Callable[[Path, tuple[int, int] | None], None] | None = None,
    cache_watermark_ns: int | None = None,
    now_ns: int | None = None,
) -> tuple[int, int, int]:
    """Restore cached nanosecond `mtime`s for clean tracked files whose git blob SHA matches.

    Returns `(matched, changed, skipped_dirty)`.
    For modified, newly added, or dirty files whose `mtime` could be older than or equal to
    restored build artifacts (<= `cache_watermark_ns`, or equal to `cached_mtime_ns`), bumps the
    file's `mtime` strictly past the watermark so Cargo never links stale cached artifacts.
    """
    local_blobs = git_tracked_blobs(root) if blobs is None else blobs
    local_dirty = git_dirty_paths(root) if dirty is None else dirty
    set_time = (
        (lambda p, ns: os.utime(p, ns=ns) if ns is not None else os.utime(p, None))
        if utime is None
        else utime
    )
    current_ns = time.time_ns() if now_ns is None else now_ns
    watermark_ns = 0 if cache_watermark_ns is None else cache_watermark_ns
    for entry in tracked_manifest.values():
        if len(entry) == 2:
            watermark_ns = max(watermark_ns, int(entry[1]))

    def bump_if_stale(path: Path, *, exact_ns: int | None = None) -> None:
        st_ns = path.stat().st_mtime_ns
        if (exact_ns is not None and st_ns == exact_ns) or (
            watermark_ns > 0 and st_ns <= watermark_ns
        ):
            if current_ns > watermark_ns:
                set_time(path, None)
            else:
                bumped = watermark_ns + 1_000_000_000
                set_time(path, (bumped, bumped))

    matched = 0
    changed = 0
    skipped_dirty = 0
    for rel_path, local_sha in local_blobs.items():
        full = root / rel_path
        if rel_path in local_dirty:
            if not full.is_symlink() and full.is_file():
                bump_if_stale(full)
            skipped_dirty += 1
            continue
        if full.is_symlink() or not full.is_file():
            continue
        entry = tracked_manifest.get(rel_path)
        if entry is None or len(entry) != 2:
            bump_if_stale(full)
            changed += 1
            continue
        cached_sha, cached_mtime_ns = str(entry[0]), int(entry[1])
        if cached_sha == local_sha:
            set_time(full, (cached_mtime_ns, cached_mtime_ns))
            matched += 1
        else:
            bump_if_stale(full, exact_ns=cached_mtime_ns)
            changed += 1
    return matched, changed, skipped_dirty


def resolve_cargo_incremental(env: Mapping[str, str] | None = None) -> str:
    """Return effective `CARGO_INCREMENTAL` setting (`"default"` when unset)."""
    source = os.environ if env is None else env
    raw = source.get("CARGO_INCREMENTAL")
    return "default" if raw is None or raw == "" else raw


def find_large_exe_excludes(
    root: Path,
    target_entries: Sequence[str],
    *,
    max_exe_bytes: int,
) -> list[str]:
    """Return relative paths of large linked executable units/binaries to omit from `target.tar.zst`.

    Cargo 1.100 stores each compiled unit under `<target>/<profile>/build/<pkg>/<hash>/out/`.
    Omitting unit directories whose `out/` contains a large standalone executable (no extension,
    size > `max_exe_bytes`) plus matching top-level linked binaries keeps all `.rlib`, `.rmeta`,
    proc-macro `.so`, build-script, and small tool (`xtask`) artifacts intact while cutting the
    compressed archive by ~3x (fast re-link via `mold`).
    """
    if max_exe_bytes <= 0:
        return []
    excludes: set[str] = set()
    for entry in target_entries:
        base = root / entry
        if not base.is_dir():
            continue
        profile_dirs: list[Path] = []
        for child in base.iterdir():
            if not child.is_dir() or child.is_symlink():
                continue
            if (child / "build").is_dir():
                profile_dirs.append(child)
            for grand in child.iterdir():
                if grand.is_dir() and not grand.is_symlink() and (grand / "build").is_dir():
                    profile_dirs.append(grand)
        for prof in profile_dirs:
            for item in prof.iterdir():
                if item.is_symlink() or not item.is_file() or item.suffix != "":
                    continue
                if item.stat().st_size > max_exe_bytes:
                    excludes.add(item.relative_to(root).as_posix())
                    dep = item.with_name(item.name + ".d")
                    if dep.is_file():
                        excludes.add(dep.relative_to(root).as_posix())
            build_dir = prof / "build"
            for pkg_dir in build_dir.iterdir():
                if not pkg_dir.is_dir() or pkg_dir.is_symlink():
                    continue
                for unit_dir in pkg_dir.iterdir():
                    out_dir = unit_dir / "out"
                    if not out_dir.is_dir() or out_dir.is_symlink():
                        continue
                    for out_file in out_dir.iterdir():
                        if (
                            not out_file.is_symlink()
                            and out_file.is_file()
                            and out_file.suffix == ""
                            and out_file.stat().st_size > max_exe_bytes
                        ):
                            excludes.add(unit_dir.relative_to(root).as_posix())
                            break
    return sorted(excludes)


def check_manifest_compatibility(
    manifest: Mapping[str, Any],
    *,
    rustc_version: str,
    workspace_path: Path,
    cargo_home: Path,
    cargo_incremental: str = "default",
) -> list[str]:
    """Return a list of incompatibility reasons (empty list means compatible)."""
    issues: list[str] = []
    if manifest.get("schema_version") != SCHEMA_VERSION:
        issues.append(
            f"schema_version mismatch: cache={manifest.get('schema_version')!r}, "
            f"expected={SCHEMA_VERSION}"
        )
    if manifest.get("rustc_version") != rustc_version:
        issues.append(
            f"rustc mismatch:\n  cache: {manifest.get('rustc_version')!r}\n"
            f"  local: {rustc_version!r}"
        )
    if manifest.get("workspace_path") != str(workspace_path.resolve()):
        issues.append(
            f"workspace_path mismatch: cache={manifest.get('workspace_path')!r}, "
            f"local={str(workspace_path.resolve())!r}"
        )
    if manifest.get("cargo_home") != str(cargo_home.resolve()):
        issues.append(
            f"cargo_home mismatch: cache={manifest.get('cargo_home')!r}, "
            f"local={str(cargo_home.resolve())!r}"
        )
    cached_inc = manifest.get("cargo_incremental")
    if cached_inc is not None and str(cached_inc) != cargo_incremental:
        issues.append(
            f"CARGO_INCREMENTAL mismatch: cache={cached_inc!r}, local={cargo_incremental!r}"
        )
    return issues


def is_target_populated(root: Path = ROOT) -> bool:
    """Return True when `target/` already holds Cargo build directories."""
    target = root / "target"
    if not target.is_dir():
        return False
    for sub in ("debug", "release", "loom", "shuttle", "release-checked"):
        if (target / sub).is_dir():
            return True
    return False


def tar_pack_cmd(
    *,
    archive: Path,
    cwd: Path,
    entries: Sequence[str],
    excludes: Sequence[str],
    zstd_level: int,
    exclude_from: Path | None = None,
) -> list[str]:
    """Build a GNU tar command preserving PAX nanosecond mtimes with zstd compression."""
    cmd = [
        "tar",
        "--format=posix",
        "-I",
        f"zstd -T0 -{zstd_level}",
        "-cf",
        str(archive),
        "-C",
        str(cwd),
    ]
    for pat in excludes:
        cmd.extend(["--exclude", pat])
    if exclude_from is not None:
        cmd.extend(["--exclude-from", str(exclude_from)])
    cmd.extend(entries)
    return cmd


def tar_unpack_cmd(*, archive: Path, dest: Path) -> list[str]:
    """Build a GNU tar command extracting a zstd archive while preserving mtimes."""
    return [
        "tar",
        "-I",
        "zstd -d",
        "-xf",
        str(archive),
        "-C",
        str(dest),
    ]


def select_latest_artifact_run(
    runs: Sequence[Mapping[str, Any]],
    fetch_artifacts: Callable[[int], Sequence[Mapping[str, Any]]],
    *,
    artifact_name: str = ARTIFACT_NAME,
) -> tuple[Mapping[str, Any], Mapping[str, Any]] | None:
    """Return `(run, artifact)` for the newest successful run with a non-expired cache artifact."""
    candidates = [
        r
        for r in runs
        if r.get("status") == "completed" and r.get("conclusion") == "success" and r.get("id")
    ]
    candidates.sort(key=lambda r: int(r.get("run_number", 0)), reverse=True)
    for run in candidates:
        run_id = int(run["id"])
        for art in fetch_artifacts(run_id):
            if art.get("name") == artifact_name and not art.get("expired", False):
                return run, art
    return None


def gh_api_json(endpoint: str) -> dict[str, Any]:
    """Call `gh api` and parse JSON output."""
    raw = run_capture(["gh", "api", endpoint])
    data = json.loads(raw)
    if not isinstance(data, dict):
        raise TypeError(f"unexpected JSON response from gh api {endpoint}")
    return data


def find_latest_remote_cache(
    repo: str, *, run_id: int | None = None
) -> tuple[Mapping[str, Any], Mapping[str, Any]] | None:
    """Query GitHub Actions for the latest non-expired devbox cache artifact on `main`."""
    if run_id is not None:
        run = gh_api_json(f"repos/{repo}/actions/runs/{run_id}")
        artifacts = gh_api_json(f"repos/{repo}/actions/runs/{run_id}/artifacts").get(
            "artifacts", []
        )
        for art in artifacts:
            if art.get("name") == ARTIFACT_NAME and not art.get("expired", False):
                return run, art
        return None

    runs = gh_api_json(
        f"repos/{repo}/actions/workflows/{WORKFLOW_FILE}/runs?branch=main&status=success&per_page=10"
    ).get("workflow_runs", [])
    return select_latest_artifact_run(
        runs,
        lambda rid: gh_api_json(f"repos/{repo}/actions/runs/{rid}/artifacts").get("artifacts", []),
    )


def format_mb(size_bytes: int) -> str:
    """Format byte size in MiB."""
    return f"{size_bytes / (1024 * 1024):.1f} MiB"


def cmd_pack(args: argparse.Namespace) -> int:
    """Pack `target/` and `$CARGO_HOME/registry/` with a compatibility and mtime manifest."""
    if not args.dry_run and shutil.which("zstd") is None:
        print("devbox-cache: 'zstd' is required for pack (install zstd)", file=sys.stderr)
        return 1

    root = Path(args.root).resolve()
    cargo_home = resolve_cargo_home()
    rustup_home = resolve_rustup_home()
    cargo_incremental = resolve_cargo_incremental()
    out_dir = Path(args.out_dir).resolve()

    target_entries: list[str] = []
    if (root / "target").is_dir():
        target_entries.append("target")
    if (root / "experimental" / "target").is_dir():
        target_entries.append("experimental/target")
        if (root / "experimental" / "Cargo.lock").is_file():
            target_entries.append("experimental/Cargo.lock")
    if not target_entries:
        print(f"devbox-cache: no target/ directory under {root}", file=sys.stderr)
        return 1

    registry_entries: list[str] = []
    for sub in ("registry/index", "registry/cache", "registry/src"):
        if (cargo_home / sub).is_dir():
            registry_entries.append(sub)
    if not registry_entries:
        print(f"devbox-cache: no registry/{{index,cache,src}} under {cargo_home}", file=sys.stderr)
        return 1

    max_exe_bytes = max(0, int(args.max_exe_mb)) * 1024 * 1024
    large_exe_excludes = find_large_exe_excludes(root, target_entries, max_exe_bytes=max_exe_bytes)

    target_archive = out_dir / TARGET_ARCHIVE_NAME
    registry_archive = out_dir / REGISTRY_ARCHIVE_NAME
    manifest_path = out_dir / MANIFEST_NAME

    registry_cmd = tar_pack_cmd(
        archive=registry_archive,
        cwd=cargo_home,
        entries=registry_entries,
        excludes=REGISTRY_EXCLUDES,
        zstd_level=args.zstd_level,
    )

    if args.dry_run:
        target_cmd = tar_pack_cmd(
            archive=target_archive,
            cwd=root,
            entries=target_entries,
            excludes=TARGET_EXCLUDES,
            zstd_level=args.zstd_level,
        )
        print("dry-run pack:")
        print("  target:", " ".join(target_cmd))
        print(f"  pruned_large_exe_paths: {len(large_exe_excludes)}")
        print("  registry:", " ".join(registry_cmd))
        print("  manifest:", manifest_path)
        return 0

    out_dir.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="rizzdb-devbox-pack-") as tmp:
        exclude_file: Path | None = None
        if large_exe_excludes:
            exclude_file = Path(tmp) / "excludes.txt"
            exclude_file.write_text("\n".join(large_exe_excludes) + "\n", encoding="utf-8")
        target_cmd = tar_pack_cmd(
            archive=target_archive,
            cwd=root,
            entries=target_entries,
            excludes=TARGET_EXCLUDES,
            zstd_level=args.zstd_level,
            exclude_from=exclude_file,
        )

        t0 = time.monotonic()
        print(
            f"devbox-cache: packing {target_entries} (pruning {len(large_exe_excludes)} "
            f"large exe path(s) > {args.max_exe_mb} MiB) -> {target_archive}",
            flush=True,
        )
        res = subprocess.run(target_cmd, check=False)
        if res.returncode != 0:
            return res.returncode

    t1 = time.monotonic()
    print(f"devbox-cache: packing {registry_entries} -> {registry_archive}", flush=True)
    res = subprocess.run(registry_cmd, check=False)
    if res.returncode != 0:
        return res.returncode

    t2 = time.monotonic()
    tracked_files = collect_tracked_file_mtimes(root)
    cargo_lock = root / "Cargo.lock"
    manifest: dict[str, Any] = {
        "schema_version": SCHEMA_VERSION,
        "created_at_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "packed_at_ns": time.time_ns(),
        "commit": detect_git_commit(root),
        "cargo_lock_sha256": sha256_file(cargo_lock) if cargo_lock.is_file() else "",
        "rustc_version": detect_rustc_version(),
        "workspace_path": str(root),
        "cargo_home": str(cargo_home),
        "rustup_home": str(rustup_home),
        "cargo_incremental": cargo_incremental,
        "rustflags": os.environ.get(LINUX_X86_RUSTFLAGS_VAR, ""),
        "target_entries": target_entries,
        "pruned_large_exe_count": len(large_exe_excludes),
        "archives": {
            TARGET_ARCHIVE_NAME: {
                "sha256": sha256_file(target_archive),
                "size_bytes": target_archive.stat().st_size,
            },
            REGISTRY_ARCHIVE_NAME: {
                "sha256": sha256_file(registry_archive),
                "size_bytes": registry_archive.stat().st_size,
            },
        },
        "tracked_files": tracked_files,
    }
    manifest_path.write_text(
        json.dumps(manifest, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )
    t3 = time.monotonic()
    print(
        f"devbox-cache: packed target={format_mb(target_archive.stat().st_size)} ({t1 - t0:.1f}s), "
        f"registry={format_mb(registry_archive.stat().st_size)} ({t2 - t1:.1f}s), "
        f"manifest={len(tracked_files)} tracked files ({t3 - t2:.1f}s)",
        flush=True,
    )
    return 0


def max_target_artifact_mtime_ns(root: Path, target_entries: Sequence[str]) -> int:
    """Return the maximum nanosecond `mtime` observed across restored Cargo build directories."""
    max_ns = 0
    for entry in target_entries:
        base = root / entry
        if not base.is_dir():
            continue
        for dirpath, _dirnames, filenames in os.walk(base):
            try:
                max_ns = max(max_ns, os.lstat(dirpath).st_mtime_ns)
            except OSError:
                pass
            for fname in filenames:
                try:
                    max_ns = max(max_ns, os.lstat(os.path.join(dirpath, fname)).st_mtime_ns)
                except OSError:
                    pass
    return max_ns


def _fail_or_skip(message: str, *, best_effort: bool) -> int:
    prefix = "devbox-cache (skipped): " if best_effort else "devbox-cache: "
    print(f"{prefix}{message}", file=sys.stderr)
    return 0 if best_effort else 1


def _verify_archive_sha(archive: Path, manifest: Mapping[str, Any], name: str) -> str | None:
    if not archive.is_file():
        return f"missing archive {archive}"
    expected = manifest.get("archives", {}).get(name, {}).get("sha256")
    if expected:
        actual = sha256_file(archive)
        if actual != expected:
            return f"sha256 mismatch for {name}: expected {expected}, got {actual}"
    return None


def ensure_zstd_installed(
    *,
    which: Callable[[str], str | None] | None = None,
    run: Callable[..., subprocess.CompletedProcess[str]] | None = None,
    geteuid: Callable[[], int] | None = None,
) -> bool:
    """Return True if `zstd` is available, attempting a non-interactive apt-get install if absent."""
    which_fn = shutil.which if which is None else which
    run_fn = subprocess.run if run is None else run
    geteuid_fn = os.geteuid if geteuid is None else geteuid
    if which_fn("zstd") is not None:
        return True
    if which_fn("apt-get") is None:
        return False
    prefix: list[str]
    if geteuid_fn() == 0:
        prefix = []
    elif which_fn("sudo") is not None:
        probe = run_fn(["sudo", "-n", "true"], capture_output=True, text=True, check=False)
        if probe.returncode != 0:
            return False
        prefix = ["sudo", "-n"]
    else:
        return False
    print("devbox-cache: 'zstd' not found; installing via apt-get...", flush=True)
    for cmd in (
        [*prefix, "apt-get", "update", "-qq"],
        [*prefix, "apt-get", "install", "-y", "-qq", "zstd"],
    ):
        res = run_fn(cmd, capture_output=True, text=True, check=False)
        if res.returncode != 0:
            return False
    return which_fn("zstd") is not None


def cmd_restore(args: argparse.Namespace) -> int:
    """Download and restore the latest compatible CI devbox cache."""
    root = Path(args.root).resolve()
    cargo_home = resolve_cargo_home()
    cargo_incremental = resolve_cargo_incremental()
    best_effort = bool(args.best_effort)

    if is_target_populated(root) and not args.force:
        print(
            f"devbox-cache: {root / 'target'} is already populated "
            "(skipping; pass --force to overwrite)",
            flush=True,
        )
        return 0

    if not ensure_zstd_installed():
        return _fail_or_skip(
            "'zstd' is not installed (run `sudo apt-get update -qq && sudo apt-get install -y -qq zstd` "
            "or `scripts/setup-devbox.py --with-cache`)",
            best_effort=best_effort,
        )

    if args.from_dir is None and shutil.which("gh") is None:
        return _fail_or_skip("'gh' CLI is not installed", best_effort=best_effort)

    if args.dry_run:
        source_desc = args.from_dir or f"gh:{args.repo} ({WORKFLOW_FILE} -> {ARTIFACT_NAME})"
        print(f"dry-run restore: source={source_desc} -> root={root}, cargo_home={cargo_home}")
        return 0

    with tempfile.TemporaryDirectory(prefix="rizzdb-devbox-cache-") as tmp:
        t0 = time.monotonic()
        if args.from_dir is not None:
            bundle_dir = Path(args.from_dir).resolve()
            download_secs = 0.0
        else:
            try:
                found = find_latest_remote_cache(args.repo, run_id=args.run_id)
            except Exception as exc:  # noqa: BLE001
                return _fail_or_skip(
                    f"failed to query GitHub Actions: {exc}", best_effort=best_effort
                )
            if found is None:
                return _fail_or_skip(
                    f"no non-expired '{ARTIFACT_NAME}' artifact found in {args.repo}/{WORKFLOW_FILE}",
                    best_effort=best_effort,
                )
            run, art = found
            rid = int(run["id"])
            size_bytes = int(art.get("size_in_bytes", 0))
            head_sha = str(run.get("head_sha", ""))[:7]
            print(
                f"devbox-cache: downloading run #{run.get('run_number', rid)} ({head_sha}, "
                f"{format_mb(size_bytes)}) ...",
                flush=True,
            )
            bundle_dir = Path(tmp) / "bundle"
            bundle_dir.mkdir(parents=True, exist_ok=True)
            dl = subprocess.run(
                [
                    "gh",
                    "run",
                    "download",
                    str(rid),
                    "-R",
                    args.repo,
                    "-n",
                    ARTIFACT_NAME,
                    "-D",
                    str(bundle_dir),
                ],
                check=False,
            )
            if dl.returncode != 0:
                return _fail_or_skip(
                    f"gh run download failed for run {rid} (exit {dl.returncode})",
                    best_effort=best_effort,
                )
            download_secs = time.monotonic() - t0

        manifest_path = bundle_dir / MANIFEST_NAME
        if not manifest_path.is_file():
            return _fail_or_skip(
                f"missing {MANIFEST_NAME} in {bundle_dir}", best_effort=best_effort
            )

        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
        local_rustc = detect_rustc_version()
        issues = check_manifest_compatibility(
            manifest,
            rustc_version=local_rustc,
            workspace_path=root,
            cargo_home=cargo_home,
            cargo_incremental=cargo_incremental,
        )
        if issues and not args.allow_mismatch:
            return _fail_or_skip(
                "cache is incompatible with this environment:\n  - " + "\n  - ".join(issues),
                best_effort=best_effort,
            )

        target_archive = bundle_dir / TARGET_ARCHIVE_NAME
        registry_archive = bundle_dir / REGISTRY_ARCHIVE_NAME
        for name, archive in (
            (TARGET_ARCHIVE_NAME, target_archive),
            (REGISTRY_ARCHIVE_NAME, registry_archive),
        ):
            err = _verify_archive_sha(archive, manifest, name)
            if err is not None:
                return _fail_or_skip(err, best_effort=best_effort)

        t_extract = time.monotonic()
        target_entries = manifest.get("target_entries", ["target"])
        if args.force:
            for rel_entry in target_entries:
                dst = root / rel_entry
                if dst.is_dir():
                    shutil.rmtree(dst)
                elif dst.is_file() or dst.is_symlink():
                    dst.unlink()

        cargo_home.mkdir(parents=True, exist_ok=True)
        for label, cmd in (
            ("registry", tar_unpack_cmd(archive=registry_archive, dest=cargo_home)),
            ("target", tar_unpack_cmd(archive=target_archive, dest=root)),
        ):
            res = subprocess.run(cmd, check=False)
            if res.returncode != 0:
                return _fail_or_skip(
                    f"failed to extract {label} archive (exit {res.returncode})",
                    best_effort=best_effort,
                )
        extract_secs = time.monotonic() - t_extract

        t_mtime = time.monotonic()
        cache_watermark_ns = max(
            int(manifest.get("packed_at_ns", 0)),
            max_target_artifact_mtime_ns(root, target_entries),
        )
        matched, changed, skipped_dirty = restore_tracked_file_mtimes(
            manifest.get("tracked_files", {}),
            root=root,
            cache_watermark_ns=cache_watermark_ns,
        )
        subprocess.run(
            ["git", "-C", str(root), "update-index", "-q", "--refresh"],
            capture_output=True,
            check=False,
        )
        mtime_secs = time.monotonic() - t_mtime

        local_lock = root / "Cargo.lock"
        lock_match = local_lock.is_file() and sha256_file(local_lock) == manifest.get(
            "cargo_lock_sha256"
        )
        cache_commit = str(manifest.get("commit", ""))[:7]
        print(
            f"devbox-cache: restored commit {cache_commit} "
            f"(Cargo.lock={'exact' if lock_match else 'differs'}; "
            f"files={matched} matched, {changed} changed, {skipped_dirty} dirty; "
            f"download={download_secs:.1f}s, extract={extract_secs:.1f}s, mtime={mtime_secs:.1f}s)",
            flush=True,
        )
        cached_flags = manifest.get("rustflags", "")
        if cached_flags and os.environ.get(LINUX_X86_RUSTFLAGS_VAR) != cached_flags:
            print(
                f"devbox-cache: note — `scripts/check-closeout.py` sets "
                f'{LINUX_X86_RUSTFLAGS_VAR}="{cached_flags}" automatically; pass it on direct '
                "`cargo`/`nextest` calls to reuse this cache.",
                flush=True,
            )
    return 0


def cmd_status(args: argparse.Namespace) -> int:
    """Print local devbox cache state and the latest available remote artifact."""
    root = Path(args.root).resolve()
    cargo_home = resolve_cargo_home()
    print(f"workspace:   {root}")
    print(f"cargo_home:  {cargo_home}")
    print(f"target:      {'populated' if is_target_populated(root) else 'empty'}")
    print(f"zstd:        {shutil.which('zstd') or 'missing'}")
    print(f"gh:          {shutil.which('gh') or 'missing'}")
    try:
        first_line = detect_rustc_version().splitlines()[0]
    except Exception as exc:  # noqa: BLE001
        first_line = f"error ({exc})"
    print(f"rustc:       {first_line}")

    if shutil.which("gh") is not None:
        try:
            found = find_latest_remote_cache(args.repo)
        except Exception as exc:  # noqa: BLE001
            print(f"remote:      error querying {args.repo}: {exc}")
            return 0
        if found is None:
            print(f"remote:      none available ({args.repo}/{WORKFLOW_FILE})")
        else:
            run, art = found
            print(
                f"remote:      run #{run.get('run_number')} (id={run.get('id')}, "
                f"commit={str(run.get('head_sha', ''))[:7]}, "
                f"created={art.get('created_at')}, "
                f"size={format_mb(int(art.get('size_in_bytes', 0)))})"
            )
    return 0


def parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
    p = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    p.add_argument("--root", default=str(ROOT), help=argparse.SUPPRESS)
    sub = p.add_subparsers(dest="command", required=True)

    pack_p = sub.add_parser("pack", help="Pack target/ and $CARGO_HOME/registry/ for upload.")
    pack_p.add_argument(
        "--out-dir", required=True, help="Output directory for manifest and archives."
    )
    pack_p.add_argument(
        "--zstd-level", type=int, default=6, help="zstd compression level (default: 6)."
    )
    pack_p.add_argument(
        "--max-exe-mb",
        type=int,
        default=10,
        help="Prune linked executable units/bins larger than N MiB (0 keeps all; default: 10).",
    )
    pack_p.add_argument(
        "--dry-run", action="store_true", help="Print tar commands without running."
    )

    rest_p = sub.add_parser("restore", help="Download and restore the latest CI devbox cache.")
    rest_p.add_argument(
        "--repo", default=DEFAULT_REPO, help=f"GitHub owner/repo (default: {DEFAULT_REPO})."
    )
    rest_p.add_argument("--run-id", type=int, default=None, help="Specific workflow run ID.")
    rest_p.add_argument(
        "--from-dir",
        default=None,
        help="Restore from a local unpacked directory instead of downloading from GitHub Actions.",
    )
    rest_p.add_argument(
        "--force",
        action="store_true",
        help="Overwrite existing target/ directory if already populated.",
    )
    rest_p.add_argument(
        "--allow-mismatch",
        action="store_true",
        help="Unpack even when rustc/path metadata in manifest.json differs.",
    )
    rest_p.add_argument(
        "--best-effort",
        action="store_true",
        help="Exit 0 with a warning if no compatible cache is available.",
    )
    rest_p.add_argument(
        "--dry-run", action="store_true", help="Show planned restore without running."
    )

    stat_p = sub.add_parser("status", help="Show local cache state and latest remote artifact.")
    stat_p.add_argument(
        "--repo", default=DEFAULT_REPO, help=f"GitHub owner/repo (default: {DEFAULT_REPO})."
    )

    return p.parse_args(argv)


def main(argv: Sequence[str] | None = None) -> int:
    args = parse_args(argv)
    if args.command == "pack":
        return cmd_pack(args)
    if args.command == "restore":
        return cmd_restore(args)
    if args.command == "status":
        return cmd_status(args)
    raise AssertionError(f"unexpected command: {args.command}")


if __name__ == "__main__":
    raise SystemExit(main())
