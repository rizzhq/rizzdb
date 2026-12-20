//! Larger-than-memory nightly oracle (`ADR-0088`, `ADR-0080`, `ADR-0089`).
//!
//! Runs the full engine with a tight unified `MemoryManager` budget (default `64 MiB`) over
//! several GiB (`>= 10x` budget, default `2,048 MiB` = `32x`) of combined row-primary LSM,
//! column-primary LSM, out-of-row large blobs (`> 4 KiB`), ordered indexes, bitmap/facet indexes,
//! JSON bitmap indexes, and full-text (BM25) indexes.
//!
//! Stages exercised and verified against deterministic exact math plus a small OLTP delta map:
//! 1. **Load:** Direct-run bounded `bulk_load` of `items` (row LSM with out-of-row `.blb` values)
//!    and `orders` (column LSM), followed by online builds of all five secondary indexes and a
//!    flushing checkpoint + GC.
//! 2. **OLTP:** Interleaved transactional inserts, updates (modifying indexed columns, FTS text,
//!    JSON attributes, and toggling inline/out-of-row payloads), deletes, and PK point lookups
//!    across the key space (forcing evictable Bloom/index metadata pressure).
//! 3. **Search & Facets:** Exact-count and ordering checks across BM25 full-text search, bitmap
//!    facet counts + banded price filters, JSON path bitmap filters, and ordered index scans.
//! 4. **Analytics & Spilling Operators:** Streaming `ORDER BY` (external merge sort), `GROUP BY`
//!    (partitioned hash aggregate), `SELECT DISTINCT`, and `INNER JOIN` (Grace hash join) under
//!    the engine's `MemoryClass::Query` share (`budget / 8`), asserting `SpillBytes > 0`,
//!    `SpillFiles > 0`, exact results, zero leaked pool bytes, and zero leftover `qspill-*` files.
//! 5. **Reopen:** Clean close and reopen from `StdVfs` under the same budget, asserting zero
//!    index rebuilds and re-verifying PK/blob reads, OLTP mutations, FTS, JSON, and bitmap facets.
//! 6. **Bounds:** Records logical data size, on-disk size, budget, peak RSS (`VmHWM`), and peak
//!    live heap, asserting `logical_data_bytes >= require_min_ratio * budget_bytes` and
//!    `peak_rss_bytes <= max_rss_multiple * budget_bytes`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use rizzdb_core::profile::{Counter, capture};
use rizzdb_core::{Json, Row, TableId, Value};
use rizzdb_log::StdVfs;
use rizzdb_query::{QueryMemoryPool, Statement, StreamItem, execute_sql, prepare_sql};
use rizzdb_txn::{
    BulkLoadMode, Durability, Engine, EngineConfig, LsmConfig, Maintenance, RowStorage,
};

use crate::eshop::peak_rss_kib;

const ADJ: [&str; 16] = [
    "amber", "brisk", "cobalt", "dusk", "ember", "frost", "glade", "harbor", "ivory", "jasper",
    "kelp", "lunar", "moss", "nickel", "opal", "pine",
];
const NOUN: [&str; 16] = [
    "anvil", "beacon", "compass", "delta", "engine", "falcon", "granite", "horizon", "island",
    "journal", "kernel", "lantern", "matrix", "nebula", "orbit", "prism",
];
const TIERS: [&str; 4] = ["bronze", "silver", "gold", "emerald"];
const REGIONS: [&str; 8] = ["na", "eu", "apac", "latam", "mea", "uk", "jp", "anz"];

const NOISE_LEN: usize = 65_536;
const LARGE_PAYLOAD_BYTES: usize = 10_240;
const INLINE_PAYLOAD_BYTES: usize = 1_536;
const ORDER_NOTE_BYTES: usize = 420;
const AVG_ITEM_BYTES: u64 = 2_720;
const AVG_ORDER_BYTES: u64 = 468;
const QUANTUM_MOD: i64 = 997;

/// Configuration for [`run_ltm_oracle`].
#[derive(Clone, Debug)]
pub struct LtmOracleOptions {
    /// Directory for database files (created if absent; cleared if present).
    pub dir: PathBuf,
    /// Unified engine `MemoryManager` budget in bytes (default: `64 MiB`).
    pub budget_bytes: u64,
    /// Target logical dataset size in bytes (default: `2,048 MiB` = `32x` of `64 MiB`).
    pub data_bytes: u64,
    /// Number of OLTP mutation/lookup operations (default: `2_000`).
    pub oltp_ops: usize,
    /// Maximum allowed ratio of peak resident set (`VmHWM`) to `budget_bytes` (default: `2.5`).
    pub max_rss_multiple: f64,
    /// Minimum required ratio of logical data bytes to `budget_bytes` (default: `10.0`).
    pub require_min_ratio: f64,
    /// Whether all four analytical operators (`sort`, `aggregate`, `distinct`, `hash_join`) must
    /// spill (`SpillBytes > 0 && SpillFiles > 0`).
    pub require_spills: bool,
    /// Deterministic PRNG seed.
    pub seed: u64,
}

impl Default for LtmOracleOptions {
    fn default() -> Self {
        Self {
            dir: PathBuf::new(),
            budget_bytes: 64 << 20,
            data_bytes: 2_048 << 20,
            oltp_ops: 2_000,
            max_rss_multiple: 2.5,
            require_min_ratio: 10.0,
            require_spills: true,
            seed: 1,
        }
    }
}

/// Spill telemetry for one analytical query.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OperatorSpill {
    /// Rows streamed out of the query.
    pub rows_out: u64,
    /// Bytes written to query spill files (`Counter::SpillBytes`).
    pub spill_bytes: u64,
    /// Spill files created (`Counter::SpillFiles`).
    pub spill_files: u64,
    /// Wall time of the query in milliseconds.
    pub elapsed_ms: u64,
}

/// On-disk footprint breakdown across the database directory.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiskFootprint {
    /// Total bytes across all files in the database directory.
    pub total_bytes: u64,
    /// Bytes in `.run` files (row, column, and ordered-index LSM runs).
    pub run_bytes: u64,
    /// Bytes in `.blb` files (out-of-row large values).
    pub blob_bytes: u64,
    /// Bytes in `.seg` files (bitmap, JSON bitmap, and FTS segments).
    pub seg_bytes: u64,
    /// Bytes in `wal-*` files.
    pub wal_bytes: u64,
}

/// Full report of one larger-than-memory oracle run.
#[derive(Clone, Debug)]
pub struct LtmOracleReport {
    /// Configured unified memory budget in bytes.
    pub budget_bytes: u64,
    /// Derived `MemoryClass::Query` share in bytes.
    pub query_share_bytes: u64,
    /// Actual logical row data generated and loaded in bytes.
    pub logical_data_bytes: u64,
    /// On-disk directory footprint after load + index builds + checkpoint.
    pub disk_after_load: DiskFootprint,
    /// Number of initial `items` rows loaded.
    pub items_loaded: i64,
    /// Number of initial `orders` rows loaded.
    pub orders_loaded: i64,
    /// Ratio `logical_data_bytes / budget_bytes`.
    pub data_budget_ratio: f64,
    /// Peak resident set (`VmHWM` from `/proc/self/status`) in bytes (`0` on non-Linux).
    pub peak_rss_bytes: u64,
    /// Peak live heap bytes observed by the caller's allocator hook.
    pub peak_heap_bytes: u64,
    /// Ratio `peak_rss_bytes / budget_bytes`.
    pub rss_budget_ratio: f64,
    /// Stage durations in milliseconds: `[load, index_build, oltp, search, analytics, reopen]`.
    pub stage_ms: [u64; 6],
    /// Spill telemetry for external merge sort.
    pub sort: OperatorSpill,
    /// Spill telemetry for partitioned hash aggregate.
    pub aggregate: OperatorSpill,
    /// Spill telemetry for partitioned distinct.
    pub distinct: OperatorSpill,
    /// Spill telemetry for Grace hash join.
    pub hash_join: OperatorSpill,
    /// Block cache evictions observed before reopen.
    pub cache_evictions: u64,
    /// Run-metadata cache hits before reopen.
    pub meta_hits: u64,
    /// Run-metadata cache misses before reopen.
    pub meta_misses: u64,
    /// Run-metadata bytes held in cache before reopen.
    pub meta_bytes: u64,
    /// Number of OLTP mutations applied (updates + inserts + deletes).
    pub oltp_mutations: usize,
    /// Number of OLTP PK point lookups verified.
    pub oltp_lookups: usize,
    /// Number of derived indexes rebuilt on reopen (expected `0`).
    pub reopen_rebuilt: usize,
    /// Whether all oracle correctness, spill, data-ratio, and RSS bounds passed.
    pub passed: bool,
    /// Any failure reason(s) when `passed == false`.
    pub failures: Vec<String>,
}

impl LtmOracleReport {
    /// Emits a single machine-readable JSON line for CI/nightly logs and milestone reports.
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "budget_bytes": self.budget_bytes,
            "budget_mib": self.budget_bytes as f64 / (1024.0 * 1024.0),
            "query_share_bytes": self.query_share_bytes,
            "logical_data_bytes": self.logical_data_bytes,
            "logical_data_mib": self.logical_data_bytes as f64 / (1024.0 * 1024.0),
            "on_disk_bytes": self.disk_after_load.total_bytes,
            "on_disk_mib": self.disk_after_load.total_bytes as f64 / (1024.0 * 1024.0),
            "run_bytes": self.disk_after_load.run_bytes,
            "blob_bytes": self.disk_after_load.blob_bytes,
            "seg_bytes": self.disk_after_load.seg_bytes,
            "items_loaded": self.items_loaded,
            "orders_loaded": self.orders_loaded,
            "data_budget_ratio": self.data_budget_ratio,
            "peak_rss_bytes": self.peak_rss_bytes,
            "peak_rss_mib": self.peak_rss_bytes as f64 / (1024.0 * 1024.0),
            "peak_heap_bytes": self.peak_heap_bytes,
            "peak_heap_mib": self.peak_heap_bytes as f64 / (1024.0 * 1024.0),
            "rss_budget_ratio": self.rss_budget_ratio,
            "stage_ms": {
                "load": self.stage_ms[0],
                "index_build": self.stage_ms[1],
                "oltp": self.stage_ms[2],
                "search": self.stage_ms[3],
                "analytics": self.stage_ms[4],
                "reopen": self.stage_ms[5],
            },
            "spills": {
                "sort": {
                    "rows_out": self.sort.rows_out,
                    "spill_bytes": self.sort.spill_bytes,
                    "spill_files": self.sort.spill_files,
                    "elapsed_ms": self.sort.elapsed_ms,
                },
                "aggregate": {
                    "rows_out": self.aggregate.rows_out,
                    "spill_bytes": self.aggregate.spill_bytes,
                    "spill_files": self.aggregate.spill_files,
                    "elapsed_ms": self.aggregate.elapsed_ms,
                },
                "distinct": {
                    "rows_out": self.distinct.rows_out,
                    "spill_bytes": self.distinct.spill_bytes,
                    "spill_files": self.distinct.spill_files,
                    "elapsed_ms": self.distinct.elapsed_ms,
                },
                "hash_join": {
                    "rows_out": self.hash_join.rows_out,
                    "spill_bytes": self.hash_join.spill_bytes,
                    "spill_files": self.hash_join.spill_files,
                    "elapsed_ms": self.hash_join.elapsed_ms,
                },
            },
            "cache_evictions": self.cache_evictions,
            "meta_hits": self.meta_hits,
            "meta_misses": self.meta_misses,
            "meta_bytes": self.meta_bytes,
            "oltp_mutations": self.oltp_mutations,
            "oltp_lookups": self.oltp_lookups,
            "reopen_rebuilt": self.reopen_rebuilt,
            "passed": self.passed,
            "failures": self.failures,
        })
    }
}

#[derive(Clone, Debug)]
struct ItemState {
    category: i64,
    brand: i64,
    price: i64,
    has_quantum: bool,
    has_beacon: bool,
    tier: &'static str,
    region: &'static str,
    payload_len: usize,
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

fn build_noise_buf(seed: u64) -> String {
    let mut s = String::with_capacity(NOISE_LEN + LARGE_PAYLOAD_BYTES + 64);
    let mut state = seed ^ 0xA5A5_5A5A_1357_9BDF;
    while s.len() < NOISE_LEN + LARGE_PAYLOAD_BYTES + 64 {
        state = splitmix64(state);
        for shift in (0..64).step_by(8) {
            let b = ((state >> shift) & 0xFF) as u8;
            // Printable ASCII alphanumeric mix so LZ4/FSST cannot collapse payloads to trivial runs.
            let ch = match b % 62 {
                0..=25 => b'a' + (b % 26),
                26..=51 => b'A' + ((b - 26) % 26),
                _ => b'0' + (b % 10),
            };
            s.push(char::from(ch));
        }
    }
    s
}

fn base_item_state(id: i64) -> ItemState {
    let u = u64::try_from(id).expect("non-negative id");
    let category = id % 32;
    let brand = (id / 32) % 128;
    let price = 100 + ((id * 7919) % 100_000);
    let has_quantum = id % QUANTUM_MOD == 0;
    let tier = TIERS[(u % 4) as usize];
    let region = REGIONS[((u / 4) % 8) as usize];
    let payload_len = if id % 8 == 0 {
        LARGE_PAYLOAD_BYTES
    } else {
        INLINE_PAYLOAD_BYTES
    };
    ItemState {
        category,
        brand,
        price,
        has_quantum,
        has_beacon: false,
        tier,
        region,
        payload_len,
    }
}

fn make_payload(noise: &str, id: i64, salt: u64, target_len: usize) -> String {
    let prefix = format!("i{id:08x}_{salt:02x}:");
    let rem = target_len.saturating_sub(prefix.len());
    let off = (splitmix64((id as u64).wrapping_add(salt.wrapping_mul(31))) as usize) % NOISE_LEN;
    let mut out = String::with_capacity(prefix.len() + rem);
    out.push_str(&prefix);
    out.push_str(&noise[off..off + rem]);
    out
}

fn make_order_note(noise: &str, order_id: i64) -> String {
    let prefix = format!("o{order_id:08x}:");
    let rem = ORDER_NOTE_BYTES.saturating_sub(prefix.len());
    let off = (splitmix64((order_id as u64).wrapping_mul(17) ^ 0x55AA) as usize) % NOISE_LEN;
    let mut out = String::with_capacity(prefix.len() + rem);
    out.push_str(&prefix);
    out.push_str(&noise[off..off + rem]);
    out
}

fn build_json_table() -> Vec<Json> {
    let mut table = Vec::with_capacity(4 * 8 * 16);
    for tier in TIERS {
        for region in REGIONS {
            for bucket in 0..16 {
                let s = format!(r#"{{"tier":"{tier}","region":"{region}","bucket":{bucket}}}"#);
                table.push(Json::parse(&s).expect("valid attrs json"));
            }
        }
    }
    table
}

fn json_index(id: i64) -> usize {
    let u = u64::try_from(id).expect("non-negative id") as usize;
    let tier = u % 4;
    let region = (u / 4) % 8;
    let bucket = u % 16;
    ((tier * 8) + region) * 16 + bucket
}

fn make_base_item_row(id: i64, noise: &str, jsons: &[Json]) -> (Row, u64) {
    let st = base_item_state(id);
    let u = u64::try_from(id).expect("non-negative id") as usize;
    let title = format!(
        "item_{:02} {} {} {}",
        u % 64,
        ADJ[u % 16],
        NOUN[(u / 16) % 16],
        if st.has_quantum {
            "quantum_needle"
        } else {
            "catalog_entry"
        }
    );
    let payload = make_payload(noise, id, 0, st.payload_len);
    let logical_bytes = 32 + title.len() as u64 + 56 + payload.len() as u64;
    let row = Row::new(vec![
        Value::Int64(id),
        Value::Int64(st.category),
        Value::Int64(st.brand),
        Value::Int64(st.price),
        Value::Text(title.into()),
        Value::Json(jsons[json_index(id)].clone()),
        Value::Text(payload.into()),
    ]);
    (row, logical_bytes)
}

fn order_fields(order_id: i64, n_items: i64, n_customers: i64) -> (i64, i64, i64, i64, i64) {
    let item_id = (order_id * 17) % n_items;
    let customer_id = order_id % n_customers;
    let region = order_id % 8;
    let qty = 1 + (order_id % 5);
    let amount = 10 + ((order_id * 3571) % 50_000);
    (item_id, customer_id, region, qty, amount)
}

fn make_order_row(order_id: i64, n_items: i64, n_customers: i64, noise: &str) -> (Row, u64) {
    let (item_id, customer_id, region, qty, amount) = order_fields(order_id, n_items, n_customers);
    let note = make_order_note(noise, order_id);
    let logical_bytes = 48 + note.len() as u64;
    let row = Row::new(vec![
        Value::Int64(order_id),
        Value::Int64(item_id),
        Value::Int64(customer_id),
        Value::Int64(region),
        Value::Int64(qty),
        Value::Int64(amount),
        Value::Text(note.into()),
    ]);
    (row, logical_bytes)
}

fn engine_config(budget_bytes: u64) -> EngineConfig {
    let mut cfg = EngineConfig {
        row_storage: RowStorage::Lsm,
        maintenance: Maintenance::Background { workers: 2 },
        ..EngineConfig::default()
    };
    cfg.lsm = LsmConfig {
        memory_budget: budget_bytes,
        ..LsmConfig::standard()
    };
    cfg.durable.segment_size = (budget_bytes / 4).clamp(1 << 20, 64 << 20);
    cfg
}

fn disk_footprint(dir: &Path) -> DiskFootprint {
    let mut fp = DiskFootprint::default();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return fp;
    };
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let len = meta.len();
        fp.total_bytes = fp.total_bytes.saturating_add(len);
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.ends_with(".run") {
            fp.run_bytes = fp.run_bytes.saturating_add(len);
        } else if name.ends_with(".blb") {
            fp.blob_bytes = fp.blob_bytes.saturating_add(len);
        } else if name.ends_with(".seg") {
            fp.seg_bytes = fp.seg_bytes.saturating_add(len);
        } else if name.starts_with("wal-") {
            fp.wal_bytes = fp.wal_bytes.saturating_add(len);
        }
    }
    fp
}

fn assert_no_leftover_spills(dir: &Path, label: &str) {
    let leftover: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            rizzdb_log::checkpoint::is_query_spill_name(&n).then_some(n)
        })
        .collect();
    assert!(
        leftover.is_empty(),
        "{label}: leftover query spill files on disk: {leftover:?}"
    );
}

fn query_single_i64(engine: &Engine, pool: &Arc<QueryMemoryPool>, sql: &str) -> i64 {
    let prep = prepare_sql(sql).unwrap_or_else(|e| panic!("prepare failed ({sql}): {e}"));
    let st = Arc::new(Statement::new().metered(Some(pool)));
    let ro = engine.begin_read_only();
    let mut out = None;
    st.run(&ro, || {
        prep.stream_query(&ro, &[], |item| {
            if let StreamItem::Batch(batch) = item
                && !batch.is_empty()
                && let Value::Int64(v) = batch.columns()[0].get(0)
            {
                out = Some(v);
            }
            Ok(())
        })
    })
    .unwrap_or_else(|e| panic!("query failed ({sql}): {e}"));
    drop(ro);
    assert_eq!(pool.used(), 0, "query pool leaked bytes on {sql}");
    out.unwrap_or_else(|| panic!("expected single Int64 row for {sql}"))
}

fn effective_item(
    id: i64,
    n_items: i64,
    mutated: &BTreeMap<i64, Option<ItemState>>,
) -> Option<ItemState> {
    if let Some(entry) = mutated.get(&id) {
        entry.clone()
    } else if (0..n_items).contains(&id) {
        Some(base_item_state(id))
    } else {
        None
    }
}

fn verify_search_and_facets(
    engine: &Engine,
    pool: &Arc<QueryMemoryPool>,
    n_items: i64,
    mutated: &BTreeMap<i64, Option<ItemState>>,
) {
    // 1. Exact FTS count for `quantum_needle` (base: id % 997 == 0, adjusted for OLTP delta).
    let mut expected_quantum = (n_items + QUANTUM_MOD - 1) / QUANTUM_MOD;
    let mut expected_beacon = 0_i64;
    let mut beacon_ids = BTreeSet::new();
    let mut expected_platinum = 0_i64;
    let mut expected_gold_eu = 0_i64;
    // Count base (tier=gold -> id % 4 == 2, region=eu -> (id / 4) % 8 == 1 => id % 32 == 6).
    if n_items > 6 {
        expected_gold_eu = (n_items - 1 - 6) / 32 + 1;
    }
    // Count base brand = 7 per category (brand = (id / 32) % 128 == 7 -> block of 32 consecutive ids
    // every 4096 ids: [7*32 .. 8*32) = [224 .. 256) mod 4096).
    let mut expected_brand7 = [0_i64; 32];
    for cat in 0..32_i64 {
        let first = 7 * 32 + cat;
        if n_items > first {
            expected_brand7[cat as usize] = (n_items - 1 - first) / 4096 + 1;
        }
    }
    // Count base (category = 3 AND price in [5000, 20000)).
    let mut expected_cat3_band = 0_i64;
    let mut id = 3_i64;
    while id < n_items {
        let p = 100 + ((id * 7919) % 100_000);
        if (5_000..20_000).contains(&p) {
            expected_cat3_band += 1;
        }
        id += 32;
    }

    // Apply exact OLTP mutation deltas.
    for (&mid, after) in mutated {
        if mid < n_items {
            let before = base_item_state(mid);
            if before.has_quantum {
                expected_quantum -= 1;
            }
            if before.tier == "gold" && before.region == "eu" {
                expected_gold_eu -= 1;
            }
            if before.brand == 7 {
                expected_brand7[before.category as usize] -= 1;
            }
            if before.category == 3 && (5_000..20_000).contains(&before.price) {
                expected_cat3_band -= 1;
            }
        }
        if let Some(st) = after {
            if st.has_quantum {
                expected_quantum += 1;
            }
            if st.has_beacon {
                expected_beacon += 1;
                beacon_ids.insert(mid);
            }
            if st.tier == "platinum" {
                expected_platinum += 1;
            }
            if st.tier == "gold" && st.region == "eu" {
                expected_gold_eu += 1;
            }
            if st.brand == 7 {
                expected_brand7[st.category as usize] += 1;
            }
            if st.category == 3 && (5_000..20_000).contains(&st.price) {
                expected_cat3_band += 1;
            }
        }
    }

    let got_quantum = query_single_i64(
        engine,
        pool,
        "SELECT COUNT(*) FROM items WHERE fts_match('quantum_needle')",
    );
    assert_eq!(got_quantum, expected_quantum, "FTS quantum_needle count");

    // 2. BM25 top-K search for OLTP-inserted/updated `oltp_beacon` token.
    let got_beacon_cnt = query_single_i64(
        engine,
        pool,
        "SELECT COUNT(*) FROM items WHERE fts_match('oltp_beacon')",
    );
    assert_eq!(got_beacon_cnt, expected_beacon, "FTS oltp_beacon count");
    let prep = prepare_sql(
        "SELECT id, bm25('oltp_beacon') AS score FROM items \
         WHERE fts_match('oltp_beacon') ORDER BY score DESC LIMIT 20",
    )
    .expect("prepare bm25");
    let st = Arc::new(Statement::new().metered(Some(pool)));
    let ro = engine.begin_read_only();
    let mut hits = 0usize;
    let mut seen_hits = BTreeSet::new();
    let mut prev_score: Option<rizzdb_core::F64> = None;
    st.run(&ro, || {
        prep.stream_query(&ro, &[], |item| {
            if let StreamItem::Batch(batch) = item {
                for r in 0..batch.len() {
                    let Value::Int64(hit_id) = batch.columns()[0].get(r) else {
                        panic!("expected Int64 id");
                    };
                    let Value::Float64(score) = batch.columns()[1].get(r) else {
                        panic!("expected Float64 bm25 score");
                    };
                    assert!(
                        beacon_ids.contains(&hit_id),
                        "bm25 returned unexpected id {hit_id}"
                    );
                    assert!(
                        seen_hits.insert(hit_id),
                        "bm25 returned duplicate id {hit_id}"
                    );
                    if let Some(ps) = prev_score {
                        assert!(
                            ps >= score,
                            "bm25 scores not non-increasing: {ps:?} < {score:?}"
                        );
                    }
                    prev_score = Some(score);
                    hits += 1;
                }
            }
            Ok(())
        })
    })
    .expect("run bm25");
    drop(ro);
    assert_eq!(pool.used(), 0, "query pool leaked on bm25");
    assert_eq!(hits, expected_beacon.min(20) as usize, "bm25 top-K count");

    // 3. Bitmap facet counts (GROUP BY category WHERE brand = 7) & banded price filter.
    let prep = prepare_sql(
        "SELECT category, COUNT(*) FROM items WHERE brand = 7 GROUP BY category ORDER BY category",
    )
    .expect("prepare facet");
    let st = Arc::new(Statement::new().metered(Some(pool)));
    let ro = engine.begin_read_only();
    let mut got_brand7 = [0_i64; 32];
    st.run(&ro, || {
        prep.stream_query(&ro, &[], |item| {
            if let StreamItem::Batch(batch) = item {
                for r in 0..batch.len() {
                    let Value::Int64(c) = batch.columns()[0].get(r) else {
                        panic!("expected Int64 category");
                    };
                    let Value::Int64(cnt) = batch.columns()[1].get(r) else {
                        panic!("expected Int64 count");
                    };
                    got_brand7[c as usize] = cnt;
                }
            }
            Ok(())
        })
    })
    .expect("run facet");
    drop(ro);
    assert_eq!(pool.used(), 0, "query pool leaked on facet");
    assert_eq!(got_brand7, expected_brand7, "bitmap facet counts brand=7");

    let got_cat3_band = query_single_i64(
        engine,
        pool,
        "SELECT COUNT(*) FROM items WHERE category = 3 AND price >= 5000 AND price < 20000",
    );
    assert_eq!(
        got_cat3_band, expected_cat3_band,
        "bitmap banded count category=3"
    );

    // 4. JSON bitmap path queries (both untouched and OLTP-mutated tiers).
    let got_platinum = query_single_i64(
        engine,
        pool,
        "SELECT COUNT(*) FROM items WHERE attrs->>'tier' = 'platinum'",
    );
    assert_eq!(
        got_platinum, expected_platinum,
        "JSON bitmap platinum count"
    );
    let got_gold_eu = query_single_i64(
        engine,
        pool,
        "SELECT COUNT(*) FROM items WHERE attrs->>'tier' = 'gold' AND attrs->>'region' = 'eu'",
    );
    assert_eq!(got_gold_eu, expected_gold_eu, "JSON bitmap gold+eu count");

    // 5. Ordered index scan check (`idx_items_cat_price`).
    let prep = prepare_sql(
        "SELECT id, price FROM items WHERE category = 5 ORDER BY price ASC, id ASC LIMIT 25",
    )
    .expect("prepare ordered");
    let st = Arc::new(Statement::new().metered(Some(pool)));
    let ro = engine.begin_read_only();
    let mut prev: Option<(i64, i64)> = None;
    let mut ordered_rows = 0usize;
    st.run(&ro, || {
        prep.stream_query(&ro, &[], |item| {
            if let StreamItem::Batch(batch) = item {
                for r in 0..batch.len() {
                    let Value::Int64(rid) = batch.columns()[0].get(r) else {
                        panic!("expected Int64 id");
                    };
                    let Value::Int64(price) = batch.columns()[1].get(r) else {
                        panic!("expected Int64 price");
                    };
                    let exp = effective_item(rid, n_items, mutated)
                        .unwrap_or_else(|| panic!("ordered scan returned deleted id {rid}"));
                    assert_eq!(exp.category, 5);
                    assert_eq!(exp.price, price);
                    if let Some((pp, pid)) = prev {
                        assert!(
                            (pp, pid) < (price, rid),
                            "ordered scan out of order: ({pp},{pid}) >= ({price},{rid})"
                        );
                    }
                    prev = Some((price, rid));
                    ordered_rows += 1;
                }
            }
            Ok(())
        })
    })
    .expect("run ordered");
    drop(ro);
    assert_eq!(pool.used(), 0, "query pool leaked on ordered scan");
    assert_eq!(ordered_rows, 25, "ordered index LIMIT 25");
}

fn verify_pk_and_blobs(
    engine: &Engine,
    pool: &Arc<QueryMemoryPool>,
    n_items: i64,
    mutated: &BTreeMap<i64, Option<ItemState>>,
    sample_count: usize,
    seed: u64,
) -> usize {
    let prep =
        prepare_sql("SELECT category, brand, price, length(payload) FROM items WHERE id = $1")
            .expect("prepare pk lookup");
    let st = Arc::new(Statement::new().metered(Some(pool)));
    let ro = engine.begin_read_only();
    let mut checked = 0usize;
    let check_one = |id: i64| {
        let mut got: Option<(i64, i64, i64, i64)> = None;
        st.run(&ro, || {
            prep.stream_query(&ro, &[Value::Int64(id)], |item| {
                if let StreamItem::Batch(batch) = item
                    && !batch.is_empty()
                {
                    let (Value::Int64(c), Value::Int64(b), Value::Int64(p), Value::Int64(plen)) = (
                        batch.columns()[0].get(0),
                        batch.columns()[1].get(0),
                        batch.columns()[2].get(0),
                        batch.columns()[3].get(0),
                    ) else {
                        panic!("unexpected pk lookup types");
                    };
                    got = Some((c, b, p, plen));
                }
                Ok(())
            })
        })
        .unwrap_or_else(|e| panic!("pk lookup id={id}: {e}"));
        match effective_item(id, n_items, mutated) {
            Some(exp) => {
                assert_eq!(
                    got,
                    Some((exp.category, exp.brand, exp.price, exp.payload_len as i64)),
                    "pk/blob mismatch for id={id}"
                );
            }
            None => {
                assert_eq!(got, None, "deleted id={id} still visible");
            }
        }
    };

    // Always verify a subset of mutated rows (updates, inserts, deletes, including out-of-row blobs).
    for &mid in mutated.keys().take(sample_count / 2) {
        check_one(mid);
        checked += 1;
    }
    // Probe uniformly across the full key space (including every-8th-row large blobs) to exercise
    // evictable Bloom filters and block indexes across runs (`ADR-0088`).
    let mut rng = seed ^ 0xDEAD_BEEF_CAFE_BABE;
    let n_items_u = u64::try_from(n_items).expect("positive n_items");
    let blob_groups = (n_items_u / 8).max(1);
    let rem = sample_count.saturating_sub(checked);
    for i in 0..rem {
        rng = splitmix64(rng);
        let id = if i % 4 == 0 {
            // Explicitly hit out-of-row `.blb` rows (id % 8 == 0).
            i64::try_from(((rng % blob_groups) * 8).min(n_items_u - 1)).expect("fits")
        } else {
            i64::try_from(rng % n_items_u).expect("fits")
        };
        check_one(id);
        checked += 1;
    }
    drop(ro);
    assert_eq!(pool.used(), 0, "query pool leaked after pk lookups");
    checked
}

/// Runs the larger-than-memory nightly oracle (`ADR-0088`, `ADR-0080`, `ADR-0089`).
///
/// `peak_heap` returns the process's peak live heap bytes from the caller's counting allocator
/// (or `0` when run without `CountingAlloc`).
#[allow(clippy::too_many_lines)]
pub fn run_ltm_oracle(opts: &LtmOracleOptions, peak_heap: &dyn Fn() -> u64) -> LtmOracleReport {
    let _ = std::fs::remove_dir_all(&opts.dir);
    std::fs::create_dir_all(&opts.dir).expect("create oracle dir");

    let noise = build_noise_buf(opts.seed);
    let jsons = build_json_table();
    let cfg = engine_config(opts.budget_bytes);
    let shares = cfg.lsm.memory_shares();
    let query_share = shares.query;

    // Size tables so total logical row data meets or exceeds `opts.data_bytes` (~60% items, ~40%
    // orders) while keeping minimum counts large enough to trigger all four spilling operators even
    // at small CI-smoke budgets.
    let items_target = opts.data_bytes.saturating_mul(60) / 100;
    let orders_target = opts.data_bytes.saturating_sub(items_target);
    let n_items =
        i64::try_from(items_target.div_ceil(AVG_ITEM_BYTES).max(1_000)).expect("items fit");
    let n_orders =
        i64::try_from(orders_target.div_ceil(AVG_ORDER_BYTES).max(2_000)).expect("orders fit");
    let n_customers = (n_orders * 4 / 5).max(1_000);

    let mut stage_ms = [0_u64; 6];

    // --- Stage 1: Create tables and direct-run bounded bulk load ---
    let t0 = Instant::now();
    let vfs = Arc::new(StdVfs::new(&opts.dir).expect("StdVfs"));
    let engine = Engine::create(vfs, cfg.clone()).expect("create engine");

    execute_sql(
        &engine,
        "CREATE TABLE items (\
            id BIGINT PRIMARY KEY, \
            category BIGINT NOT NULL, \
            brand BIGINT NOT NULL, \
            price BIGINT NOT NULL, \
            title TEXT NOT NULL, \
            attrs JSON NOT NULL, \
            payload TEXT NOT NULL\
        ) WITH (storage = 'row')",
    )
    .expect("create items");
    execute_sql(
        &engine,
        "CREATE TABLE orders (\
            order_id BIGINT PRIMARY KEY, \
            item_id BIGINT NOT NULL, \
            customer_id BIGINT NOT NULL, \
            region BIGINT NOT NULL, \
            qty BIGINT NOT NULL, \
            amount BIGINT NOT NULL, \
            note TEXT NOT NULL\
        ) WITH (storage = 'column')",
    )
    .expect("create orders");

    let items_id = TableId::ZERO;
    let orders_id = TableId::new(1);
    let key_buf_cap = usize::try_from((shares.write_buffer / 2).max(256 << 10)).expect("fits");

    let mut logical_data_bytes = 0_u64;
    let items_report = engine
        .bulk_load_try_with_mode_bounded(
            items_id,
            None,
            Some(key_buf_cap),
            None,
            (0..n_items).map(|id| {
                let (row, sz) = make_base_item_row(id, &noise, &jsons);
                logical_data_bytes = logical_data_bytes.saturating_add(sz);
                Ok(row)
            }),
            BulkLoadMode::DirectOnly,
        )
        .expect("bulk_load items");
    assert_eq!(items_report.rows, n_items as usize);

    let orders_report = engine
        .bulk_load_try_with_mode_bounded(
            orders_id,
            None,
            Some(key_buf_cap),
            None,
            (0..n_orders).map(|oid| {
                let (row, sz) = make_order_row(oid, n_items, n_customers, &noise);
                logical_data_bytes = logical_data_bytes.saturating_add(sz);
                Ok(row)
            }),
            BulkLoadMode::DirectOnly,
        )
        .expect("bulk_load orders");
    assert_eq!(orders_report.rows, n_orders as usize);
    stage_ms[0] = u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX);

    // --- Stage 2: Build all 5 secondary indexes (ordered, bitmap/facet, JSON bitmap, FTS) ---
    let t1 = Instant::now();
    execute_sql(
        &engine,
        "CREATE INDEX idx_items_cat_price ON items USING ORDERED (category, price, id)",
    )
    .expect("create idx_items_cat_price");
    execute_sql(
        &engine,
        "CREATE INDEX idx_items_facets ON items USING BITMAP \
         (category, brand, price BANDS (1000, 5000, 20000, 50000))",
    )
    .expect("create idx_items_facets");
    execute_sql(
        &engine,
        "CREATE INDEX idx_items_attrs ON items USING BITMAP (attrs)",
    )
    .expect("create idx_items_attrs");
    execute_sql(
        &engine,
        "CREATE INDEX idx_items_fts ON items USING FULLTEXT (title)",
    )
    .expect("create idx_items_fts");
    execute_sql(
        &engine,
        "CREATE INDEX idx_orders_cust ON orders USING ORDERED (customer_id, order_id)",
    )
    .expect("create idx_orders_cust");
    engine.checkpoint_flushing().expect("checkpoint after load");
    engine.gc();
    let disk_after_load = disk_footprint(&opts.dir);
    stage_ms[1] = u64::try_from(t1.elapsed().as_millis()).unwrap_or(u64::MAX);

    let query_pool = QueryMemoryPool::with_manager(
        usize::try_from(query_share).expect("query share fits usize"),
        engine.memory_manager(),
    );

    // --- Stage 3: OLTP (transactional updates, inserts, deletes + PK/blob lookups) ---
    let t2 = Instant::now();
    let mut mutated: BTreeMap<i64, Option<ItemState>> = BTreeMap::new();
    let n_updates = (opts.oltp_ops / 2).max(40).min((n_items / 4) as usize);
    let n_inserts = (opts.oltp_ops / 4).max(20);
    let n_deletes = (opts.oltp_ops / 8).max(10).min((n_items / 8) as usize);

    // Updates: spread across the key space (including out-of-row `.blb` toggles and FTS/JSON/bitmap
    // changes), committed in small batches to exercise live LSM L0 flushes and index deltas.
    let update_stride = (n_items / i64::try_from(n_updates).expect("fits")).max(1);
    let mut upd_ids = Vec::with_capacity(n_updates);
    for i in 0..n_updates {
        upd_ids.push((i as i64 * update_stride) % n_items);
    }
    for (batch_i, chunk) in upd_ids.chunks(25).enumerate() {
        let mut tx = engine.begin();
        for (j, &id) in chunk.iter().enumerate() {
            let idx = batch_i * 25 + j;
            let new_cat = (id + 7) % 32;
            let new_brand = ((id / 32) + 3) % 128;
            let new_price = 12_345 + (idx as i64 % 5_000);
            let has_beacon = idx % 5 == 0;
            let has_quantum = false;
            let title = if has_beacon {
                format!("updated_{idx} oltp_beacon prism")
            } else {
                format!("updated_{idx} cobalt lantern")
            };
            let tier = "platinum";
            let region = REGIONS[idx % 8];
            let attrs = Json::parse(&format!(
                r#"{{"tier":"{tier}","region":"{region}","bucket":{}}}"#,
                idx % 16
            ))
            .expect("json");
            // Toggle between out-of-row (> 4 KiB) and inline payloads.
            let payload_len = if idx % 3 == 0 {
                LARGE_PAYLOAD_BYTES
            } else {
                INLINE_PAYLOAD_BYTES
            };
            let payload = make_payload(&noise, id, 1 + (idx as u64), payload_len);
            let row = Row::new(vec![
                Value::Int64(id),
                Value::Int64(new_cat),
                Value::Int64(new_brand),
                Value::Int64(new_price),
                Value::Text(title.into()),
                Value::Json(attrs),
                Value::Text(payload.into()),
            ]);
            let rid = tx
                .row_id_by_pk(items_id, &[Value::Int64(id)])
                .expect("row_id_by_pk")
                .expect("existing item");
            tx.update(items_id, rid, row).expect("update item");
            mutated.insert(
                id,
                Some(ItemState {
                    category: new_cat,
                    brand: new_brand,
                    price: new_price,
                    has_quantum,
                    has_beacon,
                    tier,
                    region,
                    payload_len,
                }),
            );
        }
        let dur = if batch_i % 4 == 0 {
            Durability::Sync
        } else {
            Durability::Async
        };
        tx.set_durability(dur);
        tx.commit().expect("commit updates");
    }

    // Inserts: new IDs above `n_items`, including out-of-row blobs and `oltp_beacon` FTS tokens.
    for chunk_start in (0..n_inserts).step_by(25) {
        let mut tx = engine.begin();
        for j in chunk_start..(chunk_start + 25).min(n_inserts) {
            let id = n_items + j as i64;
            let cat = (j as i64) % 32;
            let brand = 7; // exercises bitmap facet delta on brand=7
            let price = 9_999 + (j as i64 % 1_000);
            let has_beacon = j % 2 == 0;
            let title = if has_beacon {
                format!("inserted_{j} oltp_beacon orbit")
            } else {
                format!("inserted_{j} lunar matrix")
            };
            let tier = "platinum";
            let region = "eu";
            let attrs = Json::parse(&format!(
                r#"{{"tier":"{tier}","region":"{region}","bucket":{}}}"#,
                j % 16
            ))
            .expect("json");
            let payload_len = if j % 4 == 0 {
                LARGE_PAYLOAD_BYTES
            } else {
                INLINE_PAYLOAD_BYTES
            };
            let payload = make_payload(&noise, id, 99, payload_len);
            let row = Row::new(vec![
                Value::Int64(id),
                Value::Int64(cat),
                Value::Int64(brand),
                Value::Int64(price),
                Value::Text(title.into()),
                Value::Json(attrs),
                Value::Text(payload.into()),
            ]);
            tx.insert(items_id, row).expect("insert item");
            mutated.insert(
                id,
                Some(ItemState {
                    category: cat,
                    brand,
                    price,
                    has_quantum: false,
                    has_beacon,
                    tier,
                    region,
                    payload_len,
                }),
            );
        }
        tx.set_durability(Durability::Async);
        tx.commit().expect("commit inserts");
    }

    // Deletes: pick untouched base rows and delete them.
    let mut del_ids = Vec::with_capacity(n_deletes);
    let mut cand = 1_i64;
    while del_ids.len() < n_deletes && cand < n_items {
        if !mutated.contains_key(&cand) {
            del_ids.push(cand);
        }
        cand += 7;
    }
    for chunk in del_ids.chunks(25) {
        let mut tx = engine.begin();
        for &id in chunk {
            let rid = tx
                .row_id_by_pk(items_id, &[Value::Int64(id)])
                .expect("row_id_by_pk")
                .expect("existing item to delete");
            tx.delete(items_id, rid).expect("delete item");
            mutated.insert(id, None);
        }
        tx.set_durability(Durability::Sync);
        tx.commit().expect("commit deletes");
    }

    let oltp_mutations = mutated.len();
    let oltp_lookups = verify_pk_and_blobs(
        &engine,
        &query_pool,
        n_items,
        &mutated,
        opts.oltp_ops.max(20),
        opts.seed,
    );
    engine.checkpoint_flushing().expect("checkpoint after oltp");
    engine.gc();
    stage_ms[2] = u64::try_from(t2.elapsed().as_millis()).unwrap_or(u64::MAX);

    // --- Stage 4: Search & Facets (FTS, Bitmap, JSON Bitmap, Ordered) ---
    let t3 = Instant::now();
    verify_search_and_facets(&engine, &query_pool, n_items, &mutated);
    stage_ms[3] = u64::try_from(t3.elapsed().as_millis()).unwrap_or(u64::MAX);

    // --- Stage 5: Analytics with Spilling Operators (`ADR-0080`) ---
    let t4 = Instant::now();

    // 5a. External Merge Sort: size input to >= 4x query share.
    let sort_rows = i64::try_from(((query_share * 4) / ORDER_NOTE_BYTES as u64).max(1_500))
        .expect("fits")
        .min(n_orders);
    let sort = {
        let sql = format!(
            "SELECT order_id, amount, note FROM orders WHERE order_id < {sort_rows} \
             ORDER BY amount DESC, order_id ASC"
        );
        let prep = prepare_sql(&sql).expect("prepare sort");
        let st = Arc::new(Statement::new().metered(Some(&query_pool)));
        let ro = engine.begin_read_only();
        let ts = Instant::now();
        let mut rows_out = 0_u64;
        let mut sum_amount = 0_i128;
        let mut prev: Option<(i64, i64)> = None;
        let (res, prof) = capture(|| {
            st.run(&ro, || {
                prep.stream_query(&ro, &[], |item| {
                    if let StreamItem::Batch(batch) = item {
                        for r in 0..batch.len() {
                            let Value::Int64(oid) = batch.columns()[0].get(r) else {
                                panic!("sort oid");
                            };
                            let Value::Int64(amt) = batch.columns()[1].get(r) else {
                                panic!("sort amt");
                            };
                            if let Some((pa, poid)) = prev {
                                assert!(
                                    pa > amt || (pa == amt && poid < oid),
                                    "sort order violation: ({pa},{poid}) vs ({amt},{oid})"
                                );
                            }
                            prev = Some((amt, oid));
                            sum_amount += i128::from(amt);
                            rows_out += 1;
                        }
                    }
                    Ok(())
                })
            })
        });
        drop(ro);
        res.expect("sort stream");
        assert_eq!(query_pool.used(), 0, "pool leaked on sort");
        assert_no_leftover_spills(&opts.dir, "sort");
        assert_eq!(rows_out, sort_rows as u64, "sort row count");
        let exp_sum: i128 = (0..sort_rows)
            .map(|oid| i128::from(10 + ((oid * 3571) % 50_000)))
            .sum();
        assert_eq!(sum_amount, exp_sum, "sort amount sum");
        OperatorSpill {
            rows_out,
            spill_bytes: prof.counter(Counter::SpillBytes),
            spill_files: prof.counter(Counter::SpillFiles),
            elapsed_ms: u64::try_from(ts.elapsed().as_millis()).unwrap_or(u64::MAX),
        }
    };

    // 5b. Partitioned Hash Aggregate: distinct customer_id groups > 3x query share.
    // Each group entry in HashAggregate uses ~80-112 bytes; targeting query_share / 16 groups
    // comfortably exceeds `query_share` and triggers partitioned disk spill.
    let agg_rows = i64::try_from(((query_share * 4) / 64).max(3_000))
        .expect("fits")
        .min(n_orders);
    let aggregate = {
        let sql = format!(
            "SELECT customer_id, COUNT(*), SUM(amount) FROM orders \
             WHERE order_id < {agg_rows} GROUP BY customer_id"
        );
        let prep = prepare_sql(&sql).expect("prepare agg");
        let st = Arc::new(Statement::new().metered(Some(&query_pool)));
        let ro = engine.begin_read_only();
        let ts = Instant::now();
        let mut groups = 0_u64;
        let mut total_cnt = 0_i128;
        let mut total_amt = 0_i128;
        let (res, prof) = capture(|| {
            st.run(&ro, || {
                prep.stream_query(&ro, &[], |item| {
                    if let StreamItem::Batch(batch) = item {
                        for r in 0..batch.len() {
                            let Value::Int64(cnt) = batch.columns()[1].get(r) else {
                                panic!("agg cnt");
                            };
                            let Value::Int64(amt) = batch.columns()[2].get(r) else {
                                panic!("agg amt");
                            };
                            groups += 1;
                            total_cnt += i128::from(cnt);
                            total_amt += i128::from(amt);
                        }
                    }
                    Ok(())
                })
            })
        });
        drop(ro);
        res.expect("agg stream");
        assert_eq!(query_pool.used(), 0, "pool leaked on aggregate");
        assert_no_leftover_spills(&opts.dir, "aggregate");
        let exp_groups = agg_rows.min(n_customers) as u64;
        let exp_sum: i128 = (0..agg_rows)
            .map(|oid| i128::from(10 + ((oid * 3571) % 50_000)))
            .sum();
        assert_eq!(groups, exp_groups, "aggregate group count");
        assert_eq!(total_cnt, i128::from(agg_rows), "aggregate row sum");
        assert_eq!(total_amt, exp_sum, "aggregate amount sum");
        OperatorSpill {
            rows_out: groups,
            spill_bytes: prof.counter(Counter::SpillBytes),
            spill_files: prof.counter(Counter::SpillFiles),
            elapsed_ms: u64::try_from(ts.elapsed().as_millis()).unwrap_or(u64::MAX),
        }
    };

    // 5c. Partitioned Distinct: unique `(customer_id, note)` pairs > 4x query share.
    let distinct_rows = sort_rows;
    let distinct = {
        let sql = format!(
            "SELECT DISTINCT customer_id, note FROM orders WHERE order_id < {distinct_rows}"
        );
        let prep = prepare_sql(&sql).expect("prepare distinct");
        let st = Arc::new(Statement::new().metered(Some(&query_pool)));
        let ro = engine.begin_read_only();
        let ts = Instant::now();
        let mut rows_out = 0_u64;
        let (res, prof) = capture(|| {
            st.run(&ro, || {
                prep.stream_query(&ro, &[], |item| {
                    if let StreamItem::Batch(batch) = item {
                        rows_out += batch.len() as u64;
                    }
                    Ok(())
                })
            })
        });
        drop(ro);
        res.expect("distinct stream");
        assert_eq!(query_pool.used(), 0, "pool leaked on distinct");
        assert_no_leftover_spills(&opts.dir, "distinct");
        assert_eq!(rows_out, distinct_rows as u64, "distinct row count");
        OperatorSpill {
            rows_out,
            spill_bytes: prof.counter(Counter::SpillBytes),
            spill_files: prof.counter(Counter::SpillFiles),
            elapsed_ms: u64::try_from(ts.elapsed().as_millis()).unwrap_or(u64::MAX),
        }
    };

    // 5d. Grace Hash Join: both sides exceed `query_share` by >= 3x so whichever side the planner
    // builds on must spill to disk.
    let join_items = i64::try_from(((query_share * 4) / 160).max(1_500))
        .expect("fits")
        .min(n_items);
    let join_orders = i64::try_from(((query_share * 4) / 480).max(2_000))
        .expect("fits")
        .min(n_orders);
    let hash_join = {
        let sql = format!(
            "SELECT o.order_id, o.amount, o.note, i.price, i.title \
             FROM orders o INNER JOIN items i ON o.item_id = i.id \
             WHERE o.order_id < {join_orders} AND i.id < {join_items}"
        );
        let prep = prepare_sql(&sql).expect("prepare join");
        let st = Arc::new(Statement::new().metered(Some(&query_pool)));
        let ro = engine.begin_read_only();
        let ts = Instant::now();
        let mut rows_out = 0_u64;
        let mut sum_amt = 0_i128;
        let mut sum_price = 0_i128;
        let (res, prof) = capture(|| {
            st.run(&ro, || {
                prep.stream_query(&ro, &[], |item| {
                    if let StreamItem::Batch(batch) = item {
                        for r in 0..batch.len() {
                            let Value::Int64(amt) = batch.columns()[1].get(r) else {
                                panic!("join amt");
                            };
                            let Value::Int64(price) = batch.columns()[3].get(r) else {
                                panic!("join price");
                            };
                            rows_out += 1;
                            sum_amt += i128::from(amt);
                            sum_price += i128::from(price);
                        }
                    }
                    Ok(())
                })
            })
        });
        drop(ro);
        res.expect("join stream");
        assert_eq!(query_pool.used(), 0, "pool leaked on hash join");
        assert_no_leftover_spills(&opts.dir, "hash_join");
        let mut exp_rows = 0_u64;
        let mut exp_amt = 0_i128;
        let mut exp_price = 0_i128;
        for oid in 0..join_orders {
            let (iid, _, _, _, amt) = order_fields(oid, n_items, n_customers);
            if iid < join_items
                && let Some(st_item) = effective_item(iid, n_items, &mutated)
            {
                exp_rows += 1;
                exp_amt += i128::from(amt);
                exp_price += i128::from(st_item.price);
            }
        }
        assert_eq!(rows_out, exp_rows, "hash join row count");
        assert_eq!(sum_amt, exp_amt, "hash join amount sum");
        assert_eq!(sum_price, exp_price, "hash join price sum");
        OperatorSpill {
            rows_out,
            spill_bytes: prof.counter(Counter::SpillBytes),
            spill_files: prof.counter(Counter::SpillFiles),
            elapsed_ms: u64::try_from(ts.elapsed().as_millis()).unwrap_or(u64::MAX),
        }
    };
    stage_ms[4] = u64::try_from(t4.elapsed().as_millis()).unwrap_or(u64::MAX);

    let cache_stats = engine.lsm_cache_stats();

    // --- Stage 6: Close, reopen under same budget, verify zero rebuilds & data integrity ---
    let t5 = Instant::now();
    drop(query_pool);
    engine.close().expect("close engine");
    let vfs = Arc::new(StdVfs::new(&opts.dir).expect("reopen StdVfs"));
    let reopened = Engine::open(vfs, cfg).expect("reopen engine");
    let reopen_rebuilt = reopened.recovery_report().derived_rebuilt.len();
    let reopen_pool = QueryMemoryPool::with_manager(
        usize::try_from(query_share).expect("fits"),
        reopened.memory_manager(),
    );
    verify_pk_and_blobs(
        &reopened,
        &reopen_pool,
        n_items,
        &mutated,
        (opts.oltp_ops / 2).max(10),
        opts.seed.wrapping_add(7),
    );
    verify_search_and_facets(&reopened, &reopen_pool, n_items, &mutated);
    drop(reopen_pool);
    reopened.close().expect("close reopened engine");
    assert_no_leftover_spills(&opts.dir, "post_reopen");
    stage_ms[5] = u64::try_from(t5.elapsed().as_millis()).unwrap_or(u64::MAX);

    let peak_rss_bytes = peak_rss_kib().saturating_mul(1024);
    let peak_heap_bytes = peak_heap();
    #[allow(clippy::cast_precision_loss)]
    let data_budget_ratio = logical_data_bytes as f64 / opts.budget_bytes.max(1) as f64;
    #[allow(clippy::cast_precision_loss)]
    let rss_budget_ratio = peak_rss_bytes as f64 / opts.budget_bytes.max(1) as f64;

    let mut failures = Vec::new();
    if data_budget_ratio < opts.require_min_ratio {
        failures.push(format!(
            "data/budget ratio {data_budget_ratio:.2}x < required {:.2}x",
            opts.require_min_ratio
        ));
    }
    if reopen_rebuilt > 0 {
        failures.push(format!("reopen rebuilt {reopen_rebuilt} derived index(es)"));
    }
    if opts.require_spills {
        for (name, sp) in [
            ("sort", sort),
            ("aggregate", aggregate),
            ("distinct", distinct),
            ("hash_join", hash_join),
        ] {
            if sp.spill_bytes == 0 || sp.spill_files == 0 {
                failures.push(format!(
                    "operator {name} did not spill (spill_bytes={}, spill_files={})",
                    sp.spill_bytes, sp.spill_files
                ));
            }
        }
    }
    if cfg!(target_os = "linux") && peak_rss_bytes == 0 {
        failures.push("failed to read Linux VmHWM peak RSS".to_owned());
    }
    if peak_rss_bytes > 0 && rss_budget_ratio > opts.max_rss_multiple {
        failures.push(format!(
            "peak RSS {:.1} MiB ({rss_budget_ratio:.2}x budget) exceeded {:.2}x limit ({:.1} MiB)",
            peak_rss_bytes as f64 / (1024.0 * 1024.0),
            opts.max_rss_multiple,
            opts.max_rss_multiple * opts.budget_bytes as f64 / (1024.0 * 1024.0),
        ));
    }
    let passed = failures.is_empty();

    LtmOracleReport {
        budget_bytes: opts.budget_bytes,
        query_share_bytes: query_share,
        logical_data_bytes,
        disk_after_load,
        items_loaded: n_items,
        orders_loaded: n_orders,
        data_budget_ratio,
        peak_rss_bytes,
        peak_heap_bytes,
        rss_budget_ratio,
        stage_ms,
        sort,
        aggregate,
        distinct,
        hash_join,
        cache_evictions: cache_stats.evictions,
        meta_hits: cache_stats.meta_hits,
        meta_misses: cache_stats.meta_misses,
        meta_bytes: cache_stats.meta_bytes,
        oltp_mutations,
        oltp_lookups,
        reopen_rebuilt,
        passed,
        failures,
    }
}
