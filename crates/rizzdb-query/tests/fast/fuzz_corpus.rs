//! Deterministic seed-corpus replay and time-bounded fuzz smoke for the `sql_frontend` target.

#![allow(clippy::unwrap_used, clippy::disallowed_methods)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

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
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fuzz/corpus/sql_frontend")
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
            "committed seed `{name}` drifted from seed_corpus_sql()"
        );
    }
    files
}

fn mutate_sql_input(rng: &mut SplitMix64, pool: &[Vec<u8>], buf: &mut Vec<u8>) {
    const TOKENS: &[&[u8]] = &[
        b" SELECT ",
        b" WHERE ",
        b" JOIN ",
        b" GROUP BY ",
        b" ORDER BY ",
        b" LIMIT 0 ",
        b" COALESCE(",
        b" NULLIF(",
        b" CASE WHEN ",
        b" DECIMAL(18, 4) ",
        b" payload.brand ",
        b" MATCH 'wifi*' ",
        b" BM25(items, 'a') ",
        b" $1 ",
        b" -9223372036854775808 ",
        b" ((((((",
        b"))))))",
        b"'\xFF\x00'",
    ];
    buf.clear();
    buf.extend_from_slice(&pool[rng.below(pool.len())]);
    let ops = 1 + rng.below(5);
    for _ in 0..ops {
        match rng.below(6) {
            0 if !buf.is_empty() => {
                let idx = rng.below(buf.len());
                buf[idx] ^= 1u8 << (rng.below(8) as u32);
            }
            1 if !buf.is_empty() => {
                let idx = rng.below(buf.len());
                buf[idx] = rng.next_u64() as u8;
            }
            2 if !buf.is_empty() => {
                let start = rng.below(buf.len());
                let end = (start + 1 + rng.below(16)).min(buf.len());
                buf.drain(start..end);
            }
            3 if buf.len() < 8192 => {
                let tok = TOKENS[rng.below(TOKENS.len())];
                let pos = rng.below(buf.len() + 1);
                buf.splice(pos..pos, tok.iter().copied());
            }
            4 if pool.len() > 1 && buf.len() < 8192 => {
                let other = &pool[rng.below(pool.len())];
                if !other.is_empty() {
                    let cut_a = rng.below(buf.len() + 1);
                    let cut_b = rng.below(other.len());
                    buf.truncate(cut_a);
                    buf.extend_from_slice(&other[cut_b..]);
                }
            }
            _ if buf.len() < 8192 => {
                let n = 1 + rng.below(24);
                let byte = b'(' + (rng.below(2) as u8);
                buf.extend(std::iter::repeat_n(byte, n));
            }
            _ => {}
        }
    }
}

#[test]
fn sql_frontend_fuzz_corpus_replay_and_mutations() {
    let expected = rizzdb_sql::seed_corpus_sql();
    let files = load_or_sync_corpus(&corpus_dir(), &expected);

    // 1. Every baseline seed must parse cleanly and exercise the frontend pipeline.
    for (name, bytes) in &expected {
        let sql = std::str::from_utf8(bytes).unwrap();
        assert!(
            rizzdb_sql::ast::parse_sql(sql).is_ok(),
            "baseline SQL seed `{name}` failed parse_sql"
        );
    }

    // 2. Replay every committed corpus file.
    let mut pool: Vec<Vec<u8>> = Vec::with_capacity(files.len() + 32);
    for bytes in files.values() {
        rizzdb_sql::fuzz_sql_bytes(bytes);
        pool.push(bytes.clone());
    }

    // 3. Deterministic fast mutations (< 1 s) or time-bounded fuzz smoke (`RIZZDB_FUZZ_SMOKE_SECS`).
    let base_seed = rizzdb_seed::env_seed().unwrap_or(0x5249_5A5A_5351_4C01);
    let smoke_secs = std::env::var("RIZZDB_FUZZ_SMOKE_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&s| s > 0);

    let mut rng = SplitMix64::new(base_seed);
    let mut scratch = Vec::with_capacity(512);
    if let Some(secs) = smoke_secs {
        let start = Instant::now();
        let budget = Duration::from_secs(secs);
        let mut iters = 0u64;
        while start.elapsed() < budget {
            for _ in 0..64 {
                mutate_sql_input(&mut rng, &pool, &mut scratch);
                rizzdb_sql::fuzz_sql_bytes(&scratch);
                if pool.len() < 96
                    && let Ok(s) = std::str::from_utf8(&scratch)
                    && rizzdb_sql::ast::parse_sql(s).is_ok()
                {
                    pool.push(scratch.clone());
                }
                iters += 1;
            }
        }
        eprintln!(
            "[fuzz-smoke] sql_frontend: {iters} execs in {:.2}s",
            start.elapsed().as_secs_f64()
        );
    } else {
        rizzdb_seed::for_seeds([base_seed], |seed| {
            let mut local_rng = SplitMix64::new(seed);
            for _ in 0..160 {
                mutate_sql_input(&mut local_rng, &pool, &mut scratch);
                rizzdb_sql::fuzz_sql_bytes(&scratch);
            }
        });
    }
}
