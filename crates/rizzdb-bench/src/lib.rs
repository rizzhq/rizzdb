//! Phase 7 experiment harness (Phase 7 spec): Zipf data generator, loader, workload driver, shadow
//! oracle and measurements.
//!
//! The harness spawns threads (ADR-0011 amendment, Phase 7 spec) and measures with
//! `Instant::now` (Phase 10 spec, "Clock seam"); it is not engine code.

#![allow(clippy::disallowed_methods)]

pub mod backup;
#[cfg(feature = "verify")]
pub mod crash;
pub mod data;
pub mod disk;
pub mod eshop;
pub mod events_cohort;
pub mod experiments;
pub mod ltm;
pub mod manifest_install;
pub mod oltp_embedded;
pub mod peak;
pub mod recovery;
#[cfg(feature = "verify")]
pub mod scan_costs;
pub mod shadow;
pub mod standing;
pub mod validation;
pub mod workload;

/// The header line of every run (Phase 29a, criterion 5): whether the engine was built with
/// its `testing` feature (`rizzdb_txn::BUILT_WITH_TESTING`; a workspace test build turns it on
/// whatever `verify` says), and the effective default storage and LSM settings.
pub fn build_header() -> String {
    format!(
        "testing: {}
storage default: {:?}
lsm default: {:?}",
        if rizzdb_txn::BUILT_WITH_TESTING {
            "on"
        } else {
            "off"
        },
        rizzdb_txn::RowStorage::default(),
        rizzdb_txn::LsmConfig::default(),
    )
}

/// The value of a `--storage lsm|reference|column` flag, `default` when absent.
///
/// # Panics
///
/// On another value.
pub fn parse_storage(
    value: Option<&str>,
    default: rizzdb_txn::RowStorage,
) -> rizzdb_txn::RowStorage {
    match value {
        None => default,
        Some("reference") => rizzdb_txn::RowStorage::Reference,
        Some("lsm") => rizzdb_txn::RowStorage::Lsm,
        Some("column") => rizzdb_txn::RowStorage::Column,
        Some(other) => panic!("--storage lsm|reference|column, not {other}"),
    }
}
