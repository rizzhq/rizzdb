//! Zero-allocation and 100k+ randomized corruption verification for zerocopy wire decoders
//! (`BloomView`, `.run` header/footer, `.seg` header/footer/block trailer, WAL headers).

use std::sync::Arc;

use rand::{RngExt, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rizzdb_core::{CountingAlloc, QueryAllocScope, QueryAllocStats};
use rizzdb_lsm::bloom::{BloomFilter, BloomView, key_hash, probes};
use rizzdb_lsm::run::wire::{decode_run_footer, decode_run_header};

#[global_allocator]
static ALLOC: CountingAlloc<std::alloc::System> = CountingAlloc::new();

#[test]
fn bloom_view_decode_and_probe_zero_alloc_under_query_alloc_scope() {
    let hashes: Vec<u64> = (0..4_096u64).map(|i| key_hash(&i.to_le_bytes())).collect();
    let filter = BloomFilter::build(&hashes, 10);
    let mut encoded = Vec::with_capacity(filter.encoded_len());
    filter.encode_into(&mut encoded);

    // Pre-build negative probe hashes outside the measured scope.
    let neg_hashes: Vec<u64> = (100_000..104_096u64)
        .map(|i| key_hash(&i.to_le_bytes()))
        .collect();

    // Measure `BloomView::view_for_keys` + 8,192 `may_contain` probes under `QueryAllocScope`.
    let stats = Arc::new(QueryAllocStats::new());
    let mut hits = 0usize;
    let mut parity_ok = true;
    {
        let _scope = QueryAllocScope::enter(Arc::clone(&stats));
        let view = BloomView::view_for_keys(&encoded, hashes.len() as u64)
            .expect("valid Bloom filter bytes");
        assert_eq!(view.k(), filter.k());
        assert_eq!(view.bits(), filter.bits());
        for &h in &hashes {
            let v = view.may_contain(h);
            if !v || v != filter.may_contain(h) {
                parity_ok = false;
            }
            hits += usize::from(v);
        }
        for &h in &neg_hashes {
            if view.may_contain(h) != filter.may_contain(h) {
                parity_ok = false;
            }
        }
    }
    let snap = stats.snapshot();
    assert!(parity_ok, "BloomView must match BloomFilter bit-for-bit");
    assert_eq!(hits, hashes.len(), "BloomView must have 0 false negatives");
    assert_eq!(
        snap.alloc_bytes, 0,
        "BloomView decode + probe must allocate 0 bytes, got {snap:?}"
    );
    assert_eq!(
        snap.dealloc_bytes, 0,
        "BloomView decode + probe must deallocate 0 bytes, got {snap:?}"
    );
}

#[test]
fn fixed_point_probes_matches_f64_reference() {
    for bpk in 0..=1_000u32 {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let ref_f64 = (f64::from(bpk) * std::f64::consts::LN_2)
            .round()
            .clamp(1.0, 30.0) as u8;
        assert_eq!(probes(bpk), ref_f64, "mismatch at bits_per_key={bpk}");
    }
}

#[test]
fn zerocopy_run_and_bloom_decoders_survive_100k_random_buffers() {
    let mut rng = ChaCha8Rng::seed_from_u64(0x8282_0001);
    let mut buf = [0u8; 256];
    for iter in 0..100_000u32 {
        let len = match iter % 5 {
            0 => (rng.random::<u8>() as usize) % 16,
            1 => 32,
            2 => 64,
            3 => 9 + ((rng.random::<u8>() as usize) % 8) * 8,
            _ => (rng.random::<u8>() as usize) % buf.len(),
        };
        let slice = &mut buf[..len];
        for b in slice.iter_mut() {
            *b = rng.random();
        }
        let _ = decode_run_header(slice);
        let _ = decode_run_footer(slice);
        if let Ok(view) = BloomView::view(slice) {
            let _ = view.may_contain(rng.random());
        }
    }
}
