//! Unclean-shutdown recovery measurement for manifest-registered derived index segments
//! (`ADR-0083`): seeds 1M or 10M indexed rows across bitmap/facet, JSON path bitmap, and 64-bit
//! full-text indexes, checkpoints, commits a fixed WAL tail, exits abruptly without graceful
//! `close()` (`std::mem::forget` + `std::process::exit(0)`), and times cold recovery open while
//! verifying zero full index rebuilds and exact post-crash index answers.

#![allow(clippy::cast_precision_loss)]

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use rizzdb_core::memory::MemoryClass;
use rizzdb_core::schema::{BitmapColumn, ColumnDef, TableDefInput};
use rizzdb_core::{Bands, ColumnId, DataType, Json, Row, Value};
use rizzdb_log::StdVfs;
use rizzdb_txn::{Engine, EngineConfig, JsonBitmapPred, RowStorage};

/// Configuration for [`run_index_recovery`].
#[derive(Clone, Debug)]
pub struct IndexRecoveryOpts {
    /// Indexed rows to bulk-load before the checkpoint.
    pub rows: u64,
    /// Single-row WAL commits after the checkpoint before the simulated crash.
    pub commits: u64,
}

impl Default for IndexRecoveryOpts {
    fn default() -> Self {
        Self {
            rows: 1_000_000,
            commits: 1_000,
        }
    }
}

/// Measured result of [`run_index_recovery`].
#[derive(Clone, Debug)]
pub struct IndexRecoveryReport {
    /// Indexed base rows loaded before the checkpoint.
    pub rows: u64,
    /// Uncheckpointed commits in WAL at the moment of unclean shutdown.
    pub commits: u64,
    /// Number of `.seg` files on disk at open time.
    pub seg_files: usize,
    /// Total bytes of `.seg` files on disk at open time.
    pub seg_bytes: u64,
    /// Wall-clock `Engine::open` recovery duration in milliseconds.
    pub open_ms: f64,
    /// WAL records replayed during recovery.
    pub replayed_records: usize,
    /// Number of derived indexes rebuilt by table scan during recovery (must be 0).
    pub derived_rebuilt: usize,
    /// Resident index delta/metadata memory immediately after open (bytes).
    pub post_open_index_bytes: u64,
    /// Peak RSS (`VmHWM`) of the recovery process in MiB, if available.
    pub peak_rss_mib: Option<f64>,
    /// Verified tail row count via bitmap index after crash recovery.
    pub verified_bitmap_hits: usize,
    /// Verified tail row count via JSON path bitmap index after crash recovery.
    pub verified_jbm_hits: u64,
    /// Verified tail row count via full-text index after crash recovery.
    pub verified_fts_hits: u64,
}

impl IndexRecoveryReport {
    /// Formats a human-readable summary.
    pub fn render(&self) -> String {
        let rss = self
            .peak_rss_mib
            .map_or_else(|| "n/a".to_owned(), |m| format!("{m:.1} MiB"));
        format!(
            "index-recovery ({} rows, {} uncheckpointed commits):\n\
             \x20 seg_files:       {} ({:.2} MiB)\n\
             \x20 open_ms:         {:.2} ms\n\
             \x20 replayed:        {} WAL records\n\
             \x20 derived_rebuilt: {}\n\
             \x20 index_mem_open:  {:.2} MiB\n\
             \x20 peak_rss:        {rss}\n\
             \x20 verified_hits:   bitmap={} jbm={} fts={}",
            self.rows,
            self.commits,
            self.seg_files,
            self.seg_bytes as f64 / (1024.0 * 1024.0),
            self.open_ms,
            self.replayed_records,
            self.derived_rebuilt,
            self.post_open_index_bytes as f64 / (1024.0 * 1024.0),
            self.verified_bitmap_hits,
            self.verified_jbm_hits,
            self.verified_fts_hits,
        )
    }

    /// Formats the report as JSON (`--json`).
    pub fn render_json(&self) -> String {
        serde_json::json!({
            "rows": self.rows,
            "commits": self.commits,
            "seg_files": self.seg_files,
            "seg_bytes": self.seg_bytes,
            "open_ms": self.open_ms,
            "replayed_records": self.replayed_records,
            "derived_rebuilt": self.derived_rebuilt,
            "post_open_index_bytes": self.post_open_index_bytes,
            "peak_rss_mib": self.peak_rss_mib,
            "verified_bitmap_hits": self.verified_bitmap_hits,
            "verified_jbm_hits": self.verified_jbm_hits,
            "verified_fts_hits": self.verified_fts_hits,
        })
        .to_string()
    }
}

fn read_vm_hwm_mib() -> Option<f64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmHWM:") {
            let kb: f64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some(kb / 1024.0);
        }
    }
    None
}

fn engine_config() -> EngineConfig {
    EngineConfig {
        row_storage: RowStorage::Column,
        ..EngineConfig::default()
    }
}

const CATS: [&str; 16] = [
    "laptops",
    "phones",
    "audio",
    "cameras",
    "displays",
    "storage",
    "network",
    "gaming",
    "tablets",
    "wearables",
    "home",
    "office",
    "cables",
    "docks",
    "keyboards",
    "mice",
];

const BRANDS: [&str; 16] = [
    "nordtech", "acme", "globex", "kestrel", "solaris", "veridian", "apex", "helix", "cobalt",
    "stratos", "lumina", "orion", "pulse", "zenith", "vortex", "nova",
];

fn make_base_row(id: u64) -> Row {
    let cat = CATS[(id as usize) % CATS.len()];
    let brand = BRANDS[((id / 16) as usize) % BRANDS.len()];
    let price = 25 + ((id * 37) % 1500) as i64;
    let bucket = id % 4096;
    let title = format!("{brand} {cat} model{bucket:04}");
    let attrs = Json::parse(&format!(r#"{{"brand":"{brand}","tier":{}}}"#, (id % 5) + 1))
        .expect("valid json");
    Row::new(vec![
        Value::Int64(id as i64),
        Value::text(cat),
        Value::text(brand),
        Value::Int64(price),
        Value::text(&title),
        Value::Json(attrs),
    ])
}

fn make_tail_row(id: u64) -> Row {
    let attrs = Json::parse(r#"{"brand":"crashtail","tier":9}"#).expect("valid json");
    Row::new(vec![
        Value::Int64(id as i64),
        Value::text("crashtail"),
        Value::text("crashtail"),
        Value::Int64(777),
        Value::text(&format!("crashtailtoken item{id}")),
        Value::Json(attrs),
    ])
}

/// Child phase: creates the database, loads `opts.rows`, creates bitmap/JSON/FTS indexes,
/// checkpoints, commits `opts.commits` single-row WAL transactions, and exits abruptly without
/// dropping `Engine` (simulating a `SIGKILL` unclean shutdown).
pub fn run_load_and_crash(dir: &Path, opts: &IndexRecoveryOpts) -> ! {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).expect("create index-recovery dir");

    let vfs = Arc::new(StdVfs::new(dir).expect("open vfs"));
    let engine = Engine::create(vfs, engine_config()).expect("create engine");

    let (tid, _) = engine
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("items"),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "cat".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
                ColumnDef {
                    name: "brand".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
                ColumnDef {
                    name: "price".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "title".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
                ColumnDef {
                    name: "attrs".to_owned(),
                    data_type: DataType::Json,
                    nullable: false,
                },
            ],
            primary_key: vec![ColumnId::new(0)],
        })
        .expect("create table");

    let t_load = Instant::now();
    let loaded = engine
        .bulk_load(tid, (0..opts.rows).map(make_base_row))
        .expect("bulk load");
    assert_eq!(loaded as u64, opts.rows);
    let load_s = t_load.elapsed().as_secs_f64();

    let t_idx = Instant::now();
    let bands = Bands::new(
        DataType::Int64,
        vec![
            Value::Int64(50),
            Value::Int64(200),
            Value::Int64(500),
            Value::Int64(1000),
        ],
    )
    .expect("valid bands");
    engine
        .create_bitmap_index(
            "idx_facets",
            tid,
            &[
                BitmapColumn {
                    column: ColumnId::new(1),
                    bands: None,
                },
                BitmapColumn {
                    column: ColumnId::new(2),
                    bands: None,
                },
                BitmapColumn {
                    column: ColumnId::new(3),
                    bands: Some(bands),
                },
            ],
        )
        .expect("create bitmap index");
    engine
        .create_json_bitmap_index("idx_jbm", tid, ColumnId::new(5))
        .expect("create json bitmap index");
    engine
        .create_fulltext_index("idx_fts", tid, vec![ColumnId::new(4)])
        .expect("create fulltext index");
    engine.checkpoint().expect("checkpoint after index builds");
    let idx_s = t_idx.elapsed().as_secs_f64();
    let pre_mem = engine.metrics().memory.used(MemoryClass::ResidentMeta);
    eprintln!(
        "[index-recovery child] rows={} load={load_s:.2}s index+cp={idx_s:.2}s pre_crash_index_mem={:.2} MiB",
        opts.rows,
        pre_mem as f64 / (1024.0 * 1024.0),
    );

    // Commit a fixed number of uncheckpointed single-row WAL transactions.
    for i in 0..opts.commits {
        let mut tx = engine.begin();
        tx.insert(tid, make_tail_row(opts.rows + i))
            .expect("insert tail row");
        tx.commit().expect("commit tail row");
    }
    let _ = engine.sync();

    // Unclean shutdown: skip Engine::close() / Drop completely so no segment flush or
    // post-tail checkpoint occurs; the OS releases the file lock on process exit.
    #[expect(
        clippy::mem_forget,
        reason = "intentional crash-recovery child skips Engine::drop"
    )]
    std::mem::forget(engine);
    #[expect(
        clippy::exit,
        reason = "intentional crash-recovery child exits without close"
    )]
    std::process::exit(0);
}

/// Parent phase: spawns the child `load-and-crash` process, then opens the crashed directory and
/// times recovery while checking zero full index rebuilds and exact post-crash index parity.
pub fn run_index_recovery(dir: &Path, opts: &IndexRecoveryOpts) -> IndexRecoveryReport {
    let exe = std::env::current_exe().expect("current_exe");
    let status = std::process::Command::new(exe)
        .arg("index-recovery")
        .arg("--dir")
        .arg(dir)
        .arg("--rows")
        .arg(opts.rows.to_string())
        .arg("--commits")
        .arg(opts.commits.to_string())
        .arg("--phase")
        .arg("load-and-crash")
        .status()
        .expect("spawn load-and-crash child");
    assert!(
        status.success(),
        "load-and-crash child failed with {status}"
    );

    run_open_only(dir, opts)
}

/// Opens a crashed directory produced by [`run_load_and_crash`], times recovery, and verifies all
/// three derived index families.
pub fn run_open_only(dir: &Path, opts: &IndexRecoveryOpts) -> IndexRecoveryReport {
    let mut seg_files = 0usize;
    let mut seg_bytes = 0u64;
    for entry in std::fs::read_dir(dir).expect("read dir").flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".seg") {
            seg_files += 1;
            seg_bytes += entry.metadata().map(|m| m.len()).unwrap_or(0);
        }
    }

    let t_open = Instant::now();
    let vfs = Arc::new(StdVfs::new(dir).expect("open vfs"));
    let engine = Engine::open(vfs, engine_config()).expect("open after crash");
    let open_ms = t_open.elapsed().as_secs_f64() * 1_000.0;

    let report = engine.recovery_report().clone();
    let post_open_index_bytes = engine.metrics().memory.used(MemoryClass::ResidentMeta);
    let peak_rss_mib = read_vm_hwm_mib();

    assert!(
        report.derived_rebuilt.is_empty(),
        "expected zero derived index rebuilds on unclean-shutdown open, got {:?}",
        report.derived_rebuilt
    );

    // Verify all three derived index families reflect the replayed WAL tail accurately.
    let ro = engine.begin_read_only();
    let facet_id = ro.index("public", "idx_facets").expect("idx_facets");
    let jbm_id = ro.index("public", "idx_jbm").expect("idx_jbm");
    let verified_bitmap_hits = ro
        .index_lookup(facet_id, &Value::text("crashtail"))
        .expect("bitmap lookup")
        .len();
    let verified_jbm_hits = ro
        .json_bitmap_eval(
            jbm_id,
            &[JsonBitmapPred::Values {
                path: "brand",
                values: &[Value::text("crashtail")],
            }],
        )
        .expect("jbm eval")
        .len();
    let verified_fts_hits = ro
        .fts_search("idx_fts", "crashtailtoken", None, 10)
        .expect("fts search")
        .total_hits;
    drop(ro);

    assert_eq!(
        verified_bitmap_hits as u64, opts.commits,
        "bitmap index missed tail commits"
    );
    assert_eq!(
        verified_jbm_hits, opts.commits,
        "json bitmap index missed tail commits"
    );
    assert_eq!(
        verified_fts_hits, opts.commits,
        "fulltext index missed tail commits"
    );

    engine.close().expect("close engine");

    IndexRecoveryReport {
        rows: opts.rows,
        commits: opts.commits,
        seg_files,
        seg_bytes,
        open_ms,
        replayed_records: report.replayed,
        derived_rebuilt: report.derived_rebuilt.len(),
        post_open_index_bytes,
        peak_rss_mib,
        verified_bitmap_hits,
        verified_jbm_hits,
        verified_fts_hits,
    }
}
