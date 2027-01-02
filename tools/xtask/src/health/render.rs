//! Markdown and JSON formatters for `cargo xtask health`.

use super::clones::fmt_commas;
use super::{
    CORE_CRATES, CRATE_DEFAULTS, FILE_OVERRIDES, FullReport, PREFIX_OVERRIDES, SUBSYSTEMS,
    SubsystemReport,
};
use serde_json::{Value as JsonValue, json};
use std::fmt::Write as _;
use std::path::Path;

pub(super) fn format_markdown(report: &FullReport, filter: Option<&str>) -> Result<String, String> {
    let rows: Vec<&SubsystemReport> = match filter {
        Some(slug) => {
            let matched: Vec<_> = report
                .subsystems
                .iter()
                .filter(|r| r.slug == slug)
                .collect();
            if matched.is_empty() {
                let valid: Vec<_> = SUBSYSTEMS.iter().map(|s| s.slug).collect();
                return Err(format!(
                    "unknown subsystem '{slug}' (valid: {})",
                    valid.join(", ")
                ));
            }
            matched
        }
        None => report.subsystems.iter().collect(),
    };

    let mut out = String::new();
    let _ = writeln!(
        out,
        "### Subsystem Structural Health Report (syn AST + 60-token DRY)\n"
    );
    let _ = writeln!(
        out,
        "| Subsystem | Prod LOC | Files (>1.5k) | Max file | fn p95 (>100) | Cog p95 (>25) | Dup intra/cross % | VFS | Det-Struct |"
    );
    let _ = writeln!(
        out,
        "| --- | ---: | :---: | --- | :---: | :---: | :---: | :---: | :---: |"
    );
    for r in &rows {
        let max_name = Path::new(&r.max_file_rel)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("-");
        let _ = writeln!(
            out,
            "| `{}` {} | {} | {} ({}) | {} `{}` | {} ({}) | {} ({}) | {:.1}% / {:.1}% | {} | **{:.1}** |",
            r.slug,
            r.title,
            fmt_commas(r.prod_loc),
            r.files,
            r.big_files,
            fmt_commas(r.max_file_loc),
            max_name,
            r.p95_fn_loc,
            r.fns_gt_100,
            r.p95_cog,
            r.fns_high_cog,
            r.dup_intra_pct,
            r.dup_cross_pct,
            r.direct_vfs_handles,
            r.det_struct,
        );
    }

    if filter.is_none() {
        let tot_loc: usize = rows.iter().map(|r| r.prod_loc).sum();
        let tot_files: usize = rows.iter().map(|r| r.files).sum();
        let tot_big: usize = rows.iter().map(|r| r.big_files).sum();
        let tot_fns100: usize = rows.iter().map(|r| r.fns_gt_100).sum();
        let tot_high_cog: usize = rows.iter().map(|r| r.fns_high_cog).sum();
        let tot_vfs: usize = rows.iter().map(|r| r.direct_vfs_handles).sum();
        let _ = writeln!(
            out,
            "| **TOTAL ({} core crates)** | **{}** | **{} ({})** | — | **— ({})** | **— ({})** | — | **{}** | — |",
            CORE_CRATES.len(),
            fmt_commas(tot_loc),
            tot_files,
            tot_big,
            tot_fns100,
            tot_high_cog,
            tot_vfs,
        );

        if !report.top_clone_pairs.is_empty() {
            let _ = writeln!(
                out,
                "\n### Top Duplicated Production File Pairs (60-token normalized shingles)\n"
            );
            let _ = writeln!(out, "| File A | File B | Shared shingles |");
            let _ = writeln!(out, "| --- | --- | ---: |");
            for (a, b, c) in &report.top_clone_pairs {
                let _ = writeln!(out, "| `{a}` | `{b}` | {} |", fmt_commas(*c));
            }
        }
    } else if let Some(r) = rows.first() {
        let _ = writeln!(out, "\n#### Largest production files in `{}`", r.slug);
        for (rel, loc, panics) in &r.top_files {
            let _ = writeln!(
                out,
                "- `{rel}` — {} LOC ({panics} panic/unwrap sites)",
                fmt_commas(*loc)
            );
        }
        let _ = writeln!(
            out,
            "\n#### Highest cognitive-complexity functions in `{}`",
            r.slug
        );
        for (rel, name, line, loc, cog) in &r.top_fns_cog {
            let _ = writeln!(out, "- `{rel}:{line}` `{name}` — cog={cog}, {loc} LOC");
        }
        let _ = writeln!(out, "\n#### Longest production functions in `{}`", r.slug);
        for (rel, name, line, loc, cog) in &r.top_fns_loc {
            let _ = writeln!(out, "- `{rel}:{line}` `{name}` — {loc} LOC (cog={cog})");
        }
    }
    Ok(out)
}

pub(super) fn format_json(report: &FullReport) -> Result<String, String> {
    let subs: Vec<JsonValue> = report
        .subsystems
        .iter()
        .map(|r| {
            json!({
                "slug": r.slug,
                "title": r.title,
                "files": r.files,
                "file_list": r.file_list,
                "prod_loc": r.prod_loc,
                "big_files": r.big_files,
                "max_file_loc": r.max_file_loc,
                "max_file_rel": r.max_file_rel,
                "fns": r.fns,
                "p95_fn_loc": r.p95_fn_loc,
                "fns_gt_100": r.fns_gt_100,
                "p95_cog": r.p95_cog,
                "fns_high_cog": r.fns_high_cog,
                "max_ctrl_depth": r.max_ctrl_depth,
                "dup_intra_pct": r.dup_intra_pct,
                "dup_cross_pct": r.dup_cross_pct,
                "panics": r.panics,
                "unsafe": r.unsafe_cnt,
                "disallowed_allows": r.disallowed_allows,
                "direct_vfs_handles": r.direct_vfs_handles,
                "det_struct": r.det_struct,
            })
        })
        .collect();
    let pairs: Vec<JsonValue> = report
        .top_clone_pairs
        .iter()
        .map(|(a, b, c)| json!({"file_a": a, "file_b": b, "shared_shingles": c}))
        .collect();
    let crate_defaults: serde_json::Map<String, JsonValue> = CRATE_DEFAULTS
        .iter()
        .map(|&(k, v)| (k.to_owned(), json!(v)))
        .collect();
    let prefix_overrides: Vec<JsonValue> = PREFIX_OVERRIDES
        .iter()
        .map(|&(p, s)| json!([p, s]))
        .collect();
    let file_overrides: serde_json::Map<String, JsonValue> = FILE_OVERRIDES
        .iter()
        .map(|&(p, s)| (p.to_owned(), json!(s)))
        .collect();
    let payload = json!({
        "core_crates": CORE_CRATES.len(),
        "classification": {
            "crate_defaults": crate_defaults,
            "prefix_overrides": prefix_overrides,
            "file_overrides": file_overrides,
        },
        "subsystems": subs,
        "top_clone_pairs": pairs,
        "totals": {
            "files": report.subsystems.iter().map(|r| r.files).sum::<usize>(),
            "prod_loc": report.subsystems.iter().map(|r| r.prod_loc).sum::<usize>(),
            "big_files": report.subsystems.iter().map(|r| r.big_files).sum::<usize>(),
            "fns": report.subsystems.iter().map(|r| r.fns).sum::<usize>(),
            "fns_gt_100": report.subsystems.iter().map(|r| r.fns_gt_100).sum::<usize>(),
            "fns_high_cog": report.subsystems.iter().map(|r| r.fns_high_cog).sum::<usize>(),
            "panics": report.subsystems.iter().map(|r| r.panics).sum::<usize>(),
            "unsafe": report.subsystems.iter().map(|r| r.unsafe_cnt).sum::<usize>(),
            "disallowed_allows": report.subsystems.iter().map(|r| r.disallowed_allows).sum::<usize>(),
            "direct_vfs_handles": report.subsystems.iter().map(|r| r.direct_vfs_handles).sum::<usize>(),
        },
    });
    serde_json::to_string_pretty(&payload).map_err(|e| format!("json serialize: {e}"))
}
