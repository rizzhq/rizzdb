use super::ast::{FnMetrics, analyze_source};
use super::baseline::{
    DET_STRUCT_TOLERANCE, RATCHET_REL_PATH, RatchetEntry, evaluate_ratchet, format_ratchet,
    parse_ratchet,
};
use super::clones::compute_clones;
use super::*;
use std::collections::HashMap;
use std::path::PathBuf;

#[test]
fn ast_filters_test_mods_and_standalone_test_fns_and_counts_vfs_fields_accurately() {
    let src = r##"
use std::collections::HashMap;
use rizzdb_log::VfsReadFile;

trait Tr {
fn sig_only(&self, f: &dyn VfsReadFile) -> usize;
}

struct Holder {
file: Box<dyn VfsReadFile>,
}

/// Doc comments mentioning `.unwrap()` or `panic!()` must be ignored.
pub fn prod_fn<'a>(s: &'a str, vfs: &Vfs) -> usize {
let raw = r#"panic!("not real") .unwrap()"#;
let ch = 'a';
let _ = (s, raw, ch);
/* nested /* comment .expect("ignored") */ still comment */
let _f = vfs.open_read("x");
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

#[cfg(any(test, feature = "bench"))]
fn bench_or_test_kept() {}

#[cfg(all(test, not(loom)))]
fn non_loom_test_only() {
panic!("excluded");
}

#[cfg(test)]
fn standalone_test_helper() {
Some(1).unwrap();
panic!("standalone test panic");
}

#[cfg(test)]
mod tests {
#[test]
fn ignored_in_prod() {
    Some(1).unwrap();
    panic!("test panic");
}
}
"##;
    let fm = analyze_source("crates/rizzdb-core/src/sample.rs", "core", src).unwrap();
    assert_eq!(fm.panics, 2, "only prod unwrap + cfg(not(test)) panic");
    assert_eq!(fm.disallowed_allows, 1);
    assert_eq!(fm.unsafe_cnt, 0);
    assert_eq!(fm.direct_vfs_handles, 2);
    let names: Vec<&str> = fm.fns.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, vec!["prod_fn", "kept", "bench_or_test_kept"]);
}

#[test]
fn cognitive_complexity_distinguishes_flat_match_from_nested_spaghetti() {
    let src = r#"
pub fn flat_match(x: u8) -> u8 {
match x {
    0 => 1,
    1 => 2,
    2 => 3,
    3 => 4,
    _ => 5,
}
}

pub fn else_if_chain(a: bool, b: bool, c: bool) -> u8 {
if a && b && c {
    1
} else if a && b || c {
    2
} else {
    3
}
}

pub fn nested_spaghetti(xs: &[i32]) -> i32 {
let mut sum = 0;
for &x in xs {
    if x > 0 {
        match x {
            1 => {
                while sum < 10 {
                    sum += 1;
                }
            }
            _ => sum += x,
        }
    }
}
sum
}

pub fn let_else_branch(opt: Option<i32>) -> i32 {
let Some(v) = opt else {
    return 0;
};
v
}
"#;
    let fm = analyze_source("crates/rizzdb-core/src/cog.rs", "core", src).unwrap();
    let by_name: HashMap<&str, &FnMetrics> = fm.fns.iter().map(|f| (f.name.as_str(), f)).collect();
    assert_eq!(by_name["flat_match"].cog_complexity, 1);
    assert_eq!(by_name["flat_match"].max_ctrl_depth, 1);
    assert_eq!(by_name["else_if_chain"].cog_complexity, 6);
    assert_eq!(by_name["else_if_chain"].max_ctrl_depth, 1);
    assert_eq!(by_name["nested_spaghetti"].cog_complexity, 10);
    assert_eq!(by_name["nested_spaghetti"].max_ctrl_depth, 4);
    assert_eq!(by_name["let_else_branch"].cog_complexity, 1);
    assert_eq!(by_name["let_else_branch"].max_ctrl_depth, 1);
}

#[test]
fn clone_detector_separates_intra_cross_and_strips_use_imports() {
    let body = r#"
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
"#;
    let a = format!("use std::collections::BTreeMap;\n{body}");
    let b = format!(
        "use std::collections::HashMap;\n{}",
        body.replace("step_alpha", "step_beta")
    );
    let c = "pub fn unique_tiny(x: i32) -> i32 { x + 1 }\n";

    let files = vec![
        analyze_source(
            "crates/rizzdb-txn/src/bitmap_segments.rs",
            "indexes-and-segments",
            &a,
        )
        .unwrap(),
        analyze_source("crates/rizzdb-txn/src/fts.rs", "indexes-and-segments", &b).unwrap(),
        analyze_source("crates/rizzdb-exec/src/subquery.rs", "query-execution", &b).unwrap(),
        analyze_source("crates/rizzdb-sync/src/cell.rs", "mvcc-and-transactions", c).unwrap(),
    ];
    let (dups, top_pairs) = compute_clones(&files, 15);
    let (seg_intra, seg_cross) = dups["indexes-and-segments"];
    let (exec_intra, exec_cross) = dups["query-execution"];
    let (mvcc_intra, mvcc_cross) = dups["mvcc-and-transactions"];

    assert!(seg_intra > 80.0, "seg_intra={seg_intra}");
    assert!(seg_cross > 80.0, "seg_cross={seg_cross}");
    assert_eq!(exec_intra, 0.0);
    assert!(exec_cross > 80.0, "exec_cross={exec_cross}");
    assert_eq!((mvcc_intra, mvcc_cross), (0.0, 0.0));
    assert!(!top_pairs.is_empty());
}

#[test]
fn det_struct_score_is_monotonic_and_bounded() {
    let clean = compute_det_struct_score(1500, 0.0, 600, 80, 40, 8, 0, 0.0, 0.0, 0);
    let messy = compute_det_struct_score(12000, 0.85, 3500, 200, 160, 45, 30, 35.0, 5.0, 30);
    assert_eq!(clean, 10.0);
    assert!(messy < 4.0, "messy={messy}");
    assert!(messy >= 0.0);
}

fn sample_report(
    slug: &'static str,
    det_struct: f64,
    big_files: usize,
    direct_vfs_handles: usize,
) -> FullReport {
    FullReport {
        subsystems: vec![SubsystemReport {
            slug,
            title: slug,
            files: 4,
            file_list: vec![format!("crates/{slug}/src/big.rs")],
            prod_loc: 2_000,
            big_files,
            max_file_loc: 1_600,
            max_file_rel: format!("crates/{slug}/src/big.rs"),
            fns: 20,
            p95_fn_loc: 50,
            fns_gt_100: 0,
            p95_cog: 10,
            fns_high_cog: 0,
            max_ctrl_depth: 2,
            dup_intra_pct: 0.0,
            dup_cross_pct: 0.0,
            panics: 0,
            unsafe_cnt: 0,
            disallowed_allows: 0,
            direct_vfs_handles,
            det_struct,
            top_files: Vec::new(),
            top_fns_loc: Vec::new(),
            top_fns_cog: Vec::new(),
        }],
        top_clone_pairs: Vec::new(),
    }
}

#[test]
fn ratchet_allows_improvements_and_tolerance_and_rejects_regressions() {
    let base_report = sample_report("indexes-and-segments", 6.2, 1, 3);
    let raw = format_ratchet(&base_report, DET_STRUCT_TOLERANCE).unwrap();
    let ratchet = parse_ratchet(&raw).unwrap();
    assert_eq!(
        ratchet.subsystems["indexes-and-segments"],
        RatchetEntry {
            det_struct: 6.2,
            big_files: 1,
            direct_vfs_handles: 3,
        }
    );

    // Improvement and exact -0.2 tolerance boundary pass.
    evaluate_ratchet(&sample_report("indexes-and-segments", 6.8, 0, 2), &ratchet).unwrap();
    evaluate_ratchet(&sample_report("indexes-and-segments", 6.0, 1, 3), &ratchet).unwrap();

    // Drop beyond tolerance (>0.2) fails.
    let err =
        evaluate_ratchet(&sample_report("indexes-and-segments", 5.9, 1, 3), &ratchet).unwrap_err();
    assert!(err.contains("Det-Struct regressed"), "err={err}");

    // Any new >1.5k LOC file fails even when Det-Struct is within tolerance.
    let err =
        evaluate_ratchet(&sample_report("indexes-and-segments", 6.1, 2, 3), &ratchet).unwrap_err();
    assert!(err.contains("files >1500 LOC grew: 1 -> 2"), "err={err}");

    // Any growth in direct VFS handles fails.
    let err =
        evaluate_ratchet(&sample_report("indexes-and-segments", 6.2, 1, 4), &ratchet).unwrap_err();
    assert!(err.contains("direct VFS handles grew: 3 -> 4"), "err={err}");

    // Missing or stale subsystem slug fails.
    let err = evaluate_ratchet(&sample_report("sql-and-types", 6.2, 1, 0), &ratchet).unwrap_err();
    assert!(err.contains("missing from"), "err={err}");
    assert!(err.contains("does not match any subsystem"), "err={err}");
}

#[test]
fn parse_ratchet_rejects_invalid_values() {
    let bad_score = r#"{
      "det_struct_tolerance": 0.2,
      "subsystems": {
        "crates-and-errors": { "big_files": 0, "det_struct": 11.0, "direct_vfs_handles": 0 }
      }
    }"#;
    let err = parse_ratchet(bad_score).unwrap_err();
    assert!(err.contains("det_struct"), "err={err}");
}

#[test]
fn live_repo_has_full_coverage_valid_oracles_and_ratchet_entries() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let msg = check_coverage(&root).unwrap();
    assert!(msg.contains("0 unassigned"), "msg={msg}");
    let raw = std::fs::read_to_string(root.join(RATCHET_REL_PATH)).unwrap();
    let ratchet = parse_ratchet(&raw).unwrap();
    assert_eq!(ratchet.subsystems.len(), SUBSYSTEMS.len());
    for sub in SUBSYSTEMS {
        assert!(
            ratchet.subsystems.contains_key(sub.slug),
            "ratchet missing {}",
            sub.slug
        );
    }
}

#[test]
fn classify_subsystem_maps_living_spec_boundaries() {
    assert_eq!(
        classify_subsystem("crates/rizzdb-core/src/memory/alloc.rs"),
        Some("memory-and-io")
    );
    assert_eq!(
        classify_subsystem("crates/rizzdb-lsm/src/slab_cache/shard.rs"),
        Some("memory-and-io")
    );
    assert_eq!(
        classify_subsystem("crates/rizzdb-log/src/vfs/io_uring.rs"),
        Some("memory-and-io")
    );
    assert_eq!(
        classify_subsystem("crates/rizzdb-log/src/wal/writer.rs"),
        Some("storage-and-wal")
    );
    assert_eq!(
        classify_subsystem("crates/rizzdb-core/src/types/decimal.rs"),
        Some("sql-and-types")
    );
    assert_eq!(
        classify_subsystem("crates/rizzdb-core/src/error.rs"),
        Some("crates-and-errors")
    );
    assert_eq!(
        classify_subsystem("crates/rizzdb-txn/src/seg_store/build.rs"),
        Some("indexes-and-segments")
    );
    assert_eq!(
        classify_subsystem("crates/rizzdb-txn/src/txn/mod.rs"),
        Some("mvcc-and-transactions")
    );
    assert_eq!(
        classify_subsystem("crates/rizzdb-exec/src/window/spilled.rs"),
        Some("query-execution")
    );
    assert_eq!(
        classify_subsystem("crates/rizzdb-server/src/wire/codec.rs"),
        Some("server-and-security")
    );
}

#[test]
fn oracle_cov_verifies_live_repo_and_rejects_missing_types_wildcards_skips_and_comment_only_clauses()
 {
    use super::oracle_cov::{
        check_python_datatype_and_clauses, check_rust_exhaustive_datatype, check_rust_sql_clauses,
        extract_datatype_variants, verify_oracle_coverage,
    };

    // 1. Live repo passes full semantic oracle coverage across all dynamically extracted DataTypes.
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let count = verify_oracle_coverage(&root).unwrap();
    assert!(count >= 18, "expected >= 18 DataType variants, got {count}");

    // 2. Dynamic syn extraction + positive match passes.
    let dt_src = r#"
        pub enum DataType {
            Int16,
            Text,
            Enum(u32),
        }
    "#;
    let variants = extract_datatype_variants(dt_src).unwrap();
    assert_eq!(variants, vec!["Int16", "Text", "Enum"]);

    let good_rust = r#"
        fn witness(dt: DataType) -> &'static str {
            match dt {
                DataType::Int16 => "SMALLINT",
                DataType::Text => "TEXT",
                DataType::Enum(_) => "mood",
            }
        }
    "#;
    check_rust_exhaustive_datatype("good.rs", "witness", good_rust, &variants).unwrap();

    // 3. Negative: newly added DataType variant fails both Rust witness and Python mapper.
    let mut with_new = variants.clone();
    with_new.push("GeoPoint".to_owned());
    let err =
        check_rust_exhaustive_datatype("good.rs", "witness", good_rust, &with_new).unwrap_err();
    assert!(err.contains("GeoPoint"), "err={err}");

    let good_py = r#"
        ddl = "CREATE TYPE m AS ENUM ('a'); CREATE TABLE t (a SMALLINT, b TEXT); SELECT * FROM t LEFT JOIN LATERAL (SELECT 1) x ON TRUE"
    "#;
    check_python_datatype_and_clauses("good.py", good_py, &variants, &["LATERAL", "AS ENUM"])
        .unwrap();
    let err =
        check_python_datatype_and_clauses("good.py", good_py, &with_new, &["LATERAL"]).unwrap_err();
    assert!(err.contains("GeoPoint"), "err={err}");

    // 4. Negative: wildcard `_ =>` arm in Rust DataType witness is rejected.
    let wild_rust = r#"
        fn witness(dt: DataType) -> &'static str {
            match dt {
                DataType::Int16 => "SMALLINT",
                _ => "fallback",
            }
        }
    "#;
    let err =
        check_rust_exhaustive_datatype("wild.rs", "witness", wild_rust, &variants).unwrap_err();
    assert!(err.contains("wildcard"), "err={err}");

    // 5. Negative: empty `{}` / `continue` / `todo!()` skip arms are rejected.
    for (label, skip_body) in [
        ("continue", "continue"),
        ("empty block", "{}"),
        ("todo macro", "todo!()"),
    ] {
        let skip_rust = format!(
            r#"
            fn witness(dt: DataType) {{
                match dt {{
                    DataType::Int16 => {{ let _ = 1; }}
                    DataType::Text => {{ let _ = 2; }}
                    DataType::Enum(_) => {skip_body},
                }}
            }}
        "#
        );
        let err = check_rust_exhaustive_datatype("skip.rs", "witness", &skip_rust, &variants)
            .unwrap_err();
        assert!(
            err.contains("empty/skip"),
            "expected skip rejection for {label}, got {err}"
        );
    }

    // 6. Negative: clauses present only in comments do not satisfy Rust or Python clause checks.
    let comment_only_rust = r#"
        // LATERAL DISTINCT ON WITH TIES
        /* PREPARE EXECUTE */
        fn query() -> &'static str { "SELECT 1" }
    "#;
    let err = check_rust_sql_clauses("comment.rs", comment_only_rust, &["LATERAL"]).unwrap_err();
    assert!(err.contains("LATERAL"), "err={err}");

    let comment_only_py = r#"
        # LATERAL WITH TIES SMALLINT TEXT AS ENUM
        sql = "SELECT 1"
    "#;
    let err =
        check_python_datatype_and_clauses("comment.py", comment_only_py, &variants, &["LATERAL"])
            .unwrap_err();
    assert!(
        err.contains("DataType::Int16") || err.contains("LATERAL"),
        "err={err}"
    );
}
