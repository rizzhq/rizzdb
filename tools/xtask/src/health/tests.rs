use super::ast::{FnMetrics, analyze_source};
use super::baseline::{
    BASELINE_REL_PATH, BaselineEntry, BaselineFile, DET_STRUCT_TOLERANCE, HEALTH_DOC_BEGIN_MARKER,
    HEALTH_DOC_END_MARKER, evaluate_ratchet, format_baseline, parse_baseline, parse_git_numstat_z,
    parse_prep_findings,
};
use super::clones::compute_clones;
use super::render::{format_health_doc_section, replace_generated_section};
use super::*;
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
    // Only the struct field `file: Box<dyn VfsReadFile>` and `vfs.open_read(...)` count;
    // `use rizzdb_log::VfsReadFile` and the trait parameter `&dyn VfsReadFile` do not.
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
    // Flat match = 1 (not 5!)
    assert_eq!(by_name["flat_match"].cog_complexity, 1);
    assert_eq!(by_name["flat_match"].max_ctrl_depth, 1);
    // `if` (+1) + `a && b && c` (+1) + `else if` (+1) + `a && b || c` (+2) + `else` (+1) = 6
    assert_eq!(by_name["else_if_chain"].cog_complexity, 6);
    assert_eq!(by_name["else_if_chain"].max_ctrl_depth, 1);
    // `for` (+1, nest 0) -> `if` (+2, nest 1) -> `match` (+3, nest 2) -> `while` (+4, nest 3) = 10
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
        analyze_source("crates/rizzdb-txn/src/bitmap_segments.rs", "seg-orch", &a).unwrap(),
        analyze_source("crates/rizzdb-txn/src/fts.rs", "seg-orch", &b).unwrap(),
        analyze_source("crates/rizzdb-exec/src/subquery.rs", "exec-subq", &b).unwrap(),
        analyze_source("crates/rizzdb-sync/src/cell.rs", "sync", c).unwrap(),
    ];
    let (dups, top_pairs) = compute_clones(&files, 15);
    let (seg_intra, seg_cross) = dups["seg-orch"];
    let (subq_intra, subq_cross) = dups["exec-subq"];
    let (sync_intra, sync_cross) = dups["sync"];

    assert!(seg_intra > 80.0, "seg_intra={seg_intra}");
    assert!(seg_cross > 80.0, "seg_cross={seg_cross}");
    assert_eq!(subq_intra, 0.0);
    assert!(subq_cross > 80.0, "subq_cross={subq_cross}");
    assert_eq!((sync_intra, sync_cross), (0.0, 0.0));
    assert!(!top_pairs.is_empty());
}

#[test]
fn det_struct_score_is_monotonic_and_bounded() {
    let clean = compute_det_struct_score(1500, 0.0, 600, 80, 40, 8, 0, 0.0, 0.0, 0, 0);
    let messy = compute_det_struct_score(12000, 0.85, 3500, 200, 160, 45, 30, 35.0, 5.0, 30, 3);
    assert_eq!(clean, 10.0);
    assert!(messy < 4.0, "messy={messy}");
    assert!(messy >= 0.0);
}

fn sample_report(
    slug: &'static str,
    det_struct: f64,
    big_files: usize,
    direct_vfs_handles: usize,
    mem_bounded: usize,
) -> FullReport {
    FullReport {
        subsystems: vec![SubsystemReport {
            slug,
            title: slug,
            files: 4,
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
            mem_bounded,
            oracles: ["-"; 7],
            oracle_gaps: 0,
            det_struct,
            prep_findings: 0,
            soundness: Some(7.0),
            design: Some(7.5),
            reviewed_date: Some("2026-12-28".to_owned()),
            reviewed_commit: Some("2cd1fc2".to_owned()),
            review_doc: Some("docs/records/reviews/2026-12-28-blind-reaudit.md".to_owned()),
            review_churn_lines: None,
            review_churn_pct: None,
            review_due: false,
            status: "Healthy",
            top_files: Vec::new(),
            top_fns_loc: Vec::new(),
            top_fns_cog: Vec::new(),
        }],
        top_clone_pairs: Vec::new(),
        review_churn_threshold_pct: DEFAULT_REVIEW_CHURN_THRESHOLD_PCT,
        churn_since_override: None,
    }
}

fn sample_existing_baseline(slug: &str) -> BaselineFile {
    let mut subsystems = BTreeMap::new();
    subsystems.insert(
        slug.to_owned(),
        BaselineEntry {
            det_struct: 6.2,
            big_files: 1,
            direct_vfs_handles: 3,
            mem_bounded: 5,
            soundness: 7.0,
            design: 7.5,
            reviewed_date: "2026-12-28".to_owned(),
            reviewed_commit: "2cd1fc2".to_owned(),
            review_doc: "docs/records/reviews/2026-12-28-blind-reaudit.md".to_owned(),
        },
    );
    BaselineFile {
        det_struct_tolerance: DET_STRUCT_TOLERANCE,
        review_churn_threshold_pct: DEFAULT_REVIEW_CHURN_THRESHOLD_PCT,
        subsystems,
    }
}

#[test]
fn ratchet_allows_improvements_and_tolerance_and_rejects_regressions() {
    let base_report = sample_report("seg-orch", 6.2, 1, 3, 5);
    let existing = sample_existing_baseline("seg-orch");
    let raw = format_baseline(&base_report, &existing).unwrap();
    let baseline = parse_baseline(&raw).unwrap();
    assert_eq!(
        baseline.subsystems["seg-orch"],
        BaselineEntry {
            det_struct: 6.2,
            big_files: 1,
            direct_vfs_handles: 3,
            mem_bounded: 5,
            soundness: 7.0,
            design: 7.5,
            reviewed_date: "2026-12-28".to_owned(),
            reviewed_commit: "2cd1fc2".to_owned(),
            review_doc: "docs/records/reviews/2026-12-28-blind-reaudit.md".to_owned(),
        }
    );

    let rendered = format_health_doc_section(&base_report);
    assert!(
        rendered
            .contains("[2026-12-28 (`2cd1fc2`)](../records/reviews/2026-12-28-blind-reaudit.md)"),
        "rendered={rendered}"
    );

    // Improvement and exact -0.2 tolerance boundary pass.
    evaluate_ratchet(&sample_report("seg-orch", 6.8, 0, 2, 4), &baseline, None).unwrap();
    evaluate_ratchet(&sample_report("seg-orch", 6.0, 1, 3, 5), &baseline, None).unwrap();

    // Drop beyond tolerance (>0.2) fails.
    let err =
        evaluate_ratchet(&sample_report("seg-orch", 5.9, 1, 3, 5), &baseline, None).unwrap_err();
    assert!(err.contains("Det-Struct regressed"), "err={err}");

    // Any new >1.5k LOC file fails even when Det-Struct is within tolerance.
    let err =
        evaluate_ratchet(&sample_report("seg-orch", 6.1, 2, 3, 5), &baseline, None).unwrap_err();
    assert!(err.contains("files >1500 LOC grew: 1 -> 2"), "err={err}");

    // Any growth in direct VFS handles fails.
    let err =
        evaluate_ratchet(&sample_report("seg-orch", 6.2, 1, 4, 5), &baseline, None).unwrap_err();
    assert!(err.contains("direct VFS handles grew: 3 -> 4"), "err={err}");

    // Any growth in `// mem-bounded:` markers fails.
    let err =
        evaluate_ratchet(&sample_report("seg-orch", 6.2, 1, 3, 6), &baseline, None).unwrap_err();
    assert!(
        err.contains("`// mem-bounded:` markers grew: 5 -> 6"),
        "err={err}"
    );

    // Missing or stale subsystem slug fails.
    let err = evaluate_ratchet(&sample_report("sql", 6.2, 1, 0, 0), &baseline, None).unwrap_err();
    assert!(err.contains("missing from"), "err={err}");
    assert!(err.contains("does not match any subsystem"), "err={err}");
}

#[test]
fn parse_baseline_rejects_invalid_review_metadata() {
    let bad_commit = r#"{
      "det_struct_tolerance": 0.2,
      "review_churn_threshold_pct": 25.0,
      "subsystems": {
        "core": {
          "big_files": 0, "det_struct": 7.0, "direct_vfs_handles": 0, "mem_bounded": 0,
          "soundness": 7.0, "design": 7.0, "reviewed_date": "2026-12-26",
          "reviewed_commit": "not-hex!",
          "review_doc": "docs/records/reviews/2026-12-26-bars-reaudit.md"
        }
      }
    }"#;
    let err = parse_baseline(bad_commit).unwrap_err();
    assert!(err.contains("reviewed_commit"), "err={err}");

    let bad_date = bad_commit
        .replace("not-hex!", "7f7b426")
        .replace("2026-12-26", "12/26/2026");
    let err = parse_baseline(&bad_date).unwrap_err();
    assert!(err.contains("reviewed_date"), "err={err}");

    let bad_score = bad_commit
        .replace("not-hex!", "7f7b426")
        .replace("\"soundness\": 7.0", "\"soundness\": 11.0");
    let err = parse_baseline(&bad_score).unwrap_err();
    assert!(err.contains("soundness"), "err={err}");
}

#[test]
fn parse_git_numstat_z_handles_edits_renames_and_non_prod_exclusions() {
    let mut raw = Vec::new();
    // Normal edit in core: max(120, 40) = 120
    raw.extend_from_slice(b"120\t40\tcrates/rizzdb-core/src/hash.rs\0");
    // Pure rename in sql with 0 edits: 0 churn
    raw.extend_from_slice(b"0\t0\t\0crates/rizzdb-sql/src/old.rs\0crates/rizzdb-sql/src/new.rs\0");
    // Rename with edits in exec-subq: max(30, 50) = 50
    raw.extend_from_slice(
        b"30\t50\t\0crates/rizzdb-exec/src/window/a.rs\0crates/rizzdb-exec/src/window/b.rs\0",
    );
    // Test-only file and non-core crate must be ignored.
    raw.extend_from_slice(b"500\t10\tcrates/rizzdb-core/tests/fast.rs\0");
    raw.extend_from_slice(b"400\t0\tcrates/rizzdb-bench/src/sim.rs\0");
    raw.extend_from_slice(b"80\t0\tcrates/rizzdb-txn/src/seg_store/shuttle_tests.rs\0");
    // Binary entry must be skipped cleanly.
    raw.extend_from_slice(b"-\t-\tcrates/rizzdb-core/src/data.bin\0");

    let test_set = HashSet::new();
    let churn = parse_git_numstat_z(&raw, &test_set);
    assert_eq!(churn.get("core"), Some(&120));
    assert_eq!(churn.get("exec-subq"), Some(&50));
    assert!(!churn.contains_key("sql"));
    assert!(!churn.contains_key("seg-orch"));
}

#[test]
fn derive_status_covers_all_operational_states() {
    assert_eq!(derive_status(Some(5.5), Some(5.0), 6.0, 0), "Rewrite");
    assert_eq!(derive_status(Some(5.5), Some(6.0), 6.0, 0), "Harden");
    assert_eq!(derive_status(Some(6.9), Some(8.0), 8.0, 0), "Harden");
    assert_eq!(derive_status(Some(7.0), Some(6.8), 7.5, 0), "Prep on touch");
    assert_eq!(derive_status(Some(7.0), Some(7.5), 5.4, 0), "Prep on touch");
    assert_eq!(derive_status(Some(7.0), Some(7.5), 7.5, 1), "Prep on touch");
    assert_eq!(derive_status(Some(7.0), Some(7.0), 5.5, 0), "Healthy");
}

#[test]
fn parse_prep_findings_counts_only_prep_on_touch_section() {
    let doc = r#"# Code & Architectural Findings

## Open

- 2026-12-28 [core] (IS-1234): open item should not be counted in prep.

## Prep on touch

- 2026-12-27 [storage] (IS-9mcv): first storage note
  with wrapped continuation line [ignored]
- 2026-12-28 [exec-core] (IS-cr66): first exec-core note
- 2026-12-28 [exec-core] (MS-0050): second exec-core note
"#;
    let counts = parse_prep_findings(doc);
    assert_eq!(counts.get("core"), None);
    assert_eq!(counts.get("storage"), Some(&1));
    assert_eq!(counts.get("exec-core"), Some(&2));
}

#[test]
fn replace_generated_section_swaps_marker_body_and_rejects_missing_markers() {
    let doc = format!(
        "# Header\n{HEALTH_DOC_BEGIN_MARKER}\nold body\n{HEALTH_DOC_END_MARKER}\n## Footer\n"
    );
    let updated = replace_generated_section(&doc, "new table\n").unwrap();
    assert!(updated.contains("# Header\n"));
    assert!(updated.contains("new table\n"));
    assert!(!updated.contains("old body"));
    assert!(updated.contains("## Footer\n"));

    assert!(replace_generated_section("# Missing markers", "x").is_err());
}

#[test]
fn mem_bounded_count_ignores_test_cfg_sections() {
    let src = r#"
struct Prod {
// mem-bounded: fixed schema width
cols: Vec<u8>,
}

#[cfg(test)]
mod tests {
struct TestOnly {
    // mem-bounded: ignored inside cfg(test)
    items: Vec<u8>,
}
}
"#;
    let fm = analyze_source("crates/rizzdb-core/src/sample.rs", "core", src).unwrap();
    assert_eq!(fm.mem_bounded, 1);
}

#[test]
fn live_repo_has_full_coverage_valid_oracles_and_baseline_entries() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let msg = check_coverage(&root).unwrap();
    assert!(msg.contains("0 unassigned"), "msg={msg}");
    let raw = std::fs::read_to_string(root.join(BASELINE_REL_PATH)).unwrap();
    let baseline = parse_baseline(&raw).unwrap();
    assert_eq!(baseline.subsystems.len(), SUBSYSTEMS.len());
    for sub in SUBSYSTEMS {
        let entry = baseline
            .subsystems
            .get(sub.slug)
            .unwrap_or_else(|| panic!("baseline missing {}", sub.slug));
        assert!(
            root.join(&entry.review_doc).is_file(),
            "missing review_doc {}",
            entry.review_doc
        );
    }
}

#[test]
fn exec_subq_classifies_window_and_subquery_dirs_by_prefix() {
    assert_eq!(
        classify_subsystem("crates/rizzdb-exec/src/window/spilled.rs"),
        Some("exec-subq")
    );
    assert_eq!(
        classify_subsystem("crates/rizzdb-exec/src/window/spilled_frames.rs"),
        Some("exec-subq")
    );
    assert_eq!(
        classify_subsystem("crates/rizzdb-exec/src/subquery/future_helper.rs"),
        Some("exec-subq")
    );
    assert_eq!(
        classify_subsystem("crates/rizzdb-exec/src/join/hash.rs"),
        Some("exec-core")
    );
}
