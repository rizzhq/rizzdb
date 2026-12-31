//! Deterministic structural health ratchet parsing and CI regression check.

use super::{BIG_FILE_THRESHOLD, FullReport};
use serde_json::{Value as JsonValue, json};
use std::collections::{BTreeMap, HashSet};

pub(super) const RATCHET_REL_PATH: &str = "tools/xtask/health-ratchet.json";
pub(super) const DET_STRUCT_TOLERANCE: f64 = 0.2;

#[derive(Clone, Debug, PartialEq)]
pub(super) struct RatchetEntry {
    pub(super) det_struct: f64,
    pub(super) big_files: usize,
    pub(super) direct_vfs_handles: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct RatchetFile {
    pub(super) det_struct_tolerance: f64,
    pub(super) subsystems: BTreeMap<String, RatchetEntry>,
}

fn parse_usize(
    obj: &serde_json::Map<String, JsonValue>,
    slug: &str,
    field: &str,
) -> Result<usize, String> {
    let raw = obj
        .get(field)
        .and_then(JsonValue::as_u64)
        .ok_or_else(|| format!("{RATCHET_REL_PATH}: `{slug}` missing integer `{field}`"))?;
    usize::try_from(raw).map_err(|_| format!("{RATCHET_REL_PATH}: `{slug}` `{field}` overflow"))
}

fn parse_score(
    obj: &serde_json::Map<String, JsonValue>,
    slug: &str,
    field: &str,
    min: f64,
    max: f64,
) -> Result<f64, String> {
    let val = obj
        .get(field)
        .and_then(JsonValue::as_f64)
        .ok_or_else(|| format!("{RATCHET_REL_PATH}: `{slug}` missing numeric `{field}`"))?;
    if !val.is_finite() || val < min || val > max {
        return Err(format!(
            "{RATCHET_REL_PATH}: `{slug}` `{field}` ({val}) must be in {min:.1}..={max:.1}"
        ));
    }
    Ok(val)
}

pub(super) fn parse_ratchet(raw: &str) -> Result<RatchetFile, String> {
    let parsed: JsonValue =
        serde_json::from_str(raw).map_err(|e| format!("parse {RATCHET_REL_PATH}: {e}"))?;
    let det_struct_tolerance = parsed
        .get("det_struct_tolerance")
        .and_then(JsonValue::as_f64)
        .unwrap_or(DET_STRUCT_TOLERANCE);
    if !det_struct_tolerance.is_finite() || det_struct_tolerance < 0.0 {
        return Err(format!(
            "{RATCHET_REL_PATH}: invalid `det_struct_tolerance` ({det_struct_tolerance})"
        ));
    }
    let subs = parsed
        .get("subsystems")
        .and_then(JsonValue::as_object)
        .ok_or_else(|| format!("{RATCHET_REL_PATH}: missing \"subsystems\" object"))?;
    let mut out = BTreeMap::new();
    for (slug, val) in subs {
        let obj = val
            .as_object()
            .ok_or_else(|| format!("{RATCHET_REL_PATH}: subsystem `{slug}` must be an object"))?;
        let det_struct = parse_score(obj, slug, "det_struct", 0.0, 10.0)?;
        let big_files = parse_usize(obj, slug, "big_files")?;
        let direct_vfs_handles = parse_usize(obj, slug, "direct_vfs_handles")?;
        out.insert(
            slug.clone(),
            RatchetEntry {
                det_struct,
                big_files,
                direct_vfs_handles,
            },
        );
    }
    Ok(RatchetFile {
        det_struct_tolerance,
        subsystems: out,
    })
}

pub(super) fn format_ratchet(report: &FullReport, tolerance: f64) -> Result<String, String> {
    let mut subs = serde_json::Map::new();
    for r in &report.subsystems {
        subs.insert(
            r.slug.to_owned(),
            json!({
                "big_files": r.big_files,
                "det_struct": r.det_struct,
                "direct_vfs_handles": r.direct_vfs_handles,
            }),
        );
    }
    let payload = json!({
        "det_struct_tolerance": tolerance,
        "subsystems": subs,
    });
    let mut s = serde_json::to_string_pretty(&payload)
        .map_err(|e| format!("ratchet json serialize: {e}"))?;
    s.push('\n');
    Ok(s)
}

pub(super) fn evaluate_ratchet(report: &FullReport, ratchet: &RatchetFile) -> Result<(), String> {
    let mut violations = Vec::new();
    let mut seen = HashSet::new();
    let tol = ratchet.det_struct_tolerance;
    for r in &report.subsystems {
        seen.insert(r.slug);
        let Some(base) = ratchet.subsystems.get(r.slug) else {
            violations.push(format!("- `{}` missing from {RATCHET_REL_PATH}", r.slug));
            continue;
        };
        if r.det_struct + tol + 1e-9 < base.det_struct {
            violations.push(format!(
                "- `{}` Det-Struct regressed: {:.1} < {:.1} (ratchet {:.1}, max drop {:.1})",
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
    }
    for slug in ratchet.subsystems.keys() {
        if !seen.contains(slug.as_str()) {
            violations.push(format!(
                "- `{slug}` in {RATCHET_REL_PATH} does not match any subsystem"
            ));
        }
    }
    if violations.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "structural health ratchet failed against {RATCHET_REL_PATH}:\n{}\nsplit/simplify the regression or run `cargo xtask health --update-baseline` with justification",
            violations.join("\n")
        ))
    }
}
