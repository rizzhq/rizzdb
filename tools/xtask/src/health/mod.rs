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

pub(super) const CRATE_DEFAULTS: &[(&str, &str)] = &[
    ("rizzdb-wire", "storage-and-wal"),
    ("rizzdb-lsm", "storage-and-wal"),
    ("rizzdb-store", "storage-and-wal"),
    ("rizzdb-log", "storage-and-wal"),
    ("rizzdb-sync", "mvcc-and-transactions"),
    ("rizzdb-txn", "mvcc-and-transactions"),
    ("rizzdb-index", "indexes-and-segments"),
    ("rizzdb-seg", "indexes-and-segments"),
    ("rizzdb-sql", "sql-and-types"),
    ("rizzdb-funcs", "query-execution"),
    ("rizzdb-exec", "query-execution"),
    ("rizzdb-query", "query-execution"),
    ("rizzdb-server", "server-and-security"),
    ("rizzdb", "server-and-security"),
    ("rizzdb-core", "crates-and-errors"),
];

pub(super) const PREFIX_OVERRIDES: &[(&str, &str)] = &[
    ("crates/rizzdb-core/src/memory/", "memory-and-io"),
    ("crates/rizzdb-lsm/src/slab_cache/", "memory-and-io"),
    ("crates/rizzdb-log/src/vfs/", "memory-and-io"),
    ("crates/rizzdb-core/src/types/", "sql-and-types"),
    ("crates/rizzdb-core/src/json/", "sql-and-types"),
    ("crates/rizzdb-core/src/schema/", "sql-and-types"),
    ("crates/rizzdb-txn/src/seg_store/", "indexes-and-segments"),
];

pub(super) const FILE_OVERRIDES: &[(&str, &str)] = &[
    ("crates/rizzdb-core/src/query_memory.rs", "memory-and-io"),
    ("crates/rizzdb-core/src/profile.rs", "memory-and-io"),
    ("crates/rizzdb-log/src/vfs.rs", "memory-and-io"),
    ("crates/rizzdb-log/src/file_pool.rs", "memory-and-io"),
    ("crates/rizzdb-core/src/array.rs", "sql-and-types"),
    ("crates/rizzdb-core/src/array_val.rs", "sql-and-types"),
    ("crates/rizzdb-core/src/ast.rs", "sql-and-types"),
    ("crates/rizzdb-core/src/bands.rs", "sql-and-types"),
    ("crates/rizzdb-core/src/key.rs", "sql-and-types"),
    ("crates/rizzdb-core/src/like.rs", "sql-and-types"),
    ("crates/rizzdb-core/src/range.rs", "sql-and-types"),
    ("crates/rizzdb-core/src/scalar_op.rs", "sql-and-types"),
    ("crates/rizzdb-core/src/semantics.rs", "sql-and-types"),
    ("crates/rizzdb-core/src/sql_ident.rs", "sql-and-types"),
    ("crates/rizzdb-core/src/value.rs", "sql-and-types"),
    (
        "crates/rizzdb-txn/src/bitmap_segments.rs",
        "indexes-and-segments",
    ),
    (
        "crates/rizzdb-txn/src/json_bitmap.rs",
        "indexes-and-segments",
    ),
    ("crates/rizzdb-txn/src/fts.rs", "indexes-and-segments"),
    ("crates/rizzdb-txn/src/index.rs", "indexes-and-segments"),
    (
        "crates/rizzdb-txn/src/index/read.rs",
        "indexes-and-segments",
    ),
    ("crates/rizzdb-txn/src/facets.rs", "indexes-and-segments"),
    ("crates/rizzdb-txn/src/recovery.rs", "indexes-and-segments"),
    (
        "crates/rizzdb-txn/src/verify/mod.rs",
        "indexes-and-segments",
    ),
    (
        "crates/rizzdb-txn/src/verify/cross.rs",
        "indexes-and-segments",
    ),
    (
        "crates/rizzdb-txn/src/verify/offline.rs",
        "indexes-and-segments",
    ),
];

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

struct SubsystemDef {
    slug: &'static str,
    title: &'static str,
}

const SUBSYSTEMS: &[SubsystemDef] = &[
    SubsystemDef {
        slug: "storage-and-wal",
        title: "Storage & WAL",
    },
    SubsystemDef {
        slug: "mvcc-and-transactions",
        title: "MVCC & Transactions",
    },
    SubsystemDef {
        slug: "indexes-and-segments",
        title: "Indexes & Derived Segments",
    },
    SubsystemDef {
        slug: "memory-and-io",
        title: "Memory & I/O",
    },
    SubsystemDef {
        slug: "sql-and-types",
        title: "SQL & Type System",
    },
    SubsystemDef {
        slug: "query-execution",
        title: "Query Execution",
    },
    SubsystemDef {
        slug: "server-and-security",
        title: "Server & Security",
    },
    SubsystemDef {
        slug: "crates-and-errors",
        title: "Crates, Errors & Foundation",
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
    if let Some((_, slug)) = FILE_OVERRIDES.iter().find(|&&(path, _)| path == rel) {
        return Some(slug);
    }
    if let Some((_, slug)) = PREFIX_OVERRIDES
        .iter()
        .find(|&&(prefix, _)| rel.starts_with(prefix))
    {
        return Some(slug);
    }
    CRATE_DEFAULTS
        .iter()
        .find(|&&(c, _)| c == krate)
        .map(|&(_, slug)| slug)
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

/// Fast coverage-only gate: verifies 100% core production file assignment and
/// semantic `DataType`/SQL-clause coverage across generative oracles.
pub(crate) fn check_coverage(root: &Path) -> Result<String, String> {
    let prod_files = collect_prod_files(root)?;
    let dt_count = oracle_cov::verify_oracle_coverage(root)?;
    Ok(format!(
        "health: ok ({} subsystems, {} core prod files, 0 unassigned, {dt_count} DataTypes covered across oracles)\n",
        SUBSYSTEMS.len(),
        prod_files.len(),
    ))
}

/// Full push gate: verifies 100% core file coverage, semantic `DataType`/SQL-clause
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
    Ok(format!(
        "health: ok ({} subsystems, {} core prod files, 0 unassigned, {dt_count} DataTypes covered across oracles, ratchet ok vs {RATCHET_REL_PATH})\n",
        report.subsystems.len(),
        files,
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
