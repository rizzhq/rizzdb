//! Standalone PostgreSQL v3.0 wire protocol server with Extended Query (`Parse`/`Bind`/`Describe`/
//! `Execute`/`Close`/`Flush`/`Sync`), authentication, TLS (`rustls`), connection and
//! idle-in-transaction timeouts, gated online `BACKUP`, and an HTTP metrics endpoint.
//!
//! Each client connection owns a `rizzdb_txn::Session`. Disconnecting or hitting the
//! idle-in-transaction timeout rolls back any open transaction and releases its MVCC snapshot pin
//! immediately.

#![deny(clippy::expect_used)]

mod clock;
mod copy;
mod poll_io;
mod pressure;
mod protocol;
mod reactor;
mod scram;
mod session_pool;
mod system;
#[cfg(kani)]
mod verify_kani;
mod wire;

pub use pressure::{
    CancelReason, MemoryPressureConfig, MemoryPressureSample, MemoryPressureSnapshot,
    PressureLevel, PressureSampleProvider,
};
pub(crate) use pressure::{CancelSlot, MemoryPressureController, WatchdogThread};
pub(crate) use session_pool::{SessionMemoryPool, SessionPoolSlot, SessionReservation};
pub use system::{
    AutoSizedDefaults, MemorySource, ProcessSnapshot, ResourceLimits, StorageSnapshot,
};

use std::fmt::Write as _;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use poll_io::WakeLatch;
use rizzdb::{Database, DatabaseMetrics};
use rizzdb_core::{Error, Result};
use rizzdb_query::QueryMemoryPool;
use rizzdb_txn::Engine;
#[cfg(feature = "tls")]
use rustls::ServerConfig as RustlsServerConfig;
#[cfg(feature = "tls")]
use rustls_pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
#[cfg(feature = "tls")]
pub use wire::{TLS_CONN_ESTIMATED_BYTES, TrackedTlsConn};

/// Default cap on concurrent authenticated client connections for [`ServerConfig::default`].
pub const DEFAULT_MAX_CONNECTIONS: usize = 128;
/// Default cap on concurrent pre-authentication / handshake connections for [`ServerConfig::default`].
pub const DEFAULT_MAX_PRE_AUTH_CONNECTIONS: usize = 32;
/// Maximum duration allowed for startup, TLS upgrade, and authentication before disconnecting.
pub const DEFAULT_AUTH_TIMEOUT: Duration = Duration::from_secs(10);
/// Default idle connection timeout for [`ServerConfig::default`] (1 hour).
pub const DEFAULT_CONNECTION_TIMEOUT: Duration = Duration::from_secs(3600);
/// Default idle-in-transaction timeout for [`ServerConfig::default`] (5 minutes).
pub const DEFAULT_IDLE_IN_TRANSACTION_TIMEOUT: Duration = Duration::from_secs(300);
/// Default cooperative statement timeout for [`ServerConfig::default`].
pub const DEFAULT_STATEMENT_TIMEOUT: Duration = Duration::from_secs(30);
/// Default shared query memory limit for [`ServerConfig::default`] (32 MiB, matching the
/// default 256 MiB engine `memory_budget` `MemoryClass::Query` share; `ADR-0113`).
pub const DEFAULT_QUERY_MEMORY_LIMIT: usize = 32 * 1024 * 1024;
/// Default graceful `SIGTERM` drain window for [`ServerConfig::default`] (30 seconds).
pub const DEFAULT_SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(30);

/// PostgreSQL wire authentication method for [`AuthConfig`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AuthMethod {
    /// RFC 5802 / RFC 7677 PostgreSQL `SCRAM-SHA-256` challenge-response authentication (default).
    #[default]
    ScramSha256,
    /// Legacy PostgreSQL `AuthenticationCleartextPassword` (only recommended over TLS).
    Cleartext,
}

/// Password authentication settings for [`ServerConfig`].
#[derive(Clone)]
pub struct AuthConfig {
    /// Optional required PostgreSQL username (`None` accepts any username with the right password).
    pub user: Option<String>,
    /// Required password (verified via `SCRAM-SHA-256` by default, or constant-time cleartext).
    pub password: String,
    /// Wire authentication method (defaults to [`AuthMethod::ScramSha256`]).
    pub method: AuthMethod,
}

impl std::fmt::Debug for AuthConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthConfig")
            .field("user", &self.user)
            .field("password", &"[REDACTED]")
            .field("method", &self.method)
            .finish()
    }
}

impl AuthConfig {
    /// Creates a `SCRAM-SHA-256` authentication config.
    pub fn scram_sha256(user: Option<String>, password: impl Into<String>) -> Self {
        Self {
            user,
            password: password.into(),
            method: AuthMethod::ScramSha256,
        }
    }

    /// Creates a legacy cleartext password authentication config.
    pub fn cleartext(user: Option<String>, password: impl Into<String>) -> Self {
        Self {
            user,
            password: password.into(),
            method: AuthMethod::Cleartext,
        }
    }
}

/// TLS certificate and policy for [`ServerConfig`].
#[derive(Clone)]
pub struct TlsConfig {
    /// PEM-encoded certificate chain.
    pub cert_pem: Vec<u8>,
    /// PEM-encoded private key (PKCS#8, PKCS#1, or SEC1).
    pub key_pem: Vec<u8>,
    /// When `true`, reject clients that send a plaintext startup without upgrading via `SSLRequest`.
    pub require_tls: bool,
}

impl std::fmt::Debug for TlsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TlsConfig")
            .field("cert_pem_len", &self.cert_pem.len())
            .field("key_pem", &"[REDACTED]")
            .field("require_tls", &self.require_tls)
            .finish()
    }
}

impl TlsConfig {
    /// Loads a PEM certificate chain and private key from disk.
    // TLS credentials are loaded once at the server network boundary, outside the engine VFS
    // (ADR-0011).
    #[allow(clippy::disallowed_methods)]
    pub fn from_pem_files(
        cert_path: impl AsRef<Path>,
        key_path: impl AsRef<Path>,
        require_tls: bool,
    ) -> Result<Self> {
        let cert_pem = std::fs::read(cert_path.as_ref()).map_err(|e| io_err("read_tls_cert", e))?;
        let key_pem = std::fs::read(key_path.as_ref()).map_err(|e| io_err("read_tls_key", e))?;
        Ok(Self {
            cert_pem,
            key_pem,
            require_tls,
        })
    }

    #[cfg(feature = "tls")]
    fn build_rustls(&self) -> Result<(Arc<RustlsServerConfig>, Option<[u8; 32]>)> {
        let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(&self.cert_pem)
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| Error::InvalidValue {
                message: format!("invalid TLS certificate PEM: {e}"),
            })?;
        if certs.is_empty() {
            return Err(Error::InvalidValue {
                message: "TLS certificate PEM contains no certificates".to_owned(),
            });
        }
        let cert_hash = scram::tls_server_end_point_hash(certs[0].as_ref());
        let key =
            PrivateKeyDer::from_pem_slice(&self.key_pem).map_err(|e| Error::InvalidValue {
                message: format!("invalid TLS private key PEM: {e}"),
            })?;
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let cfg = RustlsServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| Error::InvalidValue {
                message: format!("TLS protocol config error: {e}"),
            })?
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .map_err(|e| Error::InvalidValue {
                message: format!("TLS server config error: {e}"),
            })?;
        Ok((Arc::new(cfg), cert_hash))
    }
}

/// Configuration for [`Server`].
#[derive(Clone)]
pub struct ServerConfig {
    /// Socket address to bind (e.g. `"127.0.0.1:5432"` or `"127.0.0.1:0"` for an ephemeral port).
    pub listen_addr: String,
    /// Optional primary read-write password authentication (`SCRAM-SHA-256` by default).
    pub auth: Option<AuthConfig>,
    /// Optional engine-enforced read-only principal authentication (`ADR-0105`).
    ///
    /// When configured, requires `auth` to also be configured with an explicit distinct username
    /// and matching [`AuthMethod`]. Connections authenticating as `readonly_auth` are permanently
    /// latched to read-only mode (`default_transaction_read_only = on`, `allow_maintenance =
    /// false`, rejecting all writes, DDL, locking selects, sequence advances, maintenance commands,
    /// and attempts to enable read-write transactions).
    pub readonly_auth: Option<AuthConfig>,
    /// Optional TLS configuration (`SSLRequest` -> `'S'`).
    pub tls: Option<TlsConfig>,
    /// Optional idle connection timeout (disconnects inactive clients; defaults to
    /// [`DEFAULT_CONNECTION_TIMEOUT`]; `None` = unlimited).
    pub connection_timeout: Option<Duration>,
    /// Optional idle-in-transaction timeout (rolls back stalled transactions to free GC pins;
    /// defaults to [`DEFAULT_IDLE_IN_TRANSACTION_TIMEOUT`]; `None` = unlimited).
    pub idle_in_transaction_timeout: Option<Duration>,
    /// Optional HTTP metrics endpoint address (serves `/metrics`, `/metrics.json`, `/healthz`).
    pub metrics_addr: Option<String>,
    /// Optional cap on concurrent authenticated client connections (defaults to
    /// [`DEFAULT_MAX_CONNECTIONS`]; `None` = unlimited).
    pub max_connections: Option<usize>,
    /// Optional cap on concurrent pre-authentication / handshake connections (defaults to
    /// [`DEFAULT_MAX_PRE_AUTH_CONNECTIONS`]; `None` = unlimited). Keeps unauthenticated slow
    /// handshakes from consuming authenticated session slots.
    pub max_pre_auth_connections: Option<usize>,
    /// Optional cooperative statement timeout for wire queries (defaults to
    /// [`DEFAULT_STATEMENT_TIMEOUT`]; combined with `DatabaseConfig::statement_timeout` via min).
    pub statement_timeout: Option<Duration>,
    /// Optional shared query memory limit for wire queries when `DatabaseConfig::query_memory_limit`
    /// is unset (defaults to [`DEFAULT_QUERY_MEMORY_LIMIT`]; `None` = unlimited).
    pub query_memory_limit: Option<usize>,
    /// Optional global session memory cap across all open connections (prepared statements,
    /// portal parameters/detached ASTs, suspended portal results, and in-flight wire frames).
    /// When `None`, auto-scales from `MemoryManager` (`min(query_cap / 2, total_budget / 8)`,
    /// clamped to `[64 KiB, 256 MiB]` and never exceeding `query_cap`).
    pub session_memory_limit: Option<usize>,
    /// Optional root directory allowing online `BACKUP TO '<path>'` over `pgwire`.
    ///
    /// Defaults to `None` (disabled over the wire). Executing `BACKUP TO` requires **both**
    /// `allow_maintenance: true` (else SQLSTATE `42501`) and `backup_root: Some(...)` (else
    /// SQLSTATE `0A000`). On Unix, backup targets are traversed component-wise via `openat`
    /// (`O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`) and `mkdirat` rooted at `backup_root`'s open
    /// directory descriptor, rejecting traversal, escaping paths, and symlinks atomically.
    pub backup_root: Option<PathBuf>,
    /// Whether SQL `CHECKPOINT`, `COMPACT [TABLE] <name>`, `VERIFY DATABASE`, and `BACKUP TO`
    /// are allowed over `pgwire` (`docs/internals/storage-and-wal.md`, `ADR-0105`).
    ///
    /// Defaults to `false` so unprivileged wire clients cannot trigger repeated flushes,
    /// full-table compaction rewrites, integrity scans, or online backups. When `false`,
    /// executing these statements over Simple or Extended Query fails with PostgreSQL SQLSTATE
    /// `42501` (`insufficient_privilege`). `BACKUP TO` additionally requires `backup_root`.
    pub allow_maintenance: bool,
    /// Maximum duration [`ServerHandle::shutdown`] waits for in-flight queries and transactions
    /// to complete during two-phase graceful drain before cancelling remaining sessions
    /// (`ADR-0110`, defaults to [`DEFAULT_SHUTDOWN_DRAIN_TIMEOUT`]).
    pub shutdown_drain_timeout: Duration,
    /// Optional process-wide live allocated-bytes hook (e.g. `CountingAlloc::live()` in
    /// `rizzdb-server`), wired into the engine's `MemoryManager` for `rizzdb_memory_untracked_bytes`
    /// drift telemetry and soft admission control (`ADR-0113`).
    pub process_allocated_bytes: Option<rizzdb_core::ProcessAllocatedHook>,
    /// Optional soft admission-control ceiling on live process-wide allocated bytes (`ADR-0113`).
    /// When set alongside `process_allocated_bytes`, bounded reservations trigger cache reclaim
    /// and then reject cleanly with SQLSTATE `53200` before crossing this ceiling; also auto-wires
    /// the background memory-pressure watchdog when `memory_pressure` is `None` (`docs/internals/memory-and-io.md`).
    pub soft_memory_limit_bytes: Option<u64>,
    /// Optional explicit memory-pressure watchdog configuration (`docs/internals/memory-and-io.md`). When `None` and
    /// `soft_memory_limit_bytes` is `Some(limit)`, defaults to
    /// [`MemoryPressureConfig::from_soft_limit`].
    pub memory_pressure: Option<MemoryPressureConfig>,
    /// Optional database directory path for disk headroom (`statvfs`) and DB file footprint
    /// metrics on `/metrics` and `/metrics.json` (`docs/internals/memory-and-io.md`).
    pub data_dir: Option<PathBuf>,
    /// Optional pre-probed container/host resource limits (`docs/internals/memory-and-io.md`). When `None`,
    /// [`Server::start`] probes the OS once at startup.
    pub resource_limits: Option<ResourceLimits>,
}

impl std::fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerConfig")
            .field("listen_addr", &self.listen_addr)
            .field("auth", &self.auth)
            .field("readonly_auth", &self.readonly_auth)
            .field("tls", &self.tls)
            .field("connection_timeout", &self.connection_timeout)
            .field(
                "idle_in_transaction_timeout",
                &self.idle_in_transaction_timeout,
            )
            .field("metrics_addr", &self.metrics_addr)
            .field("max_connections", &self.max_connections)
            .field("max_pre_auth_connections", &self.max_pre_auth_connections)
            .field("statement_timeout", &self.statement_timeout)
            .field("query_memory_limit", &self.query_memory_limit)
            .field("session_memory_limit", &self.session_memory_limit)
            .field("backup_root", &self.backup_root)
            .field("allow_maintenance", &self.allow_maintenance)
            .field("shutdown_drain_timeout", &self.shutdown_drain_timeout)
            .field(
                "process_allocated_bytes",
                &self.process_allocated_bytes.is_some(),
            )
            .field("soft_memory_limit_bytes", &self.soft_memory_limit_bytes)
            .field("memory_pressure", &self.memory_pressure)
            .field("data_dir", &self.data_dir)
            .field("resource_limits", &self.resource_limits)
            .finish()
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            listen_addr: "127.0.0.1:5432".to_owned(),
            auth: None,
            readonly_auth: None,
            tls: None,
            connection_timeout: Some(DEFAULT_CONNECTION_TIMEOUT),
            idle_in_transaction_timeout: Some(DEFAULT_IDLE_IN_TRANSACTION_TIMEOUT),
            metrics_addr: None,
            max_connections: Some(DEFAULT_MAX_CONNECTIONS),
            max_pre_auth_connections: Some(DEFAULT_MAX_PRE_AUTH_CONNECTIONS),
            statement_timeout: Some(DEFAULT_STATEMENT_TIMEOUT),
            query_memory_limit: Some(DEFAULT_QUERY_MEMORY_LIMIT),
            session_memory_limit: None,
            backup_root: None,
            allow_maintenance: false,
            shutdown_drain_timeout: DEFAULT_SHUTDOWN_DRAIN_TIMEOUT,
            process_allocated_bytes: None,
            soft_memory_limit_bytes: None,
            memory_pressure: None,
            data_dir: None,
            resource_limits: None,
        }
    }
}

/// Lifecycle phase for two-phase graceful shutdown (`ADR-0110`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum ShutdownPhase {
    Running = 0,
    Draining = 1,
    ShuttingDown = 2,
}

/// Server-level live counters exposed alongside [`DatabaseMetrics`] on the metrics endpoint.
#[derive(Debug, Default)]
pub struct ServerMetrics {
    /// Currently open authenticated client connections.
    pub connections_active: AtomicUsize,
    /// Currently open pre-authentication / handshake connections.
    pub pre_auth_active: AtomicUsize,
    /// Total client connections accepted since server start.
    pub connections_total: AtomicU64,
    /// Connections rejected due to authentication or TLS policy failure.
    pub auth_failures: AtomicU64,
    /// Connections rejected due to `max_connections` or `max_pre_auth_connections`.
    pub connections_rejected: AtomicU64,
    /// Connections terminated due to `connection_timeout`.
    pub connection_timeouts: AtomicU64,
    /// Connections terminated due to `idle_in_transaction_timeout`.
    pub idle_txn_timeouts: AtomicU64,
    /// Total SQL statements executed over the wire.
    pub queries_total: AtomicU64,
    /// Transient `accept()` errors retried without terminating the listener.
    pub accept_errors: AtomicU64,
}

/// Snapshot of [`ServerMetrics`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ServerMetricsSnapshot {
    /// Currently open authenticated client connections.
    pub connections_active: u64,
    /// Total client connections accepted since server start.
    pub connections_total: u64,
    /// Connections rejected due to authentication or TLS policy failure.
    pub auth_failures: u64,
    /// Connections rejected due to `max_connections` or `max_pre_auth_connections`.
    pub connections_rejected: u64,
    /// Connections terminated due to `connection_timeout`.
    pub connection_timeouts: u64,
    /// Connections terminated due to `idle_in_transaction_timeout`.
    pub idle_txn_timeouts: u64,
    /// Total SQL statements executed over the wire.
    pub queries_total: u64,
    /// Transient `accept()` errors retried without terminating the listener.
    pub accept_errors: u64,
}

impl ServerMetrics {
    /// Captures a point-in-time snapshot of the server counters.
    pub fn snapshot(&self) -> ServerMetricsSnapshot {
        ServerMetricsSnapshot {
            connections_active: self.connections_active.load(Ordering::Relaxed) as u64,
            connections_total: self.connections_total.load(Ordering::Relaxed),
            auth_failures: self.auth_failures.load(Ordering::Relaxed),
            connections_rejected: self.connections_rejected.load(Ordering::Relaxed),
            connection_timeouts: self.connection_timeouts.load(Ordering::Relaxed),
            idle_txn_timeouts: self.idle_txn_timeouts.load(Ordering::Relaxed),
            queries_total: self.queries_total.load(Ordering::Relaxed),
            accept_errors: self.accept_errors.load(Ordering::Relaxed),
        }
    }
}

/// RAII guard holding one pre-authentication handshake slot.
pub(crate) struct PreAuthGuard(Arc<ServerRuntime>);

impl Drop for PreAuthGuard {
    fn drop(&mut self) {
        self.0
            .metrics
            .pre_auth_active
            .fetch_sub(1, Ordering::AcqRel);
    }
}

/// RAII guard holding one authenticated client connection slot.
pub(crate) struct ActiveConnGuard(Arc<ServerRuntime>);

impl Drop for ActiveConnGuard {
    fn drop(&mut self) {
        let prev = self
            .0
            .metrics
            .connections_active
            .fetch_sub(1, Ordering::AcqRel);
        if prev == 1 {
            let _g = self.0.active_zero_mu.lock();
            self.0.active_zero_cv.notify_all();
        }
    }
}

/// Capability mode bound to an authenticated PostgreSQL wire session (`ADR-0105`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PrincipalMode {
    /// Primary read-write principal.
    ReadWrite,
    /// Immutable engine-enforced read-only principal (`ServerConfig::readonly_auth`).
    ReadOnly,
}

pub(crate) struct ScramPrincipal {
    pub(crate) mode: PrincipalMode,
    pub(crate) user_digest: Option<[u8; 32]>,
    pub(crate) verifier: Arc<scram::ScramVerifier>,
}

pub(crate) struct CleartextPrincipal {
    pub(crate) mode: PrincipalMode,
    pub(crate) user_digest: Option<[u8; 32]>,
    pub(crate) password_digest: [u8; 32],
}

/// Runtime authentication state held by [`ServerRuntime`].
///
/// Plaintext passwords from [`AuthConfig`] are dropped immediately once derived into a
/// [`scram::ScramVerifier`] or SHA-256 digest so they are never retained in long-lived server
/// memory and per-request comparisons never leak expected credential length (`docs/internals/server-and-security.md`).
pub(crate) enum RuntimeAuth {
    ScramSha256 { principals: Vec<ScramPrincipal> },
    Cleartext { principals: Vec<CleartextPrincipal> },
}

impl RuntimeAuth {
    pub(crate) fn from_configs(primary: AuthConfig, readonly: Option<AuthConfig>) -> Self {
        let method = primary.method;
        let mut entries = Vec::with_capacity(2);
        entries.push((PrincipalMode::ReadWrite, primary));
        if let Some(ro) = readonly {
            debug_assert_eq!(ro.method, method);
            entries.push((PrincipalMode::ReadOnly, ro));
        }
        match method {
            AuthMethod::ScramSha256 => {
                let principals = entries
                    .into_iter()
                    .map(|(mode, cfg)| {
                        let AuthConfig { user, password, .. } = cfg;
                        let user_digest = user.as_deref().map(|u| scram::sha256(u.as_bytes()));
                        let verifier = Arc::new(scram::ScramVerifier::from_password(&password));
                        drop(password);
                        ScramPrincipal {
                            mode,
                            user_digest,
                            verifier,
                        }
                    })
                    .collect();
                Self::ScramSha256 { principals }
            }
            AuthMethod::Cleartext => {
                let principals = entries
                    .into_iter()
                    .map(|(mode, cfg)| {
                        let AuthConfig { user, password, .. } = cfg;
                        let user_digest = user.as_deref().map(|u| scram::sha256(u.as_bytes()));
                        let password_digest = scram::sha256(password.as_bytes());
                        drop(password);
                        CleartextPrincipal {
                            mode,
                            user_digest,
                            password_digest,
                        }
                    })
                    .collect();
                Self::Cleartext { principals }
            }
        }
    }
}

pub(crate) struct ServerRuntime {
    pub(crate) engine: Arc<Engine>,
    pub(crate) query_pool: Option<Arc<QueryMemoryPool>>,
    pub(crate) session_pool: Arc<SessionMemoryPool>,
    pub(crate) shutdown: Arc<AtomicBool>,
    pub(crate) phase: AtomicU8,
    pub(crate) drain_wake: Arc<WakeLatch>,
    pub(crate) shutdown_wake: Arc<WakeLatch>,
    pub(crate) active_zero_mu: Mutex<()>,
    pub(crate) active_zero_cv: Condvar,
    pub(crate) auth: Option<RuntimeAuth>,
    #[cfg(feature = "tls")]
    pub(crate) tls_config: Option<Arc<RustlsServerConfig>>,
    pub(crate) tls_cert_hash: Option<[u8; 32]>,
    pub(crate) require_tls: bool,
    pub(crate) connection_timeout: Option<Duration>,
    pub(crate) idle_in_transaction_timeout: Option<Duration>,
    pub(crate) statement_timeout: Option<Duration>,
    pub(crate) max_connections: Option<usize>,
    pub(crate) max_pre_auth_connections: Option<usize>,
    pub(crate) backup_root: Option<PathBuf>,
    pub(crate) allow_maintenance: bool,
    pub(crate) active_cancels: Mutex<rizzdb_core::FxMap<u32, (u32, CancelSlot)>>,
    pub(crate) streaming_portals: Arc<AtomicUsize>,
    pub(crate) metrics: ServerMetrics,
    pub(crate) pressure: Arc<MemoryPressureController>,
    pub(crate) system: Arc<system::SystemTelemetry>,
}

impl ServerRuntime {
    pub(crate) fn phase(&self) -> ShutdownPhase {
        match self.phase.load(Ordering::Acquire) {
            0 => ShutdownPhase::Running,
            1 => ShutdownPhase::Draining,
            _ => ShutdownPhase::ShuttingDown,
        }
    }

    pub(crate) fn is_shutting_down(&self) -> bool {
        self.shutdown.load(Ordering::Acquire) || self.phase() == ShutdownPhase::ShuttingDown
    }

    pub(crate) fn is_active_full(&self) -> bool {
        self.max_connections
            .is_some_and(|cap| self.metrics.connections_active.load(Ordering::Acquire) >= cap)
    }

    /// Enters `ShutdownPhase::Draining`, waking idle connections immediately and waiting up to
    /// `drain_timeout` for active sessions to finish cleanly (`ADR-0110`).
    pub(crate) fn drain_active(&self, drain_timeout: Duration) {
        let _ = self.phase.compare_exchange(
            ShutdownPhase::Running as u8,
            ShutdownPhase::Draining as u8,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        self.drain_wake.signal();
        if drain_timeout.is_zero() {
            return;
        }
        let deadline = crate::clock::deadline(drain_timeout);
        let Ok(mut guard) = self.active_zero_mu.lock() else {
            return;
        };
        while self.metrics.connections_active.load(Ordering::Acquire) > 0
            && !self.is_shutting_down()
        {
            let now = crate::clock::now();
            if now >= deadline {
                break;
            }
            let rem = deadline.saturating_duration_since(now);
            let Ok((g, _)) = self.active_zero_cv.wait_timeout(guard, rem) else {
                break;
            };
            guard = g;
        }
    }

    /// Enters `ShutdownPhase::ShuttingDown`: sets `shutdown = true`, cancels all in-flight
    /// queries/maintenance commands, and wakes the reactor and every connection thread.
    pub(crate) fn escalate_fast_shutdown(&self) {
        self.phase
            .store(ShutdownPhase::ShuttingDown as u8, Ordering::Release);
        self.shutdown.store(true, Ordering::Release);
        if let Ok(map) = self.active_cancels.lock() {
            for (_, slot) in map.values() {
                slot.trigger(CancelReason::UserRequest);
            }
        }
        self.drain_wake.signal();
        self.shutdown_wake.signal();
        let _g = self.active_zero_mu.lock();
        self.active_zero_cv.notify_all();
    }

    pub(crate) fn try_acquire_pre_auth(self: &Arc<Self>) -> Option<PreAuthGuard> {
        let mut cur = self.metrics.pre_auth_active.load(Ordering::Acquire);
        loop {
            if let Some(cap) = self.max_pre_auth_connections
                && cur >= cap
            {
                return None;
            }
            match self.metrics.pre_auth_active.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(PreAuthGuard(Arc::clone(self))),
                Err(actual) => cur = actual,
            }
        }
    }

    pub(crate) fn try_acquire_active(self: &Arc<Self>) -> Option<ActiveConnGuard> {
        let mut cur = self.metrics.connections_active.load(Ordering::Acquire);
        loop {
            if let Some(cap) = self.max_connections
                && cur >= cap
            {
                return None;
            }
            match self.metrics.connections_active.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(ActiveConnGuard(Arc::clone(self))),
                Err(actual) => cur = actual,
            }
        }
    }

    fn db_metrics(&self) -> DatabaseMetrics {
        DatabaseMetrics {
            engine: self.engine.metrics(),
            query_memory_used_bytes: self
                .query_pool
                .as_ref()
                .map_or_else(|| self.session_pool.used() as u64, |p| p.used() as u64),
            query_memory_limit_bytes: self.query_pool.as_ref().map(|p| p.limit() as u64),
        }
    }

    fn render_prometheus(&self) -> String {
        let mut out = self.db_metrics().to_prometheus();
        let s = self.metrics.snapshot();
        let mut add = |name: &str, kind: &str, help: &str, val: u64| {
            let _ = writeln!(out, "# HELP {name} {help}");
            let _ = writeln!(out, "# TYPE {name} {kind}");
            let _ = writeln!(out, "{name} {val}");
        };
        add(
            "rizzdb_server_connections_active",
            "gauge",
            "Currently open PostgreSQL wire client connections.",
            s.connections_active,
        );
        add(
            "rizzdb_server_connections_total",
            "counter",
            "Total PostgreSQL wire client connections accepted.",
            s.connections_total,
        );
        add(
            "rizzdb_server_auth_failures_total",
            "counter",
            "Client connections rejected by auth or TLS policy.",
            s.auth_failures,
        );
        add(
            "rizzdb_server_connections_rejected_total",
            "counter",
            "Client connections rejected due to max_connections or max_pre_auth_connections.",
            s.connections_rejected,
        );
        add(
            "rizzdb_server_connection_timeouts_total",
            "counter",
            "Client connections closed by connection_timeout.",
            s.connection_timeouts,
        );
        add(
            "rizzdb_server_idle_txn_timeouts_total",
            "counter",
            "Client connections closed by idle_in_transaction_timeout.",
            s.idle_txn_timeouts,
        );
        add(
            "rizzdb_server_queries_total",
            "counter",
            "Total SQL statements executed over the PostgreSQL wire protocol.",
            s.queries_total,
        );
        add(
            "rizzdb_server_accept_errors_total",
            "counter",
            "Transient accept() errors retried without stopping the listener.",
            s.accept_errors,
        );
        add(
            "rizzdb_server_session_memory_used_bytes",
            "gauge",
            "Live retained session memory bytes across open connections.",
            self.session_pool.used() as u64,
        );
        add(
            "rizzdb_server_session_memory_limit_bytes",
            "gauge",
            "Budget-scaled global session memory cap across open connections.",
            self.session_pool.limit() as u64,
        );
        self.pressure.write_prometheus(&mut out, &self.system);
        self.system.write_prometheus(&mut out);
        out
    }

    fn render_json(&self) -> String {
        let db_json = self.db_metrics().to_json();
        let s = self.metrics.snapshot();
        let pressure_field = self.pressure.render_json_field(&self.system);
        let sys_fields = self.system.render_json_fields();
        // Inject `"server":{...}` plus memory_pressure/process/runtime/storage objects before the final `}`.
        let prefix = db_json.strip_suffix('}').unwrap_or(&db_json);
        format!(
            "{prefix},\"server\":{{\"connections_active\":{},\"connections_total\":{},\"auth_failures\":{},\"connections_rejected\":{},\"connection_timeouts\":{},\"idle_txn_timeouts\":{},\"queries_total\":{},\"accept_errors\":{},\"session_memory_used_bytes\":{},\"session_memory_limit_bytes\":{}}}{pressure_field}{sys_fields}}}",
            s.connections_active,
            s.connections_total,
            s.auth_failures,
            s.connections_rejected,
            s.connection_timeouts,
            s.idle_txn_timeouts,
            s.queries_total,
            s.accept_errors,
            self.session_pool.used() as u64,
            self.session_pool.limit() as u64,
        )
    }
}

/// A standalone PostgreSQL-wire server backed by a [`Database`].
pub struct Server;

impl Server {
    /// Binds a TCP listener (and optional HTTP ops/metrics listener) and starts serving PostgreSQL
    /// v3.0 clients on the event-driven reactor thread (`ADR-0110`).
    // Network I/O boundary sits outside the deterministic engine core (ADR-0011).
    #[allow(clippy::disallowed_methods)]
    pub fn start(db: Database, config: ServerConfig) -> Result<ServerHandle> {
        if let Some(auth) = &config.auth
            && auth.password.is_empty()
        {
            return Err(Error::InvalidValue {
                message: "AuthConfig password must not be empty; set auth: None to disable authentication"
                    .to_owned(),
            });
        }
        if let Some(ro_auth) = &config.readonly_auth {
            let Some(rw_auth) = &config.auth else {
                return Err(Error::InvalidValue {
                    message:
                        "ServerConfig::readonly_auth requires primary ServerConfig::auth to be configured"
                            .to_owned(),
                });
            };
            if ro_auth.password.is_empty() {
                return Err(Error::InvalidValue {
                    message: "ServerConfig::readonly_auth password must not be empty".to_owned(),
                });
            }
            let rw_user = rw_auth
                .user
                .as_deref()
                .filter(|u| !u.is_empty())
                .ok_or_else(|| Error::InvalidValue {
                    message: "ServerConfig::auth must specify a non-empty username when readonly_auth is configured".to_owned(),
                })?;
            let ro_user = ro_auth
                .user
                .as_deref()
                .filter(|u| !u.is_empty())
                .ok_or_else(|| Error::InvalidValue {
                    message: "ServerConfig::readonly_auth must specify a non-empty username"
                        .to_owned(),
                })?;
            if rw_user == ro_user {
                return Err(Error::InvalidValue {
                    message: format!(
                        "ServerConfig::readonly_auth username {ro_user:?} must differ from primary auth username"
                    ),
                });
            }
            if rw_auth.method != ro_auth.method {
                return Err(Error::InvalidValue {
                    message:
                        "ServerConfig::auth and ServerConfig::readonly_auth must use the same AuthMethod"
                            .to_owned(),
                });
            }
        }
        #[cfg(feature = "tls")]
        let (tls_config, tls_cert_hash) = match config
            .tls
            .as_ref()
            .map(TlsConfig::build_rustls)
            .transpose()?
        {
            Some((cfg, hash)) => (Some(cfg), hash),
            None => (None, None),
        };
        #[cfg(not(feature = "tls"))]
        let tls_cert_hash: Option<[u8; 32]> = None;
        #[cfg(not(feature = "tls"))]
        if config.tls.is_some() {
            return Err(Error::Unsupported {
                message: "TLS support requires the `tls` crate feature".to_owned(),
            });
        }
        let require_tls = config.tls.as_ref().is_some_and(|t| t.require_tls);
        if let Some(auth) = &config.auth
            && auth.method == AuthMethod::Cleartext
            && !require_tls
        {
            eprintln!(
                "rizzdb-server event=auth_warning detail=\"cleartext auth enabled without require_tls\""
            );
        }
        let readonly_auth = config.readonly_auth;
        let runtime_auth = config
            .auth
            .map(|primary| RuntimeAuth::from_configs(primary, readonly_auth));

        let listener = TcpListener::bind(&config.listen_addr).map_err(|e| io_err("tcp_bind", e))?;
        let local_addr = listener.local_addr().map_err(|e| io_err("tcp_addr", e))?;

        if !local_addr.ip().is_loopback() && runtime_auth.is_none() {
            eprintln!(
                "rizzdb-server event=auth_warning listen={local_addr} detail=\"bound to non-loopback address without authentication; configure AuthConfig / RIZZDB_PASSWORD and TLS\""
            );
        }

        let (metrics_addr, metrics_listener) = if let Some(addr) = config.metrics_addr {
            let mlistener = TcpListener::bind(&addr).map_err(|e| io_err("metrics_bind", e))?;
            let maddr = mlistener
                .local_addr()
                .map_err(|e| io_err("metrics_addr", e))?;
            (Some(maddr), Some(mlistener))
        } else {
            (None, None)
        };

        let engine_arc = db.engine_arc();
        let mem_mgr = engine_arc.memory_manager();
        if let Some(hook) = config.process_allocated_bytes {
            mem_mgr.set_process_allocated_hook(hook);
        }
        if let Some(soft_limit) = config.soft_memory_limit_bytes {
            mem_mgr.set_soft_process_limit(soft_limit);
        }
        let rec = engine_arc.recovery_report();
        eprintln!(
            "rizzdb-server event=startup_recovery listen={local_addr} replayed={} torn_tail={} discarded_tail_bytes={} lost_after_tear={} checkpointed={} components={} orphans_deleted={} orphans_kept={} derived_rebuilt={}",
            rec.replayed,
            rec.torn_tail,
            rec.discarded_tail_bytes,
            rec.lost_after_tear,
            rec.checkpointed,
            rec.components,
            rec.orphans_deleted.len(),
            rec.orphans_kept.len(),
            rec.derived_rebuilt.len(),
        );

        let query_pool = match (db.query_memory_pool().cloned(), config.query_memory_limit) {
            (Some(db_pool), Some(limit)) if limit < db_pool.limit() => Some(
                QueryMemoryPool::with_manager(limit, db.engine_arc().memory_manager()),
            ),
            (Some(db_pool), _) => Some(db_pool),
            (None, Some(limit)) => Some(QueryMemoryPool::with_manager(
                limit,
                db.engine_arc().memory_manager(),
            )),
            (None, None) => None,
        };
        let session_pool = SessionMemoryPool::new(
            db.engine_arc().memory_manager(),
            query_pool.clone(),
            config.session_memory_limit,
            config.max_connections,
        );
        let statement_timeout = match (config.statement_timeout, db.statement_timeout()) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };

        let drain_wake = Arc::new(WakeLatch::new().map_err(|e| io_err("drain_pipe", e))?);
        let shutdown_wake = Arc::new(WakeLatch::new().map_err(|e| io_err("shutdown_pipe", e))?);
        let shutdown = Arc::new(AtomicBool::new(false));
        let next_pid = Arc::new(AtomicU32::new(1));
        let pressure_cfg = config.memory_pressure.or_else(|| {
            config
                .soft_memory_limit_bytes
                .map(MemoryPressureConfig::from_soft_limit)
        });
        let pressure = MemoryPressureController::new(pressure_cfg);
        let system = Arc::new(system::SystemTelemetry::new(
            config
                .resource_limits
                .unwrap_or_else(ResourceLimits::detect),
            config.data_dir,
        ));
        let runtime = Arc::new(ServerRuntime {
            engine: db.engine_arc(),
            query_pool,
            session_pool,
            shutdown: Arc::clone(&shutdown),
            phase: AtomicU8::new(ShutdownPhase::Running as u8),
            drain_wake,
            shutdown_wake,
            // lock: leaf — condvar mutex signaling active_connections == 0
            active_zero_mu: Mutex::new(()),
            active_zero_cv: Condvar::new(),
            auth: runtime_auth,
            #[cfg(feature = "tls")]
            tls_config,
            tls_cert_hash,
            require_tls,
            connection_timeout: config.connection_timeout,
            idle_in_transaction_timeout: config.idle_in_transaction_timeout,
            statement_timeout,
            max_connections: config.max_connections,
            max_pre_auth_connections: config.max_pre_auth_connections,
            backup_root: config.backup_root,
            allow_maintenance: config.allow_maintenance,
            // lock: leaf — active backend cancel-key registry
            active_cancels: Mutex::new(rizzdb_core::FxMap::new()),
            streaming_portals: Arc::new(AtomicUsize::new(0)),
            metrics: ServerMetrics::default(),
            pressure: Arc::clone(&pressure),
            system: Arc::clone(&system),
        });

        let watchdog_thread = if pressure.is_enabled() {
            Some(
                WatchdogThread::spawn(
                    Arc::clone(&pressure),
                    Arc::clone(&mem_mgr),
                    Arc::clone(&system),
                    Arc::clone(&shutdown),
                )
                .map_err(|e| io_err("spawn_watchdog", e))?,
            )
        } else {
            None
        };

        let reactor_rt = Arc::clone(&runtime);
        let reactor_thread = thread::Builder::new()
            .name("rizzdb-reactor".to_owned())
            .spawn(move || {
                reactor::run_reactor(listener, metrics_listener, reactor_rt, next_pid);
            })
            .map_err(|e| io_err("spawn_reactor", e))?;

        Ok(ServerHandle {
            db: Some(db),
            local_addr,
            metrics_addr,
            drain_timeout: config.shutdown_drain_timeout,
            runtime: Some(runtime),
            watchdog_thread,
            reactor_thread: Some(reactor_thread),
        })
    }
}

/// Thread-safe handle to escalate an in-progress graceful drain to immediate fast shutdown
/// (for example on a second `SIGTERM` or `SIGINT`, `ADR-0110`).
///
/// Holds a `Weak` reference so retaining a controller never pins `Engine` or its `LOCK` file
/// after [`ServerHandle::shutdown`] completes.
#[derive(Clone)]
pub struct ShutdownController {
    runtime: std::sync::Weak<ServerRuntime>,
}

impl ShutdownController {
    /// Immediately escalates the server to fast shutdown, cancelling all active queries and
    /// waking every connection thread.
    pub fn escalate_fast_shutdown(&self) {
        if let Some(rt) = self.runtime.upgrade() {
            rt.escalate_fast_shutdown();
        }
    }
}

/// Handle to a running [`Server`]. Call [`ServerHandle::shutdown`] for a clean two-phase graceful
/// drain and close, or [`ServerHandle::shutdown_fast`] for immediate cancellation and close.
pub struct ServerHandle {
    db: Option<Database>,
    local_addr: SocketAddr,
    metrics_addr: Option<SocketAddr>,
    drain_timeout: Duration,
    runtime: Option<Arc<ServerRuntime>>,
    watchdog_thread: Option<WatchdogThread>,
    reactor_thread: Option<JoinHandle<()>>,
}

impl ServerHandle {
    /// The bound PostgreSQL wire TCP address (useful when binding port `0`).
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// The bound HTTP metrics/probes endpoint address, if configured.
    pub fn metrics_addr(&self) -> Option<SocketAddr> {
        self.metrics_addr
    }

    /// Returns a [`ShutdownController`] that can escalate an active drain to fast shutdown from a
    /// signal-handling thread.
    pub fn shutdown_controller(&self) -> Option<ShutdownController> {
        self.runtime.as_ref().map(|r| ShutdownController {
            runtime: Arc::downgrade(r),
        })
    }

    /// Captures a live snapshot of [`DatabaseMetrics`] for the server's database.
    pub fn database_metrics(&self) -> DatabaseMetrics {
        self.runtime
            .as_ref()
            .map_or_else(DatabaseMetrics::default, |r| r.db_metrics())
    }

    /// Live retained session memory bytes across all open connections.
    pub fn session_memory_used_bytes(&self) -> u64 {
        self.runtime
            .as_ref()
            .map_or(0, |r| r.session_pool.used() as u64)
    }

    /// Configured / auto-scaled global session memory ceiling across all open connections.
    pub fn session_memory_limit_bytes(&self) -> u64 {
        self.runtime
            .as_ref()
            .map_or(0, |r| r.session_pool.limit() as u64)
    }

    /// Captures a live snapshot of the server memory-pressure watchdog state and counters.
    pub fn memory_pressure_snapshot(&self) -> MemoryPressureSnapshot {
        self.runtime
            .as_ref()
            .map_or_else(MemoryPressureSnapshot::default, |r| {
                r.pressure.snapshot(&r.system)
            })
    }

    /// Captures a live snapshot of [`ServerMetricsSnapshot`].
    pub fn server_metrics(&self) -> ServerMetricsSnapshot {
        self.runtime
            .as_ref()
            .map_or_else(ServerMetricsSnapshot::default, |r| r.metrics.snapshot())
    }

    fn stop_threads(&mut self, drain: bool) {
        if let Some(rt) = self.runtime.as_ref() {
            if drain {
                rt.drain_active(self.drain_timeout);
            }
            rt.escalate_fast_shutdown();
        }
        if let Some(mut w) = self.watchdog_thread.take() {
            w.stop_and_join();
        }
        if let Some(t) = self.reactor_thread.take() {
            let _ = t.join();
        }
        let _ = self.runtime.take();
    }

    /// Performs two-phase graceful shutdown (`ADR-0110`): flips `/readyz` to
    /// `503`, rejects new logins with `57P01`, closes idle connections immediately, allows active
    /// queries/transactions up to [`ServerConfig::shutdown_drain_timeout`], then cancels remaining
    /// sessions and cleanly closes [`Database`].
    pub fn shutdown(mut self) -> Result<()> {
        self.stop_threads(true);
        if let Some(db) = self.db.take() {
            db.close()?;
        }
        Ok(())
    }

    /// Performs immediate fast shutdown: cancels all active queries/transactions without waiting
    /// for the drain window, joins all server threads, and closes [`Database`].
    pub fn shutdown_fast(mut self) -> Result<()> {
        self.stop_threads(false);
        if let Some(db) = self.db.take() {
            db.close()?;
        }
        Ok(())
    }
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        self.stop_threads(false);
    }
}

pub(crate) fn handle_metrics_http(
    stream: &mut TcpStream,
    runtime: &ServerRuntime,
) -> io::Result<()> {
    let deadline = crate::clock::deadline(Duration::from_secs(2));
    let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(250)));
    let mut buf = [0u8; 2048];
    let mut read_len = 0usize;
    loop {
        if runtime.is_shutting_down() {
            return Ok(());
        }
        match poll_io::poll_socket(
            stream,
            Some(&runtime.shutdown_wake),
            None,
            false,
            Some(deadline),
        )? {
            poll_io::PollOutcome::Woken => return Ok(()),
            poll_io::PollOutcome::TimedOut => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "metrics request timed out",
                ));
            }
            poll_io::PollOutcome::Ready => {}
        }
        match stream.read(&mut buf[read_len..]) {
            Ok(0) => break,
            Ok(n) => {
                read_len += n;
                let head = &buf[..read_len];
                if head.windows(4).any(|w| w == b"\r\n\r\n")
                    || head.windows(2).any(|w| w == b"\n\n")
                    || read_len == buf.len()
                {
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    if read_len == 0 {
        return Ok(());
    }
    let req = String::from_utf8_lossy(&buf[..read_len]);
    let first_line = req.lines().next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("").split('?').next().unwrap_or("");

    let (status, content_type, body) = match (method, path) {
        ("GET", "/metrics") => (
            "200 OK",
            "text/plain; version=0.0.4; charset=utf-8",
            runtime.render_prometheus(),
        ),
        ("GET", "/metrics.json") => (
            "200 OK",
            "application/json; charset=utf-8",
            runtime.render_json(),
        ),
        ("GET" | "HEAD", "/healthz") => ("200 OK", "text/plain; charset=utf-8", "ok\n".to_owned()),
        ("GET" | "HEAD", "/readyz") => {
            if runtime.phase() == ShutdownPhase::Running {
                ("200 OK", "text/plain; charset=utf-8", "ready\n".to_owned())
            } else {
                (
                    "503 Service Unavailable",
                    "text/plain; charset=utf-8",
                    "draining\n".to_owned(),
                )
            }
        }
        _ => (
            "404 Not Found",
            "text/plain; charset=utf-8",
            "not found\n".to_owned(),
        ),
    };
    let resp_body = if method == "HEAD" { "" } else { body.as_str() };
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
        body.len()
    );
    let mut rem = resp.as_bytes();
    while !rem.is_empty() {
        if runtime.is_shutting_down() {
            return Ok(());
        }
        match poll_io::poll_socket(
            stream,
            Some(&runtime.shutdown_wake),
            None,
            true,
            Some(deadline),
        )? {
            poll_io::PollOutcome::Woken => return Ok(()),
            poll_io::PollOutcome::TimedOut => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "metrics response timed out",
                ));
            }
            poll_io::PollOutcome::Ready => {}
        }
        match stream.write(rem) {
            Ok(0) => break,
            Ok(n) => rem = &rem[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    let _ = stream.flush();
    Ok(())
}

pub(crate) fn io_err(op: &'static str, err: io::Error) -> Error {
    Error::io(op, String::new(), err.to_string())
}

/// Deterministic in-memory `pgwire` fuzz harness driving startup/SSL/Cancel framing,
/// authentication, Simple Query, and Extended Query (`Parse`, `Bind`, `Describe`, `Execute`,
/// `Close`, `Flush`, `Sync`, `Terminate`) over `data` without opening OS sockets. Each statement
/// times out after `statement_timeout` (wall clock).
#[doc(hidden)]
pub fn fuzz_pgwire_bytes(
    db: &Database,
    auth: Option<AuthConfig>,
    allow_maintenance: bool,
    statement_timeout: Duration,
    data: &[u8],
) -> Vec<u8> {
    const MAX_FUZZ_WIRE_BYTES: usize = 256 * 1024;
    if data.len() > MAX_FUZZ_WIRE_BYTES {
        return Vec::new();
    }
    const FUZZ_QUERY_LIMIT: usize = 4 * 1024 * 1024;
    let query_pool = match db.query_memory_pool().cloned() {
        Some(p) if p.limit() <= FUZZ_QUERY_LIMIT => Some(p),
        _ => Some(QueryMemoryPool::with_manager(
            FUZZ_QUERY_LIMIT,
            db.engine_arc().memory_manager(),
        )),
    };
    let Ok(drain_wake) = WakeLatch::new() else {
        return Vec::new();
    };
    let Ok(shutdown_wake) = WakeLatch::new() else {
        return Vec::new();
    };
    let session_pool = SessionMemoryPool::new(
        db.engine_arc().memory_manager(),
        query_pool.clone(),
        None,
        None,
    );
    let runtime_auth = auth.map(|cfg| RuntimeAuth::from_configs(cfg, None));
    let runtime = Arc::new(ServerRuntime {
        engine: db.engine_arc(),
        query_pool,
        session_pool,
        shutdown: Arc::new(AtomicBool::new(false)),
        phase: AtomicU8::new(ShutdownPhase::Running as u8),
        drain_wake: Arc::new(drain_wake),
        shutdown_wake: Arc::new(shutdown_wake),
        // lock: leaf — condvar mutex signaling active_connections == 0
        active_zero_mu: Mutex::new(()),
        active_zero_cv: Condvar::new(),
        auth: runtime_auth,
        #[cfg(feature = "tls")]
        tls_config: None,
        tls_cert_hash: None,
        require_tls: false,
        connection_timeout: Some(Duration::from_secs(1)),
        idle_in_transaction_timeout: Some(Duration::from_secs(1)),
        statement_timeout: Some(statement_timeout),
        max_connections: None,
        max_pre_auth_connections: None,
        backup_root: None,
        allow_maintenance,
        // lock: leaf — active backend cancel-key registry
        active_cancels: Mutex::new(rizzdb_core::FxMap::new()),
        streaming_portals: Arc::new(AtomicUsize::new(0)),
        metrics: ServerMetrics::default(),
        pressure: MemoryPressureController::new(None),
        system: Arc::new(system::SystemTelemetry::new(
            ResourceLimits::unknown(),
            None,
        )),
    });
    let mut stream = wire::ClientStream::memory(data.to_vec());
    let _ = protocol::handle_client_stream(&mut stream, runtime, 42);
    stream.into_memory_output()
}

/// Self-contained `pgwire` fuzz entrypoint that creates an isolated in-memory `SimVfs` [`Database`]
/// with a bounded `4 MiB` [`QueryMemoryPool`], seeds a representative table, and runs
/// [`fuzz_pgwire_bytes`] (selecting open vs. password-authenticated and maintenance-gated modes
/// from a 1-byte mode header when prefixed with `0xFE`, exercising the X.509 DER
/// `tls-server-end-point` parser directly when prefixed with `0xFD`, or open mode directly on raw
/// wire bytes). Each statement times out after 50 ms (wall clock), which keeps fuzz executions short.
#[doc(hidden)]
pub fn fuzz_pgwire_standalone(data: &[u8]) -> Vec<u8> {
    fuzz_pgwire_standalone_with_timeout(data, Duration::from_millis(50))
}

/// [`fuzz_pgwire_standalone`] with another statement timeout: a test that asserts a transcript's
/// responses passes a timeout a slow host cannot reach.
#[doc(hidden)]
pub fn fuzz_pgwire_standalone_with_timeout(data: &[u8], statement_timeout: Duration) -> Vec<u8> {
    const MAX_FUZZ_WIRE_BYTES: usize = 256 * 1024;
    if data.is_empty() || data.len() > MAX_FUZZ_WIRE_BYTES {
        return Vec::new();
    }
    if data[0] == 0xFD {
        return scram::tls_server_end_point_hash(&data[1..])
            .map(|h| h.to_vec())
            .unwrap_or_default();
    }
    let (auth, allow_maintenance, wire_bytes) = if data[0] == 0xFE && data.len() >= 2 {
        let flags = data[1];
        let auth = if (flags & 4) != 0 {
            Some(AuthConfig::scram_sha256(Some("rizz".to_owned()), "secret"))
        } else if (flags & 1) != 0 {
            Some(AuthConfig::cleartext(Some("rizz".to_owned()), "secret"))
        } else {
            None
        };
        let allow_maint = (flags & 2) != 0;
        (auth, allow_maint, &data[2..])
    } else {
        (None, false, data)
    };

    let vfs = Arc::new(rizzdb_log::SimVfs::new(1));
    let cfg = rizzdb::DatabaseConfig {
        workers: 0,
        wal_segment_size: Some(64 * 1024),
        query_memory_limit: Some(4 * 1024 * 1024),
        statement_timeout: Some(statement_timeout),
        ..rizzdb::DatabaseConfig::default()
    };
    let Ok(db) = Database::create_with_vfs(vfs, cfg) else {
        return Vec::new();
    };
    // The seed statements obey the statement timeout too: on a loaded host they can time out, which
    // is no finding. Callers that assert responses use a timeout no host reaches.
    let seeded = db
        .execute(
            "CREATE TABLE items (id BIGINT PRIMARY KEY, name TEXT, qty BIGINT NOT NULL, price DECIMAL(10, 2))",
        )
        .and_then(|_| {
            db.execute("INSERT INTO items VALUES (1, 'alpha', 10, 12.50), (2, 'beta', 20, 99.95)")
        });
    if seeded.is_err() {
        let _ = db.close();
        return Vec::new();
    }
    let out = fuzz_pgwire_bytes(&db, auth, allow_maintenance, statement_timeout, wire_bytes);
    let _ = db.close();
    out
}

/// Builds baseline `pgwire` v3.0 client transcripts covering `SSLRequest` + startup, cleartext
/// and `SCRAM-SHA-256` authentication, `CancelRequest`, Simple Query (`BEGIN`/`SELECT`/`COMMIT`),
/// and pipelined Extended Query (`Parse`/`Bind` text+binary/`Describe`/`Execute` partial portal/
/// `Close`/`Flush`/`Sync`/`Terminate`).
#[doc(hidden)]
pub fn seed_corpus_pgwire() -> Vec<(&'static str, Vec<u8>)> {
    fn pg_startup(params: &[(&str, &str)]) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&196_608i32.to_be_bytes());
        for (k, v) in params {
            body.extend_from_slice(k.as_bytes());
            body.push(0);
            body.extend_from_slice(v.as_bytes());
            body.push(0);
        }
        body.push(0);
        let len = (body.len() + 4) as i32;
        let mut pkt = len.to_be_bytes().to_vec();
        pkt.extend_from_slice(&body);
        pkt
    }

    fn pg_msg(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(5 + body.len());
        out.push(tag);
        out.extend_from_slice(&((body.len() + 4) as i32).to_be_bytes());
        out.extend_from_slice(body);
        out
    }

    fn pg_cstr(out: &mut Vec<u8>, s: &str) {
        out.extend_from_slice(s.as_bytes());
        out.push(0);
    }

    // 1. SSLRequest -> Startup -> Simple Query pipeline -> Terminate.
    let mut simple = Vec::new();
    simple.extend_from_slice(&8i32.to_be_bytes());
    simple.extend_from_slice(&80_877_103i32.to_be_bytes());
    simple.extend_from_slice(&pg_startup(&[
        ("user", "rizz"),
        ("database", "rizzdb"),
        ("application_name", "fuzz"),
    ]));
    for sql in [
        "BEGIN\0",
        "SELECT id, name, price FROM items WHERE qty >= 10 ORDER BY id\0",
        "SHOW server_version\0",
        "CHECKPOINT\0",
        "COMMIT\0",
    ] {
        simple.extend_from_slice(&pg_msg(b'Q', sql.as_bytes()));
    }
    simple.extend_from_slice(&pg_msg(b'X', &[]));

    // 2. Extended Query pipeline: Parse + Describe('S') + Bind (binary INT8 + text) + Describe('P')
    //    + Execute (max_rows=1 -> PortalSuspended) + Execute (max_rows=0) + Close('S') + Flush + Sync + Terminate.
    let mut ext = pg_startup(&[("user", "rizz")]);
    let mut parse_body = Vec::new();
    pg_cstr(&mut parse_body, "s1");
    pg_cstr(
        &mut parse_body,
        "SELECT id, name, price FROM items WHERE id >= $1 AND name <> $2 ORDER BY id",
    );
    parse_body.extend_from_slice(&2i16.to_be_bytes());
    parse_body.extend_from_slice(&20i32.to_be_bytes()); // INT8 OID
    parse_body.extend_from_slice(&25i32.to_be_bytes()); // TEXT OID
    ext.extend_from_slice(&pg_msg(b'P', &parse_body));

    let mut desc_s = vec![b'S'];
    pg_cstr(&mut desc_s, "s1");
    ext.extend_from_slice(&pg_msg(b'D', &desc_s));

    let mut bind_body = Vec::new();
    pg_cstr(&mut bind_body, "p1");
    pg_cstr(&mut bind_body, "s1");
    bind_body.extend_from_slice(&2i16.to_be_bytes()); // 2 format codes
    bind_body.extend_from_slice(&1i16.to_be_bytes()); // param 1 binary
    bind_body.extend_from_slice(&0i16.to_be_bytes()); // param 2 text
    bind_body.extend_from_slice(&2i16.to_be_bytes()); // 2 params
    bind_body.extend_from_slice(&8i32.to_be_bytes());
    bind_body.extend_from_slice(&1i64.to_be_bytes());
    bind_body.extend_from_slice(&4i32.to_be_bytes());
    bind_body.extend_from_slice(b"none");
    bind_body.extend_from_slice(&1i16.to_be_bytes()); // 1 result format code (all columns binary=1)
    bind_body.extend_from_slice(&1i16.to_be_bytes());
    ext.extend_from_slice(&pg_msg(b'B', &bind_body));

    let mut desc_p = vec![b'P'];
    pg_cstr(&mut desc_p, "p1");
    ext.extend_from_slice(&pg_msg(b'D', &desc_p));

    let mut exec1 = Vec::new();
    pg_cstr(&mut exec1, "p1");
    exec1.extend_from_slice(&1i32.to_be_bytes());
    ext.extend_from_slice(&pg_msg(b'E', &exec1));

    let mut exec2 = Vec::new();
    pg_cstr(&mut exec2, "p1");
    exec2.extend_from_slice(&0i32.to_be_bytes());
    ext.extend_from_slice(&pg_msg(b'E', &exec2));

    let mut close_s = vec![b'S'];
    pg_cstr(&mut close_s, "s1");
    ext.extend_from_slice(&pg_msg(b'C', &close_s));
    ext.extend_from_slice(&pg_msg(b'H', &[]));
    ext.extend_from_slice(&pg_msg(b'S', &[]));
    ext.extend_from_slice(&pg_msg(b'X', &[]));

    // 3. Authenticated (cleartext) + maintenance-allowed transcript (`0xFE` mode prefix, flags = 0b11).
    let mut authed = vec![0xFE, 0x03];
    authed.extend_from_slice(&pg_startup(&[("user", "rizz")]));
    authed.extend_from_slice(&pg_msg(b'p', b"secret\0"));
    authed.extend_from_slice(&pg_msg(b'Q', b"CHECKPOINT\0"));
    authed.extend_from_slice(&pg_msg(b'Q', b"COMPACT TABLE items\0"));
    authed.extend_from_slice(&pg_msg(b'X', &[]));

    // 4. SCRAM-SHA-256 initial/final message framing transcript (`0xFE` mode prefix, flags = 0b100).
    let mut scram = vec![0xFE, 0x04];
    scram.extend_from_slice(&pg_startup(&[("user", "rizz")]));
    let client_first = b"n,,n=rizz,r=rOprNGfwEbeRWgbNEkqO";
    let mut sasl_init = Vec::new();
    sasl_init.extend_from_slice(b"SCRAM-SHA-256\0");
    sasl_init.extend_from_slice(&(client_first.len() as i32).to_be_bytes());
    sasl_init.extend_from_slice(client_first);
    scram.extend_from_slice(&pg_msg(b'p', &sasl_init));
    scram.extend_from_slice(&pg_msg(
        b'p',
        b"c=biws,r=rOprNGfwEbeRWgbNEkqOinvalid,p=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
    ));

    // 5. CancelRequest packet.
    let mut cancel = Vec::new();
    cancel.extend_from_slice(&16i32.to_be_bytes());
    cancel.extend_from_slice(&80_877_102i32.to_be_bytes());
    cancel.extend_from_slice(&42u32.to_be_bytes());
    cancel.extend_from_slice(&0x1234_5678u32.to_be_bytes());

    // 6. Hostile codecs & parsers: binary-array OOM/zero-dim headers, multi-byte UTF-8 DEALLOCATE,
    //    and overflowing text float in Extended Bind.
    let mut hostile = pg_startup(&[("user", "rizz")]);
    hostile.extend_from_slice(&pg_msg(b'Q', "DEALLOCATE éééé\0".as_bytes()));
    let mut parse_arr = Vec::new();
    pg_cstr(&mut parse_arr, "a1");
    pg_cstr(&mut parse_arr, "SELECT $1::INT4[]");
    parse_arr.extend_from_slice(&1i16.to_be_bytes());
    parse_arr.extend_from_slice(&1007i32.to_be_bytes()); // INT4[] OID
    hostile.extend_from_slice(&pg_msg(b'P', &parse_arr));
    let mut bind_oom = Vec::new();
    pg_cstr(&mut bind_oom, "");
    pg_cstr(&mut bind_oom, "a1");
    bind_oom.extend_from_slice(&1i16.to_be_bytes());
    bind_oom.extend_from_slice(&1i16.to_be_bytes()); // binary param
    bind_oom.extend_from_slice(&1i16.to_be_bytes());
    bind_oom.extend_from_slice(&20i32.to_be_bytes());
    bind_oom.extend_from_slice(&1i32.to_be_bytes()); // ndim=1
    bind_oom.extend_from_slice(&0i32.to_be_bytes()); // flags=0
    bind_oom.extend_from_slice(&23i32.to_be_bytes()); // INT4 OID
    bind_oom.extend_from_slice(&i32::MAX.to_be_bytes()); // dim=i32::MAX
    bind_oom.extend_from_slice(&1i32.to_be_bytes()); // lb=1
    bind_oom.extend_from_slice(&0i16.to_be_bytes());
    hostile.extend_from_slice(&pg_msg(b'B', &bind_oom));
    hostile.extend_from_slice(&pg_msg(b'S', &[]));
    hostile.extend_from_slice(&pg_msg(b'X', &[]));

    // 7. COPY FROM STDIN (CopyData + CopyDone + CopyFail) and COPY TO STDOUT (text + CSV).
    let mut copy_flow = pg_startup(&[("user", "rizz")]);
    copy_flow.extend_from_slice(&pg_msg(
        b'Q',
        b"COPY items (id, name, qty, price) FROM STDIN (FORMAT csv)\0",
    ));
    copy_flow.extend_from_slice(&pg_msg(b'd', b"3,\"gamma, \"\"quoted\"\"\",30,45.67\n"));
    copy_flow.extend_from_slice(&pg_msg(b'c', &[]));
    copy_flow.extend_from_slice(&pg_msg(
        b'Q',
        b"COPY items TO STDOUT (FORMAT csv, HEADER true)\0",
    ));
    copy_flow.extend_from_slice(&pg_msg(b'Q', b"COPY items TO STDOUT\0"));
    copy_flow.extend_from_slice(&pg_msg(b'Q', b"COPY items FROM STDIN\0"));
    copy_flow.extend_from_slice(&pg_msg(b'f', b"client abort\0"));
    copy_flow.extend_from_slice(&pg_msg(b'X', &[]));

    // 8. X.509 DER certificate seeds (`0xFD` mode prefix -> scram::tls_server_end_point_hash).
    fn der_tlv(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        if body.len() < 0x80 {
            out.push(body.len() as u8);
        } else {
            let len_bytes = (body.len() as u16).to_be_bytes();
            out.push(0x82);
            out.extend_from_slice(&len_bytes);
        }
        out.extend_from_slice(body);
        out
    }
    let build_der_seed = |oid: &[u8], tbs_len: usize| -> Vec<u8> {
        let tbs = der_tlv(0x30, &vec![0xA5u8; tbs_len.min(4096)]);
        let oid_tlv = der_tlv(0x06, oid);
        let alg_seq = der_tlv(0x30, &oid_tlv);
        let sig = der_tlv(0x03, &[0x00, 0x01, 0x02]);
        let mut body = Vec::new();
        body.extend_from_slice(&tbs);
        body.extend_from_slice(&alg_seq);
        body.extend_from_slice(&sig);
        let mut seed = vec![0xFD];
        seed.extend_from_slice(&der_tlv(0x30, &body));
        seed
    };
    // sha256WithRSAEncryption (1.2.840.113549.1.1.11)
    let x509_rsa = build_der_seed(&[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b], 16);
    // ecdsa-with-SHA256 (1.2.840.10045.4.3.2) with long-form DER length (> 127 bytes).
    let x509_ecdsa = build_der_seed(&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02], 140);

    vec![
        ("pgwire_simple_ssl", simple),
        ("pgwire_extended_portal", ext),
        ("pgwire_auth_maintenance", authed),
        ("pgwire_scram_sha256", scram),
        ("pgwire_cancel_request", cancel),
        ("pgwire_hostile_codecs", hostile),
        ("pgwire_copy_in_out", copy_flow),
        ("pgwire_x509_der_sha256", x509_rsa),
        ("pgwire_x509_der_ecdsa", x509_ecdsa),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wake_latch_is_level_triggered_and_idempotent() {
        let latch = WakeLatch::new().expect("create WakeLatch");
        #[cfg(unix)]
        assert!(!latch.is_signaled());
        latch.signal();
        latch.signal();
        #[cfg(unix)]
        assert!(latch.is_signaled());
    }
}
