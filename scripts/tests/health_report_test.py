"""Unit tests for scripts/health-report.py."""

from __future__ import annotations

import importlib.util
import pathlib
import sys
import tempfile
import unittest

REPO_ROOT = pathlib.Path(__file__).resolve().parents[2]
MODULE_PATH = REPO_ROOT / "scripts" / "health-report.py"


def load_mod():
    spec = importlib.util.spec_from_file_location("health_report", MODULE_PATH)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules["health_report"] = mod
    spec.loader.exec_module(mod)
    return mod


class HealthReportTests(unittest.TestCase):
    def test_inline_test_module_and_hygiene_counting(self) -> None:
        mod = load_mod()
        src = """
use std::collections::HashMap;

trait Tr {
    fn sig_only(&self) -> usize;
}

// .unwrap() and panic!() inside comments must be ignored.
pub fn prod_fn<'a>(s: &'a str) -> usize {
    let raw = r#"panic!("not real") .unwrap()"#;
    let ch = 'a';
    let _ = (raw, ch);
    /* nested /* comment .expect("ignored") */ still comment */
    let x = Some(1).unwrap();
    #[allow(clippy::disallowed_methods)]
    let y = x + 1;
    y
}

#[cfg(not(test))]
mod prod_mod {
    pub fn kept() {
        panic!("real prod panic");
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn ignored_in_prod() {
        Some(1).unwrap();
        panic!("test panic");
    }
}
"""
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            rel = "crates/rizzdb-core/src/sample.rs"
            p = root / rel
            p.parent.mkdir(parents=True)
            p.write_text(src, encoding="utf-8")

            fm = mod.analyze_file(root, rel, "core")
            self.assertEqual(fm.panics, 2)  # prod unwrap + cfg(not(test)) panic
            self.assertEqual(fm.disallowed_allows, 1)
            self.assertEqual(fm.unsafe_cnt, 0)
            fn_names = [name for (name, _, _) in fm.fn_locs]
            self.assertEqual(fn_names, ["prod_fn", "kept"])
            self.assertGreater(fm.inline_test_loc, 0)
            self.assertGreater(fm.prod_loc, 0)

    def test_clone_detection_intra_cross_and_use_stripping(self) -> None:
        mod = load_mod()
        repeated_body = """
pub fn step_alpha(a: usize, b: usize, c: usize) -> usize {
    let mut acc = 0;
    for i in 0..a {
        if i % 2 == 0 {
            acc += b + i;
        } else {
            acc += c + i;
        }
    }
    acc
}
"""
        file_a = "use std::collections::BTreeMap;\n" + repeated_body
        file_b = "use std::collections::HashMap;\n" + repeated_body.replace(
            "step_alpha", "step_beta"
        )
        file_c = "pub fn unique_tiny(x: i32) -> i32 { x + 1 }\n"

        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            for rel, body in [
                ("crates/rizzdb-txn/src/bitmap_segments.rs", file_a),
                ("crates/rizzdb-txn/src/fts.rs", file_b),
                ("crates/rizzdb-exec/src/subquery.rs", file_b),
                ("crates/rizzdb-sync/src/cell.rs", file_c),
            ]:
                p = root / rel
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_text(body, encoding="utf-8")

            fms = [
                mod.analyze_file(root, "crates/rizzdb-txn/src/bitmap_segments.rs", "seg-orch"),
                mod.analyze_file(root, "crates/rizzdb-txn/src/fts.rs", "seg-orch"),
                mod.analyze_file(root, "crates/rizzdb-exec/src/subquery.rs", "exec-subq"),
                mod.analyze_file(root, "crates/rizzdb-sync/src/cell.rs", "sync"),
            ]
            dup_pcts, top_pairs = mod.compute_clones(fms, shingle_len=15)
            seg_intra, seg_cross = dup_pcts["seg-orch"]
            subq_intra, subq_cross = dup_pcts["exec-subq"]
            sync_intra, sync_cross = dup_pcts["sync"]

            self.assertGreater(seg_intra, 80.0)
            self.assertGreater(seg_cross, 80.0)
            self.assertEqual(subq_intra, 0.0)
            self.assertGreater(subq_cross, 80.0)
            self.assertEqual((sync_intra, sync_cross), (0.0, 0.0))
            self.assertTrue(len(top_pairs) >= 1)

    def test_det_struct_score_monotonic_and_bounded(self) -> None:
        mod = load_mod()
        clean = mod.compute_det_struct_score(
            prod_loc=1500,
            big_file_loc_share=0.0,
            max_file_loc=600,
            fn_count=80,
            p95_fn_loc=40,
            fns_gt_100=0,
            dup_intra_pct=0.0,
            dup_cross_pct=0.0,
            panics=0,
            oracle_gaps=0,
        )
        messy = mod.compute_det_struct_score(
            prod_loc=12000,
            big_file_loc_share=0.85,
            max_file_loc=3500,
            fn_count=200,
            p95_fn_loc=160,
            fns_gt_100=40,
            dup_intra_pct=35.0,
            dup_cross_pct=5.0,
            panics=30,
            oracle_gaps=3,
        )
        self.assertEqual(clean, 10.0)
        self.assertLess(messy, 4.0)
        self.assertGreaterEqual(messy, 0.0)

    def test_repo_core_file_coverage_and_oracle_paths(self) -> None:
        mod = load_mod()
        tracked = mod.git_tracked_rs(REPO_ROOT)
        unassigned = []
        covered = 0
        for rel in tracked:
            parts = rel.split("/")
            if len(parts) < 4 or parts[0] != "crates" or parts[1] not in mod.CORE_CRATES:
                continue
            if parts[2] != "src" or rel in mod.SUPPORT_FILES:
                continue
            sub = mod.classify_subsystem(rel)
            if sub is None:
                unassigned.append(rel)
            else:
                self.assertIn(sub, mod.SUBSYSTEM_BY_SLUG)
                covered += 1
        self.assertEqual(unassigned, [])
        self.assertGreater(covered, 200)

        for sub in mod.SUBSYSTEMS:
            res = mod.evaluate_oracles(REPO_ROOT, sub)
            self.assertEqual(set(res.keys()), set(mod.ORACLE_COLUMNS))
            for val in res.values():
                self.assertIn(val, ("Y", ".", "-"))


if __name__ == "__main__":
    unittest.main()
