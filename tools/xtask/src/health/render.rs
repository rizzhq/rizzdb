//! Markdown, `docs/project/health.md` scorecard, and JSON formatters for `cargo xtask health`.

use super::baseline::{HEALTH_DOC_BEGIN_MARKER, HEALTH_DOC_END_MARKER, HEALTH_DOC_REL_PATH};
use super::clones::fmt_commas;
use super::{CORE_CRATES, FullReport, ORACLE_HEADERS, ORACLE_KEYS, SUBSYSTEMS, SubsystemReport};
use serde_json::{Value as JsonValue, json};
use std::fmt::Write as _;
use std::path::Path;

fn fmt_score_opt(v: Option<f64>) -> String {
    v.map_or_else(|| "—".to_owned(), |s| format!("{s:.1}"))
}

fn fmt_churn(r: &SubsystemReport) -> String {
    match r.review_churn_pct {
        Some(pct) if r.review_due => format!("**{pct:.1}%**"),
        Some(pct) => format!("{pct:.1}%"),
        None if r.reviewed_commit.is_some() => "shallow".to_owned(),
        None => "—".to_owned(),
    }
}

fn fmt_status_cell(r: &SubsystemReport) -> String {
    if r.review_due {
        format!("**{}** · *Review due*", r.status)
    } else {
        format!("**{}**", r.status)
    }
}

fn review_link_from_project_doc(date: Option<&str>, commit: &str, review_doc: &str) -> String {
    let rel = review_doc
        .strip_prefix("docs/")
        .map_or_else(|| review_doc.to_owned(), |rest| format!("../{rest}"));
    match date {
        Some(d) => format!("[{d} (`{commit}`)]({rel})"),
        None => format!("[`{commit}`]({rel})"),
    }
}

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
        "### Subsystem Project Health Report (syn AST + 60-token DRY + Review Freshness)\n"
    );
    if let Some(ref rev) = report.churn_since_override {
        let _ = writeln!(
            out,
            "_Churn measured since `{rev}` (review threshold: {:.0}%)._\n",
            report.review_churn_threshold_pct
        );
    }
    let _ = writeln!(
        out,
        "| Subsystem | Prod LOC | Files (>1.5k) | Max file | fn p95 (>100) | Cog p95 (>25) | Dup intra/cross % | VFS / MemBnd | Oracle gaps | Det-Struct | Sound | Design | Prep | Reviewed | Churn | Status |"
    );
    let _ = writeln!(
        out,
        "| --- | ---: | :---: | --- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | ---: | :---: | ---: | :--- |"
    );
    for r in &rows {
        let max_name = Path::new(&r.max_file_rel)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("-");
        let reviewed_cell = r.reviewed_date.as_deref().unwrap_or("—");
        let _ = writeln!(
            out,
            "| `{}` {} | {} | {} ({}) | {} `{}` | {} ({}) | {} ({}) | {:.1}% / {:.1}% | {} / {} | {} | **{:.1}** | {} | {} | {} | {} | {} | {} |",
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
            r.mem_bounded,
            r.oracle_gaps,
            r.det_struct,
            fmt_score_opt(r.soundness),
            fmt_score_opt(r.design),
            r.prep_findings,
            reviewed_cell,
            fmt_churn(r),
            fmt_status_cell(r),
        );
    }

    if filter.is_none() {
        let tot_loc: usize = rows.iter().map(|r| r.prod_loc).sum();
        let tot_files: usize = rows.iter().map(|r| r.files).sum();
        let tot_big: usize = rows.iter().map(|r| r.big_files).sum();
        let tot_fns100: usize = rows.iter().map(|r| r.fns_gt_100).sum();
        let tot_high_cog: usize = rows.iter().map(|r| r.fns_high_cog).sum();
        let tot_vfs: usize = rows.iter().map(|r| r.direct_vfs_handles).sum();
        let tot_mem_bnd: usize = rows.iter().map(|r| r.mem_bounded).sum();
        let tot_gaps: usize = rows.iter().map(|r| r.oracle_gaps).sum();
        let tot_prep: usize = rows.iter().map(|r| r.prep_findings).sum();
        let _ = writeln!(
            out,
            "| **TOTAL ({} core crates)** | **{}** | **{} ({})** | — | **— ({})** | **— ({})** | — | **{} / {}** | **{}** | — | — | — | **{}** | — | — | — |",
            CORE_CRATES.len(),
            fmt_commas(tot_loc),
            tot_files,
            tot_big,
            tot_fns100,
            tot_high_cog,
            tot_vfs,
            tot_mem_bnd,
            tot_gaps,
            tot_prep,
        );

        let due: Vec<&SubsystemReport> = rows.iter().copied().filter(|r| r.review_due).collect();
        let shallow: Vec<&str> = rows
            .iter()
            .filter(|r| r.review_churn_pct.is_none() && r.reviewed_commit.is_some())
            .map(|r| r.slug)
            .collect();
        let _ = writeln!(
            out,
            "\n### Scoped Review Candidates (churn >= {:.0}%)\n",
            report.review_churn_threshold_pct
        );
        if due.is_empty() {
            let _ = writeln!(
                out,
                "None (all measured subsystems are below the {:.0}% churn threshold).",
                report.review_churn_threshold_pct
            );
        } else {
            for r in &due {
                let pct = r.review_churn_pct.unwrap_or(0.0);
                let lines = r.review_churn_lines.unwrap_or(0);
                let commit = r.reviewed_commit.as_deref().unwrap_or("—");
                let date_part = r
                    .reviewed_date
                    .as_deref()
                    .map_or_else(String::new, |d| format!(", last reviewed {d}"));
                let _ = writeln!(
                    out,
                    "- `{}` ({}): **{pct:.1}%** churn ({} lines) since `{}` (Soundness {}, Design {}{date_part})",
                    r.slug,
                    r.title,
                    fmt_commas(lines),
                    report.churn_since_override.as_deref().unwrap_or(commit),
                    fmt_score_opt(r.soundness),
                    fmt_score_opt(r.design),
                );
            }
        }
        if !shallow.is_empty() {
            let _ = writeln!(
                out,
                "\n_Shallow history note: reviewed commit not in local git history for `{}` — run `git fetch --unshallow` for cumulative review churn, or `cargo xtask health --since <milestone-base-commit>` for milestone-scoped churn._",
                shallow.join("`, `")
            );
        }

        let _ = writeln!(
            out,
            "\n### Oracle Coverage Matrix (`Y` verified, `.` applicable gap, `-` N/A)\n"
        );
        let _ = writeln!(out, "| Subsystem | {} |", ORACLE_HEADERS.join(" | "));
        let _ = writeln!(
            out,
            "| --- | :---: | :---: | :---: | :---: | :---: | :---: | :---: |"
        );
        for r in &rows {
            let _ = writeln!(out, "| `{}` | {} |", r.slug, r.oracles.join(" | "));
        }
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
        if let (Some(commit), Some(doc)) = (r.reviewed_commit.as_deref(), r.review_doc.as_deref()) {
            let date_prefix = r
                .reviewed_date
                .as_deref()
                .map_or_else(String::new, |d| format!("{d} "));
            let _ = writeln!(
                out,
                "\n#### Independent Review Anchor for `{}`\n- Last review: {date_prefix}`{commit}` (`{doc}`), Soundness {}, Design {}, Churn: {}",
                r.slug,
                fmt_score_opt(r.soundness),
                fmt_score_opt(r.design),
                fmt_churn(r),
            );
        }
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

pub(super) fn format_health_doc_section(report: &FullReport) -> String {
    let mut out = String::new();
    let tot_loc: usize = report.subsystems.iter().map(|r| r.prod_loc).sum();
    let tot_gaps: usize = report.subsystems.iter().map(|r| r.oracle_gaps).sum();
    let _ = writeln!(
        out,
        "Measured via `cargo xtask health` (`syn` AST + 60-token DRY; `{}` core prod LOC, `{tot_gaps}` open oracle gaps), paired with independent blind review calibrations in [`docs/project/health-baseline.json`](health-baseline.json) and deferred debt in [Code & Architectural Findings](code-findings.md). Run `cargo xtask health` or `cargo xtask health --since <milestone-base>` for live per-subsystem review churn.\n",
        fmt_commas(tot_loc),
    );
    let _ = writeln!(
        out,
        "| Subsystem | Prod LOC | Files (>1.5k) | fn p95 (>100) | Cog p95 (>25) | Dup intra/cross | VFS / MemBnd | Oracle gaps | `Det-Struct` | `Soundness` | `Design` | Prep | Last review | Status |"
    );
    let _ = writeln!(
        out,
        "| --- | ---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | ---: | :---: | :--- |"
    );
    for r in &report.subsystems {
        let rev_cell = match (r.reviewed_commit.as_deref(), r.review_doc.as_deref()) {
            (Some(commit), Some(doc)) => {
                review_link_from_project_doc(r.reviewed_date.as_deref(), commit, doc)
            }
            (Some(commit), None) => match r.reviewed_date.as_deref() {
                Some(d) => format!("{d} (`{commit}`)"),
                None => format!("`{commit}`"),
            },
            _ => "—".to_owned(),
        };
        let _ = writeln!(
            out,
            "| `{}` {} | {} | {} ({}) | {} ({}) | {} ({}) | {:.1}% / {:.1}% | {} / {} | {} | **{:.1}** | **{}** | **{}** | {} | {} | **{}** |",
            r.slug,
            r.title,
            fmt_commas(r.prod_loc),
            r.files,
            r.big_files,
            r.p95_fn_loc,
            r.fns_gt_100,
            r.p95_cog,
            r.fns_high_cog,
            r.dup_intra_pct,
            r.dup_cross_pct,
            r.direct_vfs_handles,
            r.mem_bounded,
            r.oracle_gaps,
            r.det_struct,
            fmt_score_opt(r.soundness),
            fmt_score_opt(r.design),
            r.prep_findings,
            rev_cell,
            r.status,
        );
    }

    if !report.top_clone_pairs.is_empty() {
        let _ = writeln!(
            out,
            "\n### Top Measured DRY Clone Pairs (60-token normalized shingles)\n"
        );
        let _ = writeln!(out, "| File A | File B | Shared shingles |");
        let _ = writeln!(out, "| --- | --- | ---: |");
        for (a, b, c) in report.top_clone_pairs.iter().take(7) {
            let _ = writeln!(out, "| `{a}` | `{b}` | {} |", fmt_commas(*c));
        }
    }
    out
}

pub(super) fn replace_generated_section(doc: &str, generated: &str) -> Result<String, String> {
    let Some(begin_pos) = doc.find(HEALTH_DOC_BEGIN_MARKER) else {
        return Err(format!(
            "{HEALTH_DOC_REL_PATH} is missing `{HEALTH_DOC_BEGIN_MARKER}`"
        ));
    };
    let after_begin = begin_pos + HEALTH_DOC_BEGIN_MARKER.len();
    let Some(end_rel) = doc[after_begin..].find(HEALTH_DOC_END_MARKER) else {
        return Err(format!(
            "{HEALTH_DOC_REL_PATH} is missing `{HEALTH_DOC_END_MARKER}`"
        ));
    };
    let end_pos = after_begin + end_rel;
    let mut out = String::with_capacity(doc.len() + generated.len());
    out.push_str(&doc[..after_begin]);
    out.push('\n');
    out.push_str(generated.trim_end());
    out.push('\n');
    out.push_str(&doc[end_pos..]);
    Ok(out)
}

pub(super) fn format_json(report: &FullReport) -> Result<String, String> {
    let subs: Vec<JsonValue> = report
        .subsystems
        .iter()
        .map(|r| {
            let mut oracles = serde_json::Map::new();
            for (k, v) in ORACLE_KEYS.iter().zip(r.oracles.iter()) {
                oracles.insert((*k).to_owned(), json!(v));
            }
            json!({
                "slug": r.slug,
                "title": r.title,
                "files": r.files,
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
                "mem_bounded": r.mem_bounded,
                "oracles": oracles,
                "oracle_gaps": r.oracle_gaps,
                "det_struct": r.det_struct,
                "prep_findings": r.prep_findings,
                "soundness": r.soundness,
                "design": r.design,
                "reviewed_date": r.reviewed_date,
                "reviewed_commit": r.reviewed_commit,
                "review_doc": r.review_doc,
                "review_churn_lines": r.review_churn_lines,
                "review_churn_pct": r.review_churn_pct,
                "review_due": r.review_due,
                "status": r.status,
            })
        })
        .collect();
    let pairs: Vec<JsonValue> = report
        .top_clone_pairs
        .iter()
        .map(|(a, b, c)| json!({"file_a": a, "file_b": b, "shared_shingles": c}))
        .collect();
    let review_candidates: Vec<&str> = report
        .subsystems
        .iter()
        .filter(|r| r.review_due)
        .map(|r| r.slug)
        .collect();
    let payload = json!({
        "review_churn_threshold_pct": report.review_churn_threshold_pct,
        "churn_since_override": report.churn_since_override,
        "review_candidates": review_candidates,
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
            "mem_bounded": report.subsystems.iter().map(|r| r.mem_bounded).sum::<usize>(),
            "oracle_gaps": report.subsystems.iter().map(|r| r.oracle_gaps).sum::<usize>(),
            "prep_findings": report.subsystems.iter().map(|r| r.prep_findings).sum::<usize>(),
        },
    });
    serde_json::to_string_pretty(&payload).map_err(|e| format!("json serialize: {e}"))
}
