//! Phase 26 exit 3, `l0_cost_per_flushed_byte` (ADR-0037 decision 4, "Cost"; spec, "Freeze and
//! level-0 rules"): a simulation of level 0 over run sizes only, driven by the picker's own
//! level-0 rules ([`level0_rule`], [`level0_score`]) on synthetic sizes: no I/O, no
//! tombstones, random keys (every L0 → L1 merge takes the whole level-1 overlap `O`),
//! `l0_trigger` 4, `l0_stop` 12, one step run to completion before the next flush.
//!
//! **Protocol** (pre-registered, spec exit 3; round 3 M4): flush sizes `f ∈ {64, 128, 256,
//! 512} KiB ∪ {1, 2, 4, 8, 16} MiB`, each as a uniform stream and as a varying one (sizes
//! uniform in `[f/3, 3f]`, 10 seeds), against a fixed `O` of 32, 40 and 48 MiB, each case run
//! until it has flushed `50 × O` bytes, for `l0_overlap_ratio ∈ {1, 2, 4}`. The cost is the
//! output bytes of intra-L0 merges plus those of L0 → L1 merges (`B0 + O`) over the flushed
//! bytes. **Selection:** the ratio with the lowest maximum over every gated case and seed;
//! ratios within 5 % of that maximum tie and the smaller wins; the selected ratio must be
//! [`DEFAULT_L0_OVERLAP_RATIO`], and its maximum at most 8. Adversarial size streams are
//! reported, not gated.

use rizzdb_lsm::CompactionConfig;
use rizzdb_lsm::compact::{
    DEFAULT_L0_OVERLAP_RATIO, Level0Rule, level0_cap, level0_rule, level0_score,
};

const KIB: u64 = 1 << 10;
const MIB: u64 = 1 << 20;

const RATIOS: [u64; 3] = [1, 2, 4];
const OVERLAPS: [u64; 3] = [32 * MIB, 40 * MIB, 48 * MIB];
const FLUSHES: [u64; 9] = [
    64 * KIB,
    128 * KIB,
    256 * KIB,
    512 * KIB,
    MIB,
    2 * MIB,
    4 * MIB,
    8 * MIB,
    16 * MIB,
];
const SEEDS: u64 = 10;
/// Each case flushes this many times `O`.
const FLUSHED_OVER_O: u64 = 50;
/// The gate on the selected ratio's maximum.
const GATE: f64 = 8.0;

fn config(ratio: u64) -> CompactionConfig {
    CompactionConfig {
        l0_trigger: 4,
        l0_stop: 12,
        l0_overlap_ratio: ratio,
        ..CompactionConfig::default()
    }
}

/// SplitMix64: a fixed, seeded stream (the protocol's seeds are 0..10, not `RIZZDB_SEED`).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Uniform in `[lo, hi]`.
    fn between(&mut self, lo: u64, hi: u64) -> u64 {
        lo + self.next() % (hi - lo + 1)
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Outcome {
    flushed: u64,
    rewritten: u64,
    flushes: u64,
    steps: u64,
    /// The most steps after one flush.
    max_steps: u64,
    /// The most level-0 runs after a flush's steps.
    max_runs: usize,
    into_l1: u64,
}

impl Outcome {
    fn cost(&self) -> f64 {
        self.rewritten as f64 / self.flushed as f64
    }
}

/// Runs level 0 against a fixed `overlap` until `50 × overlap` bytes are flushed.
fn simulate(mut next: impl FnMut() -> u64, overlap: u64, ratio: u64) -> Outcome {
    let config = config(ratio);
    let mut l0: Vec<u64> = Vec::new(); // newest first
    let mut out = Outcome::default();
    while out.flushed < FLUSHED_OVER_O * overlap {
        let f = next().max(1);
        l0.insert(0, f);
        out.flushed += f;
        out.flushes += 1;
        let mut steps = 0;
        while let Some(rule) = level0_rule(&l0, overlap, &config) {
            // The picker compacts level 0 only at a score of at least 1.
            let (num, den) = level0_score(Some(&rule), &l0, overlap, &config);
            assert!(num >= den, "a level-0 rule below score 1: {rule:?} {l0:?}");
            steps += 1;
            match rule {
                Level0Rule::IntoLevel1 => {
                    out.rewritten += l0.iter().sum::<u64>() + overlap;
                    out.into_l1 += 1;
                    l0.clear();
                }
                Level0Rule::Group(range) => {
                    assert!(range.len() >= config.l0_trigger, "{range:?}");
                    let merged: u64 = l0[range.clone()].iter().sum();
                    out.rewritten += merged;
                    l0.splice(range, [merged]);
                }
                Level0Rule::Pair(i) => {
                    assert!(l0.len() >= level0_cap(&config));
                    let merged = l0[i] + l0[i + 1];
                    out.rewritten += merged;
                    l0.splice(i..i + 2, [merged]);
                }
            }
            assert!(steps < 64, "level 0 does not settle: {l0:?}");
        }
        out.steps += steps;
        out.max_steps = out.max_steps.max(steps);
        out.max_runs = out.max_runs.max(l0.len());
    }
    out
}

fn uniform(f: u64) -> impl FnMut() -> u64 {
    move || f
}

fn varying(f: u64, seed: u64) -> impl FnMut() -> u64 {
    let mut rng = Rng(seed);
    move || rng.between(f / 3, 3 * f)
}

fn cycle(sizes: Vec<u64>) -> impl FnMut() -> u64 {
    let mut i = 0;
    move || {
        let s = sizes[i % sizes.len()];
        i += 1;
        s
    }
}

fn label(f: u64) -> String {
    if f >= MIB {
        format!("{} MiB", f / MIB)
    } else {
        format!("{} KiB", f / KIB)
    }
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    let n = v.len();
    if n % 2 == 1 {
        v[n / 2]
    } else {
        f64::midpoint(v[n / 2 - 1], v[n / 2])
    }
}

/// The adversarial streams of round 3 (reported, not gated): 64 KiB alternating with 4.01 ×
/// 64 KiB, the cycle [65, 64, 257] KiB, and a stream found by a hill climb against the factor-4
/// group rule (`hill_climb_adversarial_stream`), fixed here.
fn adversarial() -> Vec<(&'static str, Vec<u64>)> {
    vec![
        (
            "64 KiB / 4.01 × 64 KiB",
            vec![64 * KIB, 64 * KIB * 401 / 100],
        ),
        ("[65, 64, 257] KiB", vec![65 * KIB, 64 * KIB, 257 * KIB]),
        (
            "hill-climbed",
            HILL_CLIMBED.iter().map(|k| k * KIB).collect(),
        ),
    ]
}

/// The hill climb's stream (KiB per flush, repeated), from `hill_climb_adversarial_stream`.
const HILL_CLIMBED: [u64; 8] = [33, 64, 64, 45, 16, 300, 75, 64];

#[test]
fn l0_cost_per_flushed_byte() {
    // Per ratio: (stream, f, O) → the costs over seeds, and the outcome extremes.
    let mut maxima = [0.0f64; 3];
    let mut rows = Vec::new();
    let mut max_runs = 0;
    let mut steps_per_flush = [0.0f64; 3];
    let mut max_steps = 0;
    let mut min_into_l1 = u64::MAX;
    for (ri, &ratio) in RATIOS.iter().enumerate() {
        let (mut steps, mut flushes) = (0u64, 0u64);
        for &o in &OVERLAPS {
            for &f in &FLUSHES {
                for stream in ["uniform", "varying"] {
                    let outcomes: Vec<Outcome> = (0..SEEDS)
                        .map(|seed| {
                            if stream == "uniform" {
                                simulate(uniform(f), o, ratio)
                            } else {
                                simulate(varying(f, seed), o, ratio)
                            }
                        })
                        .collect();
                    for out in &outcomes {
                        min_into_l1 = min_into_l1.min(out.into_l1);
                        max_runs = max_runs.max(out.max_runs);
                        max_steps = max_steps.max(out.max_steps);
                        steps += out.steps;
                        flushes += out.flushes;
                    }
                    let costs: Vec<f64> = outcomes.iter().map(Outcome::cost).collect();
                    let max = costs.iter().copied().fold(0.0, f64::max);
                    maxima[ri] = maxima[ri].max(max);
                    rows.push((ratio, o, f, stream, median(costs), max));
                }
            }
        }
        steps_per_flush[ri] = steps as f64 / flushes as f64;
    }
    // The table: per case, median and maximum over the seeds at each ratio.
    eprintln!("l0_cost_per_flushed_byte: median / maximum over {SEEDS} seeds");
    eprintln!("| O | f | stream | ratio 1 | ratio 2 | ratio 4 |");
    eprintln!("| --- | --- | --- | --- | --- | --- |");
    for &o in &OVERLAPS {
        for &f in &FLUSHES {
            for stream in ["uniform", "varying"] {
                let cell = |ratio: u64| {
                    let r = rows
                        .iter()
                        .find(|r| r.0 == ratio && r.1 == o && r.2 == f && r.3 == stream)
                        .expect("every case ran");
                    format!("{:.2} / {:.2}", r.4, r.5)
                };
                eprintln!(
                    "| {} | {} | {stream} | {} | {} | {} |",
                    label(o),
                    label(f),
                    cell(1),
                    cell(2),
                    cell(4)
                );
            }
        }
    }
    eprintln!(
        "maximum over every gated case and seed: ratio 1 {:.3}, ratio 2 {:.3}, ratio 4 {:.3}",
        maxima[0], maxima[1], maxima[2]
    );
    eprintln!(
        "steps per flush: {:.3} / {:.3} / {:.3}; most steps after one flush {max_steps}; \
         most level-0 runs after a flush's steps {max_runs}; fewest L0 → L1 merges in a case \
         {min_into_l1}",
        steps_per_flush[0], steps_per_flush[1], steps_per_flush[2]
    );
    // Adversarial streams (reported, not gated).
    for (name, sizes) in adversarial() {
        for &o in &OVERLAPS {
            let costs: Vec<String> = RATIOS
                .iter()
                .map(|&r| format!("{:.2}", simulate(cycle(sizes.clone()), o, r).cost()))
                .collect();
            eprintln!(
                "adversarial {name}, O {}: ratio 1/2/4 {}",
                label(o),
                costs.join(" / ")
            );
        }
    }
    // The pre-registered selection.
    let lowest = maxima.iter().copied().fold(f64::INFINITY, f64::min);
    let selected = RATIOS
        .iter()
        .zip(maxima)
        .find(|(_, m)| *m <= lowest * 1.05)
        .map(|(r, _)| *r)
        .expect("a ratio");
    let selected_max = maxima[RATIOS.iter().position(|r| *r == selected).expect("listed")];
    eprintln!("selected l0_overlap_ratio {selected} (maximum {selected_max:.3})");
    // `50 × O` flushed bytes give about 50 L0 → L1 merges per case (fewer at 16 MiB flushes,
    // where level 0 overshoots `O`).
    assert!(min_into_l1 >= 10, "few L0 → L1 merges: {min_into_l1}");
    assert!(
        max_runs <= level0_cap(&config(1)),
        "level 0 above the cap after its steps: {max_runs}"
    );
    assert!(
        selected_max <= GATE,
        "the selected ratio {selected}'s maximum {selected_max:.3} is above {GATE}: the \
         phase stops for a decision (spec exit 3)"
    );
    assert_eq!(
        DEFAULT_L0_OVERLAP_RATIO, selected,
        "the default must be the pre-registered selection's ratio"
    );
}

/// How [`HILL_CLIMBED`] was found (run by hand, `--ignored`): a hill climb over periodic
/// streams of 8 sizes in [16 KiB, 1 MiB] against `O` = 32 MiB at the default ratio, maximizing
/// the cost; it prints the best stream.
#[test]
#[ignore = "a search, run by hand; its result is fixed in HILL_CLIMBED"]
fn hill_climb_adversarial_stream() {
    let mut rng = Rng(26);
    let cost = |s: &[u64]| {
        simulate(
            cycle(s.iter().map(|k| k * KIB).collect()),
            32 * MIB,
            DEFAULT_L0_OVERLAP_RATIO,
        )
        .cost()
    };
    let mut best: Vec<u64> = vec![64; 8];
    let mut best_cost = cost(&best);
    for _ in 0..4_000 {
        let mut s = best.clone();
        let i = (rng.next() % 8) as usize;
        s[i] = match rng.next() % 3 {
            0 => rng.between(16, 1024),
            1 => (s[i] * 2).min(1024),
            _ => (s[i] / 2).max(16),
        };
        let c = cost(&s);
        if c > best_cost {
            best_cost = c;
            best = s;
        }
    }
    eprintln!("hill-climbed stream {best:?} KiB: cost {best_cost:.3}");
}

/// ADR-0037 rule 2 (spec exit 3, `tiered_group_selection`): the group starts at the newest
/// start whose `l0_trigger` runs have their largest at most 4 × their smallest, extends as far
/// as the rule allows (maximal), and is contiguous.
#[test]
fn tiered_group_selection() {
    let c = config(2);
    let rule = |sizes: &[u64]| level0_rule(sizes, 1 << 40, &c);
    // The newest four qualify, and the group extends over every run within the factor.
    assert_eq!(
        rule(&[10, 20, 30, 40, 11, 5000]),
        Some(Level0Rule::Group(0..5))
    );
    // Exactly 4 × qualifies; above it does not.
    assert_eq!(rule(&[10, 40, 10, 40]), Some(Level0Rule::Group(0..4)));
    assert_eq!(rule(&[10, 41, 10, 40]), None);
    // The newest qualifying start, not the largest group: start 1 qualifies first.
    assert_eq!(
        rule(&[1, 100, 100, 100, 100, 100, 100, 1]),
        Some(Level0Rule::Group(1..7))
    );
    // Contiguity: similar runs separated by a dissimilar one form no group of four.
    assert_eq!(rule(&[10, 10, 1000, 10, 10]), None);
    // Extension stops at the first run that breaks the factor, even if later ones fit again.
    assert_eq!(
        rule(&[10, 10, 10, 10, 100, 10, 10]),
        Some(Level0Rule::Group(0..4))
    );
    // Below `l0_trigger` runs: nothing (the cap starts at 10).
    assert_eq!(rule(&[10, 10, 10]), None);
    // The byte rule comes first: `B0 × ratio ≥ O`, or any run over an empty level 1.
    assert_eq!(
        level0_rule(&[10, 10, 10, 10], 80, &c),
        Some(Level0Rule::IntoLevel1)
    );
    assert_eq!(
        level0_rule(&[10, 10, 10, 10], 81, &c),
        Some(Level0Rule::Group(0..4))
    );
    assert_eq!(level0_rule(&[10], 0, &c), Some(Level0Rule::IntoLevel1));
    assert_eq!(level0_rule(&[], 0, &c), None);
}

/// ADR-0037 rule 3 (spec exit 3, `l0_cap_merges_cheapest_pair`): at `l0_stop − 2` runs (10;
/// under tiny settings too) with no group, the adjacent pair with the smallest sum is merged,
/// the newest such pair on a tie; below the cap nothing is.
#[test]
fn l0_cap_merges_cheapest_pair() {
    let c = config(2);
    assert_eq!(level0_cap(&c), 10);
    assert_eq!(
        level0_cap(&CompactionConfig { l0_trigger: 2, ..c }),
        10,
        "tiny settings keep l0_stop 12"
    );
    // Sizes alternating by more than 4 × pairwise: no group of four.
    let mut sizes: Vec<u64> = (0..10)
        .map(|i| {
            if i % 2 == 0 {
                1 << (2 * i)
            } else {
                3 << (2 * i)
            }
        })
        .collect();
    sizes.reverse(); // newest first: the smallest runs are the oldest
    assert_eq!(level0_rule(&sizes[..9], 1 << 60, &c), None, "below the cap");
    assert_eq!(
        level0_rule(&sizes, 1 << 60, &c),
        Some(Level0Rule::Pair(8)),
        "{sizes:?}"
    );
    // A tie goes to the newest pair.
    let tied = [64, 1, 1, 640, 6400, 64_000, 640_000, 6_400_000, 1, 1];
    assert_eq!(level0_rule(&tied, 1 << 60, &c), Some(Level0Rule::Pair(1)));
    // The score: `n / l0_trigger` under rules 2 and 3, 0 without a rule.
    let (num, den) = level0_score(Some(&Level0Rule::Pair(8)), &sizes, 1 << 60, &c);
    assert_eq!((num, den), (10, 4));
    assert_eq!(level0_score(None, &sizes[..9], 1 << 60, &c), (0, 1));
}

/// Review of 26a/4: an intra-L0 group has at least two runs whatever `l0_trigger` (1 made a
/// one-run group that never ended), and the cap fires at `l0_stop − 2` runs with a score of at
/// least 1 even when `l0_trigger` is above it.
#[test]
fn intra_l0_merges_need_two_runs_and_the_cap_ignores_the_trigger() {
    let one = CompactionConfig {
        l0_trigger: 1,
        ..config(2)
    };
    assert_eq!(level0_rule(&[5], 1 << 40, &one), None, "no one-run group");
    assert_eq!(
        level0_rule(&[5, 6], 1 << 40, &one),
        Some(Level0Rule::Group(0..2))
    );
    let high = CompactionConfig {
        l0_trigger: 100,
        ..config(2)
    };
    let sizes: Vec<u64> = (0..10).map(|i| 1 << (3 * i)).collect();
    let rule = level0_rule(&sizes, 1 << 60, &high);
    assert_eq!(rule, Some(Level0Rule::Pair(0)));
    let (num, den) = level0_score(rule.as_ref(), &sizes, 1 << 60, &high);
    assert!(num >= den, "the cap's score is at least 1: {num}/{den}");
    assert_eq!(
        level0_rule(&sizes[..9], 1 << 60, &high),
        None,
        "below the cap"
    );
}
