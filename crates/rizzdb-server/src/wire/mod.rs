//! PostgreSQL v3.0 wire transport (`Plain` TCP or `rustls` TLS) and message framing/codecs.

mod frame;
mod transport;

pub(crate) use frame::*;
pub(crate) use transport::ClientStream;

#[cfg(feature = "tls")]
use std::sync::Arc;

use rizzdb_core::Error;
#[cfg(feature = "tls")]
use rizzdb_core::{MemoryClass, MemoryGuard, MemoryManager, Result};
#[cfg(feature = "tls")]
use rustls::{ServerConfig as RustlsServerConfig, ServerConnection};

/// Calibrated steady-state per-connection live heap footprint of a `rustls::ServerConnection`
/// (`ADR-0113`).
///
/// Measured under `CountingAlloc<System>` via `(live(400) - live(100)) / 300` in
/// `crates/rizzdb-server/tests/tls_calibration.rs` (~7,569 B post-handshake with TLS 1.3 cipher
/// state and record buffers). Charging 7,680 B up front enforces admission control before handshake
/// allocation and tracks resident TLS connections at ~1.01x (`[0.80x, 1.35x]`).
#[cfg(feature = "tls")]
pub const TLS_CONN_ESTIMATED_BYTES: u64 = 7_680;

/// RAII memory-tracked wrapper around [`rustls::ServerConnection`] (`ADR-0113`).
///
/// Reserves [`TLS_CONN_ESTIMATED_BYTES`] against [`MemoryManager`] (`MemoryClass::Query`) before
/// allocating the `rustls` state machine and releases 100% of the reservation on `Drop`.
#[cfg(feature = "tls")]
#[derive(Debug)]
pub struct TrackedTlsConn {
    conn: Box<ServerConnection>,
    guard: MemoryGuard,
}

#[cfg(feature = "tls")]
impl TrackedTlsConn {
    /// Reserves [`TLS_CONN_ESTIMATED_BYTES`] against `memory` (`MemoryClass::Query`) and constructs
    /// a [`rustls::ServerConnection`].
    ///
    /// # Errors
    ///
    /// Returns [`Error::MemoryBudgetExceeded`] before allocating if the budget is exhausted, or
    /// [`Error::InvalidValue`] if `rustls::ServerConnection::new` rejects `tls_cfg`.
    pub fn try_new(tls_cfg: Arc<RustlsServerConfig>, memory: Arc<MemoryManager>) -> Result<Self> {
        let mut guard = MemoryGuard::empty(memory, MemoryClass::Query);
        if !guard.try_grow(TLS_CONN_ESTIMATED_BYTES) {
            return Err(guard.budget_exceeded_error(TLS_CONN_ESTIMATED_BYTES));
        }
        let conn = ServerConnection::new(tls_cfg).map_err(|e| Error::InvalidValue {
            message: format!("rustls ServerConnection init failed: {e}"),
        })?;
        Ok(Self {
            conn: Box::new(conn),
            guard,
        })
    }

    /// Bytes currently charged to [`MemoryManager`] by this TLS connection wrapper.
    #[inline]
    #[must_use]
    pub fn charged_bytes(&self) -> u64 {
        self.guard.bytes()
    }
}

#[cfg(feature = "tls")]
impl std::ops::Deref for TrackedTlsConn {
    type Target = ServerConnection;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.conn
    }
}

#[cfg(feature = "tls")]
impl std::ops::DerefMut for TrackedTlsConn {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.conn
    }
}

pub(crate) const PG_PROTOCOL_V3: i32 = 196_608; // 3 << 16
pub(crate) const PG_SSL_REQUEST: i32 = 80_877_103; // (1234 << 16) | 5679
pub(crate) const PG_GSSENC_REQUEST: i32 = 80_877_104; // (1234 << 16) | 5680
pub(crate) const PG_CANCEL_REQUEST: i32 = 80_877_102; // (1234 << 16) | 5678
/// Pre-auth / startup packet cap (64 KiB) to prevent unauthenticated memory exhaustion.
pub(crate) const MAX_STARTUP_MESSAGE_LEN: usize = 64 * 1024;
/// Post-auth wire message cap (16 MiB).
pub(crate) const MAX_MESSAGE_LEN: usize = 16 * 1024 * 1024;

pub(crate) fn sqlstate(err: &Error) -> &'static str {
    match err {
        Error::UnknownTableName { .. } | Error::UnknownTable { .. } => "42P01",
        Error::UnknownColumnName { .. } => "42703",
        Error::UnknownIndex { .. } => "42704",
        Error::TableExists { .. } => "42P07",
        Error::InvalidQuery { message } => {
            if message.contains("duplicate column") {
                "42701"
            } else if message.contains("ambiguous") {
                "42702"
            } else if message.contains("specified more than once") {
                "42712"
            } else if message.contains("for SELECT DISTINCT, ORDER BY")
                || message.contains("GROUP BY position")
                || message.contains("ORDER BY position")
            {
                "42P10"
            } else if message.contains("aggregate functions are not allowed")
                || message.contains("must appear in GROUP BY")
            {
                "42803"
            } else if message.contains("comparison of ")
                || message.contains("unknown function")
                || message.contains("operator does not exist")
                || message.contains("not supported for types")
            {
                "42883"
            } else if message.contains("cannot be matched")
                || message.contains("must be boolean")
                || message.contains("must evaluate to")
                || message.contains("cannot cast ")
            {
                "42804"
            } else if message.starts_with("prepared statement ")
                && message.ends_with(" already exists")
            {
                "42P05"
            } else if message.starts_with("cursor ") && message.ends_with(" already exists") {
                "42P03"
            } else if message.starts_with("bind message ") {
                "08P01"
            } else if message.ends_with(" cannot be run")
                || message.contains("currval of sequence")
                || message.contains("lastval is not yet defined")
            {
                "55000"
            } else if message.starts_with("schema ") && message.ends_with(" already exists") {
                "42P06"
            } else if message.starts_with("schema ") && message.ends_with(" does not exist")
                || message == "no schema has been selected to create in"
            {
                "3F000"
            } else if message.starts_with("cannot drop schema ")
                || message.starts_with("cannot drop view ")
            {
                "2BP01"
            } else if message.ends_with(" is not a sequence") {
                "42809"
            } else if message.starts_with("cannot insert a non-DEFAULT value into column")
                || message.ends_with(" can only be updated to DEFAULT")
            {
                "428C9"
            } else {
                "42601"
            }
        }
        Error::ArityMismatch { .. } => "42601",
        Error::TypeMismatch { .. } => "42804",
        Error::StringDataRightTruncation { .. } => "22001",
        Error::InvalidValue { .. } | Error::InvalidJson { .. } => "22P02",
        Error::InvalidEncoding { .. } => "22021",
        Error::NumericOverflow => "22003",
        Error::InvalidDatetimeFormat { .. } => "22007",
        Error::DatetimeFieldOverflow { .. } => "22008",
        Error::DivisionByZero => "22012",
        Error::InvalidArgumentForLogarithm { .. } => "2201E",
        Error::InvalidArgumentForPower { .. } => "2201F",
        Error::InvalidParameterValue { .. } => "22023",
        Error::InvalidRegularExpression { .. } => "2201B",
        Error::NullViolation { .. } => "23502",
        Error::DuplicateKey { .. } | Error::UniqueViolation { .. } => "23505",
        Error::CheckViolation { .. } => "23514",
        Error::ForeignKeyViolation { .. } => "23503",
        Error::RestrictViolation { .. } => "23001",
        Error::CardinalityViolation { .. } => "21000",
        Error::InvalidSavepoint { .. } => "3B001",
        Error::NoActiveTransaction => "25P01",
        Error::ReadOnlyTransaction => "25006",
        Error::ColumnInUse { .. } | Error::DependentObjectsStillExist { .. } => "2BP01",
        Error::InvalidSchema { message } => {
            if message.contains("CHECK constraint")
                || message.contains("depends on")
                || message.contains("references")
                || message.contains("referenced")
            {
                "2BP01"
            } else if message.contains("duplicate column") || message.contains("empty or taken") {
                "42701"
            } else {
                "42P16"
            }
        }
        Error::PrimaryKeyChanged { .. } | Error::Unsupported { .. } => "0A000",
        Error::WriteConflict { .. } | Error::SchemaChanged { .. } => "40001",
        Error::DeadlockDetected => "40P01",
        Error::LockNotAvailable { .. } => "55P03",
        Error::MemoryBudgetExceeded { .. } => "53200",
        Error::TransactionTooLarge { .. } => "54000",
        Error::WriteStalled { .. } => "53000",
        Error::QueryCancelled { .. } => "57014",
        Error::PermissionDenied { .. } => "42501",
        _ => "XX000",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlstate_maps_regex_and_data_errors() {
        assert_eq!(sqlstate(&Error::DivisionByZero), "22012");
        assert_eq!(
            sqlstate(&Error::InvalidRegularExpression {
                message: "brackets [] not balanced".to_owned()
            }),
            "2201B"
        );
        assert_eq!(sqlstate(&Error::NumericOverflow), "22003");
        assert_eq!(
            sqlstate(&Error::InvalidQuery {
                message: "GROUP BY position 5 is not in select list".to_owned(),
            }),
            "42P10"
        );
        assert_eq!(
            sqlstate(&Error::InvalidQuery {
                message: "ORDER BY position 9 is not in select list".to_owned(),
            }),
            "42P10"
        );
        assert_eq!(
            sqlstate(&Error::InvalidQuery {
                message: "aggregate functions are not allowed in GROUP BY".to_owned(),
            }),
            "42803"
        );
        assert_eq!(
            sqlstate(&Error::InvalidQuery {
                message: "ambiguous ORDER BY column \"id\"".to_owned(),
            }),
            "42702"
        );
        assert_eq!(
            sqlstate(&Error::InvalidQuery {
                message: "ambiguous column \"id\"".to_owned(),
            }),
            "42702"
        );
        assert_eq!(
            sqlstate(&Error::InvalidQuery {
                message: "table name \"a1\" specified more than once".to_owned(),
            }),
            "42712"
        );
        assert_eq!(
            sqlstate(&Error::InvalidParameterValue {
                message: "bad precision".to_owned()
            }),
            "22023"
        );
        assert_eq!(
            sqlstate(&Error::CardinalityViolation {
                message: "duplicate target".to_owned()
            }),
            "21000"
        );
        assert_eq!(
            sqlstate(&Error::RestrictViolation {
                table: "child".to_owned(),
                constraint: "child_fk".to_owned(),
            }),
            "23001"
        );
        assert_eq!(
            sqlstate(&Error::InvalidDatetimeFormat {
                message: "bad date".to_owned()
            }),
            "22007"
        );
        assert_eq!(
            sqlstate(&Error::DatetimeFieldOverflow {
                message: "month 13".to_owned()
            }),
            "22008"
        );
        assert_eq!(
            sqlstate(&Error::InvalidArgumentForLogarithm {
                message: "ln(0)".to_owned()
            }),
            "2201E"
        );
        assert_eq!(
            sqlstate(&Error::InvalidArgumentForPower {
                message: "sqrt(-1)".to_owned()
            }),
            "2201F"
        );
        assert_eq!(
            sqlstate(&Error::StringDataRightTruncation {
                message: "value too long for type character varying(3)".to_owned()
            }),
            "22001"
        );
        assert_eq!(
            sqlstate(&Error::UnknownTable {
                table: rizzdb_core::TableId::new(1),
            }),
            "42P01"
        );
        assert_eq!(
            sqlstate(&Error::UnknownIndex {
                index: rizzdb_core::IndexId::new(1),
            }),
            "42704"
        );
        assert_eq!(
            sqlstate(&Error::ArityMismatch {
                expected: 2,
                actual: 3,
            }),
            "42601"
        );
        assert_eq!(
            sqlstate(&Error::TypeMismatch {
                column: rizzdb_core::ColumnId::new(0),
            }),
            "42804"
        );
        assert_eq!(sqlstate(&Error::ReadOnlyTransaction), "25006");
        assert_eq!(
            sqlstate(&Error::ColumnInUse {
                table: rizzdb_core::TableId::new(1),
                column: rizzdb_core::ColumnId::new(1),
            }),
            "2BP01"
        );
        assert_eq!(
            sqlstate(&Error::InvalidSchema {
                message: "duplicate column 'a'".to_owned(),
            }),
            "42701"
        );
        assert_eq!(
            sqlstate(&Error::InvalidSchema {
                message: "column referenced by CHECK constraint".to_owned(),
            }),
            "2BP01"
        );
        assert_eq!(
            sqlstate(&Error::PrimaryKeyChanged {
                table: rizzdb_core::TableId::new(1),
                row: rizzdb_core::RowId::new(1),
            }),
            "0A000"
        );
        assert_eq!(
            sqlstate(&Error::TransactionTooLarge { size: 20_000_000 }),
            "54000"
        );
        assert_eq!(
            sqlstate(&Error::WriteStalled {
                table: rizzdb_core::TableId::new(1),
                reason: "l0".to_owned(),
                cause: None,
            }),
            "53000"
        );
    }
}
