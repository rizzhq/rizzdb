//! Track 2 Benchmark: Zero-copy `BloomView` directly over `SlabCache` bytes vs. production
//! `rizzdb_lsm::bloom::BloomFilter::decode` (heap-allocating `Box<[u64]>`).
#![allow(clippy::disallowed_methods)]

use std::hint::black_box;
use std::sync::Arc;
use std::time::Instant;

use rizzdb_core::{CountingAlloc, QueryAllocScope, QueryAllocStats};
use rizzdb_lsm::bloom::{BloomFilter, key_hash};
use rizzlang_slab_cache::{
    BloomView, CacheKey, DEFAULT_SLAB_BYTES, EntryTag, MemoryArbitrator, SlabCache,
};

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc::new();

fn main() {
    // Build a realistic 100k-key Bloom filter (~125 KiB -> 16 KiB for 13k keys inline in 128 KiB slab).
    let n_keys = 12_000u64;
    let hashes: Vec<u64> = (0..n_keys).map(|i| key_hash(&i.to_le_bytes())).collect();
    let prod_filter = BloomFilter::build(&hashes, 10);
    let mut encoded = Vec::with_capacity(prod_filter.encoded_len());
    prod_filter.encode_into(&mut encoded);
    let probe_hashes: Vec<u64> = (0..20_000u64)
        .map(|i| key_hash(&(i + 5_000).to_le_bytes()))
        .collect();

    println!(
        "=== Track 2 H2.1 Zero-Copy BloomView vs. Heap BloomFilter::decode (filter = {} B, {} keys) ===",
        encoded.len(),
        n_keys
    );

    // 1. Cold-meta decode + 1 probe (50,000 iterations)
    let iters = 50_000usize;
    {
        let qstats = QueryAllocStats::new();
        let _scope = QueryAllocScope::enter(Arc::clone(&qstats));
        let t0 = Instant::now();
        let mut hits = 0u64;
        for i in 0..iters {
            let v = BloomView::view(&encoded, n_keys).expect("valid");
            if v.may_contain(probe_hashes[i % probe_hashes.len()]) {
                hits += 1;
            }
        }
        let elapsed = t0.elapsed();
        let snap = qstats.snapshot();
        black_box(hits);
        println!(
            "  [BloomView   decode+probe] time={:.2}ms  ns/op={:.1}  alloc_count={}  alloc_bytes={} B",
            elapsed.as_secs_f64() * 1e3,
            elapsed.as_nanos() as f64 / iters as f64,
            snap.alloc_count,
            snap.alloc_bytes,
        );
    }
    {
        let qstats = QueryAllocStats::new();
        let _scope = QueryAllocScope::enter(Arc::clone(&qstats));
        let t0 = Instant::now();
        let mut hits = 0u64;
        for i in 0..iters {
            let f = BloomFilter::decode(&encoded).expect("valid");
            if f.may_contain(probe_hashes[i % probe_hashes.len()]) {
                hits += 1;
            }
        }
        let elapsed = t0.elapsed();
        let snap = qstats.snapshot();
        black_box(hits);
        println!(
            "  [BloomFilter decode+probe] time={:.2}ms  ns/op={:.1}  alloc_count={}  alloc_bytes={:.1} MiB",
            elapsed.as_secs_f64() * 1e3,
            elapsed.as_nanos() as f64 / iters as f64,
            snap.alloc_count,
            snap.alloc_bytes as f64 / (1024.0 * 1024.0),
        );
    }

    // 2. End-to-end zero-copy probe directly inside SlabCache::get_with (200,000 probes)
    let arb = MemoryArbitrator::new(16 * 1024 * 1024, DEFAULT_SLAB_BYTES, 0);
    let cache = SlabCache::new(arb);
    let ck = CacheKey {
        file_id: 7,
        offset: 4096,
        part: u32::MAX,
    };
    cache
        .insert(ck, EntryTag::BloomFilter, &encoded)
        .expect("cached inline");

    let probe_iters = 200_000usize;
    let qstats = QueryAllocStats::new();
    let _scope = QueryAllocScope::enter(Arc::clone(&qstats));
    let t0 = Instant::now();
    let mut hits = 0u64;
    for i in 0..probe_iters {
        let h = probe_hashes[i % probe_hashes.len()];
        let found = cache
            .get_with(ck, |_, bytes| {
                BloomView::view(bytes, n_keys)
                    .map(|v| v.may_contain(h))
                    .unwrap_or(false)
            })
            .unwrap_or(false);
        if found {
            hits += 1;
        }
    }
    let elapsed = t0.elapsed();
    let snap = qstats.snapshot();
    black_box(hits);
    println!(
        "  [SlabCache + BloomView   ] time={:.2}ms  ns/op={:.1}  alloc_count={}  alloc_bytes={} B",
        elapsed.as_secs_f64() * 1e3,
        elapsed.as_nanos() as f64 / probe_iters as f64,
        snap.alloc_count,
        snap.alloc_bytes,
    );
}
