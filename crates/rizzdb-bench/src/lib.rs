//! Experiment harness: Zipf data generator, loader, workload driver, shadow oracle and
//! measurements.
//!
//! The harness spawns threads (ADR-0011 amendment) and measures with `Instant::now`; it is not
//! engine code.

#![allow(clippy::disallowed_methods)]

pub mod backup;
pub mod chunked_dml;
#[cfg(feature = "verify")]
pub mod crash;
pub mod data;
pub mod disk;
pub mod eshop;
pub mod events_cohort;
pub mod experiments;
pub mod fts_probe;
pub mod fts_write;
pub mod index_recovery;
pub mod ltm;
pub mod ltm_oracle;
pub mod oltp_embedded;
pub mod otel_probe;
pub mod peak;
pub mod recovery;
pub mod shadow;
#[cfg(feature = "verify")]
pub mod sim;
pub mod standing;
pub mod validation;
pub mod workload;

/// The header line of every run: whether the engine was built with its `testing` feature
/// (`rizzdb_txn::BUILT_WITH_TESTING`; a workspace test build turns it on whatever `verify` says),
/// and the effective default storage and LSM settings.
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
        #[cfg(feature = "verify")]
        Some("reference") => rizzdb_txn::RowStorage::Reference,
        #[cfg(not(feature = "verify"))]
        Some("reference") => {
            panic!("--storage reference is test-only; build rizzdb-bench with --features verify")
        }
        Some("lsm") => rizzdb_txn::RowStorage::Lsm,
        Some("column") => rizzdb_txn::RowStorage::Column,
        Some(other) => panic!("--storage lsm|reference|column, not {other}"),
    }
}
