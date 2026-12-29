//! 60-token normalized shingle clone detection and `Det-Struct` scoring.

use super::SUBSYSTEMS;
use super::ast::FileMetrics;
use std::collections::{BTreeMap, BTreeSet, HashMap};

pub(super) type ClonePairs = Vec<(String, String, usize)>;
pub(super) type CloneStats = (BTreeMap<&'static str, (f64, f64)>, ClonePairs);

pub(super) fn compute_clones(files: &[FileMetrics], shingle_len: usize) -> CloneStats {
    let mut tok_ids: HashMap<&str, u64> = HashMap::new();
    let base: u64 = 1_000_003;
    let mut pow_base: u64 = 1;
    for _ in 1..shingle_len {
        pow_base = pow_base.wrapping_mul(base);
    }

    let mut index: HashMap<u64, Vec<(usize, usize)>> = HashMap::new();
    for (f_idx, fm) in files.iter().enumerate() {
        let len = fm.norm_tokens.len();
        if len < shingle_len {
            continue;
        }
        let mut ids = Vec::with_capacity(len);
        for t in &fm.norm_tokens {
            let next_id = tok_ids.len() as u64 + 1;
            let id = *tok_ids.entry(t.as_str()).or_insert(next_id);
            ids.push(id);
        }
        let mut h: u64 = 0;
        for &id in &ids[..shingle_len] {
            h = h.wrapping_mul(base).wrapping_add(id);
        }
        index.entry(h).or_default().push((f_idx, 0));
        for pos in 1..=len - shingle_len {
            let out_id = ids[pos - 1];
            let in_id = ids[pos + shingle_len - 1];
            h = h
                .wrapping_sub(out_id.wrapping_mul(pow_base))
                .wrapping_mul(base)
                .wrapping_add(in_id);
            index.entry(h).or_default().push((f_idx, pos));
        }
    }

    let mut intra_marks: Vec<Vec<u8>> = files
        .iter()
        .map(|f| vec![0u8; f.norm_tokens.len()])
        .collect();
    let mut cross_marks: Vec<Vec<u8>> = files
        .iter()
        .map(|f| vec![0u8; f.norm_tokens.len()])
        .collect();
    let mut pair_counts: HashMap<(usize, usize), usize> = HashMap::new();

    for occs in index.values() {
        if occs.len() < 2 {
            continue;
        }
        let mut by_file: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for &(f_idx, pos) in occs {
            by_file.entry(f_idx).or_default().push(pos);
        }
        if by_file.len() == 1 {
            let positions = by_file.values().next().map_or(&[][..], Vec::as_slice);
            if positions
                .last()
                .zip(positions.first())
                .is_none_or(|(&last, &first)| last.saturating_sub(first) < shingle_len)
            {
                continue;
            }
        }

        let distinct_files: Vec<usize> = by_file.keys().copied().collect();
        let mut subsystems_hit: BTreeSet<&'static str> = BTreeSet::new();
        let mut files_per_sub: HashMap<&'static str, usize> = HashMap::new();
        for &f_idx in &distinct_files {
            let sub = files[f_idx].subsystem;
            subsystems_hit.insert(sub);
            *files_per_sub.entry(sub).or_default() += 1;
        }
        let is_cross = subsystems_hit.len() > 1;

        if (2..=12).contains(&distinct_files.len()) {
            for a_i in 0..distinct_files.len() {
                for b_i in (a_i + 1)..distinct_files.len() {
                    *pair_counts
                        .entry((distinct_files[a_i], distinct_files[b_i]))
                        .or_default() += 1;
                }
            }
        }

        for &(f_idx, pos) in occs {
            let sub = files[f_idx].subsystem;
            let same_file_non_overlap = by_file.get(&f_idx).is_some_and(|ps| {
                ps.last()
                    .zip(ps.first())
                    .is_some_and(|(&last, &first)| last.saturating_sub(first) >= shingle_len)
            });
            let has_intra =
                files_per_sub.get(sub).copied().unwrap_or(0) > 1 || same_file_non_overlap;
            if has_intra {
                intra_marks[f_idx][pos..pos + shingle_len].fill(1);
            }
            if is_cross {
                cross_marks[f_idx][pos..pos + shingle_len].fill(1);
            }
        }
    }

    let mut sub_totals: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut sub_intra: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut sub_cross: BTreeMap<&'static str, usize> = BTreeMap::new();
    for (f_idx, fm) in files.iter().enumerate() {
        *sub_totals.entry(fm.subsystem).or_default() += fm.norm_tokens.len();
        *sub_intra.entry(fm.subsystem).or_default() +=
            intra_marks[f_idx].iter().filter(|&&b| b != 0).count();
        *sub_cross.entry(fm.subsystem).or_default() +=
            cross_marks[f_idx].iter().filter(|&&b| b != 0).count();
    }

    let mut dup_pcts = BTreeMap::new();
    for sub in SUBSYSTEMS {
        let tot = sub_totals.get(sub.slug).copied().unwrap_or(0);
        if tot == 0 {
            dup_pcts.insert(sub.slug, (0.0, 0.0));
        } else {
            #[allow(clippy::cast_precision_loss)]
            let intra = 100.0 * sub_intra.get(sub.slug).copied().unwrap_or(0) as f64 / tot as f64;
            #[allow(clippy::cast_precision_loss)]
            let cross = 100.0 * sub_cross.get(sub.slug).copied().unwrap_or(0) as f64 / tot as f64;
            dup_pcts.insert(sub.slug, (intra, cross));
        }
    }

    let mut pairs: Vec<((usize, usize), usize)> = pair_counts.into_iter().collect();
    pairs.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| files[a.0.0].rel.cmp(&files[b.0.0].rel))
            .then_with(|| files[a.0.1].rel.cmp(&files[b.0.1].rel))
    });
    let top_pairs = pairs
        .into_iter()
        .take(12)
        .map(|((a, b), c)| (files[a].rel.clone(), files[b].rel.clone(), c))
        .collect();

    (dup_pcts, top_pairs)
}

pub(super) fn percentile(mut values: Vec<usize>, pct: f64) -> usize {
    if values.is_empty() {
        return 0;
    }
    values.sort_unstable();
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    let idx = (((pct / 100.0) * values.len() as f64).ceil() as usize)
        .saturating_sub(1)
        .min(values.len() - 1);
    values[idx]
}

#[allow(clippy::too_many_arguments, clippy::cast_precision_loss)]
pub(super) fn compute_det_struct_score(
    prod_loc: usize,
    big_file_loc_share: f64,
    max_file_loc: usize,
    fn_count: usize,
    p95_fn_loc: usize,
    p95_cog: usize,
    fns_high_cog: usize,
    dup_intra_pct: f64,
    dup_cross_pct: f64,
    panics: usize,
    oracle_gaps: usize,
) -> f64 {
    let mut score = 10.0;
    // 1. File modularity (max -2.5)
    score -= (2.0 * big_file_loc_share).min(2.0);
    if max_file_loc > 3000 {
        score -= 0.5;
    }
    // 2. Function cognitive complexity & size (max -2.0)
    score -= (0.04 * p95_cog.saturating_sub(15) as f64).min(1.0);
    score -= (0.01 * p95_fn_loc.saturating_sub(60) as f64).min(0.5);
    if fn_count > 0 && (fns_high_cog as f64 / fn_count as f64) > 0.05 {
        score -= 0.5;
    }
    // 3. DRY-ness (60-token normalized clones; 3% baseline tolerance; max -3.0)
    let dup_eff = dup_intra_pct + 0.5 * dup_cross_pct;
    score -= (0.08 * (dup_eff - 3.0).max(0.0)).min(3.0);
    // 4. Static panic/unwrap surface density (per 10k prod LOC; max -1.0)
    let density = if prod_loc > 0 {
        10_000.0 * panics as f64 / prod_loc as f64
    } else {
        0.0
    };
    score -= (0.18 * (1.0 + density).log2()).min(1.0);
    // 5. Applicable oracle blind spots (max -1.5)
    score -= (0.50 * oracle_gaps as f64).min(1.5);
    (score.clamp(0.0, 10.0) * 10.0).round() / 10.0
}

pub(super) fn fmt_commas(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        let rem = s.len() - i;
        if i > 0 && rem.is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

pub(super) fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}
