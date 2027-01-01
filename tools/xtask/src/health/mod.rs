//! `cargo xtask health`: deterministic subsystem structural health & oracle telemetry.
//!
//! Partitions every tracked production Rust file across the core crates (excluding
//! `rizzdb-bench` and `rizzdb-demo-shop`) into disjoint subsystems.
//! Uses a full Rust AST parser (`syn`) for exact item-level `#[cfg(test|loom|shuttle)]`
//! exclusion, function length & SonarSource cognitive complexity, panic/unsafe hygiene,
//! and struct-field/call-site `VfsReadFile` tracking, paired with `proc-macro2` 60-token
//! normalized shingling for DRY clone detection.

use crate::count::{SUPPORT_FILES, test_files, working_tree_rust_files};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

mod ast;
mod baseline;
mod clones;
mod oracle_cov;
mod render;
#[cfg(test)]
mod tests;

use ast::{FileMetrics, analyze_source};
use baseline::{
    DET_STRUCT_TOLERANCE, RATCHET_REL_PATH, evaluate_ratchet, format_ratchet, parse_ratchet,
};
use clones::{compute_clones, compute_det_struct_score, percentile, round1};
use render::{format_json, format_markdown};

const CORE_CRATES: &[&str] = &[
    "rizzdb-wire",
    "rizzdb-sync",
    "rizzdb-log",
    "rizzdb-lsm",
    "rizzdb-store",
    "rizzdb-index",
    "rizzdb-seg",
    "rizzdb-core",
    "rizzdb-txn",
    "rizzdb-sql",
    "rizzdb-funcs",
    "rizzdb-exec",
    "rizzdb-query",
    "rizzdb-server",
    "rizzdb",
];

const SEG_ORCH_FILES: &[&str] = &[
    "crates/rizzdb-txn/src/seg_store/mod.rs",
    "crates/rizzdb-txn/src/seg_store/build.rs",
    "crates/rizzdb-txn/src/seg_store/query.rs",
    "crates/rizzdb-txn/src/bitmap_segments.rs",
    "crates/rizzdb-txn/src/json_bitmap.rs",
    "crates/rizzdb-txn/src/fts.rs",
    "crates/rizzdb-txn/src/index.rs",
    "crates/rizzdb-txn/src/index/read.rs",
    "crates/rizzdb-txn/src/facets.rs",
    "crates/rizzdb-txn/src/recovery.rs",
    "crates/rizzdb-txn/src/verify/mod.rs",
    "crates/rizzdb-txn/src/verify/cross.rs",
    "crates/rizzdb-txn/src/verify/offline.rs",
];

const EXEC_SUBQ_PREFIXES: &[&str] = &[
    "crates/rizzdb-exec/src/subquery/",
    "crates/rizzdb-exec/src/window/",
];

const EXEC_SUBQ_FILES: &[&str] = &[
    "crates/rizzdb-exec/src/set_op.rs",
    "crates/rizzdb-exec/src/decorrelate.rs",
];

const WIRE_COPY_PREFIXES: &[&str] = &[
    "crates/rizzdb-server/src/wire/",
    "crates/rizzdb-server/src/copy/",
];

const WIRE_COPY_FILES: &[&str] = &["crates/rizzdb-server/src/scram.rs"];

const ORACLE_KEYS: [&str; 7] = [
    "sim_crash",
    "enospc",
    "loom_shuttle",
    "prop_meta",
    "diff",
    "fuzz",
    "spill_ltm",
];

const ORACLE_HEADERS: [&str; 7] = ["Sim", "ENOSPC", "Loom/Sh", "Prop", "Diff", "Fuzz", "Spill"];

const RUST_KEYWORDS: &[&str] = &[
    "Self", "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum",
    "extern", "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move",
    "mut", "pub", "ref", "return", "self", "static", "struct", "super", "trait", "true", "type",
    "unsafe", "use", "where", "while",
];

const SHINGLE_LEN: usize = 60;
const BIG_FILE_THRESHOLD: usize = 1500;
const LONG_FN_THRESHOLD: usize = 100;
const HIGH_COG_THRESHOLD: usize = 25;

#[derive(Clone, Copy)]
enum OracleSpec {
    /// Not applicable to this subsystem (`-`).
    Na,
    /// Applicable to this subsystem, currently missing automated coverage (`.`).
    #[allow(dead_code)] // kept for future subsystems; currently 0 oracle gaps workspace-wide
    Gap,
    /// Verified present when every listed repository-relative path exists (`Y`).
    Evidence(&'static [&'static str]),
}

struct SubsystemDef {
    slug: &'static str,
    title: &'static str,
    /// Ordered to match [`ORACLE_KEYS`].
    oracles: [OracleSpec; 7],
}

const SUBSYSTEMS: &[SubsystemDef] = &[
    SubsystemDef {
        slug: "sync",
        title: "Sync & Concurrency",
        oracles: [
            OracleSpec::Na,
            OracleSpec::Na,
            OracleSpec::Evidence(&["crates/rizzdb-txn/src/pipeline_loom.rs"]),
            OracleSpec::Na,
            OracleSpec::Na,
            OracleSpec::Na,
            OracleSpec::Na,
        ],
    },
    SubsystemDef {
        slug: "log",
        title: "Log, WAL, Manifest & VFS",
        oracles: [
            OracleSpec::Evidence(&["crates/rizzdb-log/tests/sim_pages.rs"]),
            OracleSpec::Evidence(&["crates/rizzdb-txn/tests/fast/hostile_env.rs"]),
            OracleSpec::Na,
            OracleSpec::Evidence(&["crates/rizzdb-log/tests/suite"]),
            OracleSpec::Na,
            OracleSpec::Evidence(&[
                "fuzz/fuzz_targets/wal_decoder.rs",
                "fuzz/fuzz_targets/manifest_decoder.rs",
                "fuzz/fuzz_targets/blob_decoder.rs",
            ]),
            OracleSpec::Na,
        ],
    },
    SubsystemDef {
        slug: "storage",
        title: "LSM & Columnar Storage",
        oracles: [
            OracleSpec::Evidence(&["crates/rizzdb-txn/tests/slow/persisted_crash.rs"]),
            OracleSpec::Evidence(&["crates/rizzdb-txn/tests/fast/hostile_env.rs"]),
            OracleSpec::Evidence(&["crates/rizzdb-txn/src/lsm_publish_loom.rs"]),
            OracleSpec::Evidence(&["crates/rizzdb-lsm/tests/fast"]),
            OracleSpec::Evidence(&["crates/rizzdb-lsm/tests/diff"]),
            OracleSpec::Evidence(&["fuzz/fuzz_targets/lsm_run.rs"]),
            OracleSpec::Evidence(&["crates/rizzdb-bench/tests/resource"]),
        ],
    },
    SubsystemDef {
        slug: "index-fmt",
        title: "Index Formats & Evaluators",
        oracles: [
            OracleSpec::Na,
            OracleSpec::Na,
            OracleSpec::Na,
            OracleSpec::Evidence(&["crates/rizzdb-txn/tests/fast/index_oracle.rs"]),
            OracleSpec::Evidence(&["crates/rizzdb-txn/tests/diff"]),
            OracleSpec::Evidence(&[
                "fuzz/fuzz_targets/idx_decoder.rs",
                "fuzz/fuzz_targets/jbm_decoder.rs",
                "fuzz/fuzz_targets/fts_decoder.rs",
            ]),
            OracleSpec::Na,
        ],
    },
    SubsystemDef {
        slug: "core",
        title: "Core Types, Values & Memory",
        oracles: [
            OracleSpec::Na,
            OracleSpec::Na,
            OracleSpec::Evidence(&[
                "crates/rizzdb-core/src/memory/mod.rs",
                "crates/rizzdb-core/src/memory/alloc.rs",
            ]),
            OracleSpec::Evidence(&["crates/rizzdb-core/src/types/tests.rs"]),
            OracleSpec::Evidence(&["scripts/verify-pg-compat.py"]),
            OracleSpec::Evidence(&["fuzz/fuzz_targets/core_parsers.rs"]),
            OracleSpec::Evidence(&["crates/rizzdb-txn/tests/chunked_memory_bound.rs"]),
        ],
    },
    SubsystemDef {
        slug: "txn-core",
        title: "Txn, MVCC, Locks & Pipeline",
        oracles: [
            OracleSpec::Evidence(&["crates/rizzdb-txn/src/sim_history_tests.rs"]),
            OracleSpec::Evidence(&["crates/rizzdb-txn/tests/fast/hostile_env.rs"]),
            OracleSpec::Evidence(&[
                "crates/rizzdb-txn/src/pipeline_loom.rs",
                "crates/rizzdb-txn/src/lock_table_loom.rs",
                "crates/rizzdb-txn/src/shuttle_tests.rs",
            ]),
            OracleSpec::Evidence(&["crates/rizzdb-txn/tests/metamorphic_harness"]),
            OracleSpec::Evidence(&["crates/rizzdb-txn/tests/diff"]),
            OracleSpec::Evidence(&["fuzz/fuzz_targets/spill_decoder.rs"]),
            OracleSpec::Evidence(&["crates/rizzdb-txn/tests/chunked_memory_bound.rs"]),
        ],
    },
    SubsystemDef {
        slug: "seg-orch",
        title: "Derived .seg Orch & Recovery",
        oracles: [
            OracleSpec::Evidence(&["crates/rizzdb-txn/tests/fast/persisted_recovery.rs"]),
            OracleSpec::Evidence(&[
                "crates/rizzdb-txn/tests/fast/seg_enospc.rs",
                "crates/rizzdb-txn/tests/fast/fts_segments.rs",
            ]),
            OracleSpec::Evidence(&["crates/rizzdb-txn/src/seg_store/shuttle_tests.rs"]),
            OracleSpec::Evidence(&["crates/rizzdb-txn/tests/fast/verify_scrub.rs"]),
            OracleSpec::Evidence(&["crates/rizzdb-txn/tests/fast/index_oracle.rs"]),
            OracleSpec::Evidence(&[
                "fuzz/fuzz_targets/jbm_decoder.rs",
                "fuzz/fuzz_targets/fts_decoder.rs",
            ]),
            OracleSpec::Evidence(&["crates/rizzdb-txn/tests/fast/open_run_files.rs"]),
        ],
    },
    SubsystemDef {
        slug: "sql",
        title: "SQL Frontend, Parser & Binder",
        oracles: [
            OracleSpec::Na,
            OracleSpec::Na,
            OracleSpec::Na,
            OracleSpec::Evidence(&["scripts/sqlancer_oracles.py"]),
            OracleSpec::Evidence(&["scripts/verify-pg-compat.py"]),
            OracleSpec::Evidence(&[
                "fuzz/fuzz_targets/sql_frontend.rs",
                "fuzz/fuzz_targets/sql_structured.rs",
            ]),
            OracleSpec::Na,
        ],
    },
    SubsystemDef {
        slug: "exec-core",
        title: "Exec Core (Scan/Join/Agg/Vec)",
        oracles: [
            OracleSpec::Na,
            OracleSpec::Na,
            OracleSpec::Na,
            OracleSpec::Evidence(&["scripts/sqlancer_oracles.py"]),
            OracleSpec::Evidence(&["crates/rizzdb-query/tests/sql_oracle_harness"]),
            OracleSpec::Evidence(&["fuzz/fuzz_targets/sql_structured.rs"]),
            OracleSpec::Evidence(&["crates/rizzdb-query/tests/spill_oracle_harness"]),
        ],
    },
    SubsystemDef {
        slug: "exec-subq",
        title: "Exec Subqueries, CTE & Window",
        oracles: [
            OracleSpec::Na,
            OracleSpec::Na,
            OracleSpec::Na,
            OracleSpec::Evidence(&["scripts/sqlancer_oracles.py"]),
            OracleSpec::Evidence(&["scripts/verify-pg-compat.py"]),
            OracleSpec::Evidence(&["fuzz/fuzz_targets/sql_structured.rs"]),
            OracleSpec::Evidence(&["crates/rizzdb-query/tests/spill_oracle_harness"]),
        ],
    },
    SubsystemDef {
        slug: "query",
        title: "Query, Session, DDL & Catalog",
        oracles: [
            OracleSpec::Na,
            OracleSpec::Na,
            OracleSpec::Na,
            OracleSpec::Evidence(&["crates/rizzdb-query/tests/fast"]),
            OracleSpec::Evidence(&["scripts/verify-pg-compat.py"]),
            OracleSpec::Evidence(&["fuzz/fuzz_targets/sql_structured.rs"]),
            OracleSpec::Evidence(&["crates/rizzdb-query/tests/spill_oracle_harness"]),
        ],
    },
    SubsystemDef {
        slug: "wire-copy",
        title: "pgwire Framing, SCRAM & COPY",
        oracles: [
            OracleSpec::Na,
            OracleSpec::Na,
            OracleSpec::Na,
            OracleSpec::Evidence(&["crates/rizzdb-server/tests/suite"]),
            OracleSpec::Evidence(&["scripts/verify-pg-compat.py"]),
            OracleSpec::Evidence(&["fuzz/fuzz_targets/pgwire_protocol.rs"]),
            OracleSpec::Na,
        ],
    },
    SubsystemDef {
        slug: "server-ops",
        title: "Server Runtime, Proto & Facade",
        oracles: [
            OracleSpec::Na,
            OracleSpec::Na,
            OracleSpec::Na,
            OracleSpec::Evidence(&["crates/rizzdb-server/tests/suite"]),
            OracleSpec::Evidence(&["scripts/verify-pg-compat.py"]),
            OracleSpec::Evidence(&["fuzz/fuzz_targets/pgwire_protocol.rs"]),
            OracleSpec::Evidence(&[
                "crates/rizzdb-server/tests/suite/runtime_ops.rs",
                "crates/rizzdb/tests/suite",
            ]),
        ],
    },
];

pub(crate) enum HealthMode {
    Markdown,
    Json,
    Subsystem(String),
    Check,
    CheckCoverage,
    UpdateBaseline,
}

fn is_support_file(rel: &str) -> bool {
    SUPPORT_FILES.iter().any(|&sup| {
        if rel == sup {
            return true;
        }
        let stem = sup
            .strip_suffix("/mod.rs")
            .or_else(|| sup.strip_suffix(".rs"))
            .unwrap_or(sup);
        rel.strip_prefix(stem)
            .is_some_and(|rest| rest.starts_with('/'))
    })
}

fn classify_subsystem(rel: &str) -> Option<&'static str> {
    let mut parts = rel.split('/');
    if parts.next()? != "crates" {
        return None;
    }
    let krate = parts.next()?;
    if parts.next()? != "src" || !CORE_CRATES.contains(&krate) {
        return None;
    }
    let slug = match krate {
        "rizzdb-sync" => "sync",
        "rizzdb-log" => "log",
        "rizzdb-wire" | "rizzdb-lsm" | "rizzdb-store" => "storage",
        "rizzdb-index" => "index-fmt",
        "rizzdb-seg" => "seg-orch",
        "rizzdb-core" => "core",
        "rizzdb-txn" => {
            if SEG_ORCH_FILES.contains(&rel) {
                "seg-orch"
            } else {
                "txn-core"
            }
        }
        "rizzdb-sql" => "sql",
        "rizzdb-funcs" => "exec-core",
        "rizzdb-exec" => {
            if EXEC_SUBQ_FILES.contains(&rel)
                || EXEC_SUBQ_PREFIXES.iter().any(|p| rel.starts_with(p))
            {
                "exec-subq"
            } else {
                "exec-core"
            }
        }
        "rizzdb-query" => "query",
        "rizzdb-server" => {
            if WIRE_COPY_FILES.contains(&rel)
                || WIRE_COPY_PREFIXES.iter().any(|p| rel.starts_with(p))
            {
                "wire-copy"
            } else {
                "server-ops"
            }
        }
        "rizzdb" => "server-ops",
        _ => return None,
    };
    Some(slug)
}

fn evaluate_oracles(root: &Path, sub: &SubsystemDef) -> Result<[&'static str; 7], String> {
    let mut out = [""; 7];
    for (idx, spec) in sub.oracles.iter().enumerate() {
        out[idx] = match spec {
            OracleSpec::Na => "-",
            OracleSpec::Gap => ".",
            OracleSpec::Evidence(paths) => {
                for &p in *paths {
                    if !root.join(p).exists() {
                        return Err(format!(
                            "stale oracle path for subsystem '{}' ({}): {p}",
                            sub.slug, ORACLE_KEYS[idx]
                        ));
                    }
                }
                "Y"
            }
        };
    }
    Ok(out)
}

fn collect_prod_files(root: &Path) -> Result<Vec<(String, &'static str)>, String> {
    let tracked = working_tree_rust_files(root)?;
    let test_set: HashSet<&str> = test_files(&tracked).into_iter().collect();
    let mut out = Vec::new();
    let mut unassigned = Vec::new();
    for rel in &tracked {
        let mut parts = rel.split('/');
        if parts.next() != Some("crates") {
            continue;
        }
        let Some(krate) = parts.next() else {
            continue;
        };
        if !CORE_CRATES.contains(&krate) || parts.next() != Some("src") {
            continue;
        }
        if is_support_file(rel) || test_set.contains(rel.as_str()) {
            continue;
        }
        if let Some(slug) = classify_subsystem(rel) {
            out.push((rel.clone(), slug));
        } else {
            unassigned.push(rel.clone());
        }
    }
    if !unassigned.is_empty() {
        return Err(format!(
            "unassigned core production files: {}",
            unassigned.join(", ")
        ));
    }
    Ok(out)
}

struct SubsystemReport {
    slug: &'static str,
    title: &'static str,
    files: usize,
    file_list: Vec<String>,
    prod_loc: usize,
    big_files: usize,
    max_file_loc: usize,
    max_file_rel: String,
    fns: usize,
    p95_fn_loc: usize,
    fns_gt_100: usize,
    p95_cog: usize,
    fns_high_cog: usize,
    max_ctrl_depth: usize,
    dup_intra_pct: f64,
    dup_cross_pct: f64,
    panics: usize,
    unsafe_cnt: usize,
    disallowed_allows: usize,
    direct_vfs_handles: usize,
    oracles: [&'static str; 7],
    oracle_gaps: usize,
    det_struct: f64,
    top_files: Vec<(String, usize, usize)>,
    top_fns_loc: Vec<(String, String, usize, usize, usize)>,
    top_fns_cog: Vec<(String, String, usize, usize, usize)>,
}

struct FullReport {
    subsystems: Vec<SubsystemReport>,
    top_clone_pairs: Vec<(String, String, usize)>,
}

fn build_report(root: &Path) -> Result<FullReport, String> {
    let prod_files = collect_prod_files(root)?;
    let mut metrics = Vec::with_capacity(prod_files.len());
    for (rel, sub) in &prod_files {
        let text = std::fs::read_to_string(root.join(rel))
            .map_err(|e| format!("cannot read {rel}: {e}"))?;
        let fm = analyze_source(rel, sub, &text).map_err(|e| format!("{rel}: {e}"))?;
        metrics.push(fm);
    }
    let (dup_pcts, top_clone_pairs) = compute_clones(&metrics, SHINGLE_LEN);

    let mut by_sub: BTreeMap<&'static str, Vec<&FileMetrics>> = BTreeMap::new();
    for fm in &metrics {
        by_sub.entry(fm.subsystem).or_default().push(fm);
    }

    let mut subsystems = Vec::with_capacity(SUBSYSTEMS.len());
    for sub in SUBSYSTEMS {
        let fms = by_sub.get(sub.slug).map_or(&[][..], Vec::as_slice);
        let mut file_list: Vec<String> = fms.iter().map(|f| f.rel.clone()).collect();
        file_list.sort();
        let prod_loc: usize = fms.iter().map(|f| f.prod_loc).sum();
        let big_files = fms
            .iter()
            .filter(|f| f.prod_loc > BIG_FILE_THRESHOLD)
            .count();
        let big_file_loc: usize = fms
            .iter()
            .filter(|f| f.prod_loc > BIG_FILE_THRESHOLD)
            .map(|f| f.prod_loc)
            .sum();
        #[allow(clippy::cast_precision_loss)]
        let big_file_loc_share = if prod_loc > 0 {
            big_file_loc as f64 / prod_loc as f64
        } else {
            0.0
        };
        let max_fm = fms.iter().max_by_key(|f| f.prod_loc).copied();

        let mut all_fns: Vec<(String, String, usize, usize, usize)> = Vec::new();
        for f in fms {
            for fm in &f.fns {
                all_fns.push((
                    f.rel.clone(),
                    fm.name.clone(),
                    fm.start_line,
                    fm.loc,
                    fm.cog_complexity,
                ));
            }
        }
        let fn_lengths: Vec<usize> = all_fns.iter().map(|x| x.3).collect();
        let fn_cogs: Vec<usize> = all_fns.iter().map(|x| x.4).collect();
        let p95_fn_loc = percentile(fn_lengths, 95.0);
        let p95_cog = percentile(fn_cogs, 95.0);
        let fns_gt_100 = all_fns.iter().filter(|x| x.3 > LONG_FN_THRESHOLD).count();
        let fns_high_cog = all_fns.iter().filter(|x| x.4 > HIGH_COG_THRESHOLD).count();
        let max_ctrl_depth = fms.iter().map(|f| f.max_ctrl_depth).max().unwrap_or(0);
        let panics: usize = fms.iter().map(|f| f.panics).sum();
        let unsafe_cnt: usize = fms.iter().map(|f| f.unsafe_cnt).sum();
        let disallowed_allows: usize = fms.iter().map(|f| f.disallowed_allows).sum();
        let direct_vfs_handles: usize = fms.iter().map(|f| f.direct_vfs_handles).sum();
        let (dup_intra, dup_cross) = dup_pcts.get(sub.slug).copied().unwrap_or((0.0, 0.0));
        let oracles = evaluate_oracles(root, sub)?;
        let oracle_gaps = oracles.iter().filter(|&&v| v == ".").count();

        let det_struct = compute_det_struct_score(
            prod_loc,
            big_file_loc_share,
            max_fm.map_or(0, |f| f.prod_loc),
            all_fns.len(),
            p95_fn_loc,
            p95_cog,
            fns_high_cog,
            dup_intra,
            dup_cross,
            panics,
            oracle_gaps,
        );

        let mut top_files: Vec<(String, usize, usize)> = fms
            .iter()
            .map(|f| (f.rel.clone(), f.prod_loc, f.panics))
            .collect();
        top_files.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        top_files.truncate(5);

        let mut by_loc = all_fns.clone();
        by_loc.sort_by(|a, b| b.3.cmp(&a.3).then_with(|| a.0.cmp(&b.0)));
        let top_fns_loc = by_loc.into_iter().take(5).collect();

        all_fns.sort_by(|a, b| {
            b.4.cmp(&a.4)
                .then_with(|| b.3.cmp(&a.3))
                .then_with(|| a.0.cmp(&b.0))
        });
        let top_fns_cog = all_fns.into_iter().take(5).collect();

        subsystems.push(SubsystemReport {
            slug: sub.slug,
            title: sub.title,
            files: fms.len(),
            file_list,
            prod_loc,
            big_files,
            max_file_loc: max_fm.map_or(0, |f| f.prod_loc),
            max_file_rel: max_fm.map_or_else(String::new, |f| f.rel.clone()),
            fns: fms.iter().map(|f| f.fns.len()).sum(),
            p95_fn_loc,
            fns_gt_100,
            p95_cog,
            fns_high_cog,
            max_ctrl_depth,
            dup_intra_pct: round1(dup_intra),
            dup_cross_pct: round1(dup_cross),
            panics,
            unsafe_cnt,
            disallowed_allows,
            direct_vfs_handles,
            oracles,
            oracle_gaps,
            det_struct,
            top_files,
            top_fns_loc,
            top_fns_cog,
        });
    }

    Ok(FullReport {
        subsystems,
        top_clone_pairs,
    })
}

/// Fast coverage-only gate: verifies 100% core production file assignment, valid oracle paths,
/// and semantic `DataType`/SQL-clause coverage across generative oracles.
pub(crate) fn check_coverage(root: &Path) -> Result<String, String> {
    let prod_files = collect_prod_files(root)?;
    let mut gaps = 0usize;
    for sub in SUBSYSTEMS {
        let oracles = evaluate_oracles(root, sub)?;
        gaps += oracles.iter().filter(|&&v| v == ".").count();
    }
    let dt_count = oracle_cov::verify_oracle_coverage(root)?;
    Ok(format!(
        "health: ok ({} subsystems, {} core prod files, 0 unassigned, all oracle paths verified, {dt_count} DataTypes covered across oracles, {} open oracle gap(s))\n",
        SUBSYSTEMS.len(),
        prod_files.len(),
        gaps,
    ))
}

/// Full push gate: verifies 100% core file coverage, oracle paths, semantic `DataType`/SQL-clause
/// oracle coverage, and no structural regression against [`RATCHET_REL_PATH`].
pub(crate) fn check_all(root: &Path) -> Result<String, String> {
    let report = build_report(root)?;
    let dt_count = oracle_cov::verify_oracle_coverage(root)?;
    let ratchet_path = root.join(RATCHET_REL_PATH);
    let raw = std::fs::read_to_string(&ratchet_path).map_err(|e| {
        format!(
            "read {}: {e} (run `cargo xtask health --update-baseline` to generate it)",
            ratchet_path.display()
        )
    })?;
    let ratchet = parse_ratchet(&raw)?;
    evaluate_ratchet(&report, &ratchet)?;
    let files: usize = report.subsystems.iter().map(|r| r.files).sum();
    let gaps: usize = report.subsystems.iter().map(|r| r.oracle_gaps).sum();
    Ok(format!(
        "health: ok ({} subsystems, {} core prod files, 0 unassigned, all oracle paths verified, {dt_count} DataTypes covered across oracles, {} open oracle gap(s), ratchet ok vs {RATCHET_REL_PATH})\n",
        report.subsystems.len(),
        files,
        gaps,
    ))
}

pub(crate) fn update_baseline(root: &Path) -> Result<String, String> {
    let ratchet_path = root.join(RATCHET_REL_PATH);
    let tolerance = std::fs::read_to_string(&ratchet_path)
        .ok()
        .and_then(|raw| parse_ratchet(&raw).ok())
        .map_or(DET_STRUCT_TOLERANCE, |r| r.det_struct_tolerance);
    let report = build_report(root)?;
    let encoded = format_ratchet(&report, tolerance)?;
    std::fs::write(&ratchet_path, encoded)
        .map_err(|e| format!("write {}: {e}", ratchet_path.display()))?;
    Ok(format!(
        "health: updated {RATCHET_REL_PATH} ({} subsystems)\n",
        report.subsystems.len()
    ))
}

pub(crate) fn run(root: &Path, mode: HealthMode) -> Result<String, String> {
    match mode {
        HealthMode::Check => check_all(root),
        HealthMode::CheckCoverage => check_coverage(root),
        HealthMode::UpdateBaseline => update_baseline(root),
        HealthMode::Markdown => {
            let report = build_report(root)?;
            format_markdown(&report, None)
        }
        HealthMode::Json => {
            let report = build_report(root)?;
            let mut s = format_json(&report)?;
            s.push('\n');
            Ok(s)
        }
        HealthMode::Subsystem(slug) => {
            let report = build_report(root)?;
            format_markdown(&report, Some(&slug))
        }
    }
}
