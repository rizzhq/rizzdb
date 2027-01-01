//! Native `JSONB` path-level planner statistics and conservative selectivity estimators (`docs/internals/query-execution.md`).
//!
//! Collects bounded per-path presence, type counters (`json_null`, `array`, `string`), `ndistinct`,
//! top-K MCVs, and equi-depth numeric/text histograms for a `JSONB` column, while bounding
//! untracked paths with `untracked_frac` whenever `!complete` (`FLAG_COMPLETE`).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use alloc::collections::BTreeMap;

use crate::ast::CmpOp;
use crate::ctx::Resources;
use crate::error::{Error, Result};
use crate::hash::FxMap;

use super::tape::{JsonTape, TapeNode, TapeValue};

/// Maximum UTF-8 byte length of a planner literal decoded during selectivity estimation without
/// an active query `Resources` account (oversized literals bail out conservatively to `None`).
pub const MAX_SELECTIVITY_LITERAL_BYTES: usize = 64 * 1024;

/// Maximum distinct object paths tracked per `JSONB` column (`docs/internals/query-execution.md`).
pub const MAX_STATS_TRACKED_PATHS: usize = 512;

/// Maximum nesting depth descended when collecting `JSONB` path statistics.
pub const MAX_STATS_PATH_DEPTH: usize = 8;

/// Maximum UTF-8 byte length of a single tracked JSON object key segment.
pub const MAX_STATS_KEY_BYTES: usize = 128;

/// Maximum UTF-8 byte length of a tracked scalar text value for MCV/histogram sketches.
pub const MAX_STATS_VAL_BYTES: usize = 256;

/// Maximum scalar value samples retained per tracked path before capping distinct sketch memory.
pub const MAX_STATS_SAMPLES_PER_PATH: usize = 2_048;

/// Maximum most-common values stored per tracked path.
pub const MAX_STATS_MCVS: usize = 16;

/// Maximum equi-depth histogram boundary points stored per tracked path.
pub const MAX_STATS_HIST_BOUNDS: usize = 32;

/// Maximum sampled rows per `ANALYZE` pass (reservoir / stride sampling above this threshold).
pub const MAX_STATS_SAMPLE_ROWS: u64 = 30_000;

/// One most-common scalar value at a tracked `JSONB` path.
#[derive(Clone, Debug, PartialEq)]
pub struct JsonbMcv {
    /// Canonical text representation (matches `->>` / `#>>` output).
    pub text: String,
    /// Parsed `f64` value when the scalar was numeric (enables numeric equality under typed casts).
    pub num: Option<f64>,
    /// Frequency relative to total analyzed rows in `[0.0, 1.0]`.
    pub freq: f64,
}

/// Statistics summary for a single tracked `JSONB` object path (e.g. `["user", "tier"]`).
#[derive(Clone, Debug, PartialEq)]
pub struct JsonbPathRecord {
    /// Number of sampled documents in which this path existed (including JSON `null`).
    pub present: u64,
    /// Number of sampled documents in which this path held JSON `null`.
    pub json_null: u64,
    /// Number of sampled documents in which this path held a JSON array.
    pub array: u64,
    /// Number of sampled documents in which this path held a JSON string.
    pub string: u64,
    /// Estimated number of distinct non-null scalar values across the table (`>= 1.0` when non-empty).
    pub ndistinct: f64,
    /// Top-K most-common scalar values, sorted by descending `freq`.
    pub mcvs: Vec<JsonbMcv>,
    /// Equi-depth histogram bounds for non-MCV numeric values (sorted ascending).
    pub hist_num: Vec<f64>,
    /// Equi-depth histogram bounds for non-MCV text values (sorted ascending).
    pub hist_text: Vec<String>,
}

/// Compact path-level planner statistics for one `JSONB` column (`docs/internals/query-execution.md`).
#[derive(Clone, Debug, PartialEq)]
pub struct JsonbPathStats {
    /// Total visible rows observed by `ANALYZE` (including SQL `NULL` rows).
    pub total_rows: u64,
    /// Number of rows actually sampled/inspected (`<= total_rows`).
    pub analyzed_rows: u64,
    /// Number of sampled rows whose `JSONB` column was non-NULL.
    pub nonnull_rows: u64,
    /// Conservative upper bound in `[0.0, 1.0]` on the fraction of rows that may contain any path
    /// not present in `paths` (`0.0` only when `complete == true`).
    pub untracked_frac: f64,
    /// `FLAG_COMPLETE`: `true` iff every visible row was scanned and no path was dropped/truncated.
    pub complete: bool,
    /// Sorted `(path_segments, record)` entries; empty `Vec::new()` represents the document root.
    pub paths: Vec<(Vec<String>, JsonbPathRecord)>,
}

impl JsonbPathStats {
    /// Looks up the tracked record for `segs` (`&[]` for document root).
    #[must_use]
    pub fn find(&self, segs: &[&str]) -> Option<&JsonbPathRecord> {
        self.paths
            .binary_search_by(|(k, _)| cmp_path_slices(k, segs))
            .ok()
            .map(|idx| &self.paths[idx].1)
    }

    /// Upper bound on presence selectivity for any untracked path (`0.0` iff `complete`).
    #[must_use]
    pub fn untracked_presence(&self) -> f64 {
        if self.complete {
            0.0
        } else {
            self.untracked_frac.clamp(0.0, 1.0)
        }
    }

    /// Returns `true` if any segment in `segs` looks like an integer array index AND its prefix
    /// ever held a JSON array (or was untracked under `!complete`).
    ///
    /// Array element paths are not indexed
    /// by position in object-path stats, so the planner must bail out to default heuristics.
    #[must_use]
    pub fn may_index_array(&self, segs: &[&str]) -> bool {
        for (i, &seg) in segs.iter().enumerate() {
            if looks_like_index(seg) {
                let prefix = &segs[..i];
                match self.find(prefix) {
                    Some(rec) if rec.array > 0 => return true,
                    None if !self.complete => return true,
                    _ => {}
                }
            }
        }
        false
    }

    /// Fraction of table rows where extracting `segs` yields a non-SQL-NULL value.
    ///
    /// Distinguishes `->` / `#>` (`terminal_text = false`: JSON `null` is non-SQL-NULL, uses
    /// `present`) from `->>` / `#>>` (`terminal_text = true`: JSON `null` becomes SQL `NULL`,
    /// uses `present - json_null`).
    #[must_use]
    pub fn presence_selectivity(&self, segs: &[&str], terminal_text: bool) -> Option<f64> {
        if self.analyzed_rows == 0 || segs.is_empty() || self.may_index_array(segs) {
            return None;
        }
        let denom = self.analyzed_rows as f64;
        match self.find(segs) {
            Some(rec) => {
                let nonnull = if terminal_text {
                    rec.present.saturating_sub(rec.json_null)
                } else {
                    rec.present
                };
                Some((nonnull as f64 / denom).clamp(0.0, 1.0))
            }
            None => Some(self.untracked_presence()),
        }
    }

    /// Estimated distinct non-null scalar values at `segs`, or `None` when untracked / unsafe.
    #[must_use]
    pub fn path_ndistinct(&self, segs: &[&str], _terminal_text: bool) -> Option<f64> {
        if self.analyzed_rows == 0 || segs.is_empty() || self.may_index_array(segs) {
            return None;
        }
        self.find(segs).map(|r| r.ndistinct.max(1.0))
    }

    /// Selectivity for equality `path = target` (for `->>`/`#>>`, typed casts, or scalar `->`).
    #[must_use]
    pub fn eq_selectivity(
        &self,
        segs: &[&str],
        terminal_text: bool,
        target_text: &str,
        target_num: Option<f64>,
    ) -> Option<f64> {
        if self.analyzed_rows == 0 || segs.is_empty() || self.may_index_array(segs) {
            return None;
        }
        let denom = self.analyzed_rows as f64;
        match self.find(segs) {
            Some(rec) => {
                let nonnull = if terminal_text {
                    rec.present.saturating_sub(rec.json_null)
                } else {
                    rec.present
                };
                if nonnull == 0 {
                    return Some(0.0);
                }
                let mut mcv_sum = 0.0_f64;
                for m in &rec.mcvs {
                    mcv_sum += m.freq;
                    let matched = match (target_num, m.num) {
                        (Some(a), Some(b)) => (a - b).abs() == 0.0,
                        _ => m.text == target_text,
                    };
                    if matched {
                        return Some(m.freq.clamp(0.0, 1.0));
                    }
                }
                let nonnull_frac = (nonnull as f64 / denom).clamp(0.0, 1.0);
                let remaining_frac = (nonnull_frac - mcv_sum).max(0.0);
                let remaining_distinct = (rec.ndistinct - rec.mcvs.len() as f64).max(1.0);
                let floor = (1.0 / self.total_rows.max(1) as f64).min(nonnull_frac);
                Some(
                    (remaining_frac / remaining_distinct)
                        .max(floor)
                        .clamp(0.0, 1.0),
                )
            }
            None => {
                if self.complete {
                    Some(0.0)
                } else {
                    // Conservative non-zero bound derived from `untracked_frac` (never ~0).
                    let u = self.untracked_presence();
                    Some((u * 0.1).max(u / 10.0).clamp(0.0, 1.0))
                }
            }
        }
    }

    /// Selectivity for an ordering range comparison (`<`, `<=`, `>`, `>=`) on `segs`.
    #[must_use]
    pub fn range_selectivity(
        &self,
        segs: &[&str],
        op: CmpOp,
        bound_text: &str,
        bound_num: Option<f64>,
    ) -> Option<f64> {
        if self.analyzed_rows == 0 || segs.is_empty() || self.may_index_array(segs) {
            return None;
        }
        let denom = self.analyzed_rows as f64;
        match self.find(segs) {
            Some(rec) => {
                let nonnull = rec.present.saturating_sub(rec.json_null);
                if nonnull == 0 {
                    return Some(0.0);
                }
                let nonnull_frac = (nonnull as f64 / denom).clamp(0.0, 1.0);
                let mut mcv_sum = 0.0_f64;
                let mut mcv_match = 0.0_f64;
                for m in &rec.mcvs {
                    mcv_sum += m.freq;
                    let ord = match (m.num, bound_num) {
                        (Some(a), Some(b)) => a.partial_cmp(&b),
                        _ => Some(m.text.as_str().cmp(bound_text)),
                    };
                    let hit = matches!(
                        (ord, op),
                        (Some(core::cmp::Ordering::Less), CmpOp::Lt | CmpOp::Le)
                            | (Some(core::cmp::Ordering::Equal), CmpOp::Le | CmpOp::Ge)
                            | (Some(core::cmp::Ordering::Greater), CmpOp::Gt | CmpOp::Ge)
                    );
                    if hit {
                        mcv_match += m.freq;
                    }
                }
                let remaining_frac = (nonnull_frac - mcv_sum).max(0.0);
                let hist_frac = if let Some(bn) = bound_num
                    && rec.hist_num.len() >= 2
                {
                    hist_frac_num(&rec.hist_num, op, bn)
                } else if rec.hist_text.len() >= 2 {
                    hist_frac_text(&rec.hist_text, op, bound_text)
                } else {
                    0.33
                };
                Some((mcv_match + remaining_frac * hist_frac).clamp(0.0, nonnull_frac))
            }
            None => {
                if self.complete {
                    Some(0.0)
                } else {
                    Some((self.untracked_presence() * 0.33).clamp(0.0, 1.0))
                }
            }
        }
    }

    /// Selectivity for `?`, `?|`, and `?&` on `prefix` (`&[]` for top-level column).
    ///
    /// Bails out (`None`) if `prefix` ever held an array or string (since `?` matches array
    /// elements and top-level string scalars not counted as object keys).
    #[must_use]
    pub fn exists_selectivity(&self, prefix: &[&str], keys: &[&str], any: bool) -> Option<f64> {
        if self.analyzed_rows == 0 || keys.is_empty() || self.may_index_array(prefix) {
            return None;
        }
        match self.find(prefix) {
            Some(r) if r.array > 0 || r.string > 0 => return None,
            None if !self.complete => return None,
            _ => {}
        }
        let denom = self.analyzed_rows as f64;
        let untracked = self.untracked_presence();
        let mut child_path: Vec<&str> = Vec::with_capacity(prefix.len() + 1);
        child_path.extend_from_slice(prefix);
        child_path.push("");
        let mut acc = 1.0_f64;
        for &k in keys {
            *child_path.last_mut().expect("non-empty") = k;
            let f = self
                .find(&child_path)
                .map_or(untracked, |r| (r.present as f64 / denom).clamp(0.0, 1.0));
            if any {
                acc *= 1.0 - f;
            } else {
                acc *= f;
            }
        }
        let sel = if any { 1.0 - acc } else { acc };
        Some(sel.clamp(0.0, 1.0))
    }

    /// Selectivity for `col @> rhs_json` when `rhs_json` is a JSON object with scalar/nested fields.
    #[must_use]
    pub fn contains_selectivity(&self, rhs_json: &str) -> Option<f64> {
        if self.analyzed_rows == 0 || rhs_json.len() > MAX_SELECTIVITY_LITERAL_BYTES {
            return None;
        }
        // alloc-bounded: rhs_json.len() <= MAX_SELECTIVITY_LITERAL_BYTES checked above
        let tape = JsonTape::parse(rhs_json).ok()?;
        let root = tape.root();
        if !matches!(root.node(), TapeNode::Object { count, .. } if count > 0) {
            return None;
        }
        let mut path = Vec::new();
        let mut sel = 1.0_f64;
        let mut matched_any = false;
        self.walk_contains(root, &mut path, 0, &mut sel, &mut matched_any)?;
        matched_any.then(|| sel.clamp(0.0, 1.0))
    }

    // recursion-bounded: depth is strictly capped at `MAX_STATS_PATH_DEPTH`.
    fn walk_contains<'t, 'a>(
        &self,
        val: TapeValue<'t, 'a>,
        path: &mut Vec<alloc::borrow::Cow<'a, str>>,
        depth: usize,
        sel: &mut f64,
        matched_any: &mut bool,
    ) -> Option<()> {
        if depth > MAX_STATS_PATH_DEPTH {
            return None;
        }
        match val.node() {
            TapeNode::Object { count: 0, .. } => {
                if !path.is_empty() {
                    let segs: Vec<&str> = path.iter().map(AsRef::as_ref).collect();
                    let p = self.presence_selectivity(&segs, false)?;
                    *sel *= p;
                    *matched_any = true;
                }
                Some(())
            }
            TapeNode::Object { .. } => {
                for (k, v) in val.object_iter() {
                    path.push(k.unescape().ok()?);
                    self.walk_contains(v, path, depth + 1, sel, matched_any)?;
                    path.pop();
                }
                Some(())
            }
            TapeNode::Array { .. } => {
                let segs: Vec<&str> = path.iter().map(AsRef::as_ref).collect();
                let p = self.presence_selectivity(&segs, false)?;
                *sel *= p;
                *matched_any = true;
                Some(())
            }
            TapeNode::Null => {
                let segs: Vec<&str> = path.iter().map(AsRef::as_ref).collect();
                // For `{"k": null}`, require presence minus non-null fraction.
                let p = match self.find(&segs) {
                    Some(r) => (r.json_null as f64 / self.analyzed_rows as f64).clamp(0.0, 1.0),
                    None => self.untracked_presence(),
                };
                *sel *= p;
                *matched_any = true;
                Some(())
            }
            TapeNode::Bool(_) | TapeNode::Number { .. } | TapeNode::Str { .. } => {
                let segs: Vec<&str> = path.iter().map(AsRef::as_ref).collect();
                let text = val.to_text_value()?;
                let num = match val.node() {
                    TapeNode::Number { .. } => text.parse::<f64>().ok().filter(|x| x.is_finite()),
                    _ => None,
                };
                let p = self.eq_selectivity(&segs, true, &text, num)?;
                *sel *= p;
                *matched_any = true;
                Some(())
            }
        }
    }
}

fn hist_frac_num(bounds: &[f64], op: CmpOp, target: f64) -> f64 {
    let n = bounds.len();
    debug_assert!(n >= 2);
    let buckets = (n - 1) as f64;
    let lt_frac = if target <= bounds[0] {
        0.0
    } else if target >= bounds[n - 1] {
        1.0
    } else {
        let mut idx = 0usize;
        while idx + 1 < n && bounds[idx + 1] < target {
            idx += 1;
        }
        let lo = bounds[idx];
        let hi = bounds[idx + 1];
        let within = if (hi - lo).abs() <= f64::EPSILON {
            0.5
        } else {
            ((target - lo) / (hi - lo)).clamp(0.0, 1.0)
        };
        ((idx as f64) + within) / buckets
    };
    match op {
        CmpOp::Lt | CmpOp::Le => lt_frac.clamp(0.0, 1.0),
        CmpOp::Gt | CmpOp::Ge => (1.0 - lt_frac).clamp(0.0, 1.0),
        CmpOp::Eq => (1.0 / buckets).clamp(0.0, 1.0),
        CmpOp::Ne => (1.0 - 1.0 / buckets).clamp(0.0, 1.0),
    }
}

fn hist_frac_text(bounds: &[String], op: CmpOp, target: &str) -> f64 {
    let n = bounds.len();
    debug_assert!(n >= 2);
    let buckets = (n - 1) as f64;
    let lt_frac = if target <= bounds[0].as_str() {
        0.0
    } else if target >= bounds[n - 1].as_str() {
        1.0
    } else {
        let mut idx = 0usize;
        while idx + 1 < n && bounds[idx + 1].as_str() < target {
            idx += 1;
        }
        ((idx as f64) + 0.5) / buckets
    };
    match op {
        CmpOp::Lt | CmpOp::Le => lt_frac.clamp(0.0, 1.0),
        CmpOp::Gt | CmpOp::Ge => (1.0 - lt_frac).clamp(0.0, 1.0),
        CmpOp::Eq => (1.0 / buckets).clamp(0.0, 1.0),
        CmpOp::Ne => (1.0 - 1.0 / buckets).clamp(0.0, 1.0),
    }
}

fn cmp_path_slices(a: &[String], b: &[&str]) -> core::cmp::Ordering {
    for (x, &y) in a.iter().zip(b.iter()) {
        let c = x.as_str().cmp(y);
        if c != core::cmp::Ordering::Equal {
            return c;
        }
    }
    a.len().cmp(&b.len())
}

/// PostgreSQL `strtoint(seg, 10)` integer-index detector for JSON path segments.
#[must_use]
pub fn looks_like_index(seg: &str) -> bool {
    let s = seg.trim_start_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
    let s = s
        .strip_prefix('-')
        .or_else(|| s.strip_prefix('+'))
        .unwrap_or(s);
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

struct PathAcc {
    present: u64,
    json_null: u64,
    array: u64,
    string: u64,
    scalar_total: u64,
    num_total: u64,
    /// Bounded value frequency map for MCV / distinct / histogram construction.
    counts: FxMap<String, (u64, Option<f64>)>,
    /// True if `counts` hit `MAX_STATS_SAMPLES_PER_PATH` and dropped unseen distinct values.
    val_capped: bool,
}

impl PathAcc {
    fn new() -> Self {
        Self {
            present: 0,
            json_null: 0,
            array: 0,
            string: 0,
            scalar_total: 0,
            num_total: 0,
            counts: FxMap::default(),
            val_capped: false,
        }
    }

    fn record_scalar(&mut self, text: &str, num: Option<f64>, approx_bytes: &mut usize) {
        self.scalar_total += 1;
        if num.is_some() {
            self.num_total += 1;
        }
        if text.len() > MAX_STATS_VAL_BYTES {
            self.val_capped = true;
            return;
        }
        if let Some((cnt, _)) = self.counts.get_mut(text) {
            *cnt += 1;
        } else if self.counts.len() < MAX_STATS_SAMPLES_PER_PATH {
            *approx_bytes = approx_bytes.saturating_add(text.len().saturating_add(48));
            self.counts.insert(text.to_owned(), (1, num));
        } else {
            self.val_capped = true;
        }
    }
}

/// Bounded streaming collector for [`JsonbPathStats`] (`docs/internals/query-execution.md`).
pub struct JsonbPathStatsBuilder {
    max_tracked_paths: usize,
    total_rows: u64,
    analyzed_rows: u64,
    nonnull_rows: u64,
    sampled_subset: bool,
    dropped_any_path: bool,
    /// Approximate peak frequency among paths dropped due to cap (or `0` if none dropped).
    dropped_docs: u64,
    paths: BTreeMap<Vec<String>, PathAcc>,
    approx_bytes: usize,
}

impl Default for JsonbPathStatsBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl JsonbPathStatsBuilder {
    /// Creates a builder with the production path cap (`MAX_STATS_TRACKED_PATHS`).
    #[must_use]
    pub fn new() -> Self {
        Self::with_max_paths(MAX_STATS_TRACKED_PATHS)
    }

    /// Creates a builder with a custom path cap (useful in unit/integration tests for `!complete`).
    #[must_use]
    pub fn with_max_paths(max_tracked_paths: usize) -> Self {
        Self {
            max_tracked_paths: max_tracked_paths.max(1),
            total_rows: 0,
            analyzed_rows: 0,
            nonnull_rows: 0,
            sampled_subset: false,
            dropped_any_path: false,
            dropped_docs: 0,
            paths: BTreeMap::new(),
            approx_bytes: 0,
        }
    }

    /// Approximate heap bytes currently held by this builder (for `Reservation` charging).
    #[must_use]
    pub fn approx_bytes(&self) -> usize {
        self.approx_bytes
    }

    /// Records a SQL `NULL` document row.
    pub fn push_null(&mut self) {
        self.total_rows += 1;
        if self.analyzed_rows < MAX_STATS_SAMPLE_ROWS {
            self.analyzed_rows += 1;
        } else {
            self.sampled_subset = true;
        }
    }

    /// Records a non-NULL canonical JSON document string, metering the parse tape against `rc`
    /// and polling cooperative cancellation. Malformed JSON inputs are skipped; resource-bound
    /// and cancellation errors propagate.
    pub fn push_json(&mut self, raw: &str, rc: &dyn Resources) -> Result<()> {
        rc.check_cancel()?;
        self.total_rows += 1;
        if self.analyzed_rows >= MAX_STATS_SAMPLE_ROWS {
            self.sampled_subset = true;
            return Ok(());
        }
        self.analyzed_rows += 1;
        self.nonnull_rows += 1;
        let tape = match JsonTape::parse_tracked(raw, rc.tracked_resources()) {
            Ok(t) => t,
            Err(Error::InvalidJson { .. }) => return Ok(()),
            Err(err) => return Err(err),
        };
        let mut path = Vec::new();
        let mut doc_dropped = false;
        self.visit(tape.root(), &mut path, 0, &mut doc_dropped);
        if doc_dropped {
            self.dropped_any_path = true;
            self.dropped_docs += 1;
        }
        Ok(())
    }

    // recursion-bounded: depth is strictly capped at `MAX_STATS_PATH_DEPTH`.
    fn visit<'t, 'a>(
        &mut self,
        val: TapeValue<'t, 'a>,
        path: &mut Vec<String>,
        depth: usize,
        doc_dropped: &mut bool,
    ) {
        // Track root (`[]`) plus every object key path within `max_tracked_paths`.
        let tracked = if path.is_empty() || self.paths.contains_key(path) {
            true
        } else if self.paths.len() < self.max_tracked_paths {
            let key_bytes: usize = path.iter().map(|s| s.len().saturating_add(24)).sum();
            self.approx_bytes = self
                .approx_bytes
                .saturating_add(key_bytes.saturating_add(96));
            self.paths.insert(path.clone(), PathAcc::new());
            true
        } else {
            *doc_dropped = true;
            false
        };

        if tracked && let Some(acc) = self.paths.get_mut(path) {
            acc.present += 1;
            match val.node() {
                TapeNode::Null => acc.json_null += 1,
                TapeNode::Array { .. } => acc.array += 1,
                TapeNode::Str { .. } => {
                    acc.string += 1;
                    if !path.is_empty()
                        && let Some(t) = val.to_text_value()
                    {
                        acc.record_scalar(&t, None, &mut self.approx_bytes);
                    }
                }
                TapeNode::Number { .. } => {
                    if !path.is_empty()
                        && let Some(t) = val.to_text_value()
                    {
                        let n = t.parse::<f64>().ok().filter(|x| x.is_finite());
                        acc.record_scalar(&t, n, &mut self.approx_bytes);
                    }
                }
                TapeNode::Bool(_) => {
                    if !path.is_empty()
                        && let Some(t) = val.to_text_value()
                    {
                        acc.record_scalar(&t, None, &mut self.approx_bytes);
                    }
                }
                TapeNode::Object { .. } => {}
            }
        }

        if matches!(val.node(), TapeNode::Object { .. }) {
            if depth >= MAX_STATS_PATH_DEPTH {
                if val.object_iter().next().is_some() {
                    *doc_dropped = true;
                }
                return;
            }
            for (k, child) in val.object_iter() {
                let Ok(k_str) = k.unescape() else {
                    *doc_dropped = true;
                    continue;
                };
                if k_str.len() > MAX_STATS_KEY_BYTES {
                    *doc_dropped = true;
                    continue;
                }
                path.push(k_str.into_owned());
                self.visit(child, path, depth + 1, doc_dropped);
                path.pop();
            }
        }
    }

    /// Finalizes the collected samples into a compact [`JsonbPathStats`] snapshot.
    #[must_use]
    pub fn finish(self) -> JsonbPathStats {
        let complete = !self.dropped_any_path && !self.sampled_subset;
        let denom = self.analyzed_rows.max(1) as f64;
        let scale = if self.analyzed_rows > 0 && self.total_rows > self.analyzed_rows {
            self.total_rows as f64 / self.analyzed_rows as f64
        } else {
            1.0
        };
        let untracked_frac = if complete {
            0.0
        } else if self.dropped_docs > 0 {
            (self.dropped_docs as f64 / denom).clamp(0.01, 1.0)
        } else {
            // Sampled subset without path cap drops: conservative non-zero floor.
            (1.0 / denom).clamp(0.01, 1.0)
        };

        let mut paths = Vec::with_capacity(self.paths.len());
        for (path, acc) in self.paths {
            let nonnull = acc.present.saturating_sub(acc.json_null);
            let mut entries: Vec<(String, u64, Option<f64>)> = acc
                .counts
                .into_iter()
                .map(|(k, (c, n))| (k, c, n))
                .collect();

            // Estimate distinct count (Good-Turing style uplift if capped or sampled).
            let observed_distinct = entries.len() as f64;
            let raw_ndistinct = if nonnull == 0 {
                0.0
            } else if acc.val_capped {
                (nonnull as f64 * scale).max(observed_distinct)
            } else {
                let singletons = entries.iter().filter(|(_, c, _)| *c == 1).count() as f64;
                let base = if scale > 1.0 && singletons > 0.0 {
                    observed_distinct + singletons * (scale - 1.0)
                } else {
                    observed_distinct
                };
                base.clamp(
                    observed_distinct.max(1.0),
                    (nonnull as f64 * scale).max(1.0),
                )
            };

            // Select top-K MCVs: values occurring >= 2 times and >= 1% of path's non-null values.
            entries.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            let mcv_min_count = crate::f64_math::ceil((nonnull as f64) * 0.01).max(2.0) as u64;
            let mut mcvs = Vec::new();
            let mut rest = Vec::new();
            for (text, cnt, num) in entries {
                if mcvs.len() < MAX_STATS_MCVS && cnt >= mcv_min_count {
                    mcvs.push(JsonbMcv {
                        text,
                        num,
                        freq: (cnt as f64 / denom).clamp(0.0, 1.0),
                    });
                } else {
                    rest.push((text, cnt, num));
                }
            }

            // Build equi-depth histogram over remaining non-MCV values.
            let numeric_dominant = acc.scalar_total > 0 && acc.num_total * 2 >= acc.scalar_total;
            let mut hist_num = Vec::new();
            let mut hist_text = Vec::new();
            if !rest.is_empty() {
                if numeric_dominant {
                    let mut nums: Vec<(f64, u64)> = rest
                        .iter()
                        .filter_map(|(_, c, n)| n.map(|v| (v, *c)))
                        .collect();
                    nums.sort_by(|a, b| a.0.total_cmp(&b.0));
                    hist_num = build_equi_depth_num(&nums, MAX_STATS_HIST_BOUNDS);
                } else {
                    rest.sort_by(|a, b| a.0.cmp(&b.0));
                    hist_text = build_equi_depth_text(&rest, MAX_STATS_HIST_BOUNDS);
                }
            }

            paths.push((
                path,
                JsonbPathRecord {
                    present: acc.present,
                    json_null: acc.json_null,
                    array: acc.array,
                    string: acc.string,
                    ndistinct: raw_ndistinct,
                    mcvs,
                    hist_num,
                    hist_text,
                },
            ));
        }

        JsonbPathStats {
            total_rows: self.total_rows,
            analyzed_rows: self.analyzed_rows,
            nonnull_rows: self.nonnull_rows,
            untracked_frac,
            complete,
            paths,
        }
    }
}

fn build_equi_depth_num(sorted: &[(f64, u64)], max_bounds: usize) -> Vec<f64> {
    if sorted.len() < 2 || max_bounds < 2 {
        return Vec::new();
    }
    let total: u64 = sorted.iter().map(|(_, c)| *c).sum();
    if total < 2 {
        return Vec::new();
    }
    let n_bounds = sorted.len().min(max_bounds);
    let mut out = Vec::with_capacity(n_bounds);
    let mut cum = 0u64;
    let mut next_idx = 0usize;
    for &(v, c) in sorted {
        cum += c;
        while next_idx < n_bounds {
            let target = if next_idx == 0 {
                1
            } else if next_idx + 1 == n_bounds {
                total
            } else {
                ((next_idx as u128 * total as u128) / (n_bounds - 1) as u128) as u64
            };
            if cum >= target.max(1) {
                out.push(v);
                next_idx += 1;
            } else {
                break;
            }
        }
    }
    out
}

fn build_equi_depth_text(sorted: &[(String, u64, Option<f64>)], max_bounds: usize) -> Vec<String> {
    if sorted.len() < 2 || max_bounds < 2 {
        return Vec::new();
    }
    let total: u64 = sorted.iter().map(|(_, c, _)| *c).sum();
    if total < 2 {
        return Vec::new();
    }
    let n_bounds = sorted.len().min(max_bounds);
    let mut out = Vec::with_capacity(n_bounds);
    let mut cum = 0u64;
    let mut next_idx = 0usize;
    for (s, c, _) in sorted {
        cum += *c;
        while next_idx < n_bounds {
            let target = if next_idx == 0 {
                1
            } else if next_idx + 1 == n_bounds {
                total
            } else {
                ((next_idx as u128 * total as u128) / (n_bounds - 1) as u128) as u64
            };
            if cum >= target.max(1) {
                out.push(s.clone());
                next_idx += 1;
            } else {
                break;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn complete_vs_incomplete_untracked_bounds() {
        let rc = crate::ctx::Unmetered { micros: 0 };
        let mut b = JsonbPathStatsBuilder::with_max_paths(3); // root + 2 paths
        for i in 0..100 {
            b.push_json(&alloc::format!(r#"{{"a":1,"b":2,"extra_{i}":3}}"#), &rc)
                .unwrap();
        }
        let stats = b.finish();
        assert!(!stats.complete);
        assert!(stats.untracked_frac > 0.5);
        // Untracked path must NEVER collapse to ~0 when !complete.
        let sel = stats
            .eq_selectivity(&["missing_key"], true, "x", None)
            .unwrap();
        assert!(
            sel >= 0.05,
            "expected conservative non-zero selectivity, got {sel}"
        );

        let mut full = JsonbPathStatsBuilder::new();
        for _ in 0..100 {
            full.push_json(r#"{"a":"hot","b":10}"#, &rc).unwrap();
        }
        let full_stats = full.finish();
        assert!(full_stats.complete);
        assert_eq!(full_stats.untracked_frac, 0.0);
        assert_eq!(
            full_stats.eq_selectivity(&["never_seen"], true, "x", None),
            Some(0.0)
        );
    }

    #[test]
    fn arrow_vs_double_arrow_json_null_distinction() {
        let rc = crate::ctx::Unmetered { micros: 0 };
        let mut b = JsonbPathStatsBuilder::new();
        for _ in 0..80 {
            b.push_json(r#"{"k":null}"#, &rc).unwrap();
        }
        for _ in 0..20 {
            b.push_json(r#"{"k":"v"}"#, &rc).unwrap();
        }
        let stats = b.finish();
        // `->` sees JSON null as non-SQL-NULL (100% present).
        let raw_p = stats.presence_selectivity(&["k"], false).unwrap();
        // `->>` maps JSON null to SQL NULL (20% non-null).
        let text_p = stats.presence_selectivity(&["k"], true).unwrap();
        assert!((raw_p - 1.0).abs() < 1e-6);
        assert!((text_p - 0.2).abs() < 1e-6);
    }

    #[test]
    fn array_index_and_exists_safety_bailouts() {
        let rc = crate::ctx::Unmetered { micros: 0 };
        let mut b = JsonbPathStatsBuilder::new();
        for _ in 0..50 {
            b.push_json(r#"{"items":[1,2,3],"meta":{"ok":true}}"#, &rc)
                .unwrap();
        }
        let stats = b.finish();
        // Integer segment under a prefix that held an array must bail out (`None`).
        assert!(stats.may_index_array(&["items", "0"]));
        assert!(stats.may_index_array(&["items", "-1"]));
        assert!(
            stats
                .eq_selectivity(&["items", "0"], true, "1", Some(1.0))
                .is_none()
        );
        // `?` on an array-holding prefix must bail out (`None`).
        assert!(
            stats
                .exists_selectivity(&["items"], &["1"], false)
                .is_none()
        );
        // `?` on an object-only prefix uses tracked child presence.
        assert_eq!(
            stats.exists_selectivity(&["meta"], &["ok"], false),
            Some(1.0)
        );
        assert_eq!(
            stats.exists_selectivity(&["meta"], &["nope"], false),
            Some(0.0)
        );
    }

    #[test]
    fn mcv_and_numeric_histogram_selectivity() {
        let rc = crate::ctx::Unmetered { micros: 0 };
        let mut b = JsonbPathStatsBuilder::new();
        for _ in 0..90 {
            b.push_json(r#"{"env":"prod","price":100}"#, &rc).unwrap();
        }
        for i in 0..10 {
            b.push_json(
                &alloc::format!(r#"{{"env":"rare_{i}","price":{}}}"#, i * 10),
                &rc,
            )
            .unwrap();
        }
        let stats = b.finish();
        let hot = stats.eq_selectivity(&["env"], true, "prod", None).unwrap();
        let cold = stats
            .eq_selectivity(&["env"], true, "rare_1", None)
            .unwrap();
        assert!((hot - 0.9).abs() < 1e-6, "hot={hot}");
        assert!(cold < 0.05, "cold={cold}");

        let hi = stats
            .range_selectivity(&["price"], CmpOp::Gt, "50", Some(50.0))
            .unwrap();
        assert!(hi > 0.85, "hi={hi}");
    }

    #[test]
    fn push_json_meters_and_contains_selectivity_caps_literals() {
        use core::sync::atomic::{AtomicUsize, Ordering};

        struct Inner {
            budget: usize,
            used: AtomicUsize,
        }
        impl Resources for Inner {
            fn check_cancel(&self) -> Result<()> {
                Ok(())
            }
            fn reserve(&self, bytes: usize) -> Result<()> {
                let prev = self.used.fetch_add(bytes, Ordering::Relaxed);
                if prev.saturating_add(bytes) > self.budget {
                    self.used.fetch_sub(bytes, Ordering::Relaxed);
                    return Err(Error::MemoryBudgetExceeded {
                        used: prev.saturating_add(bytes),
                        budget: self.budget,
                    });
                }
                Ok(())
            }
            fn release(&self, bytes: usize) {
                self.used.fetch_sub(bytes, Ordering::Relaxed);
            }
            fn statement_micros(&self) -> i64 {
                0
            }
            fn time_zone(&self) -> &crate::TimeZone {
                &crate::TimeZone::UTC
            }
            fn is_read_only(&self) -> bool {
                false
            }
            fn enum_def(&self, _id: crate::EnumTypeId) -> Option<alloc::sync::Arc<crate::EnumDef>> {
                None
            }
            fn random_u64(&self) -> u64 {
                crate::ctx::default_random_u64()
            }
            fn hash_seed(&self) -> (u64, u64) {
                (0, 0)
            }
        }
        struct Tracked(alloc::sync::Arc<Inner>);
        impl Resources for Tracked {
            fn check_cancel(&self) -> Result<()> {
                self.0.check_cancel()
            }
            fn reserve(&self, bytes: usize) -> Result<()> {
                self.0.reserve(bytes)
            }
            fn release(&self, bytes: usize) {
                self.0.release(bytes)
            }
            fn tracked_resources(&self) -> crate::ctx::SharedResources {
                crate::ctx::SharedResources::new(alloc::sync::Arc::clone(&self.0)
                    as alloc::sync::Arc<dyn Resources + Send + Sync>)
            }
            fn statement_micros(&self) -> i64 {
                0
            }
            fn time_zone(&self) -> &crate::TimeZone {
                self.0.time_zone()
            }
            fn is_read_only(&self) -> bool {
                self.0.is_read_only()
            }
            fn enum_def(&self, id: crate::EnumTypeId) -> Option<alloc::sync::Arc<crate::EnumDef>> {
                self.0.enum_def(id)
            }
            fn random_u64(&self) -> u64 {
                self.0.random_u64()
            }
            fn hash_seed(&self) -> (u64, u64) {
                self.0.hash_seed()
            }
        }

        let rc = Tracked(alloc::sync::Arc::new(Inner {
            budget: 64,
            used: AtomicUsize::new(0),
        }));
        let big = alloc::format!(r#"{{"a":"{}"}}"#, "x".repeat(2048));
        let mut b = JsonbPathStatsBuilder::new();
        assert!(matches!(
            b.push_json(&big, &rc),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert_eq!(rc.0.used.load(Ordering::Relaxed), 0);

        let mut ok_b = JsonbPathStatsBuilder::new();
        ok_b.push_json(r#"{"a":"v"}"#, &crate::ctx::Unmetered { micros: 0 })
            .unwrap();
        let stats = ok_b.finish();
        let huge = alloc::format!(
            r#"{{"a":"{}"}}"#,
            "x".repeat(MAX_SELECTIVITY_LITERAL_BYTES + 16)
        );
        assert_eq!(stats.contains_selectivity(&huge), None);
    }
}
