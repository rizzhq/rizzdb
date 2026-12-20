//! PostgreSQL v3.0 connection session state machine: TLS upgrade, authentication, Simple Query,
//! Extended Query (`Parse`/`Bind`/`Describe`/`Execute`/`Close`/`Flush`/`Sync`), transaction error
//! recovery, idle/idle-in-transaction timeouts, and server control commands (`BACKUP`, `SHOW`, ...).

use std::collections::HashMap;
use std::io::{self, Write};
use std::net::TcpStream;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rizzdb_core::result::ResultSet;
use rizzdb_core::{CatalogVersion, DataType, Error, Result, Value};
use rizzdb_log::{StdVfs, Vfs};
use rizzdb_query::{
    MemoryReservation, PreparedDescription, PreparedSql, QueryMemoryPool, SqlResult,
    estimate_result_set_bytes,
};
use rizzdb_txn::{BackupOptions, Engine, OwnedTxn, Session, TxnSavepoint, VerifyOptions};

use crate::scram::{ScramChallenge, constant_time_eq, random_cancel_key};
use crate::wire::{
    ClientStream, MAX_MESSAGE_LEN, MAX_STARTUP_MESSAGE_LEN, StartupPacket, decode_param,
    effective_result_format, read_cstr, read_i16, read_i32, read_startup_packet, sqlstate,
    try_read_message, write_auth_cleartext, write_auth_ok, write_auth_sasl,
    write_auth_sasl_continue, write_auth_sasl_final, write_backend_key, write_bind_complete,
    write_close_complete, write_command_complete, write_empty_query, write_error, write_fatal,
    write_no_data, write_notice, write_param_description, write_param_status, write_parse_complete,
    write_portal_suspended, write_ready, write_row_description, write_row_view,
};
use crate::{AuthConfig, AuthMethod, DEFAULT_AUTH_TIMEOUT, PreAuthGuard, ServerRuntime};

const MAX_STATEMENTS_PER_CONN: usize = 256;
/// Maximum estimated memory retained by cached prepared statements per connection (4 MiB).
const MAX_PREPARED_BYTES_PER_CONN: usize = 4 * 1024 * 1024;
const MAX_PORTALS_PER_CONN: usize = 64;
/// Maximum total decoded parameter bytes retained across all open portals on a single connection.
const MAX_PORTAL_PARAMS_BYTES_PER_CONN: usize = 16 * 1024 * 1024;
/// Maximum total suspended portal result bytes retained on a single connection.
const MAX_PORTAL_RESULT_BYTES_PER_CONN: usize = 16 * 1024 * 1024;
/// Maximum length in bytes of any string session GUC value.
const MAX_GUC_VALUE_BYTES: usize = 4 * 1024;
/// Maximum number of active savepoints in a single explicit transaction.
const MAX_SAVEPOINTS_PER_TXN: usize = 256;
/// Maximum byte length of a savepoint identifier.
const MAX_SAVEPOINT_NAME_BYTES: usize = 256;
const DEFAULT_FRAME_AND_WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum snapshot-refresh retries for a first statement / autocommit statement after waiting on
/// a row lock (`ADR-0082`).
const MAX_LOCK_WAIT_RETRIES: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DiscardKind {
    All,
    Plans,
    Sequences,
    Temp,
}

#[derive(Clone, Debug)]
enum ControlCommand {
    Begin,
    Commit,
    Rollback,
    Savepoint(String),
    ReleaseSavepoint(String),
    RollbackToSavepoint(String),
    Set {
        param: String,
        value: Option<String>,
    },
    Reset(Option<String>),
    Show(String),
    ShowAll,
    Deallocate(Option<String>),
    Discard(DiscardKind),
    CloseAll,
    Copy(crate::copy::CopySpec),
    Backup(String),
    Verify,
}

impl ControlCommand {
    fn is_txn_end(&self) -> bool {
        matches!(
            self,
            Self::Commit | Self::Rollback | Self::RollbackToSavepoint(_)
        )
    }
}

/// Mutable PostgreSQL session GUC values.
#[derive(Clone, Debug, PartialEq, Eq)]
struct GucValues {
    application_name: String,
    client_encoding: String,
    date_style: String,
    interval_style: String,
    time_zone: String,
    search_path: String,
    extra_float_digits: String,
    client_min_messages: String,
    bytea_output: String,
    lock_timeout: Option<Duration>,
}

impl Default for GucValues {
    fn default() -> Self {
        Self {
            application_name: String::new(),
            client_encoding: "UTF8".to_owned(),
            date_style: "ISO, MDY".to_owned(),
            interval_style: "postgres".to_owned(),
            time_zone: "UTC".to_owned(),
            search_path: "\"$user\", public".to_owned(),
            extra_float_digits: "1".to_owned(),
            client_min_messages: "notice".to_owned(),
            bytea_output: "hex".to_owned(),
            lock_timeout: None,
        }
    }
}

/// Per-connection PostgreSQL session configuration parameters (GUCs), preserving connection
/// startup `reset_val`s so `RESET` / `RESET ALL` / `DISCARD ALL` restore startup settings.
#[derive(Clone, Debug, Default)]
struct SessionGucs {
    cur: GucValues,
    defaults: GucValues,
}

impl SessionGucs {
    fn from_startup(params: &[(String, String)]) -> Self {
        let mut gucs = Self::default();
        for (k, v) in params {
            let _ = gucs.set_param(k, Some(v));
        }
        gucs.defaults = gucs.cur.clone();
        gucs
    }

    /// Updates a supported session GUC (`value == None` resets to startup default). Returns
    /// `Some((report_name, new_value))` when PostgreSQL GUC_REPORT requires a `ParameterStatus`.
    fn set_param(
        &mut self,
        raw_param: &str,
        value: Option<&str>,
    ) -> Result<Option<(&'static str, String)>> {
        if let Some(v) = value
            && v.len() > MAX_GUC_VALUE_BYTES
        {
            return Err(Error::InvalidValue {
                message: format!(
                    "configuration parameter {raw_param:?} value exceeds maximum length ({MAX_GUC_VALUE_BYTES} bytes)"
                ),
            });
        }
        let def = &self.defaults;
        let key = raw_param.to_ascii_lowercase();
        match key.as_str() {
            "application_name" => {
                let next = value
                    .map(str::to_owned)
                    .unwrap_or_else(|| def.application_name.clone());
                self.cur.application_name = next.clone();
                Ok(Some(("application_name", next)))
            }
            "client_encoding" | "names" => {
                let next = match value {
                    None => def.client_encoding.clone(),
                    Some(v)
                        if v.eq_ignore_ascii_case("UTF8")
                            || v.eq_ignore_ascii_case("UTF-8")
                            || v.eq_ignore_ascii_case("UNICODE") =>
                    {
                        "UTF8".to_owned()
                    }
                    Some(other) => {
                        return Err(Error::Unsupported {
                            message: format!(
                                "unsupported client_encoding {other:?} (only UTF8 is supported)"
                            ),
                        });
                    }
                };
                self.cur.client_encoding = next.clone();
                Ok(Some(("client_encoding", next)))
            }
            "datestyle" => {
                let next = value
                    .map(str::to_owned)
                    .unwrap_or_else(|| def.date_style.clone());
                self.cur.date_style = next.clone();
                Ok(Some(("DateStyle", next)))
            }
            "intervalstyle" => {
                let next = value
                    .map(str::to_owned)
                    .unwrap_or_else(|| def.interval_style.clone());
                self.cur.interval_style = next.clone();
                Ok(Some(("IntervalStyle", next)))
            }
            "timezone" | "time zone" => {
                let next = match value {
                    None => def.time_zone.clone(),
                    Some(v) if v.eq_ignore_ascii_case("LOCAL") => def.time_zone.clone(),
                    Some(v) => v.to_owned(),
                };
                self.cur.time_zone = next.clone();
                Ok(Some(("TimeZone", next)))
            }
            "search_path" => {
                self.cur.search_path = value
                    .map(str::to_owned)
                    .unwrap_or_else(|| def.search_path.clone());
                Ok(None)
            }
            "extra_float_digits" => {
                self.cur.extra_float_digits = value
                    .map(str::to_owned)
                    .unwrap_or_else(|| def.extra_float_digits.clone());
                Ok(None)
            }
            "client_min_messages" => {
                self.cur.client_min_messages = value
                    .map(|v| v.to_ascii_lowercase())
                    .unwrap_or_else(|| def.client_min_messages.clone());
                Ok(None)
            }
            "bytea_output" => {
                self.cur.bytea_output = value
                    .map(|v| v.to_ascii_lowercase())
                    .unwrap_or_else(|| def.bytea_output.clone());
                Ok(None)
            }
            "standard_conforming_strings" => {
                let is_on = value.is_none_or(|v| {
                    v.eq_ignore_ascii_case("on") || v.eq_ignore_ascii_case("true") || v == "1"
                });
                if !is_on {
                    return Err(Error::Unsupported {
                        message: "standard_conforming_strings cannot be disabled in RizzDB"
                            .to_owned(),
                    });
                }
                Ok(Some(("standard_conforming_strings", "on".to_owned())))
            }
            "default_transaction_read_only" => {
                let is_off = value.is_none_or(|v| {
                    v.eq_ignore_ascii_case("off") || v.eq_ignore_ascii_case("false") || v == "0"
                });
                if !is_off {
                    return Err(Error::Unsupported {
                        message: "default_transaction_read_only = on is not supported in RizzDB"
                            .to_owned(),
                    });
                }
                Ok(None)
            }
            "lock_timeout" => {
                self.cur.lock_timeout = match value {
                    None => def.lock_timeout,
                    Some(v) => Self::parse_timeout(v)?,
                };
                Ok(None)
            }
            _ => Err(Error::Unsupported {
                message: format!("unsupported SET/RESET parameter {raw_param:?}"),
            }),
        }
    }

    fn parse_timeout(raw: &str) -> Result<Option<Duration>> {
        let s = raw.trim();
        let lower = s.to_ascii_lowercase();
        let (num_str, mult_ms): (&str, u64) = if let Some(p) = lower.strip_suffix("ms") {
            (p.trim(), 1)
        } else if let Some(p) = lower.strip_suffix("min") {
            (p.trim(), 60_000)
        } else if let Some(p) = lower.strip_suffix('s') {
            (p.trim(), 1_000)
        } else if let Some(p) = lower.strip_suffix('h') {
            (p.trim(), 3_600_000)
        } else {
            (lower.as_str(), 1)
        };
        let n: u64 = num_str.parse().map_err(|_| Error::InvalidParameterValue {
            message: format!("invalid value for parameter \"lock_timeout\": {raw:?}"),
        })?;
        if n == 0 {
            Ok(None)
        } else {
            Ok(Some(Duration::from_millis(n.saturating_mul(mult_ms))))
        }
    }

    fn reset_all(&mut self) -> Vec<(&'static str, String)> {
        let def = &self.defaults;
        let mut updates = Vec::new();
        if self.cur.application_name != def.application_name {
            updates.push(("application_name", def.application_name.clone()));
        }
        if self.cur.client_encoding != def.client_encoding {
            updates.push(("client_encoding", def.client_encoding.clone()));
        }
        if self.cur.date_style != def.date_style {
            updates.push(("DateStyle", def.date_style.clone()));
        }
        if self.cur.interval_style != def.interval_style {
            updates.push(("IntervalStyle", def.interval_style.clone()));
        }
        if self.cur.time_zone != def.time_zone {
            updates.push(("TimeZone", def.time_zone.clone()));
        }
        self.cur = def.clone();
        updates
    }

    fn format_timeout(timeout: Option<Duration>) -> String {
        match timeout {
            None => "0".to_owned(),
            Some(d) => {
                let ms = d.as_millis();
                if ms == 0 {
                    "0".to_owned()
                } else if ms.is_multiple_of(1000) {
                    format!("{}s", ms / 1000)
                } else {
                    format!("{ms}ms")
                }
            }
        }
    }

    fn show_param(&self, what: &str, statement_timeout: Option<Duration>) -> Result<String> {
        let key = what.to_ascii_lowercase();
        let val = match key.as_str() {
            "server_version" => "19.0 (RizzDB)".to_owned(),
            "server_version_num" => "190000".to_owned(),
            "transaction_isolation" | "default_transaction_isolation" => {
                "repeatable read".to_owned()
            }
            "transaction_read_only" | "default_transaction_read_only" => "off".to_owned(),
            "server_encoding" => "UTF8".to_owned(),
            "client_encoding" => self.cur.client_encoding.clone(),
            "standard_conforming_strings" | "integer_datetimes" => "on".to_owned(),
            "datestyle" => self.cur.date_style.clone(),
            "intervalstyle" => self.cur.interval_style.clone(),
            "timezone" | "time zone" => self.cur.time_zone.clone(),
            "application_name" => self.cur.application_name.clone(),
            "search_path" => self.cur.search_path.clone(),
            "extra_float_digits" => self.cur.extra_float_digits.clone(),
            "client_min_messages" => self.cur.client_min_messages.clone(),
            "bytea_output" => self.cur.bytea_output.clone(),
            "statement_timeout" => Self::format_timeout(statement_timeout),
            "lock_timeout" => Self::format_timeout(self.cur.lock_timeout),
            "max_identifier_length" => "63".to_owned(),
            "is_superuser" => "on".to_owned(),
            "in_hot_standby" => "off".to_owned(),
            _ => {
                return Err(Error::InvalidQuery {
                    message: format!("unrecognized configuration parameter \"{what}\""),
                });
            }
        };
        Ok(val)
    }

    fn show_all(
        &self,
        statement_timeout: Option<Duration>,
    ) -> Vec<(&'static str, String, &'static str)> {
        vec![
            (
                "application_name",
                self.cur.application_name.clone(),
                "Sets the application name to be reported in statistics and logs.",
            ),
            (
                "bytea_output",
                self.cur.bytea_output.clone(),
                "Sets the output format for bytea.",
            ),
            (
                "client_encoding",
                self.cur.client_encoding.clone(),
                "Sets the client's character set encoding.",
            ),
            (
                "client_min_messages",
                self.cur.client_min_messages.clone(),
                "Sets the message levels that are sent to the client.",
            ),
            (
                "DateStyle",
                self.cur.date_style.clone(),
                "Sets the display format for date and time values.",
            ),
            (
                "default_transaction_isolation",
                "repeatable read".to_owned(),
                "Sets the transaction isolation level of each new transaction.",
            ),
            (
                "default_transaction_read_only",
                "off".to_owned(),
                "Sets the default read-only status of new transactions.",
            ),
            (
                "extra_float_digits",
                self.cur.extra_float_digits.clone(),
                "Sets the number of digits displayed for floating-point values.",
            ),
            (
                "in_hot_standby",
                "off".to_owned(),
                "Shows whether hot standby is currently active.",
            ),
            (
                "integer_datetimes",
                "on".to_owned(),
                "Datetimes are integer based.",
            ),
            (
                "IntervalStyle",
                self.cur.interval_style.clone(),
                "Sets the display format for interval values.",
            ),
            (
                "is_superuser",
                "on".to_owned(),
                "Shows whether the current user is a superuser.",
            ),
            (
                "max_identifier_length",
                "63".to_owned(),
                "Shows the maximum identifier length.",
            ),
            (
                "search_path",
                self.cur.search_path.clone(),
                "Sets the schema search order for names that are not schema-qualified.",
            ),
            (
                "server_encoding",
                "UTF8".to_owned(),
                "Sets the server (database) character set encoding.",
            ),
            (
                "server_version",
                "19.0 (RizzDB)".to_owned(),
                "Shows the server version.",
            ),
            (
                "server_version_num",
                "190000".to_owned(),
                "Shows the server version as an integer.",
            ),
            (
                "standard_conforming_strings",
                "on".to_owned(),
                "Causes '...' strings to treat backslashes literally.",
            ),
            (
                "statement_timeout",
                Self::format_timeout(statement_timeout),
                "Sets the maximum allowed duration of any statement.",
            ),
            (
                "lock_timeout",
                Self::format_timeout(self.cur.lock_timeout),
                "Sets the maximum allowed duration of any wait for a lock.",
            ),
            (
                "TimeZone",
                self.cur.time_zone.clone(),
                "Sets the time zone for displaying and interpreting time stamps.",
            ),
            (
                "transaction_isolation",
                "repeatable read".to_owned(),
                "Sets the current transaction's isolation level.",
            ),
            (
                "transaction_read_only",
                "off".to_owned(),
                "Sets the current transaction's read-only status.",
            ),
        ]
    }
}

enum StatementKind {
    Empty,
    Control(ControlCommand),
    Sql {
        prepared: Arc<PreparedSql>,
        declared_param_oids: Vec<i32>,
        /// Cached `(catalog_version, param_types, desc)` to avoid re-binding on every Bind/Describe.
        cached_desc: Option<(CatalogVersion, Vec<Option<DataType>>, StatementDesc)>,
        /// The result column types of the statement's first description: a later description
        /// that differs (DDL changed the result) fails instead of sending rows a client
        /// decodes with the description it already has, as in PostgreSQL.
        result_shape: Option<Vec<DataType>>,
    },
}

impl StatementKind {
    fn is_txn_end(&self) -> bool {
        matches!(self, Self::Control(cmd) if cmd.is_txn_end())
    }
}

struct StoredStatement {
    kind: StatementKind,
    approx_bytes: usize,
    cached_desc_bytes: usize,
    stmt_mem: Option<rizzdb_query::MemoryReservation>,
}

type StatementDesc = (Vec<i32>, Option<Vec<(String, DataType)>>);

/// The error of a prepared statement whose result columns changed since it was first described.
const RESULT_SHAPE_CHANGED: &str = "cached plan must not change result type";

enum PortalResult {
    Rows {
        rs: ResultSet,
        formats: Vec<i16>,
        cursor: usize,
        tag: String,
        /// Memory reservation held against `QueryMemoryPool` for `rs` from execution through wire
        /// emission (and across portal suspension) until dropped.
        mem: Option<MemoryReservation>,
    },
    Command {
        tag: String,
        param_statuses: Vec<(&'static str, String)>,
    },
    NoticeAndCommand {
        code: &'static str,
        notice: &'static str,
        tag: String,
    },
    Empty,
    /// Portal ran to completion; row-returning portals return `SELECT 0` on re-`Execute`,
    /// whereas command/empty portals fail with SQLSTATE `55000` (`portal ... cannot be run`).
    Completed {
        is_query: bool,
    },
}

impl PortalResult {
    fn command(tag: impl Into<String>) -> Self {
        Self::Command {
            tag: tag.into(),
            param_statuses: Vec::new(),
        }
    }
}

/// Snapshot of the statement bound into a portal so re-parsing `""` or overwriting/closing a
/// prepared statement name cannot redirect or invalidate an already-bound portal.
#[derive(Clone)]
enum BoundStatement {
    Empty,
    Control(ControlCommand),
    Sql {
        prepared: Arc<PreparedSql>,
        declared_param_oids: Vec<i32>,
    },
}

impl BoundStatement {
    fn from_kind(kind: &StatementKind) -> Self {
        match kind {
            StatementKind::Empty => Self::Empty,
            StatementKind::Control(cmd) => Self::Control(cmd.clone()),
            StatementKind::Sql {
                prepared,
                declared_param_oids,
                ..
            } => Self::Sql {
                prepared: Arc::clone(prepared),
                declared_param_oids: declared_param_oids.clone(),
            },
        }
    }

    fn is_txn_end(&self) -> bool {
        matches!(
            self,
            Self::Control(
                ControlCommand::Commit
                    | ControlCommand::Rollback
                    | ControlCommand::RollbackToSavepoint(_)
            )
        )
    }
}

struct StoredPortal {
    bound_stmt: BoundStatement,
    params: Vec<Value>,
    params_bytes: usize,
    result_bytes: usize,
    result_formats: Vec<i16>,
    /// Populated lazily on first `Execute` (or resumed across `PortalSuspended` batches).
    executed: Option<PortalResult>,
    /// The column types a `Describe` of the portal sent; its rows must have them.
    described: Option<Vec<DataType>>,
    /// Memory reservation held against `QueryMemoryPool` for decoded `params` from `Bind` until drop.
    _param_mem: Option<MemoryReservation>,
}

/// Transaction ownership mode of a pgwire connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TxnMode {
    /// Idle (no active transaction).
    None,
    /// Explicit transaction block started by `BEGIN` / `START TRANSACTION`.
    Explicit,
    /// Implicit transaction block started for a multi-statement Simple Query or an Extended Query
    /// execution before `Sync`.
    Implicit,
}

struct SessionState {
    session: Session,
    engine: Arc<Engine>,
    query_pool: Option<Arc<QueryMemoryPool>>,
    txn: Option<OwnedTxn>,
    txn_mode: TxnMode,
    savepoints: Vec<(String, TxnSavepoint)>,
    gucs: SessionGucs,
    statements: HashMap<String, StoredStatement>,
    statements_bytes: usize,
    portals: HashMap<String, StoredPortal>,
    /// Reusable per-row wire encoding buffer.
    row_scratch: Vec<u8>,
    /// Inside an Extended Query pipeline: ignore messages until `Sync` after an error.
    skip_until_sync: bool,
    /// Inside an explicit `BEGIN` block where a statement failed: reject everything until
    /// `ROLLBACK`/`COMMIT` or `ROLLBACK TO SAVEPOINT`.
    txn_aborted: bool,
    /// Whether any prior statement in the active transaction has already used its snapshot
    /// (`ADR-0082`: first statement may refresh snapshot after a lock wait).
    txn_snapshot_used: bool,
    /// Per-connection cancellation flag set by PostgreSQL `CancelRequest`.
    cancel_flag: Arc<AtomicBool>,
    /// Server shutdown flag.
    shutdown: Arc<AtomicBool>,
    /// Cooperative per-statement timeout.
    statement_timeout: Option<Duration>,
    /// Per-frame socket read timeout used by COPY-IN streaming.
    frame_timeout: Duration,
    /// Whether SQL `CHECKPOINT` / `COMPACT` are permitted over this wire session (ADR-0054).
    allow_maintenance: bool,
    /// Per-session `currval`/`lastval` state across statements on this connection.
    seq_state: Arc<std::sync::Mutex<rizzdb_query::SessionSeqState>>,
    /// Cloned non-blocking TCP handle for peer-disconnect detection during long queries.
    disconnect_tcp: Option<TcpStream>,
}

impl SessionState {
    fn insert_statement(&mut self, name: String, stmt: StoredStatement) {
        let added = stmt.approx_bytes;
        if let Some(prev) = self.statements.insert(name, stmt) {
            self.statements_bytes = self.statements_bytes.saturating_sub(prev.approx_bytes);
        }
        self.statements_bytes = self.statements_bytes.saturating_add(added);
    }

    fn remove_statement(&mut self, name: &str) {
        if let Some(prev) = self.statements.remove(name) {
            self.statements_bytes = self.statements_bytes.saturating_sub(prev.approx_bytes);
        }
    }

    fn clear_statements(&mut self) {
        self.statements.clear();
        self.statements_bytes = 0;
    }

    fn in_explicit_transaction(&self) -> bool {
        self.txn_mode == TxnMode::Explicit
    }

    fn in_implicit_transaction(&self) -> bool {
        self.txn_mode == TxnMode::Implicit
    }

    fn in_transaction(&self) -> bool {
        self.txn_mode != TxnMode::None
    }

    fn begin_implicit_txn(&mut self) -> Result<()> {
        debug_assert_eq!(self.txn_mode, TxnMode::None);
        debug_assert!(self.txn.is_none());
        self.txn = Some(self.session.begin()?);
        self.txn_mode = TxnMode::Implicit;
        self.txn_snapshot_used = false;
        self.savepoints.clear();
        Ok(())
    }

    fn abort_implicit_txn(&mut self) {
        if self.txn_mode == TxnMode::Implicit {
            self.txn = None;
            self.txn_mode = TxnMode::None;
            self.txn_snapshot_used = false;
            self.savepoints.clear();
            self.portals.clear();
        }
    }

    /// Commits an active implicit transaction at the end of a Simple Query message or at an
    /// Extended Query `Sync` boundary, and closes any non-explicit-transaction portals so
    /// suspended portals cannot outlive `Sync` outside `BEGIN`. Always leaves
    /// `txn_mode != TxnMode::Implicit`.
    fn finish_implicit_txn(&mut self) -> Result<()> {
        if self.txn_mode == TxnMode::Explicit {
            return Ok(());
        }
        self.portals.clear();
        if self.txn_mode != TxnMode::Implicit {
            return Ok(());
        }
        let tx = self.txn.take();
        self.txn_mode = TxnMode::None;
        self.txn_snapshot_used = false;
        self.savepoints.clear();
        if self.cancel_flag.swap(false, Ordering::AcqRel) {
            drop(tx);
            return Err(Error::QueryCancelled {
                reason: "canceling statement due to user request".to_owned(),
            });
        }
        if let Some(tx) = tx
            && let Err(err) = tx.commit()
        {
            return Err(err);
        }
        Ok(())
    }

    fn current_catalog_version(&self) -> CatalogVersion {
        if let Some(tx) = self.txn.as_ref() {
            tx.snapshot().catalog_version
        } else {
            self.engine.catalog_version()
        }
    }

    fn ready_status(&self) -> u8 {
        debug_assert!(
            !self.in_implicit_transaction(),
            "implicit transaction must be committed or aborted before ReadyForQuery"
        );
        if self.txn_aborted {
            b'E'
        } else if self.in_explicit_transaction() {
            b'T'
        } else {
            b'I'
        }
    }

    fn mark_error(&mut self) {
        match self.txn_mode {
            TxnMode::Explicit => {
                // Keep `txn` alive while savepoints exist so `ROLLBACK TO SAVEPOINT` can recover
                // from `E` -> `T`. Without savepoints, release the MVCC snapshot pin immediately
                // while keeping `txn_aborted = true` until ROLLBACK/COMMIT.
                if self.savepoints.is_empty() {
                    self.txn = None;
                }
                self.txn_aborted = true;
                // Destroy suspended portals on transaction abort and release their pool
                // reservations.
                self.portals.clear();
            }
            TxnMode::Implicit => {
                // Roll back the implicit transaction immediately so zero partial writes survive
                // and ReadyForQuery reports 'I' (idle).
                self.abort_implicit_txn();
            }
            TxnMode::None => {
                self.portals.clear();
            }
        }
    }
}

// Network connection timeouts sit outside the deterministic engine core (ADR-0011).
#[allow(clippy::disallowed_methods)]
pub(crate) fn handle_client(
    tcp: TcpStream,
    runtime: Arc<ServerRuntime>,
    pid: u32,
    pre_auth_guard: Option<PreAuthGuard>,
) -> io::Result<()> {
    // Clear O_NONBLOCK inherited from the non-blocking listener on macOS/*BSD so SO_RCVTIMEO works
    // instead of busy-spinning at 100% CPU.
    let _ = tcp.set_nonblocking(false);
    let _ = tcp.set_nodelay(true);
    let _ = tcp.set_read_timeout(Some(Duration::from_millis(100)));
    let frame_timeout = runtime
        .connection_timeout
        .unwrap_or(DEFAULT_FRAME_AND_WRITE_TIMEOUT)
        .min(DEFAULT_FRAME_AND_WRITE_TIMEOUT);
    let _ = tcp.set_write_timeout(Some(frame_timeout));

    let mut stream = ClientStream::plain(tcp);
    let auth_timeout = frame_timeout.min(DEFAULT_AUTH_TIMEOUT);
    stream.set_write_control(Arc::clone(&runtime.shutdown), None, auth_timeout);
    let startup_deadline = Some(Instant::now() + auth_timeout);

    // 1. Startup & optional TLS upgrade.
    let startup_params = loop {
        match read_startup_packet(&mut stream, &runtime.shutdown, startup_deadline) {
            Ok(StartupPacket::SslRequest) => {
                #[cfg(feature = "tls")]
                if let Some(tls_cfg) = &runtime.tls_config {
                    stream.write_all(b"S")?;
                    stream.flush()?;
                    stream = stream.upgrade_tls(
                        Arc::clone(tls_cfg),
                        &runtime.shutdown,
                        startup_deadline,
                        auth_timeout,
                    )?;
                } else {
                    stream.write_all(b"N")?;
                    stream.flush()?;
                }
                #[cfg(not(feature = "tls"))]
                {
                    stream.write_all(b"N")?;
                    stream.flush()?;
                }
            }
            Ok(StartupPacket::CancelRequest {
                pid: target_pid,
                secret_key: target_key,
            }) => {
                handle_cancel_request(&stream, &runtime, target_pid, target_key);
                return Ok(());
            }
            Ok(StartupPacket::Closed) => return Ok(()),
            Ok(StartupPacket::Startup { params }) => break params,
            Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                runtime
                    .metrics
                    .connection_timeouts
                    .fetch_add(1, Ordering::Relaxed);
                return Ok(());
            }
            Err(_) => return Ok(()),
        }
    };

    stream.set_write_control(Arc::clone(&runtime.shutdown), None, frame_timeout);
    handle_post_startup(
        &mut stream,
        startup_params,
        startup_deadline,
        runtime,
        pid,
        false,
        pre_auth_guard,
    )
}

#[allow(clippy::disallowed_methods)]
pub(crate) fn handle_client_stream(
    stream: &mut ClientStream,
    runtime: Arc<ServerRuntime>,
    pid: u32,
) -> io::Result<()> {
    let frame_timeout = runtime
        .connection_timeout
        .unwrap_or(DEFAULT_FRAME_AND_WRITE_TIMEOUT)
        .min(DEFAULT_FRAME_AND_WRITE_TIMEOUT);
    let auth_timeout = frame_timeout.min(DEFAULT_AUTH_TIMEOUT);
    let startup_deadline = Some(Instant::now() + auth_timeout);

    let startup_params = loop {
        match read_startup_packet(stream, &runtime.shutdown, startup_deadline) {
            Ok(StartupPacket::SslRequest) => {
                stream.write_all(b"N")?;
                stream.flush()?;
            }
            Ok(StartupPacket::CancelRequest {
                pid: target_pid,
                secret_key: target_key,
            }) => {
                handle_cancel_request(stream, &runtime, target_pid, target_key);
                return Ok(());
            }
            Ok(StartupPacket::Closed) => return Ok(()),
            Ok(StartupPacket::Startup { params }) => break params,
            Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                runtime
                    .metrics
                    .connection_timeouts
                    .fetch_add(1, Ordering::Relaxed);
                return Ok(());
            }
            Err(_) => return Ok(()),
        }
    };

    handle_post_startup(
        stream,
        startup_params,
        startup_deadline,
        runtime,
        pid,
        true,
        None,
    )
}

pub(crate) fn handle_cancel_request(
    stream: &ClientStream,
    runtime: &ServerRuntime,
    target_pid: u32,
    target_key: u32,
) {
    if runtime.require_tls && !stream.is_tls() {
        return;
    }
    if let Ok(map) = runtime.active_cancels.lock()
        && let Some((expected_key, flag)) = map.get(&target_pid)
        && constant_time_eq(&expected_key.to_be_bytes(), &target_key.to_be_bytes())
    {
        flag.store(true, Ordering::Release);
    }
}

fn run_step<T>(propagate_panics: bool, f: impl FnOnce() -> T) -> std::thread::Result<T> {
    if propagate_panics {
        Ok(f())
    } else {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
    }
}

#[allow(clippy::disallowed_methods)]
fn handle_post_startup(
    stream: &mut ClientStream,
    startup_params: Vec<(String, String)>,
    startup_deadline: Option<Instant>,
    runtime: Arc<ServerRuntime>,
    pid: u32,
    propagate_panics: bool,
    pre_auth_guard: Option<PreAuthGuard>,
) -> io::Result<()> {
    let frame_timeout = runtime
        .connection_timeout
        .unwrap_or(DEFAULT_FRAME_AND_WRITE_TIMEOUT)
        .min(DEFAULT_FRAME_AND_WRITE_TIMEOUT);

    // Enforce require_tls if configured.
    if runtime.require_tls && !stream.is_tls() {
        runtime
            .metrics
            .auth_failures
            .fetch_add(1, Ordering::Relaxed);
        let _ = write_fatal(stream, "28000", "TLS connection is required");
        let _ = stream.flush();
        return Ok(());
    }

    // 2. Authentication.
    if let Some(auth) = &runtime.auth
        && !authenticate(
            stream,
            auth,
            &startup_params,
            &runtime.shutdown,
            startup_deadline,
        )?
    {
        runtime
            .metrics
            .auth_failures
            .fetch_add(1, Ordering::Relaxed);
        return Ok(());
    }

    // Release the pre-auth handshake slot and atomically acquire an authenticated session slot.
    drop(pre_auth_guard);
    let Some(_active_guard) = runtime.try_acquire_active() else {
        runtime
            .metrics
            .connections_rejected
            .fetch_add(1, Ordering::Relaxed);
        let _ = write_fatal(stream, "53300", "too many connections");
        let _ = stream.flush();
        return Ok(());
    };

    // 3. Startup completion.
    let secret_key = random_cancel_key();
    let cancel_flag = Arc::new(AtomicBool::new(false));
    if let Ok(mut map) = runtime.active_cancels.lock() {
        map.insert(pid, (secret_key, Arc::clone(&cancel_flag)));
    }
    struct CancelRegGuard {
        runtime: Arc<ServerRuntime>,
        pid: u32,
    }
    impl Drop for CancelRegGuard {
        fn drop(&mut self) {
            if let Ok(mut map) = self.runtime.active_cancels.lock() {
                map.remove(&self.pid);
            }
        }
    }
    let _cancel_guard = CancelRegGuard {
        runtime: Arc::clone(&runtime),
        pid,
    };

    let gucs = SessionGucs::from_startup(&startup_params);
    write_auth_ok(stream)?;
    write_param_status(stream, "server_version", "19.0 (RizzDB)")?;
    write_param_status(stream, "server_encoding", "UTF8")?;
    write_param_status(stream, "client_encoding", &gucs.cur.client_encoding)?;
    write_param_status(stream, "application_name", &gucs.cur.application_name)?;
    write_param_status(stream, "standard_conforming_strings", "on")?;
    write_param_status(stream, "DateStyle", &gucs.cur.date_style)?;
    write_param_status(stream, "IntervalStyle", &gucs.cur.interval_style)?;
    write_param_status(stream, "integer_datetimes", "on")?;
    write_param_status(stream, "TimeZone", &gucs.cur.time_zone)?;
    write_backend_key(stream, pid, secret_key)?;
    write_ready(stream, b'I')?;
    stream.flush()?;

    let disconnect_tcp = stream.try_clone_tcp();
    let mut state = SessionState {
        session: runtime.engine.session(),
        engine: Arc::clone(&runtime.engine),
        query_pool: runtime.query_pool.clone(),
        txn: None,
        txn_mode: TxnMode::None,
        savepoints: Vec::new(),
        gucs,
        statements: HashMap::new(),
        statements_bytes: 0,
        portals: HashMap::new(),
        row_scratch: Vec::with_capacity(256),
        skip_until_sync: false,
        txn_aborted: false,
        txn_snapshot_used: false,
        cancel_flag,
        shutdown: Arc::clone(&runtime.shutdown),
        statement_timeout: runtime.statement_timeout,
        frame_timeout,
        allow_maintenance: runtime.allow_maintenance,
        seq_state: Arc::new(std::sync::Mutex::new(
            rizzdb_query::SessionSeqState::default(),
        )),
        disconnect_tcp,
    };

    let mut last_activity = Instant::now();

    loop {
        if runtime.shutdown.load(Ordering::Acquire) {
            break;
        }
        let msg = match try_read_message(stream, &runtime.shutdown, MAX_MESSAGE_LEN, frame_timeout)
        {
            Ok(Some(m)) => {
                last_activity = Instant::now();
                m
            }
            Ok(None) => {
                let idle = last_activity.elapsed();
                if let Some(txn_timeout) = runtime.idle_in_transaction_timeout
                    && (state.in_transaction() || state.txn_aborted)
                    && idle >= txn_timeout
                {
                    state.txn = None;
                    state.txn_mode = TxnMode::None;
                    state.savepoints.clear();
                    state.txn_aborted = false;
                    state.portals.clear();
                    runtime
                        .metrics
                        .idle_txn_timeouts
                        .fetch_add(1, Ordering::Relaxed);
                    let _ = write_fatal(
                        stream,
                        "25P03",
                        "terminating connection due to idle-in-transaction timeout",
                    );
                    let _ = stream.flush();
                    break;
                }
                if let Some(conn_timeout) = runtime.connection_timeout
                    && idle >= conn_timeout
                {
                    state.txn = None;
                    state.txn_mode = TxnMode::None;
                    state.savepoints.clear();
                    state.portals.clear();
                    runtime
                        .metrics
                        .connection_timeouts
                        .fetch_add(1, Ordering::Relaxed);
                    let _ = write_fatal(
                        stream,
                        "57P01",
                        "terminating connection due to idle connection timeout",
                    );
                    let _ = stream.flush();
                    break;
                }
                continue;
            }
            Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                state.txn = None;
                state.txn_mode = TxnMode::None;
                state.savepoints.clear();
                state.portals.clear();
                runtime
                    .metrics
                    .connection_timeouts
                    .fetch_add(1, Ordering::Relaxed);
                let _ = write_fatal(
                    stream,
                    "57P01",
                    "terminating connection due to frame read timeout",
                );
                let _ = stream.flush();
                break;
            }
            Err(_) => break,
        };

        let (tag, body) = msg;
        if tag == b'X' {
            break;
        }

        // In Extended Query, after an error we discard messages until `Sync` ('S'), while still
        // honoring `Flush` ('H') so drivers waiting for `ErrorResponse` before sending `Sync`
        // never deadlock.
        if state.skip_until_sync {
            if tag == b'S' {
                state.skip_until_sync = false;
                state.cancel_flag.store(false, Ordering::Release);
                if !state.in_explicit_transaction() {
                    state.portals.clear();
                }
                write_ready(stream, state.ready_status())?;
                stream.flush()?;
            } else if tag == b'H' {
                stream.flush()?;
            }
            continue;
        }

        // Clear any stale cancel flag from an idle period or prior command, but keep an
        // in-flight CancelRequest armed across messages of an active implicit pipeline until Sync.
        if !state.in_implicit_transaction() {
            state.cancel_flag.store(false, Ordering::Release);
        }

        let panicked = match tag {
            b'Q' => {
                let sql = match body.iter().position(|&b| b == 0) {
                    Some(end) => String::from_utf8_lossy(&body[..end]).into_owned(),
                    None => String::from_utf8_lossy(&body).into_owned(),
                };
                match run_step(propagate_panics, || {
                    handle_simple_query(stream, &mut state, &runtime, &sql)
                }) {
                    Ok(res) => {
                        res?;
                        state.cancel_flag.store(false, Ordering::Release);
                        write_ready(stream, state.ready_status())?;
                        stream.flush()?;
                        false
                    }
                    Err(_) => true,
                }
            }
            b'P' => match run_step(propagate_panics, || handle_parse(&mut state, &body)) {
                Ok(Ok(())) => {
                    write_parse_complete(stream)?;
                    false
                }
                Ok(Err(err)) => {
                    let code = aborted_sqlstate(&state, &err);
                    state.mark_error();
                    state.skip_until_sync = true;
                    write_error(stream, code, &err.to_string())?;
                    stream.flush()?;
                    false
                }
                Err(_) => true,
            },
            b'B' => match run_step(propagate_panics, || handle_bind(&mut state, &body)) {
                Ok(Ok(())) => {
                    write_bind_complete(stream)?;
                    false
                }
                Ok(Err(err)) => {
                    let code = aborted_sqlstate(&state, &err);
                    state.mark_error();
                    state.skip_until_sync = true;
                    write_error(stream, code, &err.to_string())?;
                    stream.flush()?;
                    false
                }
                Err(_) => true,
            },
            b'D' => match run_step(propagate_panics, || {
                handle_describe(stream, &mut state, &body)
            }) {
                Ok(Ok(())) => false,
                Ok(Err(err)) => {
                    if matches!(
                        err,
                        Error::Io {
                            op: "pgwire_write",
                            ..
                        }
                    ) {
                        return Err(io::Error::new(io::ErrorKind::BrokenPipe, err.to_string()));
                    }
                    let code = aborted_sqlstate(&state, &err);
                    state.mark_error();
                    state.skip_until_sync = true;
                    write_error(stream, code, &err.to_string())?;
                    stream.flush()?;
                    false
                }
                Err(_) => true,
            },
            b'E' => match run_step(propagate_panics, || {
                handle_execute(stream, &mut state, &runtime, &body)
            }) {
                Ok(Ok(())) => false,
                Ok(Err(err)) => {
                    if matches!(
                        err,
                        Error::Io {
                            op: "pgwire_write",
                            ..
                        }
                    ) {
                        return Err(io::Error::new(io::ErrorKind::BrokenPipe, err.to_string()));
                    }
                    if matches!(
                        err,
                        Error::Io {
                            op: "copy_read" | "copy_desync",
                            ..
                        }
                    ) {
                        let code = aborted_sqlstate(&state, &err);
                        let _ = write_fatal(stream, code, &err.to_string());
                        let _ = stream.flush();
                        return Err(io::Error::new(io::ErrorKind::BrokenPipe, err.to_string()));
                    }
                    let code = aborted_sqlstate(&state, &err);
                    state.mark_error();
                    state.skip_until_sync = true;
                    write_error(stream, code, &err.to_string())?;
                    stream.flush()?;
                    false
                }
                Err(_) => true,
            },
            b'C' => match run_step(propagate_panics, || handle_close(&mut state, &body)) {
                Ok(Ok(())) => {
                    write_close_complete(stream)?;
                    false
                }
                Ok(Err(err)) => {
                    let code = aborted_sqlstate(&state, &err);
                    state.mark_error();
                    state.skip_until_sync = true;
                    write_error(stream, code, &err.to_string())?;
                    stream.flush()?;
                    false
                }
                Err(_) => true,
            },
            b'H' => {
                stream.flush()?;
                false
            }
            b'S' => match run_step(propagate_panics, || state.finish_implicit_txn()) {
                Ok(Ok(())) => {
                    state.cancel_flag.store(false, Ordering::Release);
                    write_ready(stream, state.ready_status())?;
                    stream.flush()?;
                    false
                }
                Ok(Err(err)) => {
                    let code = aborted_sqlstate(&state, &err);
                    state.cancel_flag.store(false, Ordering::Release);
                    write_error(stream, code, &err.to_string())?;
                    write_ready(stream, state.ready_status())?;
                    stream.flush()?;
                    false
                }
                Err(_) => true,
            },
            other => {
                state.mark_error();
                state.cancel_flag.store(false, Ordering::Release);
                write_error(
                    stream,
                    "0A000",
                    &format!("unsupported PostgreSQL wire message '{}'", other as char),
                )?;
                write_ready(stream, state.ready_status())?;
                stream.flush()?;
                false
            }
        };
        if panicked {
            state.mark_error();
            write_error(stream, "XX000", "internal error during statement execution")?;
            if tag == b'Q' || tag == b'S' {
                state.cancel_flag.store(false, Ordering::Release);
                write_ready(stream, state.ready_status())?;
                stream.flush()?;
            } else {
                state.skip_until_sync = true;
                stream.flush()?;
            }
        }
    }

    // Dropping `state` drops any active `OwnedTxn` (releasing its pin) and any `MemoryReservation`.
    Ok(())
}

// Network auth deadline sits outside the deterministic engine core (ADR-0011).
#[allow(clippy::disallowed_methods)]
fn read_auth_message(
    stream: &mut ClientStream,
    shutdown: &AtomicBool,
    deadline: Option<Instant>,
) -> io::Result<Option<(u8, Vec<u8>)>> {
    loop {
        if shutdown.load(Ordering::Acquire) {
            return Ok(None);
        }
        let remaining = if let Some(d) = deadline {
            let now = Instant::now();
            if now >= d {
                return Ok(None);
            }
            d.saturating_duration_since(now)
        } else {
            DEFAULT_FRAME_AND_WRITE_TIMEOUT
        };
        match try_read_message(stream, shutdown, MAX_STARTUP_MESSAGE_LEN, remaining) {
            Ok(None) => continue,
            Ok(Some(msg)) => return Ok(Some(msg)),
            Err(_) => return Ok(None),
        }
    }
}

fn fail_auth(stream: &mut ClientStream, client_user: &str) -> io::Result<bool> {
    write_fatal(
        stream,
        "28P01",
        &format!("password authentication failed for user \"{client_user}\""),
    )?;
    stream.flush()?;
    Ok(false)
}

fn authenticate(
    stream: &mut ClientStream,
    auth: &AuthConfig,
    startup_params: &[(String, String)],
    shutdown: &AtomicBool,
    deadline: Option<Instant>,
) -> io::Result<bool> {
    let client_user = startup_params
        .iter()
        .find(|(k, _)| k == "user")
        .map(|(_, v)| v.as_str())
        .unwrap_or("");
    let user_ok = auth
        .user
        .as_deref()
        .is_none_or(|expected| constant_time_eq(client_user.as_bytes(), expected.as_bytes()));

    match auth.method {
        AuthMethod::ScramSha256 => {
            write_auth_sasl(stream, &["SCRAM-SHA-256"])?;
            stream.flush()?;

            let Some((tag, body)) = read_auth_message(stream, shutdown, deadline)? else {
                return Ok(false);
            };
            if tag != b'p' {
                write_fatal(stream, "08P01", "expected SASL initial response")?;
                stream.flush()?;
                return Ok(false);
            }
            let Some(challenge) = ScramChallenge::from_initial_response(&body) else {
                return fail_auth(stream, client_user);
            };
            write_auth_sasl_continue(stream, challenge.server_first_message().as_bytes())?;
            stream.flush()?;

            let Some((tag, body)) = read_auth_message(stream, shutdown, deadline)? else {
                return Ok(false);
            };
            if tag != b'p' {
                write_fatal(stream, "08P01", "expected SASL response")?;
                stream.flush()?;
                return Ok(false);
            }
            let Some(server_final) = challenge.verify_client_final(&body, &auth.password, user_ok)
            else {
                return fail_auth(stream, client_user);
            };
            write_auth_sasl_final(stream, server_final.as_bytes())?;
            Ok(true)
        }
        AuthMethod::Cleartext => {
            write_auth_cleartext(stream)?;
            stream.flush()?;

            let Some((tag, body)) = read_auth_message(stream, shutdown, deadline)? else {
                return Ok(false);
            };
            if tag != b'p' {
                write_fatal(stream, "08P01", "expected password message")?;
                stream.flush()?;
                return Ok(false);
            }
            let end = body.iter().position(|&b| b == 0).unwrap_or(body.len());
            let pw = &body[..end];
            let pw_ok = constant_time_eq(pw, auth.password.as_bytes());
            if user_ok & pw_ok {
                return Ok(true);
            }
            fail_auth(stream, client_user)
        }
    }
}

/// Strips leading ASCII whitespace, `-- ...` line comments, and `/* ... */` (including nested)
/// block comments from `sql` so control-command detection handles commented statements cleanly.
fn strip_leading_sql_comments(mut sql: &str) -> &str {
    loop {
        sql = sql.trim_start();
        if let Some(rest) = sql.strip_prefix("--") {
            match rest.find('\n') {
                Some(idx) => sql = &rest[idx + 1..],
                None => return "",
            }
        } else if let Some(rest) = sql.strip_prefix("/*") {
            let bytes = rest.as_bytes();
            let mut i = 0;
            let mut depth = 1usize;
            while i < bytes.len() && depth > 0 {
                if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if depth > 0 {
                return sql;
            }
            sql = &rest[i..];
        } else {
            return sql;
        }
    }
}

/// Maximum byte length of non-COPY pgwire control commands (`BEGIN`, `SET`, `SHOW`, `SAVEPOINT`,
/// etc.) accepted by [`parse_control_command`].
const MAX_CONTROL_CMD_BYTES: usize = 16 * 1024;
/// Maximum byte length of a `COPY ...` control command header accepted by [`parse_control_command`].
const MAX_COPY_CONTROL_CMD_BYTES: usize = 256 * 1024;

/// Strips `--` line comments and nested `/* ... */` block comments outside quotes from a short
/// matched control command so embedded comments (e.g. `BEGIN -- note`) still parse cleanly.
fn strip_control_comments(sql: &str) -> String {
    let bytes = sql.as_bytes();
    let mut out = String::with_capacity(sql.len());
    let mut i = 0;
    let mut in_str = false;
    let mut in_ident = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            let ch = sql[i..].chars().next().expect("valid utf8");
            out.push(ch);
            i += ch.len_utf8();
            if b == b'\'' {
                if bytes.get(i) == Some(&b'\'') {
                    out.push('\'');
                    i += 1;
                } else {
                    in_str = false;
                }
            }
            continue;
        }
        if in_ident {
            let ch = sql[i..].chars().next().expect("valid utf8");
            out.push(ch);
            i += ch.len_utf8();
            if b == b'"' {
                if bytes.get(i) == Some(&b'"') {
                    out.push('"');
                    i += 1;
                } else {
                    in_ident = false;
                }
            }
            continue;
        }
        if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let mut depth = 1usize;
            i += 2;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            out.push(' ');
            continue;
        }
        if b == b'\'' {
            in_str = true;
            out.push('\'');
            i += 1;
        } else if b == b'"' {
            in_ident = true;
            out.push('"');
            i += 1;
        } else {
            let ch = sql[i..].chars().next().expect("valid utf8");
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn parse_control_command(stmt: &str) -> Result<Option<ControlCommand>> {
    let trimmed = strip_leading_sql_comments(stmt)
        .trim()
        .trim_end_matches(';')
        .trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    // Peek only the first ASCII whitespace-delimited keyword before allocating so multi-megabyte
    // DML/SELECT statements never trigger `.to_ascii_uppercase()` or `.split_whitespace().collect()`.
    let first_raw = trimmed.split_whitespace().next().unwrap_or("");
    let is_copy = first_raw.eq_ignore_ascii_case("COPY");
    let is_control = is_copy
        || first_raw.eq_ignore_ascii_case("BEGIN")
        || first_raw.eq_ignore_ascii_case("START")
        || first_raw.eq_ignore_ascii_case("COMMIT")
        || first_raw.eq_ignore_ascii_case("END")
        || first_raw.eq_ignore_ascii_case("ROLLBACK")
        || first_raw.eq_ignore_ascii_case("ABORT")
        || first_raw.eq_ignore_ascii_case("SAVEPOINT")
        || first_raw.eq_ignore_ascii_case("RELEASE")
        || first_raw.eq_ignore_ascii_case("LISTEN")
        || first_raw.eq_ignore_ascii_case("UNLISTEN")
        || first_raw.eq_ignore_ascii_case("NOTIFY")
        || first_raw.eq_ignore_ascii_case("SET")
        || first_raw.eq_ignore_ascii_case("RESET")
        || first_raw.eq_ignore_ascii_case("SHOW")
        || first_raw.eq_ignore_ascii_case("DEALLOCATE")
        || first_raw.eq_ignore_ascii_case("DISCARD")
        || first_raw.eq_ignore_ascii_case("CLOSE")
        || first_raw.eq_ignore_ascii_case("BACKUP")
        || first_raw.eq_ignore_ascii_case("VERIFY");
    if !is_control {
        return Ok(None);
    }
    let max_len = if is_copy {
        MAX_COPY_CONTROL_CMD_BYTES
    } else {
        MAX_CONTROL_CMD_BYTES
    };
    if trimmed.len() > max_len {
        return Err(Error::InvalidQuery {
            message: format!("control command exceeds maximum length ({max_len} bytes)"),
        });
    }
    let clean_owned = strip_control_comments(trimmed);
    let clean = clean_owned.trim().trim_end_matches(';').trim();
    let upper = clean.to_ascii_uppercase();
    let words: Vec<&str> = upper.split_whitespace().collect();
    let first = words.first().copied().unwrap_or("");
    match first {
        "BEGIN" | "START" => parse_begin_command(&words).map(Some),
        "COMMIT" | "END" => parse_commit_command(&words).map(Some),
        "ROLLBACK" | "ABORT" => parse_rollback_command(&words, clean).map(Some),
        "SAVEPOINT" => parse_savepoint_command(clean).map(Some),
        "RELEASE" => parse_release_command(clean).map(Some),
        "LISTEN" | "UNLISTEN" | "NOTIFY" => Err(Error::Unsupported {
            message: "LISTEN/UNLISTEN/NOTIFY is not supported in RizzDB".to_owned(),
        }),
        "SET" => parse_set_command(&words, clean).map(Some),
        "RESET" => parse_reset_command(&words, clean).map(Some),
        "SHOW" => parse_show_command(&words, clean).map(Some),
        "DEALLOCATE" => {
            let rest = clean
                .split_whitespace()
                .nth(1)
                .map(|w| {
                    if w.eq_ignore_ascii_case("PREPARE") {
                        clean.split_whitespace().nth(2).unwrap_or("ALL")
                    } else {
                        w
                    }
                })
                .unwrap_or("ALL");
            if rest.eq_ignore_ascii_case("ALL") {
                Ok(Some(ControlCommand::Deallocate(None)))
            } else {
                Ok(Some(ControlCommand::Deallocate(Some(
                    rest.trim_matches('"').to_owned(),
                ))))
            }
        }
        "DISCARD" => parse_discard_command(&words).map(Some),
        "CLOSE" => parse_close_command(&words, clean).map(Some),
        "COPY" => crate::copy::parse_copy_command(clean)
            .map(ControlCommand::Copy)
            .map(Some),
        "BACKUP" => {
            let dest = parse_backup_dest(clean)?;
            Ok(Some(ControlCommand::Backup(dest)))
        }
        "VERIFY" => match words.as_slice() {
            ["VERIFY"] | ["VERIFY", "DATABASE"] => Ok(Some(ControlCommand::Verify)),
            _ => Err(Error::InvalidQuery {
                message: "syntax: VERIFY [DATABASE]".to_owned(),
            }),
        },
        _ => Ok(None),
    }
}

fn parse_begin_command(words: &[&str]) -> Result<ControlCommand> {
    let mut idx = 1;
    if words[0] == "START" {
        if words.get(idx).copied() != Some("TRANSACTION") {
            return Err(Error::Unsupported {
                message: "expected START TRANSACTION".to_owned(),
            });
        }
        idx += 1;
    } else if matches!(words.get(idx).copied(), Some("WORK" | "TRANSACTION")) {
        idx += 1;
    }
    while idx < words.len() {
        let tok = words[idx].trim_end_matches(',');
        if tok.is_empty() {
            idx += 1;
            continue;
        }
        if tok == "READ" {
            let next = words
                .get(idx + 1)
                .copied()
                .unwrap_or("")
                .trim_end_matches(',');
            if next == "WRITE" {
                idx += 2;
                continue;
            }
            return Err(Error::Unsupported {
                message: "READ ONLY transactions are not supported (RizzDB executes Snapshot Isolation read-write transactions)".to_owned(),
            });
        }
        if tok == "ISOLATION" {
            let level = words.get(idx + 1).copied().unwrap_or("");
            let a = words
                .get(idx + 2)
                .copied()
                .unwrap_or("")
                .trim_end_matches(',');
            let b = words
                .get(idx + 3)
                .copied()
                .unwrap_or("")
                .trim_end_matches(',');
            if level == "LEVEL" && a == "REPEATABLE" && b == "READ" {
                idx += 4;
                continue;
            }
            return Err(Error::Unsupported {
                message: "unsupported transaction isolation level (only REPEATABLE READ / Snapshot Isolation is supported)".to_owned(),
            });
        }
        return Err(Error::Unsupported {
            message: format!("unsupported BEGIN/START TRANSACTION option {tok:?}"),
        });
    }
    Ok(ControlCommand::Begin)
}

fn parse_commit_command(words: &[&str]) -> Result<ControlCommand> {
    match words.get(1..) {
        Some([]) | Some(["WORK"]) | Some(["TRANSACTION"]) => Ok(ControlCommand::Commit),
        _ => Err(Error::Unsupported {
            message: format!("unsupported COMMIT/END clause: {}", words.join(" ")),
        }),
    }
}

fn parse_savepoint_ident(raw: &str, ctx: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(Error::InvalidQuery {
            message: format!("expected savepoint name in {ctx}"),
        });
    }
    if let Some(rest) = trimmed.strip_prefix('"') {
        let mut unescaped = String::with_capacity(rest.len());
        let mut chars = rest.chars().peekable();
        let mut closed = false;
        while let Some(ch) = chars.next() {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    unescaped.push('"');
                } else {
                    closed = true;
                    break;
                }
            } else {
                unescaped.push(ch);
            }
        }
        if !closed {
            return Err(Error::InvalidQuery {
                message: format!("unterminated quoted savepoint name in {ctx}"),
            });
        }
        if chars.peek().is_some() {
            return Err(Error::InvalidQuery {
                message: format!("unexpected trailing tokens in {ctx}: {trimmed:?}"),
            });
        }
        if unescaped.is_empty() {
            return Err(Error::InvalidQuery {
                message: format!("savepoint name cannot be empty in {ctx}"),
            });
        }
        return Ok(unescaped);
    }
    let bytes = trimmed.as_bytes();
    let valid_unquoted = bytes
        .first()
        .is_some_and(|&b| b.is_ascii_alphabetic() || b == b'_')
        && bytes[1..]
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'_' || b == b'$');
    if !valid_unquoted {
        return Err(Error::InvalidQuery {
            message: format!("invalid savepoint name in {ctx}: {trimmed:?}"),
        });
    }
    Ok(trimmed.to_ascii_lowercase())
}

fn parse_savepoint_command(raw: &str) -> Result<ControlCommand> {
    let rest = strip_leading_keyword(raw, "SAVEPOINT").ok_or_else(|| Error::InvalidQuery {
        message: format!("invalid SAVEPOINT statement: {raw}"),
    })?;
    Ok(ControlCommand::Savepoint(parse_savepoint_ident(
        rest,
        "SAVEPOINT",
    )?))
}

fn parse_release_command(raw: &str) -> Result<ControlCommand> {
    let mut rest = strip_leading_keyword(raw, "RELEASE").ok_or_else(|| Error::InvalidQuery {
        message: format!("invalid RELEASE statement: {raw}"),
    })?;
    if let Some(after) = strip_leading_keyword(rest, "SAVEPOINT") {
        rest = after;
    }
    Ok(ControlCommand::ReleaseSavepoint(parse_savepoint_ident(
        rest,
        "RELEASE SAVEPOINT",
    )?))
}

fn parse_rollback_command(words: &[&str], raw: &str) -> Result<ControlCommand> {
    match words.get(1..) {
        Some([]) | Some(["WORK"]) | Some(["TRANSACTION"]) => Ok(ControlCommand::Rollback),
        Some(["TO", ..]) | Some(["WORK" | "TRANSACTION", "TO", ..]) if words[0] == "ROLLBACK" => {
            let mut rest = strip_leading_keyword(raw, "ROLLBACK").unwrap_or("");
            if let Some(after) = strip_leading_keyword(rest, "WORK")
                .or_else(|| strip_leading_keyword(rest, "TRANSACTION"))
            {
                rest = after;
            }
            let mut rest =
                strip_leading_keyword(rest, "TO").ok_or_else(|| Error::InvalidQuery {
                    message: format!("invalid ROLLBACK TO SAVEPOINT statement: {raw}"),
                })?;
            if let Some(after) = strip_leading_keyword(rest, "SAVEPOINT") {
                rest = after;
            }
            Ok(ControlCommand::RollbackToSavepoint(parse_savepoint_ident(
                rest,
                "ROLLBACK TO SAVEPOINT",
            )?))
        }
        _ => Err(Error::Unsupported {
            message: format!("unsupported ROLLBACK/ABORT clause: {}", words.join(" ")),
        }),
    }
}

fn strip_leading_keyword<'a>(s: &'a str, kw: &str) -> Option<&'a str> {
    let trimmed = s.trim_start();
    if !trimmed
        .get(..kw.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(kw))
    {
        return None;
    }
    let rest = &trimmed[kw.len()..];
    if rest.is_empty() || rest.as_bytes()[0].is_ascii_whitespace() || rest.as_bytes()[0] == b'"' {
        Some(rest.trim_start())
    } else {
        None
    }
}

fn unquote_guc_value(raw: &str) -> Option<String> {
    let v = raw.trim();
    if v.is_empty() || v.eq_ignore_ascii_case("DEFAULT") {
        return None;
    }
    if v.len() >= 2 && v.starts_with('\'') && v.ends_with('\'') {
        Some(v[1..v.len() - 1].replace("''", "'"))
    } else if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
        Some(v[1..v.len() - 1].replace("\"\"", "\""))
    } else {
        Some(v.to_owned())
    }
}

fn parse_set_command(words: &[&str], raw: &str) -> Result<ControlCommand> {
    let target = words.get(1).copied().unwrap_or("");
    // Reject transaction-level / session-characteristics SETs that alter isolation or read-only mode.
    if matches!(target, "TRANSACTION" | "LOCAL")
        || (target == "SESSION" && words.get(2).copied() == Some("CHARACTERISTICS"))
    {
        return Err(Error::Unsupported {
            message: format!("unsupported SET statement: {raw}"),
        });
    }
    let mut rest = strip_leading_keyword(raw, "SET").unwrap_or("");
    if let Some(after_session) = strip_leading_keyword(rest, "SESSION") {
        rest = after_session;
    }

    let (param, val_raw) = if let Some(after_tz) =
        strip_leading_keyword(rest, "TIME").and_then(|s| strip_leading_keyword(s, "ZONE"))
    {
        let after_op = after_tz
            .strip_prefix('=')
            .or_else(|| strip_leading_keyword(after_tz, "TO"))
            .unwrap_or(after_tz);
        ("timezone".to_owned(), after_op.trim())
    } else if let Some(after_names) = strip_leading_keyword(rest, "NAMES") {
        ("client_encoding".to_owned(), after_names.trim())
    } else {
        let eq_pos = rest.find('=');
        let ws_pos = rest.find(char::is_whitespace);
        let (p_raw, tail) = match (eq_pos, ws_pos) {
            (Some(e), Some(w)) if e < w => (&rest[..e], rest[e + 1..].trim()),
            (Some(e), None) => (&rest[..e], rest[e + 1..].trim()),
            (_, Some(w)) => {
                let p = &rest[..w];
                let after_p = rest[w..].trim_start();
                let tail = if let Some(s) = after_p.strip_prefix('=') {
                    s.trim()
                } else if let Some(s) = strip_leading_keyword(after_p, "TO") {
                    s.trim()
                } else {
                    return Err(Error::InvalidQuery {
                        message: format!("expected '=' or 'TO' in SET statement: {raw}"),
                    });
                };
                (p, tail)
            }
            (None, None) => {
                return Err(Error::InvalidQuery {
                    message: format!("incomplete SET statement: {raw}"),
                });
            }
        };
        (p_raw.trim().trim_matches('"').to_owned(), tail)
    };

    let value = unquote_guc_value(val_raw);
    // Validate parameter and value eagerly so unsupported SET fails cleanly at Parse or Simple Query.
    let mut probe = SessionGucs::default();
    probe.set_param(&param, value.as_deref())?;
    Ok(ControlCommand::Set { param, value })
}

fn parse_reset_command(words: &[&str], raw: &str) -> Result<ControlCommand> {
    match words.get(1..) {
        Some(["ALL"]) => Ok(ControlCommand::Reset(None)),
        Some(["TIME", "ZONE"]) => Ok(ControlCommand::Reset(Some("timezone".to_owned()))),
        Some([param]) => {
            let name = raw
                .split_whitespace()
                .nth(1)
                .unwrap_or(param)
                .trim_matches('"')
                .to_owned();
            let mut probe = SessionGucs::default();
            probe.set_param(&name, None)?;
            Ok(ControlCommand::Reset(Some(name)))
        }
        _ => Err(Error::InvalidQuery {
            message: format!("invalid RESET statement: {raw}"),
        }),
    }
}

fn parse_show_command(words: &[&str], raw: &str) -> Result<ControlCommand> {
    match words.get(1..) {
        Some(["ALL"]) => Ok(ControlCommand::ShowAll),
        Some(["TIME", "ZONE"]) => Ok(ControlCommand::Show("TimeZone".to_owned())),
        Some(["TRANSACTION", "ISOLATION", "LEVEL"]) => {
            Ok(ControlCommand::Show("transaction_isolation".to_owned()))
        }
        Some([_]) => {
            let what = raw
                .split_whitespace()
                .nth(1)
                .unwrap_or("server_version")
                .trim_matches('"')
                .trim_end_matches(';');
            Ok(ControlCommand::Show(what.to_owned()))
        }
        _ => Err(Error::InvalidQuery {
            message: format!("invalid SHOW statement: {raw}"),
        }),
    }
}

fn parse_discard_command(words: &[&str]) -> Result<ControlCommand> {
    match words.get(1..) {
        Some(["ALL"]) => Ok(ControlCommand::Discard(DiscardKind::All)),
        Some(["PLANS"]) => Ok(ControlCommand::Discard(DiscardKind::Plans)),
        Some(["SEQUENCES"]) => Ok(ControlCommand::Discard(DiscardKind::Sequences)),
        Some(["TEMP" | "TEMPORARY"]) => Ok(ControlCommand::Discard(DiscardKind::Temp)),
        _ => Err(Error::InvalidQuery {
            message: format!("invalid DISCARD statement: {}", words.join(" ")),
        }),
    }
}

fn parse_close_command(words: &[&str], raw: &str) -> Result<ControlCommand> {
    match words.get(1..) {
        Some(["ALL"]) => Ok(ControlCommand::CloseAll),
        _ => Err(Error::Unsupported {
            message: format!("SQL cursors are not supported: {raw}"),
        }),
    }
}

/// Parses `BACKUP [DATABASE] TO '<path>'`.
fn parse_backup_dest(stmt: &str) -> Result<String> {
    let upper = stmt.to_ascii_uppercase();
    let rest = upper
        .strip_prefix("BACKUP")
        .ok_or_else(|| Error::InvalidQuery {
            message: "expected BACKUP".to_owned(),
        })?;
    let trimmed_offset = stmt.len() - rest.trim_start().len();
    let mut tail = &stmt[trimmed_offset..];
    if tail
        .get(..8)
        .is_some_and(|w| w.eq_ignore_ascii_case("DATABASE"))
        && tail
            .as_bytes()
            .get(8)
            .is_some_and(|b| b.is_ascii_whitespace())
    {
        tail = tail[8..].trim_start();
    }
    if !(tail.get(..2).is_some_and(|w| w.eq_ignore_ascii_case("TO"))
        && tail
            .as_bytes()
            .get(2)
            .is_some_and(|b| b.is_ascii_whitespace()))
    {
        return Err(Error::InvalidQuery {
            message: "syntax: BACKUP [DATABASE] TO '<directory>'".to_owned(),
        });
    }
    let path_tok = tail[2..].trim();
    if path_tok.len() >= 2 && path_tok.starts_with('\'') && path_tok.ends_with('\'') {
        let inner = path_tok[1..path_tok.len() - 1].replace("''", "'");
        if inner.is_empty() {
            return Err(Error::InvalidQuery {
                message: "BACKUP destination path cannot be empty".to_owned(),
            });
        }
        Ok(inner)
    } else {
        Err(Error::InvalidQuery {
            message: "BACKUP destination must be a single-quoted path literal".to_owned(),
        })
    }
}

/// Resolves and validates a `pgwire` `BACKUP TO '<dest>'` path against the configured
/// `backup_root`, blocking `..` traversal and symlinks escaping `backup_root`.
#[allow(clippy::disallowed_methods)] // filesystem canonicalization sits at server boundary (ADR-0011)
fn resolve_backup_dest(backup_root: Option<&Path>, dest: &str) -> Result<PathBuf> {
    let Some(root) = backup_root else {
        return Err(Error::Unsupported {
            message: "BACKUP over pgwire is disabled (configure ServerConfig::backup_root or --backup-root to enable)".to_owned(),
        });
    };
    if dest.contains('\0') {
        return Err(Error::InvalidValue {
            message: "BACKUP destination contains NUL byte".to_owned(),
        });
    }
    let raw = Path::new(dest);
    if raw.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(Error::InvalidValue {
            message: "BACKUP destination must not contain '..' components".to_owned(),
        });
    }
    let canon_root = std::fs::canonicalize(root).map_err(|e| crate::io_err("backup_root", e))?;
    let candidate = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        canon_root.join(raw)
    };
    // Canonicalize the deepest existing ancestor to ensure no symlink escapes `canon_root`.
    let mut existing = candidate.as_path();
    let mut suffix_parts = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            return Err(Error::InvalidValue {
                message: "BACKUP destination escapes configured backup_root".to_owned(),
            });
        };
        suffix_parts.push(name.to_os_string());
        let Some(parent) = existing.parent() else {
            return Err(Error::InvalidValue {
                message: "BACKUP destination escapes configured backup_root".to_owned(),
            });
        };
        existing = parent;
    }
    let mut resolved =
        std::fs::canonicalize(existing).map_err(|e| crate::io_err("backup_dest", e))?;
    if !resolved.starts_with(&canon_root) {
        return Err(Error::InvalidValue {
            message: "BACKUP destination escapes configured backup_root".to_owned(),
        });
    }
    for part in suffix_parts.into_iter().rev() {
        resolved.push(part);
    }
    Ok(resolved)
}

fn check_not_aborted(state: &SessionState, is_rollback_or_commit: bool) -> Result<()> {
    if state.txn_aborted && !is_rollback_or_commit {
        return Err(Error::InvalidQuery {
            message:
                "current transaction is aborted, commands ignored until end of transaction block"
                    .to_owned(),
        });
    }
    Ok(())
}

fn aborted_sqlstate(state: &SessionState, err: &Error) -> &'static str {
    let msg = err.to_string();
    if state.txn_aborted && msg.contains("current transaction is aborted") {
        "25P02"
    } else if msg.contains("cannot run inside a transaction block")
        || msg.contains("cannot run inside an implicit transaction")
    {
        "25001"
    } else if msg.contains("unrecognized configuration parameter") {
        "42704"
    } else if msg.contains("there is no unique or exclusion constraint") {
        "42P10"
    } else {
        sqlstate(err)
    }
}

fn handle_simple_query(
    stream: &mut ClientStream,
    state: &mut SessionState,
    runtime: &ServerRuntime,
    sql: &str,
) -> io::Result<()> {
    let stmts = match split_statements(sql) {
        Ok(stmts) => stmts,
        Err(err) => {
            let code = aborted_sqlstate(state, &err);
            state.mark_error();
            write_error(stream, code, &err.to_string())?;
            return Ok(());
        }
    };
    if stmts.is_empty() {
        if state.in_implicit_transaction()
            && let Err(err) = state.finish_implicit_txn()
        {
            let code = aborted_sqlstate(state, &err);
            write_error(stream, code, &err.to_string())?;
            return Ok(());
        }
        write_empty_query(stream)?;
        return Ok(());
    }
    let is_multi = stmts.len() > 1;
    let mut failed = false;
    for stmt in stmts {
        runtime
            .metrics
            .queries_total
            .fetch_add(1, Ordering::Relaxed);
        let step_res = if state.cancel_flag.load(Ordering::Acquire) {
            Err(Error::QueryCancelled {
                reason: "canceling statement due to user request".to_owned(),
            })
        } else {
            execute_simple_statement(stream, state, runtime, stmt, is_multi)
        };
        if let Err(err) = step_res {
            if matches!(
                err,
                Error::Io {
                    op: "pgwire_write" | "copy_read" | "copy_desync",
                    ..
                }
            ) {
                if !matches!(
                    err,
                    Error::Io {
                        op: "pgwire_write",
                        ..
                    }
                ) {
                    let code = aborted_sqlstate(state, &err);
                    let _ = write_fatal(stream, code, &err.to_string());
                    let _ = stream.flush();
                }
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, err.to_string()));
            }
            let code = aborted_sqlstate(state, &err);
            state.mark_error();
            write_error(stream, code, &err.to_string())?;
            failed = true;
            break;
        }
    }
    if !failed
        && state.in_implicit_transaction()
        && let Err(err) = state.finish_implicit_txn()
    {
        let code = aborted_sqlstate(state, &err);
        write_error(stream, code, &err.to_string())?;
    }
    Ok(())
}

fn execute_control(
    state: &mut SessionState,
    runtime: &ServerRuntime,
    cmd: &ControlCommand,
    result_formats: &[i16],
    in_multi_simple: bool,
) -> Result<PortalResult> {
    check_not_aborted(state, cmd.is_txn_end())?;

    match cmd {
        ControlCommand::Begin => match state.txn_mode {
            TxnMode::Explicit => Ok(PortalResult::NoticeAndCommand {
                code: "25001",
                notice: "there is already a transaction in progress",
                tag: "BEGIN".to_owned(),
            }),
            TxnMode::Implicit => {
                // Promote an active implicit transaction to an explicit transaction block
                // without warning, matching PostgreSQL's TBLOCK_IMPLICIT_INPROGRESS transition.
                state.txn_mode = TxnMode::Explicit;
                state.savepoints.clear();
                Ok(PortalResult::command("BEGIN"))
            }
            TxnMode::None => {
                state.txn = Some(state.session.begin()?);
                state.txn_mode = TxnMode::Explicit;
                state.txn_snapshot_used = false;
                state.savepoints.clear();
                Ok(PortalResult::command("BEGIN"))
            }
        },
        ControlCommand::Commit => {
            state.portals.clear();
            state.savepoints.clear();
            if state.txn_aborted {
                state.txn = None;
                state.txn_mode = TxnMode::None;
                state.txn_aborted = false;
                state.txn_snapshot_used = false;
                return Ok(PortalResult::command("ROLLBACK"));
            }
            let tx = state.txn.take();
            state.txn_mode = TxnMode::None;
            state.txn_snapshot_used = false;
            if let Some(tx) = tx {
                tx.commit()?;
            }
            Ok(PortalResult::command("COMMIT"))
        }
        ControlCommand::Rollback => {
            state.portals.clear();
            state.savepoints.clear();
            state.txn = None;
            state.txn_mode = TxnMode::None;
            state.txn_aborted = false;
            state.txn_snapshot_used = false;
            Ok(PortalResult::command("ROLLBACK"))
        }
        ControlCommand::Savepoint(name) => {
            if !state.in_explicit_transaction() {
                return Err(Error::NoActiveTransaction);
            }
            if name.len() > MAX_SAVEPOINT_NAME_BYTES {
                return Err(Error::InvalidQuery {
                    message: format!(
                        "savepoint name exceeds maximum length ({MAX_SAVEPOINT_NAME_BYTES} bytes)"
                    ),
                });
            }
            if state.savepoints.len() >= MAX_SAVEPOINTS_PER_TXN {
                return Err(Error::InvalidQuery {
                    message: format!(
                        "too many active savepoints in transaction (limit {MAX_SAVEPOINTS_PER_TXN})"
                    ),
                });
            }
            let Some(tx) = state.txn.as_mut() else {
                return Err(Error::NoActiveTransaction);
            };
            let sp = tx.savepoint();
            state.savepoints.push((name.clone(), sp));
            Ok(PortalResult::command("SAVEPOINT"))
        }
        ControlCommand::ReleaseSavepoint(name) => {
            if !state.in_explicit_transaction() {
                return Err(Error::NoActiveTransaction);
            }
            let Some(idx) = state.savepoints.iter().rposition(|(n, _)| n == name) else {
                return Err(Error::InvalidSavepoint { name: name.clone() });
            };
            let (_, sp) = state.savepoints.drain(idx..).next().expect("idx < len");
            if let Some(tx) = state.txn.as_mut() {
                tx.release_savepoint(sp);
            }
            Ok(PortalResult::command("RELEASE"))
        }
        ControlCommand::RollbackToSavepoint(name) => {
            if !state.in_explicit_transaction() && !state.txn_aborted {
                return Err(Error::NoActiveTransaction);
            }
            let Some(idx) = state.savepoints.iter().rposition(|(n, _)| n == name) else {
                return Err(Error::InvalidSavepoint { name: name.clone() });
            };
            state.savepoints.truncate(idx + 1);
            let (saved_name, sp) = state.savepoints.pop().expect("idx < len");
            let tx = state
                .txn
                .as_mut()
                .expect("txn kept alive while savepoints exist");
            tx.rollback_to(sp);
            state.savepoints.push((saved_name, tx.savepoint()));
            state.txn_aborted = false;
            state.portals.clear();
            Ok(PortalResult::command("ROLLBACK"))
        }
        ControlCommand::Set { param, value } => {
            let status = state.gucs.set_param(param, value.as_deref())?;
            Ok(PortalResult::Command {
                tag: "SET".to_owned(),
                param_statuses: status.into_iter().collect(),
            })
        }
        ControlCommand::Reset(param) => {
            let param_statuses = match param {
                None => state.gucs.reset_all(),
                Some(name) => state.gucs.set_param(name, None)?.into_iter().collect(),
            };
            Ok(PortalResult::Command {
                tag: "RESET".to_owned(),
                param_statuses,
            })
        }
        ControlCommand::Show(what) => {
            let val = state.gucs.show_param(what, state.statement_timeout)?;
            let cols = vec![(what.to_ascii_lowercase(), DataType::Text)];
            let fmts = resolve_result_formats(&cols, result_formats);
            let rs = ResultSet::from_rows(cols, vec![vec![Value::text(&val)]]);
            Ok(PortalResult::Rows {
                rs,
                formats: fmts,
                cursor: 0,
                tag: "SHOW".to_owned(),
                mem: None,
            })
        }
        ControlCommand::ShowAll => {
            let cols = vec![
                ("name".to_owned(), DataType::Text),
                ("setting".to_owned(), DataType::Text),
                ("description".to_owned(), DataType::Text),
            ];
            let fmts = resolve_result_formats(&cols, result_formats);
            let rows = state
                .gucs
                .show_all(state.statement_timeout)
                .into_iter()
                .map(|(k, v, desc)| vec![Value::text(k), Value::text(&v), Value::text(desc)])
                .collect();
            let rs = ResultSet::from_rows(cols, rows);
            Ok(PortalResult::Rows {
                rs,
                formats: fmts,
                cursor: 0,
                tag: "SHOW".to_owned(),
                mem: None,
            })
        }
        ControlCommand::Deallocate(name) => match name {
            None => {
                state.clear_statements();
                Ok(PortalResult::command("DEALLOCATE ALL"))
            }
            Some(n) => {
                state.remove_statement(n);
                Ok(PortalResult::command("DEALLOCATE"))
            }
        },
        ControlCommand::Discard(kind) => match kind {
            DiscardKind::All => {
                if state.in_transaction() || in_multi_simple {
                    return Err(Error::InvalidQuery {
                        message: "DISCARD ALL cannot run inside a transaction block".to_owned(),
                    });
                }
                state.clear_statements();
                state.portals.clear();
                if let Ok(mut seq) = state.seq_state.lock() {
                    *seq = rizzdb_query::SessionSeqState::default();
                }
                let param_statuses = state.gucs.reset_all();
                Ok(PortalResult::Command {
                    tag: "DISCARD ALL".to_owned(),
                    param_statuses,
                })
            }
            DiscardKind::Plans => {
                state.clear_statements();
                Ok(PortalResult::command("DISCARD PLANS"))
            }
            DiscardKind::Sequences => {
                if let Ok(mut seq) = state.seq_state.lock() {
                    *seq = rizzdb_query::SessionSeqState::default();
                }
                Ok(PortalResult::command("DISCARD SEQUENCES"))
            }
            DiscardKind::Temp => Ok(PortalResult::command("DISCARD TEMP")),
        },
        ControlCommand::CloseAll => {
            state.portals.clear();
            Ok(PortalResult::command("CLOSE CURSOR"))
        }
        ControlCommand::Copy(_) => Err(Error::Unsupported {
            message: "COPY must be executed directly over the pgwire stream".to_owned(),
        }),
        ControlCommand::Backup(dest) => {
            if state.in_transaction() || in_multi_simple {
                return Err(Error::InvalidQuery {
                    message: "BACKUP cannot run inside a transaction block".to_owned(),
                });
            }
            let resolved = resolve_backup_dest(runtime.backup_root.as_deref(), dest)?;
            let vfs: Arc<dyn Vfs> = Arc::new(StdVfs::new(&resolved)?);
            // Post-creation canonicalization check against TOCTOU symlink races.
            #[allow(clippy::disallowed_methods)]
            if let Some(root) = runtime.backup_root.as_deref() {
                let canon_root =
                    std::fs::canonicalize(root).map_err(|e| crate::io_err("backup_root", e))?;
                let canon_dest = std::fs::canonicalize(&resolved)
                    .map_err(|e| crate::io_err("backup_dest", e))?;
                if !canon_dest.starts_with(&canon_root) {
                    return Err(Error::InvalidValue {
                        message: "BACKUP destination escapes configured backup_root".to_owned(),
                    });
                }
            }
            let report = runtime.engine.backup(vfs, BackupOptions::default())?;
            let cols = vec![
                ("backup_ts".to_owned(), DataType::Int64),
                ("files".to_owned(), DataType::Int64),
                ("wal_segments".to_owned(), DataType::Int64),
                ("copied_bytes".to_owned(), DataType::Int64),
            ];
            let fmts = resolve_result_formats(&cols, result_formats);
            let rs = ResultSet::from_rows(
                cols,
                vec![vec![
                    Value::Int64(i64::try_from(report.backup_ts.get()).unwrap_or(i64::MAX)),
                    Value::Int64(i64::try_from(report.files).unwrap_or(i64::MAX)),
                    Value::Int64(i64::try_from(report.wal_segments).unwrap_or(i64::MAX)),
                    Value::Int64(i64::try_from(report.copied_bytes).unwrap_or(i64::MAX)),
                ]],
            );
            Ok(PortalResult::Rows {
                rs,
                formats: fmts,
                cursor: 0,
                tag: "BACKUP".to_owned(),
                mem: None,
            })
        }
        ControlCommand::Verify => {
            if !state.allow_maintenance {
                return Err(Error::Unsupported {
                    message: "maintenance statements (CHECKPOINT, COMPACT, VERIFY) over pgwire are disabled (configure ServerConfig::allow_maintenance or --allow-maintenance to enable)".to_owned(),
                });
            }
            if state.in_transaction() || in_multi_simple {
                return Err(Error::InvalidQuery {
                    message: "VERIFY cannot run inside a transaction block".to_owned(),
                });
            }
            let report = runtime.engine.verify(VerifyOptions::default())?;
            let cols = verify_result_columns();
            let fmts = resolve_result_formats(&cols, result_formats);
            let status = if report.is_ok() { "OK" } else { "FAILED" };
            let findings_text = if report.findings.is_empty() {
                String::new()
            } else {
                report
                    .findings
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            let rs = ResultSet::from_rows(
                cols,
                vec![vec![
                    Value::Text(status.into()),
                    Value::Int64(i64::try_from(report.manifest_n).unwrap_or(i64::MAX)),
                    Value::Int64(i64::try_from(report.files_checked).unwrap_or(i64::MAX)),
                    Value::Int64(i64::try_from(report.wal_segments_checked).unwrap_or(i64::MAX)),
                    Value::Int64(i64::try_from(report.tables_checked).unwrap_or(i64::MAX)),
                    Value::Int64(i64::try_from(report.indexes_checked).unwrap_or(i64::MAX)),
                    Value::Int64(i64::try_from(report.blobs_checked).unwrap_or(i64::MAX)),
                    Value::Int64(i64::try_from(report.bytes_checked).unwrap_or(i64::MAX)),
                    Value::Int64(i64::try_from(report.findings.len()).unwrap_or(i64::MAX)),
                    Value::Text(findings_text.into()),
                ]],
            );
            Ok(PortalResult::Rows {
                rs,
                formats: fmts,
                cursor: 0,
                tag: "VERIFY".to_owned(),
                mem: None,
            })
        }
    }
}

fn verify_result_columns() -> Vec<(String, DataType)> {
    vec![
        ("status".to_owned(), DataType::Text),
        ("manifest_n".to_owned(), DataType::Int64),
        ("files_checked".to_owned(), DataType::Int64),
        ("wal_segments_checked".to_owned(), DataType::Int64),
        ("tables_checked".to_owned(), DataType::Int64),
        ("indexes_checked".to_owned(), DataType::Int64),
        ("blobs_checked".to_owned(), DataType::Int64),
        ("bytes_checked".to_owned(), DataType::Int64),
        ("findings_count".to_owned(), DataType::Int64),
        ("findings".to_owned(), DataType::Text),
    ]
}

fn execute_simple_statement(
    stream: &mut ClientStream,
    state: &mut SessionState,
    runtime: &ServerRuntime,
    stmt: &str,
    is_multi: bool,
) -> Result<()> {
    let trimmed = stmt.trim();
    if let Some(cmd) = parse_control_command(trimmed)? {
        if let ControlCommand::Copy(spec) = cmd {
            check_not_aborted(state, false)?;
            if is_multi && state.txn_mode == TxnMode::None {
                state.begin_implicit_txn()?;
            }
            #[allow(clippy::disallowed_methods)]
            let stmt_deadline = state.statement_timeout.map(|d| Instant::now() + d);
            return run_copy_from_stdin(stream, state, &spec, stmt_deadline);
        }
        let res = execute_control(state, runtime, &cmd, &[], is_multi)?;
        #[allow(clippy::disallowed_methods)]
        let deadline = state.statement_timeout.map(|d| Instant::now() + d);
        return emit_portal_result_all(
            stream,
            &mut state.row_scratch,
            Arc::clone(&state.cancel_flag),
            deadline,
            res,
        );
    }
    check_not_aborted(state, false)?;
    let pre_parse_bytes = trimmed.len();
    let _pre_parse_mem = match &state.query_pool {
        Some(pool) if pre_parse_bytes > 0 => Some(pool.reserve(pre_parse_bytes)?),
        _ => None,
    };
    let prepared = match &state.query_pool {
        Some(pool) => rizzdb_query::prepare_sql_with(
            trimmed,
            &rizzdb_query::Statement::new().metered(Some(pool)),
        )?,
        None => rizzdb_query::prepare_sql(trimmed)?,
    };
    let ast_extra_bytes = prepared
        .estimated_ast_bytes()
        .saturating_sub(pre_parse_bytes);
    let _ast_mem = match &state.query_pool {
        Some(pool) if ast_extra_bytes > 0 => Some(pool.reserve(ast_extra_bytes)?),
        _ => None,
    };
    if prepared.is_select() && !prepared.is_locking_select() {
        return stream_prepared_select(stream, state, &prepared, &[], &[], true, None);
    }
    #[allow(clippy::disallowed_methods)]
    let deadline = state.statement_timeout.map(|d| Instant::now() + d);
    let res = execute_prepared_sql(state, &prepared, &[], &[], is_multi, is_multi, deadline)?;
    emit_portal_result_all(
        stream,
        &mut state.row_scratch,
        Arc::clone(&state.cancel_flag),
        deadline,
        res,
    )
}

/// The context of one statement of the session (ADR-0080): its memory pool, the session's
/// cancel flag, the statement deadline and the client's disconnect.
fn session_statement(
    state: &SessionState,
    deadline: Option<Instant>,
) -> Arc<rizzdb_query::Statement> {
    Arc::new(
        rizzdb_query::Statement::new()
            .metered(state.query_pool.as_ref())
            .with_deadline(deadline)
            .with_cancel_flag(Arc::clone(&state.cancel_flag))
            .with_disconnect_check(build_disconnect_hook(state))
            .with_search_path(rizzdb_query::parse_search_path(&state.gucs.cur.search_path))
            .with_seq_state(Arc::clone(&state.seq_state)),
    )
}

fn build_disconnect_hook(state: &SessionState) -> Option<rizzdb_query::DisconnectCheck> {
    let shutdown = Arc::clone(&state.shutdown);
    let disconnect_tcp = state
        .disconnect_tcp
        .as_ref()
        .and_then(|s| s.try_clone().ok());
    Some(Box::new(move || {
        if shutdown.load(Ordering::Relaxed) {
            return true;
        }
        if let Some(ref tcp) = disconnect_tcp {
            // `dup()`ed descriptors share `O_NONBLOCK` with `ClientStream`, so only toggle
            // non-blocking for the synchronous `peek` and immediately restore blocking mode so
            // streaming `write_all` handles send-buffer backpressure and idle reads sleep on
            // `SO_RCVTIMEO`.
            if tcp.set_nonblocking(true).is_ok() {
                let mut buf = [0u8; 1];
                let res = tcp.peek(&mut buf);
                let _ = tcp.set_nonblocking(false);
                match res {
                    Ok(0) => return true,
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::ConnectionReset
                                | io::ErrorKind::BrokenPipe
                                | io::ErrorKind::NotConnected
                                | io::ErrorKind::ConnectionAborted
                        ) =>
                    {
                        return true;
                    }
                    _ => {}
                }
            }
        }
        false
    }))
}

/// Streams a prepared `SELECT` directly into `stream` one `ResultBatch` at a time, writing
/// `DataRow` frames incrementally through `ClientStream`'s bounded write buffer instead of
/// materializing the full result set in RAM.
/// Fails when a portal's rows no longer have the column types its `Describe` sent, as after DDL
/// on the same connection between `Describe` and `Execute` (PostgreSQL: "cached plan must not
/// change result type", SQLSTATE 0A000): the client decodes each value by the described type.
fn check_described_shape(
    described: Option<&[DataType]>,
    cols: &[(String, DataType)],
) -> Result<()> {
    match described {
        // By wire type: a client decodes each value by its type OID; a numeric's precision and
        // scale travel with the value.
        Some(want)
            if !want
                .iter()
                .map(|t| t.pg_oid())
                .eq(cols.iter().map(|(_, t)| t.pg_oid())) =>
        {
            Err(Error::Unsupported {
                message: "cached plan must not change result type".to_owned(),
            })
        }
        _ => Ok(()),
    }
}

#[allow(clippy::disallowed_methods)] // wall-clock statement deadline at pgwire boundary
fn stream_prepared_select(
    stream: &mut ClientStream,
    state: &mut SessionState,
    prepared: &PreparedSql,
    params: &[Value],
    result_formats: &[i16],
    send_row_description: bool,
    described: Option<&[DataType]>,
) -> Result<()> {
    check_not_aborted(state, false)?;
    let deadline = state.statement_timeout.map(|d| Instant::now() + d);
    let cancel_flag = Arc::clone(&state.cancel_flag);
    let statement = session_statement(state, deadline);

    let SessionState {
        engine,
        txn,
        row_scratch,
        ..
    } = state;

    let mut formats: Vec<i16> = Vec::new();
    let run_res = {
        let mut guarded = CancelFlagGuard::new(stream, Arc::clone(&cancel_flag), deadline);
        let stream: &mut ClientStream = &mut guarded;
        let sink = |item: rizzdb_query::StreamItem<'_>| -> Result<()> {
            match item {
                rizzdb_query::StreamItem::Columns(cols) => {
                    check_described_shape(described, cols)?;
                    formats = resolve_result_formats(cols, result_formats);
                    if send_row_description {
                        write_row_description(stream, cols, &formats)
                            .map_err(|e| crate::io_err("pgwire_write", e))?;
                    }
                }
                rizzdb_query::StreamItem::Batch(batch) => {
                    for (idx, row) in batch.rows().enumerate() {
                        check_frame_cancel_or_timeout(&cancel_flag, deadline, idx)?;
                        write_row_view(stream, row, &formats, row_scratch)
                            .map_err(|e| crate::io_err("pgwire_write", e))?;
                    }
                }
            }
            Ok(())
        };
        if let Some(tx) = txn.as_ref() {
            statement.run(tx, || prepared.stream_query(tx, params, sink))
        } else {
            let ro = engine.begin_read_only();
            statement.run(&ro, || prepared.stream_query(&ro, params, sink))
        }
    };
    let row_count = run_res?;
    if state.txn.is_some() {
        state.txn_snapshot_used = true;
    }
    write_command_complete(stream, &prepared.command_tag(Some(row_count)))
        .map_err(|e| crate::io_err("pgwire_write", e))
}

#[allow(clippy::disallowed_methods)]
fn run_copy_from_stdin(
    stream: &mut ClientStream,
    state: &mut SessionState,
    spec: &crate::copy::CopySpec,
    deadline: Option<Instant>,
) -> Result<()> {
    let pool = state.query_pool.clone();
    let cancel_flag = Arc::clone(&state.cancel_flag);
    let statement = session_statement(state, deadline);
    let shutdown = Arc::clone(&state.shutdown);
    let frame_timeout = state.frame_timeout;
    let statement_timeout = state.statement_timeout;
    let SessionState {
        engine,
        session,
        txn,
        txn_snapshot_used,
        ..
    } = state;
    let mut guarded = CancelFlagGuard::new(stream, Arc::clone(&cancel_flag), deadline);
    let stream: &mut ClientStream = &mut guarded;
    statement.check_now()?;
    match spec.direction {
        crate::copy::CopyDirection::FromStdin => {
            crate::copy::handle_copy_from_stdin(
                stream,
                engine,
                session,
                txn,
                spec,
                &shutdown,
                frame_timeout,
                pool.as_ref(),
                statement_timeout,
                &cancel_flag,
                &statement,
            )?;
        }
        crate::copy::CopyDirection::ToStdout => {
            crate::copy::handle_copy_to_stdout(stream, engine, txn.as_ref(), spec, &statement)?;
            if txn.is_some() {
                *txn_snapshot_used = true;
            }
        }
    }
    statement.finish()?;
    Ok(())
}

/// RAII guard that attaches a query cancel flag and statement deadline to `ClientStream` and
/// guarantees clearing both on normal exit, early `?`, or panic unwind.
struct CancelFlagGuard<'a>(&'a mut ClientStream);

impl<'a> CancelFlagGuard<'a> {
    fn new(stream: &'a mut ClientStream, flag: Arc<AtomicBool>, deadline: Option<Instant>) -> Self {
        stream.set_cancel_flag(Some(flag));
        stream.set_statement_deadline(deadline);
        Self(stream)
    }
}

impl std::ops::Deref for CancelFlagGuard<'_> {
    type Target = ClientStream;

    fn deref(&self) -> &Self::Target {
        self.0
    }
}

impl std::ops::DerefMut for CancelFlagGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0
    }
}

impl Drop for CancelFlagGuard<'_> {
    fn drop(&mut self) {
        self.0.set_cancel_flag(None);
        self.0.set_statement_deadline(None);
    }
}

fn sql_result_keep_bytes(res: &SqlResult) -> usize {
    match res {
        SqlResult::Query(rs) => estimate_result_set_bytes(rs),
        SqlResult::Explain(text) => text.len(),
        SqlResult::Affected(_) | SqlResult::Ddl => 0,
    }
}

#[allow(clippy::disallowed_methods)] // wall-clock statement deadline at pgwire boundary
fn execute_prepared_sql(
    state: &mut SessionState,
    prepared: &PreparedSql,
    params: &[Value],
    result_formats: &[i16],
    implicit_eligible: bool,
    in_multi_simple: bool,
    deadline: Option<Instant>,
) -> Result<PortalResult> {
    check_not_aborted(state, false)?;
    if prepared.is_maintenance() && !state.allow_maintenance {
        return Err(Error::PermissionDenied {
            message: "maintenance statements (CHECKPOINT, COMPACT) over pgwire are disabled (configure ServerConfig::allow_maintenance or --allow-maintenance to enable)".to_owned(),
        });
    }
    if prepared.is_maintenance() && (state.in_transaction() || in_multi_simple) {
        return Err(Error::InvalidQuery {
            message: "CHECKPOINT and COMPACT cannot run inside a transaction block".to_owned(),
        });
    }
    if implicit_eligible
        && state.txn_mode == TxnMode::None
        && (prepared.is_dml() || prepared.is_catalog_ddl())
    {
        state.begin_implicit_txn()?;
    }
    let statement = session_statement(state, deadline);
    let lock_timeout = state.gucs.cur.lock_timeout;
    let sql_res = if let Some(tx) = state.txn.as_mut() {
        let mut attempt = 0usize;
        loop {
            tx.set_lock_timeout(lock_timeout);
            let _entered = statement.enter(tx)?;
            match prepared.execute_in_txn(tx, params) {
                Ok(res) => {
                    statement.finish()?;
                    state.txn_snapshot_used = true;
                    break res;
                }
                Err(Error::WriteConflict { .. })
                    if !state.txn_snapshot_used && attempt < MAX_LOCK_WAIT_RETRIES =>
                {
                    drop(_entered);
                    tx.rollback_to_fresh_snapshot()?;
                    attempt += 1;
                }
                Err(e) => return Err(e),
            }
        }
    } else if prepared.is_locking_select() || prepared.is_dml() {
        let mut attempt = 0usize;
        loop {
            let mut tx = state.session.begin()?;
            tx.set_lock_timeout(lock_timeout);
            let _entered = statement.enter(&tx)?;
            match prepared.execute_in_txn(&mut tx, params) {
                Ok(res) => {
                    drop(_entered);
                    match tx.commit() {
                        Ok(_) => {
                            statement.finish()?;
                            break res;
                        }
                        Err(Error::WriteConflict { .. }) if attempt < MAX_LOCK_WAIT_RETRIES => {
                            attempt += 1;
                        }
                        Err(e) => return Err(e),
                    }
                }
                Err(Error::WriteConflict { .. }) if attempt < MAX_LOCK_WAIT_RETRIES => {
                    drop(_entered);
                    drop(tx);
                    attempt += 1;
                }
                Err(e) => return Err(e),
            }
        }
    } else {
        prepared.execute_with(&state.engine, params, &statement)?
    };
    let result_mem = statement.keep(sql_result_keep_bytes(&sql_res))?;
    Ok(match sql_res {
        SqlResult::Query(rs) => {
            let fmts = resolve_result_formats(rs.columns(), result_formats);
            let tag = prepared.command_tag(Some(rs.row_count()));
            PortalResult::Rows {
                rs,
                formats: fmts,
                cursor: 0,
                tag,
                mem: result_mem,
            }
        }
        SqlResult::Explain(text) => {
            let cols = vec![("QUERY PLAN".to_owned(), DataType::Text)];
            let fmts = resolve_result_formats(&cols, result_formats);
            let rows = text.lines().map(|l| vec![Value::text(l)]).collect();
            let rs = ResultSet::from_rows(cols, rows);
            PortalResult::Rows {
                rs,
                formats: fmts,
                cursor: 0,
                tag: "EXPLAIN".to_owned(),
                mem: result_mem,
            }
        }
        SqlResult::Affected(n) => PortalResult::command(prepared.command_tag(Some(n))),
        SqlResult::Ddl => PortalResult::command(prepared.command_tag(None)),
    })
}

/// Checks user cancellation and statement timeout at a clean `DataRow` frame boundary so an
/// actively reading client receives SQLSTATE `57014` (`ErrorResponse`) and keeps its connection
/// usable instead of suffering a mid-frame socket close.
#[allow(clippy::disallowed_methods)]
fn check_frame_cancel_or_timeout(
    cancel_flag: &AtomicBool,
    deadline: Option<Instant>,
    row_idx: usize,
) -> Result<()> {
    if cancel_flag.load(Ordering::Acquire) {
        return Err(Error::QueryCancelled {
            reason: "canceling statement due to user request".to_owned(),
        });
    }
    if row_idx & 63 == 0
        && let Some(dl) = deadline
        && Instant::now() >= dl
    {
        return Err(Error::QueryCancelled {
            reason: "canceling statement due to statement timeout".to_owned(),
        });
    }
    Ok(())
}

fn emit_portal_result_all(
    stream: &mut ClientStream,
    row_scratch: &mut Vec<u8>,
    cancel_flag: Arc<AtomicBool>,
    deadline: Option<Instant>,
    res: PortalResult,
) -> Result<()> {
    match res {
        PortalResult::Empty => {
            write_empty_query(stream).map_err(|e| crate::io_err("pgwire_write", e))
        }
        PortalResult::Command {
            tag,
            param_statuses,
        } => {
            for (k, v) in &param_statuses {
                write_param_status(stream, k, v).map_err(|e| crate::io_err("pgwire_write", e))?;
            }
            write_command_complete(stream, &tag).map_err(|e| crate::io_err("pgwire_write", e))
        }
        PortalResult::NoticeAndCommand { code, notice, tag } => {
            write_notice(stream, code, notice).map_err(|e| crate::io_err("pgwire_write", e))?;
            write_command_complete(stream, &tag).map_err(|e| crate::io_err("pgwire_write", e))
        }
        PortalResult::Rows {
            rs,
            formats,
            tag,
            mem: _mem,
            ..
        } => {
            let mut guarded = CancelFlagGuard::new(stream, Arc::clone(&cancel_flag), deadline);
            write_row_description(&mut *guarded, rs.columns(), &formats)
                .map_err(|e| crate::io_err("pgwire_write", e))?;
            for (idx, row) in rs.rows().enumerate() {
                check_frame_cancel_or_timeout(&cancel_flag, deadline, idx)?;
                write_row_view(&mut *guarded, row, &formats, row_scratch)
                    .map_err(|e| crate::io_err("pgwire_write", e))?;
            }
            write_command_complete(&mut *guarded, &tag)
                .map_err(|e| crate::io_err("pgwire_write", e))
        }
        PortalResult::Completed { .. } => {
            write_command_complete(stream, "SELECT 0").map_err(|e| crate::io_err("pgwire_write", e))
        }
    }
}

fn resolve_result_formats(cols: &[(String, DataType)], requested: &[i16]) -> Vec<i16> {
    cols.iter()
        .enumerate()
        .map(|(idx, (_, dt))| {
            let req = match requested {
                [] => 0,
                [single] => *single,
                many => many.get(idx).copied().unwrap_or(0),
            };
            effective_result_format(*dt, req)
        })
        .collect()
}

fn handle_parse(state: &mut SessionState, body: &[u8]) -> Result<()> {
    let mut off = 0;
    let stmt_name = read_cstr(body, &mut off)?;
    let query = read_cstr(body, &mut off)?;
    let num_oids = usize::try_from(read_i16(body, &mut off)?).map_err(|_| Error::InvalidQuery {
        message: "negative parameter OID count in Parse".to_owned(),
    })?;
    let mut declared_param_oids = Vec::with_capacity(num_oids);
    for _ in 0..num_oids {
        declared_param_oids.push(read_i32(body, &mut off)?);
    }

    let trimmed = query.trim().trim_end_matches(';').trim();
    // Enforce 25P02 in aborted transactions, permitting only ROLLBACK/COMMIT/ABORT/END so
    // Extended Query clients can terminate the failed transaction block.
    if state.txn_aborted {
        let allowed_end = matches!(
            parse_control_command(trimmed),
            Ok(Some(ref cmd)) if cmd.is_txn_end()
        );
        check_not_aborted(state, allowed_end)?;
    }

    if !stmt_name.is_empty() && state.statements.contains_key(&stmt_name) {
        return Err(Error::InvalidQuery {
            message: format!("prepared statement \"{stmt_name}\" already exists"),
        });
    }

    if !stmt_name.is_empty() && state.statements.len() >= MAX_STATEMENTS_PER_CONN {
        return Err(Error::InvalidQuery {
            message: format!("too many prepared statements (limit {MAX_STATEMENTS_PER_CONN})"),
        });
    }

    let base_approx_bytes = stmt_name
        .len()
        .saturating_add(trimmed.len().saturating_mul(8))
        .saturating_add(declared_param_oids.len().saturating_mul(4))
        .saturating_add(256);
    let old_bytes = state
        .statements
        .get(&stmt_name)
        .map_or(0, |s| s.approx_bytes);
    let pre_next_bytes = state
        .statements_bytes
        .saturating_sub(old_bytes)
        .saturating_add(base_approx_bytes);
    if pre_next_bytes > MAX_PREPARED_BYTES_PER_CONN {
        return Err(Error::MemoryBudgetExceeded {
            used: pre_next_bytes,
            budget: MAX_PREPARED_BYTES_PER_CONN,
        });
    }

    let mut approx_bytes = base_approx_bytes;
    let stripped = strip_leading_sql_comments(trimmed);
    let kind = if stripped.is_empty() {
        StatementKind::Empty
    } else if let Some(cmd) = parse_control_command(stripped)? {
        StatementKind::Control(cmd)
    } else {
        let prepared = match &state.query_pool {
            Some(pool) => rizzdb_query::prepare_sql_with(
                trimmed,
                &rizzdb_query::Statement::new().metered(Some(pool)),
            )?,
            None => rizzdb_query::prepare_sql(trimmed)?,
        };
        let param_bytes = prepared
            .param_count()
            .saturating_mul(std::mem::size_of::<Option<DataType>>() + std::mem::size_of::<u32>());
        approx_bytes = approx_bytes
            .max(prepared.estimated_ast_bytes())
            .saturating_add(param_bytes);
        let next_bytes = state
            .statements_bytes
            .saturating_sub(old_bytes)
            .saturating_add(approx_bytes);
        if next_bytes > MAX_PREPARED_BYTES_PER_CONN {
            return Err(Error::MemoryBudgetExceeded {
                used: next_bytes,
                budget: MAX_PREPARED_BYTES_PER_CONN,
            });
        }
        StatementKind::Sql {
            prepared: Arc::new(prepared),
            declared_param_oids,
            cached_desc: None,
            result_shape: None,
        }
    };

    let stmt_mem = if let Some(prev) = state.statements.get_mut(&stmt_name) {
        if let Some(mem) = prev.stmt_mem.as_mut() {
            mem.resize(approx_bytes)?;
            prev.stmt_mem.take()
        } else {
            state
                .query_pool
                .as_ref()
                .map(|pool| pool.reserve(approx_bytes))
                .transpose()?
        }
    } else {
        state
            .query_pool
            .as_ref()
            .map(|pool| pool.reserve(approx_bytes))
            .transpose()?
    };

    state.insert_statement(
        stmt_name,
        StoredStatement {
            kind,
            approx_bytes,
            cached_desc_bytes: 0,
            stmt_mem,
        },
    );
    Ok(())
}

fn describe_statement_cached(state: &mut SessionState, stmt_name: &str) -> Result<StatementDesc> {
    Ok(describe_statement_with_params(state, stmt_name)?.0)
}

fn describe_bound_statement(
    state: &SessionState,
    bound: &BoundStatement,
) -> Result<Option<Vec<(String, DataType)>>> {
    match bound {
        BoundStatement::Empty => Ok(None),
        BoundStatement::Control(ControlCommand::Show(what)) => {
            Ok(Some(vec![(what.to_ascii_lowercase(), DataType::Text)]))
        }
        BoundStatement::Control(ControlCommand::ShowAll) => Ok(Some(vec![
            ("name".to_owned(), DataType::Text),
            ("setting".to_owned(), DataType::Text),
            ("description".to_owned(), DataType::Text),
        ])),
        BoundStatement::Control(ControlCommand::Backup(_)) => Ok(Some(vec![
            ("backup_ts".to_owned(), DataType::Int64),
            ("files".to_owned(), DataType::Int64),
            ("wal_segments".to_owned(), DataType::Int64),
            ("copied_bytes".to_owned(), DataType::Int64),
        ])),
        BoundStatement::Control(ControlCommand::Verify) => Ok(Some(verify_result_columns())),
        BoundStatement::Control(_) => Ok(None),
        BoundStatement::Sql {
            prepared,
            declared_param_oids,
        } => {
            let pre_desc_bytes = prepared
                .param_count()
                .max(declared_param_oids.len())
                .saturating_mul(std::mem::size_of::<Option<DataType>>().saturating_mul(2));
            let _pre_desc_mem = match &state.query_pool {
                Some(pool) if pre_desc_bytes > 0 => Some(pool.reserve(pre_desc_bytes)?),
                _ => None,
            };
            let param_hints: Vec<Option<DataType>> = declared_param_oids
                .iter()
                .map(|&oid| {
                    if oid == 0 {
                        None
                    } else {
                        DataType::from_pg_oid(oid)
                    }
                })
                .collect();
            let stmt_ctx = session_statement(state, None);
            let desc = if let Some(tx) = state.txn.as_ref() {
                stmt_ctx.run(tx, || prepared.describe_with_param_hints(tx, &param_hints))?
            } else {
                let ro = state.engine.begin_read_only();
                stmt_ctx.run(&ro, || {
                    prepared.describe_with_param_hints(&ro, &param_hints)
                })?
            };
            Ok(desc.columns)
        }
    }
}

fn describe_statement_with_params(
    state: &mut SessionState,
    stmt_name: &str,
) -> Result<(StatementDesc, Vec<Option<DataType>>)> {
    let staged_ddl = state.txn.as_ref().is_some_and(|tx| tx.has_staged_ddl());
    let cat_ver = state.current_catalog_version();
    if let Some(stmt) = state.statements.get(stmt_name) {
        match &stmt.kind {
            StatementKind::Empty => return Ok(((Vec::new(), None), Vec::new())),
            StatementKind::Control(ControlCommand::Show(what)) => {
                return Ok((
                    (
                        Vec::new(),
                        Some(vec![(what.to_ascii_lowercase(), DataType::Text)]),
                    ),
                    Vec::new(),
                ));
            }
            StatementKind::Control(ControlCommand::ShowAll) => {
                return Ok((
                    (
                        Vec::new(),
                        Some(vec![
                            ("name".to_owned(), DataType::Text),
                            ("setting".to_owned(), DataType::Text),
                            ("description".to_owned(), DataType::Text),
                        ]),
                    ),
                    Vec::new(),
                ));
            }
            StatementKind::Control(ControlCommand::Backup(_)) => {
                return Ok((
                    (
                        Vec::new(),
                        Some(vec![
                            ("backup_ts".to_owned(), DataType::Int64),
                            ("files".to_owned(), DataType::Int64),
                            ("wal_segments".to_owned(), DataType::Int64),
                            ("copied_bytes".to_owned(), DataType::Int64),
                        ]),
                    ),
                    Vec::new(),
                ));
            }
            StatementKind::Control(ControlCommand::Verify) => {
                return Ok(((Vec::new(), Some(verify_result_columns())), Vec::new()));
            }
            StatementKind::Control(_) => return Ok(((Vec::new(), None), Vec::new())),
            StatementKind::Sql {
                cached_desc: Some((v, param_types, desc)),
                ..
            } if !staged_ddl && *v == cat_ver => {
                return Ok((desc.clone(), param_types.clone()));
            }
            StatementKind::Sql { .. } => {}
        }
    } else {
        return Err(Error::InvalidQuery {
            message: format!("prepared statement {stmt_name:?} does not exist"),
        });
    }

    let (prepared, declared_param_oids) = match &state.statements[stmt_name].kind {
        StatementKind::Sql {
            prepared,
            declared_param_oids,
            ..
        } => (Arc::clone(prepared), declared_param_oids.clone()),
        _ => unreachable!("handled above"),
    };

    let pre_desc_bytes = prepared
        .param_count()
        .max(declared_param_oids.len())
        .saturating_mul(
            std::mem::size_of::<Option<DataType>>()
                .saturating_mul(2)
                .saturating_add(std::mem::size_of::<u32>()),
        );
    let _pre_desc_mem = match &state.query_pool {
        Some(pool) if pre_desc_bytes > 0 => Some(pool.reserve(pre_desc_bytes)?),
        _ => None,
    };

    let param_hints: Vec<Option<DataType>> = declared_param_oids
        .iter()
        .map(|&oid| {
            if oid == 0 {
                None
            } else {
                DataType::from_pg_oid(oid)
            }
        })
        .collect();
    let stmt_ctx = session_statement(state, None);
    let desc: PreparedDescription = if let Some(tx) = state.txn.as_ref() {
        stmt_ctx.run(tx, || prepared.describe_with_param_hints(tx, &param_hints))?
    } else {
        let ro = state.engine.begin_read_only();
        stmt_ctx.run(&ro, || {
            prepared.describe_with_param_hints(&ro, &param_hints)
        })?
    };
    let n = desc.param_types.len().max(declared_param_oids.len());
    let mut oids = Vec::with_capacity(n);
    for idx in 0..n {
        let decl = declared_param_oids.get(idx).copied().unwrap_or(0);
        let oid = if decl != 0 {
            decl
        } else {
            desc.param_types
                .get(idx)
                .copied()
                .flatten()
                .map_or(25, DataType::pg_oid)
        };
        oids.push(oid);
    }
    let result: StatementDesc = (oids, desc.columns);
    if let Some(StoredStatement {
        kind: StatementKind::Sql { result_shape, .. },
        ..
    }) = state.statements.get_mut(stmt_name)
    {
        let shape: Vec<DataType> = result.1.iter().flatten().map(|(_, t)| *t).collect();
        match result_shape {
            Some(first) if *first != shape => {
                return Err(Error::Unsupported {
                    message: RESULT_SHAPE_CHANGED.to_owned(),
                });
            }
            Some(_) => {}
            None if !staged_ddl => *result_shape = Some(shape),
            None => {}
        }
    }
    let col_bytes: usize = result.1.as_ref().map_or(0, |cols| {
        cols.iter()
            .map(|(name, _)| {
                name.len()
                    .saturating_add(std::mem::size_of::<(String, DataType)>())
            })
            .sum()
    });
    let desc_bytes = result
        .0
        .len()
        .saturating_mul(std::mem::size_of::<u32>())
        .saturating_add(
            desc.param_types
                .len()
                .saturating_mul(std::mem::size_of::<Option<DataType>>()),
        )
        .saturating_add(col_bytes);
    let _post_desc_mem = match &state.query_pool {
        Some(pool) if desc_bytes > pre_desc_bytes => {
            Some(pool.reserve(desc_bytes - pre_desc_bytes)?)
        }
        _ => None,
    };

    if !staged_ddl && let Some(stmt) = state.statements.get_mut(stmt_name) {
        let base_bytes = stmt.approx_bytes.saturating_sub(stmt.cached_desc_bytes);
        let new_stmt_bytes = base_bytes.saturating_add(desc_bytes);
        let next_total = state
            .statements_bytes
            .saturating_sub(stmt.cached_desc_bytes)
            .saturating_add(desc_bytes);
        if let StatementKind::Sql { cached_desc, .. } = &mut stmt.kind {
            let can_cache = next_total <= MAX_PREPARED_BYTES_PER_CONN
                && stmt
                    .stmt_mem
                    .as_mut()
                    .is_none_or(|mem| mem.resize(new_stmt_bytes).is_ok());
            if can_cache {
                *cached_desc = Some((cat_ver, desc.param_types.clone(), result.clone()));
                stmt.approx_bytes = new_stmt_bytes;
                stmt.cached_desc_bytes = desc_bytes;
                state.statements_bytes = next_total;
            } else if stmt.cached_desc_bytes > 0 {
                *cached_desc = None;
                stmt.approx_bytes = base_bytes;
                state.statements_bytes = state
                    .statements_bytes
                    .saturating_sub(stmt.cached_desc_bytes);
                stmt.cached_desc_bytes = 0;
                if let Some(mem) = stmt.stmt_mem.as_mut() {
                    let _ = mem.resize(base_bytes);
                }
            }
        }
    }
    Ok((result, desc.param_types))
}

fn handle_bind(state: &mut SessionState, body: &[u8]) -> Result<()> {
    let mut off = 0;
    let portal_name = read_cstr(body, &mut off)?;
    let stmt_name = read_cstr(body, &mut off)?;

    // Enforce 25P02 across Bind (allowing only ROLLBACK/COMMIT statements).
    if state.txn_aborted {
        let allowed_end = state
            .statements
            .get(&stmt_name)
            .is_some_and(|s| s.kind.is_txn_end());
        check_not_aborted(state, allowed_end)?;
    }

    let num_param_fmts =
        usize::try_from(read_i16(body, &mut off)?).map_err(|_| Error::InvalidQuery {
            message: "negative param format count in Bind".to_owned(),
        })?;
    let mut param_fmts = Vec::with_capacity(num_param_fmts);
    for _ in 0..num_param_fmts {
        param_fmts.push(read_i16(body, &mut off)?);
    }

    let num_params =
        usize::try_from(read_i16(body, &mut off)?).map_err(|_| Error::InvalidQuery {
            message: "negative param count in Bind".to_owned(),
        })?;
    let mut raw_params: Vec<Option<&[u8]>> = Vec::with_capacity(num_params);
    for _ in 0..num_params {
        let len = read_i32(body, &mut off)?;
        if len < 0 {
            raw_params.push(None);
        } else {
            let len = len as usize;
            let end = off + len;
            let slice = body.get(off..end).ok_or_else(|| Error::InvalidQuery {
                message: "truncated parameter bytes in Bind".to_owned(),
            })?;
            off = end;
            raw_params.push(Some(slice));
        }
    }

    for &fmt in &param_fmts {
        if fmt != 0 && fmt != 1 {
            return Err(Error::InvalidParameterValue {
                message: format!("unsupported format code: {fmt}"),
            });
        }
    }
    if num_param_fmts > 1 && num_param_fmts != num_params {
        return Err(Error::InvalidQuery {
            message: format!(
                "bind message has {num_param_fmts} parameter formats but {num_params} parameters"
            ),
        });
    }

    let num_result_fmts =
        usize::try_from(read_i16(body, &mut off)?).map_err(|_| Error::InvalidQuery {
            message: "negative result format count in Bind".to_owned(),
        })?;
    let mut result_formats = Vec::with_capacity(num_result_fmts);
    for _ in 0..num_result_fmts {
        let fmt = read_i16(body, &mut off)?;
        if fmt != 0 && fmt != 1 {
            return Err(Error::InvalidParameterValue {
                message: format!("unsupported format code: {fmt}"),
            });
        }
        result_formats.push(fmt);
    }

    if !portal_name.is_empty() && state.portals.contains_key(&portal_name) {
        return Err(Error::InvalidQuery {
            message: format!("cursor \"{portal_name}\" already exists"),
        });
    }

    if !portal_name.is_empty() && state.portals.len() >= MAX_PORTALS_PER_CONN {
        return Err(Error::InvalidQuery {
            message: format!("too many open portals (limit {MAX_PORTALS_PER_CONN})"),
        });
    }

    if !state.statements.contains_key(&stmt_name) {
        return Err(Error::InvalidQuery {
            message: format!("prepared statement {stmt_name:?} does not exist"),
        });
    }

    let expected_params = match &state.statements[&stmt_name].kind {
        StatementKind::Sql { prepared, .. } => prepared.param_count(),
        StatementKind::Empty | StatementKind::Control(_) => 0,
    };
    if num_params != expected_params {
        return Err(Error::InvalidQuery {
            message: format!(
                "bind message supplies {num_params} parameters, but prepared statement \"{stmt_name}\" requires {expected_params}"
            ),
        });
    }

    if num_result_fmts > 1 {
        let bound_preview = BoundStatement::from_kind(&state.statements[&stmt_name].kind);
        let ncols = describe_bound_statement(state, &bound_preview)?.map_or(0, |cols| cols.len());
        if num_result_fmts != ncols {
            return Err(Error::InvalidQuery {
                message: format!(
                    "bind message has {num_result_fmts} result formats but query has {ncols} columns"
                ),
            });
        }
    }

    // A described statement whose catalog changed is described again: a result that differs
    // from its first description fails the Bind.
    {
        let staged_ddl = state.txn.as_ref().is_some_and(|tx| tx.has_staged_ddl());
        let cat_ver = state.current_catalog_version();
        let stale = matches!(
            state.statements.get(&stmt_name),
            Some(StoredStatement {
                kind: StatementKind::Sql {
                    cached_desc,
                    result_shape: Some(_),
                    ..
                },
                ..
            }) if staged_ddl || !matches!(cached_desc, Some((v, _, _)) if *v == cat_ver)
        );
        if stale
            && let Err(Error::Unsupported { message }) =
                describe_statement_with_params(state, &stmt_name)
            && message == RESULT_SHAPE_CHANGED
        {
            return Err(Error::Unsupported { message });
        }
    }

    let mut params = Vec::with_capacity(raw_params.len());
    if !raw_params.is_empty() {
        let staged_ddl = state.txn.as_ref().is_some_and(|tx| tx.has_staged_ddl());
        let cat_ver = state.current_catalog_version();
        let need_describe = staged_ddl
            || matches!(
                state.statements.get(&stmt_name),
                Some(StoredStatement {
                    kind: StatementKind::Sql { cached_desc, .. },
                    ..
                }) if !matches!(cached_desc, Some((v, _, _)) if *v == cat_ver)
            );
        let fresh_inferred: Option<Vec<Option<DataType>>> = if need_describe {
            match describe_statement_with_params(state, &stmt_name) {
                Ok((_, p)) => Some(p),
                Err(Error::Unsupported { message }) if message == RESULT_SHAPE_CHANGED => {
                    return Err(Error::Unsupported { message });
                }
                Err(_) => None,
            }
        } else {
            None
        };
        let (declared_oids, inferred_types): (&[i32], &[Option<DataType>]) =
            match &state.statements[&stmt_name].kind {
                StatementKind::Sql {
                    declared_param_oids,
                    cached_desc: Some((v, param_types, _)),
                    ..
                } if !staged_ddl && *v == cat_ver => {
                    (declared_param_oids.as_slice(), param_types.as_slice())
                }
                StatementKind::Sql {
                    declared_param_oids,
                    ..
                } => (
                    declared_param_oids.as_slice(),
                    fresh_inferred.as_deref().unwrap_or(&[]),
                ),
                _ => (&[], &[]),
            };
        for (idx, raw) in raw_params.iter().enumerate() {
            let fmt = match param_fmts.as_slice() {
                [] => 0,
                [single] => *single,
                many => many.get(idx).copied().unwrap_or(0),
            };
            let oid = declared_oids.get(idx).copied().unwrap_or(0);
            let inferred = inferred_types.get(idx).copied().flatten();
            params.push(decode_param(*raw, fmt, oid, inferred)?);
        }
    }

    let stored_stmt = &state.statements[&stmt_name];
    let bound_stmt = BoundStatement::from_kind(&stored_stmt.kind);
    let stmt_bytes = stored_stmt.approx_bytes;
    let params_bytes: usize = params
        .iter()
        .map(crate::copy::estimate_value_bytes)
        .sum::<usize>()
        .saturating_add(stmt_bytes)
        .saturating_add(portal_name.len())
        .saturating_add(stmt_name.len())
        .saturating_add(result_formats.len() * std::mem::size_of::<i16>());
    let existing_params_bytes: usize = state
        .portals
        .iter()
        .filter(|(k, _)| k.as_str() != portal_name.as_str())
        .map(|(_, p)| p.params_bytes)
        .sum();
    let total_params_bytes = existing_params_bytes.saturating_add(params_bytes);
    if total_params_bytes > MAX_PORTAL_PARAMS_BYTES_PER_CONN {
        return Err(Error::MemoryBudgetExceeded {
            used: total_params_bytes,
            budget: MAX_PORTAL_PARAMS_BYTES_PER_CONN,
        });
    }
    // Drop any previous portal with the same name before reserving for the replacement so
    // replacing the unnamed portal does not temporarily double-charge the pool.
    state.portals.remove(&portal_name);
    let param_mem = match &state.query_pool {
        Some(pool) if params_bytes > 0 => Some(pool.reserve(params_bytes)?),
        _ => None,
    };

    state.portals.insert(
        portal_name,
        StoredPortal {
            bound_stmt,
            params,
            params_bytes,
            result_bytes: 0,
            result_formats,
            executed: None,
            described: None,
            _param_mem: param_mem,
        },
    );
    Ok(())
}

fn handle_describe(stream: &mut ClientStream, state: &mut SessionState, body: &[u8]) -> Result<()> {
    let kind = *body.first().ok_or_else(|| Error::InvalidQuery {
        message: "empty Describe message".to_owned(),
    })?;
    let mut off = 1;
    let name = read_cstr(body, &mut off)?;
    match kind {
        b'S' => {
            if state.txn_aborted {
                let allowed_end = state
                    .statements
                    .get(&name)
                    .is_some_and(|s| s.kind.is_txn_end());
                check_not_aborted(state, allowed_end)?;
            }
            let (param_oids, columns) = describe_statement_cached(state, &name)?;
            write_param_description(stream, &param_oids)
                .map_err(|e| crate::io_err("pgwire_write", e))?;
            match columns {
                Some(cols) => {
                    let text_fmts = vec![0i16; cols.len()];
                    write_row_description(stream, &cols, &text_fmts)
                        .map_err(|e| crate::io_err("pgwire_write", e))?;
                }
                None => write_no_data(stream).map_err(|e| crate::io_err("pgwire_write", e))?,
            }
            Ok(())
        }
        b'P' => {
            let (bound_stmt, result_formats) = state
                .portals
                .get(&name)
                .map(|p| (p.bound_stmt.clone(), p.result_formats.clone()))
                .ok_or_else(|| {
                    if state.txn_aborted {
                        Error::InvalidQuery {
                            message: "current transaction is aborted, commands ignored until end of transaction block".to_owned(),
                        }
                    } else {
                        Error::InvalidQuery {
                            message: format!("portal {name:?} does not exist"),
                        }
                    }
                })?;
            if state.txn_aborted {
                check_not_aborted(state, bound_stmt.is_txn_end())?;
            }
            let columns = describe_bound_statement(state, &bound_stmt)?;
            if let Some(p) = state.portals.get_mut(&name) {
                p.described = columns
                    .as_ref()
                    .map(|cols| cols.iter().map(|(_, t)| *t).collect());
            }
            match columns {
                Some(cols) => {
                    let fmts = resolve_result_formats(&cols, &result_formats);
                    write_row_description(stream, &cols, &fmts)
                        .map_err(|e| crate::io_err("pgwire_write", e))?;
                }
                None => write_no_data(stream).map_err(|e| crate::io_err("pgwire_write", e))?,
            }
            Ok(())
        }
        other => Err(Error::InvalidQuery {
            message: format!("invalid Describe target '{}'", other as char),
        }),
    }
}

fn handle_execute(
    stream: &mut ClientStream,
    state: &mut SessionState,
    runtime: &ServerRuntime,
    body: &[u8],
) -> Result<()> {
    let mut off = 0;
    let portal_name = read_cstr(body, &mut off)?;
    let max_rows = read_i32(body, &mut off)?;
    let max_rows = if max_rows <= 0 {
        usize::MAX
    } else {
        max_rows as usize
    };

    runtime
        .metrics
        .queries_total
        .fetch_add(1, Ordering::Relaxed);

    if state.in_implicit_transaction() && state.cancel_flag.load(Ordering::Acquire) {
        return Err(Error::QueryCancelled {
            reason: "canceling statement due to user request".to_owned(),
        });
    }

    // Take portal out temporarily so we can mutate `state` cleanly, then re-insert if suspended.
    let mut portal = state.portals.remove(&portal_name).ok_or_else(|| {
        if state.txn_aborted {
            Error::InvalidQuery {
                message:
                    "current transaction is aborted, commands ignored until end of transaction block"
                        .to_owned(),
            }
        } else {
            Error::InvalidQuery {
                message: format!("portal {portal_name:?} does not exist"),
            }
        }
    })?;

    #[allow(clippy::disallowed_methods)]
    let stmt_deadline = state.statement_timeout.map(|d| Instant::now() + d);
    if portal.executed.is_none() {
        // Fast streaming path: unbounded Execute (`max_rows == 0`) on a `SELECT` writes `DataRow`
        // batches directly to the wire without materializing the full result set in RAM.
        if max_rows == usize::MAX
            && let BoundStatement::Sql { prepared, .. } = &portal.bound_stmt
            && prepared.is_select()
            && !prepared.is_locking_select()
        {
            let prepared = Arc::clone(prepared);
            let res = stream_prepared_select(
                stream,
                state,
                &prepared,
                &portal.params,
                &portal.result_formats,
                false,
                portal.described.as_deref(),
            );
            if res.is_ok() {
                portal.executed = Some(PortalResult::Completed { is_query: true });
                portal.result_bytes = 0;
                state.portals.insert(portal_name, portal);
            }
            return res;
        }
        if let BoundStatement::Control(ControlCommand::Copy(spec)) = &portal.bound_stmt {
            let spec = spec.clone();
            check_not_aborted(state, false)?;
            if state.txn_mode == TxnMode::None {
                state.begin_implicit_txn()?;
            }
            let res = run_copy_from_stdin(stream, state, &spec, stmt_deadline);
            if res.is_ok() {
                portal.executed = Some(PortalResult::Completed { is_query: false });
                portal.result_bytes = 0;
                state.portals.insert(portal_name, portal);
            }
            return res;
        }
        let exec_res = match &portal.bound_stmt {
            BoundStatement::Empty => Ok(PortalResult::Empty),
            BoundStatement::Control(cmd) => {
                let cmd = cmd.clone();
                execute_control(state, runtime, &cmd, &portal.result_formats, false)
            }
            BoundStatement::Sql { prepared, .. } => {
                let prepared = Arc::clone(prepared);
                execute_prepared_sql(
                    state,
                    &prepared,
                    &portal.params,
                    &portal.result_formats,
                    true,
                    false,
                    stmt_deadline,
                )
            }
        };
        if let (Ok(PortalResult::Rows { rs, .. }), described) = (&exec_res, &portal.described) {
            check_described_shape(described.as_deref(), rs.columns())?;
        }
        match exec_res {
            Ok(res) => portal.executed = Some(res),
            Err(err) => {
                // Only re-insert unexecuted portal if transaction didn't clear portals.
                if !state.txn_aborted {
                    state.portals.insert(portal_name, portal);
                }
                return Err(err);
            }
        }
    }

    let write_deadline = stmt_deadline;
    let mut done = true;
    let mut completed_is_query = false;
    {
        let StoredPortal {
            executed,
            result_bytes,
            ..
        } = &mut portal;
        match executed.as_mut().expect("populated above") {
            PortalResult::Completed { is_query: true } => {
                write_command_complete(stream, "SELECT 0")
                    .map_err(|e| crate::io_err("pgwire_write", e))?;
                completed_is_query = true;
            }
            PortalResult::Completed { is_query: false } => {
                state.portals.insert(portal_name.clone(), portal);
                return Err(Error::InvalidQuery {
                    message: format!("portal \"{portal_name}\" cannot be run"),
                });
            }
            PortalResult::Empty => {
                write_empty_query(stream).map_err(|e| crate::io_err("pgwire_write", e))?;
            }
            PortalResult::Command {
                tag,
                param_statuses,
            } => {
                for (k, v) in param_statuses.iter() {
                    write_param_status(stream, k, v)
                        .map_err(|e| crate::io_err("pgwire_write", e))?;
                }
                write_command_complete(stream, tag)
                    .map_err(|e| crate::io_err("pgwire_write", e))?;
            }
            PortalResult::NoticeAndCommand { code, notice, tag } => {
                write_notice(stream, code, notice).map_err(|e| crate::io_err("pgwire_write", e))?;
                write_command_complete(stream, tag)
                    .map_err(|e| crate::io_err("pgwire_write", e))?;
            }
            PortalResult::Rows {
                rs,
                formats,
                cursor,
                tag,
                mem,
            } => {
                let total = rs.row_count();
                let remaining = total.saturating_sub(*cursor);
                let take = remaining.min(max_rows);
                let will_suspend = *cursor + take < total;
                if will_suspend {
                    let suspended_bytes = estimate_result_set_bytes(rs);
                    let existing_result_bytes: usize =
                        state.portals.values().map(|p| p.result_bytes).sum();
                    let total_result_bytes = existing_result_bytes.saturating_add(suspended_bytes);
                    if total_result_bytes > MAX_PORTAL_RESULT_BYTES_PER_CONN {
                        return Err(Error::MemoryBudgetExceeded {
                            used: total_result_bytes,
                            budget: MAX_PORTAL_RESULT_BYTES_PER_CONN,
                        });
                    }
                    // SQL results already retain their `QueryMemoryPool` reservation in `mem` via
                    // `Statement::keep`; reserve here only for non-SQL control results that suspend.
                    if mem.is_none()
                        && let Some(pool) = &state.query_pool
                    {
                        *mem = Some(pool.reserve(suspended_bytes)?);
                    }
                    *result_bytes = suspended_bytes;
                }
                {
                    let mut guarded = CancelFlagGuard::new(
                        stream,
                        Arc::clone(&state.cancel_flag),
                        write_deadline,
                    );
                    for (idx, row) in rs.rows().skip(*cursor).take(take).enumerate() {
                        check_frame_cancel_or_timeout(&state.cancel_flag, write_deadline, idx)?;
                        write_row_view(&mut *guarded, row, formats, &mut state.row_scratch)
                            .map_err(|e| crate::io_err("pgwire_write", e))?;
                    }
                }
                *cursor += take;
                if will_suspend {
                    done = false;
                } else {
                    write_command_complete(stream, tag)
                        .map_err(|e| crate::io_err("pgwire_write", e))?;
                    completed_is_query = true;
                }
            }
        }
    }

    if !done {
        write_portal_suspended(stream).map_err(|e| crate::io_err("pgwire_write", e))?;
        state.portals.insert(portal_name, portal);
    } else if !matches!(
        portal.bound_stmt,
        BoundStatement::Control(ControlCommand::Commit | ControlCommand::Rollback)
    ) {
        // Retain completed portal (releasing materialized rows/memory) until Close, re-Bind of
        // the unnamed portal, or transaction end — matching PostgreSQL extended-query semantics.
        portal.executed = Some(PortalResult::Completed {
            is_query: completed_is_query,
        });
        portal.result_bytes = 0;
        state.portals.insert(portal_name, portal);
    }
    Ok(())
}

fn handle_close(state: &mut SessionState, body: &[u8]) -> Result<()> {
    let kind = *body.first().ok_or_else(|| Error::InvalidQuery {
        message: "empty Close message".to_owned(),
    })?;
    let mut off = 1;
    let name = read_cstr(body, &mut off)?;
    match kind {
        b'S' => {
            state.remove_statement(&name);
            Ok(())
        }
        b'P' => {
            state.portals.remove(&name);
            Ok(())
        }
        other => Err(Error::InvalidQuery {
            message: format!("invalid Close target '{}'", other as char),
        }),
    }
}

/// Maximum number of semicolon-separated statements allowed in a single Simple Query message.
const MAX_STATEMENTS_PER_SIMPLE_QUERY: usize = 4_096;

/// Splits a SQL string on top-level `;` (respecting `'...'` string literals, `"..."` quoted
/// identifiers, and `--` / `/* */` comments), returning borrowed slices without copying the query.
fn split_statements(sql: &str) -> Result<Vec<&str>> {
    let mut out = Vec::new();
    let bytes = sql.as_bytes();
    let mut i = 0;
    let mut stmt_start = 0;
    let mut has_code = false;
    let mut in_str = false;
    let mut in_ident = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            let ch = sql[i..].chars().next().expect("valid utf8");
            i += ch.len_utf8();
            if b == b'\'' {
                if bytes.get(i) == Some(&b'\'') {
                    i += 1;
                } else {
                    in_str = false;
                }
            }
            continue;
        }
        if in_ident {
            let ch = sql[i..].chars().next().expect("valid utf8");
            i += ch.len_utf8();
            if b == b'"' {
                if bytes.get(i) == Some(&b'"') {
                    i += 1;
                } else {
                    in_ident = false;
                }
            }
            continue;
        }
        if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let mut depth = 1usize;
            i += 2;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if depth > 0 {
                // Forward unterminated block comments so the SQL lexer reports a syntax error.
                has_code = true;
            }
            continue;
        }
        if b == b'\'' {
            in_str = true;
            has_code = true;
            i += 1;
        } else if b == b'"' {
            in_ident = true;
            has_code = true;
            i += 1;
        } else if b == b';' {
            if has_code {
                if out.len() >= MAX_STATEMENTS_PER_SIMPLE_QUERY {
                    return Err(Error::InvalidQuery {
                        message: format!(
                            "simple query exceeds maximum statement count ({MAX_STATEMENTS_PER_SIMPLE_QUERY})"
                        ),
                    });
                }
                let trimmed = sql[stmt_start..i].trim();
                if !trimmed.is_empty() {
                    out.push(trimmed);
                }
            }
            stmt_start = i + 1;
            has_code = false;
            i += 1;
        } else {
            if !b.is_ascii_whitespace() {
                has_code = true;
            }
            let ch = sql[i..].chars().next().expect("valid utf8");
            i += ch.len_utf8();
        }
    }
    if has_code {
        if out.len() >= MAX_STATEMENTS_PER_SIMPLE_QUERY {
            return Err(Error::InvalidQuery {
                message: format!(
                    "simple query exceeds maximum statement count ({MAX_STATEMENTS_PER_SIMPLE_QUERY})"
                ),
            });
        }
        let trimmed = sql[stmt_start..].trim();
        if !trimmed.is_empty() {
            out.push(trimmed);
        }
    }
    Ok(out)
}
