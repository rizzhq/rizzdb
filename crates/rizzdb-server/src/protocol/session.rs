//! Per-connection session state, prepared statements, and portals (`ADR-0110`).

use rizzdb_core::FoldMap;
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rizzdb_core::{CatalogVersion, DataType, Result, Value};
use rizzdb_query::{
    DiscardKind, MemoryReservation, PreparedSql, QueryMemoryPool, ResultSet, SqlSession,
};
use rizzdb_txn::{Engine, Session};

use crate::{CancelSlot, MemoryPressureController, SessionMemoryPool, SessionReservation};

pub(super) const MAX_STATEMENTS_PER_CONN: usize = 256;
/// Maximum estimated memory retained by cached prepared statements per connection (4 MiB).
pub(crate) const MAX_PREPARED_BYTES_PER_CONN: usize = 4 * 1024 * 1024;
pub(super) const MAX_PORTALS_PER_CONN: usize = 64;
/// Maximum total decoded parameter bytes retained across all open portals on a single connection.
pub(crate) const MAX_PORTAL_PARAMS_BYTES_PER_CONN: usize = 16 * 1024 * 1024;
/// Maximum total suspended portal result bytes retained on a single connection.
pub(crate) const MAX_PORTAL_RESULT_BYTES_PER_CONN: usize = 16 * 1024 * 1024;
pub(super) const DEFAULT_FRAME_AND_WRITE_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug)]
pub(super) enum ControlCommand {
    Begin {
        read_only: Option<bool>,
    },
    Commit,
    Rollback,
    Savepoint(String),
    ReleaseSavepoint(String),
    RollbackToSavepoint(String),
    Set {
        param: String,
        value: Option<String>,
        local: bool,
    },
    Reset(Option<String>),
    Show(String),
    ShowAll,
    Deallocate(Option<String>),
    Prepare(rizzdb_query::ParsedPrepare),
    Execute(rizzdb_query::ParsedExecute),
    Discard(DiscardKind),
    CloseAll,
    Copy(crate::copy::CopySpec),
    Backup(String),
    Verify,
}

impl ControlCommand {
    pub(super) fn is_txn_end(&self) -> bool {
        matches!(
            self,
            Self::Commit | Self::Rollback | Self::RollbackToSavepoint(_)
        )
    }

    /// Returns `true` for session cleanup / transaction-ending control commands that MUST still
    /// be admitted under High/Critical memory pressure so sessions can release locks and memory.
    pub(super) fn bypasses_memory_pressure(&self) -> bool {
        matches!(
            self,
            Self::Commit
                | Self::Rollback
                | Self::RollbackToSavepoint(_)
                | Self::ReleaseSavepoint(_)
                | Self::Deallocate(_)
                | Self::Discard(_)
                | Self::CloseAll
        )
    }
}

pub(super) enum StatementKind {
    Empty,
    Control(ControlCommand),
    Sql {
        prepared: Arc<PreparedSql>,
        declared_param_oids: Vec<i32>,
        /// Cached `(bind_env, param_types, desc)` to avoid re-binding on every Bind/Describe
        /// while invalidating on DDL, `SET TimeZone`, or `SET search_path`
        /// (`docs/internals/server-and-security.md`).
        cached_desc: Option<(
            rizzdb_query::BindEnvKey,
            Vec<Option<DataType>>,
            StatementDesc,
        )>,
        /// The result column types of the statement's first description: a later description
        /// that differs (DDL changed the result) fails instead of sending rows a client
        /// decodes with the description it already has, as in PostgreSQL.
        result_shape: Option<Vec<DataType>>,
    },
}

impl StatementKind {
    pub(super) fn is_txn_end(&self) -> bool {
        matches!(self, Self::Control(cmd) if cmd.is_txn_end())
    }
}

pub(super) struct StoredStatement {
    pub(super) kind: StatementKind,
    pub(super) approx_bytes: usize,
    pub(super) cached_desc_bytes: usize,
    pub(super) stmt_mem: Option<SessionReservation>,
}

pub(super) type StatementDesc = (Vec<i32>, Option<Vec<(String, DataType)>>);

/// The error of a prepared statement whose result columns changed since it was first described.
pub(super) const RESULT_SHAPE_CHANGED: &str = "cached plan must not change result type";

pub(super) enum PortalResult {
    Rows {
        rs: ResultSet,
        formats: Vec<i16>,
        cursor: usize,
        tag: String,
        enums: crate::wire::EnumSnapshot,
        /// Memory reservation held against `QueryMemoryPool` for `rs` during execution/emission.
        mem: Option<MemoryReservation>,
        /// Budget-scaled session reservation held across portal suspension (adopting `mem` when
        /// present so `QueryMemoryPool` is never double-charged).
        session_mem: Option<SessionReservation>,
    },
    /// Demand-driven pull-based streaming portal (`docs/internals/server-and-security.md`).
    Streaming(Box<super::portal_stream::StreamingPortal>),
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
    pub(super) fn command(tag: impl Into<String>) -> Self {
        Self::Command {
            tag: tag.into(),
            param_statuses: Vec::new(),
        }
    }
}

/// Snapshot of the statement bound into a portal so re-parsing `""` or overwriting/closing a
/// prepared statement name cannot redirect or invalidate an already-bound portal.
#[derive(Clone)]
pub(super) enum BoundStatement {
    Empty,
    Control(ControlCommand),
    Sql {
        prepared: Arc<PreparedSql>,
        declared_param_oids: Vec<i32>,
    },
}

impl BoundStatement {
    pub(super) fn from_kind(kind: &StatementKind) -> Self {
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

    pub(super) fn is_txn_end(&self) -> bool {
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

pub(super) struct StoredPortal {
    pub(super) stmt_name: String,
    pub(super) bound_stmt: BoundStatement,
    pub(super) params: Arc<[Value]>,
    pub(super) params_bytes: usize,
    pub(super) result_bytes: usize,
    pub(super) result_formats: Vec<i16>,
    /// Populated lazily on first `Execute` (or resumed across `PortalSuspended` batches).
    pub(super) executed: Option<PortalResult>,
    /// The column types a `Describe` of the portal sent; its rows must have them.
    pub(super) described: Option<Vec<DataType>>,
    /// Session memory reservation held for decoded `params`, detached AST, and `described` shape
    /// from `Bind`/`Describe` until drop.
    pub(super) _param_mem: Option<SessionReservation>,
}

pub(super) struct SessionState {
    pub(super) pid: u32,
    pub(super) session: Session,
    pub(super) engine: Arc<Engine>,
    pub(super) query_pool: Option<Arc<QueryMemoryPool>>,
    pub(super) session_pool: Arc<SessionMemoryPool>,
    pub(super) pressure: Arc<MemoryPressureController>,
    pub(super) sql: SqlSession,
    pub(super) statements: FoldMap<String, StoredStatement>,
    pub(super) statements_bytes: usize,
    pub(super) portals: FoldMap<String, StoredPortal>,
    /// Reusable per-row wire encoding buffer.
    pub(super) row_scratch: Vec<u8>,
    /// Inside an Extended Query pipeline: ignore messages until `Sync` after an error.
    pub(super) skip_until_sync: bool,
    /// Per-connection cancellation flag set by PostgreSQL `CancelRequest` or watchdog.
    pub(super) cancel_flag: Arc<AtomicBool>,
    /// Typed cancellation slot pairing `cancel_flag` with [`crate::CancelReason`].
    pub(super) cancel_slot: CancelSlot,
    /// Server shutdown flag.
    pub(super) shutdown: Arc<AtomicBool>,
    /// Server-enforced cooperative statement timeout ceiling (`ServerConfig::statement_timeout`).
    pub(super) max_statement_timeout: Option<Duration>,
    /// Per-frame socket read timeout used by COPY-IN streaming.
    pub(super) frame_timeout: Duration,
    /// Whether SQL `CHECKPOINT` / `COMPACT` / `VERIFY` / `BACKUP` are permitted over this wire
    /// session (`docs/internals/storage-and-wal.md`, `ADR-0105`).
    pub(super) allow_maintenance: bool,
    /// Cloned non-blocking TCP handle for peer-disconnect detection during long queries.
    pub(super) disconnect_tcp: Option<Arc<TcpStream>>,
}

impl SessionState {
    /// Binding environment key at a specific `catalog_version`, combined with the session's
    /// active `TimeZone` and parsed `search_path`.
    pub(super) fn bind_env_at(&self, catalog_version: CatalogVersion) -> rizzdb_query::BindEnvKey {
        rizzdb_query::BindEnvKey {
            catalog_version,
            time_zone: self.sql.gucs().time_zone().clone(),
            search_path: Arc::from(rizzdb_query::parse_search_path(
                self.sql.gucs().search_path(),
            )),
        }
    }

    /// Current binding environment key (`catalog_version`, `time_zone`, parsed `search_path`)
    /// governing prepared-statement description cache validity.
    pub(super) fn current_bind_env(&self) -> rizzdb_query::BindEnvKey {
        self.bind_env_at(self.current_catalog_version())
    }

    /// Total retained session bytes held by this connection across prepared statements, portal
    /// parameters/detached ASTs, and suspended portal results.
    pub(super) fn total_session_bytes(&self) -> usize {
        let portal_bytes: usize = self
            .portals
            .values()
            .map(|p| p.params_bytes.saturating_add(p.result_bytes))
            .sum();
        self.statements_bytes.saturating_add(portal_bytes)
    }

    /// Effective per-statement timeout combining the session's transactional `statement_timeout`
    /// GUC with the server-enforced `max_statement_timeout` ceiling (`min`, `ADR-0105`).
    pub(super) fn effective_statement_timeout(&self) -> Option<Duration> {
        match (
            self.sql.gucs().statement_timeout(),
            self.max_statement_timeout,
        ) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    pub(super) fn insert_statement(&mut self, name: String, stmt: StoredStatement) {
        let added = stmt.approx_bytes;
        if let Some(prev) = self.statements.insert(name, stmt) {
            self.statements_bytes = self.statements_bytes.saturating_sub(prev.approx_bytes);
        }
        self.statements_bytes = self.statements_bytes.saturating_add(added);
    }

    pub(super) fn remove_statement(&mut self, name: &str) -> bool {
        if let Some(prev) = self.statements.remove(name) {
            self.statements_bytes = self.statements_bytes.saturating_sub(prev.approx_bytes);
            true
        } else {
            false
        }
    }

    pub(super) fn clear_statements(&mut self) {
        self.statements.clear();
        self.statements_bytes = 0;
    }

    pub(super) fn in_explicit_block(&self) -> bool {
        self.sql.is_explicit_block()
    }

    pub(super) fn in_implicit_transaction(&self) -> bool {
        self.sql.is_implicit()
    }

    pub(super) fn in_transaction(&self) -> bool {
        self.sql.in_transaction()
    }

    /// Commits an active implicit transaction at the end of a Simple Query message or at an
    /// Extended Query `Sync` boundary, and closes any non-explicit-transaction portals so
    /// suspended portals cannot outlive `Sync` outside `BEGIN`. Always leaves the session outside
    /// `TxnBlockState::Implicit`.
    pub(super) fn finish_implicit_txn(&mut self) -> Result<()> {
        if self.sql.is_explicit_block() {
            return Ok(());
        }
        self.portals.clear();
        if !self.sql.is_implicit() {
            return Ok(());
        }
        let cancelled = self.cancel_flag.swap(false, Ordering::AcqRel);
        let res = self.sql.finish_implicit(cancelled);
        if res.is_ok() {
            self.cancel_slot.reset();
        }
        res
    }

    pub(super) fn current_catalog_version(&self) -> CatalogVersion {
        self.sql.current_catalog_version()
    }

    pub(super) fn ready_status(&self) -> u8 {
        self.sql.ready_status()
    }

    pub(super) fn mark_error(&mut self) {
        self.sql.mark_error();
        self.portals.clear();
    }
}

// Network connection timeouts sit outside the deterministic engine core (ADR-0011).
