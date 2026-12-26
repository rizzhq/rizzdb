//! Deterministic seed-corpus replay, protocol response liveness assertions, and time-bounded
//! fuzz smoke for the `pgwire_protocol` target.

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

fn env_seed(default: u64) -> u64 {
    std::env::var("RIZZDB_SEED")
        .ok()
        .and_then(|s| {
            s.strip_prefix("0x")
                .or_else(|| s.strip_prefix("0X"))
                .map_or_else(
                    || s.parse::<u64>().ok(),
                    |h| u64::from_str_radix(h, 16).ok(),
                )
        })
        .unwrap_or(default)
}

fn corpus_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fuzz/corpus/pgwire_protocol")
}

fn mutate_pgwire_input(rng: &mut SplitMix64, pool: &[Vec<u8>], buf: &mut Vec<u8>) {
    const FRAMES: &[&[u8]] = &[
        b"Q\0\0\0\x0eSELECT 1 + 1;\0",
        b"Q\0\0\0\x0bCHECKPOINT\0",
        b"P\0\0\0\x16s\0SELECT $1::INT\0\0\x01\0\0\0\x14",
        b"B\0\0\0\x0e\0s\0\0\0\0\x01\xff\xff\xff\xff\0\0",
        b"D\0\0\0\x07Ss\0",
        b"D\0\0\0\x06P\0",
        b"E\0\0\0\x09\0\0\0\0\x01",
        b"C\0\0\0\x07Ss\0",
        b"H\0\0\0\x04",
        b"S\0\0\0\x04",
        b"X\0\0\0\x04",
        b"?\0\0\0\x04",
    ];
    buf.clear();
    buf.extend_from_slice(&pool[rng.below(pool.len())]);
    let ops = 1 + rng.below(4);
    for _ in 0..ops {
        match rng.below(6) {
            0 if !buf.is_empty() => {
                let idx = rng.below(buf.len());
                buf[idx] ^= 1u8 << (rng.below(8) as u32);
            }
            1 if !buf.is_empty() => {
                let idx = rng.below(buf.len());
                buf[idx] = [0u8, 1, 4, 0x7F, 0x80, 0xFF][rng.below(6)];
            }
            2 if !buf.is_empty() => {
                let s = rng.below(buf.len());
                let e = (s + 1 + rng.below(12)).min(buf.len());
                buf.drain(s..e);
            }
            3 if buf.len() < 8192 => {
                let frame = FRAMES[rng.below(FRAMES.len())];
                let pos = rng.below(buf.len() + 1);
                buf.splice(pos..pos, frame.iter().copied());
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
            _ => {}
        }
    }
}

#[test]
fn fuzz_corpus_pgwire_protocol_replay_and_mutations() {
    let expected = rizzdb_server::seed_corpus_pgwire();
    let dir = corpus_dir();
    if std::env::var_os("RIZZDB_WRITE_FUZZ_CORPUS").is_some() {
        std::fs::create_dir_all(&dir).unwrap();
        for (name, bytes) in &expected {
            std::fs::write(dir.join(name), bytes).unwrap();
        }
    }

    let mut files = BTreeMap::new();
    for entry in std::fs::read_dir(&dir).unwrap_or_else(|e| {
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
    assert!(!files.is_empty());
    for (name, baseline) in &expected {
        assert_eq!(
            files.get(*name).unwrap(),
            baseline,
            "committed seed `{name}` drifted from seed_corpus_pgwire()"
        );
    }

    // Verify baseline transcripts actually complete handshake, execute queries, and emit ReadyForQuery ('Z').
    // The baseline transcripts must not depend on host speed: the fuzz harness's 50 ms statement
    // timeout can expire on a loaded host, so they run with a timeout no host reaches.
    let baseline = |name: &str| {
        rizzdb_server::fuzz_pgwire_standalone_with_timeout(&files[name], Duration::from_secs(60))
    };
    let simple_out = baseline("pgwire_simple_ssl");
    let simple_dbg = String::from_utf8_lossy(&simple_out);
    assert!(
        simple_out.starts_with(b"NR"),
        "expected SSL 'N' + AuthOk 'R': {simple_dbg}"
    );
    assert!(
        simple_out.contains(&b'Z'),
        "missing ReadyForQuery in simple transcript: {simple_dbg}"
    );
    assert!(
        simple_out.windows(5).any(|w| w == b"42501"),
        "expected unprivileged CHECKPOINT to emit SQLSTATE 42501: {simple_dbg}"
    );

    let ext_out = baseline("pgwire_extended_portal");
    let ext_dbg = String::from_utf8_lossy(&ext_out);
    assert!(
        ext_out.windows(5).any(|w| w == b"1\0\0\0\x04"),
        "missing ParseComplete: {ext_dbg}"
    );
    assert!(
        ext_out.windows(5).any(|w| w == b"2\0\0\0\x04"),
        "missing BindComplete: {ext_dbg}"
    );
    assert!(
        ext_out.windows(5).any(|w| w == b"s\0\0\0\x04"),
        "missing PortalSuspended: {ext_dbg}"
    );
    assert!(
        ext_out.windows(5).any(|w| w == b"3\0\0\0\x04"),
        "missing CloseComplete: {ext_dbg}"
    );

    let copy_out = baseline("pgwire_copy_in_out");
    let copy_dbg = String::from_utf8_lossy(&copy_out);
    assert!(
        copy_out.windows(6).any(|w| w == b"COPY 1") && copy_out.windows(6).any(|w| w == b"COPY 3"),
        "expected COPY 1 (IN) and COPY 3 (OUT) in pgwire_copy_in_out: {copy_dbg}"
    );
    assert_eq!(
        baseline("pgwire_x509_der_sha256").len(),
        32,
        "expected 32-byte SHA-256 tls-server-end-point hash for RSA-SHA256 DER seed"
    );
    assert_eq!(
        baseline("pgwire_x509_der_ecdsa").len(),
        32,
        "expected 32-byte SHA-256 tls-server-end-point hash for ECDSA-SHA256 DER seed"
    );

    let auth_out = baseline("pgwire_auth_maintenance");
    let auth_dbg = String::from_utf8_lossy(&auth_out);
    assert!(
        auth_out.windows(10).any(|w| w == b"CHECKPOINT"),
        "privileged CHECKPOINT must emit CommandComplete: {auth_dbg}"
    );

    let pool: Vec<Vec<u8>> = files.into_values().collect();
    for bytes in &pool {
        let _ = rizzdb_server::fuzz_pgwire_standalone(bytes);
    }

    let seed = env_seed(0x5249_5A5A_5047_5733);
    // Shown when a mutated input panics the harness: rerun with this seed.
    eprintln!("pgwire mutations: RIZZDB_SEED={seed:#x}");
    let mut rng = SplitMix64::new(seed);
    let mut scratch = Vec::with_capacity(1024);
    let smoke_secs = std::env::var("RIZZDB_FUZZ_SMOKE_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&s| s > 0);

    if let Some(secs) = smoke_secs {
        let start = Instant::now();
        let budget = Duration::from_secs(secs);
        let mut iters = 0u64;
        while start.elapsed() < budget {
            for _ in 0..8 {
                mutate_pgwire_input(&mut rng, &pool, &mut scratch);
                let _ = rizzdb_server::fuzz_pgwire_standalone(&scratch);
                iters += 1;
            }
        }
        eprintln!(
            "[fuzz-smoke] pgwire_protocol: {iters} execs in {:.2}s",
            start.elapsed().as_secs_f64()
        );
    } else {
        for _ in 0..24 {
            mutate_pgwire_input(&mut rng, &pool, &mut scratch);
            let _ = rizzdb_server::fuzz_pgwire_standalone(&scratch);
        }
    }
}
