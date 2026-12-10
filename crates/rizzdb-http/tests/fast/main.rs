//! Consolidated `fast` integration test binary for `rizzdb-http`: deterministic seed-corpus
//! replay, request-smuggling liveness checks, and time-bounded fuzz smoke (`http_request`).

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
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fuzz/corpus/http_request")
}

fn mutate_http_input(rng: &mut SplitMix64, pool: &[Vec<u8>], buf: &mut Vec<u8>) {
    const TOKENS: &[&[u8]] = &[
        b"\r\n",
        b"\r\n\r\n",
        b"GET /?a=%20&b=+ HTTP/1.1\r\n",
        b"POST /x HTTP/1.0\r\n",
        b"Content-Length: 0\r\n",
        b"Content-Length: 99999999\r\n",
        b"Content-Length: 4\r\nContent-Length: 7\r\n",
        b"Transfer-Encoding: chunked\r\n",
        b"Connection: keep-alive\r\n",
        b"Connection: close\r\n",
        b"%FF%00%25%",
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
                let s = rng.below(buf.len());
                let e = (s + 1 + rng.below(20)).min(buf.len());
                buf.drain(s..e);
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
                let n = 1 + rng.below(600);
                buf.extend(std::iter::repeat_n(b'A', n));
            }
            _ => {}
        }
    }
}

#[test]
fn fuzz_corpus_http_request_replay_and_mutations() {
    let expected = rizzdb_http::seed_corpus_http();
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
            "committed seed `{name}` drifted from seed_corpus_http()"
        );
    }

    // Verify liveness of baseline seeds: pipeline produces two 200 responses, smuggling produces 501, duplicate CL produces 400.
    let pipe_out =
        String::from_utf8_lossy(&rizzdb_http::fuzz_http_bytes(&files["keepalive_pipeline"]))
            .into_owned();
    assert_eq!(
        pipe_out.matches("HTTP/1.1 200 OK").count(),
        2,
        "got: {pipe_out}"
    );
    let chunked_out = String::from_utf8_lossy(&rizzdb_http::fuzz_http_bytes(
        &files["smuggling_chunked_501"],
    ))
    .into_owned();
    assert!(
        chunked_out.starts_with("HTTP/1.1 501 "),
        "got: {chunked_out}"
    );
    let dup_out =
        String::from_utf8_lossy(&rizzdb_http::fuzz_http_bytes(&files["duplicate_cl_400"]))
            .into_owned();
    assert!(dup_out.starts_with("HTTP/1.1 400 "), "got: {dup_out}");

    let pool: Vec<Vec<u8>> = files.into_values().collect();
    for bytes in &pool {
        let _ = rizzdb_http::fuzz_http_bytes(bytes);
    }

    let seed = env_seed(0x5249_5A5A_4854_5450);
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
            for _ in 0..64 {
                mutate_http_input(&mut rng, &pool, &mut scratch);
                let _ = rizzdb_http::fuzz_http_bytes(&scratch);
                iters += 1;
            }
        }
        eprintln!(
            "[fuzz-smoke] http_request: {iters} execs in {:.2}s",
            start.elapsed().as_secs_f64()
        );
    } else {
        for _ in 0..200 {
            mutate_http_input(&mut rng, &pool, &mut scratch);
            let _ = rizzdb_http::fuzz_http_bytes(&scratch);
        }
    }
}
