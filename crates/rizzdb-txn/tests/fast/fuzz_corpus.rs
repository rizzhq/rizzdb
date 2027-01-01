//! Deterministic seed-corpus replay, baseline liveness assertions, and time-bounded fuzz smoke
//! across all six on-disk storage/index/WAL/manifest fuzz targets (`lsm_run`, `fts_decoder`,
//! `jbm_decoder`, `idx_decoder`, `wal_decoder`, `manifest_decoder`).

#![allow(clippy::unwrap_used, clippy::disallowed_methods)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rizzdb_log::codec::decode_record;
use rizzdb_log::manifest::{ManifestDecode, ManifestEdit, ManifestV2};
use rizzdb_log::wal::SegmentHeader;
use rizzdb_lsm::encoding::Encoding;
use rizzdb_txn::testing::{
    VALUE_CHUNK_SEED_MAGIC, decode_tagged_value_chunk_seed, fuzz_blob_bytes, fuzz_core_parsers,
    fuzz_fts_bytes, fuzz_idx_bytes, fuzz_jbm_bytes, fuzz_lsm_run_bytes, fuzz_manifest_bytes,
    fuzz_spill_bytes, fuzz_wal_bytes, seed_corpus_blob, seed_corpus_core_parsers, seed_corpus_fts,
    seed_corpus_idx, seed_corpus_jbm, seed_corpus_lsm_run, seed_corpus_manifest, seed_corpus_spill,
    seed_corpus_wal,
};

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

fn corpus_dir(target: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fuzz/corpus")
        .join(target)
}

fn load_or_sync_corpus(
    target: &str,
    expected: &[(&'static str, Vec<u8>)],
) -> BTreeMap<String, Vec<u8>> {
    let dir = corpus_dir(target);
    if std::env::var_os("RIZZDB_WRITE_FUZZ_CORPUS").is_some() {
        std::fs::create_dir_all(&dir).unwrap();
        for (name, bytes) in expected {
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
            "committed seed `{name}` in `{target}` drifted from seed generator"
        );
    }
    files
}

fn mutate_binary_input(rng: &mut SplitMix64, pool: &[Vec<u8>], buf: &mut Vec<u8>) {
    const INTERESTING_U32: [u32; 8] = [0, 1, 4, 16, 128, 0x7FFF, 0xFFFF, u32::MAX];
    buf.clear();
    buf.extend_from_slice(&pool[rng.below(pool.len())]);
    let ops = 1 + rng.below(6);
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
            2 if buf.len() >= 4 => {
                let idx = rng.below(buf.len() - 3);
                let val = INTERESTING_U32[rng.below(INTERESTING_U32.len())].to_le_bytes();
                buf[idx..idx + 4].copy_from_slice(&val);
            }
            3 if !buf.is_empty() => {
                let s = rng.below(buf.len());
                let e = (s + 1 + rng.below(16)).min(buf.len());
                buf.drain(s..e);
            }
            4 if buf.len() < 16384 => {
                let n = 1 + rng.below(16);
                let byte = rng.next_u64() as u8;
                let pos = rng.below(buf.len() + 1);
                buf.splice(pos..pos, std::iter::repeat_n(byte, n));
            }
            _ if pool.len() > 1 && buf.len() < 16384 => {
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

fn run_decoder_fuzz_suite(
    target: &str,
    default_seed: u64,
    fast_iters: usize,
    files: BTreeMap<String, Vec<u8>>,
    fuzzer: fn(&[u8]),
) {
    let pool: Vec<Vec<u8>> = files.into_values().collect();
    for bytes in &pool {
        fuzzer(bytes);
    }

    let base_seed = rizzdb_seed::env_seed().unwrap_or(default_seed);
    let smoke_secs = std::env::var("RIZZDB_FUZZ_SMOKE_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&s| s > 0);

    let mut scratch = Vec::with_capacity(2048);
    if let Some(secs) = smoke_secs {
        let mut rng = SplitMix64::new(base_seed);
        let start = Instant::now();
        let budget = Duration::from_secs(secs);
        let mut iters = 0u64;
        while start.elapsed() < budget {
            for _ in 0..32 {
                mutate_binary_input(&mut rng, &pool, &mut scratch);
                fuzzer(&scratch);
                iters += 1;
            }
        }
        eprintln!(
            "[fuzz-smoke] {target}: {iters} execs in {:.2}s",
            start.elapsed().as_secs_f64()
        );
    } else {
        rizzdb_seed::for_seeds([base_seed], |seed| {
            let mut rng = SplitMix64::new(seed);
            for _ in 0..fast_iters {
                mutate_binary_input(&mut rng, &pool, &mut scratch);
                fuzzer(&scratch);
            }
        });
    }
}

#[test]
fn fuzz_corpus_lsm_run_replay_and_mutations() {
    let expected = seed_corpus_lsm_run();
    let files = load_or_sync_corpus("lsm_run", &expected);

    // Assert every VC seed decodes cleanly and all 11 ValueChunk encodings are covered.
    let mut seen_encodings = BTreeSet::new();
    for (name, bytes) in &expected {
        if bytes.starts_with(&VALUE_CHUNK_SEED_MAGIC) {
            let enc = decode_tagged_value_chunk_seed(bytes)
                .unwrap_or_else(|e| panic!("VC seed `{name}` failed ValueChunk::full: {e}"));
            seen_encodings.insert(enc as u8);
        } else {
            assert!(
                bytes.starts_with(b"RZRUN\0\0\x01"),
                "engine run seed `{name}` missing RZRUN magic"
            );
        }
    }
    let all_encodings = [
        Encoding::For,
        Encoding::Float,
        Encoding::Bool,
        Encoding::Dict,
        Encoding::Plain,
        Encoding::Rle,
        Encoding::Fsst,
        Encoding::DictFsst,
        Encoding::JsonShredded,
        Encoding::Delta2,
        Encoding::FloatXor,
    ];
    for enc in all_encodings {
        assert!(
            seen_encodings.contains(&(enc as u8)),
            "lsm_run seed corpus is missing live ValueChunk encoding {enc:?}"
        );
    }

    run_decoder_fuzz_suite(
        "lsm_run",
        0x5249_5A5A_4C53_4D01,
        120,
        files,
        fuzz_lsm_run_bytes,
    );
}

#[test]
fn fuzz_corpus_fts_decoder_replay_and_mutations() {
    let expected = seed_corpus_fts();
    let files = load_or_sync_corpus("fts_decoder", &expected);

    for (name, bytes) in &expected {
        assert!(
            rizzdb_txn::testing::decode_fts_seg_seed(bytes),
            "baseline FTS .seg seed `{name}` failed full decode/query"
        );
    }

    run_decoder_fuzz_suite(
        "fts_decoder",
        0x5249_5A5A_4654_5301,
        120,
        files,
        fuzz_fts_bytes,
    );
}

#[test]
fn fuzz_corpus_jbm_decoder_replay_and_mutations() {
    let expected = seed_corpus_jbm();
    let files = load_or_sync_corpus("jbm_decoder", &expected);

    for (name, bytes) in &expected {
        assert!(
            rizzdb_txn::testing::decode_jbm_seg_seed(bytes),
            "baseline JBM .seg seed `{name}` failed full decode/query"
        );
    }

    run_decoder_fuzz_suite(
        "jbm_decoder",
        0x5249_5A5A_4A42_4D01,
        160,
        files,
        fuzz_jbm_bytes,
    );
}

#[test]
fn fuzz_corpus_idx_decoder_replay_and_mutations() {
    let expected = seed_corpus_idx();
    let files = load_or_sync_corpus("idx_decoder", &expected);

    for (name, bytes) in &expected {
        assert!(
            rizzdb_txn::testing::decode_idx_seg_seed(bytes),
            "baseline bitmap .seg seed `{name}` failed full decode/query"
        );
    }

    run_decoder_fuzz_suite(
        "idx_decoder",
        0x5249_5A5A_4944_5801,
        120,
        files,
        fuzz_idx_bytes,
    );
}

#[test]
fn fuzz_corpus_wal_decoder_replay_and_mutations() {
    let expected = seed_corpus_wal();
    let files = load_or_sync_corpus("wal_decoder", &expected);

    assert!(SegmentHeader::parse(&files["wal_segment_ddl_dml"]).is_some());
    assert!(decode_record(&files["wal_raw_catalog_record"]).is_ok());
    assert!(decode_record(&files["wal_raw_commit_record"]).is_ok());

    run_decoder_fuzz_suite(
        "wal_decoder",
        0x5249_5A5A_5741_4C01,
        120,
        files,
        fuzz_wal_bytes,
    );
}

#[test]
fn fuzz_corpus_manifest_decoder_replay_and_mutations() {
    let expected = seed_corpus_manifest();
    let files = load_or_sync_corpus("manifest_decoder", &expected);

    let name = "MANIFEST-00000000000000000001";
    let ManifestDecode::Valid(snap) =
        ManifestV2::decode_outcome(name, &files["manifest_v9_snapshot"])
    else {
        panic!("baseline manifest snapshot failed decode");
    };
    assert_eq!(snap.index_segments.len(), 3);
    assert_eq!(snap.blobs.len(), 2);

    let ManifestDecode::Valid(with_edit) =
        ManifestV2::decode_outcome(name, &files["manifest_v9_with_edit"])
    else {
        panic!("baseline manifest with_edit failed decode");
    };
    assert_eq!(with_edit.index_segments.len(), 3);
    assert_eq!(with_edit.blobs.len(), 3);
    assert!(ManifestEdit::decode(&files["manifest_raw_edit_payload"]).is_ok());

    run_decoder_fuzz_suite(
        "manifest_decoder",
        0x5249_5A5A_4D41_4E01,
        160,
        files,
        fuzz_manifest_bytes,
    );
}

#[test]
fn fuzz_corpus_blob_decoder_replay_and_mutations() {
    let expected = seed_corpus_blob();
    let files = load_or_sync_corpus("blob_decoder", &expected);

    run_decoder_fuzz_suite(
        "blob_decoder",
        0x5249_5A5A_424C_4201,
        160,
        files,
        fuzz_blob_bytes,
    );
}

#[test]
fn fuzz_corpus_spill_decoder_replay_and_mutations() {
    let expected = seed_corpus_spill();
    let files = load_or_sync_corpus("spill_decoder", &expected);

    run_decoder_fuzz_suite(
        "spill_decoder",
        0x5249_5A5A_5350_4C01,
        160,
        files,
        fuzz_spill_bytes,
    );
}

#[test]
fn fuzz_corpus_core_parsers_replay_and_mutations() {
    let expected = seed_corpus_core_parsers();
    let files = load_or_sync_corpus("core_parsers", &expected);

    // Baseline liveness assertions verifying each parser family decodes its seed cleanly.
    assert!(
        rizzdb_core::JsonTape::parse(std::str::from_utf8(&files["json_nested"][1..]).unwrap())
            .is_ok()
    );
    assert!(rizzdb_core::Decimal::decode_pg_binary(&files["decimal_pg_binary"][1..]).is_ok());
    assert!(
        rizzdb_core::TimestampMicros::parse_pg_tz(
            std::str::from_utf8(&files["timestamp_tz"][1..]).unwrap()
        )
        .is_ok()
    );
    assert!(
        rizzdb_core::ArrayVal::parse_pg_text(
            rizzdb_core::ArrayElemType::Int64,
            std::str::from_utf8(&files["array_text_int"][1..]).unwrap(),
        )
        .is_ok()
    );
    assert!(
        rizzdb_core::array::decode_pg_binary_array_val(&files["array_pg_binary_int4"][1..], None)
            .is_ok()
    );
    let oid_bytes = &files["pg_binary_int8"][1..];
    let oid = i32::from_be_bytes(oid_bytes[..4].try_into().unwrap());
    assert!(
        rizzdb_core::DataType::decode_pg_binary_oid(oid, &oid_bytes[4..])
            .unwrap()
            .is_ok()
    );
    assert!(
        rizzdb_core::TimeMicros::parse(std::str::from_utf8(&files["time_text"][1..]).unwrap())
            .is_ok()
    );
    assert!(
        rizzdb_core::Interval::parse(std::str::from_utf8(&files["interval_text"][1..]).unwrap())
            .is_ok()
    );
    assert!(
        rizzdb_core::TimeZone::parse(std::str::from_utf8(&files["timezone_name"][1..]).unwrap())
            .is_ok()
    );
    let enum_def = rizzdb_txn::testing::fuzz_core_enum_def();
    let enum_lookup_fn =
        |id: rizzdb_core::EnumTypeId| (id == enum_def.id).then(|| std::sync::Arc::clone(&enum_def));
    let enum_lookup: rizzdb_core::ctx::EnumLookup<'_> = &enum_lookup_fn;
    assert!(
        rizzdb_core::ArrayVal::parse_pg_text_with_enums(
            rizzdb_core::ArrayElemType::Enum(enum_def.id),
            std::str::from_utf8(&files["array_text_enum"][1..]).unwrap(),
            &rizzdb_core::TimeZone::Utc,
            enum_lookup,
        )
        .is_ok()
    );
    for seed_name in ["pg_binary_time", "pg_binary_interval", "pg_binary_enum"] {
        let raw = &files[seed_name][1..];
        let o = i32::from_be_bytes(raw[..4].try_into().unwrap());
        assert!(
            rizzdb_core::DataType::decode_pg_binary_oid_with_enums(o, &raw[4..], enum_lookup)
                .unwrap()
                .is_ok(),
            "seed `{seed_name}` failed binary OID decode"
        );
    }

    run_decoder_fuzz_suite(
        "core_parsers",
        0x5249_5A5A_434F_5201,
        240,
        files,
        fuzz_core_parsers,
    );
}
