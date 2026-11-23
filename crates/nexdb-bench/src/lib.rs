//! Phase 7 experiment harness (Phase 7 spec): Zipf data generator, loader, workload driver, shadow
//! oracle and measurements.
//!
//! The harness spawns threads (ADR 0011 amendment, Phase 7 spec) and measures with
//! `Instant::now` (Phase 10 spec, "Clock seam"); it is not engine code.

#![allow(clippy::disallowed_methods)]

pub mod backup;
pub mod crash;
pub mod data;
pub mod disk;
pub mod eshop;
pub mod experiments;
pub mod ltm;
pub mod manifest_install;
pub mod peak;
pub mod scan_costs;
pub mod shadow;
pub mod workload;

/// The value of a `--storage lsm|reference|column` flag, `default` when absent.
///
/// # Panics
///
/// On another value.
pub fn parse_storage(value: Option<&str>, default: nexdb_txn::RowStorage) -> nexdb_txn::RowStorage {
    match value {
        None => default,
        Some("reference") => nexdb_txn::RowStorage::Reference,
        Some("lsm") => nexdb_txn::RowStorage::Lsm,
        Some("column") => nexdb_txn::RowStorage::Column,
        Some(other) => panic!("--storage lsm|reference|column, not {other}"),
    }
}
