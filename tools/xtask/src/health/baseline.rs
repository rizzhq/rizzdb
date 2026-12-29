//! Baseline parsing, review-churn computation, `Prep on touch` counting, and CI ratchet.

use super::{BIG_FILE_THRESHOLD, FullReport, classify_subsystem, is_support_file};
use serde_json::{Value as JsonValue, json};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::process::Command;

pub(super) const BASELINE_REL_PATH: &str = "docs/project/health-baseline.json";
pub(super) const HEALTH_DOC_REL_PATH: &str = "docs/project/health.md";
const CODE_FINDINGS_REL_PATH: &str = "docs/project/code-findings.md";
pub(super) const HEALTH_DOC_BEGIN_MARKER: &str = "<!-- BEGIN GENERATED SUBSYSTEM SCORECARD -->";
pub(super) const HEALTH_DOC_END_MARKER: &str = "<!-- END GENERATED SUBSYSTEM SCORECARD -->";
pub(super) const DET_STRUCT_TOLERANCE: f64 = 0.2;
pub(super) const DEFAULT_REVIEW_CHURN_THRESHOLD_PCT: f64 = 25.0;

#[derive(Clone, Debug, PartialEq)]
pub(super) struct BaselineEntry {
    pub(super) det_struct: f64,
    pub(super) big_files: usize,
    pub(super) direct_vfs_handles: usize,
    pub(super) mem_bounded: usize,
    pub(super) soundness: f64,
    pub(super) design: f64,
    pub(super) reviewed_date: String,
    pub(super) reviewed_commit: String,
    pub(super) review_doc: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct BaselineFile {
    pub(super) det_struct_tolerance: f64,
    pub(super) review_churn_threshold_pct: f64,
    pub(super) subsystems: BTreeMap<String, BaselineEntry>,
}

pub(super) fn derive_status(
    soundness: Option<f64>,
    design: Option<f64>,
    det_struct: f64,
    prep_findings: usize,
) -> &'static str {
    if let (Some(s), Some(d)) = (soundness, design) {
        if s < 6.0 && d < 5.5 {
            "Rewrite"
        } else if s < 7.0 {
            "Harden"
        } else if d < 7.0 || det_struct < 5.5 || prep_findings > 0 {
            "Prep on touch"
        } else {
            "Healthy"
        }
    } else if det_struct < 5.5 || prep_findings > 0 {
        "Prep on touch"
    } else {
        "Healthy"
    }
}

pub(super) fn parse_prep_findings(raw: &str) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    let mut in_prep = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if let Some(heading) = trimmed.strip_prefix("## ") {
            in_prep = heading.trim() == "Prep on touch";
            continue;
        }
        if !in_prep {
            continue;
        }
        let Some(rest) = line.strip_prefix("- ") else {
            continue;
        };
        if let Some(open) = rest.find('[')
            && let Some(close_rel) = rest[open + 1..].find(']')
        {
            let slug = rest[open + 1..open + 1 + close_rel].trim();
            if !slug.is_empty() {
                *counts.entry(slug.to_owned()).or_insert(0) += 1;
            }
        }
    }
    counts
}

pub(super) fn load_prep_findings(root: &Path) -> BTreeMap<String, usize> {
    let path = root.join(CODE_FINDINGS_REL_PATH);
    std::fs::read_to_string(path)
        .map(|raw| parse_prep_findings(&raw))
        .unwrap_or_default()
}

fn is_test_only_path(rel: &str, test_set: &HashSet<&str>) -> bool {
    if test_set.contains(rel) {
        return true;
    }
    rel.contains("/tests/")
        || rel.ends_with("_tests.rs")
        || rel.ends_with("_test.rs")
        || rel.ends_with("/tests.rs")
        || rel.ends_with("/test.rs")
}

fn classify_prod_diff_path(rel: &str, test_set: &HashSet<&str>) -> Option<&'static str> {
    if !rel.ends_with(".rs") || is_support_file(rel) || is_test_only_path(rel, test_set) {
        return None;
    }
    classify_subsystem(rel)
}

/// Parses `git diff --numstat -z -M` output into changed line counts (`sum(max(add, del))`)
/// per core subsystem.
pub(super) fn parse_git_numstat_z(
    bytes: &[u8],
    test_set: &HashSet<&str>,
) -> BTreeMap<&'static str, usize> {
    let mut out = BTreeMap::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let Some(nul_rel) = bytes[i..].iter().position(|&b| b == 0) else {
            break;
        };
        let entry = &bytes[i..i + nul_rel];
        i += nul_rel + 1;
        if entry.is_empty() {
            continue;
        }
        let Ok(header) = std::str::from_utf8(entry) else {
            continue;
        };
        let mut parts = header.splitn(3, '\t');
        let (Some(add_s), Some(del_s), Some(path_part)) =
            (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let (old_path, new_path) = if path_part.is_empty() {
            // Rename/copy record: followed by two NUL-terminated paths (old, then new).
            let Some(old_end) = bytes[i..].iter().position(|&b| b == 0) else {
                break;
            };
            let old = std::str::from_utf8(&bytes[i..i + old_end]).unwrap_or("");
            i += old_end + 1;
            let Some(new_end) = bytes[i..].iter().position(|&b| b == 0) else {
                break;
            };
            let new = std::str::from_utf8(&bytes[i..i + new_end]).unwrap_or("");
            i += new_end + 1;
            (Some(old), new)
        } else {
            (None, path_part)
        };
        let (Ok(added), Ok(deleted)) = (add_s.parse::<usize>(), del_s.parse::<usize>()) else {
            continue;
        };
        let changed = added.max(deleted);
        if changed == 0 {
            continue;
        }
        let slug = classify_prod_diff_path(new_path, test_set)
            .or_else(|| old_path.and_then(|p| classify_prod_diff_path(p, test_set)));
        if let Some(slug) = slug {
            *out.entry(slug).or_insert(0) += changed;
        }
    }
    out
}

pub(super) fn git_churn_by_subsystem(
    root: &Path,
    rev: &str,
    test_set: &HashSet<&str>,
    strict: bool,
) -> Result<Option<BTreeMap<&'static str, usize>>, String> {
    let verify = Command::new("git")
        .arg("-C")
        .arg(root)
        .arg("cat-file")
        .arg("-e")
        .arg(format!("{rev}^{{commit}}"))
        .output()
        .map_err(|e| format!("git cat-file failed: {e}"))?;
    if !verify.status.success() {
        if strict {
            return Err(format!(
                "git revision `{rev}` is not present in local history (fetch more history or pass a reachable commit)"
            ));
        }
        return Ok(None);
    }
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "diff",
            "--numstat",
            "-z",
            "-M",
            &format!("{rev}..HEAD"),
            "--",
            "crates",
        ])
        .output()
        .map_err(|e| format!("git diff --numstat failed: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if strict {
            return Err(format!("git diff {rev}..HEAD failed: {}", stderr.trim()));
        }
        return Ok(None);
    }
    Ok(Some(parse_git_numstat_z(&output.stdout, test_set)))
}

pub(super) fn load_optional_baseline(root: &Path) -> Result<Option<BaselineFile>, String> {
    let path = root.join(BASELINE_REL_PATH);
    if !path.is_file() {
        return Ok(None);
    }
    let raw =
        std::fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
    parse_baseline(&raw).map(Some)
}

fn parse_baseline_usize(
    obj: &serde_json::Map<String, JsonValue>,
    slug: &str,
    field: &str,
) -> Result<usize, String> {
    let raw = obj
        .get(field)
        .and_then(JsonValue::as_u64)
        .ok_or_else(|| format!("{BASELINE_REL_PATH}: `{slug}` missing integer `{field}`"))?;
    usize::try_from(raw).map_err(|_| format!("{BASELINE_REL_PATH}: `{slug}` `{field}` overflow"))
}

fn parse_baseline_score(
    obj: &serde_json::Map<String, JsonValue>,
    slug: &str,
    field: &str,
    min: f64,
    max: f64,
) -> Result<f64, String> {
    let val = obj
        .get(field)
        .and_then(JsonValue::as_f64)
        .ok_or_else(|| format!("{BASELINE_REL_PATH}: `{slug}` missing numeric `{field}`"))?;
    if !val.is_finite() || val < min || val > max {
        return Err(format!(
            "{BASELINE_REL_PATH}: `{slug}` `{field}` ({val}) must be in {min:.1}..={max:.1}"
        ));
    }
    Ok(val)
}

fn parse_baseline_str(
    obj: &serde_json::Map<String, JsonValue>,
    slug: &str,
    field: &str,
) -> Result<String, String> {
    let s = obj
        .get(field)
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            format!("{BASELINE_REL_PATH}: `{slug}` missing non-empty string `{field}`")
        })?;
    Ok(s.to_owned())
}

fn is_iso_date(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b[..4].iter().all(u8::is_ascii_digit)
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[8..10].iter().all(u8::is_ascii_digit)
}

pub(super) fn parse_baseline(raw: &str) -> Result<BaselineFile, String> {
    let parsed: JsonValue =
        serde_json::from_str(raw).map_err(|e| format!("parse {BASELINE_REL_PATH}: {e}"))?;
    let det_struct_tolerance = parsed
        .get("det_struct_tolerance")
        .and_then(JsonValue::as_f64)
        .unwrap_or(DET_STRUCT_TOLERANCE);
    if !det_struct_tolerance.is_finite() || det_struct_tolerance < 0.0 {
        return Err(format!(
            "{BASELINE_REL_PATH}: invalid `det_struct_tolerance` ({det_struct_tolerance})"
        ));
    }
    let review_churn_threshold_pct = parsed
        .get("review_churn_threshold_pct")
        .and_then(JsonValue::as_f64)
        .unwrap_or(DEFAULT_REVIEW_CHURN_THRESHOLD_PCT);
    if !review_churn_threshold_pct.is_finite()
        || review_churn_threshold_pct <= 0.0
        || review_churn_threshold_pct > 100.0
    {
        return Err(format!(
            "{BASELINE_REL_PATH}: `review_churn_threshold_pct` ({review_churn_threshold_pct}) must be in (0, 100]"
        ));
    }
    let subs = parsed
        .get("subsystems")
        .and_then(JsonValue::as_object)
        .ok_or_else(|| format!("{BASELINE_REL_PATH}: missing \"subsystems\" object"))?;
    let mut out = BTreeMap::new();
    for (slug, val) in subs {
        let obj = val
            .as_object()
            .ok_or_else(|| format!("{BASELINE_REL_PATH}: subsystem `{slug}` must be an object"))?;
        let det_struct = parse_baseline_score(obj, slug, "det_struct", 0.0, 10.0)?;
        let big_files = parse_baseline_usize(obj, slug, "big_files")?;
        let direct_vfs_handles = parse_baseline_usize(obj, slug, "direct_vfs_handles")?;
        let mem_bounded = parse_baseline_usize(obj, slug, "mem_bounded")?;
        let soundness = parse_baseline_score(obj, slug, "soundness", 1.0, 10.0)?;
        let design = parse_baseline_score(obj, slug, "design", 1.0, 10.0)?;
        let reviewed_date = parse_baseline_str(obj, slug, "reviewed_date")?;
        if !is_iso_date(&reviewed_date) {
            return Err(format!(
                "{BASELINE_REL_PATH}: `{slug}` `reviewed_date` ({reviewed_date:?}) must be YYYY-MM-DD"
            ));
        }
        let reviewed_commit = parse_baseline_str(obj, slug, "reviewed_commit")?;
        if !(7..=40).contains(&reviewed_commit.len())
            || !reviewed_commit.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(format!(
                "{BASELINE_REL_PATH}: `{slug}` `reviewed_commit` ({reviewed_commit:?}) must be 7-40 hex chars"
            ));
        }
        let review_doc = parse_baseline_str(obj, slug, "review_doc")?;
        out.insert(
            slug.clone(),
            BaselineEntry {
                det_struct,
                big_files,
                direct_vfs_handles,
                mem_bounded,
                soundness,
                design,
                reviewed_date,
                reviewed_commit,
                review_doc,
            },
        );
    }
    Ok(BaselineFile {
        det_struct_tolerance,
        review_churn_threshold_pct,
        subsystems: out,
    })
}

pub(super) fn format_baseline(
    report: &FullReport,
    existing: &BaselineFile,
) -> Result<String, String> {
    let mut subs = serde_json::Map::new();
    for r in &report.subsystems {
        let prev = existing.subsystems.get(r.slug).ok_or_else(|| {
            format!(
                "{BASELINE_REL_PATH}: missing review metadata for `{}` — seed soundness/design/reviewed_date/reviewed_commit/review_doc before running --update-baseline",
                r.slug
            )
        })?;
        subs.insert(
            r.slug.to_owned(),
            json!({
                "big_files": r.big_files,
                "design": prev.design,
                "det_struct": r.det_struct,
                "direct_vfs_handles": r.direct_vfs_handles,
                "mem_bounded": r.mem_bounded,
                "review_doc": prev.review_doc,
                "reviewed_commit": prev.reviewed_commit,
                "reviewed_date": prev.reviewed_date,
                "soundness": prev.soundness,
            }),
        );
    }
    let payload = json!({
        "det_struct_tolerance": existing.det_struct_tolerance,
        "review_churn_threshold_pct": existing.review_churn_threshold_pct,
        "subsystems": subs,
    });
    let mut s = serde_json::to_string_pretty(&payload)
        .map_err(|e| format!("baseline json serialize: {e}"))?;
    s.push('\n');
    Ok(s)
}

pub(super) fn evaluate_ratchet(
    report: &FullReport,
    baseline: &BaselineFile,
    root: Option<&Path>,
) -> Result<(), String> {
    let mut violations = Vec::new();
    let mut seen = HashSet::new();
    let tol = baseline.det_struct_tolerance;
    for r in &report.subsystems {
        seen.insert(r.slug);
        let Some(base) = baseline.subsystems.get(r.slug) else {
            violations.push(format!("- `{}` missing from {BASELINE_REL_PATH}", r.slug));
            continue;
        };
        if let Some(root) = root
            && !root.join(&base.review_doc).is_file()
        {
            violations.push(format!(
                "- `{}` review_doc `{}` does not exist",
                r.slug, base.review_doc
            ));
        }
        if r.det_struct + tol + 1e-9 < base.det_struct {
            violations.push(format!(
                "- `{}` Det-Struct regressed: {:.1} < {:.1} (baseline {:.1}, max drop {:.1})",
                r.slug,
                r.det_struct,
                base.det_struct - tol,
                base.det_struct,
                tol,
            ));
        }
        if r.big_files > base.big_files {
            violations.push(format!(
                "- `{}` files >{} LOC grew: {} -> {} (largest: `{}` at {} LOC)",
                r.slug,
                BIG_FILE_THRESHOLD,
                base.big_files,
                r.big_files,
                r.max_file_rel,
                r.max_file_loc,
            ));
        }
        if r.direct_vfs_handles > base.direct_vfs_handles {
            violations.push(format!(
                "- `{}` direct VFS handles grew: {} -> {} (route reads through FilePool instead of vfs.open_read())",
                r.slug, base.direct_vfs_handles, r.direct_vfs_handles,
            ));
        }
        if r.mem_bounded > base.mem_bounded {
            violations.push(format!(
                "- `{}` `// mem-bounded:` markers grew: {} -> {} (use Tracked*/Accounting* or explicit clamps instead of escape-hatch comments)",
                r.slug, base.mem_bounded, r.mem_bounded,
            ));
        }
    }
    for slug in baseline.subsystems.keys() {
        if !seen.contains(slug.as_str()) {
            violations.push(format!(
                "- `{slug}` in {BASELINE_REL_PATH} does not match any subsystem"
            ));
        }
    }
    if violations.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "structural health ratchet failed against {BASELINE_REL_PATH}:\n{}\nsplit/simplify the regression or run `cargo xtask health --update-baseline` with justification",
            violations.join("\n")
        ))
    }
}
