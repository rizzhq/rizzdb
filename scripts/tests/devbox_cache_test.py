#!/usr/bin/env python3
"""Unit tests for scripts/devbox-cache.py."""

from __future__ import annotations

import importlib.util
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts" / "devbox-cache.py"


def load_module():
    spec = importlib.util.spec_from_file_location("devbox_cache", SCRIPT)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules["devbox_cache"] = mod
    spec.loader.exec_module(mod)
    return mod


class DevboxCacheTests(unittest.TestCase):
    def test_parse_git_ls_files_and_status(self) -> None:
        mod = load_module()
        raw_ls = (
            b"100644 aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa 0\tcrates/a/lib.rs\0"
            b"100755 bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb 0\tscripts/tool.py\0"
            b"120000 cccccccccccccccccccccccccccccccccccccccc 0\tsymlink.rs\0"
            b"160000 dddddddddddddddddddddddddddddddddddddddd 0\tsubmod\0"
        )
        blobs = mod.parse_git_ls_files_s(raw_ls)
        self.assertEqual(
            blobs,
            {
                "crates/a/lib.rs": "a" * 40,
                "scripts/tool.py": "b" * 40,
            },
        )

        raw_status = b" M crates/a/lib.rs\0?? untracked.txt\0R  new.rs\0old.rs\0"
        dirty = mod.parse_git_status_porcelain_z(raw_status)
        self.assertEqual(dirty, {"crates/a/lib.rs", "untracked.txt", "new.rs", "old.rs"})

    def test_restore_tracked_file_mtimes_handles_unchanged_changed_and_dirty(self) -> None:
        mod = load_module()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            same = root / "same.rs"
            changed = root / "changed.rs"
            dirty = root / "dirty.rs"
            added = root / "added.rs"
            for p in (same, changed, dirty, added):
                p.write_text("x", encoding="utf-8")

            cached_ns = 1_700_000_123_456_789_123
            # Force changed.rs to accidentally collide with cached_ns to verify collision guard.
            os.utime(changed, ns=(cached_ns, cached_ns))

            manifest_tracked = {
                "same.rs": ["1" * 40, cached_ns],
                "changed.rs": ["2" * 40, cached_ns],
                "dirty.rs": ["3" * 40, cached_ns],
            }
            local_blobs = {
                "same.rs": "1" * 40,
                "changed.rs": "9" * 40,
                "dirty.rs": "3" * 40,
                "added.rs": "4" * 40,
            }
            calls: list[tuple[Path, tuple[int, int] | None]] = []

            def record_utime(path: Path, ns: tuple[int, int] | None) -> None:
                calls.append((path, ns))
                if ns is None:
                    os.utime(path, None)
                else:
                    os.utime(path, ns=ns)

            matched, changed_cnt, skipped_dirty = mod.restore_tracked_file_mtimes(
                manifest_tracked,
                root=root,
                blobs=local_blobs,
                dirty={"dirty.rs"},
                utime=record_utime,
            )
            self.assertEqual((matched, changed_cnt, skipped_dirty), (1, 2, 1))
            self.assertEqual(same.stat().st_mtime_ns, cached_ns)
            self.assertNotEqual(changed.stat().st_mtime_ns, cached_ns)
            self.assertIn((same, (cached_ns, cached_ns)), calls)
            self.assertIn((changed, None), calls)
            self.assertNotIn(dirty, [p for p, _ in calls])

    def test_restore_tracked_file_mtimes_bumps_files_older_than_target_watermark(self) -> None:
        mod = load_module()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            same = root / "same.rs"
            changed = root / "changed.rs"
            dirty = root / "dirty.rs"
            added = root / "added.rs"
            for p in (same, changed, dirty, added):
                p.write_text("x", encoding="utf-8")

            cached_src_ns = 1_700_000_000_000_000_000
            older_local_ns = 1_700_000_100_000_000_000
            target_artifact_ns = 1_700_000_500_000_000_000
            for p in (changed, dirty, added):
                os.utime(p, ns=(older_local_ns, older_local_ns))

            manifest_tracked = {
                "same.rs": ["1" * 40, cached_src_ns],
                "changed.rs": ["2" * 40, cached_src_ns],
                "dirty.rs": ["3" * 40, cached_src_ns],
            }
            local_blobs = {
                "same.rs": "1" * 40,
                "changed.rs": "9" * 40,
                "dirty.rs": "3" * 40,
                "added.rs": "4" * 40,
            }

            matched, changed_cnt, skipped_dirty = mod.restore_tracked_file_mtimes(
                manifest_tracked,
                root=root,
                blobs=local_blobs,
                dirty={"dirty.rs"},
                cache_watermark_ns=target_artifact_ns,
                now_ns=target_artifact_ns - 10,
            )
            self.assertEqual((matched, changed_cnt, skipped_dirty), (1, 2, 1))
            self.assertEqual(same.stat().st_mtime_ns, cached_src_ns)
            for p in (changed, dirty, added):
                self.assertGreater(p.stat().st_mtime_ns, target_artifact_ns)

    def test_check_manifest_compatibility(self) -> None:
        mod = load_module()
        root = Path("/home/antigravity/rizzhq/rizzdb")
        cargo_home = Path("/opt/cargo")
        manifest = {
            "schema_version": mod.SCHEMA_VERSION,
            "rustc_version": "rustc 1.100.1",
            "workspace_path": str(root),
            "cargo_home": str(cargo_home),
        }
        self.assertEqual(
            mod.check_manifest_compatibility(
                manifest, rustc_version="rustc 1.100.1", workspace_path=root, cargo_home=cargo_home
            ),
            [],
        )
        issues = mod.check_manifest_compatibility(
            {**manifest, "cargo_incremental": "0"},
            rustc_version="rustc 1.101.0",
            workspace_path=Path("/other/path"),
            cargo_home=Path("/other/cargo"),
            cargo_incremental="1",
        )
        self.assertEqual(len(issues), 4)

    def test_find_large_exe_excludes_prunes_big_exes_and_keeps_libs_and_xtask(self) -> None:
        mod = load_module()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            # Large test exe unit (pruned)
            big_unit = root / "target" / "debug" / "build" / "rizzdb-bench" / "aaaa" / "out"
            big_unit.mkdir(parents=True)
            (big_unit / "fast-aaaa").write_bytes(b"0" * 2048)
            # Large rlib unit (kept because suffix is .rlib)
            rlib_unit = root / "target" / "debug" / "build" / "rizzdb-core" / "bbbb" / "out"
            rlib_unit.mkdir(parents=True)
            (rlib_unit / "librizzdb_core-bbbb.rlib").write_bytes(b"0" * 4096)
            # Small xtask exe (kept because <= max_exe_bytes)
            (root / "target" / "debug" / "xtask").write_bytes(b"0" * 512)
            # Large top-level bin + .d (pruned)
            (root / "target" / "debug" / "rizzdb-server").write_bytes(b"0" * 2048)
            (root / "target" / "debug" / "rizzdb-server.d").write_text("deps", encoding="utf-8")
            # Shuttle nested target dir large exe unit (pruned)
            shuttle_unit = (
                root / "target" / "shuttle" / "debug" / "build" / "rizzdb-txn" / "cccc" / "out"
            )
            shuttle_unit.mkdir(parents=True)
            (shuttle_unit / "rizzdb_txn-cccc").write_bytes(b"0" * 2048)

            excludes = mod.find_large_exe_excludes(root, ["target"], max_exe_bytes=1024)
            self.assertEqual(
                excludes,
                [
                    "target/debug/build/rizzdb-bench/aaaa",
                    "target/debug/rizzdb-server",
                    "target/debug/rizzdb-server.d",
                    "target/shuttle/debug/build/rizzdb-txn/cccc",
                ],
            )
            self.assertEqual(mod.find_large_exe_excludes(root, ["target"], max_exe_bytes=0), [])

    def test_select_latest_artifact_run_skips_expired_and_failed(self) -> None:
        mod = load_module()
        runs = [
            {"id": 10, "run_number": 10, "status": "completed", "conclusion": "failure"},
            {"id": 9, "run_number": 9, "status": "completed", "conclusion": "success"},
            {"id": 8, "run_number": 8, "status": "completed", "conclusion": "success"},
        ]
        artifacts_by_run = {
            9: [{"name": mod.ARTIFACT_NAME, "expired": True}],
            8: [{"name": mod.ARTIFACT_NAME, "expired": False, "size_in_bytes": 1234}],
        }
        selected = mod.select_latest_artifact_run(runs, lambda rid: artifacts_by_run.get(rid, []))
        self.assertIsNotNone(selected)
        assert selected is not None
        run, art = selected
        self.assertEqual(run["id"], 8)
        self.assertEqual(art["size_in_bytes"], 1234)

    def test_tar_commands_preserve_pax_and_excludes(self) -> None:
        mod = load_module()
        pack = mod.tar_pack_cmd(
            archive=Path("/tmp/target.tar.zst"),
            cwd=Path("/repo"),
            entries=["target"],
            excludes=mod.TARGET_EXCLUDES,
            zstd_level=6,
        )
        self.assertIn("--format=posix", pack)
        self.assertIn("zstd -T0 -6", pack)
        self.assertIn("target/*/incremental", pack)

        unpack = mod.tar_unpack_cmd(archive=Path("/tmp/target.tar.zst"), dest=Path("/repo"))
        self.assertEqual(
            unpack,
            ["tar", "-I", "zstd -d -T0", "-xf", "/tmp/target.tar.zst", "-C", "/repo"],
        )

    def test_restore_skips_populated_target_unless_forced(self) -> None:
        mod = load_module()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "target" / "debug").mkdir(parents=True)
            rc = mod.main(["--root", str(root), "restore"])
            self.assertEqual(rc, 0)

    def test_restore_best_effort_on_incompatible_manifest(self) -> None:
        mod = load_module()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "repo"
            bundle = Path(tmp) / "bundle"
            root.mkdir()
            bundle.mkdir()
            (bundle / mod.MANIFEST_NAME).write_text(
                json.dumps(
                    {
                        "schema_version": mod.SCHEMA_VERSION,
                        "rustc_version": "rustc 1.999.0",
                        "workspace_path": "/different/path",
                        "cargo_home": "/different/cargo",
                    }
                ),
                encoding="utf-8",
            )
            with (
                mock.patch.object(mod.shutil, "which", return_value="/usr/bin/zstd"),
                mock.patch.object(mod, "detect_rustc_version", return_value="rustc 1.100.1"),
            ):
                rc_strict = mod.main(["--root", str(root), "restore", "--from-dir", str(bundle)])
                rc_best_effort = mod.main(
                    ["--root", str(root), "restore", "--from-dir", str(bundle), "--best-effort"]
                )
            self.assertEqual(rc_strict, 1)
            self.assertEqual(rc_best_effort, 0)

    def test_ensure_zstd_installed_auto_installs_with_passwordless_sudo(self) -> None:
        mod = load_module()
        installed = {"zstd": False}
        calls: list[list[str]] = []

        def fake_which(tool: str) -> str | None:
            if tool == "zstd":
                return "/usr/bin/zstd" if installed["zstd"] else None
            if tool in {"apt-get", "sudo"}:
                return f"/usr/bin/{tool}"
            return None

        def fake_run(cmd: list[str], **_kwargs: object) -> object:
            calls.append(cmd)
            if "install" in cmd:
                installed["zstd"] = True
            return mock.Mock(returncode=0)

        self.assertTrue(
            mod.ensure_zstd_installed(which=fake_which, run=fake_run, geteuid=lambda: 1000)
        )
        self.assertEqual(
            calls,
            [
                ["sudo", "-n", "true"],
                ["sudo", "-n", "apt-get", "update", "-qq"],
                ["sudo", "-n", "apt-get", "install", "-y", "-qq", "zstd"],
            ],
        )

    def test_ensure_zstd_installed_returns_false_without_apt_or_sudo(self) -> None:
        mod = load_module()
        self.assertFalse(
            mod.ensure_zstd_installed(
                which=lambda _: None,
                run=lambda *_a, **_kw: mock.Mock(returncode=1),
                geteuid=lambda: 1000,
            )
        )


if __name__ == "__main__":
    unittest.main()
