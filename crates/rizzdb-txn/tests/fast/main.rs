//! Consolidated `fast` integration test binary.
mod background_errors;
mod backup;
mod batch_stream;
mod bitmap_segments;
mod bulk_load;
mod carry_forward;
mod chunked_txn;
#[path = "../common/mod.rs"]
mod common;
#[cfg(unix)]
mod dir_lock;
mod drops;
mod engine_close;
mod fts_segments;
mod fuzz_corpus;
mod horizons;
mod index;
mod index_build;
mod index_oracle;
mod json_bitmap_segments;
mod keys;
mod lsm;
mod lsm_storage;
mod maintenance_driver;
mod manifest_log;
mod open_run_files;
mod out_of_row_blobs;
mod patch;
mod persisted_recovery;
mod persisted_writes;
mod read_bounds;
mod read_errors;
mod recovery_v2;
mod row_locks;
mod storage_policy;
mod touched_apply;
mod transactional_ddl;
