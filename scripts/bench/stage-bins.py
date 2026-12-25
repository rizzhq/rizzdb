#!/usr/bin/env python3
"""Packages and uploads CI-built benchmark binaries directly to GCS (docs/project/bench-gcp.md).

Subcommands:
  plan   SUITE   Print JSON describing which binaries `SUITE` needs (`bins`, `verify`).
  pack   --bin-dir DIR [--verify-bin PATH] --out-dir OUT
                 Gzip present benchmark binaries deterministically (`mtime=0`) into OUT and
                 write `manifest.sha256`.
  upload --dir OUT --commit SHA [--bucket BUCKET]
                 Upload each `*.gz` artifact and then `manifest.sha256` last to
                 `gs://<bucket>/bins/<commit>/<name>` via `gcloud storage cp`.

Standard library only.
"""

from __future__ import annotations

import argparse
import gzip
import hashlib
import importlib.util
import json
import re
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import benchgcs

ROOT = Path(__file__).resolve().parents[2]
GCE_STARTUP = ROOT / "scripts" / "bench" / "gce_startup.py"
COMMIT_RE = re.compile(r"^[0-9a-f]{40}$")
BASE_BINS = ("rizzdb-experiment", "rizzdb-memory", "rizzdb-sqlbench")
EXTRA_BINS = ("rizzdb-server", "rizzdb-demo-shop")
VERIFY_ARTIFACT = "verify-rizzdb-experiment.gz"
RETRY_DELAYS = (2, 5, 10)


def _load_gce_startup():
    spec = importlib.util.spec_from_file_location("_stage_gce_startup", GCE_STARTUP)
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


def suite_plan(suite: str) -> dict:
    """Return the binaries (`bins`, `verify`) required by `suite` in `gce_startup.py`."""
    gs = _load_gce_startup()
    if suite not in gs.SUITES:
        raise ValueError(f"unknown suite: {suite}")
    text = repr(gs.SUITES[suite])
    bins = list(BASE_BINS)
    for name in EXTRA_BINS:
        if name in text and name not in bins:
            bins.append(name)
    return {"suite": suite, "bins": bins, "verify": gs.suite_needs_verify(suite)}


def _gzip_deterministic(src: Path, dst: Path) -> str:
    """Gzip `src` into `dst` with `mtime=0` and return the SHA-256 hex digest of `dst`."""
    with (
        src.open("rb") as fin,
        dst.open("wb") as raw,
        gzip.GzipFile(filename="", mode="wb", fileobj=raw, mtime=0) as gz,
    ):
        while True:
            chunk = fin.read(1 << 16)
            if not chunk:
                break
            gz.write(chunk)
    h = hashlib.sha256()
    with dst.open("rb") as f:
        while True:
            chunk = f.read(1 << 16)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def pack(bin_dir: Path, out_dir: Path, verify_bin: Path | None = None) -> list[str]:
    """Gzip benchmark binaries from `bin_dir` (and optional `verify_bin`) into `out_dir` and
    write `manifest.sha256`. Returns the list of packed `.gz` filenames."""
    out_dir.mkdir(parents=True, exist_ok=True)
    entries: list[tuple[str, str]] = []
    for name in (*BASE_BINS, *EXTRA_BINS):
        src = bin_dir / name
        if not src.is_file():
            continue
        gz_name = f"{name}.gz"
        digest = _gzip_deterministic(src, out_dir / gz_name)
        entries.append((digest, gz_name))
    if verify_bin is not None:
        if not verify_bin.is_file():
            raise FileNotFoundError(f"verify binary not found: {verify_bin}")
        digest = _gzip_deterministic(verify_bin, out_dir / VERIFY_ARTIFACT)
        entries.append((digest, VERIFY_ARTIFACT))
    if not entries:
        raise ValueError(f"no benchmark binaries found in {bin_dir}")
    entries.sort(key=lambda item: item[1])
    manifest = "".join(f"{digest}  {name}\n" for digest, name in entries)
    (out_dir / "manifest.sha256").write_text(manifest, encoding="utf-8")
    return [name for _, name in entries]


def _upload_one(src: Path, dst_uri: str, proj: str | None = None, sleep=time.sleep) -> None:
    last_err = ""
    for attempt in range(len(RETRY_DELAYS) + 1):
        proc = benchgcs.run_gcloud(["storage", "cp", str(src), dst_uri], proj=proj, timeout=180)
        if proc.returncode == 0:
            return
        last_err = proc.stderr.strip() or f"exit {proc.returncode}"
        if attempt < len(RETRY_DELAYS):
            sleep(RETRY_DELAYS[attempt])
    raise RuntimeError(f"gcloud storage cp {src.name} -> {dst_uri} failed: {last_err}")


def upload(
    out_dir: Path,
    commit: str,
    bkt: str | None = None,
    proj: str | None = None,
    sleep=time.sleep,
) -> list[str]:
    """Upload every artifact listed in `manifest.sha256`, then `manifest.sha256` last."""
    if not COMMIT_RE.match(commit):
        raise ValueError(f"commit must be 40 hex: {commit!r}")
    manifest_path = out_dir / "manifest.sha256"
    if not manifest_path.is_file():
        raise FileNotFoundError(f"missing manifest: {manifest_path}")
    manifest_text = manifest_path.read_text(encoding="utf-8")
    names: list[str] = []
    for raw in manifest_text.splitlines():
        line = raw.strip()
        if not line:
            continue
        parts = line.split("  ", 1)
        if len(parts) != 2:
            raise ValueError(f"malformed manifest line: {raw!r}")
        names.append(parts[1])
    if not names:
        raise ValueError("manifest.sha256 is empty")
    target_bucket = benchgcs.bucket(bkt)
    uploaded: list[str] = []
    for name in [*names, "manifest.sha256"]:
        src = out_dir / name
        dst_uri = f"gs://{target_bucket}/bins/{commit}/{name}"
        _upload_one(src, dst_uri, proj=proj, sleep=sleep)
        print(f"uploaded {dst_uri} ({src.stat().st_size} bytes)", flush=True)
        uploaded.append(name)
    return uploaded


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(description="Plan, pack, and upload CI benchmark binaries.")
    sub = p.add_subparsers(dest="cmd", required=True)

    p_plan = sub.add_parser("plan", help="Print JSON binary requirements for a suite")
    p_plan.add_argument("suite")

    p_pack = sub.add_parser("pack", help="Gzip release binaries and write manifest.sha256")
    p_pack.add_argument("--bin-dir", type=Path, required=True)
    p_pack.add_argument("--verify-bin", type=Path, default=None)
    p_pack.add_argument("--out-dir", type=Path, required=True)

    p_up = sub.add_parser("upload", help="Upload packed binaries directly to GCS")
    p_up.add_argument("--dir", type=Path, required=True)
    p_up.add_argument("--commit", required=True)
    p_up.add_argument("--bucket", default=None)

    args = p.parse_args(argv)
    if args.cmd == "plan":
        print(json.dumps(suite_plan(args.suite)))
        return 0
    if args.cmd == "pack":
        packed = pack(args.bin_dir, args.out_dir, args.verify_bin)
        print(f"packed {len(packed)} binaries into {args.out_dir}: {', '.join(packed)}")
        return 0
    upload(args.dir, args.commit, bkt=args.bucket)
    return 0


if __name__ == "__main__":
    sys.exit(main())
