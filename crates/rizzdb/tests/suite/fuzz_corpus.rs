//! Deterministic seed-corpus replay and time-bounded fuzz smoke for the `sql_structured` target.

#![allow(clippy::unwrap_used, clippy::disallowed_methods)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rizzdb::testing::{fuzz_sql_structured_bytes, seed_corpus_sql_structured};

struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper.max(1)
    }
}

fn corpus_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fuzz/corpus/sql_structured")
}

fn load_or_sync_corpus(
    dir: &Path,
    expected: &[(&'static str, Vec<u8>)],
) -> BTreeMap<String, Vec<u8>> {
    if std::env::var_os("RIZZDB_WRITE_FUZZ_CORPUS").is_some() {
        std::fs::create_dir_all(dir).unwrap();
        for (name, bytes) in expected {
            std::fs::write(dir.join(name), bytes).unwrap();
        }
    }
    let mut files = BTreeMap::new();
    for entry in std::fs::read_dir(dir).unwrap_or_else(|e| {
        panic!(
            "missing committed fuzz corpus directory {}: {e}",
            dir.display()
        )
    }) {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_file() {
            let name = entry.file_name().to_string_lossy().into_owned();
            files.insert(name, std::fs::read(entry.path()).unwrap());
        }
    }
    assert!(
        !files.is_empty(),
        "corpus directory {} must not be empty",
        dir.display()
    );
    for (name, baseline) in expected {
        let on_disk = files
            .get(*name)
            .unwrap_or_else(|| panic!("missing baseline seed `{name}` in {}", dir.display()));
        assert_eq!(
            on_disk, baseline,
            "committed seed `{name}` in `sql_structured` drifted from seed generator"
        );
    }
    files
}

fn mutate_bytes(rng: &mut SplitMix64, pool: &[Vec<u8>], buf: &mut Vec<u8>) {
    buf.clear();
    buf.extend_from_slice(&pool[rng.below(pool.len())]);
    let ops = 1 + rng.below(5);
    for _ in 0..ops {
        match rng.below(5) {
            0 if !buf.is_empty() => {
                let idx = rng.below(buf.len());
                buf[idx] ^= 1u8 << (rng.below(8) as u32);
            }
            1 if !buf.is_empty() => {
                let idx = rng.below(buf.len());
                buf[idx] = rng.next_u64() as u8;
            }
            2 if !buf.is_empty() => {
                let s = rng.below(buf.len());
                let e = (s + 1 + rng.below(8)).min(buf.len());
                buf.drain(s..e);
            }
            3 if buf.len() < 512 => {
                let n = 1 + rng.below(12);
                let pos = rng.below(buf.len() + 1);
                let extra: Vec<u8> = (0..n).map(|_| rng.next_u64() as u8).collect();
                buf.splice(pos..pos, extra);
            }
            _ if pool.len() > 1 && buf.len() < 512 => {
                let other = &pool[rng.below(pool.len())];
                if !other.is_empty() {
                    let cut_a = rng.below(buf.len() + 1);
                    let cut_b = rng.below(other.len());
                    buf.truncate(cut_a);
                    buf.extend_from_slice(&other[cut_b..]);
                }
            }
            _ => {}
        }
    }
}

fn env_seed() -> Option<u64> {
    let raw = std::env::var("RIZZDB_SEED").ok()?;
    let trimmed = raw.trim();
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        u64::from_str_radix(hex, 16).ok()
    } else {
        trimmed.parse::<u64>().ok()
    }
}

#[test]
fn fuzz_corpus_sql_structured_replay_and_mutations() {
    let expected = seed_corpus_sql_structured();
    let files = load_or_sync_corpus(&corpus_dir(), &expected);
    let pool: Vec<Vec<u8>> = files.into_values().collect();
    for bytes in &pool {
        fuzz_sql_structured_bytes(bytes);
    }

    let base_seed = env_seed().unwrap_or(0x5249_5A5A_5351_4C02);
    let smoke_secs = std::env::var("RIZZDB_FUZZ_SMOKE_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&s| s > 0);

    let mut scratch = Vec::with_capacity(256);
    if let Some(secs) = smoke_secs {
        let mut rng = SplitMix64::new(base_seed);
        let start = Instant::now();
        let budget = Duration::from_secs(secs);
        let mut iters = 0u64;
        while start.elapsed() < budget {
            for _ in 0..8 {
                mutate_bytes(&mut rng, &pool, &mut scratch);
                fuzz_sql_structured_bytes(&scratch);
                iters += 1;
            }
        }
        eprintln!(
            "[fuzz-smoke] sql_structured: {iters} execs in {:.2}s",
            start.elapsed().as_secs_f64()
        );
    } else {
        let mut rng = SplitMix64::new(base_seed);
        for _ in 0..24 {
            mutate_bytes(&mut rng, &pool, &mut scratch);
            fuzz_sql_structured_bytes(&scratch);
        }
    }
}
