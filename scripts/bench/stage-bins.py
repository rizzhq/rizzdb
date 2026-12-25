#!/usr/bin/env python3
"""Packages and uploads CI-built benchmark binaries to the bench gateway (docs/project/bench-gcp.md).

Subcommands:
  plan   SUITE   Print JSON describing which binaries `SUITE` needs (`bins`, `verify`).
  pack   --bin-dir DIR [--verify-bin PATH] --out-dir OUT
                 Gzip present benchmark binaries deterministically (`mtime=0`) into OUT and
                 write `manifest.sha256`.
  upload --dir OUT --commit SHA
                 Upload each `*.gz` artifact and then `manifest.sha256` last via
                 `PUT /bins/<commit>/<name>` on `RIZZDB_BENCH_GW` with `X-Bench-Key`.

Standard library only.
"""

from __future__ import annotations

import argparse
import gzip
import hashlib
import importlib.util
import json
import os
import re
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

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


def _put_one(
    gw: str, key: str, commit: str, name: str, data: bytes, sleep=time.sleep
) -> tuple[int, str]:
    url = f"{gw.rstrip('/')}/bins/{commit}/{name}"
    ctype = "text/plain" if name.endswith(".sha256") else "application/gzip"
    last_code, last_body = 0, ""
    for attempt in range(len(RETRY_DELAYS) + 1):
        req = urllib.request.Request(url, data=data, method="PUT")
        req.add_header("X-Bench-Key", key)
        req.add_header("Content-Type", ctype)
        try:
            with urllib.request.urlopen(req, timeout=120) as resp:
                return resp.status, resp.read().decode("utf-8", errors="replace")
        except urllib.error.HTTPError as exc:
            last_code = exc.code
            last_body = exc.read().decode("utf-8", errors="replace")
            if 400 <= exc.code < 500:
                return last_code, last_body
        except (urllib.error.URLError, TimeoutError, OSError) as exc:
            last_code, last_body = 0, str(exc)
        if attempt < len(RETRY_DELAYS):
            sleep(RETRY_DELAYS[attempt])
    return last_code, last_body


def upload(out_dir: Path, commit: str, gw: str, key: str, sleep=time.sleep) -> list[str]:
    """Upload every artifact listed in `manifest.sha256`, then `manifest.sha256` last."""
    if not COMMIT_RE.match(commit):
        raise ValueError(f"commit must be 40 hex: {commit!r}")
    manifest_path = out_dir / "manifest.sha256"
    if not manifest_path.is_file():
        raise FileNotFoundError(f"missing manifest: {manifest_path}")
    manifest_bytes = manifest_path.read_bytes()
    names: list[str] = []
    for raw in manifest_bytes.decode("utf-8").splitlines():
        line = raw.strip()
        if not line:
            continue
        parts = line.split("  ", 1)
        if len(parts) != 2:
            raise ValueError(f"malformed manifest line: {raw!r}")
        names.append(parts[1])
    if not names:
        raise ValueError("manifest.sha256 is empty")
    uploaded: list[str] = []
    for name in [*names, "manifest.sha256"]:
        data = (out_dir / name).read_bytes()
        code, body = _put_one(gw, key, commit, name, data, sleep=sleep)
        if code != 200:
            raise RuntimeError(f"PUT /bins/{commit}/{name} failed: HTTP {code}: {body}")
        print(f"uploaded bins/{commit}/{name} ({len(data)} bytes)", flush=True)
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

    p_up = sub.add_parser("upload", help="Upload packed binaries to the bench gateway")
    p_up.add_argument("--dir", type=Path, required=True)
    p_up.add_argument("--commit", required=True)

    args = p.parse_args(argv)
    if args.cmd == "plan":
        print(json.dumps(suite_plan(args.suite)))
        return 0
    if args.cmd == "pack":
        packed = pack(args.bin_dir, args.out_dir, args.verify_bin)
        print(f"packed {len(packed)} binaries into {args.out_dir}: {', '.join(packed)}")
        return 0
    gw = os.environ["RIZZDB_BENCH_GW"]
    key = os.environ["RIZZDB_BENCH_KEY"]
    upload(args.dir, args.commit, gw, key)
    return 0


if __name__ == "__main__":
    sys.exit(main())
